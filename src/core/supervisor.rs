//! PTY supervisor wrapper (`agyva wrap`) for live account rotation.
//!
//! `agy` caches its OAuth token in memory for the lifetime of the process and
//! does not reload credentials from disk or keyring. The supervisor keeps the
//! user's terminal attached while transparently draining `agy` at a switch
//! boundary, running `agyva`'s normal journaled switch, and respawning `agy`
//! with `--conversation <id>` (or `-c`) so the session continues seamlessly.

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::agy::{discovery, sessions};
use crate::core::app::App;
use crate::core::error::{Error, Result, exit};
use crate::core::model_auto::{ModelAutoDecision, ModelFamily};
use crate::core::policy::RESTART_NOTICE;

/// Default quota polling interval when `--model` is active.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// Default graceful drain timeout before falling back to hard kill.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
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
    /// Automatically drain, switch, and respawn when quota triggers.
    /// When false, prints a notice and waits for manual `Ctrl+] s`.
    pub auto_restart: bool,
    /// Pass `--conversation <id>` (from `cache/last_conversations.json`) or
    /// `-c` when respawning after a switch.
    pub resume: bool,
    /// Graceful wait time after sending `/exit` before hard-killing child.
    pub drain_timeout: Duration,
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
/// (`-c`, `--continue`, `-r`, `--conversation <id>`) with the captured
/// conversation ID (or `-c` fallback) when `resume` is enabled.
pub fn build_respawn_args(
    base_args: &[String],
    conversation_id: Option<&str>,
    resume: bool,
) -> Vec<String> {
    let mut cleaned = Vec::with_capacity(base_args.len() + 2);
    let mut i = 0;
    while i < base_args.len() {
        let arg = &base_args[i];
        if arg == "-c" || arg == "--continue" {
            i += 1;
            continue;
        }
        if arg == "-r" || arg == "--resume" || arg == "--conversation" {
            i += 1;
            if i < base_args.len() && !base_args[i].starts_with('-') {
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
    } else {
        out.push("-c".to_owned());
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

/// RAII raw-mode guard that only activates when stdin is a real TTY.
struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enter_if_tty() -> Result<Self> {
        if !io::stdin().is_terminal() {
            return Ok(Self { active: false });
        }
        enable_raw_mode().map_err(|e| Error::io("enabling raw terminal mode", e))?;
        Ok(Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
        }
    }
}

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;
type ActiveWriterSlot = Arc<Mutex<Option<SharedWriter>>>;

#[derive(Debug)]
enum SupervisorEvent {
    ManualSwitch,
    ManualQuit,
}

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

/// Pick a target selector for manual `Ctrl+] s` when no quota trigger picked
/// one: prefers previous account (`-`), otherwise the first non-active saved
/// account.
fn pick_manual_target(app: &App) -> Result<Option<String>> {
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

/// Gracefully stop the child `agy` process: send `/exit\r`, wait up to
/// `timeout`, then send double `Ctrl+C`, then hard-kill if still running.
fn drain_child(
    child: &mut Box<dyn portable_pty::Child + Send + Sync>,
    writer: &SharedWriter,
    timeout: Duration,
) -> Option<i32> {
    if let Ok(Some(status)) = child.try_wait() {
        return Some(status.exit_code() as i32);
    }
    if let Ok(mut w) = writer.lock() {
        let _ = w.write_all(b"/exit\r");
        let _ = w.flush();
    }
    let deadline = Instant::now() + timeout;
    let half = Instant::now() + (timeout / 2);
    let mut sent_ctrl_c = false;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status.exit_code() as i32);
        }
        if !sent_ctrl_c && Instant::now() >= half {
            sent_ctrl_c = true;
            if let Ok(mut w) = writer.lock() {
                let _ = w.write_all(&[0x03, 0x03]);
                let _ = w.flush();
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    child.wait().ok().map(|s| s.exit_code() as i32)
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

/// Perform the journaled account switch while no supervised child is running.
fn execute_switch(app: &App, target: &str) -> Result<String> {
    let outcome = app.switch(target, false)?;
    if outcome.already_active {
        return Ok(format!("{} is already active", outcome.account.alias));
    }
    let mut warnings = outcome.warnings;
    warnings.retain(|w| w != RESTART_NOTICE);
    if let Some(warning) = app.clear_endpoint_after_account_switch(&outcome.account.alias) {
        warnings.push(warning);
    }
    for w in warnings {
        write_status_banner(&format!("note: {w}"));
    }
    Ok(outcome.account.alias)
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
        let alias = execute_switch(app, selector)?;
        write_status_banner(&format!("activated {alias} before launch"));
    }

    let cwd = std::env::current_dir().map_err(|e| Error::io("reading current directory", e))?;
    let _raw_guard = RawModeGuard::enter_if_tty()?;

    let pty_system = native_pty_system();
    let stop_all = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<SupervisorEvent>();

    // Shared active PTY writer so the single stdin reader thread can always
    // forward keystrokes to whichever child generation is currently live.
    let active_writer: ActiveWriterSlot = Arc::new(Mutex::new(None));

    // Spawn host stdin passthrough thread when stdin is a TTY (in non-TTY
    // automated tests stdin may be EOF immediately; don't spin or kill child).
    if io::stdin().is_terminal() {
        let tx_in = tx.clone();
        let writer_slot = active_writer.clone();
        let stop_in = stop_all.clone();
        thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut parser = EscapeParser::default();
            let mut buf = [0u8; 256];
            while !stop_in.load(Ordering::SeqCst) {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let (forward, actions) = parser.feed(&buf[..n]);
                        if !forward.is_empty()
                            && let Ok(slot) = writer_slot.lock()
                            && let Some(ref w) = *slot
                            && let Ok(mut guard) = w.lock()
                        {
                            let _ = guard.write_all(&forward);
                            let _ = guard.flush();
                        }
                        for act in actions {
                            let ev = match act {
                                SupervisorAction::SwitchNow => SupervisorEvent::ManualSwitch,
                                SupervisorAction::Quit => SupervisorEvent::ManualQuit,
                            };
                            let _ = tx_in.send(ev);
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

    let final_code = loop {
        let pair = pty_system
            .openpty(current_pty_size())
            .map_err(|e| Error::io(format!("opening PTY: {e}"), io::Error::other(e.to_string())))?;

        let cmd = build_agy_command(&agy_bin, &current_args, &cwd);
        let mut child = pair.slave.spawn_command(cmd).map_err(|e| {
            Error::io(
                format!("spawning {}: {e}", agy_bin.display()),
                io::Error::other(e.to_string()),
            )
        })?;
        drop(pair.slave);

        let child_pid = child.process_id();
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
        let writer = Arc::new(Mutex::new(writer));
        if let Ok(mut slot) = active_writer.lock() {
            *slot = Some(writer.clone());
        }

        let gen_stop = Arc::new(AtomicBool::new(false));

        // PTY -> host stdout pump.
        let stdout_handle = thread::spawn(move || {
            let mut stdout = io::stdout();
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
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

        // Wait for child exit OR supervisor trigger, polling quota on interval.
        let mut next_poll = Instant::now() + cfg.poll_interval;
        let mut switch_request: Option<(Option<String>, String)> = None;
        let mut exit_code: Option<i32> = None;

        loop {
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = Some(status.exit_code() as i32);
                break;
            }

            // Drain any pending events from stdin or previous triggers.
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    SupervisorEvent::ManualQuit => {
                        let code = drain_child(&mut child, &writer, cfg.drain_timeout).unwrap_or(0);
                        exit_code = Some(code);
                    }
                    SupervisorEvent::ManualSwitch => {
                        let target = pending_target.take();
                        switch_request = Some((target, "manual switch requested".into()));
                    }
                }
            }

            if exit_code.is_some() || switch_request.is_some() {
                break;
            }

            if let Some(family) = cfg.model
                && Instant::now() >= next_poll
            {
                next_poll = Instant::now() + cfg.poll_interval;
                match app.evaluate_model_auto(family, Utc::now()) {
                    Ok(ModelAutoDecision::Switch { target, remaining }) => {
                        let reason = format!(
                            "{} remaining is {:.1}% (usage over 90%)",
                            family.label(),
                            remaining
                        );
                        if cfg.auto_restart {
                            switch_request = Some((Some(target), reason));
                            break;
                        }
                        pending_target = Some(target.clone());
                        write_status_banner(&format!(
                            "{reason} -> ready to switch to {target}; press Ctrl+] then s to switch & resume"
                        ));
                    }
                    Ok(ModelAutoDecision::Hold(_)) => {}
                    Err(e) => {
                        tracing::debug!("supervisor quota poll skipped: {e}");
                    }
                }
            }

            thread::sleep(Duration::from_millis(50));
        }

        // Stop resize thread & clear active writer slot before draining/exiting.
        if let Ok(mut slot) = active_writer.lock() {
            *slot = None;
        }

        if let Some((requested_target, reason)) = switch_request {
            let target = match requested_target {
                Some(t) => Some(t),
                None => pick_manual_target(app)?,
            };
            let Some(target) = target else {
                write_status_banner("no alternate account available to switch to");
                gen_stop.store(true, Ordering::SeqCst);
                let _ = resize_handle.join();
                let _ = stdout_handle.join();
                break exit::OK;
            };

            write_status_banner(&format!("{reason}; draining agy to switch to {target}..."));
            let _ = drain_child(&mut child, &writer, cfg.drain_timeout);
            drop(writer);
            gen_stop.store(true, Ordering::SeqCst);
            let _ = resize_handle.join();
            let _ = stdout_handle.join();

            wait_presence_clear(app, Duration::from_secs(1));

            let other_sessions =
                sessions::detect_excluding_pid(&app.agy, app.session_scan, child_pid);
            if other_sessions.any() {
                write_status_banner(
                    "other agy sessions are still running; they will keep their old login",
                );
            }

            let conversation_id =
                read_last_conversation_id(&app.agy.last_conversations_file(), &cwd);

            match execute_switch(app, &target) {
                Ok(alias) => {
                    write_status_banner(&format!(
                        "switched to {alias}; respawning agy{}...",
                        if cfg.resume {
                            " (resuming session)"
                        } else {
                            ""
                        }
                    ));
                    current_args =
                        build_respawn_args(&cfg.agy_args, conversation_id.as_deref(), cfg.resume);
                    continue;
                }
                Err(e) => {
                    write_status_banner(&format!("switch failed: {e}"));
                    break e.exit_code();
                }
            }
        }

        drop(writer);
        gen_stop.store(true, Ordering::SeqCst);
        let _ = resize_handle.join();
        let _ = stdout_handle.join();
        break exit_code.unwrap_or(exit::OK);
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

        // Split across two chunks: ESCAPE_BYTE then 's'.
        let (out1, acts1) = p.feed(&[ESCAPE_BYTE]);
        assert!(out1.is_empty());
        assert!(acts1.is_empty());
        let (out2, acts2) = p.feed(b"s");
        assert!(out2.is_empty());
        assert_eq!(acts2, vec![SupervisorAction::SwitchNow]);

        // Double escape forwards a single literal Ctrl+].
        let (out3, acts3) = p.feed(&[ESCAPE_BYTE, ESCAPE_BYTE]);
        assert_eq!(out3, vec![ESCAPE_BYTE]);
        assert!(acts3.is_empty());

        // Unknown chord forwards both bytes untouched.
        let (out4, acts4) = p.feed(&[ESCAPE_BYTE, b'x']);
        assert_eq!(out4, vec![ESCAPE_BYTE, b'x']);
        assert!(acts4.is_empty());

        // Quit chord.
        let (out5, acts5) = p.feed(&[ESCAPE_BYTE, b'q']);
        assert!(out5.is_empty());
        assert_eq!(acts5, vec![SupervisorAction::Quit]);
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
    fn build_respawn_args_replaces_old_resume_flags() {
        let base = vec![
            "-c".into(),
            "--model".into(),
            "gemini-4-neon".into(),
            "--conversation".into(),
            "old-id".into(),
        ];
        assert_eq!(
            build_respawn_args(&base, Some("new-id"), true),
            vec!["--conversation", "new-id", "--model", "gemini-4-neon"]
        );
        assert_eq!(
            build_respawn_args(&base, None, true),
            vec!["-c", "--model", "gemini-4-neon"]
        );
        assert_eq!(
            build_respawn_args(&base, Some("new-id"), false),
            vec!["--model", "gemini-4-neon"]
        );
    }
}
