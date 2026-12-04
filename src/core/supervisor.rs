//! PTY supervisor wrapper (`agyva wrap`) for account rotation without leaving
//! the terminal.
//!
//! `agy` caches its OAuth token in memory for the lifetime of the process and
//! does not reload credentials from disk or keyring. The supervisor keeps the
//! user's terminal attached while draining `agy` at a safe boundary, running
//! `agyva`'s journaled switch, and respawning `agy`. Cross-account conversation
//! resumption (`--conversation <id>`) is unverified against live `agy`; if a
//! resumed spawn exits non-zero immediately, the supervisor falls back to a
//! fresh `agy` session.

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::Utc;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::agy::credentials::parse_credential;
use crate::agy::{discovery, sessions};
use crate::core::app::App;
use crate::core::error::{Error, Result, exit};
use crate::core::model_auto::{ModelAutoDecision, ModelFamily};
use crate::core::policy::RESTART_NOTICE;

/// Default quota polling interval when `--model` is active.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// Default graceful drain timeout before falling back to hard kill.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded wait after `child.kill()` to confirm process termination.
pub const DEFAULT_KILL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);
/// Default quiet PTY output window required before an automatic restart.
pub const DEFAULT_IDLE_WINDOW: Duration = Duration::from_secs(3);
/// If a resumed child exits non-zero within this window, fall back once to a
/// fresh session without `--conversation`.
pub const DEFAULT_RESUME_FAIL_WINDOW: Duration = Duration::from_secs(5);
/// Escape prefix byte (`Ctrl+]`, ASCII GS).
pub const ESCAPE_BYTE: u8 = 0x1d;

/// Runtime configuration for the PTY supervisor.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Optional model family to monitor for >90% quota rotation.
    pub model: Option<ModelFamily>,
    /// Optional account selector to activate before spawning `agy`.
    pub initial_target: Option<String>,
    /// Interval between quota evaluations when `model` is set.
    pub poll_interval: Duration,
    /// Automatically drain, switch, and respawn when quota triggers and an
    /// idle boundary is established. When false, notifies and waits for manual
    /// `Ctrl+] s`.
    pub auto_restart: bool,
    /// Attempt to pass `--conversation <id>` (verified from
    /// `cache/last_conversations.json`) when respawning after a switch.
    pub resume: bool,
    /// Graceful wait time after sending `/exit` before hard-killing child.
    pub drain_timeout: Duration,
    /// Bounded wait after `child.kill()` to confirm termination.
    pub kill_confirm_timeout: Duration,
    /// Required quiet PTY output window (with no unsaved user input) before
    /// automatic restart proceeds.
    pub idle_window: Duration,
    /// Window in which a non-zero exit after a resumed respawn triggers a
    /// fresh-session fallback.
    pub resume_fail_window: Duration,
    /// Suppress non-essential advisory banners and policy notice.
    pub quiet: bool,
    /// Extra arguments passed straight through to `agy`.
    pub agy_args: Vec<String>,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            model: None,
            initial_target: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
            auto_restart: false,
            resume: true,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            kill_confirm_timeout: DEFAULT_KILL_CONFIRM_TIMEOUT,
            idle_window: DEFAULT_IDLE_WINDOW,
            resume_fail_window: DEFAULT_RESUME_FAIL_WINDOW,
            quiet: false,
            agy_args: Vec::new(),
        }
    }
}

/// High-level actions decoded from the stdin escape parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorAction {
    /// Manual switch request (`Ctrl+] s`).
    SwitchNow,
    /// Supervisor quit request (`Ctrl+] q`).
    Quit,
}

/// Pure byte-stream parser for the `Ctrl+]` escape chord.
#[derive(Debug, Default)]
pub struct EscapeParser {
    armed: bool,
}

impl EscapeParser {
    /// Feed a chunk of raw stdin bytes. Returns `(bytes_to_forward, actions)`.
    pub fn feed(&mut self, input: &[u8]) -> (Vec<u8>, Vec<SupervisorAction>) {
        let mut out = Vec::with_capacity(input.len());
        let mut actions = Vec::new();
        for &b in input {
            if self.armed {
                self.armed = false;
                match b {
                    b's' | b'S' => actions.push(SupervisorAction::SwitchNow),
                    b'q' | b'Q' => actions.push(SupervisorAction::Quit),
                    ESCAPE_BYTE => out.push(ESCAPE_BYTE),
                    other => {
                        out.push(ESCAPE_BYTE);
                        out.push(other);
                    }
                }
            } else if b == ESCAPE_BYTE {
                self.armed = true;
            } else {
                out.push(b);
            }
        }
        (out, actions)
    }
}

/// Resolve a batch of queued supervisor events deterministically:
/// `Quit` ALWAYS takes precedence over `SwitchNow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedEvent {
    None,
    SwitchNow,
    Quit,
}

