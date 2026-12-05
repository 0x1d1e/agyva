use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
use std::sync::mpsc::TrySendError;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use filedescriptor::{AsRawFileDescriptor, FileDescriptor};
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, getpgid, getsid, kill_process, kill_process_group,
    test_kill_process_group, waitid,
};
use rustix::termios::{tcgetpgrp, tcgetwinsize, tcsetwinsize};

use super::terminal::{TICK, Terminal, join_until};
use crate::core::error::{Error, Result};

const KILL_WAIT: Duration = Duration::from_secs(2);
const TERM_WAIT: Duration = Duration::from_secs(1);
const SESSION_WAIT: Duration = Duration::from_millis(100);

struct MasterFd(RawFd);

impl AsRawFileDescriptor for MasterFd {
    fn as_raw_file_descriptor(&self) -> RawFd {
        self.0
    }
}

struct Relay {
    eof: AtomicBool,
    closing: AtomicBool,
    done: AtomicBool,
    quota_hit: AtomicBool,
    control: AtomicU8,
    foreground: Mutex<OtherForeground>,
}

#[derive(Default)]
struct OtherForeground {
    groups: Vec<Pid>,
    overflow: bool,
}

/// What the caller can vouch for about a process group before trusting an
/// `EPERM` answer from `kill(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupEvidence {
    /// The caller verified this is our group and its leader has exited.
    LeaderExited,
    /// Per-member state is unknown, so `EPERM` may mean a live foreign group.
    Unknown,
}

/// XNU skips zombie members and answers `EPERM` when a group has no live
/// member left, so `SRCH` is not the only "gone" answer. A live group owned
/// by another uid answers `EPERM` too, so that answer only counts as gone
/// with evidence that the leader has exited.
fn group_is_gone(result: rustix::io::Result<()>, evidence: GroupEvidence) -> bool {
    match result {
        Err(Errno::SRCH) => true,
        Err(Errno::PERM) => evidence == GroupEvidence::LeaderExited,
        _ => false,
    }
}

/// Only XNU answers `EPERM` for a group made solely of unreaped zombies, and
/// only the leader's observed exit makes that answer trustworthy. Linux answers
/// `EPERM` for a live group of another uid, so it never qualifies.
fn perm_evidence(leader_exited: bool) -> GroupEvidence {
    if leader_exited && cfg!(target_os = "macos") {
        GroupEvidence::LeaderExited
    } else {
        GroupEvidence::Unknown
    }
}

/// Signal the group led by `pid`. `leader_exited` is `waitid(WNOWAIT)`
/// evidence, so `EPERM` only counts as gone under `perm_evidence`.
fn signal_process_group(pid: Pid, signal: Signal, leader_exited: bool) -> Result<()> {
    match kill_process_group(pid, signal) {
        Ok(()) => Ok(()),
        Err(errno) if group_is_gone(Err(errno), perm_evidence(leader_exited)) => Ok(()),
        Err(e) => Err(Error::io("stopping supervised process group", e.into())),
    }
}

impl OtherForeground {
    fn remember(&mut self, group: Pid) {
        self.groups
            .retain(|&pid| !group_is_gone(test_kill_process_group(pid), GroupEvidence::Unknown));
        if self.groups.contains(&group) {
            return;
        }
        if self.groups.len() == 16 {
            self.overflow = true;
        } else {
            self.groups.push(group);
        }
    }

    fn could_be_alive(&self) -> bool {
        self.overflow
            || self.groups.iter().any(|&group| {
                !group_is_gone(test_kill_process_group(group), GroupEvidence::Unknown)
            })
    }
}

pub(super) struct ChildSession {
    child: Box<dyn Child + Send + Sync>,
    pid: Pid,
    group_signalled: bool,
    relay: Arc<Relay>,
    workers: Vec<JoinHandle<()>>,
}

pub(super) struct ClosedSession {
    pub(super) code: i32,
    pub(super) drain_started: bool,
}

