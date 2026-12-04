//! Integration and regression tests for `agyva wrap` (PTY supervisor).
//! Uses temp directories, synthetic `example.invalid` credentials, and fake
//! `agy` scripts. Never touches the real keyring, `$HOME`, or real `agy`.

mod common;

use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use chrono::Utc;
use common::*;

use agyva::agy::sessions::{SessionScan, detect_excluding_pid};
use agyva::core::add::AddOptions;
use agyva::core::health::{AccountHealth, HealthRecord, HealthSource, Signals};
use agyva::core::model_auto::{ModelAutoDecision, ModelFamily};
use agyva::core::provider::{QuotaProvider, Ran, Reading};
use agyva::core::quota::{ModelQuota, QuotaSource, QuotaWindow};
use agyva::core::quota_cache::{CacheEntry, CachedQuota};
use agyva::core::supervisor::pick_manual_target;
#[cfg(unix)]
use agyva::core::supervisor::{
    DrainOutcome, SupervisorConfig, build_respawn_args, drain_child, run_supervisor,
};

struct FixedQuotaProvider {
    remaining_pct: f64,
}

impl QuotaProvider for FixedQuotaProvider {
    fn name(&self) -> &'static str {
        "fixed-test"
    }
    fn fetch(&self, now: chrono::DateTime<Utc>) -> Reading {
        Reading::Ran(Ran {
            groups: Ok(vec![ModelQuota {
                group: "Gemini".into(),
                model: None,
                disabled: false,
                five_hour: Some(QuotaWindow {
                    remaining_percent: self.remaining_pct,
                    reset_at: Some(now + chrono::Duration::hours(3)),
                    observed_at: now,
                    source: QuotaSource::AgyUsageCommand,
                }),
                weekly: Some(QuotaWindow {
                    remaining_percent: self.remaining_pct,
                    reset_at: Some(now + chrono::Duration::days(2)),
                    observed_at: now,
                    source: QuotaSource::AgyUsageCommand,
                }),
            }]),
            signals: Signals::default(),
        })
    }
}

