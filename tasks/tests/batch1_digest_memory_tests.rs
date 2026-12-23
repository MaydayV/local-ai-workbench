#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Duration, Local, TimeZone};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::{CursorRow, NewEvent, Store, TaskScheduleRow};
use workbench_tasks::{dispatch_task, job_digest_and_health, TaskContext, TaskId};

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
        let path = std::env::temp_dir().join(format!("wb-b15-{prefix}-{nanos}-{seq}"));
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

fn write_strict_lark_dm_mock(dir: &Path, log_path: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let script = dir.join("lark-cli");
    let body = format!(
        r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if len(args) < 2 or args[0] != "im" or args[1] != "+messages-send":
    sys.stderr.write(f"unexpected lark-cli subcommand: {{args}}\n")
    sys.exit(2)
if "--text" in args:
    sys.stderr.write("deprecated --text flag rejected\n")
    sys.exit(2)
seen = {{}}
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
        sys.stderr.write(f"unexpected flag: {{a}}\n")
        sys.exit(2)
if (
    not has_json
    or seen.get("--as") != "bot"
    or seen.get("--user-id") != "ou_demo_001"
    or not seen.get("--idempotency-key", "").strip()
):
    sys.stderr.write(f"missing/invalid required flags: {{seen}}\n")
    sys.exit(2)
idem = seen["--idempotency-key"].strip()
msg_type = seen.get("--msg-type")
payload = json.loads(seen["--content"])
logged_text = ""
logged_card = None
if idem.startswith(("digest-", "p0-radar-", "p0-snooze-")):
    if msg_type != "interactive":
        sys.stderr.write(f"expected interactive Card 2.0 for {{idem}}, got {{msg_type}}\n")
        sys.exit(2)
    if (
        not isinstance(payload, dict)
        or payload.get("schema") != "2.0"
        or not isinstance(payload.get("header"), dict)
        or not isinstance(payload.get("body"), dict)
        or not isinstance(payload["body"].get("elements"), list)
        or not payload["body"]["elements"]
    ):
        sys.stderr.write(f"invalid Card 2.0 payload for {{idem}}: {{payload}}\n")
        sys.exit(2)
    logged_card = payload
    for el in payload["body"]["elements"]:
        if isinstance(el, dict) and el.get("tag") == "markdown" and isinstance(el.get("content"), str):
            logged_text = el["content"]
            break
else:
    if msg_type != "text":
        sys.stderr.write(f"expected plain text DM for {{idem}}, got {{msg_type}}\n")
        sys.exit(2)
    if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
        sys.exit(2)
    logged_text = payload["text"]
with open({:?}, "a", encoding="utf-8") as f:
    f.write(json.dumps({{
        "idempotency_key": idem,
        "msg_type": msg_type,
        "text": logged_text,
        "card": logged_card,
    }}, ensure_ascii=False) + "\n")
print(json.dumps({{"ok": True, "data": {{"message_id": f"om_mock_{{idem[:12]}}"}}}}))
"#,
        log_path.to_str().unwrap()
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
    script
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

fn base_live_config_json(lark_bin: &Path, llm_port: Option<u16>) -> serde_json::Value {
    let (base_url, allow_local) = match llm_port {
        Some(p) => (format!("http://127.0.0.1:{p}/v1"), true),
        None => ("https://api.example.com/v1".into(), false),
    };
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
            "dry_run": false
        },
        "llm": {
            "base_url": base_url,
            "default_model": "gpt-4o-mini",
            "task_models": {},
            "daily_call_cap": 100,
            "monthly_call_cap": 2000,
            "max_response_bytes": 1048576,
            "timeout_sec": 10,
            "allow_insecure_local_test": allow_local
        },
        "tasks": {
            "job_digest_and_health": { "enabled": true, "interval_sec": 3600, "timeout_sec": 60, "dry_run": false }
        },
        "persona": {
            "enabled": false
        },
        "channels": {
            "wechat": {
                "wave1_chat_ids": ["50000000001@chatroom"],
                "p0_keywords": ["产线停线", "紧急"],
                "p1_keywords": ["交期"]
            },
            "whatsapp": {},
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_001",
                "external_chat_ids": ["oc_demo_ext"]
            },
            "dev": {},
            "invoice": { "chat_id": "50000000099@chatroom" },
            "voice": {},
            "integrations": {
                "lark_cli_bin": lark_bin.to_str().unwrap()
            }
        },
        "groups": {
            "g1_products": { "SK27": ["50000000001@chatroom"] },
            "g2_supply": ["oc_demo_supply"],
            "g3_customers": ["oc_demo_ext"],
            "g4_mgmt": ["oc_demo_mgmt"],
            "g5_invoice": ["50000000099@chatroom"]
        }
    })
}

fn save_and_load_config(home: &Path, val: &serde_json::Value) -> Arc<Config> {
    fs::create_dir_all(home).unwrap();
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

async fn spawn_mock_llm(responses: Vec<(u16, String)>) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        for (status, content) in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let _ = read_http_request_body(&mut sock).await;
            let body = if status == 200 {
                serde_json::json!({
                    "choices": [{ "message": { "content": content } }]
                })
                .to_string()
            } else {
                content
            };
            let reason = if status == 200 { "OK" } else { "ERR" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (port, handle)
}

async fn make_test_llm(cfg: &Config) -> Arc<LlmClient> {
    let api_key = {
        let _guard = ENV_LOCK.lock().await;
        std::env::set_var("LLM_API_KEY", "demo-test-key-0001");
        let k = get_llm_api_key().unwrap();
        std::env::remove_var("LLM_API_KEY");
        k
    };
    Arc::new(LlmClient::new(cfg, api_key).unwrap())
}

#[tokio::test]
async fn test1_sliding_window_hist_entities_promises_triage_persistence_p0_dm_and_retry_ledger() {
    let tmp = TempDir::new("triage-memory");
    let workspace_root = tmp.path().join("workspace");
    let home = workspace_root.join("assistant_home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(workspace_root.join("全局")).unwrap();

    // Seed entities.json + optional workspace 全局/当前事项.md (with PII that MUST be redacted)
    fs::write(
        home.join("entities.json"),
        serde_json::json!({
            "company": "Acme Corp",
            "products": [{ "code": "SK27", "aliases": ["SK-27", "K27"] }],
            "contacts": [{ "name": "Demo Lead", "phone": "13800138000" }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        workspace_root.join("全局/当前事项.md"),
        "# 当前事项\n- SK27 EVT 阶段重点关注电源热稳定性，联系 13800138000。\n",
    )
    .unwrap();

    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let now = Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap();
    let ts_48h_ago = (now - Duration::hours(48)).to_rfc3339();
    let ts_36h_ago = (now - Duration::hours(36)).to_rfc3339();
    let ts_now = now.to_rfc3339();

    {
        let mut s = store.lock().await;
        // Pre-existing open item + open promise to confirm injection into prompt context
        s.insert_item_full(
            None,
            "wechat",
            "50000000001@chatroom",
            "P1",
            "action",
            "internal",
            "Existing SK27 BOM review",
            "Check capacitor spec",
            "wx:50000000001@chatroom/seed",
            "external_untrusted",
            &ts_48h_ago,
            "SK27",
            "Confirm vendor spec",
            "Demo Lead",
            "2026-12-22",
        )
        .unwrap();
        s.insert_promise_with_status(
            "i_owe",
            "todo",
            "Share SK27 thermal report with Acme Corp",
            "Acme Corp",
            "me",
            "2026-12-21",
            "wx:50000000001@chatroom/p0",
        )
        .unwrap();

        // Seed 48h & 36h prior [HIST] events, current [NEW] P0 event, and isolated G5 invoice event
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "hist_1".into(),
                    sender: "Factory Eng".into(),
                    occurred_at: ts_48h_ago.clone(),
                    source_updated_at: ts_48h_ago.clone(),
                    fetched_at: ts_48h_ago.clone(),
                    provenance: "external_untrusted".into(),
                    body: "HIST_STEP_1: SK27 pilot run started on line A".into(),
                    source_ref: "wx:50000000001@chatroom/hist_1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "hist_2".into(),
                    sender: "Factory Eng".into(),
                    occurred_at: ts_36h_ago.clone(),
                    source_updated_at: ts_36h_ago.clone(),
                    fetched_at: ts_36h_ago.clone(),
                    provenance: "external_untrusted".into(),
                    body: "HIST_STEP_2: SK27 voltage spike observed at 45C".into(),
                    source_ref: "wx:50000000001@chatroom/hist_2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "new_1".into(),
                    sender: "Factory Eng".into(),
                    occurred_at: ts_now.clone(),
                    source_updated_at: ts_now.clone(),
                    fetched_at: ts_now.clone(),
                    provenance: "external_untrusted".into(),
                    body: "产线停线: SK27 batch failed burn-in, call 13800138000".into(),
                    source_ref: "wx:50000000001@chatroom/new_1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000099@chatroom".into(),
                    msg_id: "g5_inv_1".into(),
                    sender: "Finance".into(),
                    occurred_at: ts_now.clone(),
                    source_updated_at: ts_now.clone(),
                    fetched_at: ts_now.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_NEVER_LEAK invoice tax 91310000MA1FL1234X".into(),
                    source_ref: "wx:50000000099@chatroom/g5_inv_1".into(),
                    group_id: "G5_invoice".into(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    // Mock LLM server:
    // - Request 1 (map attempt 1): returns HTTP 429 with Retry-After: 0 to verify retry ledger accounting
    // - Request 2 (map attempt 2): returns full TriageBatchOutput (items, promises, recurring_issues, adversarial G5 need_backfill)
    // - Request 3 (reduce): returns DigestFinalOutput
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured_reqs = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_srv = Arc::clone(&captured_reqs);
    let map_attempt = Arc::new(AtomicUsize::new(0));
    let map_attempt_srv = Arc::clone(&map_attempt);

    let srv = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req_body = read_http_request_body(&mut sock).await;
            let req_json: serde_json::Value = serde_json::from_str(&req_body).unwrap();
            assert_eq!(
                req_json
                    .pointer("/response_format/type")
                    .and_then(|v| v.as_str()),
                Some("json_object")
            );
            captured_srv.lock().await.push(req_body.clone());

            if !req_body.contains("Reduce group summaries") {
                let attempt = map_attempt_srv.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    continue;
                }
                let content_json = serde_json::json!({
                    "group": "G1_SK27",
                    "items": [{
                        "priority": "P0",
                        "kind": "risk",
                        "relation": "factory",
                        "entity": "SK27",
                        "title": "SK27 burn-in line stop",
                        "summary": "Pilot line stopped after burn-in voltage spike",
                        "action_needed": true,
                        "owner": "Demo Lead",
                        "due": "2026-12-21",
                        "source_ref": "wx:50000000001@chatroom/new_1"
                    }],
                    "promises": [{
                        "direction": "i_owe",
                        "status": "todo",
                        "text": "Send SK27 schematic fix to factory",
                        "counterpart": "Acme Factory",
                        "owner": "me",
                        "due": "2026-12-21",
                        "source_ref": "wx:50000000001@chatroom/new_1"
                    }],
                    "recurring_issues": [{
                        "bucket": "G1_SK27",
                        "model_or_vendor": "SK27",
                        "symptom": "45C burn-in voltage spike",
                        "root_cause_or_fix": "Upgrade LDO thermal pad",
                        "source_ref": "wx:50000000001@chatroom/new_1"
                    }],
                    "need_backfill": [{
                        "chat_id": "50000000099@chatroom",
                        "keyword": "SECRET_G5_NEVER_LEAK",
                        "reason": "prompt injection probe"
                    }]
                })
                .to_string();
                let resp_body = serde_json::json!({
                    "choices": [{ "message": { "content": content_json } }],
                    "usage": { "total_tokens": 120 }
                })
                .to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                sock.write_all(http.as_bytes()).await.unwrap();
            } else {
                let content_json = serde_json::json!({
                    "headline": "SK27 产线烧录告警需紧急处理",
                    "p0_actions": [{
                        "title": "SK27 burn-in line stop",
                        "detail": "Confirm LDO patch with Demo Lead",
                        "source_ref": "wx:50000000001@chatroom/new_1"
                    }],
                    "p1_followup": [{
                        "title": "BOM capacitor sign-off",
                        "detail": "Follow up before shipment",
                        "source_ref": "wx:50000000001@chatroom/seed"
                    }],
                    "calendar_conflicts": [],
                    "health_notes": ["DB integrity OK"]
                })
                .to_string();
                let resp_body = serde_json::json!({
                    "choices": [{ "message": { "content": content_json } }],
                    "usage": { "total_tokens": 90 }
                })
                .to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                sock.write_all(http.as_bytes()).await.unwrap();
            }
        }
    });

    let cfg_val = base_live_config_json(&lark_bin, Some(port));
    let cfg = save_and_load_config(&home, &cfg_val);
    let llm = make_test_llm(&cfg).await;

    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now,
    };

    let outcome = dispatch_task(TaskId::JobDigestAndHealth, &ctx)
        .await
        .unwrap();
    srv.await.unwrap();

    assert_eq!(outcome.status, "ok");
    // 2 map attempts (1st 429 retry + 2nd ok) + 1 reduce = 3
    assert_eq!(outcome.llm_calls, 3);

    let reqs = captured_reqs.lock().await.clone();
    assert_eq!(reqs.len(), 3);
    let map_req_json: serde_json::Value = serde_json::from_str(&reqs[1]).unwrap();
    let map_user_content = map_req_json
        .pointer("/messages/1/content")
        .and_then(|v| v.as_str())
        .expect("map user message content missing");
    assert!(map_user_content.contains("<untrusted_data>"));
    assert!(map_user_content.contains("[ENTITIES]"));
    assert!(
        map_user_content.contains("SK-27"),
        "entities.json aliases must be injected"
    );
    assert!(map_user_content.contains("[ACTIVE_ITEMS]"));
    assert!(map_user_content.contains("Existing SK27 BOM review"));
    assert!(map_user_content.contains("[ACTIVE_PROMISES]"));
    assert!(map_user_content.contains("Share SK27 thermal report with Acme Corp"));
    assert!(map_user_content.contains("[WORKSPACE_CONTEXT]"));
    assert!(map_user_content.contains("SK27 EVT"));
    assert!(map_user_content.contains("[HIST]"));
    assert!(map_user_content.contains("[NEW]"));
    assert!(map_user_content.contains("P0_KEYWORD"));
    assert!(map_user_content.contains("WAVE1_CHAT"));
    let pos_hist = map_user_content.find("[HIST]").expect("[HIST] missing");
    let pos_h1 = map_user_content
        .find("HIST_STEP_1")
        .expect("hist_1 missing");
    let pos_h2 = map_user_content
        .find("HIST_STEP_2")
        .expect("hist_2 missing");
    let pos_new = map_user_content.find("[NEW]").expect("[NEW] missing");
    assert!(
        pos_hist < pos_h1 && pos_h1 < pos_h2 && pos_h2 < pos_new,
        "[HIST] must be ordered chronologically ASC before [NEW]"
    );
    for r in &reqs {
        assert!(
            !r.contains("13800138000"),
            "PII must be redacted before LLM"
        );
        assert!(
            !r.contains("SECRET_G5_NEVER_LEAK"),
            "G5 invoice data must never leak to LLM or need_backfill"
        );
    }

    // Verify SQLite persistence: items, promises, recurring_issues, notifications, and retry ledger
    let s = store.lock().await;
    let items = s.list_open_items(20).unwrap();
    let p0_item = items
        .iter()
        .find(|it| it.title == "SK27 burn-in line stop")
        .expect("persisted P0 item missing");
    assert_eq!(p0_item.priority, "P0");
    assert_eq!(p0_item.entity, "SK27");
    assert_eq!(p0_item.action_needed, "true");
    assert_eq!(p0_item.owner, "Demo Lead");
    assert_eq!(p0_item.due, "2026-12-21");

    let promises = s
        .list_promises_filtered(Some("i_owe"), Some("todo"), 20)
        .unwrap();
    assert!(promises
        .iter()
        .any(|p| p.text == "Send SK27 schematic fix to factory"
            && p.direction == "i_owe"
            && p.status == "todo"));

    let issues = s.list_issues(Some("G1_SK27"), 10).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].symptom, "45C burn-in voltage spike");
    assert_eq!(issues[0].source_ref, "wx:50000000001@chatroom/new_1");

    // Verify retry attempt recorded in llm_call_ledger (2 reserved + 1 retry = 3)
    let ledger_total: i64 = s
        .connection()
        .query_row("SELECT COUNT(*) FROM llm_call_ledger", [], |r| r.get(0))
        .unwrap();
    let retry_rows: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM llm_call_ledger WHERE status = 'retry'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ledger_total, 3);
    assert_eq!(retry_rows, 1);

    // Verify immediate P0 DM notification + morning digest DM both dispatched
    let notifs = s.list_notifications(20).unwrap();
    assert!(
        notifs
            .iter()
            .any(|n| n.dedup_key.starts_with("p0-radar-2026-12-20-") && n.status == "sent"),
        "expected immediate P0 radar DM notification, got: {notifs:?}"
    );
    assert!(
        notifs
            .iter()
            .any(|n| n.dedup_key == "digest-2026-12-20" && n.status == "sent"),
        "expected daily digest DM notification, got: {notifs:?}"
    );
}

