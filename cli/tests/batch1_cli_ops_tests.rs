#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/scheduler.rs"]
#[allow(dead_code)]
mod scheduler_under_test;

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Duration as ChronoDuration, Local, TimeZone};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::state::{
    read_json_or_quarantine, resolve_lock_path, update_health_locked, FlockGuard, HealthState,
};
use workbench_core::store::{CursorRow, NewEvent, NewRun, Store, TaskScheduleRow};
use workbench_tasks::{job_digest_and_health, TaskContext, TaskId};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wb-b1-ops-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct RemoveDirGuard(PathBuf);

impl Drop for RemoveDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_assistant-core")
}

fn run_cli(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin_path())
        .env("ASSISTANT_HOME", home)
        .env_remove("LLM_API_KEY")
        .args(args)
        .output()
        .unwrap()
}

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    p
}

/// Test 1: `eval` passes 18/18 on real `examples/eval/` AND FAILS if a copied fixture has
/// tampered `expected_priority` (proving `expected_priority` is genuinely asserted).
#[test]
fn test1_eval_passes_all_18_fixtures_and_fails_on_tampered_expected_priority() {
    let tmp = TempDir::new("eval");
    let home = tmp.path();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let eval_dir = repo_root.join("examples/eval");

    // 1. All 18 real fixtures must pass with actual_priority == expected_priority.
    let ok_out = run_cli(home, &["eval", "--fixtures", eval_dir.to_str().unwrap()]);
    assert!(
        ok_out.status.success(),
        "eval should pass 18/18: stdout={} stderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(ok_json["total"], 18);
    assert_eq!(ok_json["passed"], 18);
    assert_eq!(ok_json["failed"], 0);
    for case in ok_json["cases"].as_array().unwrap() {
        assert_eq!(case["passed"], true, "case should pass: {case}");
        assert_eq!(
            case["actual_priority"], case["expected_priority"],
            "actual_priority must match expected_priority: {case}"
        );
    }

    // 2. Copy one urgent fixture into a temp dir and tamper expected_priority: P0 -> P2.
    let tampered_dir = home.join("tampered_eval");
    fs::create_dir_all(&tampered_dir).unwrap();
    let src_raw = fs::read_to_string(eval_dir.join("01_urgent_production_halt.json")).unwrap();
    let mut fix: serde_json::Value = serde_json::from_str(&src_raw).unwrap();
    assert_eq!(fix["expected_priority"], "P0");
    fix["expected_priority"] = serde_json::json!("P2");
    fs::write(
        tampered_dir.join("01_urgent_production_halt.json"),
        serde_json::to_string_pretty(&fix).unwrap(),
    )
    .unwrap();

    let fail_out = run_cli(
        home,
        &["eval", "--fixtures", tampered_dir.to_str().unwrap()],
    );
    assert!(
        !fail_out.status.success(),
        "eval MUST exit non-zero when expected_priority is tampered"
    );
    let fail_json: serde_json::Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fail_json["total"], 1);
    assert_eq!(fail_json["passed"], 0);
    assert_eq!(fail_json["failed"], 1);
    let case0 = &fail_json["cases"][0];
    assert_eq!(case0["passed"], false);
    assert_eq!(case0["actual_priority"], "P0");
    assert_eq!(case0["expected_priority"], "P2");
    assert!(case0["reason"]
        .as_str()
        .unwrap()
        .contains("priority mismatch"));
}

