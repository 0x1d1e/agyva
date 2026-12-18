//! Real CLI and PTY coverage, with saved synthetic logins and a fake `agy`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agyva::agy::credentials::parse_credential;
use agyva::paths::{AgyPaths, Dirs};
use agyva::testing::credential;
use common::{ALICE, BOB, id_of};

type Identity = (&'static str, &'static str, &'static str);

struct Sandbox {
    root: tempfile::TempDir,
    dirs: Dirs,
    native: AgyPaths,
    bin: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dirs = Dirs::under(root.path());
        let native = AgyPaths {
            home: root.path().join("agyhome"),
        };
        fs::create_dir(&native.home).unwrap();
        Self {
            bin: root.path().join("agy"),
            root,
            dirs,
            native,
        }
    }

    fn path(&self, file: &str) -> PathBuf {
        self.root.path().join(file)
    }

    fn login(&self, who: Identity) {
        fs::write(self.native.token_file(), credential(who.0, who.1, who.2)).unwrap();
    }

    fn assert_login(&self, who: Identity) {
        let raw = fs::read(self.native.token_file()).unwrap();
        assert_eq!(parse_credential(&raw).unwrap().account_id(), id_of(who));
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agyva"));
        cmd.current_dir(self.root.path());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGYVA_") {
                cmd.env_remove(key);
            }
        }
        cmd.env("AGYVA_AGY_BIN", &self.bin)
            .env("AGYVA_BACKEND", "file")
            .env("AGYVA_CONFIG_DIR", &self.dirs.config)
            .env("AGYVA_STATE_DIR", &self.dirs.state)
            .env("AGYVA_CACHE_DIR", &self.dirs.cache)
            .env("AGYVA_AGY_HOME", &self.native.home)
            .env("AGYVA_PASSPHRASE", "synthetic-passphrase")
            .env("AGYVA_VAULT_KEY", "passphrase")
            .env("AGYVA_UPDATE_CHECK", "0")
            .env("WRAP_TEST_ROOT", self.root.path())
            .arg("--quiet");
        cmd
    }
}

#[test]
fn refuses_without_tty_or_unix_supervision_before_activation_or_launch() {
    let s = Sandbox::new();
    s.login(ALICE);
    let result = s
        .command()
        .args(["wrap", "--account", "bob"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert!(
        stderr.contains("requires an interactive terminal"),
        "{stderr}"
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    assert!(stderr.contains("requires Linux or macOS"), "{stderr}");
    assert!(!result.status.success());
    s.assert_login(ALICE);
    assert!(!s.dirs.lock_file().exists());
    assert!(!s.dirs.vault_meta_file().exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use agyva::agy::sessions::SessionScan;
    use agyva::config::Config;
    use agyva::core::app::App;
    use agyva::core::health::{AccountHealth, HealthRecord, HealthSource};
    use agyva::core::quota_cache::{CacheEntry, CachedQuota};
    use agyva::paths::Env;
    use agyva::storage::lock::StateLock;
    use chrono::Utc;
    use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, kill_process};
    use std::io::{self, Read, Write};
    use std::os::fd::RawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::thread;
    use std::time::{Duration, Instant};

    const LIMIT: Duration = Duration::from_secs(8);
    const TICK: Duration = Duration::from_millis(10);
    const SWITCH: &[u8] = b"\x1ds";
    const QUIT: &[u8] = b"\x1dq";

    const FAKE: &str = r#"#!/bin/sh
set -eu
cd "$WRAP_TEST_ROOT"
case "${1:-}" in
    --version) printf 'agy 1.5.9\n'; exit 0 ;;
    -p)
        printf '%s\n' "$$" >> usage.log
        if [ -f sleep-usage ]; then
            sleep 30 &
            printf '%s\n' "$!" > usage-helper
            wait
        fi
        if [ -f fail-usage ]; then
            printf 'synthetic usage error\n' >&2
            exit 1
        fi
        if [ -f suspend-usage ]; then
            printf 'PERMISSION_DENIED: this account has been disabled for violating the Terms of Service\n' >&2
            exit 1
        fi
        cat quota.json
        exit 0 ;;
esac
{
    printf 'launch|passphrase=%s' "${AGYVA_PASSPHRASE-unset}"
    for arg in "$@"; do printf '|%s' "$arg"; done
    printf '\n'
} >> launches
printf '%s\n' "$$" > interactive-pid
if [ -f no-read ]; then stty raw -echo; fi
printf 'READY\n'
if [ -f ignore-term ]; then trap '' TERM; fi
if [ -f exit-now ]; then
    if [ -f closed-stdio ]; then
        (trap '' HUP; exec sleep 30) </dev/null >/dev/null 2>&1 &
        printf '%s\n' "$!" > child-helper
    fi
    exit 7
fi
if [ -f no-read ]; then
    if [ -f flood-output ]; then exec yes payload; fi
    exec sleep 30
fi
case "$(wc -l < launches | tr -d ' ')" in
    1) ;;
    *) [ ! -f exit-on-restart ] || exit 9 ;;