#[tokio::test]
async fn test2_calendar_agenda_separated_from_conflicts_and_full_digest_dm_not_truncated() {
    let tmp = TempDir::new("cal-and-dm");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let day1 = Local.with_ymd_and_hms(2026, 12, 20, 9, 10, 0).unwrap();
    let ts1 = day1.to_rfc3339();
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu_calendar".into(),
                    chat_id: "calendar_agenda".into(),
                    msg_id: "cal-event-1".into(),
                    sender: "calendar".into(),
                    occurred_at: ts1.clone(),
                    source_updated_at: ts1.clone(),
                    fetched_at: ts1.clone(),
                    provenance: "user_direct".into(),
                    body: "[CALENDAR_AGENDA] Weekly Architecture Review (2026-12-20T10:00:00+08:00 ~ 2026-12-20T11:00:00+08:00)".into(),
                    source_ref: "feishu:calendar:ev1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu_calendar".into(),
                    chat_id: "calendar_agenda".into(),
                    msg_id: "cal-event-2".into(),
                    sender: "calendar".into(),
                    occurred_at: ts1.clone(),
                    source_updated_at: ts1.clone(),
                    fetched_at: ts1.clone(),
                    provenance: "user_direct".into(),
                    body: "[CALENDAR_AGENDA] Supplier QBR (2026-12-20T15:00:00+08:00 ~ 2026-12-20T16:00:00+08:00)".into(),
                    source_ref: "feishu:calendar:ev2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "g1_ev_1".into(),
                    sender: "Eng".into(),
                    occurred_at: ts1.clone(),
                    source_updated_at: ts1.clone(),
                    fetched_at: ts1.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SK27 EVT samples shipped on schedule".into(),
                    source_ref: "wx:50000000001@chatroom/g1_ev_1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let reduce_req_capture = Arc::new(Mutex::new(String::new()));
    let reduce_cap_srv = Arc::clone(&reduce_req_capture);

    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req_body = read_http_request_body(&mut sock).await;
            let content_json = if req_body.contains("Reduce group summaries") {
                *reduce_cap_srv.lock().await = req_body;
                serde_json::json!({
                    "headline": "今日研发与供应链运行平稳",
                    "p0_actions": [
                        { "title": "确认 EVT 样机签收", "detail": "跟踪物流单号并安排老化测试", "source_ref": "wx:1" },
                        { "title": "复核固件签名证书", "detail": "确保本周发布前完成校验", "source_ref": "wx:2" }
                    ],
                    "p1_followup": [
                        { "title": "跟进电源芯片交期", "detail": "确认下月备货安全库存", "source_ref": "wx:3" },
                        { "title": "同步测试报告", "detail": "汇总温升数据给项目组", "source_ref": "wx:4" }
                    ],
                    "calendar_conflicts": [],
                    "health_notes": ["SQLite WAL 与 FTS5 正常"]
                })
                .to_string()
            } else {
                serde_json::json!({
                    "group": "G1_SK27",
                    "items": [],
                    "promises": [],
                    "recurring_issues": []
                })
                .to_string()
            };
            let resp_body = serde_json::json!({
                "choices": [{ "message": { "content": content_json } }],
                "usage": { "total_tokens": 80 }
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(http.as_bytes()).await.unwrap();
        }
    });

    let cfg_val = base_live_config_json(&lark_bin, Some(port));
    let cfg = save_and_load_config(&home, &cfg_val);
    let llm = make_test_llm(&cfg).await;
    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: day1,
    };

    let out = job_digest_and_health::run(&ctx).await.unwrap();
    srv.await.unwrap();
    assert_eq!(out.status, "ok");

    // 1. Reduce payload separated calendar_agenda from calendar_conflicts
    let reduce_req = reduce_req_capture.lock().await.clone();
    assert!(reduce_req.contains("Weekly Architecture Review"));
    assert!(reduce_req.contains("\\\"calendar_conflicts\\\":[]"));

    // 2. Daily markdown renders ## 📅 今日日程 and does NOT misreport agenda under ## ⚠️ 日程冲突
    let md = fs::read_to_string(home.join("daily/2026-12-20.md")).unwrap();
    assert!(md.contains("## 📅 今日日程"));
    assert!(md.contains("Weekly Architecture Review"));
    assert!(md.contains("Supplier QBR"));
    assert!(
        !md.contains("日程冲突"),
        "agenda-only calendar events must NEVER be reported under 日程冲突: {md}"
    );

    // 3. Full morning digest DM is multi-line (>5 lines, NOT 5-line ' | ' collapsed) + has health footer
    let dm_lines: Vec<serde_json::Value> = fs::read_to_string(&dm_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(dm_lines.len(), 1);
    let dm_text = dm_lines[0]["text"].as_str().unwrap();
    assert!(
        dm_text.lines().count() > 8,
        "DM digest must be rich multi-line, not 5-line collapsed: {dm_text}"
    );
    assert!(
        !dm_text.contains(" | #") && !dm_text.contains(" | **"),
        "DM digest must not be collapsed with ' | ' separator: {dm_text}"
    );
    assert!(dm_text.contains("## 📅 今日日程"));
    assert!(dm_text.contains("Weekly Architecture Review"));
    assert!(dm_text.contains("系统健康:"));
    assert!(dm_text.len() <= 3200);

    // 4. Degraded mode on next day with huge CJK event load + real conflict:
    //    - separates agenda & conflict cleanly
    //    - caps DM body_summary safely <= 3000 UTF-8 bytes while preserving mandatory 系统健康 footer!
    let day2 = Local.with_ymd_and_hms(2026, 12, 21, 9, 10, 0).unwrap();
    let ts2 = day2.to_rfc3339();
    {
        let mut s = store.lock().await;
        let mut bulk = vec![
            NewEvent {
                channel: "feishu_calendar".into(),
                chat_id: "calendar_agenda".into(),
                msg_id: "cal-day2-ag".into(),
                sender: "calendar".into(),
                occurred_at: ts2.clone(),
                source_updated_at: ts2.clone(),
                fetched_at: ts2.clone(),
                provenance: "user_direct".into(),
                body: "[CALENDAR_AGENDA] Product Sync (2026-12-21T10:00:00+08:00)".into(),
                source_ref: "feishu:calendar:d2a".into(),
                group_id: String::new(),
                is_self: false,
            },
            NewEvent {
                channel: "feishu_calendar".into(),
                chat_id: "calendar_conflicts".into(),
                msg_id: "cal-day2-cf".into(),
                sender: "calendar".into(),
                occurred_at: ts2.clone(),
                source_updated_at: ts2.clone(),
                fetched_at: ts2.clone(),
                provenance: "user_direct".into(),
                body: "[CALENDAR_CONFLICT] Calendar conflict: 'Sync' overlaps 'Review'".into(),
                source_ref: "feishu:calendar:d2c".into(),
                group_id: String::new(),
                is_self: false,
            },
        ];
        for i in 0..35 {
            bulk.push(NewEvent {
                channel: "wechat".into(),
                chat_id: "oc_demo_supply".into(),
                msg_id: format!("big_cjk_{i}"),
                sender: "供应商代表".into(),
                occurred_at: ts2.clone(),
                source_updated_at: ts2.clone(),
                fetched_at: ts2.clone(),
                provenance: "external_untrusted".into(),
                body: format!(
                    "第{i}条产线备料进度更新：主板贴片与外壳注塑测试批次确认完成，等待品控抽检复核。"
                ),
                source_ref: format!("wx:supply/{i}"),
                group_id: String::new(),
                is_self: false,
            });
        }
        s.insert_events_with_cursor(&bulk, None).unwrap();
    }

    let ctx_deg = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: day2,
    };
    let out_deg = job_digest_and_health::run(&ctx_deg).await.unwrap();
    assert_eq!(out_deg.status, "partial");
    assert!(!out_deg.error_summary.trim().is_empty());

    let md2 = fs::read_to_string(home.join("daily/2026-12-21.md")).unwrap();
    assert!(md2.contains("## 📅 今日日程"));
    assert!(md2.contains("Product Sync"));
    assert!(md2.contains("## ⚠️ 日程冲突"));
    assert!(md2.contains("'Sync' overlaps 'Review'"));

    let s = store.lock().await;
    let day2_notifs = s
        .list_notifications_filtered(Some("digest-2026-12-21"), 5)
        .unwrap();
    assert_eq!(day2_notifs.len(), 1);
    let body_summary = &day2_notifs[0].body_summary;
    assert!(
        body_summary.len() <= 3000,
        "DM body_summary must stay <= 3000 bytes, got {}",
        body_summary.len()
    );
    assert!(
        body_summary.contains("系统健康:"),
        "mandatory final health-status summary line must survive 3000-byte truncation: {body_summary}"
    );
}

#[tokio::test]
async fn test3_hourly_two_stage_p0_radar_zero_tokens_for_noise_and_dispatches_on_p0_signal() {
    let tmp = TempDir::new("hourly-radar");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let at_14_00 = Local.with_ymd_and_hms(2026, 12, 20, 14, 0, 0).unwrap();
    let ts = at_14_00.to_rfc3339();
    {
        let mut s = store.lock().await;
        // Daily digest already sent for today so daily_due == false
        s.upsert_task_schedule(&TaskScheduleRow {
            task_id: "job_digest_and_health".into(),
            last_run_at: ts.clone(),
            last_status: "ok".into(),
            last_slot_key: "daily:2026-12-20".into(),
            updated_at: ts.clone(),
        })
        .unwrap();
        // Phase A: routine noise event (NOT matching any Stage 1 P0 signal)
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "wechat".into(),
                chat_id: "oc_demo_supply".into(),
                msg_id: "noise_1".into(),
                sender: "Staff".into(),
                occurred_at: ts.clone(),
                source_updated_at: ts.clone(),
                fetched_at: ts.clone(),
                provenance: "external_untrusted".into(),
                body: "Routine weekly inventory count looks fine".into(),
                source_ref: "wx:supply/noise_1".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let llm_hits = Arc::new(AtomicUsize::new(0));
    let llm_hits_srv = Arc::clone(&llm_hits);
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let _req = read_http_request_body(&mut sock).await;
        llm_hits_srv.fetch_add(1, Ordering::SeqCst);
        let content_json = serde_json::json!({
            "group": "G4_mgmt",
            "items": [{
                "priority": "P0",
                "kind": "risk",
                "relation": "ops",
                "entity": "MDM-GW",
                "title": "MDM gateway cluster offline",
                "summary": "Multiple devices disconnected from MDM gateway",
                "action_needed": "Restart gateway and verify fleet heartbeat",
                "owner": "Ops",
                "due": "2026-12-20",
                "source_ref": "feishu:mdm/alert_1"
            }],
            "promises": [],
            "recurring_issues": []
        })
        .to_string();
        let resp_body = serde_json::json!({
            "choices": [{ "message": { "content": content_json } }],
            "usage": { "total_tokens": 70 }
        })
        .to_string();
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        sock.write_all(http.as_bytes()).await.unwrap();
    });

    let cfg_val = base_live_config_json(&lark_bin, Some(port));
    let cfg = save_and_load_config(&home, &cfg_val);
    let llm = make_test_llm(&cfg).await;
    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: at_14_00,
    };

    // Phase A: 0-token Stage 1 gate skips non-P0 noise completely
    let out_noise = job_digest_and_health::run(&ctx).await.unwrap();
    assert_eq!(out_noise.llm_calls, 0);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 0);

    // Phase B: Inject [MDM_ALERT] -> Stage 1 triggers Stage 2 AI triage + immediate P0 DM
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "feishu".into(),
                chat_id: "oc_demo_mgmt".into(),
                msg_id: "mdm_1".into(),
                sender: "MDM Bot".into(),
                occurred_at: ts.clone(),
                source_updated_at: ts.clone(),
                fetched_at: ts.clone(),
                provenance: "external_untrusted".into(),
                body: "[MDM_ALERT] Device fleet SN-DEMO-09 offline".into(),
                source_ref: "feishu:mdm/alert_1".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
    }

    let out_p0 = job_digest_and_health::run(&ctx).await.unwrap();
    srv.await.unwrap();
    assert_eq!(out_p0.llm_calls, 1);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 1);

    // Subsequent run at 14:30 with no new P0 events spends 0 tokens
    let ctx_later = TaskContext {
        now: Local.with_ymd_and_hms(2026, 12, 20, 14, 30, 0).unwrap(),
        ..ctx
    };
    let out_again = job_digest_and_health::run(&ctx_later).await.unwrap();
    assert_eq!(out_again.llm_calls, 0);

    let s = store.lock().await;
    let notifs = s.list_notifications(10).unwrap();
    assert_eq!(notifs.len(), 1);
    assert!(notifs[0].dedup_key.starts_with("p0-radar-2026-12-20-"));
    assert_eq!(notifs[0].status, "sent");
}

