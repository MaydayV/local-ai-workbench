#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::state::{
    read_json_or_quarantine, resolve_lock_path, update_health_locked, FlockGuard, HealthState,
};
use workbench_core::store::{CursorRow, NewEvent, Store};
use workbench_tasks::{
    collect_dev, collect_feishu, collect_wechat, dispatch_task, job_digest_and_health, TaskContext,
    TaskId,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
            "wb-b0-sd-{prefix}-{}-{nanos}-{seq}",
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

fn save_and_load_config(home: &Path, val: &serde_json::Value) -> Arc<Config> {
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

fn base_config_json() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "allow_hard_p0_night": false,
            "flood_threshold_msgs": 50,
            "flood_threshold_hours": 6,
            "max_concurrent_tasks": 2,
            "redact_outbound": true,
            "dry_run": true
        },
        "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini",
            "task_models": {},
            "daily_call_cap": 100,
            "monthly_call_cap": 2000,
            "max_response_bytes": 1048576,
            "timeout_sec": 10,
            "allow_insecure_local_test": false
        },
        "tasks": {
            "collect_feishu": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": true },
            "collect_dev": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": true },
            "job_digest_and_health": { "enabled": true, "interval_sec": 3600, "timeout_sec": 60, "dry_run": true }
        },
        "channels": {
            "wechat": {},
            "whatsapp": {},
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_001"
            },
            "dev": {},
            "invoice": {},
            "voice": {},
            "integrations": {}
        },
        "groups": {}
    })
}

async fn read_http_request_body(sock: &mut tokio::net::TcpStream) -> String {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;
    loop {
        let n = sock.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&raw[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(hend) = header_end {
            if raw.len() >= hend + content_len {
                break;
            }
        }
    }
    if let Some(hend) = header_end {
        let end = (hend + content_len).min(raw.len());
        String::from_utf8_lossy(&raw[hend..end]).to_string()
    } else {
        String::new()
    }
}

/// 1. Partial failure in `collect_feishu` & `collect_dev` preserves `last_ok_cursor` / `last_ok_fetched_at`
///    and monotonically increments `consecutive_fails` in both `cursors` and `health.json`.
#[tokio::test]
async fn partial_failure_preserves_cursor_and_increments_consecutive_fails() {
    let tmp = TempDir::new("partial-cursor");
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let lark_mode = home.join("lark_mode");
    let gh_mode = home.join("gh_mode");
    fs::write(&lark_mode, "ok").unwrap();
    fs::write(&gh_mode, "ok").unwrap();

    // Strict lark-cli mock validating exact subcommands and flags (exit 2 on unexpected flags).
    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/bin/sh
mode=$(cat "{}")
if [ "$1" = "im" ] && [ "$2" = "+chat-messages-list" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--chat-id" ] || [ -z "$6" ] || [ "$7" != "--order" ] || [ "$9" != "--no-reactions" ]; then
    echo "unexpected im args: $*" >&2
    exit 2
  fi
  order="$8"
  shift 9
  if [ "$1" != "--page-all" ] || [ "$2" != "--page-limit" ] || [ "$4" != "--json" ]; then
    echo "unexpected im pagination args: $*" >&2
    exit 2
  fi
  limit="$3"
  if [ "$#" -eq 4 ] && [ "$order" = "desc" ] && [ "$limit" = "1" ]; then
    :
  elif [ "$#" -eq 6 ] && [ "$5" = "--start" ] && [ -n "$6" ] && [ "$order" = "asc" ] && [ "$limit" = "5" ]; then
    :
  else
    echo "unexpected im order/trailing args (order=$order limit=$limit): $*" >&2
    exit 2
  fi
  echo '{{"ok":true,"data":{{"items":[{{"message_id":"om_ok_1","chat_id":"oc_demo_001","sender":"Demo","occurred_at":"2026-12-20T09:00:00+08:00","body":"Acme Corp status"}}]}}}}'
elif [ "$1" = "mail" ] && [ "$2" = "+triage" ]; then
  if [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "INBOX" ] && [ "$7" = "--max" ] && [ "$8" = "50" ] && [ "$9" = "--json" ]; then
    if [ "$mode" = "partial" ]; then
      echo "mail upstream error for 13800138000" >&2
      exit 1
    fi
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  elif [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "SENT" ] && [ "$7" = "--max" ] && [ "$8" = "20" ] && [ "$9" = "--json" ]; then
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  else
    echo "unexpected mail args: $*" >&2
    exit 2
  fi
elif [ "$1" = "calendar" ] && [ "$2" = "+agenda" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    echo "unexpected calendar args: $*" >&2
    exit 2
  fi
  echo '{{"ok":true,"data":{{"items":[]}}}}'
elif [ "$1" = "task" ] && [ "$2" = "+get-my-tasks" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    echo "unexpected task args: $*" >&2
    exit 2
  fi
  echo '{{"ok":true,"data":{{"items":[]}}}}'
else
  echo "unexpected subcommand: $*" >&2
  exit 2
fi
"#,
            lark_mode.display()
        ),
    );

    // Strict gh mock validating exact `api --paginate --slurp <ep>` and single-page `api <ep>` shapes.
    let gh_script = write_exec_script(
        &bin_dir,
        "gh",
        &format!(
            r#"#!/bin/sh
mode=$(cat "{}")
if [ "$#" -eq 4 ] && [ "$1" = "api" ] && [ "$2" = "--paginate" ] && [ "$3" = "--slurp" ]; then
  ep="$4"
  if [ "$ep" = "/orgs/acme-demo/repos?per_page=100" ]; then
    echo '[[{{"full_name":"acme-demo/core","updated_at":"2026-12-20T09:00:00Z"}}]]'
  elif [ "$ep" = "/notifications?participating=true" ]; then
    if [ "$mode" = "partial" ]; then
      echo "github rate limit" >&2
      exit 1
    fi
    echo '[[]]'
  else
    echo "unexpected paginated endpoint: $ep" >&2
    exit 2
  fi
elif [ "$#" -eq 2 ] && [ "$1" = "api" ]; then
  ep="$2"
  if [ "$ep" = "/repos/acme-demo/core/issues?state=open&sort=updated&direction=desc&per_page=30" ]; then
    echo '[]'
  elif [ "$ep" = "/repos/acme-demo/core/dependabot/alerts?state=open&per_page=10" ]; then
    echo '[]'
  elif [ "$ep" = "/repos/acme-demo/core/actions/runs?per_page=5" ]; then
    echo '{{"workflow_runs":[]}}'
  else
    echo "unexpected single-page endpoint: $ep" >&2
    exit 2
  fi
else
  echo "unexpected gh args: $*" >&2
  exit 2
fi
"#,
            gh_mode.display()
        ),
    );

    let mut cfg_val = base_config_json();
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_feishu"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_dev"]["dry_run"] = serde_json::json!(false);
    cfg_val["channels"]["feishu"]["monitored_chat_ids"] = serde_json::json!(["oc_demo_001"]);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": [],
        "include_participating": true,
        "local_git_roots": [],
        "ignore_ci_activity": true
    });
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());
    cfg_val["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_script.to_str().unwrap());

    let cfg = save_and_load_config(home, &cfg_val);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 10, 0).unwrap(),
    };

    // Baseline successful runs establish last_ok_cursor and last_ok_fetched_at.
    let f_ok = dispatch_task(TaskId::CollectFeishu, &ctx).await.unwrap();
    assert_eq!(f_ok.status, "ok");
    let d_ok = dispatch_task(TaskId::CollectDev, &ctx).await.unwrap();
    assert_eq!(d_ok.status, "ok");

    let (f_base_cur, d_base_cur) = {
        let s = store.lock().await;
        (
            s.get_cursor("collect_feishu").unwrap().unwrap(),
            s.get_cursor("collect_dev").unwrap().unwrap(),
        )
    };
    assert!(!f_base_cur.last_ok_cursor.is_empty());
    assert!(!f_base_cur.last_ok_fetched_at.is_empty());
    assert_eq!(f_base_cur.consecutive_fails, 0);
    assert!(!d_base_cur.last_ok_cursor.is_empty());
    assert!(!d_base_cur.last_ok_fetched_at.is_empty());
    assert_eq!(d_base_cur.consecutive_fails, 0);

    let health_base: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    let f_health_ok_ts = health_base.sources["collect_feishu"]
        .last_ok_fetched_at
        .clone();
    let d_health_ok_ts = health_base.sources["collect_dev"]
        .last_ok_fetched_at
        .clone();
    assert!(!f_health_ok_ts.is_empty());
    assert!(!d_health_ok_ts.is_empty());

    // Trigger 2 consecutive partial failures on both tasks.
    fs::write(&lark_mode, "partial").unwrap();
    fs::write(&gh_mode, "partial").unwrap();

    for expected_fails in [1u32, 2u32] {
        tokio::time::sleep(Duration::from_millis(15)).await;
        let f_part = dispatch_task(TaskId::CollectFeishu, &ctx).await.unwrap();
        assert_eq!(f_part.status, "partial");
        assert!(!f_part.error_summary.is_empty());

        let d_part = dispatch_task(TaskId::CollectDev, &ctx).await.unwrap();
        assert_eq!(d_part.status, "partial");
        assert!(!d_part.error_summary.is_empty());

        let s = store.lock().await;
        let f_cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(f_cur.writeback_status, "partial");
        assert_eq!(f_cur.last_ok_cursor, f_base_cur.last_ok_cursor);
        assert_eq!(f_cur.last_ok_fetched_at, f_base_cur.last_ok_fetched_at);
        assert_eq!(f_cur.consecutive_fails, expected_fails);

        let d_cur = s.get_cursor("collect_dev").unwrap().unwrap();
        assert_eq!(d_cur.writeback_status, "partial");
        assert_eq!(d_cur.last_ok_cursor, d_base_cur.last_ok_cursor);
        assert_eq!(d_cur.last_ok_fetched_at, d_base_cur.last_ok_fetched_at);
        assert_eq!(d_cur.consecutive_fails, expected_fails);
        drop(s);

        let h: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
        let fh = &h.sources["collect_feishu"];
        assert_eq!(fh.status, "partial");
        assert_eq!(fh.consecutive_fails, expected_fails);
        assert_eq!(fh.last_ok_fetched_at, f_health_ok_ts);
        assert!(!fh.last_err.is_empty());

        let dh = &h.sources["collect_dev"];
        assert_eq!(dh.status, "partial");
        assert_eq!(dh.consecutive_fails, expected_fails);
        assert_eq!(dh.last_ok_fetched_at, d_health_ok_ts);
        assert!(!dh.last_err.is_empty());
    }
}