pub fn resolve_events(events: &[SupervisorAction], stop_requested: bool) -> ResolvedEvent {
    if stop_requested || events.contains(&SupervisorAction::Quit) {
        return ResolvedEvent::Quit;
    }
    if events.contains(&SupervisorAction::SwitchNow) {
        return ResolvedEvent::SwitchNow;
    }
    ResolvedEvent::None
}

/// Update the unsaved-user-input tracker from forwarded stdin bytes.
/// Printable/editing input marks the prompt dirty; Enter (`\r`/`\n`), Ctrl+C
/// (`0x03`), or Ctrl+U (`0x15`) clears it.
pub fn update_input_dirty(bytes: &[u8], dirty: &AtomicBool) {
    for &b in bytes {
        match b {
            b'\r' | b'\n' | 0x03 | 0x15 => dirty.store(false, Ordering::SeqCst),
            0x20..=0x7e | 0x7f | 0x08 | 0x80..=0xff => dirty.store(true, Ordering::SeqCst),
            _ => {}
        }
    }
}

/// Returns true only when the user has no unsaved input AND the child PTY has
/// been quiet for at least `idle_window`.
pub fn is_safe_idle_boundary(
    user_input_dirty: bool,
    quiet_for: Duration,
    idle_window: Duration,
) -> bool {
    !user_input_dirty && quiet_for >= idle_window
}

/// Snapshot of `cache/last_conversations.json` for a workspace at a point in time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSnapshot {
    pub id: String,
    pub mtime: Option<SystemTime>,
}

/// Read the workspace conversation ID and file mtime from
/// `cache/last_conversations.json`.
pub fn snapshot_last_conversation(cache_file: &Path, cwd: &Path) -> Option<ConversationSnapshot> {
    let id = read_last_conversation_id(cache_file, cwd)?;
    let mtime = std::fs::metadata(cache_file).ok()?.modified().ok();
    Some(ConversationSnapshot { id, mtime })
}

/// Verify that a conversation ID in `cache/last_conversations.json` actually
/// belongs to the session that just ran (created, changed, or updated during
/// the child's lifetime, or explicitly requested by the user). Refuses to
/// silently resume an untouched pre-existing workspace conversation.
pub fn verified_session_conversation(
    pre_spawn: Option<&ConversationSnapshot>,
    post_exit: Option<&ConversationSnapshot>,
    explicit_id: Option<&str>,
) -> Option<String> {
    let post = post_exit?;
    if let Some(exp) = explicit_id
        && exp == post.id
    {
        return Some(post.id.clone());
    }
    match pre_spawn {
        None => Some(post.id.clone()),
        Some(pre) => {
            if post.id != pre.id {
                return Some(post.id.clone());
            }
            if let (Some(pre_m), Some(post_m)) = (pre.mtime, post.mtime)
                && post_m > pre_m
            {
                return Some(post.id.clone());
            }
            None
        }
    }
}

/// Extract an explicitly passed `--conversation <id>` / `-r <id>` / `--resume <id>`
/// from `args` (stopping at `--`).
pub fn explicit_conversation_arg(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if let Some(val) = arg
            .strip_prefix("--conversation=")
            .or_else(|| arg.strip_prefix("--resume="))
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_owned());
        }
        if (arg == "--conversation" || arg == "-r" || arg == "--resume")
            && i + 1 < args.len()
            && !args[i + 1].starts_with('-')
        {
            return Some(args[i + 1].trim().to_owned());
        }
        i += 1;
    }
    None
}

/// Read the most recent conversation ID for `cwd` from `agy`'s
/// `cache/last_conversations.json` (a JSON object mapping workspace paths to
/// conversation UUIDs).
pub fn read_last_conversation_id(cache_file: &Path, cwd: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(cache_file).ok()?;
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw).ok()?;
    let cwd_str = cwd.to_string_lossy();
    if let Some(id) = map.get(cwd_str.as_ref()).and_then(|v| v.as_str())
        && !id.trim().is_empty()
    {
        return Some(id.trim().to_owned());
    }
    let canon = std::fs::canonicalize(cwd).ok()?;
    let canon_str = canon.to_string_lossy();
    if let Some(id) = map.get(canon_str.as_ref()).and_then(|v| v.as_str())
        && !id.trim().is_empty()
    {
        return Some(id.trim().to_owned());
    }
    for (k, v) in &map {
        if let Ok(kc) = std::fs::canonicalize(k)
            && kc == canon
            && let Some(id) = v.as_str()
            && !id.trim().is_empty()
        {
            return Some(id.trim().to_owned());
        }
    }
    None
}