/// Test 2: `watchdog` reports `healthy: true` when clean, reports `healthy: false` with reasons
/// when `health.json` has `consecutive_fails >= 2` or `db_integrity_ok == false` or staleness >24h,
/// skips local fallback in `--dry-run`, and invokes `swift_helper_bin` fallback in live mode.
#[test]
fn test2_watchdog_health_checks_and_dry_run_vs_live_fallback() {
    let tmp = TempDir::new("watchdog");
    let home = tmp.path();

    assert!(run_cli(home, &["init", "--demo"]).status.success());

    // Configure strict mock swift_helper_bin so live fallback can be verified with zero OS side effects.
    let bin_dir = home.join("bin");
    let fallback_marker = home.join("fallback_called.log");
    let helper_mock = write_exec_script(
        &bin_dir,
        "mock-helper",
        &format!(
            r#"#!/bin/sh
if [ "$#" -ne 5 ] || [ "$1" != "notify" ] || [ "$2" != "--title" ] || [ "$3" != "AI助理 后台自检告警" ] || [ "$4" != "--body" ] || [ -z "$5" ]; then
  echo "unexpected helper args: $*" >&2
  exit 2
fi
printf '%s\n' "$5" >> "{}"
exit 0
"#,
            fallback_marker.display()
        ),
    );
    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["channels"]["integrations"]["swift_helper_bin"] =
        serde_json::json!(helper_mock.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // 1. Clean fresh home -> healthy: true, exit 0, fallback_notified: false.
    let clean_out = run_cli(home, &["--dry-run", "watchdog", "--json"]);
    assert!(
        clean_out.status.success(),
        "clean watchdog should succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&clean_out.stdout),
        String::from_utf8_lossy(&clean_out.stderr)
    );
    let clean_json: serde_json::Value = serde_json::from_slice(&clean_out.stdout).unwrap();
    assert_eq!(clean_json["healthy"], true);
    assert_eq!(clean_json["daemon_running"], false);
    assert_eq!(clean_json["fallback_notified"], false);
    assert!(clean_json["reasons"].as_array().unwrap().is_empty());
    assert!(!fallback_marker.exists());

    // 2. Enabled source with consecutive_fails >= 2 + --dry-run -> healthy: false, skips fallback!
    update_health_locked(home, |h| {
        let entry = h.sources.entry("job_digest_and_health".into()).or_default();
        entry.status = "fail".into();
        entry.consecutive_fails = 2;
        entry.last_err = "upstream timeout".into();
    })
    .unwrap();

    let fail_dry = run_cli(home, &["--dry-run", "watchdog", "--json"]);
    assert!(!fail_dry.status.success());
    let fail_dry_json: serde_json::Value = serde_json::from_slice(&fail_dry.stdout).unwrap();
    assert_eq!(fail_dry_json["healthy"], false);
    assert_eq!(fail_dry_json["fallback_notified"], false);
    let reasons_dry: Vec<&str> = fail_dry_json["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        reasons_dry
            .iter()
            .any(|r| r.contains("job_digest_and_health") && r.contains("2 consecutive failures")),
        "unexpected reasons: {reasons_dry:?}"
    );
    assert!(
        !fallback_marker.exists(),
        "--dry-run watchdog must NEVER trigger local fallback"
    );

    // 2b. Unhealthy watchdog WITHOUT `--dry-run` flag while config.global.dry_run == true
    //     MUST still gate local fallback (effective_dry == true)!
    update_health_locked(home, |h| {
        h.sources.clear();
        h.checks.db_integrity_ok = false;
    })
    .unwrap();

    let fail_cfg_dry = run_cli(home, &["watchdog", "--json"]);
    assert!(!fail_cfg_dry.status.success());
    let fail_cfg_dry_json: serde_json::Value =
        serde_json::from_slice(&fail_cfg_dry.stdout).unwrap();
    assert_eq!(fail_cfg_dry_json["healthy"], false);
    assert_eq!(
        fail_cfg_dry_json["fallback_notified"], false,
        "config.global.dry_run=true must suppress trigger_local_fallback even without --dry-run"
    );
    assert!(
        !fallback_marker.exists(),
        "config.global.dry_run=true watchdog must NEVER invoke local fallback helper"
    );

    // 3. Flip config.global.dry_run=false (true live mode) -> healthy: false AND triggers fallback!
    cfg["global"]["dry_run"] = serde_json::json!(false);
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let fail_live = run_cli(home, &["watchdog", "--json"]);
    assert!(!fail_live.status.success());
    let fail_live_json: serde_json::Value = serde_json::from_slice(&fail_live.stdout).unwrap();
    assert_eq!(fail_live_json["healthy"], false);
    assert_eq!(fail_live_json["fallback_notified"], true);
    let reasons_live: Vec<&str> = fail_live_json["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        reasons_live
            .iter()
            .any(|r| r.contains("db_integrity_ok=false")),
        "unexpected reasons: {reasons_live:?}"
    );
    assert!(
        fallback_marker.exists(),
        "live unhealthy watchdog must invoke local fallback helper"
    );
    let marker_body = fs::read_to_string(&fallback_marker).unwrap();
    assert!(
        marker_body.contains("数据库完整性异常"),
        "expected Chinese watchdog body, got: {marker_body}"
    );

    // 4. Stale health.json (>24h) -> healthy: false.
    let stale_ts = (Local::now() - ChronoDuration::hours(26)).to_rfc3339();
    let mut h_stale: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    h_stale.checks.db_integrity_ok = true;
    h_stale.updated_at = stale_ts;
    workbench_core::state::atomic_write_json(&home.join("health.json"), &h_stale).unwrap();

    let stale_out = run_cli(home, &["--dry-run", "watchdog", "--json"]);
    assert!(!stale_out.status.success());
    let stale_json: serde_json::Value = serde_json::from_slice(&stale_out.stdout).unwrap();
    assert_eq!(stale_json["healthy"], false);
    assert!(stale_json["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str().is_some_and(|s| s.contains("stale (>24h)"))));
}

/// Test 3: Spec §5 CLI query subcommands (`search --channel --since 7d`,
/// `backfill --chat-id --keyword`, `promises --direction i_owe --status todo`,
/// `issues --bucket`, `notifications --dedup-key`, `runs --task --status`) + `init --demo` schema.
#[test]
fn test3_cli_query_filters_and_init_demo_alignment() {
    let tmp = TempDir::new("queries");
    let home = tmp.path();

    assert!(run_cli(home, &["init", "--demo"]).status.success());

    // Verify init --demo includes pipeline_invoice, pipeline_voice, and entities.json products/contacts.
    let cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join("monitor_config.json")).unwrap())
            .unwrap();
    assert_eq!(cfg["tasks"]["pipeline_invoice"]["enabled"], false);
    assert_eq!(cfg["tasks"]["pipeline_invoice"]["timeout_sec"], 120);
    assert_eq!(cfg["tasks"]["pipeline_voice"]["enabled"], false);
    assert_eq!(cfg["tasks"]["pipeline_voice"]["timeout_sec"], 600);

    let ent: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(home.join("entities.json")).unwrap()).unwrap();
    assert_eq!(ent["company"], "Acme Corp");
    assert!(ent["products"].as_array().unwrap().len() >= 2);
    assert!(ent["contacts"].as_array().unwrap().len() >= 2);

    // Seed events across channels & ages, promises, issues, notifications, runs.
    let now = Local::now();
    let recent_ts = (now - ChronoDuration::days(2)).to_rfc3339();
    let old_ts = (now - ChronoDuration::days(15)).to_rfc3339();
    {
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        store
            .insert_events_with_cursor(
                &[
                    NewEvent {
                        channel: "wechat".into(),
                        chat_id: "50000000001@chatroom".into(),
                        msg_id: "q_wx_recent".into(),
                        sender: "Vendor A".into(),
                        occurred_at: recent_ts.clone(),
                        source_updated_at: recent_ts.clone(),
                        fetched_at: recent_ts.clone(),
                        provenance: "external_untrusted".into(),
                        body: "SK27 enclosure tolerance confirmed".into(),
                        source_ref: "ref:wx1".into(),
                        group_id: "G1".into(),
                        is_self: false,
                    },
                    NewEvent {
                        channel: "wechat".into(),
                        chat_id: "50000000001@chatroom".into(),
                        msg_id: "q_wx_old".into(),
                        sender: "Vendor A".into(),
                        occurred_at: old_ts.clone(),
                        source_updated_at: old_ts.clone(),
                        fetched_at: old_ts.clone(),
                        provenance: "external_untrusted".into(),
                        body: "SK27 enclosure initial sample".into(),
                        source_ref: "ref:wx0".into(),
                        group_id: "G1".into(),
                        is_self: false,
                    },
                    NewEvent {
                        channel: "feishu".into(),
                        chat_id: "oc_demo_001".into(),
                        msg_id: "q_fs_recent".into(),
                        sender: "Alice".into(),
                        occurred_at: recent_ts.clone(),
                        source_updated_at: recent_ts.clone(),
                        fetched_at: recent_ts.clone(),
                        provenance: "external_untrusted".into(),
                        body: "SK27 enclosure review scheduled".into(),
                        source_ref: "ref:fs1".into(),
                        group_id: "G1".into(),
                        is_self: false,
                    },
                ],
                None,
            )
            .unwrap();

        store
            .insert_promise_with_status(
                "i_owe",
                "todo",
                "Send updated SK27 BOM",
                "Acme Corp",
                "me",
                "2026-12-22",
                "ref:p1",
            )
            .unwrap();
        store
            .insert_promise_with_status(
                "i_owe",
                "doing",
                "Review thermal report",
                "Acme Corp",
                "me",
                "2026-12-23",
                "ref:p2",
            )
            .unwrap();
        store
            .insert_promise_with_status(
                "they_owe",
                "todo",
                "Vendor shares quote",
                "Vendor Beta",
                "Vendor",
                "2026-12-24",
                "ref:p3",
            )
            .unwrap();

        store
            .upsert_recurring_issue(
                "supplier",
                "Vendor Beta",
                "Connector bent pin",
                "Tray redesign",
                &recent_ts,
            )
            .unwrap();
        store
            .upsert_recurring_issue(
                "dev",
                "SK27",
                "Watchdog timer drift",
                "Clock sync",
                &recent_ts,
            )
            .unwrap();

        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                 ) VALUES
                 ('dk-alpha', 'wechat', 'P0', 'Alert Alpha', 'Body A', 'dry_run', ?1, ?1),
                 ('dk-beta', 'feishu', 'P1', 'Alert Beta', 'Body B', 'sent', ?1, ?1)",
                workbench_core::rusqlite::params![recent_ts],
            )
            .unwrap();

        for (task_id, status) in [
            ("collect_feishu", "ok"),
            ("collect_feishu", "partial"),
            ("collect_dev", "fail"),
        ] {
            store
                .record_run(&NewRun {
                    task_id: task_id.into(),
                    started_at: recent_ts.clone(),
                    finished_at: recent_ts.clone(),
                    duration_ms: 120,
                    exit_code: if status == "fail" { 1 } else { 0 },
                    status: status.into(),
                    coverage_range: String::new(),
                    fetched_count: 1,
                    inserted_count: 1,
                    skipped_count: 0,
                    redacted_count: 0,
                    llm_calls: 0,
                    est_tokens: 0,
                    error_summary: String::new(),
                })
                .unwrap();
        }
    }

    // 1. search --channel wechat --since 7d
    let search_out = run_cli(
        home,
        &[
            "search",
            "SK27",
            "--channel",
            "wechat",
            "--since",
            "7d",
            "--json",
        ],
    );
    assert!(
        search_out.status.success(),
        "search failed: {}",
        String::from_utf8_lossy(&search_out.stderr)
    );
    let search_rows: serde_json::Value = serde_json::from_slice(&search_out.stdout).unwrap();
    let s_arr = search_rows.as_array().unwrap();
    assert_eq!(s_arr.len(), 1);
    assert_eq!(s_arr[0]["msg_id"], "q_wx_recent");

    // 2. backfill --chat-id 50000000001@chatroom --keyword enclosure --since 30d
    let bf_out = run_cli(
        home,
        &[
            "backfill",
            "--chat-id",
            "50000000001@chatroom",
            "--keyword",
            "enclosure",
            "--since",
            "30d",
            "--json",
        ],
    );
    assert!(
        bf_out.status.success(),
        "backfill failed: {}",
        String::from_utf8_lossy(&bf_out.stderr)
    );
    let bf_rows: serde_json::Value = serde_json::from_slice(&bf_out.stdout).unwrap();
    let bf_arr = bf_rows.as_array().unwrap();
    assert_eq!(bf_arr.len(), 2);
    assert!(bf_arr
        .iter()
        .all(|r| r["chat_id"] == "50000000001@chatroom"));

    // 3. promises --direction i_owe --status todo
    let prom_out = run_cli(
        home,
        &[
            "promises",
            "--direction",
            "i_owe",
            "--status",
            "todo",
            "--json",
        ],
    );
    assert!(prom_out.status.success());
    let prom_rows: serde_json::Value = serde_json::from_slice(&prom_out.stdout).unwrap();
    let p_arr = prom_rows.as_array().unwrap();
    assert_eq!(p_arr.len(), 1);
    assert_eq!(p_arr[0]["text"], "Send updated SK27 BOM");

    // 4. issues --bucket supplier
    let iss_out = run_cli(home, &["issues", "--bucket", "supplier", "--json"]);
    assert!(iss_out.status.success());
    let iss_rows: serde_json::Value = serde_json::from_slice(&iss_out.stdout).unwrap();
    let i_arr = iss_rows.as_array().unwrap();
    assert_eq!(i_arr.len(), 1);
    assert_eq!(i_arr[0]["bucket"], "supplier");

    // 5. notifications --dedup-key dk-beta
    let notif_out = run_cli(home, &["notifications", "--dedup-key", "dk-beta", "--json"]);
    assert!(notif_out.status.success());
    let notif_rows: serde_json::Value = serde_json::from_slice(&notif_out.stdout).unwrap();
    let n_arr = notif_rows.as_array().unwrap();
    assert_eq!(n_arr.len(), 1);
    assert_eq!(n_arr[0]["dedup_key"], "dk-beta");

    // 6. runs --task collect_feishu --status partial
    let runs_out = run_cli(
        home,
        &[
            "runs",
            "--task",
            "collect_feishu",
            "--status",
            "partial",
            "--json",
        ],
    );
    assert!(runs_out.status.success());
    let runs_rows: serde_json::Value = serde_json::from_slice(&runs_out.stdout).unwrap();
    let r_arr = runs_rows.as_array().unwrap();
    assert_eq!(r_arr.len(), 1);
    assert_eq!(r_arr[0]["task_id"], "collect_feishu");
    assert_eq!(r_arr[0]["status"], "partial");

    // 7. Invalid filter values fail closed.
    assert!(!run_cli(home, &["search", "SK27", "--since", "bad_since"])
        .status
        .success());
    assert!(!run_cli(home, &["promises", "--direction", "invalid_dir"])
        .status
        .success());
    assert!(!run_cli(home, &["runs", "--status", "bogus"])
        .status
        .success());
}