/// 2. `scheduler::run_tick` executes due tasks in real `assistant-core` subprocesses,
///    enforces `timeout_sec`, never swallows errors, records `failed_tasks` in `TickReport`,
///    and honors per-task `flock` busy skipping.
#[test]
fn scheduler_subprocess_enforces_timeout_records_failures_and_flock_busy() {
    let tmp = TempDir::new("sched-timeout");
    let home = tmp.path();
    assert!(run_cli(home, &["init", "--demo"]).status.success());

    let bin_dir = home.join("bin");
    // Slow gh mock spawns a child sleep and hangs for 30s -> must be killpg'd at timeout_sec=2.
    let gh_slow = write_exec_script(
        &bin_dir,
        "gh-slow",
        r#"#!/bin/sh
if [ "$#" -ne 4 ] || [ "$1" != "api" ] || [ "$2" != "--paginate" ] || [ "$3" != "--slurp" ]; then
  echo "unexpected gh args: $*" >&2
  exit 2
fi
sleep 30 &
wait
"#,
    );

    // Failing lark-cli mock exits 1 with PII in stderr -> must be recorded as fail and redacted.
    let lark_fail = write_exec_script(
        &bin_dir,
        "lark-fail",
        r#"#!/bin/sh
if [ "$1" = "im" ] && [ "$2" = "+chat-messages-list" ]; then
  echo "fatal feishu auth failure phone=13800138000" >&2
  exit 1
fi
echo "unexpected args: $*" >&2
exit 2
"#,
    );

    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["global"]["notify_window"] = serde_json::json!("00:00-23:59");
    cfg["tasks"]["collect_dev"] = serde_json::json!({
        "enabled": true,
        "interval_sec": 900,
        "timeout_sec": 2,
        "dry_run": true
    });
    cfg["tasks"]["collect_feishu"] = serde_json::json!({
        "enabled": true,
        "interval_sec": 900,
        "timeout_sec": 15,
        "dry_run": true
    });
    cfg["tasks"]["job_digest_and_health"]["enabled"] = serde_json::json!(false);
    cfg["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": [],
        "ignore_ci_activity": true
    });
    cfg["channels"]["feishu"]["monitored_chat_ids"] = serde_json::json!(["oc_demo_001"]);
    cfg["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_slow.to_str().unwrap());
    cfg["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_fail.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let start = Instant::now();
    let tick_out = run_cli(home, &["--dry-run", "tick"]);
    let elapsed = start.elapsed();

    assert!(
        tick_out.status.success(),
        "tick should complete and report failures in TickReport: stderr={}",
        String::from_utf8_lossy(&tick_out.stderr)
    );
    assert!(
        elapsed < Duration::from_secs(12),
        "tick must kill hung 30s subprocess near timeout_sec=2, elapsed={elapsed:?}"
    );

    let report: serde_json::Value = serde_json::from_slice(&tick_out.stdout).unwrap();
    assert_eq!(report["paused"], false);
    assert_eq!(report["failed_tasks"], 2);

    let outcomes = report["outcomes"].as_array().unwrap();
    let dev_out = outcomes
        .iter()
        .find(|o| o["task_id"] == "CollectDev")
        .expect("CollectDev outcome must be recorded");
    assert_eq!(dev_out["status"], "fail");
    assert!(
        dev_out["error_summary"]
            .as_str()
            .unwrap()
            .contains("timed out"),
        "expected timeout summary, got: {}",
        dev_out["error_summary"]
    );

    let feishu_out = outcomes
        .iter()
        .find(|o| o["task_id"] == "CollectFeishu")
        .expect("CollectFeishu outcome must be recorded");
    assert_eq!(feishu_out["status"], "fail");
    let feishu_err = feishu_out["error_summary"].as_str().unwrap();
    assert!(!feishu_err.contains("13800138000"));

    // Verify task_schedule recorded last_run_at so immediate second tick skips both tasks.
    let store = Store::open(&home.join("assistant.db")).unwrap();
    assert!(store.get_task_schedule("collect_dev").unwrap().is_some());
    assert!(store.get_task_schedule("collect_feishu").unwrap().is_some());

    let tick2 = run_cli(home, &["--dry-run", "tick"]);
    assert!(tick2.status.success());
    let report2: serde_json::Value = serde_json::from_slice(&tick2.stdout).unwrap();
    assert_eq!(report2["outcomes"].as_array().unwrap().len(), 0);

    // Verify per-task flock skips cleanly in `assistant-core run --task ... --json`.
    let _held = FlockGuard::acquire(&resolve_lock_path(home, "task_collect_dev.lock"), true)
        .expect("acquire test lock");
    let busy_out = run_cli(home, &["run", "--task", "collect_dev", "--json"]);
    assert!(busy_out.status.success());
    let stdout_str = String::from_utf8_lossy(&busy_out.stdout);
    assert_eq!(
        stdout_str.trim().lines().count(),
        1,
        "--json run output must be single-line JSON"
    );
    let busy_json: serde_json::Value = serde_json::from_str(stdout_str.trim()).unwrap();
    assert_eq!(busy_json["status"], "skipped");
    assert!(busy_json["summary"]
        .as_str()
        .unwrap()
        .contains("flock busy"));
}

/// 3. `job_digest_and_health`:
///    - 00:30 -> hourly health check only (NO `digest-YYYY-MM-DD`, 0 LLM calls)
///    - 09:05 -> runs digest, excludes G5 (`channel == "invoice"`, `group_id == "G5_invoice"`, `g5_invoice` config)
///               from LLM batches, reserves quota in `llm_call_ledger`, records `last_slot_key`
///    - 09:20 -> skips duplicate digest (0 LLM calls)
#[tokio::test]
async fn digest_clock_gate_dedup_slot_g5_isolation_and_llm_quota() {
    let tmp = TempDir::new("digest-gate-g5");
    let home = tmp.path();
    let bin_dir = home.join("bin");

    // Strict mock lark-cli for live DM dispatch (`im +messages-send --as bot --msg-type text --content <json> ...`).
    let lark_dm = write_exec_script(
        &bin_dir,
        "lark-dm",
        r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if len(args) < 2 or args[0] != "im" or args[1] != "+messages-send":
    sys.stderr.write(f"unexpected lark-cli subcommand: {args}\n")
    sys.exit(2)
if "--text" in args:
    sys.stderr.write("deprecated --text flag rejected\n")
    sys.exit(2)
seen = {}
has_json = False
i = 2
while i < len(args):
    a = args[i]
    if a == "--json":
        if has_json:
            sys.exit(2)
        has_json = True
        i += 1
    elif a in ("--as", "--user-id", "--msg-type", "--content", "--idempotency-key"):
        if a in seen or i + 1 >= len(args):
            sys.exit(2)
        seen[a] = args[i + 1]
        i += 2
    else:
        sys.stderr.write(f"unexpected lark-cli flag: {a}\n")
        sys.exit(2)
if (
    not has_json
    or seen.get("--as") != "bot"
    or seen.get("--user-id") != "ou_demo_001"
    or not seen.get("--idempotency-key", "").strip()
):
    sys.stderr.write(f"unexpected lark-cli flags: {seen}\n")
    sys.exit(2)
idem = seen["--idempotency-key"].strip()
msg_type = seen.get("--msg-type")
payload = json.loads(seen["--content"])
if idem.startswith(("digest-", "p0-radar-", "p0-snooze-")):
    if (
        msg_type != "interactive"
        or not isinstance(payload, dict)
        or payload.get("schema") != "2.0"
        or not isinstance(payload.get("header"), dict)
        or not isinstance(payload.get("body"), dict)
    ):
        sys.stderr.write(f"expected Card 2.0 for {idem}, got {msg_type}: {payload}\n")
        sys.exit(2)
else:
    if (
        msg_type != "text"
        or not isinstance(payload, dict)
        or not isinstance(payload.get("text"), str)
        or not payload["text"].strip()
    ):
        sys.stderr.write("invalid --content JSON payload\n")
        sys.exit(2)
print(json.dumps({"ok": True, "data": {"message_id": "om_digest_demo_001"}}))
"#,
    );

    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let at_00_30 = Local.with_ymd_and_hms(2026, 12, 20, 0, 30, 0).unwrap();
    let at_09_05 = Local.with_ymd_and_hms(2026, 12, 20, 9, 5, 0).unwrap();
    let at_09_20 = Local.with_ymd_and_hms(2026, 12, 20, 9, 20, 0).unwrap();
    let ev_ts = at_00_30.to_rfc3339();

    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_g1".into(),
                    msg_id: "g1_m1".into(),
                    sender: "Eng".into(),
                    occurred_at: ev_ts.clone(),
                    source_updated_at: ev_ts.clone(),
                    fetched_at: ev_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SK27 board bringup passed".into(),
                    source_ref: "ref:g1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_g2".into(),
                    msg_id: "g2_m1".into(),
                    sender: "Supply".into(),
                    occurred_at: ev_ts.clone(),
                    source_updated_at: ev_ts.clone(),
                    fetched_at: ev_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "Battery pack lead time 2 weeks".into(),
                    source_ref: "ref:g2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "invoice".into(),
                    chat_id: "oc_demo_inv_chan".into(),
                    msg_id: "g5_chan".into(),
                    sender: "Finance".into(),
                    occurred_at: ev_ts.clone(),
                    source_updated_at: ev_ts.clone(),
                    fetched_at: ev_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_CHANNEL_INVOICE_AMOUNT_9999".into(),
                    source_ref: "ref:g5c".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_inv_grp".into(),
                    msg_id: "g5_grp".into(),
                    sender: "Finance".into(),
                    occurred_at: ev_ts.clone(),
                    source_updated_at: ev_ts.clone(),
                    fetched_at: ev_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_GROUPID_INVOICE_TAX_8888".into(),
                    source_ref: "ref:g5g".into(),
                    group_id: "G5_invoice".into(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_g5_cfg".into(),
                    msg_id: "g5_cfg".into(),
                    sender: "Finance".into(),
                    occurred_at: ev_ts.clone(),
                    source_updated_at: ev_ts.clone(),
                    fetched_at: ev_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_CONFIG_INVOICE_7777".into(),
                    source_ref: "ref:g5k".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    // Mock LLM server: captures every request body and validates chat completions JSON schema.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_srv = Arc::clone(&captured_bodies);
    let call_count = Arc::new(AtomicUsize::new(0));
    let calls_srv = Arc::clone(&call_count);

    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let req_body = read_http_request_body(&mut sock).await;
            let req_json: serde_json::Value = serde_json::from_str(&req_body).unwrap();
            assert!(req_json.get("model").and_then(|v| v.as_str()).is_some());
            assert!(req_json
                .get("messages")
                .and_then(|v| v.as_array())
                .is_some());
            assert_eq!(
                req_json
                    .pointer("/response_format/type")
                    .and_then(|v| v.as_str()),
                Some("json_object")
            );
            captured_srv.lock().await.push(req_body.clone());
            let idx = calls_srv.fetch_add(1, Ordering::SeqCst);

            let content_json = if req_body.contains("Reduce group summaries") {
                serde_json::json!({
                    "headline": "Morning Brief Ready",
                    "p0_actions": [],
                    "p1_followup": [{ "title": "SK27", "detail": "Bringup passed", "source_ref": "ref:g1" }],
                    "calendar_conflicts": [],
                    "health_notes": ["DB OK"]
                })
                .to_string()
            } else {
                serde_json::json!({
                    "group": format!("G{idx}"),
                    "urgent_p0": [],
                    "pending_p1": [],
                    "promises": [],
                    "risks": []
                })
                .to_string()
            };

            let resp_body = serde_json::json!({
                "choices": [{ "message": { "content": content_json } }],
                "usage": { "total_tokens": 40 }
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = sock.write_all(http.as_bytes()).await;
        }
    });

    let mut cfg_val = base_config_json();
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["job_digest_and_health"]["dry_run"] = serde_json::json!(false);
    cfg_val["llm"]["base_url"] = serde_json::json!(format!("http://127.0.0.1:{port}/v1"));
    cfg_val["llm"]["allow_insecure_local_test"] = serde_json::json!(true);
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_dm.to_str().unwrap());
    let mut g1 = BTreeMap::new();
    g1.insert("SK27".to_owned(), vec!["oc_demo_g1".to_owned()]);
    cfg_val["groups"] = serde_json::json!({
        "g1_products": g1,
        "g2_supply": ["oc_demo_g2"],
        "g5_invoice": ["oc_demo_g5_cfg"]
    });
    let cfg = save_and_load_config(home, &cfg_val);
    let api_key = {
        let _guard = ENV_LOCK.lock().await;
        std::env::set_var("LLM_API_KEY", "demo-test-key-0001");
        let k = get_llm_api_key().unwrap();
        std::env::remove_var("LLM_API_KEY");
        k
    };
    let llm = Arc::new(LlmClient::new(&cfg, api_key).unwrap());

    // Step A: 00:30 -> hourly health check ONLY, NO digest enqueued, 0 LLM calls.
    let ctx_00_30 = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: at_00_30,
    };
    let out_00_30 = dispatch_task(TaskId::JobDigestAndHealth, &ctx_00_30)
        .await
        .unwrap();
    assert_eq!(out_00_30.status, "ok");
    assert_eq!(out_00_30.llm_calls, 0);
    assert_eq!(call_count.load(Ordering::SeqCst), 0);
    assert!(!home.join("daily/2026-12-20.md").exists());
    {
        let s = store.lock().await;
        assert!(s.list_notifications(10).unwrap().is_empty());
        let sched = s
            .get_task_schedule("job_digest_and_health")
            .unwrap()
            .unwrap();
        assert_eq!(sched.last_slot_key, "");
    }

    // Step B: 09:05 -> runs digest with ONLY G1_SK27 + G2_supply (2 map + 1 reduce = 3 calls); G5 excluded!
    let ctx_09_05 = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: at_09_05,
    };
    let out_09_05 = dispatch_task(TaskId::JobDigestAndHealth, &ctx_09_05)
        .await
        .unwrap();
    assert_eq!(out_09_05.status, "ok");
    assert_eq!(out_09_05.llm_calls, 3);
    assert_eq!(call_count.load(Ordering::SeqCst), 3);
    assert!(home.join("daily/2026-12-20.md").exists());

    let bodies = captured_bodies.lock().await.clone();
    assert_eq!(bodies.len(), 3);
    for body in &bodies {
        assert!(!body.contains("SECRET_G5_CHANNEL_INVOICE_AMOUNT_9999"));
        assert!(!body.contains("SECRET_G5_GROUPID_INVOICE_TAX_8888"));
        assert!(!body.contains("SECRET_G5_CONFIG_INVOICE_7777"));
        assert!(!body.contains("G5_invoice"));
    }

    {
        let s = store.lock().await;
        let notifs = s.list_notifications(10).unwrap();
        assert_eq!(notifs.len(), 1);
        assert_eq!(notifs[0].dedup_key, "digest-2026-12-20");
        assert_eq!(notifs[0].status, "sent");

        let sched = s
            .get_task_schedule("job_digest_and_health")
            .unwrap()
            .unwrap();
        assert_eq!(sched.last_slot_key, "daily:2026-12-20");

        let ledger_count: i64 = s
            .connection()
            .query_row("SELECT COUNT(*) FROM llm_call_ledger", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ledger_count, 3);
    }

    // Step C: 09:20 -> skips duplicate digest!
    let ctx_09_20 = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: at_09_20,
    };
    let out_09_20 = dispatch_task(TaskId::JobDigestAndHealth, &ctx_09_20)
        .await
        .unwrap();
    assert_eq!(out_09_20.status, "ok");
    assert_eq!(out_09_20.llm_calls, 0);
    assert_eq!(call_count.load(Ordering::SeqCst), 3);

    // Step D: Quota cap enforcement falls back cleanly to degraded mode without leaking G5.
    let mut cap_cfg_val = cfg_val;
    cap_cfg_val["llm"]["daily_call_cap"] = serde_json::json!(1);
    let cap_cfg = save_and_load_config(home, &cap_cfg_val);
    let next_day_08_30 = Local.with_ymd_and_hms(2026, 12, 21, 8, 30, 0).unwrap();
    let next_day_09_05 = Local.with_ymd_and_hms(2026, 12, 21, 9, 5, 0).unwrap();
    let next_ts = next_day_08_30.to_rfc3339();
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_g1".into(),
                    msg_id: "g1_day2".into(),
                    sender: "Eng".into(),
                    occurred_at: next_ts.clone(),
                    source_updated_at: next_ts.clone(),
                    fetched_at: next_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SK27 day2 regression check".into(),
                    source_ref: "ref:g1d2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_g2".into(),
                    msg_id: "g2_day2".into(),
                    sender: "Supply".into(),
                    occurred_at: next_ts.clone(),
                    source_updated_at: next_ts.clone(),
                    fetched_at: next_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "Day2 supplier shipment update".into(),
                    source_ref: "ref:g2d2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "invoice".into(),
                    chat_id: "oc_demo_inv_chan".into(),
                    msg_id: "g5_day2".into(),
                    sender: "Finance".into(),
                    occurred_at: next_ts.clone(),
                    source_updated_at: next_ts.clone(),
                    fetched_at: next_ts,
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_DAY2_INVOICE_LEAK_GUARD".into(),
                    source_ref: "ref:g5d2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }
    let ctx_cap = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cap_cfg,
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: next_day_09_05,
    };
    let _out_cap = job_digest_and_health::run(&ctx_cap).await.unwrap();
    // Day2 has 2 non-G5 groups (needs 2 map + 1 reduce = 3 calls); daily_call_cap=1 allows only 1 call,
    // then `reserve_llm_call` rejects call #2 and triggers degraded fallback (3 + 1 = 4 total calls).
    assert_eq!(call_count.load(Ordering::SeqCst), 4);
    let deg_md = fs::read_to_string(home.join("daily/2026-12-21.md")).unwrap();
    assert!(deg_md.contains(job_digest_and_health::DEGRADED_MARKER));
    assert!(!deg_md.contains("SECRET_G5_DAY2_INVOICE_LEAK_GUARD"));
    assert!(!deg_md.contains("SECRET_G5_CHANNEL_INVOICE_AMOUNT_9999"));
    assert!(!deg_md.contains("SECRET_G5_GROUPID_INVOICE_TAX_8888"));
    assert!(!deg_md.contains("SECRET_G5_CONFIG_INVOICE_7777"));

    srv.abort();
}

