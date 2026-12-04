//! `agyva wrap`: PTY supervisor wrapper for `agy` account rotation.

use std::time::Duration;

use super::{AutoModel, WrapArgs};
use crate::core::app::App;
use crate::core::error::{Error, Result};
use crate::core::failpoint::ENV_TEST_MODE;
use crate::core::model_auto::ModelFamily;
use crate::core::supervisor::{SupervisorConfig, run_supervisor};
use crate::paths::Env;

const ENV_INTERVAL_MS: &str = "AGYVA_WATCH_INTERVAL_MS";

pub fn wrap_cmd(app: &App, args: &WrapArgs, quiet: bool) -> Result<i32> {
    if args.auto_restart {
        return Err(Error::usage(
            "--auto-restart was removed. Use --model and press Ctrl+] then s to confirm a quota switch",
        ));
    }
    if args.poll_secs == 0 {
        return Err(Error::usage("--poll-secs must be greater than zero"));
    }
    if args.drain_timeout_secs == 0 {
        return Err(Error::usage(
            "--drain-timeout-secs must be greater than zero",
        ));
    }
    let model = args.model.map(|m| match m {
        AutoModel::Gemini => ModelFamily::Gemini,
        AutoModel::Claude => ModelFamily::Claude,
    });
    let poll_interval = resolve_poll_interval(&app.env, args.poll_secs)?;
    let cfg = SupervisorConfig {
        model,
        initial_target: args.account.clone(),
        poll_interval,
        drain_timeout: Duration::from_secs(args.drain_timeout_secs),
        quiet,
        agy_args: args.agy_args.clone(),
    };
    run_supervisor(app, &cfg)
}

fn resolve_poll_interval(env: &Env, poll_secs: u64) -> Result<Duration> {
    match env.get(ENV_INTERVAL_MS) {
        Some(v) if env.get(ENV_TEST_MODE) == Some("1") => {
            let ms = v
                .parse::<u64>()
                .map_err(|_| Error::usage(format!("invalid {ENV_INTERVAL_MS}: {v}")))?;
            if ms == 0 {
                return Err(Error::usage(format!("{ENV_INTERVAL_MS} must be positive")));
            }
            Ok(Duration::from_millis(ms))
        }
        _ => Ok(Duration::from_secs(poll_secs)),
    }
}