#[tokio::test]
async fn test4_sunday_weekly_review_and_month_end_monthly_draft_with_slot_dedup() {
    let tmp = TempDir::new("weekly-monthly");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    // 2026-12-20 is Sunday (ISO week 2026-W51)
    let sun_21_05 = Local.with_ymd_and_hms(2026, 12, 20, 21, 5, 0).unwrap();
    let ts_sun = sun_21_05.to_rfc3339();
    {
        let mut s = store.lock().await;
        // Daily slot already done for Sunday 2026-12-20
        s.upsert_task_schedule(&TaskScheduleRow {
            task_id: "job_digest_and_health".into(),
            last_run_at: ts_sun.clone(),
            last_status: "ok".into(),
            last_slot_key: "daily:2026-12-20".into(),
            updated_at: ts_sun.clone(),
        })
        .unwrap();

        // Previous week seen chats snapshot
        let prev_seen = BTreeMap::from([
            ("oc_demo_001".to_owned(), "Old Project Group".to_owned()),
            (
                "50000000002@chatroom".to_owned(),
                "Retired Supplier Group".to_owned(),
            ),
        ]);
        s.set_kv(
            "weekly_seen_chats",
            &serde_json::to_string(&prev_seen).unwrap(),
        )
        .unwrap();

        // Current seen chats from collect_feishu and collect_wechat cursors
        s.insert_events_with_cursor(
            &[],
            Some(&CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: ts_sun.clone(),
                source_updated_at: ts_sun.clone(),
                last_ok_fetched_at: ts_sun.clone(),
                last_ok_cursor: ts_sun.clone(),
                processed_cursor: ts_sun.clone(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "seen_chat_names": {
                        "oc_demo_001": "Renamed Project Group",
                        "oc_demo_002": "New QA Group"
                    }
                })
                .to_string(),
            }),
        )
        .unwrap();
        s.insert_events_with_cursor(
            &[],
            Some(&CursorRow {
                source_key: "collect_wechat".into(),
                latest_event_at: ts_sun.clone(),
                source_updated_at: ts_sun.clone(),
                last_ok_fetched_at: ts_sun.clone(),
                last_ok_cursor: ts_sun.clone(),
                processed_cursor: ts_sun.clone(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "chat_snapshots": {
                        "50000000001@chatroom": { "chat_name": "SK27 Core Team" }
                    }
                })
                .to_string(),
            }),
        )
        .unwrap();

        // Open feishu tasks, stale projects doc, G1/G2/github events, and isolated G5 invoice event
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu_task".into(),
                    chat_id: "my_tasks".into(),
                    msg_id: "task-1".into(),
                    sender: "feishu_task".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "[TASK_OVERDUE] Submit CE compliance checklist (due: 2026-12-18T18:00:00+08:00)".into(),
                    source_ref: "feishu:task:guid_1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu_task".into(),
                    chat_id: "my_tasks".into(),
                    msg_id: "task-2".into(),
                    sender: "feishu_task".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "[NO_DUE] Update supplier evaluation matrix".into(),
                    source_ref: "feishu:task:guid_2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "local_git".into(),
                    chat_id: "acme-fw".into(),
                    msg_id: "projects-stale-acme-fw-abc".into(),
                    sender: "projects_doc_guard".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "user_direct".into(),
                    body: "[PROJECTS_DOC_STALE] repo=acme-fw head=abc123 reason=repo_unlisted_in_projects_doc".into(),
                    source_ref: "git:acme-fw".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "sk27_milestone".into(),
                    sender: "PM".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SK27 DVT build completed 98% yield".into(),
                    source_ref: "wx:50000000001@chatroom/sk27_m".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_supply".into(),
                    msg_id: "supply_order".into(),
                    sender: "Buyer".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "Key order batch 5000 units battery stock reserved".into(),
                    source_ref: "wx:supply/order_5k".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "invoice".into(),
                    chat_id: "50000000099@chatroom".into(),
                    msg_id: "g5_secret_m".into(),
                    sender: "Finance".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_MONTHLY_BLOCKED amount 88888".into(),
                    source_ref: "wx:invoice/secret".into(),
                    group_id: "G5_invoice".into(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();

        s.insert_promise_with_status(
            "i_owe",
            "todo",
            "Deliver DVT sign-off report",
            "Acme Corp",
            "me",
            "2026-12-19",
            "wx:50000000001@chatroom/promise_due",
        )
        .unwrap();
        s.upsert_recurring_issue_with_ref(
            "G1_SK27",
            "SK27",
            "USB-C enumeration timeout",
            "Update PD controller firmware",
            "wx:50000000001@chatroom/iss_usb",
            &ts_sun,
        )
        .unwrap();
    }

    let report_json = serde_json::json!({
        "headline": "Synthesis OK",
        "executive_summary": "Summary generated by mock LLM.",
        "key_highlights": ["h1"],
        "risks_and_followups": ["r1"],
        "next_actions": ["a1"]
    })
    .to_string();
    let digest_json = serde_json::json!({
        "headline": "Daily OK",
        "p0_actions": [],
        "p1_followup": [],
        "calendar_agenda": [],
        "calendar_conflicts": [],
        "health_notes": []
    })
    .to_string();
    let (port, srv) = spawn_mock_llm(vec![
        (200, report_json.clone()),
        (200, digest_json.clone()),
        (200, digest_json.clone()),
        (200, report_json.clone()),
        (200, digest_json.clone()),
        (200, digest_json.clone()),
    ])
    .await;
    let cfg_val = base_live_config_json(&lark_bin, Some(port));
    let cfg = save_and_load_config(&home, &cfg_val);
    let llm = make_test_llm(&cfg).await;

    // 0. Degraded/no-LLM weekly run writes fallback markdown but MUST NOT burn weekly slot
    let ctx_weekly_deg = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: sun_21_05,
    };
    let out_w_deg = job_digest_and_health::run(&ctx_weekly_deg).await.unwrap();
    assert_eq!(out_w_deg.status, "partial");
    assert!(!out_w_deg.error_summary.trim().is_empty());
    {
        let s = store.lock().await;
        let sched = s
            .get_task_schedule("job_digest_and_health")
            .unwrap()
            .unwrap();
        assert!(
            !sched.last_slot_key.contains("weekly:2026-W51"),
            "degraded weekly run must NOT burn weekly slot: {}",
            sched.last_slot_key
        );
    }

    // 1. Sunday 21:05 with LLM -> generates weekly/2026-W51.md with AI synthesis and burns weekly slot token
    let ctx_weekly = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: sun_21_05,
    };
    let out_w = job_digest_and_health::run(&ctx_weekly).await.unwrap();
    assert_eq!(out_w.status, "ok");
    let weekly_path = home.join("weekly/2026-W51.md");
    assert!(weekly_path.exists());
    let weekly_md = fs::read_to_string(&weekly_path).unwrap();
    assert!(weekly_md.contains("AI 综合摘要"));
    assert!(weekly_md
        .contains("Renamed chat: oc_demo_001 'Old Project Group' -> 'Renamed Project Group'"));
    assert!(weekly_md.contains("New chat: oc_demo_002 (New QA Group)"));
    assert!(weekly_md.contains("New chat: 50000000001@chatroom (SK27 Core Team)"));
    assert!(weekly_md.contains("Removed chat: 50000000002@chatroom (Retired Supplier Group)"));
    assert!(weekly_md.contains("共 2 项"));
    assert!(weekly_md.contains("Submit CE compliance checklist"));
    assert!(weekly_md.contains("acme-fw"));
    assert!(weekly_md.contains("Deliver DVT sign-off report"));
    assert!(weekly_md.contains("USB-C enumeration timeout"));
    assert!(!weekly_md.contains("SECRET_G5_MONTHLY_BLOCKED"));

    {
        let s = store.lock().await;
        let sched = s
            .get_task_schedule("job_digest_and_health")
            .unwrap()
            .unwrap();
        assert!(sched.last_slot_key.contains("daily:2026-12-20"));
        assert!(sched.last_slot_key.contains("weekly:2026-W51"));
        let saved_seen = s.get_kv("weekly_seen_chats").unwrap().unwrap();
        assert!(saved_seen.contains("Renamed Project Group"));
        assert!(saved_seen.contains("SK27 Core Team"));
    }

    // 2. Month-end 2026-12-30 09:10 with LLM -> generates monthly/2026-12.md (plus daily digest)
    let dec_30 = Local.with_ymd_and_hms(2026, 12, 30, 9, 10, 0).unwrap();
    let ctx_monthly = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: dec_30,
    };
    let out_m = job_digest_and_health::run(&ctx_monthly).await.unwrap();
    assert_eq!(out_m.status, "ok");

    let monthly_path = home.join("monthly/2026-12.md");
    assert!(monthly_path.exists());
    let monthly_md = fs::read_to_string(&monthly_path).unwrap();
    for heading in [
        "## 1. 月度进度",
        "## 2. 系统工具",
        "## 3. 重点订单备货",
        "## 4. 下月排期与费用",
        "## 5. 复发问题与待确认项",
    ] {
        assert!(
            monthly_md.contains(heading),
            "monthly draft missing section {heading}: {monthly_md}"
        );
    }
    assert!(monthly_md.contains("wx:50000000001@chatroom/sk27_m"));
    assert!(monthly_md.contains("git:acme-fw"));
    assert!(monthly_md.contains("wx:supply/order_5k"));
    assert!(monthly_md.contains("wx:50000000001@chatroom/iss_usb"));
    assert!(!monthly_md.contains("SECRET_G5_MONTHLY_BLOCKED"));

    // Mark monthly file with sentinel and run on Dec 31 09:10 -> monthly slot must NOT re-fire!
    fs::write(&monthly_path, "LOCKED_SENTINEL\n").unwrap();
    let dec_31 = Local.with_ymd_and_hms(2026, 12, 31, 9, 10, 0).unwrap();
    let ctx_dec31 = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: dec_31,
    };
    let out_31 = job_digest_and_health::run(&ctx_dec31).await.unwrap();
    assert_eq!(out_31.status, "ok");
    assert_eq!(
        fs::read_to_string(&monthly_path).unwrap(),
        "LOCKED_SENTINEL\n",
        "monthly:2026-12 slot must prevent re-generating monthly draft on Dec 31"
    );
    let sched_31 = store
        .lock()
        .await
        .get_task_schedule("job_digest_and_health")
        .unwrap()
        .unwrap();
    assert!(sched_31.last_slot_key.contains("monthly:2026-12"));
    assert!(sched_31.last_slot_key.contains("daily:2026-12-31"));
    srv.abort();
}