/// 4. Daemon hardening:
///    - `init` creates `logs/`, `locks/` (0700), `run/` (0700)
///    - Socket outside managed dirs does NOT chmod parent dir, but socket itself is 0600
///    - `pause` persists to `monitor_config.json`, updates `health.json`, rejects IPC `run`, skips `tick`
///    - IPC rejects >64KB request line with JSON error
///    - `reload` updates BOTH `paused` and `dry_run` + `health.json`
#[tokio::test]
async fn daemon_pause_persists_blocks_run_and_tick_reload_and_oversize_ipc() {
    let tmp = TempDir::new("daemon");
    let home = tmp.path().join("home");
    // Use a short path under /tmp so macOS sockaddr_un.sun_path (104-byte limit) is never exceeded,
    // while keeping the socket parent strictly outside assistant_home to test chmod guard.
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let external_sock_dir = PathBuf::from(format!("/tmp/wb-sock-{}-{seq}", std::process::id()));
    struct RemoveDirGuard(PathBuf);
    impl Drop for RemoveDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _ext_guard = RemoveDirGuard(external_sock_dir.clone());
    fs::create_dir_all(&external_sock_dir).unwrap();
    fs::set_permissions(&external_sock_dir, Permissions::from_mode(0o755)).unwrap();
    let sock_path = external_sock_dir.join("ipc.sock");

    // 1. init --demo creates logs/, 0700 locks/, 0700 run/
    let init_out = run_cli(&home, &["init", "--demo"]);
    assert!(init_out.status.success());
    assert!(home.join("logs").is_dir());
    assert_eq!(
        fs::metadata(home.join("locks"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(home.join("run")).unwrap().permissions().mode() & 0o777,
        0o700
    );

    // Point ipc_socket_path outside assistant_home and start with global.dry_run=false
    // (using a harmless noop lark-cli that honors the real `[event] ready` + stdin-EOF contract).
    let bin_dir = home.join("bin");
    let lark_noop = write_exec_script(
        &bin_dir,
        "lark-noop",
        "#!/bin/sh\necho \"[event] ready event_key=$3\" >&2\ncat >/dev/null\n",
    );
    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["global"]["dry_run"] = serde_json::json!(false);
    cfg["global"]["paused"] = serde_json::json!(false);
    cfg["global"]["ipc_socket_path"] = serde_json::json!(sock_path.to_str().unwrap());
    cfg["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_noop.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let mut child = Command::new(bin_path())
        .env("ASSISTANT_HOME", &home)
        .env_remove("LLM_API_KEY")
        .args(["daemon"])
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
        if let Ok(Some(st)) = child.try_wait() {
            let mut err_buf = String::new();
            if let Some(mut se) = child.stderr.take() {
                use std::io::Read;
                let _ = se.read_to_string(&mut err_buf);
            }
            panic!("daemon exited early ({st}): stderr={err_buf}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "daemon socket did not appear");

    // Unmanaged socket parent dir MUST retain 0o755 (not chmodded to 0o700); socket itself MUST be 0o600.
    assert_eq!(
        fs::metadata(&external_sock_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Wait briefly for all 3 mock event subscribers to emit `[event] ready` into health.json.
    let mut bus_ready = false;
    for _ in 0..40 {
        if let Ok(raw) = fs::read_to_string(home.join("health.json")) {
            if let Ok(h) = serde_json::from_str::<serde_json::Value>(&raw) {
                if h.pointer("/daemon/lark_event_connected")
                    .and_then(|v| v.as_bool())
                    == Some(true)
                {
                    bus_ready = true;
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(bus_ready, "lark event bus did not become ready");

    // Watchdog detects daemon via locks/daemon.lock.
    let wd_out = run_cli(&home, &["watchdog", "--json"]);
    assert!(wd_out.status.success());
    let wd_json: serde_json::Value = serde_json::from_slice(&wd_out.stdout).unwrap();
    assert_eq!(wd_json["daemon_running"], true);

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

    // Pause via IPC -> must persist to monitor_config.json and update health.json.
    let pause_resp = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"p1","cmd":"pause"}),
    )
    .await;
    assert_eq!(pause_resp["ok"], true);
    assert_eq!(pause_resp["data"]["paused"], true);

    let disk_cfg = Config::load_snapshot(&home).unwrap();
    assert!(
        disk_cfg.global.paused,
        "pause must persist global.paused=true to monitor_config.json"
    );
    let h_paused: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(h_paused.global_paused);

    // IPC `run` while paused must be rejected.
    let run_paused = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"r1","cmd":"run","args":{"task_id":"job_digest_and_health"}}),
    )
    .await;
    assert_eq!(run_paused["ok"], false);
    assert!(run_paused["error"].as_str().unwrap().contains("paused"));

    // `tick` while paused must immediately skip all tasks.
    let tick_paused = run_cli(&home, &["tick"]);
    assert!(tick_paused.status.success());
    let tick_json: serde_json::Value = serde_json::from_slice(&tick_paused.stdout).unwrap();
    assert_eq!(tick_json["paused"], true);
    assert!(tick_json["outcomes"].as_array().unwrap().is_empty());

    // Oversize IPC line (>64KB) must return JSON error response cleanly.
    let oversize_req = format!(
        "{{\"id\":\"big\",\"cmd\":\"status\",\"pad\":\"{}\"}}\n",
        "A".repeat(70 * 1024)
    );
    writer.write_all(oversize_req.as_bytes()).await.unwrap();
    let oversize_line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let oversize_resp: serde_json::Value = serde_json::from_str(&oversize_line).unwrap();
    assert_eq!(oversize_resp["ok"], false);
    assert!(oversize_resp["error"].as_str().unwrap().contains("65536"));

    // Modify monitor_config.json on disk (paused=false, dry_run=true) and reload via IPC.
    let mut updated_cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    updated_cfg["global"]["paused"] = serde_json::json!(false);
    updated_cfg["global"]["dry_run"] = serde_json::json!(true);
    fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&updated_cfg).unwrap(),
    )
    .unwrap();

    let reload_resp = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"rel1","cmd":"reload"}),
    )
    .await;
    assert_eq!(reload_resp["ok"], true);
    assert_eq!(reload_resp["data"]["reloaded"], true);
    assert_eq!(reload_resp["data"]["paused"], false);
    assert_eq!(reload_resp["data"]["dry_run"], true);

    let status_after = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"st2","cmd":"status"}),
    )
    .await;
    assert_eq!(status_after["ok"], true);
    assert_eq!(status_after["data"]["paused"], false);
    assert_eq!(status_after["data"]["dry_run"], true);

    let h_after: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(!h_after.global_paused);

    // Config rollback restores earlier snapshot's `dry_run` and `paused` flags.
    let mut snaps: Vec<String> = fs::read_dir(home.join("config_snapshots"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json"))
        .collect();
    snaps.sort();
    assert!(!snaps.is_empty(), "expected config snapshots to exist");
    let first_snap = snaps[0].clone();
    let rb_resp = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"rb1","cmd":"config-rollback","args":{"snapshot":first_snap}}),
    )
    .await;
    assert_eq!(rb_resp["ok"], true);
    assert_eq!(rb_resp["data"]["rolled_back_to"], first_snap);

    // Trigger IPC `run` twice concurrently on a slow task -> 2nd must be rejected while running,
    // and `kill` cleans it up cleanly with no zombie key in `status.running_tasks`.
    let gh_slow = write_exec_script(&bin_dir, "gh-daemon-slow", "#!/bin/sh\nsleep 30\n");
    let mut slow_cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    slow_cfg["global"]["paused"] = serde_json::json!(false);
    slow_cfg["global"]["dry_run"] = serde_json::json!(true);
    slow_cfg["tasks"]["collect_dev"] = serde_json::json!({
        "enabled": true,
        "interval_sec": 900,
        "timeout_sec": 30,
        "dry_run": true
    });
    slow_cfg["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": []
    });
    slow_cfg["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_slow.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&slow_cfg).unwrap()).unwrap();
    let rel_slow = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"rel2","cmd":"reload"}),
    )
    .await;
    assert_eq!(rel_slow["ok"], true);

    let run1 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"run1","cmd":"run","args":{"task_id":"collect_dev"}}),
    )
    .await;
    assert_eq!(run1["ok"], true);
    assert_eq!(run1["data"]["started"], "collect_dev");

    let run2 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"run2","cmd":"run","args":{"task_id":"collect_dev"}}),
    )
    .await;
    assert_eq!(run2["ok"], false);
    assert!(run2["error"].as_str().unwrap().contains("already running"));

    let kill_resp = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"kill1","cmd":"kill","args":{"task_id":"collect_dev"}}),
    )
    .await;
    assert_eq!(kill_resp["ok"], true);
    assert_eq!(kill_resp["data"]["killed"], "collect_dev");

    drop(writer);
    drop(lines);

    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let mut exited = false;
    for _ in 0..30 {
        if let Ok(Some(st)) = child.try_wait() {
            assert!(st.success(), "daemon shutdown failed: {st}");
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
        panic!("daemon did not exit cleanly");
    }
    assert!(!sock_path.exists());
}