/// Build the respawn argument list for `agy`, replacing any prior resume flags
/// (`-c`, `--continue`, `-r`, `--resume`, `--conversation`) that appear *before*
/// `--` while preserving `--` and every trailing argument verbatim.
///
/// Only passes `--conversation <id>` when `resume` is true AND a verified
/// `conversation_id` is available; never blindly injects `-c` for an unverified
/// workspace conversation.
pub fn build_respawn_args(
    base_args: &[String],
    conversation_id: Option<&str>,
    resume: bool,
) -> Vec<String> {
    let mut cleaned = Vec::with_capacity(base_args.len() + 2);
    let mut i = 0;
    while i < base_args.len() {
        let arg = &base_args[i];
        if arg == "--" {
            // Preserve `--` and everything after it untouched.
            cleaned.extend_from_slice(&base_args[i..]);
            break;
        }
        if arg == "-c" || arg == "--continue" {
            i += 1;
            continue;
        }
        if arg == "-r" || arg == "--resume" || arg == "--conversation" {
            i += 1;
            if i < base_args.len() && base_args[i] != "--" && !base_args[i].starts_with('-') {
                i += 1;
            }
            continue;
        }
        if arg.starts_with("--conversation=") || arg.starts_with("--resume=") {
            i += 1;
            continue;
        }
        cleaned.push(arg.clone());
        i += 1;
    }

    if !resume {
        return cleaned;
    }

    let mut out = Vec::with_capacity(cleaned.len() + 2);
    if let Some(id) = conversation_id.filter(|s| !s.trim().is_empty()) {
        out.push("--conversation".to_owned());
        out.push(id.trim().to_owned());
    }
    out.extend(cleaned);
    out
}

/// Construct a `portable_pty::CommandBuilder` for `agy` with all `AGYVA_*`
/// environment variables stripped (preserving passphrase/test hygiene).
pub fn build_agy_command(agy_bin: &Path, args: &[String], cwd: &Path) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(agy_bin);
    cmd.cwd(cwd);
    for arg in args {
        cmd.arg(arg);
    }
    for (k, _) in std::env::vars() {
        if k.starts_with("AGYVA_") {
            cmd.env_remove(k);
        }
    }
    cmd
}

/// Confirmed outcome of draining a supervised child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    /// Child termination was confirmed with this exit code.
    Exited(i32),
    /// Child did not exit within drain + kill-confirm timeouts; credentials
    /// MUST NOT be switched.
    Unconfirmed,
}

/// RAII raw-mode guard that only activates when stdin is a real TTY, and
/// installs a panic hook so terminal raw mode is restored even on panic.
pub struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    pub fn enter_if_tty() -> Result<Self> {
        if !io::stdin().is_terminal() {
            return Ok(Self { active: false });
        }
        let main_thread = thread::current().id();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if thread::current().id() == main_thread {
                let _ = disable_raw_mode();
                previous(info);
            } else {
                tracing::error!("supervisor background panic: {info}");
            }
        }));
        enable_raw_mode().map_err(|e| Error::io("enabling raw terminal mode", e))?;
        Ok(Self { active: true })
    }

    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            self.active = false;
        }
    }
}

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;
type ActiveWriterSlot = Arc<Mutex<Option<SharedWriter>>>;

