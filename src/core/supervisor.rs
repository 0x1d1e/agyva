//! Interactive PTY supervisor. By default, a quota check only suggests a
//! switch and keyboard confirmation (`Ctrl+]` then `s`) authorizes rotation.
//! With opt-in `--auto-restart`, quota exhaustion detected via PTY output
//! banners or `--model` polling drains, switches accounts, and respawns.

use std::time::Duration;

use crate::core::app::App;
use crate::core::error::Result;
use crate::core::model_auto::ModelFamily;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "supervisor/unix.rs"]
mod unix;

pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
pub const ESCAPE_BYTE: u8 = 0x1d;

pub struct SupervisorConfig {
    pub model: Option<ModelFamily>,
    pub initial_target: Option<String>,
    pub auto_restart: bool,
    pub poll_interval: Duration,
    pub drain_timeout: Duration,
    pub quiet: bool,
    pub agy_args: Vec<String>,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            model: None,
            initial_target: None,
            auto_restart: false,
            poll_interval: DEFAULT_POLL_INTERVAL,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            quiet: false,
            agy_args: Vec::new(),
        }
    }
}

pub fn run_supervisor(app: &App, cfg: &SupervisorConfig) -> Result<i32> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return unix::run(app, cfg);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (app, cfg);
        Err(crate::core::error::Error::refused(
            "`agyva wrap` requires Linux or macOS for supervised PTY teardown",
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn restart_args(base: &[String]) -> Vec<String> {
    let mut cleaned = Vec::with_capacity(base.len());
    let mut args = base.iter().peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                cleaned.push(arg.clone());
                cleaned.extend(args.cloned());
                break;
            }
            "-c" | "--continue" => {}
            "-r" | "--resume" | "--conversation" => {
                if args.peek().is_some_and(|value| !value.starts_with('-')) {
                    args.next();
                }
            }
            s if s.split_once('=').is_some_and(|(flag, _)| {
                matches!(
                    flag,
                    "-c" | "--continue" | "-r" | "--resume" | "--conversation"
                )
            }) => {}
            _ => cleaned.push(arg.clone()),
        }
    }
    cleaned
}