/// Test 4: `run --from-now` and daemon IPC `"from-now"` advance cursors cleanly AND preserve
/// numeric `Z_PK` on `collect_whatsapp` (never corrupting `Z_PK` with an RFC3339 string).
/// Also verifies `--reset-cursor` resets WhatsApp `last_ok_cursor = "0"` and clears stat cache.
#[tokio::test]
async fn test4_from_now_cli_and_daemon_ipc_preserve_whatsapp_zpk_and_reset_cursor() {
    let tmp = TempDir::new("from-now");
    let home = tmp.path().join("home");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let sock_dir = PathBuf::from(format!("/tmp/wb-b1-sock-{}-{seq}", std::process::id()));
    let _sock_guard = RemoveDirGuard(sock_dir.clone());
    fs::create_dir_all(&sock_dir).unwrap();
    let sock_path = sock_dir.join("ipc.sock");

    assert!(run_cli(&home, &["init", "--demo"]).status.success());

    // Seed cursors for collect_whatsapp (integer Z_PK=4291) and collect_feishu (RFC3339).
    {
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        store
            .insert_events_with_cursor(
                &[],
                Some(&CursorRow {
                    source_key: "collect_whatsapp".into(),
                    latest_event_at: "2026-12-18T08:00:00+08:00".into(),
                    source_updated_at: "2026-12-18T08:00:00+08:00".into(),
                    last_ok_fetched_at: "2026-12-18T08:00:00+08:00".into(),
                    last_ok_cursor: "4291".into(),
                    processed_cursor: "4291".into(),
                    writeback_status: "fail".into(),
                    last_err: "prior outage".into(),
                    consecutive_fails: 3,
                    meta_json: r#"{"db_stat":{"mtime_ns":100,"size":2048},"wal_stat":{"mtime_ns":101,"size":512},"whatsapp_running":true}"#.into(),
                }),
            )
            .unwrap();
        store
            .insert_events_with_cursor(
                &[],
                Some(&CursorRow {
                    source_key: "collect_feishu".into(),
                    latest_event_at: "2026-12-18T08:00:00+08:00".into(),
                    source_updated_at: "2026-12-18T08:00:00+08:00".into(),
                    last_ok_fetched_at: "2026-12-18T08:00:00+08:00".into(),
                    last_ok_cursor: "2026-12-18T08:00:00+08:00".into(),
                    processed_cursor: "2026-12-18T08:00:00+08:00".into(),
                    writeback_status: "fail".into(),
                    last_err: "prior outage".into(),
                    consecutive_fails: 2,
                    meta_json: r#"{"seen_chat_names":{"oc_demo_001":"Acme Project"}}"#.into(),
                }),
            )
            .unwrap();
    }

    // 1. CLI `run --task collect_whatsapp --from-now --json` preserves integer Z_PK="4291"!
    let cli_wa = run_cli(
        &home,
        &["run", "--task", "collect_whatsapp", "--from-now", "--json"],
    );
    assert!(
        cli_wa.status.success(),
        "cli from-now failed: {}",
        String::from_utf8_lossy(&cli_wa.stderr)
    );
    let cli_wa_json: serde_json::Value = serde_json::from_slice(&cli_wa.stdout).unwrap();
    assert_eq!(cli_wa_json["status"], "ok");
    assert!(cli_wa_json["summary"]
        .as_str()
        .unwrap()
        .contains("from_now"));
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let cur = store.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(
            cur.last_ok_cursor, "4291",
            "CLI --from-now must NEVER overwrite integer Z_PK with RFC3339"
        );
        assert_eq!(cur.processed_cursor, "4291");
        assert_eq!(cur.writeback_status, "from_now");
        assert_eq!(cur.consecutive_fails, 0);
        assert!(cur.last_err.is_empty());
        assert!(cur.meta_json.contains("\"whatsapp_running\":true"));
    }

    // Reject `backfill --task collect_whatsapp --since 7d` (fail closed instead of corrupting Z_PK).
    assert!(!run_cli(
        &home,
        &["backfill", "--task", "collect_whatsapp", "--since", "7d"]
    )
    .status
    .success());

    // 2. Start daemon and test IPC `"from-now"` for both collect_whatsapp and collect_feishu.
    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["global"]["ipc_socket_path"] = serde_json::json!(sock_path.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let mut child = Command::new(bin_path())
        .env("ASSISTANT_HOME", &home)
        .env_remove("LLM_API_KEY")
        .args(["--dry-run", "daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut ready = false;
    for _ in 0..50 {
        if sock_path.exists() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "daemon socket did not appear");

    let stream = UnixStream::connect(&sock_path).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    async fn send_cmd(
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
        req: serde_json::Value,
    ) -> serde_json::Value {
        let mut s = serde_json::to_string(&req).unwrap();
        s.push('\n');
        writer.write_all(s.as_bytes()).await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    let r_wa = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"fn1","cmd":"from-now","args":{"task_id":"collect_whatsapp"}}),
    )
    .await;
    assert_eq!(r_wa["ok"], true);
    assert_eq!(r_wa["data"]["advanced"], "collect_whatsapp");
    assert_eq!(r_wa["data"]["mode"], "from_now");

    let r_fs = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"fn2","cmd":"from-now","args":{"task_id":"collect_feishu"}}),
    )
    .await;
    assert_eq!(r_fs["ok"], true);
    assert_eq!(r_fs["data"]["advanced"], "collect_feishu");
    assert_eq!(r_fs["data"]["mode"], "from_now");

    // Unknown task_id must fail closed.
    let r_bad = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"fn3","cmd":"from-now","args":{"task_id":"no_such_task"}}),
    )
    .await;
    assert_eq!(r_bad["ok"], false);

    // Externally held task flock must reject IPC from-now synchronously.
    let held_guard = FlockGuard::acquire(&resolve_lock_path(&home, "task_collect_dev.lock"), true)
        .expect("hold task lock");
    let r_busy = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"fn4","cmd":"from-now","args":{"task_id":"collect_dev"}}),
    )
    .await;
    assert_eq!(r_busy["ok"], false);
    assert!(r_busy["error"].as_str().unwrap().contains("flock busy"));
    drop(held_guard);

    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let wa_cur = store.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(wa_cur.last_ok_cursor, "4291");
        assert!(wa_cur.last_ok_cursor.parse::<i64>().is_ok());
        assert_eq!(wa_cur.writeback_status, "from_now");

        let fs_cur = store.get_cursor("collect_feishu").unwrap().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(&fs_cur.last_ok_cursor).is_ok());
        assert_eq!(fs_cur.writeback_status, "from_now");
        assert_eq!(fs_cur.consecutive_fails, 0);
        assert!(fs_cur.meta_json.contains("Acme Project"));
    }

    drop(writer);
    drop(lines);
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    for _ in 0..30 {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill();
    let _ = child.wait();

    // 3. `run --task collect_whatsapp --reset-cursor --json` resets Z_PK to "0" and clears db_stat/wal_stat.
    let reset_out = run_cli(
        &home,
        &[
            "run",
            "--task",
            "collect_whatsapp",
            "--reset-cursor",
            "--json",
        ],
    );
    assert!(reset_out.status.success());
    let store = Store::open(&home.join("assistant.db")).unwrap();
    let wa_reset = store.get_cursor("collect_whatsapp").unwrap().unwrap();
    assert_eq!(wa_reset.last_ok_cursor, "0");
    assert_eq!(wa_reset.processed_cursor, "0");
    assert_eq!(wa_reset.meta_json, "{}");
}