/// 5. `collect_feishu` redacts outbound `mail.body` before persisting to `cursors.meta_json`.
#[tokio::test]
async fn collect_feishu_redacts_outbound_mail_body_in_cursor_meta_json() {
    let tmp = TempDir::new("feishu-redact-meta");
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let phase_file = home.join("phase");
    fs::write(&phase_file, "1").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/bin/sh
phase=$(cat "{}")
if [ "$1" = "mail" ] && [ "$2" = "+triage" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--folder" ] || [ "$6" != "INBOX" ] || [ "$7" != "--max" ] || [ "$8" != "50" ] || [ "$9" != "--json" ] || [ "$#" -ne 9 ]; then
    echo "unexpected mail args: $*" >&2
    exit 2
  fi
  if [ "$phase" = "1" ]; then
    cat <<'JSON'
{{"ok":true,"data":{{"items":[
  {{"id":"mail_out_sec_1","from":"me@example.com","subject":"Acme Corp Quote","body":"Reach me at 13800138000, tax 91310000MA1FL1234X, 验证码 482910","occurred_at":"2026-12-20T09:00:00+08:00","direction":"outbound","draft_id":"draft_sec_01"}}
]}}}}
JSON
  else
    cat <<'JSON'
{{"ok":true,"data":{{"items":[
  {{"id":"mail_out_sec_2","from":"me@example.com","subject":"Acme Corp Quote","body":"Updated quote text call 13800138000, tax 91310000MA1FL1234X","occurred_at":"2026-12-20T09:05:00+08:00","direction":"outbound","draft_id":"draft_sec_01"}}
]}}}}
JSON
  fi
elif [ "$1" = "calendar" ] && [ "$2" = "+agenda" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    echo "unexpected calendar args: $*" >&2
    exit 2
  fi
  echo '{{"ok":true,"data":{{"items":[]}}}}'
elif [ "$1" = "task" ] && [ "$2" = "+get-my-tasks" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    echo "unexpected task args: $*" >&2
    exit 2
  fi
  echo '{{"ok":true,"data":{{"items":[]}}}}'
else
  echo "unexpected args: $*" >&2
  exit 2
fi
"#,
            phase_file.display()
        ),
    );

    let mut cfg_val = base_config_json();
    cfg_val["channels"]["feishu"]["monitored_chat_ids"] = serde_json::json!([]);
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());
    let dry_cfg = save_and_load_config(home, &cfg_val);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let ctx_dry = TaskContext {
        assistant_home: home.to_path_buf(),
        config: dry_cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 10, 0).unwrap(),
    };

    // Pass 1 (dry_run): stores hashed {sha256, len} fingerprint in cursors.meta_json (never raw PII/body).
    let out1 = collect_feishu::run(&ctx_dry).await.unwrap();
    assert_eq!(out1.inserted_count, 1);
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert!(
            !cur.meta_json.contains("13800138000"),
            "raw phone leaked into meta_json: {}",
            cur.meta_json
        );
        assert!(
            !cur.meta_json.contains("91310000MA1FL1234X"),
            "raw tax ID leaked into meta_json: {}",
            cur.meta_json
        );
        assert!(
            !cur.meta_json.contains("482910"),
            "raw OTP leaked into meta_json: {}",
            cur.meta_json
        );
        assert!(
            !cur.meta_json.contains("Reach me at"),
            "raw email body leaked into meta_json: {}",
            cur.meta_json
        );
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        let fp = &meta["outbound_drafts"]["draft_sec_01"];
        assert_eq!(fp["sha256"].as_str().map(str::len), Some(64));
        assert!(fp["len"].as_u64().is_some_and(|n| n > 0));
    }

    // Pass 1b (dry_run, edited body): dry_run MUST NOT insert preference_diff item.
    fs::write(&phase_file, "2").unwrap();
    let _ = collect_feishu::run(&ctx_dry).await.unwrap();
    {
        let s = store.lock().await;
        let diff_count: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE kind = 'preference_diff'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(diff_count, 0, "dry_run must gate store.insert_item");
    }

    // Pass 2 (live, edited body): triggers preference_diff and keeps meta_json free of PII/raw body.
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_feishu"]["dry_run"] = serde_json::json!(false);
    let live_cfg = save_and_load_config(home, &cfg_val);
    let ctx_live = TaskContext {
        assistant_home: home.to_path_buf(),
        config: live_cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 10, 0).unwrap(),
    };
    let _ = collect_feishu::run(&ctx_live).await.unwrap();
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert!(!cur.meta_json.contains("13800138000"));
        assert!(!cur.meta_json.contains("91310000MA1FL1234X"));
        assert!(!cur.meta_json.contains("Updated quote text"));
        let diff_count: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE kind = 'preference_diff'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(diff_count, 1);
    }

    // Pass 2b (live, same unedited email): must NOT produce a duplicate preference_diff item.
    let _ = collect_feishu::run(&ctx_live).await.unwrap();
    {
        let s = store.lock().await;
        let diff_count: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE kind = 'preference_diff'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(diff_count, 1);
    }
}