impl ChildSession {
    pub(super) fn spawn(
        bin: &Path,
        args: &[String],
        cwd: &Path,
        term: &Terminal,
        detect_quota: bool,
    ) -> Result<Option<Self>> {
        let size = tcgetwinsize(term.tty())
            .ok()
            .filter(|size| size.ws_row > 0 && size.ws_col > 0)
            .map_or(PtySize::default(), |size| PtySize {
                rows: size.ws_row,
                cols: size.ws_col,
                pixel_width: size.ws_xpixel,
                pixel_height: size.ws_ypixel,
            });
        let pty = native_pty_system().openpty(size).map_err(pty_error)?;
        let fd = pty
            .master
            .as_raw_fd()
            .ok_or_else(|| Error::backend("PTY has no master descriptor"))?;
        let master = FileDescriptor::dup(&MasterFd(fd))
            .and_then(|fd| fd.as_file())
            .map_err(pty_error)?;
        let flags = fcntl_getfl(&master).map_err(pty_error)?;
        fcntl_setfl(&master, flags | OFlags::NONBLOCK).map_err(pty_error)?;
        let writer = master.try_clone().map_err(pty_error)?;
        let resize = master.try_clone().map_err(pty_error)?;
        let tty = term.tty().try_clone().map_err(pty_error)?;

        let mut cmd = CommandBuilder::new(bin);
        cmd.cwd(cwd);
        for arg in args {
            cmd.arg(arg);
        }
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGYVA_") {
                cmd.env_remove(key);
            }
        }
        if term.quitting() {
            return Ok(None);
        }
        let mut child = pty.slave.spawn_command(cmd).map_err(pty_error)?;
        drop(pty.master);
        let Some(pid) = child.process_id().and_then(|id| Pid::from_raw(id as i32)) else {
            let _ = child.kill();
            let reaped = reap_until(&mut *child, KILL_WAIT)?;
            if term.quitting() && reaped {
                return Ok(None);
            }
            return Err(Error::backend("could not identify the supervised child"));
        };
        // A quit that raced the spawn must not leave an unsupervised child.
        if term.quitting() {
            stop_spawned(&mut *child, pid)?;
            return Ok(None);
        }
        if !owned_session(pid) {
            let _ = child.kill();
            let _ = child.try_wait();
            return Err(Error::backend(
                "could not verify the supervised process group",
            ));
        }

        let relay = Arc::new(Relay {
            eof: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            done: AtomicBool::new(false),
            quota_hit: AtomicBool::new(false),
            control: AtomicU8::new(0),
            foreground: Mutex::default(),
        });
        term.input.lock().unwrap().accept(true);
        let workers = vec![
            {
                let (relay, output) = (relay.clone(), term.output.clone());
                thread::spawn(move || read_master(master, pid, &relay, &output, detect_quota))
            },
            {
                let (relay, input) = (relay.clone(), term.input.clone());
                thread::spawn(move || write_master(writer, &relay, &input))
            },
            {
                let relay = relay.clone();
                thread::spawn(move || {
                    drop(pty.slave);
                    resize_master(&resize, &tty, &relay.done);
                })
            },
        ];
        Ok(Some(Self {
            child,
            pid,
            relay,
            workers,
            group_signalled: false,
        }))
    }

    pub(super) fn exited(&self) -> Result<bool> {
        observe_exit(self.pid).map_err(|e| Error::io("observing supervised child", e.into()))
    }

    pub(super) fn take_quota_hit(&self) -> bool {
        self.relay.quota_hit.swap(false, SeqCst)
    }

    pub(super) fn close(mut self, term: &Terminal, grace: Duration) -> Result<ClosedSession> {
        term.input.lock().unwrap().accept(false);
        self.relay.closing.store(true, SeqCst);
        let drain_started = !grace.is_zero() && !term.quitting() && !self.exited()?;
        if drain_started {
            self.relay.control.store(1, SeqCst);
            let start = Instant::now();
            while !term.quitting() && !self.exited()? && start.elapsed() < grace {
                if start.elapsed() >= grace / 2 {
                    self.relay.control.store(2, SeqCst);
                }
                thread::sleep(TICK);
            }
        }

        let Some(code) = self.stop_group()? else {
            return Err(Error::refused(
                "could not confirm agy and its terminal closed",
            ));
        };
        self.relay.done.store(true, SeqCst);
        let start = Instant::now();
        for worker in self.workers.drain(..) {
            join_until(worker, start, Duration::from_millis(100));
        }
        Ok(ClosedSession {
            code,
            drain_started,
        })
    }

    /// Ask the group to exit, sweep it, then reap the child exactly once.
    fn stop_group(&mut self) -> Result<Option<i32>> {
        // The unreaped child pins the group ID, even after direct-child exit.
        // Signal the group even if the slave already closed: survivors can
        // close their stdio without leaving the original group.
        self.signal_group(Signal::TERM)?;
        self.wait_confirmed(TERM_WAIT)?;

        // A child that exited on `SIGTERM` still leaves same-group survivors
        // that ignored it, and only the unreaped leader keeps the group
        // addressable, so sweep before the reap below releases it.
        self.signal_group(Signal::KILL)?;
        if !self.wait_confirmed(KILL_WAIT)? {
            return Ok(None);
        }
        self.reap()
    }

    /// The child is a zombie, the PTY reached EOF, and no remembered
    /// foreground group could still be alive. Does not reap, so the unreaped
    /// leader keeps pinning the group ID for the next signal.
    fn confirmed(&self) -> Result<bool> {
        // A descendant in a different group can keep the slave open. Make no
        // credential change unless we read through to actual EOF.
        Ok(self.exited()?
            && self.relay.eof.load(SeqCst)
            && !self.relay.foreground.lock().unwrap().could_be_alive())
    }

    fn wait_confirmed(&self, wait: Duration) -> Result<bool> {
        let start = Instant::now();
        loop {
            if self.confirmed()? {
                return Ok(true);
            }
            if start.elapsed() >= wait {
                return Ok(false);
            }
            thread::sleep(TICK);
        }
    }

    fn reap(&mut self) -> Result<Option<i32>> {
        Ok(self
            .child
            .try_wait()
            .map_err(pty_error)?
            .map(|status| status.exit_code() as i32))
    }

    fn signal_group(&mut self, signal: Signal) -> Result<()> {
        // ECHILD means the PID is no longer pinned. Never signal it then.
        let leader_exited = self.exited()?;
        signal_process_group(self.pid, signal, leader_exited)?;
        if signal == Signal::KILL {
            self.group_signalled = true;
        }
        Ok(())
    }
}