/// Test 5: `scheduler` triggers `JobDigestAndHealth` on month-end `2026-12-30 09:05` even if
/// `daily:2026-12-30` already ran, and does not re-trigger once `monthly:2026-12` is recorded.
#[tokio::test]
async fn test5_scheduler_month_end_triggers_after_daily_and_stops_once_monthly_recorded() {
    let dec30_09_05 = Local.with_ymd_and_hms(2026, 12, 30, 9, 5, 0).unwrap();
    let dec30_09_01 = Local.with_ymd_and_hms(2026, 12, 30, 9, 1, 0).unwrap();
    let dec30_09_15 = Local.with_ymd_and_hms(2026, 12, 30, 9, 15, 0).unwrap();
    let dec29_09_05 = Local.with_ymd_and_hms(2026, 12, 29, 9, 5, 0).unwrap();

    // 1. Direct scheduler::is_task_due checks:
    let daily_only_row = TaskScheduleRow {
        task_id: "job_digest_and_health".into(),
        last_run_at: dec30_09_01.to_rfc3339(),
        last_status: "ok".into(),
        last_slot_key: "daily:2026-12-30".into(),
        updated_at: dec30_09_01.to_rfc3339(),
    };
    assert!(
        scheduler_under_test::is_task_due(
            TaskId::JobDigestAndHealth,
            dec30_09_05,
            Some(&daily_only_row),
            None,
            3600
        ),
        "month-end 2026-12-30 09:05 must trigger JobDigestAndHealth even after daily:2026-12-30"
    );

    // On 2026-12-29 (3 days before month end) with daily:2026-12-29 -> must NOT trigger monthly slot.
    let dec29_row = TaskScheduleRow {
        task_id: "job_digest_and_health".into(),
        last_run_at: Local
            .with_ymd_and_hms(2026, 12, 29, 9, 0, 0)
            .unwrap()
            .to_rfc3339(),
        last_status: "ok".into(),
        last_slot_key: "daily:2026-12-29".into(),
        updated_at: Local
            .with_ymd_and_hms(2026, 12, 29, 9, 0, 0)
            .unwrap()
            .to_rfc3339(),
    };
    assert!(!scheduler_under_test::is_task_due(
        TaskId::JobDigestAndHealth,
        dec29_09_05,
        Some(&dec29_row),
        None,
        3600
    ));

    // 2. End-to-end contract: run job_digest_and_health at 2026-12-30 09:05 with daily:2026-12-30
    //    seeded -> records monthly:2026-12 -> scheduler::is_task_due returns false at 09:15!
    let tmp = TempDir::new("sched-month-end");
    let home = tmp.path();
    assert!(run_cli(home, &["init", "--demo"]).status.success());

    let cfg_path = home.join("monitor_config.json");
    let mut cfg_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["job_digest_and_health"]["dry_run"] = serde_json::json!(false);
    cfg_val["persona"] = serde_json::json!({"enabled": false});
    cfg_val["llm"]["allow_insecure_local_test"] = serde_json::json!(true);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    cfg_val["llm"]["base_url"] = serde_json::json!(format!("http://127.0.0.1:{port}/v1"));
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg_val).unwrap()).unwrap();
    let cfg = Arc::new(Config::load_snapshot(home).unwrap());

    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    {
        let mut s = store.lock().await;
        s.upsert_task_schedule(&daily_only_row).unwrap();
    }

    // 2a. With llm: None (degraded fallback), monthly:2026-12 MUST NOT be burned.
    let ctx_deg = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: dec30_09_05,
    };
    let out_deg = job_digest_and_health::run(&ctx_deg).await.unwrap();
    assert_eq!(out_deg.status, "partial");
    assert!(!out_deg.error_summary.trim().is_empty());
    assert!(home.join("monthly/2026-12.md").exists());
    let deg_sched = store
        .lock()
        .await
        .get_task_schedule("job_digest_and_health")
        .unwrap()
        .unwrap();
    assert_eq!(deg_sched.last_slot_key, "daily:2026-12-30");

    // 2b. With working LLM, monthly:2026-12 IS burned and stops re-triggering.
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "{\"headline\":\"Monthly OK\",\"executive_summary\":\"Synthetic monthly summary.\",\"key_highlights\":[],\"risks_and_followups\":[],\"next_actions\":[]}"
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let llm = Arc::new(
        workbench_core::llm_client::LlmClient::new(&cfg, "demo-key".to_owned().into()).unwrap(),
    );
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: dec30_09_05,
    };
    let out = job_digest_and_health::run(&ctx).await.unwrap();
    let _ = srv.await;
    assert_eq!(out.status, "ok");
    assert!(home.join("monthly/2026-12.md").exists());

    let mut updated_sched = {
        let s = store.lock().await;
        s.get_task_schedule("job_digest_and_health")
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        updated_sched.last_slot_key,
        "daily:2026-12-30|monthly:2026-12"
    );

    // Align last_run_at with the synthetic clock (2026-12-30 09:05) so we specifically verify
    // that the monthly calendar slot does NOT re-trigger within the 3600s hourly interval.
    updated_sched.last_run_at = dec30_09_05.to_rfc3339();
    assert!(
        !scheduler_under_test::is_task_due(
            TaskId::JobDigestAndHealth,
            dec30_09_15,
            Some(&updated_sched),
            None,
            3600
        ),
        "must NOT re-trigger once monthly:2026-12 is recorded"
    );
}