fn current_pty_size() -> PtySize {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn write_status_banner(msg: &str) {
    let mut err = io::stderr().lock();
    let _ = write!(err, "\r\n[agyva wrap] {msg}\r\n");
    let _ = err.flush();
}

fn read_live_account_id(app: &App) -> Option<String> {
    let raw = app.native().ok()?.read().ok()??;
    parse_credential(raw.as_bytes())
        .ok()
        .map(|info| info.account_id())
}

/// Pick a target selector for manual `Ctrl+] s` when no quota trigger picked
/// one: prefers previous account (`-`), otherwise the first non-active saved
/// account.
pub fn pick_manual_target(app: &App) -> Result<Option<String>> {
    let reg = app.load_registry()?;
    if let Some(prev_id) = reg.previous.as_deref()
        && let Some(rec) = reg.find(prev_id)
        && Some(rec.id.as_str()) != reg.active.as_deref()
    {
        return Ok(Some(rec.alias.clone()));
    }
    for rec in &reg.accounts {
        if Some(rec.id.as_str()) != reg.active.as_deref() {
            return Ok(Some(rec.alias.clone()));
        }
    }
    Ok(None)
}

/// Gracefully stop the child `agy` process with bounded timeouts:
/// send `/exit\r`, wait up to `drain_timeout / 2`, send double `Ctrl+C`, wait
/// up to `drain_timeout`, then `kill()` and poll `try_wait()` up to
/// `kill_confirm_timeout`. Never blocks indefinitely.
pub fn drain_child(
    child: &mut Box<dyn portable_pty::Child + Send + Sync>,
    writer: &SharedWriter,
    drain_timeout: Duration,
    kill_confirm_timeout: Duration,
) -> DrainOutcome {
    if let Ok(Some(status)) = child.try_wait() {
        return DrainOutcome::Exited(status.exit_code() as i32);
    }
    if let Ok(mut w) = writer.lock() {
        let _ = w.write_all(b"/exit\r");
        let _ = w.flush();
    }
    let start = Instant::now();
    let deadline = start + drain_timeout;
    let half = start + (drain_timeout / 2);
    let mut sent_ctrl_c = false;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return DrainOutcome::Exited(status.exit_code() as i32);
        }
        if !sent_ctrl_c && Instant::now() >= half {
            sent_ctrl_c = true;
            if let Ok(mut w) = writer.lock() {
                let _ = w.write_all(&[0x03, 0x03]);
                let _ = w.flush();
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let kill_start = Instant::now();
    let kill_deadline = kill_start + kill_confirm_timeout;
    let hard_kill_at = kill_start + (kill_confirm_timeout / 4).min(Duration::from_millis(250));
    let mut sent_sigkill = false;
    while Instant::now() < kill_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return DrainOutcome::Exited(status.exit_code() as i32);
        }
        if !sent_sigkill && Instant::now() >= hard_kill_at {
            sent_sigkill = true;
            #[cfg(unix)]
            if let Some(raw_pid) = child.process_id()
                && let Some(pid) = rustix::process::Pid::from_raw(raw_pid as i32)
            {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    DrainOutcome::Unconfirmed
}

/// Wait briefly for `agy`'s presence lock to clear after child exit.
fn wait_presence_clear(app: &App, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        let report = sessions::detect_excluding_pid(&app.agy, app.session_scan, None);
        if report.presence_locks == 0 {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn emit_policy_notice(notice: Option<&str>, quiet: bool) {
    if quiet {
        return;
    }
    if let Some(text) = notice {
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "\r\n{text}\r\n");
        let _ = err.flush();
    }
}

/// Perform a manual journaled account switch while no supervised child is
/// running, preserving warnings and policy notices.
fn execute_manual_switch(app: &App, target: &str, quiet: bool) -> Result<String> {
    let outcome = app.switch(target, false)?;
    emit_policy_notice(outcome.policy_notice, quiet);
    if outcome.already_active {
        return Ok(format!("{} is already active", outcome.account.alias));
    }
    let mut warnings = outcome.warnings;
    warnings.retain(|w| w != RESTART_NOTICE);
    if let Some(warning) = app.clear_endpoint_after_account_switch(&outcome.account.alias) {
        warnings.push(warning);
    }
    if !quiet {
        for w in warnings {
            write_status_banner(&format!("note: {w}"));
        }
    }
    Ok(outcome.account.alias)
}

#[derive(Debug)]
enum SwitchIntent {
    Manual {
        target: String,
        reason: String,
    },
    Auto {
        family: ModelFamily,
        expected_active_id: Option<String>,
        target_hint: String,
        remaining: f64,
        reason: String,
    },
}

/// Join a worker thread with a bounded timeout so shutdown never hangs if a
/// grandchild process inherited a PTY descriptor.
fn join_bounded(handle: thread::JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

/// Run the interactive PTY supervisor loop around `agy`.
pub fn run_supervisor(app: &App, cfg: &SupervisorConfig) -> Result<i32> {
    app.require_no_pending()?;

    let agy_bin: PathBuf = discovery::find_agy(&app.env).ok_or_else(|| {
        Error::backend("could not find the `agy` executable")
            .hint("install agy or set AGYVA_AGY_BIN to its path")
    })?;

    // Unlock vault once before entering raw mode so passphrase prompts never
    // collide with the child PTY.
    let _ = app.vault()?;

    if let Some(ref selector) = cfg.initial_target {
        let alias = execute_manual_switch(app, selector, cfg.quiet)?;
        if !cfg.quiet {
            write_status_banner(&format!("activated {alias} before launch"));
        }
    }

    let cwd = std::env::current_dir().map_err(|e| Error::io("reading current directory", e))?;
    let stdin_tty = io::stdin().is_terminal();
    if !stdin_tty && !cfg.quiet {
        write_status_banner(
            "stdin is not a terminal; interactive escape chords (Ctrl+] s / Ctrl+] q) are disabled",
        );
    }

    let _raw_guard = RawModeGuard::enter_if_tty()?;
    let pty_system = native_pty_system();

    let stop_all = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<SupervisorAction>();

    // Install Ctrl+C / SIGTERM handler so non-TTY and signal-driven shutdowns
    // always drain the child cleanly and restore terminal state.
    {
        let stop_sig = stop_all.clone();
        let tx_sig = tx.clone();
        if let Err(e) = ctrlc::set_handler(move || {
            stop_sig.store(true, Ordering::SeqCst);
            let _ = tx_sig.send(SupervisorAction::Quit);
        }) {
            tracing::debug!("supervisor signal handler already set: {e}");
        }
    }

    let active_writer: ActiveWriterSlot = Arc::new(Mutex::new(None));
    let user_input_dirty = Arc::new(AtomicBool::new(false));

    if stdin_tty {
        let tx_in = tx.clone();
        let writer_slot = active_writer.clone();
        let stop_in = stop_all.clone();
        let dirty_in = user_input_dirty.clone();
        thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut parser = EscapeParser::default();
            let mut buf = [0u8; 256];
            while !stop_in.load(Ordering::SeqCst) {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let (forward, actions) = parser.feed(&buf[..n]);
                        if !forward.is_empty() {
                            update_input_dirty(&forward, &dirty_in);
                            if let Ok(slot) = writer_slot.lock()
                                && let Some(ref w) = *slot
                                && let Ok(mut guard) = w.lock()
                            {
                                let _ = guard.write_all(&forward);
                                let _ = guard.flush();
                            }
                        }
                        for act in actions {
                            let _ = tx_in.send(act);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
    }

    let mut current_args = cfg.agy_args.clone();
    let mut pending_target: Option<String> = None;
    let mut resumed_this_gen = false;
    let mut resume_fallback_used = false;
    let epoch = Instant::now();

    let final_code = loop {
        if stop_all.load(Ordering::SeqCst) {
            break exit::OK;
        }

        // Snapshot startup account identity and pre-existing conversation cache
        // BEFORE spawning the child.
        let child_account_id = read_live_account_id(app);
        let pre_spawn_conv = snapshot_last_conversation(&app.agy.last_conversations_file(), &cwd);
        let explicit_conv = explicit_conversation_arg(&current_args);
        user_input_dirty.store(false, Ordering::SeqCst);

        let pair = pty_system
            .openpty(current_pty_size())
            .map_err(|e| Error::io(format!("opening PTY: {e}"), io::Error::other(e.to_string())))?;

        let master: Box<dyn MasterPty + Send> = pair.master;
        let mut reader = master.try_clone_reader().map_err(|e| {
            Error::io(
                format!("cloning PTY reader: {e}"),
                io::Error::other(e.to_string()),
            )
        })?;
        let writer = master.take_writer().map_err(|e| {
            Error::io(
                format!("taking PTY writer: {e}"),
                io::Error::other(e.to_string()),
            )
        })?;

        let cmd = build_agy_command(&agy_bin, &current_args, &cwd);
        let spawn_time = Instant::now();
        let mut child = pair.slave.spawn_command(cmd).map_err(|e| {
            Error::io(
                format!("spawning {}: {e}", agy_bin.display()),
                io::Error::other(e.to_string()),
            )
        })?;
        drop(pair.slave);

        let child_pid = child.process_id();
        let writer: SharedWriter = Arc::new(Mutex::new(writer));
        if let Ok(mut slot) = active_writer.lock() {
            *slot = Some(writer.clone());
        }

        let gen_stop = Arc::new(AtomicBool::new(false));
        let last_output_ms = Arc::new(AtomicU64::new(epoch.elapsed().as_millis() as u64));

        // PTY -> host stdout pump (updates last_output_ms for idle detection).
        let output_ts = last_output_ms.clone();
        let stdout_handle = thread::spawn(move || {
            let mut stdout = io::stdout();
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        output_ts.store(epoch.elapsed().as_millis() as u64, Ordering::SeqCst);
                        if stdout.write_all(&buf[..n]).is_err() {
                            break;
                        }
                        let _ = stdout.flush();
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        // Terminal resize watcher.
        let resize_stop = gen_stop.clone();
        let resize_handle = thread::spawn(move || {
            let mut last = current_pty_size();
            while !resize_stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(200));
                let now = current_pty_size();
                if now.rows != last.rows || now.cols != last.cols {
                    let _ = master.resize(now);
                    last = now;
                }
            }
            drop(master);
        });

        let mut next_poll = Instant::now() + cfg.poll_interval;
        let mut switch_intent: Option<SwitchIntent> = None;
        let mut exit_code: Option<i32> = None;
        let mut external_drift_warned = false;
        let mut busy_notified = false;
        let mut deferred_auto: Option<(ModelFamily, Option<String>, String, f64, String)> = None;

        loop {
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = Some(status.exit_code() as i32);
                break;
            }

            // Collect all queued events and apply deterministic quit precedence.
            let mut queued = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                queued.push(ev);
            }
            match resolve_events(&queued, stop_all.load(Ordering::SeqCst)) {
                ResolvedEvent::Quit => {
                    match drain_child(
                        &mut child,
                        &writer,
                        cfg.drain_timeout,
                        cfg.kill_confirm_timeout,
                    ) {
                        DrainOutcome::Exited(c) => exit_code = Some(c),
                        DrainOutcome::Unconfirmed => {
                            write_status_banner(
                                "child termination unconfirmed during shutdown; exiting without switching",
                            );
                            exit_code = Some(exit::ERROR);
                        }
                    }
                    break;
                }
                ResolvedEvent::SwitchNow => {
                    let candidate = match pending_target.take() {
                        Some(t) => Some(t),
                        None => pick_manual_target(app)?,
                    };
                    if let Some(target) = candidate {
                        switch_intent = Some(SwitchIntent::Manual {
                            target,
                            reason: "manual switch requested".into(),
                        });
                        break;
                    }
                    // No alternate account: keep the existing child and terminal
                    // alive and functional (never deadlock or tear down PTY).
                    write_status_banner(
                        "no alternate account available to switch to; keeping current session",
                    );
                }
                ResolvedEvent::None => {}
            }

            // If an automatic restart was deferred waiting for an idle boundary,
            // check whether the child is now quiet and the user has no unsaved input.
            if let Some((family, ref exp_id, ref tgt, rem, ref reason)) = deferred_auto {
                let now_ms = epoch.elapsed().as_millis() as u64;
                let quiet_ms = now_ms.saturating_sub(last_output_ms.load(Ordering::SeqCst));
                let dirty = user_input_dirty.load(Ordering::SeqCst);
                if is_safe_idle_boundary(dirty, Duration::from_millis(quiet_ms), cfg.idle_window) {
                    switch_intent = Some(SwitchIntent::Auto {
                        family,
                        expected_active_id: exp_id.clone(),
                        target_hint: tgt.clone(),
                        remaining: rem,
                        reason: reason.clone(),
                    });
                    break;
                } else if !busy_notified {
                    busy_notified = true;
                    pending_target = Some(tgt.clone());
                    write_status_banner(&format!(
                        "{reason} -> active output or unsaved input detected; deferring auto-restart (press Ctrl+] then s to switch manually)"
                    ));
                }
            }

            if let Some(family) = cfg.model
                && Instant::now() >= next_poll
            {
                next_poll = Instant::now() + cfg.poll_interval;

                // Track startup account identity: detect external account swap
                // and refuse to attribute quota decisions to the wrong session.
                let live_now = read_live_account_id(app);
                if child_account_id.is_some() && live_now != child_account_id {
                    if !external_drift_warned {
                        external_drift_warned = true;
                        write_status_banner(
                            "external account change detected; skipping automatic quota rotation for this session",
                        );
                    }
                } else {
                    match app.evaluate_model_auto(family, Utc::now()) {
                        Ok(ModelAutoDecision::Switch {
                            active_id,
                            target,
                            remaining,
                        }) => {
                            let reason = format!(
                                "{} remaining is {:.1}% (usage over 90%)",
                                family.label(),
                                remaining
                            );
                            if cfg.auto_restart {
                                let now_ms = epoch.elapsed().as_millis() as u64;
                                let quiet_ms =
                                    now_ms.saturating_sub(last_output_ms.load(Ordering::SeqCst));
                                let dirty = user_input_dirty.load(Ordering::SeqCst);
                                if is_safe_idle_boundary(
                                    dirty,
                                    Duration::from_millis(quiet_ms),
                                    cfg.idle_window,
                                ) {
                                    switch_intent = Some(SwitchIntent::Auto {
                                        family,
                                        expected_active_id: active_id.or(child_account_id.clone()),
                                        target_hint: target,
                                        remaining,
                                        reason,
                                    });
                                    break;
                                }
                                deferred_auto = Some((
                                    family,
                                    active_id.or(child_account_id.clone()),
                                    target.clone(),
                                    remaining,
                                    reason.clone(),
                                ));
                                if !busy_notified {
                                    busy_notified = true;
                                    pending_target = Some(target);
                                    write_status_banner(&format!(
                                        "{reason} -> active output or unsaved input detected; deferring auto-restart (press Ctrl+] then s to switch manually)"
                                    ));
                                }
                            } else {
                                pending_target = Some(target.clone());
                                write_status_banner(&format!(
                                    "{reason} -> ready to switch to {target}; press Ctrl+] then s to switch & restart"
                                ));
                            }
                        }
                        Ok(ModelAutoDecision::Hold(_)) => {}
                        Err(e) => {
                            tracing::debug!("supervisor quota poll skipped: {e}");
                        }
                    }
                }
            }

            thread::sleep(Duration::from_millis(50));
        }

        // Clear active writer slot before draining or exiting.
        if let Ok(mut slot) = active_writer.lock() {
            *slot = None;
        }

        if let Some(intent) = switch_intent {
            let target_label = match &intent {
                SwitchIntent::Manual { target, .. } => target.as_str(),
                SwitchIntent::Auto { target_hint, .. } => target_hint.as_str(),
            };
            let reason = match &intent {
                SwitchIntent::Manual { reason, .. } => reason.as_str(),
                SwitchIntent::Auto { reason, .. } => reason.as_str(),
            };

            write_status_banner(&format!(
                "{reason}; draining agy to switch to {target_label}..."
            ));
            let drain = drain_child(
                &mut child,
                &writer,
                cfg.drain_timeout,
                cfg.kill_confirm_timeout,
            );
            drop(writer);
            gen_stop.store(true, Ordering::SeqCst);
            join_bounded(resize_handle, Duration::from_secs(1));
            join_bounded(stdout_handle, Duration::from_secs(1));

            // HARD INVARIANT: never switch credentials if child termination is
            // unconfirmed.
            if drain == DrainOutcome::Unconfirmed {
                write_status_banner("could not confirm agy exited; refusing to switch credentials");
                break exit::ERROR;
            }

            wait_presence_clear(app, Duration::from_secs(1));

            let other_sessions =
                sessions::detect_excluding_pid(&app.agy, app.session_scan, child_pid);
            if other_sessions.any() && !cfg.quiet {
                write_status_banner(
                    "other agy sessions are still running; they will keep their old login",
                );
            }

            let post_exit_conv =
                snapshot_last_conversation(&app.agy.last_conversations_file(), &cwd);
            let verified_conv = verified_session_conversation(
                pre_spawn_conv.as_ref(),
                post_exit_conv.as_ref(),
                explicit_conv.as_deref(),
            );

            let switched_alias = match intent {
                SwitchIntent::Manual { target, .. } => {
                    match execute_manual_switch(app, &target, cfg.quiet) {
                        Ok(alias) => Some(alias),
                        Err(e) => {
                            write_status_banner(&format!("switch failed: {e}"));
                            break e.exit_code();
                        }
                    }
                }
                SwitchIntent::Auto {
                    family,
                    expected_active_id,
                    remaining,
                    ..
                } => match app.apply_model_auto_switch(
                    family,
                    expected_active_id.as_deref(),
                    remaining,
                    Utc::now(),
                ) {
                    Ok(res) => {
                        emit_policy_notice(res.policy_notice, cfg.quiet);
                        if !cfg.quiet {
                            for w in &res.warnings {
                                write_status_banner(&format!("note: {w}"));
                            }
                        }
                        if res.switched {
                            res.target
                        } else {
                            write_status_banner(&format!(
                                "automatic switch held after lock revalidation: {}; respawning agy...",
                                res.message
                            ));
                            None
                        }
                    }
                    Err(e) => {
                        write_status_banner(&format!("switch failed: {e}"));
                        break e.exit_code();
                    }
                },
            };

            let will_resume = cfg.resume && verified_conv.is_some();
            if let Some(alias) = switched_alias {
                if cfg.resume && verified_conv.is_none() && !cfg.quiet {
                    write_status_banner(
                        "no fresh conversation recorded by this session; starting a fresh agy session",
                    );
                }
                write_status_banner(&format!(
                    "switched to {alias}; respawning agy{}...",
                    if will_resume {
                        " (attempting --conversation resume)"
                    } else {
                        " (fresh session)"
                    }
                ));
            }

            resumed_this_gen = will_resume;
            resume_fallback_used = false;
            current_args = build_respawn_args(&cfg.agy_args, verified_conv.as_deref(), cfg.resume);
            continue;
        }

        drop(writer);
        gen_stop.store(true, Ordering::SeqCst);
        join_bounded(resize_handle, Duration::from_secs(1));
        join_bounded(stdout_handle, Duration::from_secs(1));

        let code = exit_code.unwrap_or(exit::OK);

        // Safe recovery path when cross-account `--conversation` resume fails:
        // if a resumed spawn exited non-zero quickly (and user did not quit),
        // fall back once to a fresh session without resume flags.
        if resumed_this_gen
            && !resume_fallback_used
            && code != 0
            && !stop_all.load(Ordering::SeqCst)
            && spawn_time.elapsed() <= cfg.resume_fail_window
        {
            resume_fallback_used = true;
            resumed_this_gen = false;
            write_status_banner(&format!(
                "resumed agy exited with code {code}; falling back to a fresh session without --conversation"
            ));
            current_args = build_respawn_args(&cfg.agy_args, None, false);
            continue;
        }

        break code;
    };

    stop_all.store(true, Ordering::SeqCst);
    Ok(final_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_parser_handles_chords_and_passthrough() {
        let mut p = EscapeParser::default();
        let (out, acts) = p.feed(b"hello");
        assert_eq!(out, b"hello");
        assert!(acts.is_empty());

        let (out1, acts1) = p.feed(&[ESCAPE_BYTE]);
        assert!(out1.is_empty());
        assert!(acts1.is_empty());
        let (out2, acts2) = p.feed(b"s");
        assert!(out2.is_empty());
        assert_eq!(acts2, vec![SupervisorAction::SwitchNow]);

        let (out3, acts3) = p.feed(&[ESCAPE_BYTE, ESCAPE_BYTE]);
        assert_eq!(out3, vec![ESCAPE_BYTE]);
        assert!(acts3.is_empty());

        let (out4, acts4) = p.feed(&[ESCAPE_BYTE, b'x']);
        assert_eq!(out4, vec![ESCAPE_BYTE, b'x']);
        assert!(acts4.is_empty());

        let (out5, acts5) = p.feed(&[ESCAPE_BYTE, b'q']);
        assert!(out5.is_empty());
        assert_eq!(acts5, vec![SupervisorAction::Quit]);
    }

    #[test]
    fn resolve_events_gives_quit_deterministic_precedence() {
        assert_eq!(
            resolve_events(
                &[SupervisorAction::SwitchNow, SupervisorAction::Quit],
                false
            ),
            ResolvedEvent::Quit
        );
        assert_eq!(
            resolve_events(&[SupervisorAction::SwitchNow], true),
            ResolvedEvent::Quit
        );
        assert_eq!(
            resolve_events(&[SupervisorAction::SwitchNow], false),
            ResolvedEvent::SwitchNow
        );
        assert_eq!(resolve_events(&[], false), ResolvedEvent::None);
    }

    #[test]
    fn idle_boundary_blocks_unsaved_input_and_active_output() {
        let dirty = AtomicBool::new(false);
        update_input_dirty(b"draft prompt", &dirty);
        assert!(dirty.load(Ordering::SeqCst));
        assert!(!is_safe_idle_boundary(
            dirty.load(Ordering::SeqCst),
            Duration::from_secs(10),
            Duration::from_secs(3)
        ));

        update_input_dirty(b"\r", &dirty);
        assert!(!dirty.load(Ordering::SeqCst));
        assert!(!is_safe_idle_boundary(
            false,
            Duration::from_secs(1),
            Duration::from_secs(3)
        ));
        assert!(is_safe_idle_boundary(
            false,
            Duration::from_secs(3),
            Duration::from_secs(3)
        ));
    }

    #[test]
    fn verified_session_conversation_rejects_stale_untouched_entries() {
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let t2 = SystemTime::UNIX_EPOCH + Duration::from_secs(200);
        let pre = ConversationSnapshot {
            id: "old-conv".into(),
            mtime: Some(t1),
        };
        let same_stale = ConversationSnapshot {
            id: "old-conv".into(),
            mtime: Some(t1),
        };
        assert_eq!(
            verified_session_conversation(Some(&pre), Some(&same_stale), None),
            None
        );
        // Explicitly requested same ID is allowed.
        assert_eq!(
            verified_session_conversation(Some(&pre), Some(&same_stale), Some("old-conv"))
                .as_deref(),
            Some("old-conv")
        );
        // Updated mtime proves this session wrote to it.
        let updated = ConversationSnapshot {
            id: "old-conv".into(),
            mtime: Some(t2),
        };
        assert_eq!(
            verified_session_conversation(Some(&pre), Some(&updated), None).as_deref(),
            Some("old-conv")
        );
        // New ID proves this session created it.
        let newer = ConversationSnapshot {
            id: "new-conv".into(),
            mtime: Some(t1),
        };
        assert_eq!(
            verified_session_conversation(Some(&pre), Some(&newer), None).as_deref(),
            Some("new-conv")
        );
    }

    #[test]
    fn read_last_conversation_id_resolves_exact_and_canonical_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("project");
        std::fs::create_dir_all(&ws).unwrap();
        let cache = tmp.path().join("last_conversations.json");
        let canon = std::fs::canonicalize(&ws).unwrap();
        let doc = serde_json::json!({
            canon.to_string_lossy().to_string(): "conv-1234-abcd"
        });
        std::fs::write(&cache, serde_json::to_vec(&doc).unwrap()).unwrap();

        assert_eq!(
            read_last_conversation_id(&cache, &ws).as_deref(),
            Some("conv-1234-abcd")
        );
        assert_eq!(
            read_last_conversation_id(&cache, &tmp.path().join("other")),
            None
        );
    }

    #[test]
    fn build_respawn_args_preserves_separator_and_handles_resume_flags() {
        let base = vec![
            "-c".into(),
            "--model".into(),
            "gemini-4-neon".into(),
            "--conversation".into(),
            "old-id".into(),
            "--".into(),
            "-c".into(),
            "literal-arg".into(),
        ];
        assert_eq!(
            build_respawn_args(&base, Some("new-id"), true),
            vec![
                "--conversation",
                "new-id",
                "--model",
                "gemini-4-neon",
                "--",
                "-c",
                "literal-arg"
            ]
        );
        // Without a verified conversation ID, do NOT blindly inject `-c`.
        assert_eq!(
            build_respawn_args(&base, None, true),
            vec!["--model", "gemini-4-neon", "--", "-c", "literal-arg"]
        );
        assert_eq!(
            build_respawn_args(&base, Some("new-id"), false),
            vec!["--model", "gemini-4-neon", "--", "-c", "literal-arg"]
        );
    }

    #[test]
    fn raw_mode_guard_is_inactive_and_safe_without_tty() {
        let guard = RawModeGuard { active: false };
        assert!(!guard.is_active());
        drop(guard);
    }
}
