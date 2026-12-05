use std::collections::HashSet;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::agy::compatibility::{Compat, parse_version};
use crate::agy::discovery;
use crate::agy::usage_run::{RunLimits, run_with_args_until};
use crate::core::app::{App, LoginLock};
use crate::core::error::{Error, ErrorKind, Result, exit};
use crate::core::health::AccountHealth;
use crate::core::model_auto::{ModelAutoDecision, ModelFamily};
use crate::core::policy::RESTART_NOTICE;
use crate::core::quota::ModelQuota;
use crate::core::registry::AccountRecord;
use crate::core::switch::WrapSwitchGuard;
use crate::storage::lock::StateLock;

use super::{SupervisorConfig, restart_args};

#[path = "child.rs"]
mod child;
#[path = "terminal.rs"]
mod terminal;

use child::ChildSession;
use terminal::{TICK, Terminal};

const SUSPENDED_PAUSE: &str =
    "quota polling paused: the account is suspended (press Ctrl+] then s to check once)";

pub(super) fn run(app: &App, cfg: &SupervisorConfig) -> Result<i32> {
    if !io::stdin().is_terminal() {
        return Err(Error::usage(
            "`agyva wrap` requires an interactive terminal on stdin",
        ));
    }
    let bin = discovery::find_agy(&app.env).ok_or_else(|| {
        Error::backend("could not find the `agy` executable")
            .hint("install agy or set AGYVA_AGY_BIN to its path")
    })?;
    let cwd = std::env::current_dir().map_err(|e| Error::io("reading current directory", e))?;
    // Keep pending recovery and passphrase errors ahead of the interactive relay.
    if app.pending_journal()?.is_some() {
        return Err(Error::recovery_required(
            "an interrupted switch awaits `agyva recover`",
        ));
    }
    let _ = app.vault()?;
    let term = Terminal::open()?;
    let supervisor = Supervisor {
        app,
        cfg,
        term: &term,
        bin,
        cwd,
    };
    match supervisor.run() {
        Ok(code) => Ok(code),
        Err(error) => {
            term.status(error.message());
            if let Some(hint) = error.user_hint() {
                term.status(hint);
            }
            Ok(error.exit_code())
        }
    }
}

struct Supervisor<'a> {
    app: &'a App,
    cfg: &'a SupervisorConfig,
    term: &'a Terminal,
    bin: PathBuf,
    cwd: PathBuf,
}

struct Rotation {
    expected: String,
    target_id: String,
    skip_post_drain_quota: bool,
}

enum SessionEnd {
    Exit(i32),
    Rotate(Rotation),
}