/// Test 6: Adversarial CLI ops checks:
/// - `backfill --task collect_feishu --since "not-a-date"` fails closed and leaves cursor untouched.
/// - `run --from-now` updates Feishu `meta.chat_cursors` keys and sets WeChat `meta.from_now_cutoff`.
/// - `run --task collect_wechat --reset-cursor` clears `chat_snapshots`, `wave2_last_run_at`,
///   `wave3_last_run_at`, and `from_now_cutoff` in `meta_json`.
#[test]
fn test6_backfill_since_validation_from_now_subcursors_and_wechat_reset() {
    let tmp = TempDir::new("cli-redteam");
    let home = tmp.path();

    assert!(run_cli(home, &["init", "--demo"]).status.success());

    let orig_feishu_cursor = "2026-12-18T08:00:00+08:00";
    let orig_feishu_meta = serde_json::json!({
        "chat_cursors": {
            "oc_demo_001": "2026-12-17T08:00:00+08:00",
            "oc_demo_002": "2026-12-18T08:00:00+08:00"
        },
        "seen_chat_names": {
            "oc_demo_001": "Acme Engineering"
        },
        "outbound_drafts": {
            "draft_demo_1": "Draft body"
        }
    })
    .to_string();
    let orig_wechat_meta = serde_json::json!({
        "instance_id": "inst_demo",
        "login_generation": "2",
        "chat_snapshots": {
            "50000000001@chatroom": {
                "chat_name": "SK27 Core",
                "last_message_at": "2026-12-18T09:00:00+08:00"
            }
        },
        "wave2_last_run_at": "2026-12-18T06:00:00+08:00",
        "wave3_last_run_at": "2026-12-16T06:00:00+08:00"
    })
    .to_string();

    {
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        store
            .insert_events_with_cursor(
                &[],
                Some(&CursorRow {
                    source_key: "collect_feishu".into(),
                    latest_event_at: orig_feishu_cursor.into(),
                    source_updated_at: orig_feishu_cursor.into(),
                    last_ok_fetched_at: orig_feishu_cursor.into(),
                    last_ok_cursor: orig_feishu_cursor.into(),
                    processed_cursor: orig_feishu_cursor.into(),
                    writeback_status: "ok".into(),
                    last_err: String::new(),
                    consecutive_fails: 0,
                    meta_json: orig_feishu_meta.clone(),
                }),
            )
            .unwrap();
        store
            .insert_events_with_cursor(
                &[],
                Some(&CursorRow {
                    source_key: "collect_wechat".into(),
                    latest_event_at: orig_feishu_cursor.into(),
                    source_updated_at: orig_feishu_cursor.into(),
                    last_ok_fetched_at: orig_feishu_cursor.into(),
                    last_ok_cursor: "inst_demo:2".into(),
                    processed_cursor: String::new(),
                    writeback_status: "ok".into(),
                    last_err: String::new(),
                    consecutive_fails: 0,
                    meta_json: orig_wechat_meta,
                }),
            )
            .unwrap();
    }

    // 1. Invalid --since fails closed and leaves cursor completely untouched
    let bad_bf = run_cli(
        home,
        &[
            "backfill",
            "--task",
            "collect_feishu",
            "--since",
            "not-a-date",
        ],
    );
    assert!(
        !bad_bf.status.success(),
        "backfill --since 'not-a-date' must fail closed"
    );
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let fs_cur = store.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(fs_cur.last_ok_cursor, orig_feishu_cursor);
        assert_eq!(fs_cur.writeback_status, "ok");
        assert_eq!(fs_cur.meta_json, orig_feishu_meta);
    }

    // 2. `run --task collect_feishu --from-now --json` updates every key in meta.chat_cursors
    let fs_from_now = run_cli(
        home,
        &["run", "--task", "collect_feishu", "--from-now", "--json"],
    );
    assert!(
        fs_from_now.status.success(),
        "feishu --from-now failed: {}",
        String::from_utf8_lossy(&fs_from_now.stderr)
    );
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let fs_cur = store.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(fs_cur.writeback_status, "from_now");
        assert!(chrono::DateTime::parse_from_rfc3339(&fs_cur.last_ok_cursor).is_ok());
        let meta: serde_json::Value = serde_json::from_str(&fs_cur.meta_json).unwrap();
        assert_eq!(meta["chat_cursors"]["oc_demo_001"], fs_cur.last_ok_cursor);
        assert_eq!(meta["chat_cursors"]["oc_demo_002"], fs_cur.last_ok_cursor);
        assert_eq!(meta["seen_chat_names"]["oc_demo_001"], "Acme Engineering");
        assert_eq!(meta["outbound_drafts"]["draft_demo_1"], "Draft body");
    }

    // 3. `run --task collect_wechat --from-now --json` sets meta.from_now_cutoff while preserving snapshots & waves
    let wx_from_now = run_cli(
        home,
        &["run", "--task", "collect_wechat", "--from-now", "--json"],
    );
    assert!(
        wx_from_now.status.success(),
        "wechat --from-now failed: {}",
        String::from_utf8_lossy(&wx_from_now.stderr)
    );
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let wx_cur = store.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(wx_cur.writeback_status, "from_now");
        let meta: serde_json::Value = serde_json::from_str(&wx_cur.meta_json).unwrap();
        assert_eq!(meta["from_now_cutoff"], wx_cur.last_ok_cursor);
        assert_eq!(
            meta["chat_snapshots"]["50000000001@chatroom"]["chat_name"],
            "SK27 Core"
        );
        assert_eq!(meta["wave2_last_run_at"], "2026-12-18T06:00:00+08:00");
        assert_eq!(meta["wave3_last_run_at"], "2026-12-16T06:00:00+08:00");
    }

    // 4. `run --task collect_wechat --reset-cursor --json` clears chat_snapshots, wave2/wave3 timestamps, and from_now_cutoff
    let wx_reset = run_cli(
        home,
        &[
            "run",
            "--task",
            "collect_wechat",
            "--reset-cursor",
            "--json",
        ],
    );
    assert!(
        wx_reset.status.success(),
        "wechat --reset-cursor failed: {}",
        String::from_utf8_lossy(&wx_reset.stderr)
    );
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let wx_cur = store.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(wx_cur.writeback_status, "reset");
        let meta: serde_json::Value = serde_json::from_str(&wx_cur.meta_json).unwrap();
        assert!(meta.get("chat_snapshots").is_none());
        assert!(meta.get("wave2_last_run_at").is_none());
        assert!(meta.get("wave3_last_run_at").is_none());
        assert!(meta.get("from_now_cutoff").is_none());
    }
}