/// 6. Adversarial counterexample (P1 #9): Idle 0-event recovery clears prior stuck
///    `cursors.consecutive_fails > 0` and `writeback_status != "ok"` back to 0 / "ok"
///    across `collect_feishu`, `collect_dev`, and `collect_wechat`.
#[tokio::test]
async fn idle_zero_event_recovery_clears_stuck_cursor_consecutive_fails() {
    let tmp = TempDir::new("idle-recovery");
    let home = tmp.path();
    let bin_dir = home.join("bin");

    let lark_empty = write_exec_script(
        &bin_dir,
        "lark-empty",
        r#"#!/bin/sh
if [ "$1" = "im" ] && [ "$2" = "+chat-messages-list" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--chat-id" ] || [ -z "$6" ] || [ "$7" != "--order" ] || [ "$9" != "--no-reactions" ]; then
    exit 2
  fi
  order="$8"
  shift 9
  if [ "$1" != "--page-all" ] || [ "$2" != "--page-limit" ] || [ "$4" != "--json" ]; then
    exit 2
  fi
  limit="$3"
  if [ "$#" -eq 4 ] && [ "$order" = "desc" ] && [ "$limit" = "1" ]; then
    :
  elif [ "$#" -eq 6 ] && [ "$5" = "--start" ] && [ -n "$6" ] && [ "$order" = "asc" ] && [ "$limit" = "5" ]; then
    :
  else
    exit 2
  fi
  echo '{"ok":true,"data":{"items":[]}}'
elif [ "$1" = "mail" ] && [ "$2" = "+triage" ]; then
  if [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "INBOX" ] && [ "$7" = "--max" ] && [ "$8" = "50" ] && [ "$9" = "--json" ]; then
    echo '{"ok":true,"data":{"items":[]}}'
  elif [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "SENT" ] && [ "$7" = "--max" ] && [ "$8" = "20" ] && [ "$9" = "--json" ]; then
    echo '{"ok":true,"data":{"items":[]}}'
  else
    exit 2
  fi
elif [ "$1" = "calendar" ] && [ "$2" = "+agenda" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    exit 2
  fi
  echo '{"ok":true,"data":{"items":[]}}'
elif [ "$1" = "task" ] && [ "$2" = "+get-my-tasks" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    exit 2
  fi
  echo '{"ok":true,"data":{"items":[]}}'
else
  exit 2
fi
"#,
    );

    let gh_empty = write_exec_script(
        &bin_dir,
        "gh-empty",
        r#"#!/bin/sh
if [ "$#" -ne 4 ] || [ "$1" != "api" ] || [ "$2" != "--paginate" ] || [ "$3" != "--slurp" ]; then
  exit 2
fi
echo '[[]]'
"#,
    );

    // Loopback mock WeChat MCP returning unchanged conversation matching seeded snapshot.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wx_port = listener.local_addr().unwrap().port();
    let wx_srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let body = read_http_request_body(&mut sock).await;
                if body.is_empty() {
                    return;
                }
                let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let rpc_id = req.get("id").cloned().unwrap_or(serde_json::json!(1));
                if method == "initialize" {
                    let rpc = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": { "protocolVersion": "2025-11-25", "capabilities": { "tools": {} } }
                    });
                    let s = rpc.to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess_idle\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        s.len(),
                        s
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if method == "notifications/initialized" {
                    let _ = sock
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let tool = req
                    .pointer("/params/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let structured = match tool {
                    "accounts.list" => serde_json::json!({
                        "accounts": [{
                            "account_id": "acct_idle_1",
                            "instance_id": "inst_idle",
                            "login_generation": 1
                        }]
                    }),
                    "conversations.list" => serde_json::json!({
                        "instance_id": "inst_idle",
                        "login_generation": 1,
                        "conversations": [{
                            "conversation_id": "50000000001@chatroom",
                            "display_name": "Acme Project",
                            "type": "group",
                            "tags": [],
                            "last_message_at": "2026-12-20T08:00:00+08:00",
                            "last_message_preview": "All quiet",
                            "unread_count": 0,
                            "message_count": 5
                        }]
                    }),
                    _ => serde_json::json!({}),
                };
                let rpc = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": { "structuredContent": structured }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    rpc.len(),
                    rpc
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut cfg_val = base_config_json();
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_feishu"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_dev"]["dry_run"] = serde_json::json!(false);
    cfg_val["channels"]["feishu"]["monitored_chat_ids"] = serde_json::json!(["oc_demo_001"]);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": []
    });
    cfg_val["channels"]["wechat"] = serde_json::json!({
        "mcp_url": format!("http://127.0.0.1:{wx_port}/mcp"),
        "wave1_chat_ids": ["50000000001@chatroom"]
    });
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_empty.to_str().unwrap());
    cfg_val["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_empty.to_str().unwrap());

    let cfg = save_and_load_config(home, &cfg_val);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    // Seed failing cursors with consecutive_fails = 2 and writeback_status = "fail"/"partial".
    let wx_meta = serde_json::json!({
        "instance_id": "inst_idle",
        "login_generation": "1",
        "chat_snapshots": {
            "50000000001@chatroom": {
                "last_message_at": "2026-12-20T08:00:00+08:00",
                "last_message_preview": "All quiet",
                "unread_count": 0,
                "message_count": 5,
                "chat_name": "Acme Project"
            }
        }
    })
    .to_string();
    {
        let mut s = store.lock().await;
        for (key, wb, cur_val, meta) in [
            (
                "collect_feishu",
                "partial",
                "2026-12-20T08:00:00+08:00",
                "{}",
            ),
            ("collect_dev", "fail", "2026-12-20T08:00:00+08:00", "{}"),
            ("collect_wechat", "fail", "inst_idle:1", wx_meta.as_str()),
        ] {
            s.insert_events_with_cursor(
                &[],
                Some(&CursorRow {
                    source_key: key.into(),
                    latest_event_at: "2026-12-20T08:00:00+08:00".into(),
                    source_updated_at: "2026-12-20T08:00:00+08:00".into(),
                    last_ok_fetched_at: "2026-12-20T08:00:00+08:00".into(),
                    last_ok_cursor: cur_val.into(),
                    processed_cursor: String::new(),
                    writeback_status: wb.into(),
                    last_err: "prior upstream outage".into(),
                    consecutive_fails: 2,
                    meta_json: meta.into(),
                }),
            )
            .unwrap();
        }
    }

    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 30, 0).unwrap(),
    };

    assert_eq!(collect_feishu::run(&ctx).await.unwrap().status, "ok");
    assert_eq!(collect_dev::run(&ctx).await.unwrap().status, "ok");
    assert_eq!(collect_wechat::run(&ctx).await.unwrap().status, "ok");

    {
        let s = store.lock().await;
        for key in ["collect_feishu", "collect_dev", "collect_wechat"] {
            let cur = s.get_cursor(key).unwrap().unwrap();
            assert_eq!(
                cur.consecutive_fails, 0,
                "{key} fails must clear on idle recovery"
            );
            assert_eq!(cur.writeback_status, "ok", "{key} status must reset to ok");
            assert!(cur.last_err.is_empty(), "{key} last_err must clear");
        }
        let wx_cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        assert_eq!(wx_cur.last_ok_cursor, "inst_idle:1");
    }

    wx_srv.abort();
}

