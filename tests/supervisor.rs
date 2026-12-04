//! Integration tests for `agyva wrap` (PTY supervisor).
//! Uses temp directories, synthetic `example.invalid` credentials, and a fake
//! `agy` executable. Never touches the real keyring, `$HOME`, or real `agy`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use common::*;

use agyva::agy::sessions::{SessionScan, detect_excluding_pid};
use agyva::core::add::AddOptions;
use agyva::core::health::{AccountHealth, HealthRecord, HealthSource, Signals};
use agyva::core::model_auto::ModelFamily;
use agyva::core::provider::{QuotaProvider, Ran, Reading};
use agyva::core::quota::{ModelQuota, QuotaSource, QuotaWindow};
use agyva::core::quota_cache::{CacheEntry, CachedQuota};
use agyva::core::supervisor::{SupervisorConfig, run_supervisor};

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

fn seed_cached_quota(app: &agyva::core::app::App, who: (&str, &str, &str), remaining: f64) {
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
                        state: AccountHealth::Healthy,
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

#[cfg(unix)]
#[test]
fn supervisor_passthrough_strips_agyva_env_and_forwards_exit_code() {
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
        agy_args: vec!["--model".into(), "gemini-4-neon".into()],
        ..Default::default()
    };
    let code = run_supervisor(&app, &cfg).unwrap();
    assert_eq!(code, 7);

    let recorded = std::fs::read_to_string(&marker).unwrap();
    assert!(recorded.contains("ENV=clean"), "AGYVA_* leaked: {recorded}");
    assert!(
        recorded.contains("ARGS=--model gemini-4-neon"),
        "args lost: {recorded}"
    );
}

#[cfg(unix)]
#[test]
fn supervisor_auto_restarts_switches_account_and_resumes_conversation() {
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
    seed_cached_quota(&app, BOB, 85.0);

    let cwd = std::env::current_dir().unwrap();
    let cache_file = app.agy.last_conversations_file();
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    let conv_doc = serde_json::json!({
        cwd.to_string_lossy().to_string(): "conv-live-42"
    });
    std::fs::write(&cache_file, serde_json::to_vec(&conv_doc).unwrap()).unwrap();

    // Fake agy:
    // - On run 1 (no --conversation): waits for `/exit` from supervisor, logs args, exits 0.
    // - On run 2 (--conversation conv-live-42): logs args and exits 0 immediately.
    let log_file = rig.tmp.path().join("runs.log");
    let fake_bin = rig.tmp.path().join("fake-agy-rot.sh");
    let script = format!(
        r#"#!/bin/sh
echo "RUN:$*" >> '{log}'
case "$*" in
  *--conversation*)
    exit 0
    ;;
  *)
    while IFS= read -r line; do
      case "$line" in
        */exit*) exit 0 ;;
      esac
    done
    exit 0
    ;;
esac
"#,
        log = log_file.display()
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
        poll_interval: Duration::from_millis(100),
        auto_restart: true,
        resume: true,
        drain_timeout: Duration::from_secs(3),
        agy_args: vec!["--model".into(), "gemini-4-neon".into()],
        ..Default::default()
    };

    let code = run_supervisor(&app, &cfg).unwrap();
    assert_eq!(code, 0);

    // Active account must now be bob.
    let reg = app.load_registry().unwrap();
    assert_eq!(reg.active.as_deref(), Some(id_of(BOB).as_str()));

    // Verify run 1 had original args and run 2 resumed `conv-live-42`.
    let log = std::fs::read_to_string(&log_file).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 spawns, got:\n{log}");
    assert_eq!(lines[0], "RUN:--model gemini-4-neon");
    assert_eq!(
        lines[1],
        "RUN:--conversation conv-live-42 --model gemini-4-neon"
    );
}