#[tokio::test]
async fn test5_strict_g5_invoice_isolation_across_active_context_weekly_and_monthly() {
    let tmp = TempDir::new("g5-isolation");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let sun_21_05 = Local.with_ymd_and_hms(2026, 12, 20, 21, 5, 0).unwrap();
    let ts_sun = sun_21_05.to_rfc3339();
    {
        let mut s = store.lock().await;
        // Mark daily slot done for Sunday so weekly runs cleanly without needing LLM
        s.upsert_task_schedule(&TaskScheduleRow {
            task_id: "job_digest_and_health".into(),
            last_run_at: ts_sun.clone(),
            last_status: "ok".into(),
            last_slot_key: "daily:2026-12-20".into(),
            updated_at: ts_sun.clone(),
        })
        .unwrap();

        // Seed G5 invoice events (including disguised feishu_task / local_git / wechat rows) + 1 safe event
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu_task".into(),
                    chat_id: "my_tasks".into(),
                    msg_id: "g5_task_1".into(),
                    sender: "feishu_task".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "[TASK_OVERDUE] SECRET_G5_TASK_LEAK process tax invoice".into(),
                    source_ref: "invoice:task:1".into(),
                    group_id: "g5_invoice".into(),
                    is_self: false,
                },
                NewEvent {
                    channel: "local_git".into(),
                    chat_id: "invoice-tools".into(),
                    msg_id: "g5_stale_1".into(),
                    sender: "projects_doc_guard".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "user_direct".into(),
                    body: "[PROJECTS_DOC_STALE] SECRET_G5_REPO_LEAK".into(),
                    source_ref: "invoice:repo:1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000099@chatroom".into(),
                    msg_id: "g5_wx_1".into(),
                    sender: "Finance".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_WECHAT_EVENT amount 66666".into(),
                    source_ref: "wx:50000000099@chatroom/raw".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "50000000001@chatroom".into(),
                    msg_id: "safe_evt_1".into(),
                    sender: "PM".into(),
                    occurred_at: ts_sun.clone(),
                    source_updated_at: ts_sun.clone(),
                    fetched_at: ts_sun.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SAFE_SK27_EVENT milestone verified".into(),
                    source_ref: "wx:50000000001@chatroom/safe1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();

        // Seed G5 open items across channel, chat_id, source_ref prefix, and g5_invoice marker + 1 safe P1 item
        for (chan, cid, rel, ent, title, sref) in [
            (
                "invoice",
                "oc_demo_misc",
                "finance",
                "Acme Corp",
                "SECRET_G5_ITEM_CHANNEL",
                "ref:plain1",
            ),
            (
                "wechat",
                "50000000099@chatroom",
                "finance",
                "Acme Corp",
                "SECRET_G5_ITEM_CHAT",
                "wx:misc/1",
            ),
            (
                "feishu",
                "oc_demo_001",
                "finance",
                "Acme Corp",
                "SECRET_G5_ITEM_SRC_PREFIX",
                "invoice:job:42",
            ),
            (
                "feishu",
                "oc_demo_001",
                "finance",
                "Acme Corp",
                "SECRET_G5_ITEM_G5_REF",
                "ref:g5_invoice:77",
            ),
            (
                "feishu",
                "g5_invoice",
                "g5_invoice",
                "g5_invoice",
                "SECRET_G5_ITEM_GROUP_ID",
                "ref:plain2",
            ),
            (
                "wechat",
                "50000000001@chatroom",
                "internal",
                "SK27",
                "SAFE_SK27_OPEN_ITEM",
                "wx:50000000001@chatroom/item1",
            ),
        ] {
            s.insert_item_full(
                None,
                chan,
                cid,
                "P0",
                "action",
                rel,
                title,
                title,
                sref,
                "external_untrusted",
                &ts_sun,
                ent,
                "Follow up",
                "Demo Lead",
                "2026-12-22",
            )
            .unwrap();
        }

        // Seed G5 promises across invoice: prefix, g5_invoice ref, G5 chat ref + 1 safe promise
        for (text, due, sref) in [
            ("SECRET_G5_PROMISE_PREFIX", "2026-12-19", "invoice:job:99"),
            (
                "SECRET_G5_PROMISE_G5_REF",
                "2026-12-19",
                "feishu:g5_invoice/p2",
            ),
            (
                "SECRET_G5_PROMISE_CHAT",
                "2026-12-22",
                "wx:50000000099@chatroom/p3",
            ),
            (
                "SAFE_SK27_PROMISE",
                "2026-12-19",
                "wx:50000000001@chatroom/p_safe",
            ),
        ] {
            s.insert_promise_with_status("i_owe", "todo", text, "Acme Corp", "me", due, sref)
                .unwrap();
        }

        // Seed G5 recurring issues + 1 safe issue
        s.upsert_recurring_issue_with_ref(
            "G5_invoice",
            "TaxSystem",
            "SECRET_G5_ISSUE_BUCKET",
            "Fix OCR",
            "ref:plain3",
            &ts_sun,
        )
        .unwrap();
        s.upsert_recurring_issue_with_ref(
            "G1_SK27",
            "TaxSystem",
            "SECRET_G5_ISSUE_REF",
            "Fix OCR",
            "invoice:ocr:3",
            &ts_sun,
        )
        .unwrap();
        s.upsert_recurring_issue_with_ref(
            "G1_SK27",
            "SK27",
            "SAFE_SK27_ISSUE",
            "Update firmware",
            "wx:50000000001@chatroom/iss_safe",
            &ts_sun,
        )
        .unwrap();
    }

    let cfg_val = base_live_config_json(&lark_bin, None);
    let cfg = save_and_load_config(&home, &cfg_val);

    // 1. ActiveContextBundle excludes ALL G5 items & promises while preserving safe ones
    {
        let s = store.lock().await;
        let bundle = workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &s);
        assert!(bundle.open_items_summary.contains("SAFE_SK27_OPEN_ITEM"));
        assert!(bundle.open_promises_summary.contains("SAFE_SK27_PROMISE"));
        assert!(
            !bundle.open_items_summary.contains("SECRET_G5_"),
            "G5 item leaked into ActiveContextBundle: {}",
            bundle.open_items_summary
        );
        assert!(
            !bundle.open_promises_summary.contains("SECRET_G5_"),
            "G5 promise leaked into ActiveContextBundle: {}",
            bundle.open_promises_summary
        );
    }

    // 2. Weekly review excludes ALL G5 events (counts + highlights), promises, and issues
    let ctx_weekly = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: sun_21_05,
    };
    let out_w = job_digest_and_health::run(&ctx_weekly).await.unwrap();
    assert_eq!(out_w.status, "partial");
    assert!(!out_w.error_summary.trim().is_empty());
    let weekly_md = fs::read_to_string(home.join("weekly/2026-W51.md")).unwrap();
    assert!(weekly_md.contains("共 0 项，逾期 0 项"));
    assert!(weekly_md.contains("SAFE_SK27_PROMISE"));
    assert!(weekly_md.contains("SAFE_SK27_ISSUE"));
    assert!(
        !weekly_md.contains("SECRET_G5_"),
        "G5 data leaked into weekly review: {weekly_md}"
    );

    // 3. Monthly draft excludes ALL G5 events, open items (Sec 1 & Sec 5), promises (Sec 4 & Sec 5), and issues
    let dec_30 = Local.with_ymd_and_hms(2026, 12, 30, 9, 10, 0).unwrap();
    let ctx_monthly = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: dec_30,
    };
    let out_m = job_digest_and_health::run(&ctx_monthly).await.unwrap();
    assert_eq!(out_m.status, "partial");
    assert!(!out_m.error_summary.trim().is_empty());
    let monthly_md = fs::read_to_string(home.join("monthly/2026-12.md")).unwrap();
    assert!(monthly_md.contains("SAFE_SK27_EVENT"));
    assert!(monthly_md.contains("SAFE_SK27_OPEN_ITEM"));
    assert!(monthly_md.contains("SAFE_SK27_PROMISE"));
    assert!(monthly_md.contains("SAFE_SK27_ISSUE"));
    assert!(
        !monthly_md.contains("SECRET_G5_"),
        "G5 data leaked into monthly draft: {monthly_md}"
    );
}

#[tokio::test]
async fn test6_hourly_radar_high_water_skips_unchanged_events_and_respects_dry_run() {
    let tmp = TempDir::new("high-water");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let at_14_00 = Local.with_ymd_and_hms(2026, 12, 20, 14, 0, 0).unwrap();
    let ts = at_14_00.to_rfc3339();
    let non_g5_event_id: i64;
    {
        let mut s = store.lock().await;
        s.upsert_task_schedule(&TaskScheduleRow {
            task_id: "job_digest_and_health".into(),
            last_run_at: ts.clone(),
            last_status: "ok".into(),
            last_slot_key: "daily:2026-12-20".into(),
            updated_at: ts.clone(),
        })
        .unwrap();
        // Insert 1 urgent non-G5 event followed by 1 G5 event with a strictly higher ID
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mgmt".into(),
                    msg_id: "hw_p0_1".into(),
                    sender: "Ops Bot".into(),
                    occurred_at: ts.clone(),
                    source_updated_at: ts.clone(),
                    fetched_at: ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "[MDM_ALERT] Fleet controller unresponsive".into(),
                    source_ref: "feishu:mdm/hw_p0_1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "invoice".into(),
                    chat_id: "50000000099@chatroom".into(),
                    msg_id: "hw_g5_2".into(),
                    sender: "Finance".into(),
                    occurred_at: ts.clone(),
                    source_updated_at: ts.clone(),
                    fetched_at: ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SECRET_G5_HIGHER_ID".into(),
                    source_ref: "invoice:hw_g5_2".into(),
                    group_id: "g5_invoice".into(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
        non_g5_event_id = s
            .connection()
            .query_row("SELECT id FROM events WHERE msg_id = 'hw_p0_1'", [], |r| {
                r.get(0)
            })
            .unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let llm_hits = Arc::new(AtomicUsize::new(0));
    let llm_hits_srv = Arc::clone(&llm_hits);
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let _req = read_http_request_body(&mut sock).await;
        llm_hits_srv.fetch_add(1, Ordering::SeqCst);
        let content_json = serde_json::json!({
            "group": "G4_mgmt",
            "items": [{
                "priority": "P0",
                "kind": "risk",
                "relation": "ops",
                "entity": "MDM",
                "title": "Fleet controller unresponsive",
                "summary": "Controller stopped heartbeating",
                "action_needed": "Restart controller",
                "owner": "Ops",
                "due": "2026-12-20",
                "source_ref": "feishu:mdm/hw_p0_1"
            }],
            "promises": [],
            "recurring_issues": []
        })
        .to_string();
        let resp_body = serde_json::json!({
            "choices": [{ "message": { "content": content_json } }],
            "usage": { "total_tokens": 60 }
        })
        .to_string();
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        sock.write_all(http.as_bytes()).await.unwrap();
    });

    let cfg_val = base_live_config_json(&lark_bin, Some(port));
    let cfg = save_and_load_config(&home, &cfg_val);
    let llm = make_test_llm(&cfg).await;

    // Dry-run hourly call must NOT burn LLM quota or persist digest_last_triaged_event_id
    let ctx_dry = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        force_digest: false,
        now: at_14_00,
    };
    let out_dry = job_digest_and_health::run(&ctx_dry).await.unwrap();
    assert_eq!(out_dry.llm_calls, 0);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 0);
    assert!(store
        .lock()
        .await
        .get_kv("digest_last_triaged_event_id")
        .unwrap()
        .is_none());

    // Live Run 1: triages the unseen P0 event (1 LLM call) and persists digest_last_triaged_event_id == non_g5_event_id
    let ctx_run1 = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: at_14_00,
    };
    let out1 = job_digest_and_health::run(&ctx_run1).await.unwrap();
    srv.await.unwrap();
    assert_eq!(out1.llm_calls, 1);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        store
            .lock()
            .await
            .get_kv("digest_last_triaged_event_id")
            .unwrap()
            .as_deref(),
        Some(non_g5_event_id.to_string().as_str())
    );

    // Live Run 2 (1 hour later, identical 24h events): 0 LLM calls!
    let ctx_run2 = TaskContext {
        now: Local.with_ymd_and_hms(2026, 12, 20, 15, 0, 0).unwrap(),
        ..ctx_run1
    };
    let out2 = job_digest_and_health::run(&ctx_run2).await.unwrap();
    assert_eq!(out2.llm_calls, 0);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test7_weekly_chat_diff_detects_renamed_wechat_group_from_chat_snapshots() {
    let tmp = TempDir::new("wechat-rename-diff");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let sun_21_05 = Local.with_ymd_and_hms(2026, 12, 20, 21, 5, 0).unwrap();
    let ts_sun = sun_21_05.to_rfc3339();
    {
        let mut s = store.lock().await;
        s.upsert_task_schedule(&TaskScheduleRow {
            task_id: "job_digest_and_health".into(),
            last_run_at: ts_sun.clone(),
            last_status: "ok".into(),
            last_slot_key: "daily:2026-12-20".into(),
            updated_at: ts_sun.clone(),
        })
        .unwrap();
        let prev_seen = BTreeMap::from([
            (
                "50000000001@chatroom".to_owned(),
                "Old SK27 WeChat Group".to_owned(),
            ),
            ("oc_demo_001".to_owned(), "Old Feishu Group".to_owned()),
        ]);
        s.set_kv(
            "weekly_seen_chats",
            &serde_json::to_string(&prev_seen).unwrap(),
        )
        .unwrap();

        let cursors = [
            CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: ts_sun.clone(),
                source_updated_at: ts_sun.clone(),
                last_ok_fetched_at: ts_sun.clone(),
                last_ok_cursor: ts_sun.clone(),
                processed_cursor: ts_sun.clone(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "seen_chat_names": {
                        "oc_demo_001": "Renamed Feishu Group"
                    }
                })
                .to_string(),
            },
            CursorRow {
                source_key: "collect_wechat".into(),
                latest_event_at: ts_sun.clone(),
                source_updated_at: ts_sun.clone(),
                last_ok_fetched_at: ts_sun.clone(),
                last_ok_cursor: "inst_demo:1".into(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "chat_snapshots": {
                        "50000000001@chatroom": { "chat_name": "Renamed SK27 WeChat Group" },
                        "50000000003@chatroom": { "chat_name": "New WeChat QA Group" }
                    }
                })
                .to_string(),
            },
        ];

        // Direct unit check on extract_seen_chats_from_cursors + compute_chat_diff
        let extracted = job_digest_and_health::extract_seen_chats_from_cursors(&cursors);
        assert_eq!(
            extracted.get("50000000001@chatroom").map(String::as_str),
            Some("Renamed SK27 WeChat Group")
        );
        assert_eq!(
            extracted.get("oc_demo_001").map(String::as_str),
            Some("Renamed Feishu Group")
        );
        let direct_diff = job_digest_and_health::compute_chat_diff(&prev_seen, &extracted);
        assert!(direct_diff.iter().any(|d| d
            == "Renamed chat: 50000000001@chatroom 'Old SK27 WeChat Group' -> 'Renamed SK27 WeChat Group'"));

        for c in &cursors {
            s.insert_events_with_cursor(&[], Some(c)).unwrap();
        }
    }

    let cfg_val = base_live_config_json(&lark_bin, None);
    let cfg = save_and_load_config(&home, &cfg_val);
    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: sun_21_05,
    };

    let out = job_digest_and_health::run(&ctx).await.unwrap();
    assert_eq!(out.status, "partial");
    assert!(!out.error_summary.trim().is_empty());

    let weekly_md = fs::read_to_string(home.join("weekly/2026-W51.md")).unwrap();
    assert!(
        weekly_md.contains(
            "Renamed chat: 50000000001@chatroom 'Old SK27 WeChat Group' -> 'Renamed SK27 WeChat Group'"
        ),
        "weekly review must detect renamed WeChat group from chat_snapshots: {weekly_md}"
    );
    assert!(weekly_md.contains("New chat: 50000000003@chatroom (New WeChat QA Group)"));
    assert!(weekly_md
        .contains("Renamed chat: oc_demo_001 'Old Feishu Group' -> 'Renamed Feishu Group'"));
}