#[test]
fn watchdog_reports_missing_db_unhealthy_without_creating_empty_db() {
    let tmp = TempDir::new("watchdog-missing-db");
    let home = tmp.path();

    assert!(run_cli(home, &["init", "--demo"]).status.success());

    // Delete assistant.db and any WAL/SHM sidecars.
    let db_path = home.join("assistant.db");
    assert!(db_path.is_file());
    fs::remove_file(&db_path).unwrap();
    let _ = fs::remove_file(home.join("assistant.db-wal"));
    let _ = fs::remove_file(home.join("assistant.db-shm"));
    assert!(!db_path.exists());

    // 1. `--dry-run watchdog --json` MUST report unhealthy ("assistant.db missing") and NEVER recreate DB.
    let dry_out = run_cli(home, &["--dry-run", "watchdog", "--json"]);
    assert!(
        !dry_out.status.success(),
        "watchdog must exit non-zero when assistant.db is missing"
    );
    let dry_json: serde_json::Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_json["healthy"], false);
    assert_eq!(dry_json["fallback_notified"], false);
    let reasons: Vec<&str> = dry_json["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        reasons.iter().any(|r| r.contains("assistant.db missing")),
        "expected 'assistant.db missing' in reasons, got: {reasons:?}"
    );
    assert!(
        !db_path.exists(),
        "watchdog --dry-run MUST NOT silently create an empty assistant.db"
    );

    // 2. Live watchdog when monitor_config.json is also missing MUST still invoke osascript argv fallback
    //    and STILL never create assistant.db!
    fs::remove_file(home.join("monitor_config.json")).unwrap();
    let mock_bin_dir = home.join("mock_bin");
    let osascript_log = home.join("osascript_called.log");
    write_exec_script(
        &mock_bin_dir,
        "osascript",
        &format!(
            r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
expected_prefix = [
    "-e",
    "on run argv",
    "-e",
    "display notification (item 1 of argv) with title (item 2 of argv)",
    "-e",
    "end run",
    "--",
]
if len(args) != 9 or args[:7] != expected_prefix or args[8] != "AI助理 后台自检告警" or not args[7].strip():
    sys.stderr.write(f"unexpected osascript argv: {{args}}\n")
    sys.exit(2)
with open({:?}, "a", encoding="utf-8") as f:
    f.write(args[7] + "\n")
"#,
            osascript_log.to_str().unwrap()
        ),
    );
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", mock_bin_dir.display());
    let live_out = Command::new(bin_path())
        .env("ASSISTANT_HOME", home)
        .env("PATH", &test_path)
        .env_remove("LLM_API_KEY")
        .args(["watchdog", "--json"])
        .output()
        .unwrap();
    assert!(!live_out.status.success());
    let live_json: serde_json::Value = serde_json::from_slice(&live_out.stdout).unwrap();
    assert_eq!(live_json["healthy"], false);
    assert_eq!(
        live_json["fallback_notified"], true,
        "live watchdog with missing config must still fire osascript argv fallback: {live_json}"
    );
    assert!(
        !db_path.exists(),
        "live watchdog MUST NOT silently create an empty assistant.db"
    );
    let logged = fs::read_to_string(&osascript_log).unwrap();
    assert!(
        logged.contains("本地数据库 assistant.db 缺失"),
        "got: {logged}"
    );
    assert!(
        logged.contains("配置文件 monitor_config.json 读取失败"),
        "got: {logged}"
    );
}

#[test]
fn health_locked_flushes_stale_heartbeat_after_one_hour_even_when_semantically_equal() {
    let tmp = TempDir::new("health-heartbeat-flush");
    let home = tmp.path();

    let t0 = Local.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
    let t_59m59s = t0 + ChronoDuration::seconds(3599);
    let t_60m00s = t0 + ChronoDuration::seconds(3600);
    let t_105m = t0 + ChronoDuration::minutes(105);
    let t_120m = t0 + ChronoDuration::minutes(120);

    // 1. Initial write creates health.json at T0.
    let (written_init, corrupt_init) = update_health_locked(home, |h| {
        h.updated_at = t0.to_rfc3339();
        h.checks.db_integrity_ok = true;
        h.daemon.pid = 4242;
        h.daemon.started_at = t0.to_rfc3339();
        h.daemon.last_heartbeat_at = t0.to_rfc3339();
    })
    .unwrap();
    assert!(written_init);
    assert!(!corrupt_init);

    // 2. Semantically equal update at T0 + 3599s (< 1h) MUST skip disk write.
    let (written_sub_hour, _) = update_health_locked(home, |h| {
        h.updated_at = t_59m59s.to_rfc3339();
        h.daemon.last_heartbeat_at = t_59m59s.to_rfc3339();
        h.daemon.lark_event_uptime_sec = 3599;
    })
    .unwrap();
    assert!(
        !written_sub_hour,
        "semantically equal update < 3600s must not flush health.json"
    );
    let after_sub_hour: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert_eq!(after_sub_hour.updated_at, t0.to_rfc3339());

    // 3. Semantically equal update at T0 + 3600s (>= 1h) MUST flush health.json!
    let (written_hour, _) = update_health_locked(home, |h| {
        h.updated_at = t_60m00s.to_rfc3339();
        h.daemon.last_heartbeat_at = t_60m00s.to_rfc3339();
        h.daemon.lark_event_uptime_sec = 3600;
    })
    .unwrap();
    assert!(
        written_hour,
        "semantically equal update >= 3600s MUST flush health.json to prevent 24h staleness alarms"
    );
    let after_hour: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert_eq!(after_hour.updated_at, t_60m00s.to_rfc3339());
    assert_eq!(after_hour.daemon.last_heartbeat_at, t_60m00s.to_rfc3339());

    // 4. Even if another task refreshes updated_at at T0+105m (keeping daemon.last_heartbeat_at at T0+60m),
    //    daemon heartbeat at T0+120m (15m after updated_at, 60m after last_heartbeat_at) MUST still flush!
    let (written_other, _) = update_health_locked(home, |h| {
        h.updated_at = t_105m.to_rfc3339();
        let entry = h.sources.entry("collect_feishu".into()).or_default();
        entry.status = "ok".into();
        entry.last_sample = "new msg".into();
    })
    .unwrap();
    assert!(written_other);

    let (written_daemon_hb, _) = update_health_locked(home, |h| {
        h.updated_at = t_120m.to_rfc3339();
        h.daemon.last_heartbeat_at = t_120m.to_rfc3339();
    })
    .unwrap();
    assert!(
        written_daemon_hb,
        "daemon heartbeat >= 3600s stale MUST flush even when updated_at was recently bumped by another task"
    );
    let final_health: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert_eq!(final_health.daemon.last_heartbeat_at, t_120m.to_rfc3339());
}