/// 7. Adversarial counterexample (P1 #9): A `dry_run` task outcome (both non-empty `"dry_run"`
///    and idle 0-event under `dry_run: true`) MUST preserve prior live `health.json`
///    `consecutive_fails >= 2`, `status`, `last_err`, and `last_ok_fetched_at`.
#[tokio::test]
async fn dry_run_outcome_preserves_prior_live_health_outage() {
    let tmp = TempDir::new("dry-preserves-health");
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let lark_mode = home.join("lark_mode");
    fs::write(&lark_mode, "msg").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-dry-check",
        &format!(
            r#"#!/bin/sh
mode=$(cat "{}")
if [ "$1" = "im" ] && [ "$2" = "+chat-messages-list" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--chat-id" ] || [ -z "$6" ] || [ "$7" != "--order" ] || [ "$9" != "--no-reactions" ]; then
    exit 2
  fi
  order="$8"
  shift 9
  if [ "$1" != "--page-all" ] || [ "$2" != "--page-limit" ] || [ "$4" != "--json" ]; then
    exit 2
  fi
  limit="$3"
  if [ "$#" -eq 4 ] && [ "$order" = "desc" ] && [ "$limit" = "1" ]; then
    :
  elif [ "$#" -eq 6 ] && [ "$5" = "--start" ] && [ -n "$6" ] && [ "$order" = "asc" ] && [ "$limit" = "5" ]; then
    :
  else
    exit 2
  fi
  if [ "$mode" = "empty" ]; then
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  else
    echo '{{"ok":true,"data":{{"items":[{{"message_id":"om_dry_1","chat_id":"oc_demo_001","sender":"Demo","occurred_at":"2026-12-20T09:00:00+08:00","body":"dry probe"}}]}}}}'
  fi
elif [ "$1" = "mail" ] && [ "$2" = "+triage" ]; then
  if [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "INBOX" ] && [ "$7" = "--max" ] && [ "$8" = "50" ] && [ "$9" = "--json" ]; then
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  elif [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "SENT" ] && [ "$7" = "--max" ] && [ "$8" = "20" ] && [ "$9" = "--json" ]; then
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  else
    exit 2
  fi
elif [ "$1" = "calendar" ] && [ "$2" = "+agenda" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    exit 2
  fi
  echo '{{"ok":true,"data":{{"items":[]}}}}'
elif [ "$1" = "task" ] && [ "$2" = "+get-my-tasks" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    exit 2
  fi
  echo '{{"ok":true,"data":{{"items":[]}}}}'
else
  exit 2
fi
"#,
            lark_mode.display()
        ),
    );

    let mut cfg_val = base_config_json();
    cfg_val["channels"]["feishu"]["monitored_chat_ids"] = serde_json::json!(["oc_demo_001"]);
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());
    let dry_cfg = save_and_load_config(home, &cfg_val);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    // Seed prior live outage in health.json.
    update_health_locked(home, |h| {
        let entry = h.sources.entry("collect_feishu".into()).or_default();
        entry.status = "fail".into();
        entry.consecutive_fails = 3;
        entry.last_err = "live feishu auth expired".into();
        entry.last_ok_fetched_at = "2026-12-20T07:00:00+08:00".into();
    })
    .unwrap();

    let ctx_dry = TaskContext {
        assistant_home: home.to_path_buf(),
        config: dry_cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap(),
    };

    // Pass 1: dry-run with fetched events (outcome.status == "dry_run")
    let out1 = dispatch_task(TaskId::CollectFeishu, &ctx_dry)
        .await
        .unwrap();
    assert_eq!(out1.status, "dry_run");
    let h1: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    let s1 = &h1.sources["collect_feishu"];
    assert_eq!(s1.status, "fail");
    assert_eq!(s1.consecutive_fails, 3);
    assert_eq!(s1.last_err, "live feishu auth expired");
    assert_eq!(s1.last_ok_fetched_at, "2026-12-20T07:00:00+08:00");

    // Pass 2: dry-run with idle 0 events (collector returns "ok", but ctx is dry_run!)
    fs::write(&lark_mode, "empty").unwrap();
    let _out2 = dispatch_task(TaskId::CollectFeishu, &ctx_dry)
        .await
        .unwrap();
    let h2: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    let s2 = &h2.sources["collect_feishu"];
    assert_eq!(s2.status, "fail");
    assert_eq!(s2.consecutive_fails, 3);
    assert_eq!(s2.last_err, "live feishu auth expired");
    assert_eq!(s2.last_ok_fetched_at, "2026-12-20T07:00:00+08:00");

    // Pass 3: live (non-dry-run) idle recovery DOES clear the outage back to "ok" / 0.
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_feishu"]["dry_run"] = serde_json::json!(false);
    let live_cfg = save_and_load_config(home, &cfg_val);
    let ctx_live = TaskContext {
        assistant_home: home.to_path_buf(),
        config: live_cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 20, 0).unwrap(),
    };
    let out3 = dispatch_task(TaskId::CollectFeishu, &ctx_live)
        .await
        .unwrap();
    assert_eq!(out3.status, "ok");
    let h3: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    let s3 = &h3.sources["collect_feishu"];
    assert_eq!(s3.status, "ok");
    assert_eq!(s3.consecutive_fails, 0);
    assert!(s3.last_err.is_empty());
    assert_ne!(s3.last_ok_fetched_at, "2026-12-20T07:00:00+08:00");
}