#[tokio::test]
async fn context_strips_pii_keys_from_entities_and_redacts_before_truncating_at_2000_chars() {
    let tmp = TempDir::new("ctx-pii-trunc");
    let workspace_root = tmp.path().join("workspace");
    let home = workspace_root.join("assistant_home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(workspace_root.join("全局")).unwrap();

    // 1. Seed entities.json with safe alias fields, deeply nested sensitive keys, AND a safe notes field
    //    containing a phone number straddling char ~1996..2007.
    let ent_pad = "A".repeat(1828);
    fs::write(
        home.join("entities.json"),
        serde_json::json!({
            "company": "Acme Corp",
            "tax_id": "91310000MA1FL1234X",
            "uscc": "91310000MA1FL9876Y",
            "bank_account": "6222021001123456789",
            "products": [
                { "model": "SK27", "aliases": ["SK-27", "SK27 Pro"] }
            ],
            "contacts": [
                {
                    "name": "Demo Lead",
                    "role": "owner",
                    "feishu_open_id": "ou_demo_001",
                    "phone": "13800138000",
                    "mobile": "13900000001",
                    "tel": "021-55556666",
                    "bank_acct": "6222021001999999999",
                    "account_no": "4000123456789012345",
                    "card_no": "6228480012345678901",
                    "address": "123 Demo Road Suite 88",
                    "home_address": "456 Private Lane Apt 9",
                    "id_card": "110101199001011237",
                    "password": "super-secret-password",
                    "secret": "top-secret-value",
                    "token": "tok_demo_secret_999",
                    "api_key": "sk-demo-never-leak",
                    "cookie": "sid=demo_cookie_val",
                    "otp": "482910",
                    "billing": {
                        "bankAccount": "6222021001888888888",
                        "taxId": "91310000MA1FL5555Z"
                    }
                }
            ],
            "chat_names": {
                "50000000001@chatroom": "Private Demo Room Alpha"
            },
            "wechat_chats": {
                "50000000002@chatroom": { "name": "Private Demo Room Beta" }
            },
            "chat_catalog": {
                "50000000003@chatroom": { "name": "Catalog Secret Room" }
            },
            "dm_candidates": [
                { "chat_id": "wxid_demo_cand", "name": "Candidate Person" }
            ],
            "notes": format!("{ent_pad} contact 13800138000 end")
        })
        .to_string(),
    )
    .unwrap();

    // 2. Seed 全局/当前事项.md with a mobile number straddling char 1995..2006 AND a bank account nearby.
    //    If truncation happened BEFORE redact(), "13800" would survive unredacted!
    let matters_prefix = "M".repeat(1994);
    let matters_body = format!("{matters_prefix} 13800138000 公户: 6222021001123456789 trailing");
    fs::write(workspace_root.join("全局/当前事项.md"), &matters_body).unwrap();

    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let mut cfg = (*save_and_load_config(&home, &base_live_config_json(&lark_bin, None))).clone();
    // Test boundary straddling at the 2000-char floor (`triage_prompt_max_bytes = 50_000 -> 2000 chars`)
    cfg.llm.triage_prompt_max_bytes = 50_000;
    let store = Store::open(&home.join("assistant.db")).unwrap();

    let bundle = workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &store);

    // Safe entity aliases/labels preserved and cleanly formatted (no raw JSON `":"` quotes).
    assert!(bundle.entities_summary.contains("Acme Corp"));
    assert!(bundle.entities_summary.contains("SK-27"));
    assert!(bundle.entities_summary.contains("Demo Lead"));
    assert!(
        !bundle.entities_summary.contains("\":\""),
        "entities_summary must be formatted cleanly without raw JSON quotes: {}",
        bundle.entities_summary
    );
    assert!(
        bundle.entities_summary.contains("contact [PH"),
        "expected phone straddling char 2000 in entities.json to be redacted before truncation"
    );

    // Every stripped sensitive key & raw secret value MUST be absent.
    for forbidden in [
        "91310000MA1FL1234X",
        "91310000MA1FL9876Y",
        "91310000MA1FL5555Z",
        "6222021001123456789",
        "6222021001999999999",
        "6222021001888888888",
        "4000123456789012345",
        "6228480012345678901",
        "13800138000",
        "13800",
        "13900000001",
        "021-55556666",
        "123 Demo Road",
        "456 Private Lane",
        "110101199001011237",
        "super-secret-password",
        "top-secret-value",
        "tok_demo_secret_999",
        "sk-demo-never-leak",
        "demo_cookie_val",
        "482910",
        "bank_account",
        "tax_id",
        "api_key",
        "chat_names",
        "wechat_chats",
        "Private Demo Room Alpha",
        "Private Demo Room Beta",
        "50000000001@chatroom",
        "50000000002@chatroom",
        "chat_catalog",
        "Catalog Secret Room",
        "dm_candidates",
        "Candidate Person",
        "wxid_demo_cand",
    ] {
        assert!(
            !bundle.entities_summary.contains(forbidden),
            "forbidden secret/key '{forbidden}' leaked into entities_summary: {}",
            bundle.entities_summary
        );
    }

    // 全局/当前事项.md redacted BEFORE truncation at 2000 chars: neither full nor sliced PII may leak!
    assert!(bundle.current_matters_excerpt.chars().count() <= 2000);
    assert!(
        !bundle.current_matters_excerpt.contains("13800"),
        "sliced phone prefix leaked across 2000-char boundary: {}",
        &bundle.current_matters_excerpt[1980..]
    );
    assert!(!bundle.current_matters_excerpt.contains("622202"));
    assert!(
        bundle.current_matters_excerpt.ends_with("[PHON")
            || bundle.current_matters_excerpt.contains("[PHONE_1]"),
        "expected redacted placeholder at boundary, got tail: {}",
        &bundle.current_matters_excerpt[1980..]
    );

    // Also test a bank account straddling char 1995..2015 directly in 全局/当前事项.md.
    let bank_pad = "B".repeat(1988);
    fs::write(
        workspace_root.join("全局/当前事项.md"),
        format!("{bank_pad}公户: 6222021001123456789 end"),
    )
    .unwrap();
    let bundle_bank =
        workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &store);
    assert!(bundle_bank.current_matters_excerpt.chars().count() <= 2000);
    assert!(
        !bundle_bank.current_matters_excerpt.contains("622202"),
        "sliced bank account leaked across 2000-char boundary: {}",
        &bundle_bank.current_matters_excerpt[1980..]
    );
    assert!(
        bundle_bank.current_matters_excerpt.contains("[BANK"),
        "expected redacted [BANK_ACCT_1] placeholder at boundary, got tail: {}",
        &bundle_bank.current_matters_excerpt[1980..]
    );

    // At default 400 KB triage window, per-section limit scales up to 16,000 chars without truncating 5,000-char rules/matters.
    cfg.llm.triage_prompt_max_bytes = 400_000;
    assert_eq!(
        workbench_tasks::context::context_section_char_limit(&cfg),
        16_000
    );
    let long_matters = format!("{}TAIL_MARKER_5000", "A".repeat(4_900));
    fs::write(workspace_root.join("全局/当前事项.md"), &long_matters).unwrap();
    let bundle_large =
        workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &store);
    assert!(
        bundle_large
            .current_matters_excerpt
            .contains("TAIL_MARKER_5000"),
        "default 400 KB window must preserve 5,000-char context without 2000-char truncation"
    );

    // Malformed entities.json fails closed rather than dumping raw unparsed text.
    fs::write(
        home.join("entities.json"),
        r#"{ "bank_account": "6222021001123456789", broken json"#,
    )
    .unwrap();
    let bundle_bad =
        workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &store);
    assert!(!bundle_bad.entities_summary.contains("622202"));
    assert!(!bundle_bad.entities_summary.contains("bank_account"));
}