impl Drop for ChildSession {
    fn drop(&mut self) {
        if !self.group_signalled {
            let _ = self.stop_group();
        }
        self.relay.done.store(true, SeqCst);
    }
}

/// Bounded teardown for a child whose spawn raced a quit. `setsid` runs in
/// the child after the fork, so wait briefly for it to lead its own group and
/// never address the parent's group. Reaps with `try_wait` only.
fn stop_spawned(child: &mut (dyn Child + Send + Sync), pid: Pid) -> Result<()> {
    let mut leader = wait_group_leader(pid);
    let mut leader_exited = observe_exit(pid) == Ok(true);
    let mut reaped = false;
    for (signal, wait) in [(Signal::TERM, TERM_WAIT), (Signal::KILL, KILL_WAIT)] {
        let mut group_signalled = false;
        let mut child_signalled = false;
        let start = Instant::now();
        loop {
            // `setsid` can land after the initial probe, so re-read leadership
            // before deciding whether the group or only the child is safe.
            leader |= getpgid(Some(pid)) == Ok(pid);
            if let Ok(exited) = observe_exit(pid) {
                leader_exited = exited;
            }
            if leader {
                if !group_signalled {
                    signal_process_group(pid, signal, leader_exited)?;
                    group_signalled = true;
                }
            } else if !leader_exited && !child_signalled {
                // Not a group leader yet: only the child itself is safe to signal.
                let _ = kill_process(pid, signal);
                child_signalled = true;
            }
            if leader_exited && !reaped {
                // Reaping releases the zombie that would otherwise pin the
                // group ID, so the group test below sees real survivors.
                reaped = reap_until(child, KILL_WAIT)?;
                if !reaped {
                    return Err(Error::refused("could not reap the spawned agy"));
                }
            }
            let group_gone = if leader {
                group_is_gone(test_kill_process_group(pid), perm_evidence(leader_exited))
            } else {
                // Never a leader: there is no group of ours to leak, and the
                // child's own exit is the only remaining evidence.
                leader_exited
            };
            if reaped && group_gone {
                return Ok(());
            }
            if start.elapsed() >= wait {
                break;
            }
            thread::sleep(TICK);
        }
    }
    Err(Error::refused("could not confirm the spawned agy exited"))
}

fn wait_group_leader(pid: Pid) -> bool {
    let start = Instant::now();
    loop {
        if getpgid(Some(pid)) == Ok(pid) {
            return true;
        }
        if observe_exit(pid) == Ok(true) || start.elapsed() >= SESSION_WAIT {
            return false;
        }
        thread::sleep(TICK);
    }
}