fn seed_cached_quota(
    app: &agyva::core::app::App,
    who: (&str, &str, &str),
    remaining: f64,
    health: AccountHealth,
) {
    let now = Utc::now();
    app.quota_cache()
        .update(|c| {
            c.accounts.insert(
                id_of(who),
                CacheEntry {
                    quota: Some(CachedQuota {
                        observed_at: now,
                        groups: vec![ModelQuota {
                            group: "Gemini".into(),
                            model: None,
                            disabled: false,
                            five_hour: Some(QuotaWindow {
                                remaining_percent: remaining,
                                reset_at: Some(now + chrono::Duration::hours(3)),
                                observed_at: now,
                                source: QuotaSource::AgyUsageCommand,
                            }),
                            weekly: Some(QuotaWindow {
                                remaining_percent: remaining,
                                reset_at: Some(now + chrono::Duration::days(2)),
                                observed_at: now,
                                source: QuotaSource::AgyUsageCommand,
                            }),
                        }],
                    }),
                    health: Some(HealthRecord {
                        state: health,
                        observed_at: Some(now),
                        source: HealthSource::AgyUsageCommand,
                        evidence: "synthetic".into(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
}

#[test]
fn detect_excluding_pid_returns_known_report() {
    let tmp = tempfile::tempdir().unwrap();
    let agy_paths = agyva::paths::AgyPaths {
        home: tmp.path().join("agyhome"),
    };
    let report = detect_excluding_pid(&agy_paths, SessionScan::PresenceOnly, Some(999_999));
    assert!(report.is_known());
    assert!(!report.any());
}

#[test]
fn lock_revalidation_rejects_stale_decision_when_candidate_suspended_or_identity_changed() {
    let rig = Rig::new();
    let app = rig.app();
    rig.login(BOB);
    app.add(&AddOptions {
        alias: Some("bob".into()),
        ..Default::default()
    })
    .unwrap();
    rig.login(ALICE);
    app.add(&AddOptions {
        alias: Some("alice".into()),
        ..Default::default()
    })
    .unwrap();
    seed_cached_quota(&app, BOB, 85.0, AccountHealth::Healthy);

    let app = rig
        .app()
        .with_provider(Arc::new(FixedQuotaProvider { remaining_pct: 5.0 }));
    let now = Utc::now();

    // Initial evaluation picks bob.
    let decision = app.evaluate_model_auto(ModelFamily::Gemini, now).unwrap();
    assert!(matches!(
        decision,
        ModelAutoDecision::Switch { ref target, .. } if target == "bob"
    ));

    // Before switching under lock, bob becomes suspended -> lock revalidation holds.
    seed_cached_quota(&app, BOB, 85.0, AccountHealth::TermsSuspended);
    let res = app
        .apply_model_auto_switch(ModelFamily::Gemini, Some(&id_of(ALICE)), 5.0, now)
        .unwrap();
    assert!(!res.switched, "suspended candidate must not be switched to");
    assert_eq!(
        app.load_registry().unwrap().active.as_deref(),
        Some(id_of(ALICE).as_str())
    );

    // Restore bob healthy, but live login changes externally to CAROL -> identity mismatch holds.
    seed_cached_quota(&app, BOB, 85.0, AccountHealth::Healthy);
    rig.login(CAROL);
    let res2 = app
        .apply_model_auto_switch(ModelFamily::Gemini, Some(&id_of(ALICE)), 5.0, now)
        .unwrap();
    assert!(
        !res2.switched,
        "external account change must block automatic switch"
    );
    assert!(
        res2.message.contains("changed externally"),
        "{}",
        res2.message
    );
}

#[test]
fn no_alternate_account_returns_none_without_error() {
    let rig = Rig::new();
    let app = rig.app();
    rig.login(ALICE);
    app.add(&AddOptions {
        alias: Some("alice".into()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(pick_manual_target(&app).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn supervisor_passthrough_strips_agyva_env_preserves_separator_and_exit_code() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new();
    let app = rig.app();
    rig.login(ALICE);
    app.add(&AddOptions {
        alias: Some("alice".into()),
        ..Default::default()
    })
    .unwrap();

    let fake_bin = rig.tmp.path().join("fake-agy.sh");
    let marker = rig.tmp.path().join("env-marker.txt");
    let script = format!(
        "#!/bin/sh\nprintf 'ENV=%s|ARGS=%s\\n' \"${{AGYVA_PASSPHRASE:-clean}}\" \"$*\" > '{}'\nexit 7\n",
        marker.display()
    );
    std::fs::write(&fake_bin, script).unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = rig.app();
    app.env
        .set("AGYVA_AGY_BIN", &fake_bin.display().to_string());

    let cfg = SupervisorConfig {
        quiet: true,
        agy_args: vec![
            "--model".into(),
            "gemini-4-neon".into(),
            "--".into(),
            "-c".into(),
            "literal".into(),
        ],
        ..Default::default()
    };
    let code = run_supervisor(&app, &cfg).unwrap();
    assert_eq!(code, 7);

    let recorded = std::fs::read_to_string(&marker).unwrap();
    assert!(recorded.contains("ENV=clean"), "AGYVA_* leaked: {recorded}");
    assert!(
        recorded.contains("ARGS=--model gemini-4-neon -- -c literal"),
        "args lost: {recorded}"
    );
    assert_eq!(
        build_respawn_args(&cfg.agy_args, Some("conv-9"), true),
        vec![
            "--conversation",
            "conv-9",
            "--model",
            "gemini-4-neon",
            "--",
            "-c",
            "literal"
        ]
    );
}

#[cfg(unix)]
#[test]
fn supervisor_auto_restarts_switches_account_and_resumes_fresh_conversation() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new();
    let app = rig.app();
    rig.login(BOB);
    app.add(&AddOptions {
        alias: Some("bob".into()),
        ..Default::default()
    })
    .unwrap();
    rig.login(ALICE);
    app.add(&AddOptions {
        alias: Some("alice".into()),
        ..Default::default()
    })
    .unwrap();
    seed_cached_quota(&app, BOB, 85.0, AccountHealth::Healthy);

    let cwd = std::env::current_dir().unwrap();
    let cache_file = app.agy.last_conversations_file();
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();

    // Fake agy:
    // - On run 1: creates `last_conversations.json` (freshly owned by this session),
    //   waits for `/exit`, logs args, exits 0.
    // - On run 2 (--conversation conv-live-42): logs args and exits 0.
    let log_file = rig.tmp.path().join("runs.log");
    let fake_bin = rig.tmp.path().join("fake-agy-rot.sh");
    let conv_json = serde_json::json!({
        cwd.to_string_lossy().to_string(): "conv-live-42"
    })
    .to_string();
    let script = format!(
        r#"#!/bin/sh
echo "RUN:$*" >> '{log}'
case "$*" in
  *--conversation*)
    exit 0
    ;;
  *)
    printf '%s' '{conv_json}' > '{cache}'
    echo READY
    while IFS= read -r line; do
      case "$line" in
        */exit*) exit 0 ;;
      esac
    done
    exit 0
    ;;
esac
"#,
        log = log_file.display(),
        conv_json = conv_json,
        cache = cache_file.display()
    );
    std::fs::write(&fake_bin, script).unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = rig
        .app()
        .with_provider(Arc::new(FixedQuotaProvider { remaining_pct: 5.0 }));
    app.env
        .set("AGYVA_AGY_BIN", &fake_bin.display().to_string());

    let cfg = SupervisorConfig {
        model: Some(ModelFamily::Gemini),
        poll_interval: Duration::from_millis(300),
        idle_window: Duration::from_millis(150),
        auto_restart: true,
        resume: true,
        drain_timeout: Duration::from_secs(5),
        quiet: true,
        agy_args: vec!["--model".into(), "gemini-4-neon".into()],
        ..Default::default()
    };

    let code = run_supervisor(&app, &cfg).unwrap();
    assert_eq!(code, 0);

    let reg = app.load_registry().unwrap();
    assert_eq!(reg.active.as_deref(), Some(id_of(BOB).as_str()));

    let log = std::fs::read_to_string(&log_file).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 spawns, got:\n{log}");
    assert_eq!(lines[0], "RUN:--model gemini-4-neon");
    assert_eq!(
        lines[1],
        "RUN:--conversation conv-live-42 --model gemini-4-neon"
    );
}

#[cfg(unix)]
#[test]
fn supervisor_does_not_resume_stale_preexisting_conversation() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new();
    let app = rig.app();
    rig.login(BOB);
    app.add(&AddOptions {
        alias: Some("bob".into()),
        ..Default::default()
    })
    .unwrap();
    rig.login(ALICE);
    app.add(&AddOptions {
        alias: Some("alice".into()),
        ..Default::default()
    })
    .unwrap();
    seed_cached_quota(&app, BOB, 85.0, AccountHealth::Healthy);

    // Pre-existing stale conversation in workspace that this session NEVER touches.
    let cwd = std::env::current_dir().unwrap();
    let cache_file = app.agy.last_conversations_file();
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    let stale_doc = serde_json::json!({
        cwd.to_string_lossy().to_string(): "stale-unrelated-conv"
    });
    std::fs::write(&cache_file, serde_json::to_vec(&stale_doc).unwrap()).unwrap();

    let log_file = rig.tmp.path().join("stale-runs.log");
    let count_file = rig.tmp.path().join("count.txt");
    let fake_bin = rig.tmp.path().join("fake-agy-stale.sh");
    let script = format!(
        r#"#!/bin/sh
echo "RUN:$*" >> '{log}'
if [ -f '{cnt}' ]; then
  exit 0
fi
touch '{cnt}'
echo READY
while IFS= read -r line; do
  case "$line" in
    */exit*) exit 0 ;;
  esac
done
exit 0
"#,
        log = log_file.display(),
        cnt = count_file.display()
    );
    std::fs::write(&fake_bin, script).unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = rig
        .app()
        .with_provider(Arc::new(FixedQuotaProvider { remaining_pct: 5.0 }));
    app.env
        .set("AGYVA_AGY_BIN", &fake_bin.display().to_string());

    let cfg = SupervisorConfig {
        model: Some(ModelFamily::Gemini),
        poll_interval: Duration::from_millis(300),
        idle_window: Duration::from_millis(150),
        auto_restart: true,
        resume: true,
        drain_timeout: Duration::from_secs(5),
        quiet: true,
        agy_args: vec!["--model".into(), "gemini-4-neon".into()],
        ..Default::default()
    };

    let code = run_supervisor(&app, &cfg).unwrap();
    assert_eq!(code, 0);

    let log = std::fs::read_to_string(&log_file).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 spawns, got:\n{log}");
    // Second run must NOT pass `--conversation stale-unrelated-conv` or `-c`.
    assert_eq!(lines[1], "RUN:--model gemini-4-neon");
}

#[cfg(unix)]
#[test]
fn supervisor_falls_back_to_fresh_session_when_resume_fails() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new();
    let app = rig.app();
    rig.login(BOB);
    app.add(&AddOptions {
        alias: Some("bob".into()),
        ..Default::default()
    })
    .unwrap();
    rig.login(ALICE);
    app.add(&AddOptions {
        alias: Some("alice".into()),
        ..Default::default()
    })
    .unwrap();
    seed_cached_quota(&app, BOB, 85.0, AccountHealth::Healthy);

    let cwd = std::env::current_dir().unwrap();
    let cache_file = app.agy.last_conversations_file();
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    let conv_json = serde_json::json!({
        cwd.to_string_lossy().to_string(): "conv-account-a-only"
    })
    .to_string();

    // Run 1: creates conversation, waits for `/exit`, exits 0.
    // Run 2 (`--conversation ...`): simulates cross-account failure -> exits 1 immediately.
    // Run 3 (fallback fresh session, no `--conversation`): exits 0.
    let log_file = rig.tmp.path().join("fallback-runs.log");
    let flag_file = rig.tmp.path().join("run1-done");
    let fake_bin = rig.tmp.path().join("fake-agy-fallback.sh");
    let script = format!(
        r#"#!/bin/sh
echo "RUN:$*" >> '{log}'
case "$*" in
  *--conversation*)
    exit 1
    ;;
esac
if [ -f '{flag}' ]; then
  exit 0
fi
touch '{flag}'
printf '%s' '{conv_json}' > '{cache}'
echo READY
while IFS= read -r line; do
  case "$line" in
    */exit*) exit 0 ;;
  esac
done
exit 0
"#,
        log = log_file.display(),
        flag = flag_file.display(),
        conv_json = conv_json,
        cache = cache_file.display()
    );
    std::fs::write(&fake_bin, script).unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = rig
        .app()
        .with_provider(Arc::new(FixedQuotaProvider { remaining_pct: 5.0 }));
    app.env
        .set("AGYVA_AGY_BIN", &fake_bin.display().to_string());

    let cfg = SupervisorConfig {
        model: Some(ModelFamily::Gemini),
        poll_interval: Duration::from_millis(300),
        idle_window: Duration::from_millis(150),
        auto_restart: true,
        resume: true,
        drain_timeout: Duration::from_secs(5),
        resume_fail_window: Duration::from_secs(5),
        quiet: true,
        agy_args: vec!["--model".into(), "gemini-4-neon".into()],
        ..Default::default()
    };

    let code = run_supervisor(&app, &cfg).unwrap();
    assert_eq!(code, 0);

    let log = std::fs::read_to_string(&log_file).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "expected 3 spawns (initial, failed resume, fresh fallback):\n{log}"
    );
    assert_eq!(lines[0], "RUN:--model gemini-4-neon");
    assert_eq!(
        lines[1],
        "RUN:--conversation conv-account-a-only --model gemini-4-neon"
    );
    assert_eq!(lines[2], "RUN:--model gemini-4-neon");
}

#[cfg(unix)]
#[test]
fn supervisor_skips_auto_switch_when_account_changes_externally() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new();
    let app = rig.app();
    rig.login(BOB);
    app.add(&AddOptions {
        alias: Some("bob".into()),
        ..Default::default()
    })
    .unwrap();
    rig.login(ALICE);
    app.add(&AddOptions {
        alias: Some("alice".into()),
        ..Default::default()
    })
    .unwrap();
    seed_cached_quota(&app, BOB, 85.0, AccountHealth::Healthy);

    // Fake agy runs for 0.5s and exits 0; meanwhile an external writer swaps
    // live login from ALICE to CAROL while the child is alive.
    let fake_bin = rig.tmp.path().join("fake-agy-drift.sh");
    let script = "#!/bin/sh\nsleep 0.8\nexit 0\n";
    std::fs::write(&fake_bin, script).unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut app = rig
        .app()
        .with_provider(Arc::new(FixedQuotaProvider { remaining_pct: 5.0 }));
    app.env
        .set("AGYVA_AGY_BIN", &fake_bin.display().to_string());

    let native_clone = rig.native.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        use agyva::agy::credentials::NativeBackend;
        native_clone
            .write(&agyva::testing::credential(CAROL.0, CAROL.1, CAROL.2))
            .unwrap();
    });

    let cfg = SupervisorConfig {
        model: Some(ModelFamily::Gemini),
        poll_interval: Duration::from_millis(250),
        idle_window: Duration::from_millis(50),
        auto_restart: true,
        quiet: true,
        ..Default::default()
    };

    let code = run_supervisor(&app, &cfg).unwrap();
    assert_eq!(code, 0);
    // Registry active must still be ALICE (never auto-switched to BOB after external drift).
    assert_eq!(
        app.load_registry().unwrap().active.as_deref(),
        Some(id_of(ALICE).as_str())
    );
}