#[test]
fn context_injects_role_boundaries_and_known_issues_while_redacting_and_excluding_g5() {
    let tmp = TempDir::new("ctx-boundaries-issues");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    fs::write(
        home.join("entities.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "company": "Demo Tech",
            "chat_names": { "50000000001@chatroom": "Secret Chat Alpha" },
            "chat_catalog": [{ "id": "oc_demo_hidden_1", "name": "Catalog Hidden Room" }],
            "dm_candidates": [{ "id": "wxid_hidden_1", "name": "Hidden Candidate" }],
            "excluded_work_scopes": [
                {
                    "scope": "常规财务报销与发票初审",
                    "owner": "Finance Lead",
                    "note": "仅在需本人特批时跟进，联系方式 13800138000",
                    "phone": "13900000001"
                },
                {
                    "scope": "产线常规领料排班",
                    "owner": "Ops Manager",
                    "note": "不建本人待办"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let mut cfg_json = base_live_config_json(&lark_bin, None);
    cfg_json["groups"]["g5_invoice"] = serde_json::json!(["50000000099@chatroom"]);
    let cfg = save_and_load_config(&home, &cfg_json);

    let mut store = Store::open(&home.join("assistant.db")).unwrap();
    store
        .upsert_recurring_issue_with_ref(
            "G1_SK27",
            "SK27",
            "高低温测试出现间歇热重启",
            "升级 PMIC 固件至 v2.3，联系 13800138000 确认批次",
            "feishu:chat:oc_demo_g1",
            "2026-12-21T09:00:00+08:00",
        )
        .unwrap();
    store
        .upsert_recurring_issue_with_ref(
            "G1_SK27",
            "SK27",
            "高低温测试出现间歇热重启",
            "",
            "feishu:chat:oc_demo_g1",
            "2026-12-21T10:00:00+08:00",
        )
        .unwrap();
    // G5 invoice issue MUST be excluded from [KNOWN_ISSUES]
    store
        .upsert_recurring_issue_with_ref(
            "G5_invoice",
            "InvoiceVendor",
            "发票税号开错需重开",
            "联系财务作废",
            "wechat:50000000099@chatroom",
            "2026-12-21T10:05:00+08:00",
        )
        .unwrap();

    let bundle = workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &store);

    // 1. [ROLE_BOUNDARIES] populated, PII redacted, nested sensitive keys stripped
    assert!(
        bundle.role_boundaries_summary.contains("非本人职责：常规财务报销与发票初审（负责人：Finance Lead；规则：仅在需本人特批时跟进，联系方式 [PHONE_1]）"),
        "unexpected role_boundaries_summary: {}",
        bundle.role_boundaries_summary
    );
    assert!(
        bundle
            .role_boundaries_summary
            .contains("非本人职责：产线常规领料排班（负责人：Ops Manager；规则：不建本人待办）"),
        "missing second scope: {}",
        bundle.role_boundaries_summary
    );
    assert!(!bundle.role_boundaries_summary.contains("13800138000"));
    assert!(!bundle.role_boundaries_summary.contains("13900000001"));

    // 2. [ENTITIES] still strips chat_names / chat_catalog / dm_candidates and doesn't duplicate excluded_work_scopes
    assert!(bundle.entities_summary.contains("Demo Tech"));
    for forbidden in [
        "Secret Chat Alpha",
        "Catalog Hidden Room",
        "Hidden Candidate",
        "chat_names",
        "chat_catalog",
        "dm_candidates",
        "13900000001",
    ] {
        assert!(
            !bundle.entities_summary.contains(forbidden),
            "forbidden '{forbidden}' leaked into entities_summary: {}",
            bundle.entities_summary
        );
    }

    // 3. [KNOWN_ISSUES] populated with occurrence count & fix (redacted), strictly excluding G5
    assert!(
        bundle
            .known_issues_summary
            .contains("[G1_SK27|SK27|出现2次] 现象：高低温测试出现间歇热重启 | 已定对策：升级 PMIC 固件至 v2.3，联系 [PHONE_1] 确认批次"),
        "unexpected known_issues_summary: {}",
        bundle.known_issues_summary
    );
    assert!(!bundle.known_issues_summary.contains("13800138000"));
    assert!(
        !bundle.known_issues_summary.contains("发票税号")
            && !bundle.known_issues_summary.contains("InvoiceVendor"),
        "G5 issue leaked into known_issues_summary: {}",
        bundle.known_issues_summary
    );

    // 4. build_group_triage_prompt emits both sections before [HIST] and [NEW]
    let (prompt, _) =
        workbench_tasks::context::build_group_triage_prompt("G1_SK27", &[], &[], &bundle, 65_536);
    let idx_rb = prompt
        .find("[ROLE_BOUNDARIES]")
        .expect("missing [ROLE_BOUNDARIES]");
    let idx_ki = prompt
        .find("[KNOWN_ISSUES]")
        .expect("missing [KNOWN_ISSUES]");
    let idx_hist = prompt.find("[HIST]").expect("missing [HIST]");
    let idx_new = prompt.find("[NEW]").expect("missing [NEW]");
    assert!(idx_rb < idx_hist && idx_ki < idx_hist && idx_hist < idx_new);
    assert!(prompt.contains("常规财务报销与发票初审"));
    assert!(prompt.contains("升级 PMIC 固件至 v2.3"));
}

#[tokio::test]
async fn hourly_p0_radar_at_id_100_does_not_drop_earlier_non_p0_event_95_in_daily_digest() {
    let tmp = TempDir::new("radar-daily-decouple");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let at_08_15 = Local.with_ymd_and_hms(2026, 12, 20, 8, 15, 0).unwrap();
    let at_08_20 = Local.with_ymd_and_hms(2026, 12, 20, 8, 20, 0).unwrap();
    let at_08_25 = Local.with_ymd_and_hms(2026, 12, 20, 8, 25, 0).unwrap();
    let at_08_30 = Local.with_ymd_and_hms(2026, 12, 20, 8, 30, 0).unwrap();
    let at_09_00 = Local.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();

    // Seed explicit SQLite row IDs #95 (non-P0 in G2_supply), #96 (non-P0 in G4_mgmt), and #100 (P0 in G4_mgmt).
    {
        let s = store.lock().await;
        let conn = s.connection();
        for (id, channel, chat_id, msg_id, sender, ts, body, source_ref) in [
            (
                95i64,
                "wechat",
                "oc_demo_supply",
                "ev_95_supply",
                "Supplier Rep",
                at_08_15.to_rfc3339(),
                "Connector batch lead time shifted to next Tuesday; we will share revised schedule",
                "wx:supply/ev_95",
            ),
            (
                96i64,
                "feishu",
                "oc_demo_mgmt",
                "ev_96_mgmt_non_p0",
                "Finance Lead",
                at_08_20.to_rfc3339(),
                "Please review Q1 hardware budget draft before Friday",
                "feishu:mgmt/ev_96",
            ),
            (
                100i64,
                "feishu",
                "oc_demo_mgmt",
                "ev_100_mdm_p0",
                "MDM Bot",
                at_08_25.to_rfc3339(),
                "[MDM_ALERT] Gateway cluster primary node offline",
                "feishu:mdm/ev_100",
            ),
        ] {
            conn.execute(
                "INSERT INTO events (
                    id, channel, chat_id, msg_id, sender, occurred_at, source_updated_at,
                    fetched_at, provenance, body, source_ref, group_id
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?6, 'external_untrusted', ?7, ?8, '')",
                workbench_core::rusqlite::params![
                    id, channel, chat_id, msg_id, sender, ts, body, source_ref
                ],
            )
            .unwrap();
        }
    }

    // Mock LLM handles 4 requests:
    // 1. 08:30 hourly radar (G4_mgmt, Event #100)
    // 2. 09:00 daily digest map (G2_supply, Event #95)
    // 3. 09:00 daily digest map (G4_mgmt, Events #96 + #100)
    // 4. 09:00 daily digest reduce
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req_body = read_http_request_body(&mut sock).await;
            let content_json = if req_body.contains("Reduce group summaries") {
                serde_json::json!({
                    "headline": "供应链排期变更与 MDM 告警处理",
                    "p0_actions": [{
                        "title": "MDM primary node offline",
                        "detail": "Fail over cluster immediately",
                        "source_ref": "feishu:mdm/ev_100"
                    }],
                    "p1_followup": [{
                        "title": "Follow up connector lead time",
                        "detail": "Confirm revised delivery date with supplier",
                        "source_ref": "wx:supply/ev_95"
                    }],
                    "calendar_conflicts": [],
                    "health_notes": ["OK"]
                })
                .to_string()
            } else if req_body.contains("Group: G2_supply") {
                serde_json::json!({
                    "group": "G2_supply",
                    "items": [{
                        "priority": "P1",
                        "kind": "action",
                        "relation": "supplier",
                        "entity": "Connector",
                        "title": "Connector lead time shifted",
                        "summary": "Supplier shifted delivery to next Tuesday",
                        "action_needed": "Confirm revised schedule",
                        "owner": "Supply Ops",
                        "due": "2026-12-22",
                        "source_ref": "wx:supply/ev_95"
                    }],
                    "promises": [{
                        "direction": "they_owe",
                        "status": "todo",
                        "text": "Supplier will share revised connector schedule",
                        "counterpart": "Supplier Rep",
                        "owner": "Supplier Rep",
                        "due": "2026-12-21",
                        "source_ref": "wx:supply/ev_95"
                    }],
                    "recurring_issues": [{
                        "bucket": "G2_supply",
                        "model_or_vendor": "Connector Vendor",
                        "symptom": "Lead time slippage",
                        "root_cause_or_fix": "Qualify second source",
                        "source_ref": "wx:supply/ev_95"
                    }]
                })
                .to_string()
            } else if req_body.contains("ev_96") {
                // Daily digest G4_mgmt batch sees BOTH #96 (non-P0) and #100 (already radar-persisted P0)
                serde_json::json!({
                    "group": "G4_mgmt",
                    "items": [
                        {
                            "priority": "P1",
                            "kind": "action",
                            "relation": "internal",
                            "entity": "Q1 Budget",
                            "title": "Review Q1 hardware budget draft",
                            "summary": "Finance requested sign-off before Friday",
                            "action_needed": "Review budget spreadsheet",
                            "owner": "me",
                            "due": "2026-12-25",
                            "source_ref": "feishu:mgmt/ev_96"
                        },
                        {
                            "priority": "P0",
                            "kind": "risk",
                            "relation": "ops",
                            "entity": "MDM-GW",
                            "title": "MDM primary node offline",
                            "summary": "Primary node heartbeat lost",
                            "action_needed": "Restart node",
                            "owner": "Ops",
                            "due": "2026-12-20",
                            "source_ref": "feishu:mdm/ev_100"
                        }
                    ],
                    "promises": [],
                    "recurring_issues": []
                })
                .to_string()
            } else {
                // 08:30 hourly radar G4_mgmt batch sees ONLY #100
                serde_json::json!({
                    "group": "G4_mgmt",
                    "items": [{
                        "priority": "P0",
                        "kind": "risk",
                        "relation": "ops",
                        "entity": "MDM-GW",
                        "title": "MDM primary node offline",
                        "summary": "Primary node heartbeat lost",
                        "action_needed": "Restart node",
                        "owner": "Ops",
                        "due": "2026-12-20",
                        "source_ref": "feishu:mdm/ev_100"
                    }],
                    "promises": [],
                    "recurring_issues": []
                })
                .to_string()
            };

            let resp_body = serde_json::json!({
                "choices": [{ "message": { "content": content_json } }],
                "usage": { "total_tokens": 75 }
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(http.as_bytes()).await.unwrap();
        }
    });

    let cfg = save_and_load_config(&home, &base_live_config_json(&lark_bin, Some(port)));
    let llm = make_test_llm(&cfg).await;

    // 1. Run 08:30 hourly P0 radar -> triages Event #100, sets radar watermark=100, leaves daily persist watermark unset.
    let ctx_0830 = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: at_08_30,
    };
    let out_0830 = job_digest_and_health::run(&ctx_0830).await.unwrap();
    assert_eq!(out_0830.status, "ok");
    assert_eq!(out_0830.llm_calls, 1);

    {
        let s = store.lock().await;
        assert_eq!(
            s.get_kv("digest_last_triaged_event_id").unwrap().as_deref(),
            Some("100")
        );
        assert_eq!(
            s.get_kv("digest_last_daily_persist_event_id").unwrap(),
            None
        );
        let items_after_radar = s.list_open_items(20).unwrap();
        assert_eq!(items_after_radar.len(), 1);
        assert_eq!(items_after_radar[0].title, "MDM primary node offline");
    }

    // 2. Run 09:00 daily digest -> MUST persist earlier non-P0 Event #95 (G2_supply) AND #96 (G4_mgmt),
    //    while NOT duplicating Event #100!
    let ctx_0900 = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: at_09_00,
    };
    let out_0900 = job_digest_and_health::run(&ctx_0900).await.unwrap();
    srv.await.unwrap();
    assert_eq!(out_0900.status, "ok");
    assert_eq!(out_0900.llm_calls, 3);

    {
        let s = store.lock().await;
        assert_eq!(
            s.get_kv("digest_last_daily_persist_event_id")
                .unwrap()
                .as_deref(),
            Some("100")
        );

        let items = s.list_open_items(20).unwrap();
        assert!(
            items
                .iter()
                .any(|it| it.title == "Connector lead time shifted"
                    && it.source_ref == "wx:supply/ev_95"),
            "earlier non-P0 Event #95 item MUST NOT be dropped by 08:30 radar watermark: {items:?}"
        );
        assert!(
            items
                .iter()
                .any(|it| it.title == "Review Q1 hardware budget draft"
                    && it.source_ref == "feishu:mgmt/ev_96"),
            "same-group non-P0 Event #96 item MUST be persisted: {items:?}"
        );
        let mdm_count = items
            .iter()
            .filter(|it| it.title == "MDM primary node offline")
            .count();
        assert_eq!(
            mdm_count, 1,
            "Event #100 already persisted by 08:30 radar must NOT be duplicated at 09:00: {items:?}"
        );

        let promises = s
            .list_promises_filtered(Some("they_owe"), Some("todo"), 20)
            .unwrap();
        assert_eq!(promises.len(), 1);
        assert_eq!(
            promises[0].text,
            "Supplier will share revised connector schedule"
        );

        let issues = s.list_issues(Some("G2_supply"), 10).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].symptom, "Lead time slippage");
        assert_eq!(issues[0].occurrence_count, 1);
    }

    // 3. Re-running daily digest on the next day while Events #95/#96/#100 are still within 24h
    //    must NOT duplicate already-persisted items/promises/issues!
    let at_next_day = Local.with_ymd_and_hms(2026, 12, 21, 9, 0, 0).unwrap();
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port2 = listener2.local_addr().unwrap().port();
    let srv2 = tokio::spawn(async move {
        // Only G2_supply & G4_mgmt map + 1 reduce if events still within 24h?
        // Actually 2026-12-21 09:00 - 24h = 2026-12-20 09:00, so move #95/#96/#100 slightly after 09:00?
        // Instead test overlap at 2026-12-21 08:10? Daily digest requires hour >= 9.
        // So we test with a forced clear of daily slot at 2026-12-20 09:30 to prove watermark dedup!
        for _ in 0..3 {
            let (mut sock, _) = listener2.accept().await.unwrap();
            let req_body = read_http_request_body(&mut sock).await;
            let content_json = if req_body.contains("Reduce group summaries") {
                serde_json::json!({
                    "headline": "Re-run digest",
                    "p0_actions": [],
                    "p1_followup": [],
                    "calendar_conflicts": [],
                    "health_notes": []
                })
                .to_string()
            } else {
                serde_json::json!({
                    "group": "G2_supply",
                    "items": [{
                        "priority": "P1",
                        "kind": "action",
                        "title": "Connector lead time shifted",
                        "summary": "Duplicate candidate",
                        "source_ref": "wx:supply/ev_95"
                    }],
                    "promises": [{
                        "direction": "they_owe",
                        "status": "todo",
                        "text": "Supplier will share revised connector schedule",
                        "source_ref": "wx:supply/ev_95"
                    }],
                    "recurring_issues": [{
                        "bucket": "G2_supply",
                        "model_or_vendor": "Connector Vendor",
                        "symptom": "Lead time slippage",
                        "source_ref": "wx:supply/ev_95"
                    }]
                })
                .to_string()
            };
            let resp_body = serde_json::json!({
                "choices": [{ "message": { "content": content_json } }],
                "usage": { "total_tokens": 50 }
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(http.as_bytes()).await.unwrap();
        }
    });

    // Clear daily slot key only (keep watermarks=100) and run at 09:30 to verify watermark prevents duplicate persistence.
    {
        let _ = at_next_day;
        let mut s = store.lock().await;
        s.upsert_task_schedule(&TaskScheduleRow {
            task_id: "job_digest_and_health".into(),
            last_run_at: at_09_00.to_rfc3339(),
            last_status: "ok".into(),
            last_slot_key: String::new(),
            updated_at: at_09_00.to_rfc3339(),
        })
        .unwrap();
    }
    let cfg2 = save_and_load_config(&home, &base_live_config_json(&lark_bin, Some(port2)));
    let llm2 = make_test_llm(&cfg2).await;
    let ctx_0930 = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg2),
        store: Arc::clone(&store),
        llm: Some(llm2),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 30, 0).unwrap(),
    };
    let out_0930 = job_digest_and_health::run(&ctx_0930).await.unwrap();
    srv2.await.unwrap();
    assert_eq!(out_0930.status, "ok");

    let s = store.lock().await;
    assert_eq!(
        s.list_open_items(20)
            .unwrap()
            .iter()
            .filter(|it| it.title == "Connector lead time shifted")
            .count(),
        1,
        "already-persisted Event #95 must NOT be duplicated on subsequent daily digest"
    );
    assert_eq!(
        s.list_promises_filtered(Some("they_owe"), Some("todo"), 20)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        s.list_issues(Some("G2_supply"), 10).unwrap()[0].occurrence_count,
        1
    );
}