fn reap_until(child: &mut (dyn Child + Send + Sync), wait: Duration) -> Result<bool> {
    let start = Instant::now();
    loop {
        if child.try_wait().map_err(pty_error)?.is_some() {
            return Ok(true);
        }
        if start.elapsed() >= wait {
            return Ok(false);
        }
        thread::sleep(TICK);
    }
}

fn pty_error(error: impl std::fmt::Display) -> Error {
    Error::io("supervising agy's PTY", io::Error::other(error.to_string()))
}

fn observe_exit(pid: Pid) -> rustix::io::Result<bool> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), options) {
            Ok(result) => return Ok(result.is_some()),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e),
        }
    }
}

fn owned_session(pid: Pid) -> bool {
    let start = Instant::now();
    loop {
        match (getpgid(Some(pid)), getsid(Some(pid))) {
            (Ok(group), Ok(session)) if group == pid && session == pid => return true,
            (Err(Errno::SRCH), _) | (_, Err(Errno::SRCH)) => {
                // The native Unix spawn calls setsid before exec and fails if
                // it cannot. Darwin can stop reporting PGID/SID before we reap.
                return observe_exit(pid) == Ok(true);
            }
            (Ok(_), Ok(_)) => {}
            _ => return false,
        }
        // portable-pty forks with pre_exec and does not handshake before the
        // child calls setsid, so the inherited group can be visible briefly.
        if start.elapsed() >= SESSION_WAIT {
            return false;
        }
        thread::sleep(TICK);
    }
}

#[derive(Clone, Copy, Default)]
enum AnsiState {
    #[default]
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

/// Bounded streaming detector for explicit `agy` quota-exhaustion banners on
/// the PTY output stream. Strips ANSI CSI/OSC escapes and normalizes ASCII
/// case and whitespace across arbitrary read chunk boundaries.
#[derive(Default)]
struct QuotaBannerDetector {
    ansi: AnsiState,
    window: String,
    last_space: bool,
}

impl QuotaBannerDetector {
    const MAX_WINDOW: usize = 512;
    const KEEP_TAIL: usize = 256;
    const PATTERNS: &[&str] = &["individual quota reached", "quota reached. please upgrade"];

    fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut matched = false;
        for &b in bytes {
            match self.ansi {
                AnsiState::Normal => {
                    if b == 0x1b {
                        self.ansi = AnsiState::Esc;
                    } else if b.is_ascii_whitespace() {
                        if !self.last_space {
                            self.window.push(' ');
                            self.last_space = true;
                        }
                    } else if b.is_ascii_graphic() {
                        self.window.push(b.to_ascii_lowercase() as char);
                        self.last_space = false;
                    }
                }
                AnsiState::Esc => {
                    self.ansi = match b {
                        b'[' => AnsiState::Csi,
                        b']' => AnsiState::Osc,
                        _ => AnsiState::Normal,
                    };
                }
                AnsiState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.ansi = AnsiState::Normal;
                    }
                }
                AnsiState::Osc => {
                    if b == 0x07 {
                        self.ansi = AnsiState::Normal;
                    } else if b == 0x1b {
                        self.ansi = AnsiState::OscEsc;
                    }
                }
                AnsiState::OscEsc => {
                    self.ansi = if b == b'\\' {
                        AnsiState::Normal
                    } else {
                        AnsiState::Osc
                    };
                }
            }
            if self.window.len() >= Self::MAX_WINDOW {
                if Self::PATTERNS.iter().any(|p| self.window.contains(p)) {
                    matched = true;
                    self.window.clear();
                    self.last_space = false;
                } else {
                    let drop_to = self.window.len() - Self::KEEP_TAIL;
                    self.window.drain(..drop_to);
                }
            }
        }
        if !matched && Self::PATTERNS.iter().any(|p| self.window.contains(p)) {
            matched = true;
            self.window.clear();
            self.last_space = false;
        }
        matched
    }
}