impl Supervisor<'_> {
    fn run(&self) -> Result<i32> {
        let app = self.app;
        if self.cfg.initial_target.is_some() || self.cfg.model.is_some() || self.cfg.auto_restart {
            let Some(compat) = self.compatibility()? else {
                return Ok(exit::OK);
            };
            app.cache_wrap_compat(compat);
        }

        let Some(lock) = self.login_lock(None)? else {
            return Ok(exit::OK);
        };
        app.require_no_pending()?;
        let mut expected = match &self.cfg.initial_target {
            Some(selector) => {
                let switched = self.switch(&lock, selector, None)?;
                if let Some(id) = &switched {
                    app.require_wrap_identity(id)?;
                }
                switched
            }
            None => {
                let current = app.live_account_id().ok();
                let registry = app.load_registry()?;
                current.filter(|id| {
                    registry.active.as_ref() == Some(id) && registry.find(id).is_some()
                })
            }
        };
        let mut next = self.spawn(&self.cfg.agy_args)?;
        drop(lock);

        let fresh_args = restart_args(&self.cfg.agy_args);
        let mut exhausted_in_session = HashSet::new();
        while let Some(child) = next {
            match self.watch(child, expected.take(), &mut exhausted_in_session)? {
                SessionEnd::Exit(code) => return Ok(code),
                SessionEnd::Rotate(rotation) => {
                    let Some(sample) = self.post_drain(&rotation)? else {
                        return Ok(exit::OK);
                    };
                    let Some(lock) = self.login_lock(sample.lock)? else {
                        return Ok(exit::OK);
                    };
                    app.require_wrap_identity(&rotation.expected)?;
                    app.require_no_pending()?;
                    let eligible = self.confirm_target(&rotation, sample.groups);
                    if self.term.quitting() {
                        return Ok(exit::OK);
                    }
                    expected = if eligible? {
                        self.switch(&lock, &rotation.target_id, Some(&rotation.expected))?
                    } else {
                        Some(rotation.expected)
                    };
                    if self.term.quitting() {
                        return Ok(exit::OK);
                    }
                    if let Some(id) = &expected {
                        app.require_wrap_identity(id)?;
                    }
                    next = self.spawn(&fresh_args)?;
                }
            }
        }
        Ok(exit::OK)
    }

    fn spawn(&self, args: &[String]) -> Result<Option<ChildSession>> {
        self.term.switch.store(false, SeqCst);
        ChildSession::spawn(&self.bin, args, &self.cwd, self.term, self.cfg.auto_restart)
    }

    fn compatibility(&self) -> Result<Option<Compat>> {
        if let Some(compat) = &self.app.compat_override {
            return Ok(Some(compat.clone()));
        }
        let bin = self.bin.clone();
        Worker::start(move |cancelled| Ok(probe_version(&bin, cancelled)))?.wait(self.term)
    }

    fn login_lock(&self, refresh: Option<StateLock>) -> Result<Option<LoginLock>> {
        let result = refresh
            .map_or_else(|| self.app.lock_wrap_refresh(|| self.term.quitting()), Ok)
            .and_then(|refresh| {
                self.app
                    .finish_wrap_login_lock(refresh, || self.term.quitting())
            });
        if self.term.quitting() {
            Ok(None)
        } else {
            result.map(Some)
        }
    }

    fn watch(
        &self,
        child: ChildSession,
        expected: Option<String>,
        exhausted_in_session: &mut HashSet<String>,
    ) -> Result<SessionEnd> {
        let requested = self.watch_running(&child, expected, exhausted_in_session);
        let drain = matches!(requested, Ok(Some(_))) && !self.term.quitting();
        if drain {
            self.term.status("draining agy before switching accounts");
        }
        let closed = child.close(
            self.term,
            if drain {
                self.cfg.drain_timeout
            } else {
                Duration::ZERO
            },
        )?;
        if self.term.quitting() {
            return Ok(SessionEnd::Exit(exit::OK));
        }
        Ok(match requested? {
            Some(rotation) if closed.drain_started => SessionEnd::Rotate(rotation),
            _ => SessionEnd::Exit(closed.code),
        })
    }

    fn watch_running(
        &self,
        child: &ChildSession,
        mut expected: Option<String>,
        exhausted_in_session: &mut HashSet<String>,
    ) -> Result<Option<Rotation>> {
        let mut last_poll = Instant::now();
        let mut poll = None::<Worker<QuotaSample>>;
        let mut confirming = false;
        let mut confirm_requested = false;
        let mut suspended = expected
            .as_deref()
            .is_some_and(|id| self.account_suspended(id));
        let mut suspension_noted = suspended;
        if suspended {
            self.term.status(SUSPENDED_PAUSE);
        }
        let mut suggested = false;
        let mut banner_unverified_noted = false;
        let rotation = loop {
            if self.term.quitting() || child.exited()? {
                break None;
            }
            let pressed = self.term.switch.swap(false, SeqCst);
            if pressed {
                match (&expected, self.cfg.model) {
                    (None, _) => self.term.status(
                        "switch disabled for this session because its login could not be verified",
                    ),
                    (Some(id), None) => match self.manual_confirmation(id) {
                        Ok(Some(target_id)) => {
                            break expected.take().map(|expected| Rotation {
                                expected,
                                target_id,
                                skip_post_drain_quota: true,
                            });
                        }
                        Ok(None) => {}
                        Err(error) => self.report_precheck_failure(error, &mut expected, true),
                    },
                    (Some(_), Some(_)) if !confirming => {
                        confirm_requested = true;
                        if let Some(poll) = &poll {
                            poll.cancel();
                        }
                    }
                    _ => {}
                }
            }

            if self.cfg.auto_restart && child.take_quota_hit() {
                match &expected {
                    None => {
                        if !banner_unverified_noted {
                            banner_unverified_noted = true;
                            self.term.status(
                                "quota reached in agy output, but switching is disabled because its login could not be verified",
                            );
                        }
                    }
                    Some(id) => {
                        exhausted_in_session.insert(id.clone());
                        match self.auto_banner_target(id, exhausted_in_session) {
                            Ok(Some(target_id)) => {
                                self.term
                                    .status("quota reached in agy output; auto-switching accounts");
                                break expected.take().map(|expected| Rotation {
                                    expected,
                                    target_id,
                                    skip_post_drain_quota: true,
                                });
                            }
                            Ok(None) => {
                                self.term.status(
                                    "quota reached in agy output, but no alternate account is available; keeping the current session",
                                );
                            }
                            Err(error) => self.report_precheck_failure(error, &mut expected, true),
                        }
                    }
                }
            }

            if let Some(worker) = &mut poll
                && let Some(sample) = worker.try_result()
            {
                poll = None;
                let confirmation = std::mem::take(&mut confirming);
                let result = sample.and_then(|sample| sample.groups);
                if let (Some(id), Some(family)) = (&expected, self.cfg.model) {
                    let decision =
                        result.and_then(|groups| self.quota_decision(family, id, &groups));
                    match decision {
                        Ok(ModelAutoDecision::Switch {
                            target_id,
                            remaining,
                            ..
                        }) if confirmation || self.cfg.auto_restart => {
                            if !confirmation {
                                exhausted_in_session.insert(id.clone());
                                self.term.status(&format!(
                                    "{} remaining is {remaining:.1}%; auto-switching accounts",
                                    family.label(),
                                ));
                            }
                            break expected.take().map(|expected| Rotation {
                                expected,
                                target_id,
                                skip_post_drain_quota: false,
                            });
                        }
                        Ok(ModelAutoDecision::Switch { remaining, .. }) if !confirm_requested => {
                            if !suggested {
                                suggested = true;
                                self.term.status(&format!(
                                    "{} remaining is {remaining:.1}%; press Ctrl+] then s to check quota and confirm a switch",
                                    family.label(),
                                ));
                            }
                        }
                        Ok(ModelAutoDecision::Hold(reason)) => {
                            suggested = false;
                            if confirmation {
                                self.term.status(&reason);
                            }
                        }
                        Err(error) => {
                            suggested = false;
                            self.report_precheck_failure(error, &mut expected, confirmation);
                        }
                        _ => {}
                    }
                }
                let flagged = expected
                    .as_deref()
                    .is_some_and(|id| self.account_suspended(id));
                suspended = flagged;
                if flagged {
                    if !suspension_noted {
                        suspension_noted = true;
                        self.term.status(SUSPENDED_PAUSE);
                    }
                } else {
                    suspension_noted = false;
                }
            }

            if let (Some(id), Some(_), None) = (&expected, self.cfg.model, &poll)
                && (!suspended || confirm_requested)
                && (confirm_requested || last_poll.elapsed() >= self.cfg.poll_interval)
                && !self.term.quitting()
            {
                last_poll = Instant::now();
                confirming = std::mem::take(&mut confirm_requested);
                poll = Some(self.check_quota(id, false, confirming)?);
            }
            thread::sleep(TICK);
        };

        Ok(rotation)
    }

    fn account_suspended(&self, id: &str) -> bool {
        self.app
            .quota_cache()
            .load()
            .accounts
            .get(id)
            .and_then(|e| e.health.as_ref())
            .is_some_and(|h| h.state == AccountHealth::TermsSuspended)
            || self.app.suspended_markers().get(id).is_some()
    }

    fn report_precheck_failure(
        &self,
        error: Error,
        expected: &mut Option<String>,
        confirmation: bool,
    ) {
        if error.kind() == ErrorKind::ConcurrentChange {
            *expected = None;
            self.term.status(
                "agy login changed or became unreadable; switching is disabled for this session",
            );
        } else if confirmation {
            self.term.status(error.message());
        }
    }

    fn manual_confirmation(&self, id: &str) -> Result<Option<String>> {
        let Some(target) = self.manual_target(id)? else {
            return Ok(None);
        };
        let Some(compat) = self.compatibility()? else {
            return Ok(None);
        };
        compat.require(self.app.allow_untested)?;
        self.app.cache_wrap_compat(compat);
        self.app.require_wrap_identity(id)?;
        Ok(Some(target))
    }

    fn manual_target(&self, id: &str) -> Result<Option<String>> {
        self.app.require_wrap_identity(id)?;
        let reg = self.app.load_registry()?;
        let previous = reg
            .previous
            .as_deref()
            .and_then(|previous| reg.find(previous));
        let valid = |account: &&AccountRecord| account.id != id;
        let candidate = previous
            .filter(valid)
            .or_else(|| reg.accounts.iter().find(valid));
        if candidate.is_none() {
            self.term
                .status("no alternate account available; keeping the current session");
        }
        Ok(candidate.map(|account| account.id.clone()))
    }

    fn auto_banner_target(&self, id: &str, exhausted: &HashSet<String>) -> Result<Option<String>> {
        let Some(compat) = self.compatibility()? else {
            return Ok(None);
        };
        compat.require(self.app.allow_untested)?;
        self.app.cache_wrap_compat(compat);
        self.app.require_wrap_identity(id)?;
        if let Some(family) = self.cfg.model
            && let Some(target_id) =
                self.app
                    .best_wrap_candidate(family, id, exhausted, Utc::now())?
        {
            return Ok(Some(target_id));
        }
        let reg = self.app.load_registry()?;
        let previous = reg
            .previous
            .as_deref()
            .and_then(|previous| reg.find(previous));
        let valid = |account: &&AccountRecord| {
            account.id != id
                && !exhausted.contains(&account.id)
                && !self.account_suspended(&account.id)
        };
        let candidate = previous
            .filter(valid)
            .or_else(|| reg.accounts.iter().find(valid));
        Ok(candidate.map(|account| account.id.clone()))
    }

    fn quota_decision(
        &self,
        family: ModelFamily,
        id: &str,
        groups: &[ModelQuota],
    ) -> Result<ModelAutoDecision> {
        self.app
            .decide_model_auto(family, groups, Some(id), Utc::now())
    }

    fn check_quota(
        &self,
        id: &str,
        reserve_lock: bool,
        force: bool,
    ) -> Result<Worker<QuotaSample>> {
        let quota_app = self.app.for_wrap_quota();
        let id = id.to_owned();
        Worker::start(move |cancelled| {
            let lock = quota_app.lock_wrap_refresh(|| cancelled.load(SeqCst))?;
            let groups = quota_app.read_wrap_quota(&lock, &id, Utc::now(), cancelled, force);
            Ok(QuotaSample {
                lock: reserve_lock.then_some(lock),
                groups,
            })
        })
    }

    fn post_drain(&self, rotation: &Rotation) -> Result<Option<QuotaSample>> {
        if self.term.quitting() {
            return Ok(None);
        }
        if rotation.skip_post_drain_quota || self.cfg.model.is_none() {
            return Ok(Some(QuotaSample {
                lock: None,
                groups: Ok(Vec::new()),
            }));
        }
        self.check_quota(&rotation.expected, true, false)?
            .wait(self.term)
    }

    fn confirm_target(&self, rotation: &Rotation, groups: Result<Vec<ModelQuota>>) -> Result<bool> {
        if rotation.skip_post_drain_quota || self.cfg.model.is_none() {
            return Ok(self
                .app
                .load_registry()?
                .find(&rotation.target_id)
                .is_some()
                && (!self.cfg.auto_restart || !self.account_suspended(&rotation.target_id)));
        }
        let Some(family) = self.cfg.model else {
            return Ok(false);
        };
        let decision =
            groups.and_then(|groups| self.quota_decision(family, &rotation.expected, &groups));
        let message = match decision {
            Ok(ModelAutoDecision::Switch { target_id, .. }) if target_id == rotation.target_id => {
                return Ok(true);
            }
            Ok(ModelAutoDecision::Switch { .. }) => {
                "eligible account changed after drain; keeping the current login".into()
            }
            Ok(ModelAutoDecision::Hold(reason)) => reason,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConcurrentChange | ErrorKind::RecoveryRequired
                ) =>
            {
                return Err(error);
            }
            Err(error) => format!(
                "could not confirm quota after drain: {}; keeping the current login",
                error.message()
            ),
        };
        self.term.status(&message);
        Ok(false)
    }

    fn switch(
        &self,
        lock: &LoginLock,
        target: &str,
        expected: Option<&str>,
    ) -> Result<Option<String>> {
        let result = self.app.switch_for_wrap(
            lock,
            target,
            expected.is_some() && (self.cfg.model.is_some() || self.cfg.auto_restart),
            WrapSwitchGuard {
                expected_live: expected,
                cancelled: &self.term.quit,
            },
        );
        let outcome = match result {
            Err(error) if self.term.quitting() && error.kind() == ErrorKind::Refused => {
                return Ok(None);
            }
            result => result?,
        };
        let alias = &outcome.account.alias;
        let mut warnings = outcome.warnings;
        if !outcome.already_active
            && let Some(warning) = self.app.clear_endpoint_after_account_switch(alias)
        {
            warnings.push(warning);
        }
        if !self.cfg.quiet {
            if let Some(notice) = outcome.policy_notice {
                self.term.status(notice);
            }
            for warning in warnings.iter().filter(|w| *w != RESTART_NOTICE) {
                self.term.status(warning);
            }
        }
        if expected.is_some() {
            self.term.status(&format!("switched to {alias}"));
        } else if !self.cfg.quiet {
            self.term
                .status(&format!("activated {alias} before launch"));
        }
        Ok(Some(outcome.account.id))
    }
}