#[cfg(unix)]
#[test]
fn drain_child_kills_hung_process_within_bounded_timeout() {
    use std::sync::Mutex;

    let pty_system = portable_pty::native_pty_system();
    let pair = pty_system
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
    // Drain the PTY master on a background thread (just like `run_supervisor`
    // does); on macOS/XNU, unread echoed bytes in the PTY output queue can
    // block slave `ttyclose()` during child exit until the master reads them.
    let mut reader = pair.master.try_clone_reader().unwrap();
    let _reader_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        while let Ok(n) = std::io::Read::read(&mut reader, &mut buf) {
            if n == 0 {
                break;
            }
        }
    });
    // Run `/bin/sh -c` directly (avoids macOS Gatekeeper/syspolicyd delay on
    // freshly written temp scripts) ignoring `/exit` and trapping SIGINT.
    let mut cmd = portable_pty::CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "trap '' INT; while true; do sleep 1; done"]);
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let start = std::time::Instant::now();
    let outcome = drain_child(
        &mut child,
        &writer,
        Duration::from_millis(200),
        Duration::from_secs(5),
    );
    drop(writer);
    drop(pair.master);
    assert!(matches!(outcome, DrainOutcome::Exited(_)), "{outcome:?}");
    assert!(
        start.elapsed() < Duration::from_secs(6),
        "drain took too long: {:?}",
        start.elapsed()
    );
}