fn read_master(
    mut master: File,
    leader: Pid,
    relay: &Relay,
    output: &std::sync::mpsc::SyncSender<Vec<u8>>,
    detect_quota: bool,
) {
    let mut buf = [0; 4096];
    let mut pending = None;
    let mut next_probe = Instant::now();
    let mut last_group = None;
    let mut detector = detect_quota.then(QuotaBannerDetector::default);
    while !relay.done.load(SeqCst) {
        if Instant::now() >= next_probe {
            next_probe = Instant::now() + TICK;
            let group = tcgetpgrp(&master).ok().filter(|&group| group != leader);
            if let Some(group) = group
                && last_group != Some(group)
                && getsid(Some(group)) == Ok(leader)
            {
                relay.foreground.lock().unwrap().remember(group);
                last_group = Some(group);
            } else if group.is_none() {
                last_group = None;
            }
        }
        if let Some(bytes) = pending.take()
            && let Err(TrySendError::Full(bytes)) = output.try_send(bytes)
            && !relay.closing.load(SeqCst)
        {
            pending = Some(bytes);
            thread::sleep(TICK);
            continue;
        }
        match master.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => {
                let chunk = &buf[..count];
                if let Some(det) = &mut detector
                    && det.feed(chunk)
                {
                    relay.quota_hit.store(true, SeqCst);
                }
                pending = Some(chunk.to_vec());
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.raw_os_error() == Some(Errno::IO.raw_os_error()) => break,
            Err(_) => return,
        }
    }
    relay.eof.store(true, SeqCst);
}

fn write_master(mut master: File, relay: &Relay, input: &std::sync::Mutex<super::terminal::Input>) {
    let mut control = 0;
    let mut pending = Vec::new();
    while !relay.done.load(SeqCst) {
        if relay.closing.load(SeqCst) {
            let next = relay.control.load(SeqCst);
            if next != control {
                control = next;
                pending = match control {
                    1 => b"/exit\r".to_vec(),
                    _ => b"\x03\x03".to_vec(),
                };
            } else if control == 0 {
                pending.clear();
            }
        } else if pending.is_empty() {
            input.lock().unwrap().take(&mut pending);
        }
        if !pending.is_empty() {
            match master.write(&pending) {
                Ok(count) => {
                    pending.drain(..count);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return,
            }
        }
        thread::sleep(TICK);
    }
}

fn resize_master(master: &File, tty: &File, done: &AtomicBool) {
    let mut prior = None;
    while !done.load(SeqCst) {
        if let Ok(size) = tcgetwinsize(tty) {
            let value = (size.ws_row, size.ws_col, size.ws_xpixel, size.ws_ypixel);
            if size.ws_row > 0 && size.ws_col > 0 && prior != Some(value) {
                prior = Some(value);
                let _ = tcsetwinsize(master, size);
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::{GroupEvidence, QuotaBannerDetector, group_is_gone, perm_evidence};
    use rustix::io::Errno;

    #[test]
    fn quota_banner_detector_matches_exact_and_ansi_split_banners() {
        let mut det = QuotaBannerDetector::default();
        assert!(!det.feed(b"normal output without any quota error\r\n"));
        assert!(det.feed(
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h34m49s.".as_bytes()
        ));
        assert!(!det.feed(b"still normal\r\n"));
        assert!(!det.feed(b"\x1b[33mIndividual \x1b[1mquota\r\n"));
        assert!(det.feed(b"  reached\x1b[0m. Resets in 1h"));
    }

    #[test]
    fn a_live_leader_never_justifies_tolerating_eperm() {
        assert_eq!(perm_evidence(false), GroupEvidence::Unknown);
    }

    #[test]
    fn only_macos_with_an_exited_leader_tolerates_eperm() {
        let evidence = perm_evidence(true);
        if cfg!(target_os = "macos") {
            assert_eq!(evidence, GroupEvidence::LeaderExited);
        } else {
            assert_eq!(evidence, GroupEvidence::Unknown);
        }
    }

    #[test]
    fn perm_counts_as_gone_only_after_the_leader_exited() {
        assert!(group_is_gone(Err(Errno::PERM), GroupEvidence::LeaderExited));
        assert!(!group_is_gone(Err(Errno::PERM), GroupEvidence::Unknown));
    }

    #[test]
    fn srch_is_gone_and_other_answers_are_not() {
        assert!(group_is_gone(Err(Errno::SRCH), GroupEvidence::Unknown));
        assert!(group_is_gone(Err(Errno::SRCH), GroupEvidence::LeaderExited));
        assert!(!group_is_gone(
            Err(Errno::INVAL),
            GroupEvidence::LeaderExited
        ));
        assert!(!group_is_gone(Ok(()), GroupEvidence::LeaderExited));
    }
}