/// 8. Adversarial counterexample (P1 #9): `collect_feishu` single-chat failure records `partial`
///    and still collects remaining chats, mail, and calendar; total all-source failure persists
///    incremented `cursors.consecutive_fails` without advancing `last_ok_cursor`.
#[tokio::test]
async fn collect_feishu_isolates_single_chat_failure_and_counts_all_source_outage() {
    let tmp = TempDir::new("feishu-chat-isolation");
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let mode_file = home.join("mode");
    fs::write(&mode_file, "ok").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-iso",
        &format!(
            r#"#!/bin/sh
mode=$(cat "{}")
if [ "$1" = "im" ] && [ "$2" = "+chat-messages-list" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--chat-id" ] || [ -z "$6" ] || [ "$7" != "--order" ] || [ "$9" != "--no-reactions" ]; then
    exit 2
  fi
  chat="$6"
  order="$8"
  shift 9
  if [ "$1" != "--page-all" ] || [ "$2" != "--page-limit" ] || [ "$4" != "--json" ]; then
    exit 2
  fi
  limit="$3"
  if [ "$#" -eq 4 ] && [ "$order" = "desc" ] && [ "$limit" = "1" ]; then
    :
  elif [ "$#" -eq 6 ] && [ "$5" = "--start" ] && [ -n "$6" ] && [ "$order" = "asc" ] && [ "$limit" = "5" ]; then
    :
  else
    exit 2
  fi
  if [ "$mode" = "all_fail" ]; then
    echo "all chats down phone=13800138000" >&2
    exit 1
  fi
  if [ "$mode" = "one_chat_fail" ] && [ "$chat" = "oc_demo_bad" ]; then
    echo "permission denied on oc_demo_bad" >&2
    exit 1
  fi
  if [ "$chat" = "oc_demo_good" ]; then
    echo '{{"ok":true,"data":{{"items":[{{"message_id":"om_good_'"$mode"'","chat_id":"oc_demo_good","sender":"Partner","occurred_at":"2026-12-20T09:05:00+08:00","body":"Good chat update '"$mode"'"}}]}}}}'
  else
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  fi
elif [ "$1" = "mail" ] && [ "$2" = "+triage" ]; then
  if [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "INBOX" ] && [ "$7" = "--max" ] && [ "$8" = "50" ] && [ "$9" = "--json" ]; then
    if [ "$mode" = "all_fail" ]; then
      exit 1
    fi
    if [ "$mode" = "one_chat_fail" ]; then
      echo '{{"ok":true,"data":{{"items":[{{"id":"mail_survive_1","from":"vendor@example.com","subject":"Surviving Mail","body":"Still collected","occurred_at":"2026-12-20T09:06:00+08:00","direction":"inbound"}}]}}}}'
    else
      echo '{{"ok":true,"data":{{"items":[]}}}}'
    fi
  elif [ "$#" -eq 9 ] && [ "$3" = "--as" ] && [ "$4" = "user" ] && [ "$5" = "--folder" ] && [ "$6" = "SENT" ] && [ "$7" = "--max" ] && [ "$8" = "20" ] && [ "$9" = "--json" ]; then
    if [ "$mode" = "all_fail" ]; then
      exit 1
    fi
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  else
    exit 2
  fi
elif [ "$1" = "calendar" ] && [ "$2" = "+agenda" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    exit 2
  fi
  if [ "$mode" = "all_fail" ]; then
    exit 1
  fi
  if [ "$mode" = "one_chat_fail" ]; then
    cat <<'JSON'
{{"ok":true,"data":{{"items":[
  {{"event_id":"c1","summary":"Review A","start_time":"2026-12-20T15:00:00+08:00","end_time":"2026-12-20T16:00:00+08:00"}},
  {{"event_id":"c2","summary":"Review B","start_time":"2026-12-20T15:30:00+08:00","end_time":"2026-12-20T16:30:00+08:00"}}
]}}}}
JSON
  else
    echo '{{"ok":true,"data":{{"items":[]}}}}'
  fi
elif [ "$1" = "task" ] && [ "$2" = "+get-my-tasks" ]; then
  if [ "$3" != "--as" ] || [ "$4" != "user" ] || [ "$5" != "--json" ] || [ "$#" -ne 5 ]; then
    exit 2
  fi
  if [ "$mode" = "all_fail" ]; then
    exit 1
  fi
  echo '{{"ok":true,"data":{{"items":[]}}}}'
else
  exit 2
fi
"#,
            mode_file.display()
        ),
    );

    let mut cfg_val = base_config_json();
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_feishu"]["dry_run"] = serde_json::json!(false);
    cfg_val["channels"]["feishu"]["monitored_chat_ids"] =
        serde_json::json!(["oc_demo_bad", "oc_demo_good"]);
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());
    let cfg = save_and_load_config(home, &cfg_val);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 10, 0).unwrap(),
    };

    // Baseline healthy run
    let ok_out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(ok_out.status, "ok");
    let base_cur = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    assert_eq!(base_cur.consecutive_fails, 0);
    assert!(!base_cur.last_ok_cursor.is_empty());

    // Single-chat failure: oc_demo_bad fails, but oc_demo_good + mail + calendar MUST still collect!
    fs::write(&mode_file, "one_chat_fail").unwrap();
    let part_out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(part_out.status, "partial");
    assert!(part_out.error_summary.contains("chat oc_demo_bad:"));
    assert_eq!(part_out.inserted_count, 5);
    {
        let s = store.lock().await;
        assert_eq!(
            s.search_events("Good chat update one_chat_fail", 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(s.search_events("Surviving Mail", 10).unwrap().len(), 1);
        let review_a_hits = s.search_events("Review A", 10).unwrap();
        assert_eq!(review_a_hits.len(), 2);
        assert!(review_a_hits
            .iter()
            .any(|e| e.body.contains("[CALENDAR_AGENDA]")));
        assert!(review_a_hits
            .iter()
            .any(|e| e.body.contains("[CALENDAR_CONFLICT]")));
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "partial");
        assert_eq!(cur.consecutive_fails, 1);
        assert_eq!(cur.last_ok_cursor, base_cur.last_ok_cursor);
        assert_eq!(cur.last_ok_fetched_at, base_cur.last_ok_fetched_at);
    }

    // All-source outage: returns Err(CoreError::Proc) AND increments cursors.consecutive_fails -> 2
    // without advancing last_ok_cursor or last_ok_fetched_at.
    fs::write(&mode_file, "all_fail").unwrap();
    let fail_res = collect_feishu::run(&ctx).await;
    assert!(fail_res.is_err());
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 2);
        assert_eq!(cur.last_ok_cursor, base_cur.last_ok_cursor);
        assert_eq!(cur.last_ok_fetched_at, base_cur.last_ok_fetched_at);
        assert!(!cur.last_err.is_empty());
        assert!(!cur.last_err.contains("13800138000"));
    }
}