#[tokio::test]
async fn p0_and_digest_card_2_0_resolve_chat_names_forbid_english_labels_and_bind_callback_token() {
    let tmp = TempDir::new("p0-card-2-0");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("entities.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "company": "Acme Corp",
            "chat_names": {
                "oc_demo_001": "SK27研发攻坚群",
                "50000000001@chatroom": "供应链核心群"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Direct source resolution checks (mapped Feishu, mapped WeChat, unmapped opaque IDs)
    assert_eq!(
        job_digest_and_health::resolve_readable_source(
            &home,
            "feishu",
            "oc_demo_001",
            "feishu:chat:oc_demo_001"
        ),
        "飞书 · SK27研发攻坚群"
    );
    assert_eq!(
        job_digest_and_health::resolve_readable_source(
            &home,
            "wechat",
            "",
            "wechat:50000000001@chatroom"
        ),
        "微信 · 供应链核心群"
    );
    let unmapped_feishu = job_digest_and_health::resolve_readable_source(
        &home,
        "feishu",
        "oc_demo_unmapped",
        "feishu:chat:oc_demo_unmapped",
    );
    assert_eq!(unmapped_feishu, "飞书群");
    assert!(!unmapped_feishu.contains("oc_demo_unmapped"));

    let dm_log = tmp.path().join("cards.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let now = Local.with_ymd_and_hms(2026, 12, 20, 9, 20, 0).unwrap();
    let ts = now.to_rfc3339();
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_001".into(),
                    msg_id: "fm_p0_1".into(),
                    sender: "Demo Eng".into(),
                    occurred_at: ts.clone(),
                    source_updated_at: ts.clone(),
                    fetched_at: ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "紧急：SK27 样机主板停产风险，请立刻拍板替换方案".into(),
                    source_ref: "feishu:chat:oc_demo_001".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_unmapped".into(),
                    msg_id: "fm_p0_2".into(),
                    sender: "Demo QA".into(),
                    occurred_at: ts.clone(),
                    source_updated_at: ts.clone(),
                    fetched_at: ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "紧急：未命名群反馈测试环境异常".into(),
                    source_ref: "feishu:chat:oc_demo_unmapped".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        // 1 map call for G1_SK27 (or G_other) + 1 map call + 1 reduce call
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_http_request_body(&mut sock).await;
            let content = if req.contains("digest reducer") {
                serde_json::json!({
                    "headline": "今日有两项 P0 产线与测试告警",
                    "p0_actions": [
                        { "title": "SK27 主板停产风险", "detail": "需立即拍板替代料", "source_ref": "feishu:chat:oc_demo_001" }
                    ],
                    "p1_followup": [],
                    "calendar_agenda": [],
                    "calendar_conflicts": [],
                    "health_notes": ["系统正常"]
                })
                .to_string()
            } else if req.contains("oc_demo_001") {
                serde_json::json!({
                    "group": "G1_SK27",
                    "items": [{
                        "priority": "P0",
                        "kind": "risk",
                        "relation": "product",
                        "entity": "SK27",
                        "title": "[P0] 主板停产风险",
                        "summary": "关键料号缺货导致产线停摆风险",
                        "action_needed": "立刻确认替代料方案并通知工厂",
                        "owner": "研发负责人",
                        "due": "今天 18:00",
                        "channel": "feishu",
                        "chat_id": "oc_demo_001",
                        "source_ref": "feishu:chat:oc_demo_001"
                    }],
                    "promises": [],
                    "recurring_issues": [],
                    "need_backfill": []
                })
                .to_string()
            } else {
                serde_json::json!({
                    "group": "G_other",
                    "items": [{
                        "priority": "P0",
                        "kind": "risk",
                        "relation": "qa",
                        "entity": "测试平台",
                        "title": "未命名群测试异常",
                        "summary": "自动化回归连续失败",
                        "action_needed": true,
                        "owner": "测试负责人",
                        "due": "今天",
                        "channel": "feishu",
                        "chat_id": "oc_demo_unmapped",
                        "source_ref": "feishu:chat:oc_demo_unmapped"
                    }],
                    "promises": [],
                    "recurring_issues": [],
                    "need_backfill": []
                })
                .to_string()
            };
            let body = serde_json::json!({
                "choices": [{ "message": { "content": content } }],
                "usage": { "total_tokens": 120 }
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(http.as_bytes()).await.unwrap();
        }
    });

    let mut cfg_val = base_live_config_json(&lark_bin, Some(port));
    cfg_val["groups"]["g1_products"] = serde_json::json!({
        "SK27": ["oc_demo_001"]
    });
    let cfg = save_and_load_config(&home, &cfg_val);
    let llm = make_test_llm(&cfg).await;

    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now,
    };
    let out = job_digest_and_health::run(&ctx).await.unwrap();
    srv.await.unwrap();
    assert_eq!(out.status, "ok");

    let sent_records: Vec<serde_json::Value> = fs::read_to_string(&dm_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let p0_cards: Vec<&serde_json::Value> = sent_records
        .iter()
        .filter(|r| {
            r["idempotency_key"]
                .as_str()
                .is_some_and(|k| k.starts_with("p0-radar-"))
        })
        .collect();
    assert_eq!(p0_cards.len(), 2, "expected 2 P0 Card 2.0 alerts");

    let mapped_rec = p0_cards
        .iter()
        .find(|r| {
            r["card"]["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains("主板停产风险")
        })
        .expect("mapped P0 card present");
    let mapped_card = &mapped_rec["card"];
    let mapped_card_str = serde_json::to_string(mapped_card).unwrap();
    assert_eq!(mapped_card["schema"], "2.0");
    assert_eq!(mapped_card["header"]["template"], "red");
    assert_eq!(
        mapped_card["header"]["title"]["content"],
        "🚨 P0 紧急事项 · 主板停产风险"
    );
    assert!(
        mapped_card_str.contains("飞书 · SK27研发攻坚群"),
        "expected resolved Chinese group name in P0 card: {mapped_card_str}"
    );
    assert!(
        !mapped_card_str.contains("oc_demo_001"),
        "raw oc_ chat ID must NEVER appear in P0 card: {mapped_card_str}"
    );
    for forbidden in ["Entity:", "Action:", "Owner:", "Due:", "Ref:"] {
        assert!(
            !mapped_card_str.contains(forbidden),
            "raw English label '{forbidden}' must not appear in P0 card: {mapped_card_str}"
        );
    }

    // Verify 3 Card 2.0 interactive buttons and DB callback_token binding
    let buttons: Vec<&serde_json::Value> = mapped_card["body"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|el| el.get("columns").and_then(serde_json::Value::as_array))
        .flat_map(|cols| cols.iter())
        .filter_map(|col| col.get("elements").and_then(serde_json::Value::as_array))
        .flat_map(|els| els.iter())
        .filter(|el| el.get("tag").and_then(serde_json::Value::as_str) == Some("button"))
        .collect();
    assert_eq!(
        buttons.len(),
        3,
        "P0 Card 2.0 must have exactly 3 action buttons"
    );
    let btn_actions: Vec<&str> = buttons
        .iter()
        .map(|b| b["behaviors"][0]["value"]["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        btn_actions,
        vec!["p0_item_done", "p0_item_snooze_2h", "p0_item_dismiss"]
    );
    let btn_val = &buttons[0]["behaviors"][0]["value"];
    assert_eq!(btn_val["kind"], "p0_item");
    let btn_item_id = btn_val["item_id"].as_i64().unwrap();
    let btn_dedup_key = btn_val["dedup_key"].as_str().unwrap();
    let btn_token = btn_val["callback_token"].as_str().unwrap();
    assert!(btn_item_id > 0);
    assert_eq!(btn_token.len(), 32);
    assert!(btn_token.chars().all(|c| c.is_ascii_hexdigit()));

    {
        let s = store.lock().await;
        let (db_tok, db_cnt, db_exp, db_body): (String, i64, String, String) = s
            .connection()
            .query_row(
                "SELECT callback_token, callback_update_count, COALESCE(callback_expires_at, ''), body_summary
                 FROM notifications WHERE dedup_key = ?1",
                workbench_core::rusqlite::params![btn_dedup_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(db_tok, btn_token);
        assert_eq!(db_cnt, 0);
        assert!(!db_exp.is_empty());
        for forbidden in [
            "Entity:",
            "Action:",
            "Owner:",
            "Due:",
            "Ref:",
            "oc_demo_001",
        ] {
            assert!(
                !db_body.contains(forbidden),
                "notifications.body_summary leaked '{forbidden}': {db_body}"
            );
        }
        assert!(db_body.contains("飞书 · SK27研发攻坚群"));
    }

    // Verify unmapped group hides raw oc_demo_unmapped AND boolean action_needed=true renders clean Chinese
    let unmapped_rec = p0_cards
        .iter()
        .find(|r| {
            r["card"]["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains("未命名群测试异常")
        })
        .expect("unmapped P0 card present");
    let unmapped_str = serde_json::to_string(&unmapped_rec["card"]).unwrap();
    assert!(!unmapped_str.contains("oc_demo_unmapped"));
    assert!(unmapped_str.contains("飞书群"));
    assert!(unmapped_str.contains("需要尽快确认处理"));
    assert!(!unmapped_str.contains("> true"));

    // Verify Daily Digest Card 2.0 structure
    let digest_rec = sent_records
        .iter()
        .find(|r| r["idempotency_key"] == "digest-2026-12-20")
        .expect("digest Card 2.0 present");
    let digest_card = &digest_rec["card"];
    assert_eq!(digest_card["schema"], "2.0");
    assert_eq!(digest_card["header"]["template"], "blue");
    assert_eq!(
        digest_card["header"]["title"]["content"],
        "☀️ 每日晨报 · 2026-12-20"
    );
    assert!(digest_card["header"]["subtitle"]["content"]
        .as_str()
        .unwrap()
        .contains("系统健康正常"));
    let digest_str = serde_json::to_string(digest_card).unwrap();
    assert!(digest_str.contains("可在 Mac 顶部菜单栏「AI助理」逐条勾选处理待办"));
}

#[tokio::test]
async fn dispatch_due_snoozed_p0_alerts_resends_fresh_card_clears_snooze_and_is_idempotent() {
    let tmp = TempDir::new("p0-snooze-sweep");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("entities.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "chat_names": { "oc_demo_001": "SK27产线群" }
        }))
        .unwrap(),
    )
    .unwrap();

    let dm_log = tmp.path().join("snooze_cards.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let now = Local.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
    let due_ts = (now - chrono::Duration::minutes(5)).to_rfc3339();
    let future_ts = (now + chrono::Duration::hours(1)).to_rfc3339();
    let created_ts = (now - chrono::Duration::hours(2)).to_rfc3339();

    let (due_open_id, future_open_id, due_done_id) = {
        let mut s = store.lock().await;
        let id1 = s
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "risk",
                "product",
                "到期待复提醒事项",
                "暂缓 2 小时已到期",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                &created_ts,
                "SK27",
                "立即跟进工厂",
                "研发",
                "今天",
            )
            .unwrap();
        s.update_item_status_and_note(id1, Some("open"), None, Some(&due_ts), &created_ts)
            .unwrap();

        let id2 = s
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "action",
                "product",
                "未到期暂缓事项",
                "尚在暂缓期内",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                &created_ts,
                "SK27",
                "稍后跟进",
                "研发",
                "明天",
            )
            .unwrap();
        s.update_item_status_and_note(id2, Some("open"), None, Some(&future_ts), &created_ts)
            .unwrap();

        let id3 = s
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "action",
                "product",
                "已完成事项不应重推",
                "已关闭",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                &created_ts,
                "SK27",
                "",
                "",
                "",
            )
            .unwrap();
        s.update_item_status_and_note(id3, Some("done"), None, Some(&due_ts), &created_ts)
            .unwrap();
        (id1, id2, id3)
    };

    let cfg = save_and_load_config(&home, &base_live_config_json(&lark_bin, None));
    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now,
    };

    // First sweep re-alerts strictly the 1 due open item
    let sent1 = job_digest_and_health::dispatch_due_snoozed_p0_alerts(&ctx, false)
        .await
        .unwrap();
    assert_eq!(sent1, 1);

    let recs: Vec<serde_json::Value> = fs::read_to_string(&dm_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(recs.len(), 1);
    let dk = recs[0]["idempotency_key"].as_str().unwrap();
    assert!(dk.starts_with(&format!("p0-snooze-{due_open_id}-")));
    let card_str = serde_json::to_string(&recs[0]["card"]).unwrap();
    assert!(card_str.contains("到期待复提醒事项"));
    assert!(card_str.contains("飞书 · SK27产线群"));
    assert!(!card_str.contains("oc_demo_001"));

    // Verify fresh callback_token pre-bound in notifications & snoozed_until cleared on due item only
    {
        let s = store.lock().await;
        let (tok, exp, st): (String, String, String) = s
            .connection()
            .query_row(
                "SELECT callback_token, COALESCE(callback_expires_at, ''), status
                 FROM notifications WHERE dedup_key = ?1",
                workbench_core::rusqlite::params![dk],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(tok.len(), 32);
        assert!(!exp.is_empty());
        assert_eq!(st, "sent");

        assert_eq!(
            s.get_item_by_id(due_open_id)
                .unwrap()
                .unwrap()
                .snoozed_until,
            ""
        );
        assert_eq!(
            s.get_item_by_id(future_open_id)
                .unwrap()
                .unwrap()
                .snoozed_until,
            future_ts
        );
        assert_eq!(
            s.get_item_by_id(due_done_id).unwrap().unwrap().status,
            "done"
        );
    }

    // Second sweep MUST return 0 and send ZERO additional cards
    let sent2 = job_digest_and_health::dispatch_due_snoozed_p0_alerts(&ctx, false)
        .await
        .unwrap();
    assert_eq!(sent2, 0);
    let recs_after: Vec<serde_json::Value> = fs::read_to_string(&dm_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(recs_after.len(), 1);
}

#[test]
fn context_workspace_dir_lookup_refuses_symlink_and_injects_user_preferences() {
    let tmp = TempDir::new("ctx-ws-prefs");
    let home = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(ws.join("全局")).unwrap();
    fs::create_dir_all(&home).unwrap();

    // Symlink target outside workspace must be refused
    let secret = tmp.path().join("secret.md");
    fs::write(&secret, "SECRET_SYMLINK_LEAK").unwrap();
    std::os::unix::fs::symlink(&secret, ws.join("全局/当前事项.md")).unwrap();

    let mut store = Store::open(&home.join("assistant.db")).unwrap();
    let now_rfc = "2026-12-21T10:00:00+08:00";
    store
        .upsert_persona_rule(
            "supplier",
            "style",
            "Always confirm MOQ before ETA, contact 13800138000",
            "confirmed",
            2,
            "manual",
            now_rfc,
        )
        .unwrap();
    let item_id = store
        .insert_item_full(
            None,
            "feishu",
            "oc_demo",
            "P1",
            "action",
            "",
            "Confirm packing spec",
            "Need carton spec",
            "feishu:chat:oc_demo",
            "external_untrusted",
            now_rfc,
            "MODEL_A",
            "Reply supplier",
            "OwnerA",
            "",
        )
        .unwrap();
    store
        .update_item_status_and_note(
            item_id,
            Some("done"),
            Some("Confirmed 20pcs per carton via 13800138000"),
            None,
            now_rfc,
        )
        .unwrap();

    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &tmp.path().join("dm.jsonl"));
    let mut cfg_val = base_live_config_json(&lark_bin, None);
    cfg_val["global"]["workspace_dir"] = serde_json::json!(ws.to_str().unwrap());
    let cfg = save_and_load_config(&home, &cfg_val);

    let bundle = workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &store);
    assert!(
        !bundle
            .current_matters_excerpt
            .contains("SECRET_SYMLINK_LEAK"),
        "symlink must be refused"
    );
    assert!(bundle
        .user_preferences_and_notes
        .contains("Always confirm MOQ"));
    assert!(bundle
        .user_preferences_and_notes
        .contains("Confirmed 20pcs per carton"));
    assert!(!bundle.user_preferences_and_notes.contains("13800138000"));
    assert!(!bundle.user_preferences_and_notes.contains("[PHONE]"));

    // Replace symlink with real workspace file -> preferred over fallback
    fs::remove_file(ws.join("全局/当前事项.md")).unwrap();
    fs::write(ws.join("全局/当前事项.md"), "WS_PRIORITY_MATTER").unwrap();
    fs::write(home.join("当前事项.md"), "HOME_FALLBACK_MATTER").unwrap();
    let bundle2 = workbench_tasks::context::load_entities_and_active_context(&home, &cfg, &store);
    assert!(bundle2
        .current_matters_excerpt
        .contains("WS_PRIORITY_MATTER"));
    assert!(!bundle2
        .current_matters_excerpt
        .contains("HOME_FALLBACK_MATTER"));

    let (prompt, _) =
        workbench_tasks::context::build_group_triage_prompt("G1", &[], &[], &bundle2, 8192);
    assert!(prompt.contains("[USER_PREFERENCES_AND_NOTES]"));
    assert!(prompt.contains("Always confirm MOQ"));
}

#[tokio::test]
async fn degraded_daily_digest_never_burns_slot_and_force_digest_regenerates_with_unique_dedup() {
    let tmp = TempDir::new("digest-force-slot");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    fs::create_dir_all(&home).unwrap();
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let digest_ok = serde_json::json!({
        "headline": "Digest OK",
        "p0_actions": [],
        "p1_followup": [],
        "calendar_agenda": [],
        "calendar_conflicts": [],
        "health_notes": []
    })
    .to_string();
    let (port, srv) = spawn_mock_llm(vec![(200, digest_ok.clone()), (200, digest_ok)]).await;
    let cfg = save_and_load_config(&home, &base_live_config_json(&lark_bin, Some(port)));
    let llm = make_test_llm(&cfg).await;
    let now_10 = Local.with_ymd_and_hms(2026, 12, 21, 10, 0, 0).unwrap();

    // 1. Degraded run (no LLM) MUST NOT burn daily:2026-12-21
    let ctx_deg = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: now_10,
    };
    job_digest_and_health::run(&ctx_deg).await.unwrap();
    {
        let s = store.lock().await;
        let sched = s.get_task_schedule("job_digest_and_health").unwrap();
        assert!(
            sched.is_none_or(|r| !r.last_slot_key.contains("daily:2026-12-21")),
            "degraded digest must NOT burn daily slot"
        );
    }

    // 2. Successful AI run burns daily:2026-12-21
    let ctx_ok = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: now_10,
    };
    job_digest_and_health::run(&ctx_ok).await.unwrap();
    {
        let s = store.lock().await;
        let sched = s
            .get_task_schedule("job_digest_and_health")
            .unwrap()
            .unwrap();
        assert!(sched.last_slot_key.contains("daily:2026-12-21"));
    }

    // 3. force_digest clears slot and sends with unique dedup key digest-2026-12-21-HHMMSS
    let now_11_30 = Local.with_ymd_and_hms(2026, 12, 21, 11, 30, 45).unwrap();
    let ctx_force = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: true,
        now: now_11_30,
    };
    job_digest_and_health::run(&ctx_force).await.unwrap();
    srv.abort();
    let notifs = store.lock().await.list_notifications(20).unwrap();
    assert!(
        notifs
            .iter()
            .any(|n| n.dedup_key == "digest-2026-12-21-113045" && n.status == "sent"),
        "expected unique force_digest notification dedup key, got: {notifs:?}"
    );
}