struct QuotaSample {
    lock: Option<StateLock>,
    groups: Result<Vec<ModelQuota>>,
}

struct Worker<T> {
    cancelled: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<T>>>,
}

impl<T: Send + 'static> Worker<T> {
    fn start(operation: impl FnOnce(&AtomicBool) -> Result<T> + Send + 'static) -> Result<Self> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = cancelled.clone();
        let handle = thread::Builder::new()
            .spawn(move || operation(&cancel))
            .map_err(|e| Error::io("starting supervisor worker", e))?;
        Ok(Self {
            cancelled,
            handle: Some(handle),
        })
    }

    fn try_result(&mut self) -> Option<Result<T>> {
        if !self.handle.as_ref()?.is_finished() {
            return None;
        }
        let handle = self.handle.take()?;
        Some(
            handle
                .join()
                .unwrap_or_else(|_| Err(Error::backend("supervisor worker failed"))),
        )
    }

    fn cancel(&self) {
        self.cancelled.store(true, SeqCst);
    }

    fn wait(mut self, term: &Terminal) -> Result<Option<T>> {
        while !term.quitting() {
            if let Some(result) = self.try_result() {
                return result.map(Some);
            }
            thread::sleep(TICK);
        }
        Ok(None)
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.cancelled.store(true, SeqCst);
        if let Some(handle) = self.handle.take() {
            let start = Instant::now();
            while !handle.is_finished() && start.elapsed() < Duration::from_millis(300) {
                thread::sleep(TICK);
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

fn probe_version(bin: &Path, cancelled: &AtomicBool) -> Compat {
    let limits = RunLimits {
        timeout: Duration::from_secs(2),
        max_bytes: 4096,
    };
    Compat::assess(
        run_with_args_until(bin, &["--version"], &limits, cancelled)
            .map_err(|e| e.to_string())
            .and_then(|out| {
                parse_version(&out.stdout)
                    .ok_or_else(|| "could not parse `agy --version` output".into())
            }),
    )
}