esac
while IFS= read -r input; do
    if [ "$input" = /exit ]; then
        printf 'DRAIN\n'
        if [ -f hold-drain ]; then exec sleep 30; fi
        if [ -f quota-after-drain ]; then mv quota-after-drain quota.json; fi
        if [ -f slow-after-drain ]; then touch sleep-usage; fi
        exit 0
    fi
    printf 'RECEIVED %s\n' "$input"
done
"#;

    impl Sandbox {
        fn ready(accounts: &[Identity]) -> Self {
            let s = Self::new();
            fs::write(&s.bin, FAKE).unwrap();
            fs::set_permissions(&s.bin, fs::Permissions::from_mode(0o755)).unwrap();
            for account in accounts {
                s.login(*account);
                let r = s
                    .command()
                    .args(["add", "--alias", account.2])
                    .output()
                    .unwrap();
                assert!(
                    r.status.success(),
                    "add: {}",
                    String::from_utf8_lossy(&r.stderr)
                );
                s.seed(*account, 0.9);
            }
            s.put("quota.json", common::fake_agy::usage_json(0.05, 0.1));
            s
        }

        fn put(&self, path: &str, value: impl AsRef<[u8]>) {
            fs::write(self.path(path), value).unwrap();
        }

        fn seed(&self, who: Identity, fraction: f64) {
            let now = Utc::now();
            let groups = agyva::agy::usage_parse::parse_usage(
                &common::fake_agy::usage_json(fraction, fraction),
                now,
            )
            .unwrap()
            .groups;
            let app = App::new(
                self.dirs.clone(),
                self.native.clone(),
                Env::default(),
                Config::default(),
            )
            .with_session_scan(SessionScan::PresenceOnly);
            app.quota_cache()
                .update(|cache| {
                    cache.accounts.insert(
                        id_of(who),
                        CacheEntry {
                            quota: Some(CachedQuota {
                                groups,
                                observed_at: now,
                            }),
                            health: Some(HealthRecord {
                                state: AccountHealth::Healthy,
                                source: HealthSource::AgyUsageCommand,
                                observed_at: Some(now),
                                evidence: "synthetic".into(),
                            }),
                            ..Default::default()
                        },
                    );
                })
                .unwrap();
        }

        fn suspend(&self, who: Identity) {
            let app = App::new(
                self.dirs.clone(),
                self.native.clone(),
                Env::default(),
                Config::default(),
            )
            .with_session_scan(SessionScan::PresenceOnly);
            app.suspended_markers()
                .mark(&id_of(who), Utc::now())
                .unwrap();
        }

        fn is_suspended(&self, who: Identity) -> bool {
            let app = App::new(
                self.dirs.clone(),
                self.native.clone(),
                Env::default(),
                Config::default(),
            )
            .with_session_scan(SessionScan::PresenceOnly);
            app.suspended_markers().get(&id_of(who)).is_some()
        }

        fn wrap(&self, args: &[&str]) -> Pty {
            let mut command = self.command();
            command.arg("wrap").args(args);
            Pty::spawn(&command, self.root.path())
        }

        fn launches(&self) -> Vec<String> {
            fs::read_to_string(self.path("launches"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn registry_active(&self) -> String {
            agyva::core::registry::Registry::load(&self.dirs.registry_file())
                .unwrap()
                .active
                .unwrap()
        }
    }

    struct MasterFd(RawFd);
    impl filedescriptor::AsRawFileDescriptor for MasterFd {
        fn as_raw_file_descriptor(&self) -> RawFd {
            self.0
        }
    }

    struct Pty {
        child: Box<dyn Child + Send + Sync>,
        master: fs::File,
        seen: Vec<u8>,
        reaped: bool,
    }

    impl Pty {
        fn spawn(command: &Command, cwd: &Path) -> Self {
            let pair = native_pty_system().openpty(PtySize::default()).unwrap();
            let master =
                filedescriptor::FileDescriptor::dup(&MasterFd(pair.master.as_raw_fd().unwrap()))
                    .unwrap()
                    .as_file()
                    .unwrap();
            fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
            let mut builder = CommandBuilder::new(command.get_program());
            builder.cwd(cwd);
            builder.args(command.get_args());
            for (key, value) in command.get_envs() {
                if let Some(value) = value {
                    builder.env(key, value);
                } else {
                    builder.env_remove(key);
                }
            }
            let child = pair.slave.spawn_command(builder).unwrap();
            drop(pair);
            Self {
                child,
                master,
                seen: Vec::new(),
                reaped: false,
            }
        }

        fn send(&mut self, mut bytes: &[u8]) {
            let start = Instant::now();
            while !bytes.is_empty() {
                assert!(start.elapsed() < LIMIT, "outer PTY input stayed blocked");
                match self.master.write(bytes) {
                    Ok(n) => bytes = &bytes[n..],
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                    Err(e) => panic!("outer PTY write: {e}"),
                }
            }
        }

        /// Best effort: the wrapper may already be gone (closed PTY slave).
        fn try_send(&mut self, mut bytes: &[u8]) {
            let start = Instant::now();
            while !bytes.is_empty() && start.elapsed() < LIMIT {
                match self.master.write(bytes) {
                    Ok(n) => bytes = &bytes[n..],
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                    Err(_) => return,
                }
            }
        }

        fn sample(&mut self) {
            let mut buf = [0; 4096];
            for _ in 0..16 {
                match self.master.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if self.seen.len() > 512 * 1024 {
                            self.seen.drain(..256 * 1024);
                        }
                        self.seen.extend_from_slice(&buf[..n]);
                    }
                    Ok(_) => break,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.raw_os_error() == Some(Errno::IO.raw_os_error()) =>
                    {
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("outer PTY read: {e}"),
                }
            }
        }

        fn until(&mut self, text: &str) {
            let start = Instant::now();
            loop {
                self.sample();
                if let Some(at) = self
                    .seen
                    .windows(text.len())
                    .position(|w| w == text.as_bytes())
                {
                    self.seen.drain(..at + text.len());
                    return;
                }
                assert!(
                    start.elapsed() < LIMIT,
                    "missing {text:?} in {}",
                    String::from_utf8_lossy(&self.seen)
                );
                thread::sleep(TICK);
            }
        }

        /// Sample until `text` appears somewhere in the output, without
        /// consuming it, so later assertions can still count it.
        fn expect(&mut self, text: &str) {
            let start = Instant::now();
            loop {
                self.sample();
                if self.seen.windows(text.len()).any(|w| w == text.as_bytes()) {
                    return;
                }
                assert!(
                    start.elapsed() < LIMIT,
                    "missing {text:?} in {}",
                    String::from_utf8_lossy(&self.seen)
                );
                thread::sleep(TICK);
            }
        }

        fn occurrences(&self, text: &str) -> usize {
            self.seen
                .windows(text.len())
                .filter(|w| *w == text.as_bytes())
                .count()
        }

        fn wait(&mut self) -> u32 {
            let start = Instant::now();
            loop {
                self.sample();
                if let Some(status) = self.child.try_wait().unwrap() {
                    self.reaped = true;
                    return status.exit_code();
                }
                assert!(
                    start.elapsed() < LIMIT,
                    "wrapper did not exit: {}",
                    String::from_utf8_lossy(&self.seen)
                );
                thread::sleep(TICK);
            }
        }
    }

    impl Drop for Pty {
        fn drop(&mut self) {
            if !self.reaped {
                if let Some(pid) = self
                    .child
                    .process_id()
                    .and_then(|pid| Pid::from_raw(pid as i32))
                {
                    let _ = kill_process(pid, Signal::TERM);
                }
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(3) {
                    self.sample();
                    if let Ok(Some(_)) = self.child.try_wait() {
                        return;
                    }
                    thread::sleep(TICK);
                }
                let _ = self.child.kill();
            }
        }
    }

    #[test]
    fn advisory_poll_never_restarts_and_fresh_hold_or_error_keeps_the_child() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        let mut p = s.wrap(&["--model", "gemini", "--poll-secs", "1"]);
        p.until("READY");
        p.until("remaining is 5.0%");
        thread::sleep(Duration::from_millis(200));
        assert_eq!(s.launches().len(), 1);
        s.assert_login(ALICE);

        s.put("quota.json", common::fake_agy::usage_json(0.9, 0.9));
        p.send(SWITCH);
        p.until("remaining is 90.0%; not switching");
        s.put("fail-usage", "");
        p.send(SWITCH);
        p.until("agy exited with status 1");
        p.send(b"still here\r");
        p.until("RECEIVED still here");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(s.launches().len(), 1);
        s.assert_login(ALICE);
    }

    #[test]
    fn suspended_account_stops_background_polls_and_confirmation_polls_once() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.put("suspend-usage", "");
        let mut p = s.wrap(&["--model", "gemini", "--poll-secs", "1"]);
        p.until("READY");
        p.until("polling paused");
        let first = usage_calls(&s);
        assert_eq!(first, 1);
        thread::sleep(Duration::from_millis(2_200));
        assert_eq!(usage_calls(&s), first, "suspended account was polled again");

        // Ctrl+] then s still checks exactly once.
        p.send(SWITCH);
        wait_usage(&s, first + 1);
        thread::sleep(Duration::from_millis(1_200));
        assert_eq!(
            usage_calls(&s),
            first + 1,
            "confirmation must poll exactly once"
        );
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
    }

    #[test]
    fn persisted_suspension_skips_the_first_poll_and_notes_once() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.suspend(ALICE);
        let mut p = s.wrap(&["--model", "gemini", "--poll-secs", "1"]);
        p.expect("READY");
        p.expect("polling paused");
        thread::sleep(Duration::from_millis(2_200));
        p.sample();
        assert_eq!(
            usage_calls(&s),
            0,
            "a known suspended account must not be polled after a restart"
        );
        assert_eq!(
            p.occurrences("polling paused"),
            1,
            "the pause must be noted exactly once"
        );

        // Ctrl+] then s forces one check; a healthy sample clears the marker,
        // so background polling resumes instead of staying paused.
        s.put("quota.json", common::fake_agy::usage_json(0.9, 0.9));
        p.send(SWITCH);
        wait_usage(&s, 1);
        p.until("remaining is 90.0%; not switching");
        wait_usage(&s, 2);
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
    }

    #[test]
    fn forced_confirmation_clears_the_suspension_and_resumes_polling() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.suspend(ALICE);
        s.put("quota.json", common::fake_agy::usage_json(0.9, 0.9));
        let mut p = s.wrap(&["--model", "gemini", "--poll-secs", "1"]);
        p.expect("READY");
        p.expect("polling paused");
        assert_eq!(usage_calls(&s), 0, "a suspended account is not polled");
        assert!(s.is_suspended(ALICE), "the marker was seeded");

        // Ctrl+] then s must force the check, clear the marker on healthy
        // quota, and let the background poll run again.
        p.send(SWITCH);
        wait_usage(&s, 1);
        let start = Instant::now();
        while s.is_suspended(ALICE) {
            assert!(
                start.elapsed() < LIMIT,
                "the suspension marker survived the forced poll"
            );
            thread::sleep(TICK);
        }
        wait_usage(&s, 2);
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
    }

    #[test]
    fn wrap_poll_records_quota_cache_and_history() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        let mut p = s.wrap(&["--model", "gemini", "--poll-secs", "1"]);
        p.until("READY");
        p.until("remaining is 5.0%");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        let id = id_of(ALICE);
        let cache = agyva::core::quota_cache::QuotaCache::new(&s.dirs).load();
        let entry = cache.accounts.get(&id).expect("quota cache entry");
        assert_eq!(entry.health.as_ref().unwrap().state, AccountHealth::Healthy);
        assert!(
            entry.last_successful_update.is_some(),
            "a successful wrap poll is recorded in the cache"
        );
        let history = agyva::core::quota_history::QuotaHistory::new(&s.dirs).load();
        assert!(
            history.accounts.contains_key(&id),
            "a successful wrap poll is recorded in the quota history"
        );
    }

    fn usage_calls(s: &Sandbox) -> usize {
        fs::read_to_string(s.path("usage.log"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn wait_usage(s: &Sandbox, want: usize) {
        let start = Instant::now();
        while usage_calls(s) < want {
            assert!(start.elapsed() < LIMIT, "usage count stayed below {want}");
            thread::sleep(TICK);
        }
    }

    #[test]
    fn confirmed_quota_switch_reads_again_after_drain() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.put("quota-after-drain", common::fake_agy::usage_json(0.8, 0.8));
        let mut p = s.wrap(&["--model", "gemini"]);
        p.until("READY");
        p.send(SWITCH);
        p.until("DRAIN");
        p.until("remaining is 80.0%; not switching");
        p.until("READY");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(
            fs::read_to_string(s.path("usage.log"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert_eq!(s.launches().len(), 2);
        s.assert_login(ALICE);
    }

    #[test]
    fn quota_confirmation_keeps_the_candidate_selected_before_drain() {
        let s = Sandbox::ready(&[BOB, common::CAROL, ALICE]);
        s.seed(common::CAROL, 0.5);
        s.put("hold-drain", "");
        let mut p = s.wrap(&["--model", "gemini", "--drain-timeout-secs", "1"]);
        p.until("READY");
        p.send(SWITCH);
        p.until("DRAIN");
        s.seed(BOB, 0.01);
        p.until("eligible account changed after drain");
        p.until("READY");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        s.assert_login(ALICE);
    }

    #[test]
    fn quota_rotation_uses_fresh_args_and_ignores_shared_conversation_cache() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.put("exit-on-restart", "");
        let cache = s.native.home.join("cache");
        fs::create_dir(&cache).unwrap();
        let cache = cache.join("last_conversations.json");
        let mut p = s.wrap(&[
            "--model",
            "gemini",
            "--",
            "-r=old",
            "--continue=true",
            "--conversation",
            "explicit",
            "other",
            "--",
            "-c",
            "literal",
        ]);
        p.until("READY");
        // A separate writer updates the per-workspace cache during this child.
        fs::write(
            cache,
            serde_json::json!({s.root.path().to_string_lossy(): "unrelated-private-conversation"})
                .to_string(),
        )
        .unwrap();
        p.send(SWITCH);
        assert_eq!(p.wait(), 9);
        let launches = s.launches();
        assert_eq!(
            launches,
            [
                "launch|passphrase=unset|-r=old|--continue=true|--conversation|explicit|other|--|-c|literal",
                "launch|passphrase=unset|other|--|-c|literal",
            ]
        );
        s.assert_login(BOB);
        assert_eq!(s.registry_active(), id_of(BOB));
    }

    #[test]
    fn unrelated_resume_failure_preserves_status_without_retry() {
        let s = Sandbox::ready(&[ALICE]);
        s.put("exit-now", "");
        let mut p = s.wrap(&["--", "--resume", "old", "--", "opaque"]);
        assert_eq!(p.wait(), 7);
        assert_eq!(
            s.launches(),
            ["launch|passphrase=unset|--resume|old|--|opaque"]
        );
    }

    #[test]
    fn manual_confirmation_switches_to_the_previous_account() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        let mut p = s.wrap(&[]);
        p.until("READY");
        p.send(SWITCH);
        p.until("DRAIN");
        p.until("READY");
        s.assert_login(BOB);
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(s.launches().len(), 2);
    }

    #[test]
    fn no_alternate_keeps_the_interactive_child() {
        let s = Sandbox::ready(&[ALICE]);
        let mut p = s.wrap(&[]);
        p.until("READY");
        p.send(SWITCH);
        p.until("no alternate account available");
        p.send(b"hello\r");
        p.until("RECEIVED hello");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(s.launches().len(), 1);
    }

    #[test]
    fn unknown_startup_and_observed_external_drift_disable_rotation() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        fs::remove_file(s.native.token_file()).unwrap();
        let mut p = s.wrap(&[]);
        p.until("READY");
        s.login(ALICE);
        p.send(SWITCH);
        p.until("switch disabled for this session");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        s.assert_login(ALICE);
        assert_eq!(s.launches().len(), 1);

        s.login(BOB);
        let mut p = s.wrap(&[]);
        p.until("READY");
        s.login(ALICE);
        p.send(SWITCH);
        p.until("switch disabled for this session");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(s.launches().len(), 2);

        let mut p = s.wrap(&["--model", "gemini", "--poll-secs", "1"]);
        p.until("READY");
        p.until("remaining is 5.0%");
        s.login(BOB);
        p.until("switching is disabled for this session");
        s.login(ALICE);
        p.send(SWITCH);
        p.until("switch disabled for this session");
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(s.launches().len(), 3);
        s.assert_login(ALICE);
    }

    #[test]
    fn initial_account_is_explicit() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.assert_login(ALICE);
        let mut p = s.wrap(&["--account", "bob"]);
        p.until("READY");
        s.assert_login(BOB);
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
    }

    #[test]
    fn auto_restart_switches_on_pty_quota_banner_and_avoids_ping_pong() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        fs::write(
            &s.bin,
            r#"#!/bin/sh
set -eu
cd "$WRAP_TEST_ROOT"
if [ "${1:-}" = --version ]; then printf 'agy 1.5.9\n'; exit 0; fi
printf 'launch\n' >> launches
n=$(wc -l < launches | tr -d ' ')
printf 'READY-%s\n' "$n"
printf '\033[33m⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h34m49s.\033[0m\n'
while IFS= read -r input; do
    if [ "$input" = /exit ]; then
        printf 'DRAIN-%s\n' "$n"
        exit 0
    fi
done
"#,
        )
        .unwrap();
        fs::set_permissions(&s.bin, fs::Permissions::from_mode(0o755)).unwrap();

        let mut p = s.wrap(&["--auto-restart"]);
        p.until("READY-1");
        p.until("auto-switching accounts");
        p.until("DRAIN-1");
        p.until("switched to bob");
        p.until("READY-2");
        p.until("no alternate account is available");
        s.assert_login(BOB);
        assert_eq!(s.launches().len(), 2);
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        s.assert_login(BOB);
    }

    #[test]
    fn auto_restart_with_model_switches_automatically_on_low_quota_poll() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.put("exit-on-restart", "");
        let mut p = s.wrap(&["--model", "gemini", "--poll-secs", "1", "--auto-restart"]);
        p.until("READY");
        p.until("auto-switching accounts");
        p.until("DRAIN");
        p.until("switched to bob");
        assert_eq!(p.wait(), 9);
        s.assert_login(BOB);
        assert_eq!(s.launches().len(), 2);
    }

    #[test]
    fn quit_lets_a_cooperative_child_flush_on_sigterm() {
        let s = Sandbox::ready(&[ALICE]);
        fs::write(
            &s.bin,
            r#"#!/bin/sh
set -eu
cd "$WRAP_TEST_ROOT"
if [ "${1:-}" = --version ]; then printf 'agy 1.5.9\n'; exit 0; fi
printf '%s\n' "$$" > interactive-pid
trap 'printf "TERM\n" > graceful-marker; exit 0' TERM
printf 'READY\n'
while :; do sleep 1; done
"#,
        )
        .unwrap();
        fs::set_permissions(&s.bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mut p = s.wrap(&[]);
        p.until("READY");
        let child = wait_pid(&s.path("interactive-pid"));
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(
            fs::read_to_string(s.path("graceful-marker"))
                .unwrap()
                .trim(),
            "TERM"
        );
        assert_stopped(child);
    }

    #[test]
    fn quit_after_launch_before_ready_leaves_no_child_behind() {
        let s = Sandbox::ready(&[ALICE]);
        // Hold READY until the test releases it, so the quit lands after the
        // launch is observable but while the wrapper is still starting up.
        fs::write(
            &s.bin,
            r#"#!/bin/sh
set -eu
cd "$WRAP_TEST_ROOT"
if [ "${1:-}" = --version ]; then printf 'agy 1.5.9\n'; exit 0; fi
printf '%s\n' "$$" > interactive-pid
while [ ! -f allow-ready ]; do sleep 1; done
printf 'READY\n'
while :; do sleep 1; done
"#,
        )
        .unwrap();
        fs::set_permissions(&s.bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mut p = s.wrap(&[]);
        let child = wait_pid(&s.path("interactive-pid"));
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_stopped(child);
    }

    #[test]
    fn quit_wins_over_queued_switch_and_blocked_pty_input_and_output() {
        for flood_output in [false, true] {
            let s = Sandbox::ready(&[BOB, ALICE]);
            s.put("no-read", "");
            s.put("ignore-term", "");
            if flood_output {
                s.put("flood-output", "");
            }
            let mut p = s.wrap(&[]);
            p.until("READY");
            let child = wait_pid(&s.path("interactive-pid"));
            p.send(&vec![b'a'; 96 * 1024]);
            thread::sleep(Duration::from_millis(150));
            p.send(b"\x1ds\x1dq");
            thread::sleep(Duration::from_millis(150));
            assert_eq!(p.wait(), 0);
            assert_stopped(child);
            s.assert_login(ALICE);
            assert_eq!(s.launches().len(), 1);
        }
    }

    #[test]
    fn quit_interrupts_huge_drain_timeout_and_login_lock_wait() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        s.put("hold-drain", "");
        let mut p = s.wrap(&["--drain-timeout-secs", "18446744073709551615"]);
        p.until("READY");
        p.send(SWITCH);
        p.until("DRAIN");
        let supervisor = Pid::from_raw(p.child.process_id().unwrap() as i32).unwrap();
        kill_process(supervisor, Signal::TERM).unwrap();
        assert_eq!(p.wait(), 0);
        assert_eq!(s.launches().len(), 1);
        s.assert_login(ALICE);

        fs::remove_file(s.path("hold-drain")).unwrap();
        let mut p = s.wrap(&[]);
        p.until("READY");
        let _lock = StateLock::acquire(&s.dirs.lock_file(), Duration::ZERO).unwrap();
        p.send(SWITCH);
        p.until("DRAIN");
        thread::sleep(Duration::from_millis(150));
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_eq!(s.launches().len(), 2);
        s.assert_login(ALICE);
    }

    fn wait_pid(path: &Path) -> Pid {
        let start = Instant::now();
        loop {
            if let Some(pid) = fs::read_to_string(path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .and_then(Pid::from_raw)
            {
                return pid;
            }
            assert!(start.elapsed() < LIMIT, "missing PID file {path:?}");
            thread::sleep(TICK);
        }
    }

    fn assert_stopped(pid: Pid) {
        let start = Instant::now();
        loop {
            if rustix::process::test_kill_process(pid) == Err(Errno::SRCH) {
                return;
            }
            let mut sys = sysinfo::System::new();
            sys.refresh_processes(
                sysinfo::ProcessesToUpdate::Some(&[
                    sysinfo::Pid::from_u32(pid.as_raw_pid() as u32),
                ]),
                true,
            );
            if sys
                .process(sysinfo::Pid::from_u32(pid.as_raw_pid() as u32))
                .is_none_or(|p| p.status() == sysinfo::ProcessStatus::Zombie)
            {
                return;
            }
            if start.elapsed() >= Duration::from_secs(2) {
                let _ = kill_process(pid, Signal::KILL);
                panic!("process {pid:?} survived shutdown");
            }
            thread::sleep(TICK);
        }
    }

    #[test]
    fn quit_cancels_slow_production_quota_and_its_helpers() {
        for after_drain in [false, true] {
            let s = Sandbox::ready(&[BOB, ALICE]);
            s.put(
                if after_drain {
                    "slow-after-drain"
                } else {
                    "sleep-usage"
                },
                "",
            );
            let mut p = s.wrap(&["--model", "gemini"]);
            p.until("READY");
            p.send(SWITCH);
            if after_drain {
                p.until("DRAIN");
            }
            let helper = wait_pid(&s.path("usage-helper"));
            let usage = fs::read_to_string(s.path("usage.log")).unwrap();
            assert_eq!(usage.lines().count(), if after_drain { 2 } else { 1 });
            let worker = Pid::from_raw(usage.lines().last().unwrap().parse().unwrap()).unwrap();
            p.send(QUIT);
            assert_eq!(p.wait(), 0);
            assert_stopped(worker);
            assert_stopped(helper);
            assert_eq!(s.launches().len(), 1);
            s.assert_login(ALICE);
        }
    }

    #[test]
    fn quit_after_drain_never_leaves_an_abandoned_switch() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        let mut p = s.wrap(&[]);
        p.until("READY");
        p.send(SWITCH);
        p.until("DRAIN");
        // The switch runs after the drain; the quit races it on purpose. The
        // assertion is the either-or invariant: finished consistently or
        // rolled back, never abandoned.
        p.try_send(QUIT);
        assert_eq!(p.wait(), 0);
        assert!(
            !s.dirs.journal_dir().join("pending.json").exists(),
            "a pending journal survived the quit"
        );
        let live = parse_credential(&fs::read(s.native.token_file()).unwrap())
            .unwrap()
            .account_id();
        assert!(
            live == id_of(ALICE) || live == id_of(BOB),
            "unexpected login"
        );
        assert_eq!(
            s.registry_active(),
            live,
            "registry disagrees with agy's login"
        );
        let launches = s.launches().len();
        assert!(launches <= 2, "unexpected launches: {launches}");
        if launches == 2 {
            assert_eq!(live, id_of(BOB), "a restart requires a completed switch");
        }
    }

    #[test]
    fn quit_queued_behind_a_switch_leaves_no_journal_or_credential_change() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        let mut p = s.wrap(&[]);
        p.until("READY");
        p.send(b"\x1ds\x1dq");
        assert_eq!(p.wait(), 0);
        assert!(!s.dirs.journal_dir().join("pending.json").exists());
        s.assert_login(ALICE);
        assert_eq!(s.registry_active(), id_of(ALICE));
        assert_eq!(s.launches().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_rotation_if_a_separate_group_keeps_the_slave_open() {
        let s = Sandbox::ready(&[BOB, ALICE]);
        fs::write(
            &s.bin,
            r#"#!/bin/bash
set -eu
cd "$WRAP_TEST_ROOT"
if [ "${1:-}" = --version ]; then printf 'agy 1.5.9\n'; exit 0; fi
set -m
(trap '' HUP; exec sleep 30) <&0 >&1 2>&2 &
printf '%s\n' "$!" > escaped-helper
printf 'READY\n'
IFS= read -r line
[ "$line" = /exit ]
"#,
        )
        .unwrap();
        let mut p = s.wrap(&[]);
        p.until("READY");
        let helper = wait_pid(&s.path("escaped-helper"));
        p.send(SWITCH);
        let code = p.wait();
        let _ = kill_process(helper, Signal::KILL);
        assert_eq!(code, 1);
        assert!(
            String::from_utf8_lossy(&p.seen)
                .contains("could not confirm agy and its terminal closed"),
            "seen: {}",
            String::from_utf8_lossy(&p.seen)
        );
        s.assert_login(ALICE);
    }

    #[test]
    fn quit_kills_a_same_group_helper_that_ignores_sigterm_and_closed_stdio() {
        let s = Sandbox::ready(&[ALICE]);
        fs::write(
            &s.bin,
            r#"#!/bin/sh
set -eu
cd "$WRAP_TEST_ROOT"
if [ "${1:-}" = --version ]; then printf 'agy 1.5.9\n'; exit 0; fi
(trap '' TERM HUP; exec sleep 30) </dev/null >/dev/null 2>&1 &
printf '%s\n' "$!" > stubborn-helper
printf 'READY\n'
while :; do sleep 1; done
"#,
        )
        .unwrap();
        fs::set_permissions(&s.bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mut p = s.wrap(&[]);
        p.until("READY");
        let helper = wait_pid(&s.path("stubborn-helper"));
        p.send(QUIT);
        assert_eq!(p.wait(), 0);
        assert_stopped(helper);
        s.assert_login(ALICE);
    }

    #[test]
    fn natural_child_exit_cleans_up_same_group_even_with_all_stdio_closed() {
        let s = Sandbox::ready(&[ALICE]);
        s.put("exit-now", "");
        s.put("closed-stdio", "");
        let mut p = s.wrap(&[]);
        assert_eq!(p.wait(), 7);
        assert_stopped(wait_pid(&s.path("child-helper")));
    }
}