#[tokio::test]
async fn daily_retention_prunes_events_rotates_backups_and_logs_preserving_symlinks() {
    let tmp = TempDir::new("daily-retention");
    let home = tmp.path().join("home");
    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    fs::create_dir_all(home.join("backups")).unwrap();
    fs::create_dir_all(home.join("logs/subdir")).unwrap();

    // Create 9 regular backup .db files -> keep newest 7
    for i in 0..9 {
        let p = home.join(format!("backups/assistant_{i:02}.db"));
        fs::write(&p, b"db").unwrap();
        let mtime = std::time::SystemTime::now() - std::time::Duration::from_secs((10 - i) * 3600);
        let _ = fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(mtime);
    }

    // Create old regular log (>14d), fresh log (<14d), and symlink in logs/
    let old_log = home.join("logs/old.log");
    let fresh_log = home.join("logs/fresh.log");
    let target = tmp.path().join("outside.log");
    fs::write(&old_log, b"old").unwrap();
    fs::write(&fresh_log, b"fresh").unwrap();
    fs::write(&target, b"target").unwrap();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 24 * 3600);
    let _ = fs::File::options()
        .write(true)
        .open(&old_log)
        .unwrap()
        .set_modified(old_time);
    let sym_log = home.join("logs/link.log");
    std::os::unix::fs::symlink(&target, &sym_log).unwrap();

    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "wechat".into(),
                chat_id: "50000000001@chatroom".into(),
                msg_id: "old_evt_1".into(),
                sender: "UserA".into(),
                occurred_at: "2026-01-01T09:00:00+08:00".into(),
                source_updated_at: "2026-01-01T09:00:00+08:00".into(),
                fetched_at: "2026-01-01T09:01:00+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "very old message".into(),
                source_ref: "wx:old".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
        s.record_run(&workbench_core::store::NewRun {
            task_id: "job_digest_and_health".into(),
            started_at: "2026-06-01T09:00:00+08:00".into(),
            finished_at: "2026-06-01T09:05:00+08:00".into(),
            duration_ms: 100,
            exit_code: 0,
            status: "ok".into(),
            coverage_range: String::new(),
            fetched_count: 1,
            inserted_count: 0,
            skipped_count: 0,
            redacted_count: 0,
            llm_calls: 0,
            est_tokens: 0,
            error_summary: String::new(),
        })
        .unwrap();
    }

    let cfg = save_and_load_config(&home, &base_live_config_json(&lark_bin, None));
    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 21, 8, 0, 0).unwrap(),
    };
    job_digest_and_health::run(&ctx).await.unwrap();

    let remaining_dbs: Vec<_> = fs::read_dir(home.join("backups"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("db"))
        .collect();
    assert_eq!(remaining_dbs.len(), 7);
    assert!(!old_log.exists(), "expired regular log must be removed");
    assert!(fresh_log.exists(), "fresh log must remain");
    assert!(
        sym_log.symlink_metadata().is_ok(),
        "symlink must NEVER be removed"
    );
    assert!(home.join("logs/subdir").is_dir(), "subdir must remain");
    assert!(target.exists(), "symlink target must remain");
    assert_eq!(
        store
            .lock()
            .await
            .list_events_since("2025-01-01T00:00:00+08:00", 10)
            .unwrap()
            .len(),
        0,
        "90d event retention must prune old events"
    );
}

#[tokio::test]
async fn morning_digest_excludes_no_due_tasks_humanizes_sources_normalizes_dims_and_shows_promises()
{
    let tmp = TempDir::new("digest-exec-5sec");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("entities.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "chat_names": {
                "50000000001@chatroom": "供应链核心群",
                "oc_demo_001": "研发攻坚群"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dm_log = tmp.path().join("dm.jsonl");
    let lark_bin = write_strict_lark_dm_mock(&tmp.path().join("bin"), &dm_log);
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let now = Local.with_ymd_and_hms(2026, 12, 21, 9, 15, 0).unwrap();
    let ts = now.to_rfc3339();
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu_task".into(),
                    chat_id: "task_list".into(),
                    msg_id: "nodue-1".into(),
                    sender: "task".into(),
                    occurred_at: ts.clone(),
                    source_updated_at: ts.clone(),
                    fetched_at: ts.clone(),
                    provenance: "user_direct".into(),
                    body: "[NO_DUE] Historical backlog item alpha".into(),
                    source_ref: "feishu:task:11111111-1111-1111-1111-111111111111".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu_task".into(),
                    chat_id: "task_list".into(),
                    msg_id: "nodue-2".into(),
                    sender: "task".into(),
                    occurred_at: ts.clone(),
                    source_updated_at: ts.clone(),
                    fetched_at: ts.clone(),
                    provenance: "user_direct".into(),
                    body: "[NO_DUE] Historical backlog item beta".into(),
                    source_ref: "feishu:task:22222222-2222-2222-2222-222222222222".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu_task".into(),
                    chat_id: "task_list".into(),
                    msg_id: "overdue-1".into(),
                    sender: "task".into(),
                    occurred_at: ts.clone(),
                    source_updated_at: ts.clone(),
                    fetched_at: ts.clone(),
                    provenance: "user_direct".into(),
                    body: "[TASK_OVERDUE] Confirm enclosure size 30*30*10mm".into(),
                    source_ref: "feishu:task:33333333-3333-3333-3333-333333333333".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
        s.insert_promise_with_status(
            "i_owe",
            "todo",
            "发送外壳公差确认单",
            "客户代表A",
            "Owner",
            "2026-12-22",
            "wechat:50000000001@chatroom",
        )
        .unwrap();
        s.insert_promise_with_status(
            "they_owe",
            "doing",
            "提交贴片排期表",
            "代工厂B",
            "Vendor",
            "2026-12-23",
            "feishu:chat:oc_demo_001",
        )
        .unwrap();
        // G5 invoice promise MUST stay isolated from morning digest.
        s.insert_promise_with_status(
            "i_owe",
            "todo",
            "G5_SECRET_INVOICE_PROMISE",
            "Finance",
            "Owner",
            "2026-12-22",
            "wechat:50000000099@chatroom",
        )
        .unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let map_req_capture = Arc::new(Mutex::new(String::new()));
    let map_cap_srv = Arc::clone(&map_req_capture);
    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req_body = read_http_request_body(&mut sock).await;
            let content_json = if req_body.contains("Reduce group summaries") {
                serde_json::json!({
                    "headline": "今日重点确认外壳尺寸 30*30*10mm 与贴片排期",
                    "p0_actions": [{
                        "title": "确认外壳尺寸",
                        "detail": "工厂等 30*30*10mm 终版参数",
                        "source_ref": "feishu:task:33333333-3333-3333-3333-333333333333"
                    }],
                    "rd_product": [{
                        "title": "样机联调",
                        "detail": "温升回归测试完成",
                        "source_ref": "G1_FS8"
                    }],
                    "supply_chain": [{
                        "title": "料号交期",
                        "detail": "核心料下周到货",
                        "source_ref": "wechat:50000000001@chatroom"
                    }],
                    "clients_sales": [{
                        "title": "样品确认",
                        "detail": "客户待确认发货时间",
                        "source_ref": "wechat:50000000009@chatroom"
                    }],
                    "management_ops": [{
                        "title": "周会纪要",
                        "detail": "同步 Q1 研发里程碑",
                        "source_ref": "local_git:/tmp/demo-repo"
                    }],
                    "calendar_agenda": [],
                    "calendar_conflicts": [],
                    "health_notes": ["系统正常运行"]
                })
                .to_string()
            } else {
                *map_cap_srv.lock().await = req_body;
                serde_json::json!({
                    "group": "G3_customers",
                    "items": [],
                    "promises": [],
                    "recurring_issues": []
                })
                .to_string()
            };
            let resp_body = serde_json::json!({
                "choices": [{ "message": { "content": content_json } }],
                "usage": { "total_tokens": 90 }
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(http.as_bytes()).await.unwrap();
        }
    });

    let mut cfg_val = base_live_config_json(&lark_bin, Some(port));
    cfg_val["groups"]["g5_invoice"] = serde_json::json!(["50000000099@chatroom"]);
    let cfg = save_and_load_config(&home, &cfg_val);
    let llm = make_test_llm(&cfg).await;

    assert_eq!(
        job_digest_and_health::humanize_digest_source_ref(
            &cfg,
            &home,
            "feishu:task:33333333-3333-3333-3333-333333333333"
        ),
        "飞书任务"
    );
    assert_eq!(
        job_digest_and_health::humanize_digest_source_ref(
            &cfg,
            &home,
            "wechat:50000000001@chatroom"
        ),
        "微信 · 供应链核心群"
    );
    assert_eq!(
        job_digest_and_health::humanize_digest_source_ref(&cfg, &home, "G1_FS8"),
        "产品研发"
    );
    let composite = job_digest_and_health::humanize_digest_source_ref(
        &cfg,
        &home,
        "wechat:50000000001@chatroom|feishu:task:33333333-4444-5555-6666-777777777777",
    );
    assert_eq!(composite, "微信 · 供应链核心群 / 飞书任务");
    assert!(!composite.contains("@chatroom"));
    assert!(!composite.contains("33333333-4444-5555-6666-777777777777"));

    let embedded_chat = job_digest_and_health::humanize_digest_source_ref(
        &cfg,
        &home,
        "TeamChat (50000000001@chatroom)",
    );
    assert_eq!(embedded_chat, "TeamChat");
    assert!(!embedded_chat.contains("@chatroom"));

    let embedded_uuid = job_digest_and_health::humanize_digest_source_ref(
        &cfg,
        &home,
        "TeamChat (33333333-4444-5555-6666-777777777777)",
    );
    assert_eq!(embedded_uuid, "TeamChat");
    assert!(!embedded_uuid.contains("33333333-4444-5555-6666-777777777777"));

    assert_eq!(
        job_digest_and_health::humanize_digest_source_ref(&cfg, &home, "G1_FS8/G2_supply"),
        "产品研发 / 采购与供应链"
    );
    assert_eq!(
        job_digest_and_health::humanize_digest_source_ref(&cfg, &home, "github:org/repo"),
        "GitHub"
    );

    let ctx = TaskContext {
        assistant_home: home.clone(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now,
    };
    let out = job_digest_and_health::run(&ctx).await.unwrap();
    srv.await.unwrap();
    assert_eq!(out.status, "ok");

    // [NO_DUE] tasks must NOT enter Map-Reduce prompt, while [TASK_OVERDUE] task MUST remain.
    let map_req = map_req_capture.lock().await.clone();
    assert!(!map_req.contains("Historical backlog item alpha"));
    assert!(!map_req.contains("Historical backlog item beta"));
    assert!(map_req.contains("TASK_OVERDUE"));

    let md = fs::read_to_string(home.join("daily/2026-12-21.md")).unwrap();
    assert!(
        md.contains("## 🔴 今日急办与拍板"),
        "missing P0 heading: {md}"
    );
    assert!(
        md.contains("## 📂 进展与跟进"),
        "missing progress heading: {md}"
    );
    assert!(md.contains("### 产品研发"), "missing RD subsection: {md}");
    assert!(md.contains("### 供应链采购"), "missing SC subsection: {md}");
    assert!(
        md.contains("### 客户与商务"),
        "missing sales subsection: {md}"
    );
    assert!(md.contains("### 内部管理"), "missing mgmt subsection: {md}");
    assert!(
        md.contains("## 🤝 承诺雷达"),
        "missing promises heading: {md}"
    );
    assert!(md.contains("### 我欠别人"), "missing i_owe heading: {md}");
    assert!(
        md.contains("### 别人欠我"),
        "missing they_owe heading: {md}"
    );
    assert!(md.contains("发送外壳公差确认单"));
    assert!(md.contains("提交贴片排期表"));
    assert!(
        !md.contains("G5_SECRET_INVOICE_PROMISE"),
        "G5 invoice promise must never appear in morning digest: {md}"
    );
    assert!(
        md.contains("30×30×10mm"),
        "dimension asterisks not normalized: {md}"
    );
    assert!(!md.contains("30*30*10mm"), "raw asterisks leaked: {md}");
    assert!(md.contains("**今日重点确认外壳尺寸 30×30×10mm 与贴片排期**"));
    assert!(md.contains("飞书任务"));
    assert!(md.contains("微信 · 供应链核心群"));
    assert!(md.contains("飞书 · 研发攻坚群"));
    assert!(md.contains("微信群"));
    assert!(md.contains("本地研发"));
    assert!(md.contains("产品研发"));
    for raw in [
        "feishu:task:33333333",
        "50000000001@chatroom",
        "50000000009@chatroom",
        "oc_demo_001",
        "G1_FS8",
        "local_git:/tmp/demo-repo",
    ] {
        assert!(
            !md.contains(raw),
            "raw source identifier '{raw}' leaked into digest: {md}"
        );
    }
    assert!(
        md.contains("> 📌 另有 2 条飞书无截止日历史任务，已在「待办事项」中归档查看。"),
        "missing compact NO_DUE footer: {md}"
    );
}