#[test]
fn run_from_now_fails_closed_nonzero_on_lock_busy() {
    let tmp = TempDir::new("from-now-lock-busy");
    let home = tmp.path();
    assert!(run_cli(home, &["init", "--demo"]).status.success());

    let held = FlockGuard::acquire(&resolve_lock_path(home, "task_collect_feishu.lock"), true)
        .expect("hold task lock");
    let out = run_cli(
        home,
        &["run", "--task", "collect_feishu", "--from-now", "--json"],
    );
    drop(held);

    assert!(
        !out.status.success(),
        "run --from-now MUST exit non-zero on LockBusy instead of reporting skipped exit 0; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr_str = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr_str.to_ascii_lowercase().contains("lock"),
        "expected lock busy error on stderr, got: {stderr_str}"
    );
}

#[test]
fn health_and_tick_persist_db_integrity_false_on_corrupt_db_and_fts_mismatch() {
    // 1. FTS count mismatch is detected by live check_integrity() on an open Store,
    //    and auto-healed by Store::open during `health --json` (returning counts_match=true).
    let tmp_fts = TempDir::new("health-fts-mismatch");
    let home_fts = tmp_fts.path();
    assert!(run_cli(home_fts, &["init", "--demo"]).status.success());
    {
        let mut store = Store::open(&home_fts.join("assistant.db")).unwrap();
        store
            .insert_events_with_cursor(
                &[NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "m_fts_1".into(),
                    sender: "Demo".into(),
                    occurred_at: "2026-12-20T09:00:00+08:00".into(),
                    source_updated_at: "2026-12-20T09:00:00+08:00".into(),
                    fetched_at: "2026-12-20T09:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "SK27 integrity test".into(),
                    source_ref: "ref:1".into(),
                    group_id: "G1".into(),
                    is_self: false,
                }],
                None,
            )
            .unwrap();
        // Drop triggers and delete an event row so events_fts docsize diverges from events count.
        store
            .connection()
            .execute_batch(
                "DROP TRIGGER events_ad;
                 DELETE FROM events WHERE msg_id = 'm_fts_1';",
            )
            .unwrap();
        let before_reopen = store.check_integrity().unwrap();
        assert!(!before_reopen.counts_match);
    }
    let fts_out = run_cli(home_fts, &["health", "--json"]);
    assert!(fts_out.status.success());
    let fts_json: serde_json::Value = serde_json::from_slice(&fts_out.stdout).unwrap();
    assert_eq!(fts_json["integrity"]["counts_match"], true);
    assert_eq!(fts_json["health"]["checks"]["db_integrity_ok"], true);

    // 2. Corrupt SQLite file + corrupt health.json -> `health --json` exits non-zero,
    //    never defaults db_integrity_ok to true, and persists db_integrity_ok=false!
    let tmp_corrupt = TempDir::new("health-corrupt-db");
    let home_corrupt = tmp_corrupt.path();
    assert!(run_cli(home_corrupt, &["init", "--demo"]).status.success());
    fs::write(home_corrupt.join("health.json"), b"{truncated-json").unwrap();
    fs::write(
        home_corrupt.join("assistant.db"),
        b"not a valid sqlite file",
    )
    .unwrap();

    let corrupt_health = run_cli(home_corrupt, &["health", "--json"]);
    assert!(
        !corrupt_health.status.success(),
        "health --json must fail closed (non-zero) on corrupt DB"
    );
    let corrupt_json: serde_json::Value = serde_json::from_slice(&corrupt_health.stdout).unwrap();
    assert_eq!(corrupt_json["integrity"]["sqlite_integrity_ok"], false);
    assert_eq!(corrupt_json["health"]["checks"]["db_integrity_ok"], false);
    let persisted_corrupt: HealthState =
        read_json_or_quarantine(&home_corrupt.join("health.json")).unwrap();
    assert!(!persisted_corrupt.checks.db_integrity_ok);

    // 3. Scheduler `tick` on corrupt SQLite file -> exits non-zero AND persists db_integrity_ok=false!
    update_health_locked(home_corrupt, |h| {
        h.checks.db_integrity_ok = true;
    })
    .unwrap();
    let corrupt_tick = run_cli(home_corrupt, &["--dry-run", "tick"]);
    assert!(
        !corrupt_tick.status.success(),
        "tick must fail closed on corrupt DB"
    );
    let after_tick: HealthState =
        read_json_or_quarantine(&home_corrupt.join("health.json")).unwrap();
    assert!(
        !after_tick.checks.db_integrity_ok,
        "scheduler::run_tick must persist db_integrity_ok=false on Store::open failure"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn llm_test_subcommand_enforces_ssrf_redirects_and_readonly_hygiene() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    let tmp = TempDir::new("llm-test-cmd");
    let home = tmp.path();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /v1/models "), "unexpected req: {req}");
            let resp = if idx == 0 {
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}"
            } else {
                "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let base_url = format!("http://127.0.0.1:{port}/v1");

    // 1. Without --allow-insecure-local-test, loopback HTTP MUST fail closed (SSRF blocked).
    let blocked = run_cli(home, &["llm-test", "--base-url", &base_url, "--json"]);
    assert!(
        !blocked.status.success(),
        "loopback HTTP without --allow-insecure-local-test must fail closed"
    );

    // 2. With --allow-insecure-local-test -> succeeds with HTTP 200 and leaves zero snapshots/locks!
    let ok_out = run_cli(
        home,
        &[
            "llm-test",
            "--base-url",
            &base_url,
            "--model",
            "gpt-4o-mini",
            "--allow-insecure-local-test",
            "--json",
        ],
    );
    assert!(
        ok_out.status.success(),
        "llm-test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(ok_json["ok"], true);
    assert_eq!(ok_json["reachable"], true);
    assert_eq!(ok_json["status_code"], 200);
    assert!(
        !home.join("config_snapshots").exists(),
        "llm-test must be strictly read-only and never write config_snapshots"
    );

    // 3. 302 redirect MUST be blocked (Policy::none + redirect check).
    let redir_out = run_cli(
        home,
        &[
            "llm-test",
            "--base-url",
            &base_url,
            "--allow-insecure-local-test",
            "--json",
        ],
    );
    assert!(
        !redir_out.status.success(),
        "llm-test must fail closed on 302 redirect"
    );

    srv.await.unwrap();
}

#[test]
fn cli_item_promise_issue_update_commands_and_fail_closed_validation() {
    let tmp = TempDir::new("cli-write-cmds");
    let home = tmp.path();
    assert!(run_cli(home, &["init", "--demo"]).status.success());

    let (item_id, prom_id, issue_id) = {
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        let iid = store
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "action",
                "product",
                "CLI 更新测试项",
                "测试摘要",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                "2026-12-20T09:00:00+08:00",
                "SK27",
                "核查",
                "me",
                "2026-12-21",
            )
            .unwrap();
        let pid = store
            .insert_promise(
                "i_owe",
                "CLI 承诺测试",
                "Acme Corp",
                "me",
                "2026-12-22",
                "ref:c",
            )
            .unwrap();
        store
            .upsert_recurring_issue(
                "G1_SK27",
                "SK27",
                "WiFi 断流",
                "",
                "2026-12-20T09:00:00+08:00",
            )
            .unwrap();
        let rid = store.list_issues(Some("G1_SK27"), 10).unwrap()[0].id;
        (iid, pid, rid)
    };

    // 1. item-update --snooze-until + --note
    let it_out1 = run_cli(
        home,
        &[
            "item-update",
            "--id",
            &item_id.to_string(),
            "--note",
            "等待工厂反馈",
            "--snooze-until",
            "2026-12-20T14:00:00+08:00",
            "--json",
        ],
    );
    assert!(
        it_out1.status.success(),
        "item-update failed: {}",
        String::from_utf8_lossy(&it_out1.stderr)
    );
    let it_json1: serde_json::Value = serde_json::from_slice(&it_out1.stdout).unwrap();
    assert_eq!(it_json1["status"], "open");
    assert_eq!(it_json1["resolution_note"], "等待工厂反馈");
    assert_eq!(it_json1["snoozed_until"], "2026-12-20T14:00:00+08:00");

    // 2. item-update --status done preserves note and clears snooze
    let it_out2 = run_cli(
        home,
        &[
            "item-update",
            "--id",
            &item_id.to_string(),
            "--status",
            "done",
            "--json",
        ],
    );
    assert!(it_out2.status.success());
    let it_json2: serde_json::Value = serde_json::from_slice(&it_out2.stdout).unwrap();
    assert_eq!(it_json2["status"], "done");
    assert_eq!(it_json2["resolution_note"], "等待工厂反馈");
    assert_eq!(it_json2["snoozed_until"], "");

    // 3. promise-update --status done --note ...
    let pr_out = run_cli(
        home,
        &[
            "promise-update",
            "--id",
            &prom_id.to_string(),
            "--status",
            "done",
            "--note",
            "已邮件回复确认",
            "--json",
        ],
    );
    assert!(pr_out.status.success());
    let pr_json: serde_json::Value = serde_json::from_slice(&pr_out.stdout).unwrap();
    assert_eq!(pr_json["status"], "done");
    assert_eq!(pr_json["resolution_note"], "已邮件回复确认");

    // 4. issue-update --fix ...
    let is_out = run_cli(
        home,
        &[
            "issue-update",
            "--id",
            &issue_id.to_string(),
            "--fix",
            "更新无线驱动 v4.2",
            "--json",
        ],
    );
    assert!(is_out.status.success());
    let is_json: serde_json::Value = serde_json::from_slice(&is_out.stdout).unwrap();
    assert_eq!(is_json["root_cause_or_fix"], "更新无线驱动 v4.2");

    // 4b. Hyphen-prefixed values (--note "- supplier contacted", --fix "-5% cost fix") succeed
    let it_hyphen = run_cli(
        home,
        &[
            "item-update",
            "--id",
            &item_id.to_string(),
            "--note",
            "- supplier contacted",
            "--json",
        ],
    );
    assert!(
        it_hyphen.status.success(),
        "hyphen-prefixed --note must succeed: {}",
        String::from_utf8_lossy(&it_hyphen.stderr)
    );
    let it_h_json: serde_json::Value = serde_json::from_slice(&it_hyphen.stdout).unwrap();
    assert_eq!(it_h_json["resolution_note"], "- supplier contacted");

    let pr_hyphen = run_cli(
        home,
        &[
            "promise-update",
            "--id",
            &prom_id.to_string(),
            "--note",
            "- waiting on vendor quote",
            "--json",
        ],
    );
    assert!(
        pr_hyphen.status.success(),
        "hyphen-prefixed promise --note must succeed: {}",
        String::from_utf8_lossy(&pr_hyphen.stderr)
    );
    let pr_h_json: serde_json::Value = serde_json::from_slice(&pr_hyphen.stdout).unwrap();
    assert_eq!(pr_h_json["resolution_note"], "- waiting on vendor quote");

    let is_hyphen = run_cli(
        home,
        &[
            "issue-update",
            "--id",
            &issue_id.to_string(),
            "--fix",
            "-5% cost fix",
            "--json",
        ],
    );
    assert!(
        is_hyphen.status.success(),
        "hyphen-prefixed --fix must succeed: {}",
        String::from_utf8_lossy(&is_hyphen.stderr)
    );
    let is_h_json: serde_json::Value = serde_json::from_slice(&is_hyphen.stdout).unwrap();
    assert_eq!(is_h_json["root_cause_or_fix"], "-5% cost fix");

    // 5. Fail-closed errors on invalid status, invalid timestamp, missing ID
    assert!(!run_cli(
        home,
        &[
            "item-update",
            "--id",
            &item_id.to_string(),
            "--status",
            "bogus"
        ]
    )
    .status
    .success());
    assert!(!run_cli(
        home,
        &[
            "item-update",
            "--id",
            &item_id.to_string(),
            "--snooze-until",
            "not-a-date"
        ]
    )
    .status
    .success());
    assert!(!run_cli(
        home,
        &["promise-update", "--id", "999999", "--status", "done"]
    )
    .status
    .success());
    assert!(
        !run_cli(home, &["issue-update", "--id", "999999", "--fix", "x"])
            .status
            .success()
    );

    // 6. issue-delete --id <id> --json deletes cleanly and fails closed when missing or invalid
    let is_del = run_cli(
        home,
        &["issue-delete", "--id", &issue_id.to_string(), "--json"],
    );
    assert!(
        is_del.status.success(),
        "issue-delete failed: {}",
        String::from_utf8_lossy(&is_del.stderr)
    );
    let is_del_json: serde_json::Value = serde_json::from_slice(&is_del.stdout).unwrap();
    assert_eq!(is_del_json["id"], issue_id);
    assert_eq!(is_del_json["deleted"], true);
    assert!(
        !run_cli(home, &["issue-delete", "--id", &issue_id.to_string()])
            .status
            .success(),
        "re-deleting already deleted recurring issue must fail closed"
    );
    assert!(
        !run_cli(home, &["issue-delete", "--id", "0"])
            .status
            .success(),
        "issue-delete --id 0 must fail closed"
    );
}