/// 9. Adversarial counterexample (P1 #8 & P2 #15):
///    - Daemon with `paused=true` does NOT spawn `lark-cli event consume` and rejects `lark-event-restart`
///    - Fast-exiting `lark-cli` does NOT leave stale `connected=true` after `lark-event-restart`
///    - Daemon IPC `run` returns error synchronously when `task_<id>.lock` is externally held
///    - Daemon IPC `run` timeout records `"fail"` into `runs`, `task_schedule`, and `health.json`
#[tokio::test]
async fn daemon_ipc_run_flock_busy_timeout_recording_and_lark_event_gates() {
    let tmp = TempDir::new("daemon-adv");
    let home = tmp.path().join("home");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let sock_dir = PathBuf::from(format!("/tmp/wb-adv-sock-{}-{seq}", std::process::id()));
    struct RmDir(PathBuf);
    impl Drop for RmDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _rm = RmDir(sock_dir.clone());
    fs::create_dir_all(&sock_dir).unwrap();
    let sock_path = sock_dir.join("ipc.sock");

    assert!(run_cli(&home, &["init", "--demo"]).status.success());

    let bin_dir = home.join("bin");
    let lark_marker = home.join("lark_spawned.flag");
    let lark_fast_exit = write_exec_script(
        &bin_dir,
        "lark-fast-exit",
        &format!(
            "#!/bin/sh\necho spawned >> \"{}\"\nexit 1\n",
            lark_marker.display()
        ),
    );
    let gh_slow = write_exec_script(
        &bin_dir,
        "gh-ipc-timeout",
        r#"#!/bin/sh
if [ "$#" -ne 4 ] || [ "$1" != "api" ] || [ "$2" != "--paginate" ] || [ "$3" != "--slurp" ]; then
  exit 2
fi
sleep 30 &
wait
"#,
    );

    // Start daemon with paused=true and dry_run=false -> must NOT spawn lark-cli!
    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["global"]["paused"] = serde_json::json!(true);
    cfg["global"]["dry_run"] = serde_json::json!(false);
    cfg["global"]["ipc_socket_path"] = serde_json::json!(sock_path.to_str().unwrap());
    cfg["tasks"]["collect_dev"] = serde_json::json!({
        "enabled": true,
        "interval_sec": 900,
        "timeout_sec": 1,
        "dry_run": true
    });
    cfg["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": []
    });
    cfg["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_fast_exit.to_str().unwrap());
    cfg["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_slow.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let mut child = Command::new(bin_path())
        .env("ASSISTANT_HOME", &home)
        .env_remove("LLM_API_KEY")
        .args(["daemon"])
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

    // 1. Paused daemon startup must NOT have spawned lark-cli, and lark-event-restart is rejected.
    let ev_st0 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"ev0","cmd":"lark-event-status"}),
    )
    .await;
    assert_eq!(ev_st0["ok"], true);
    assert_eq!(ev_st0["data"]["pid"], 0);
    assert_eq!(ev_st0["data"]["connected"], false);
    assert!(
        !lark_marker.exists(),
        "paused daemon must never spawn lark-cli"
    );

    let ev_rst_paused = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"evp","cmd":"lark-event-restart"}),
    )
    .await;
    assert_eq!(ev_rst_paused["ok"], false);
    assert!(ev_rst_paused["error"].as_str().unwrap().contains("paused"));
    assert!(!lark_marker.exists());

    // 2. Resume daemon -> lark-event-restart spawns fast-exiting lark-cli -> watcher must cleanly
    //    reset connected=false / pid=0 (zero startup race leaving stale connected=true).
    let res_resp = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"res1","cmd":"resume"}),
    )
    .await;
    assert_eq!(res_resp["ok"], true);

    let _ev_rst = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"evr","cmd":"lark-event-restart"}),
    )
    .await;
    let mut cleared = false;
    for _ in 0..30 {
        let st = send_cmd(
            &mut writer,
            &mut lines,
            serde_json::json!({"id":"evchk","cmd":"lark-event-status"}),
        )
        .await;
        if st["data"]["connected"] == false && st["data"]["pid"] == 0 {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        cleared,
        "fast-exiting lark-cli must not leave stale connected=true"
    );

    // 3. Externally held task_collect_dev.lock -> IPC `run` MUST synchronously return flock busy error.
    let held_guard = FlockGuard::acquire(&resolve_lock_path(&home, "task_collect_dev.lock"), true)
        .expect("hold task lock");
    let busy_resp = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"busy1","cmd":"run","args":{"task_id":"collect_dev"}}),
    )
    .await;
    assert_eq!(busy_resp["ok"], false);
    assert!(
        busy_resp["error"].as_str().unwrap().contains("flock busy"),
        "expected synchronous flock busy error, got: {busy_resp}"
    );
    drop(held_guard);

    // 4. Trigger IPC `run` with timeout_sec=1 on hanging gh -> MUST record failure in runs, task_schedule, health.json.
    let run_to = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"to1","cmd":"run","args":{"task_id":"collect_dev"}}),
    )
    .await;
    assert_eq!(run_to["ok"], true);

    let mut finished = false;
    for _ in 0..80 {
        let st = send_cmd(
            &mut writer,
            &mut lines,
            serde_json::json!({"id":"poll","cmd":"status"}),
        )
        .await;
        if st["data"]["running_tasks"]
            .as_array()
            .is_some_and(|arr| arr.is_empty())
        {
            finished = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(finished, "timed-out IPC task did not finish within 8s");

    let store = Store::open(&home.join("assistant.db")).unwrap();
    let runs = store.list_runs(Some("collect_dev"), 5).unwrap();
    assert!(!runs.is_empty(), "timeout failure must be recorded in runs");
    assert_eq!(runs[0].status, "fail");
    assert!(runs[0].error_summary.contains("timed out"));

    let sched = store.get_task_schedule("collect_dev").unwrap().unwrap();
    assert_eq!(sched.last_status, "fail");

    let h: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    let dev_h = &h.sources["collect_dev"];
    assert_eq!(dev_h.status, "fail");
    assert!(dev_h.consecutive_fails >= 1);
    assert!(dev_h.last_err.contains("timed out"));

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
}

/// 10. Adversarial counterexample (P2 #15): `assistant-core run --task ... --json` skips execution
///     with `status == "skipped"` when `config.global.paused == true`.
#[test]
fn cli_run_skips_when_globally_paused() {
    let tmp = TempDir::new("cli-run-paused");
    let home = tmp.path();
    assert!(run_cli(home, &["init", "--demo"]).status.success());

    let bin_dir = home.join("bin");
    let sentinel = home.join("should_not_run.flag");
    let lark_sentinel = write_exec_script(
        &bin_dir,
        "lark-sentinel",
        &format!("#!/bin/sh\necho ran > \"{}\"\nexit 0\n", sentinel.display()),
    );

    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["global"]["paused"] = serde_json::json!(true);
    cfg["channels"]["feishu"]["monitored_chat_ids"] = serde_json::json!(["oc_demo_001"]);
    cfg["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_sentinel.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let out = run_cli(home, &["run", "--task", "collect_feishu", "--json"]);
    assert!(
        out.status.success(),
        "paused run should exit 0: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim().lines().count(), 1);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(json["status"], "skipped");
    assert!(json["summary"]
        .as_str()
        .unwrap()
        .contains("globally paused"));
    assert!(
        !sentinel.exists(),
        "paused CLI run must never invoke external tools"
    );
}

#[test]
fn cli_persona_rule_crud_accepts_hyphen_values_and_matches_json_contract() {
    let tmp = TempDir::new("cli-persona-crud");
    let home = tmp.path();
    assert!(run_cli(home, &["init", "--demo"]).status.success());

    // Upsert with hyphen-prefixed text and note using '=' form (matching Swift CLIRunner)
    let up = run_cli(
        home,
        &[
            "persona-rule-upsert",
            "--bucket=supplier",
            "--category=style",
            "--text=- Start with ETA date",
            "--status=confirmed",
            "--note=- manual override",
            "--json",
        ],
    );
    assert!(
        up.status.success(),
        "upsert failed: stderr={}",
        String::from_utf8_lossy(&up.stderr)
    );
    let up_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&up.stdout)).unwrap();
    assert_eq!(up_json["ok"], true);
    let rule_id = up_json["rule"]["id"].as_i64().unwrap();
    assert_eq!(up_json["rule"]["rule_text"], "- Start with ETA date");
    assert_eq!(up_json["rule"]["source_note"], "- manual override");

    // Update rule text ONLY (status omitted) with hyphen-prefixed text
    let upd = run_cli(
        home,
        &[
            "persona-rule-update",
            "--id",
            &rule_id.to_string(),
            "--text=- Keep replies under 3 bullets",
            "--json",
        ],
    );
    assert!(
        upd.status.success(),
        "update failed: stderr={}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let upd_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&upd.stdout)).unwrap();
    assert_eq!(upd_json["ok"], true);
    assert_eq!(upd_json["rule"]["status"], "confirmed");
    assert_eq!(
        upd_json["rule"]["rule_text"],
        "- Keep replies under 3 bullets"
    );

    // Delete rule
    let del = run_cli(
        home,
        &[
            "persona-rule-delete",
            "--id",
            &rule_id.to_string(),
            "--json",
        ],
    );
    assert!(
        del.status.success(),
        "delete failed: stderr={}",
        String::from_utf8_lossy(&del.stderr)
    );
    let del_json: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&del.stdout)).unwrap();
    assert_eq!(del_json["ok"], true);
    assert_eq!(del_json["deleted"], true);
    assert_eq!(del_json["id"], rule_id);
}
