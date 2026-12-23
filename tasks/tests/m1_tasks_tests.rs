#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::{NewEvent, Store};
use workbench_core::CoreError;
use workbench_tasks::{
    collect_dev, collect_feishu, collect_wechat, collect_whatsapp, dispatch_task,
    job_digest_and_health, TaskContext, TaskId,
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
        let path = std::env::temp_dir().join(format!("wb-m1-{prefix}-{nanos}-{seq}"));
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

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    p
}

async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (String, String) {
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
        let headers = String::from_utf8_lossy(&raw[..hend]).to_string();
        let body = String::from_utf8_lossy(&raw[hend..end]).to_string();
        (headers, body)
    } else {
        (String::new(), String::new())
    }
}

async fn read_http_request_body(sock: &mut tokio::net::TcpStream) -> String {
    read_http_request(sock).await.1
}

fn make_base_config_json(home: &Path) -> serde_json::Value {
    let _ = home;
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
            "collect_wechat": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": true },
            "collect_whatsapp": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": true },
            "collect_feishu": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": true },
            "collect_dev": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": true },
            "job_digest_and_health": { "enabled": true, "interval_sec": 3600, "timeout_sec": 60, "dry_run": true }
        },
        "channels": {
            "wechat": {},
            "whatsapp": {},
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_user"
            },
            "dev": {},
            "invoice": {},
            "voice": {},
            "integrations": {}
        },
        "groups": {}
    })
}

fn save_and_load_config(home: &Path, val: &serde_json::Value) -> Arc<Config> {
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

fn make_ctx(
    home: &Path,
    config: Arc<Config>,
    store: Arc<Mutex<Store>>,
    llm: Option<Arc<LlmClient>>,
) -> TaskContext {
    TaskContext {
        assistant_home: home.to_path_buf(),
        config,
        store,
        llm,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap(),
    }
}

#[tokio::test]
async fn collect_wechat_enforces_loopback_handles_generation_change_filters_and_attachments() {
    assert!(matches!(
        collect_wechat::validate_loopback_mcp_url("http://10.0.0.1:21454/mcp"),
        Err(CoreError::SsrfBlocked(_))
    ));
    assert!(matches!(
        collect_wechat::validate_loopback_mcp_url("https://example.com/mcp"),
        Err(CoreError::SsrfBlocked(_))
    ));
    assert!(collect_wechat::validate_loopback_mcp_url("http://127.0.0.1:21454/mcp").is_ok());

    let phase = Arc::new(AtomicUsize::new(1));
    let phase_srv = Arc::clone(&phase);
    let tool_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let tool_calls_srv = Arc::clone(&tool_calls);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let phase_cur = phase_srv.load(Ordering::SeqCst);
            let calls_ref = Arc::clone(&tool_calls_srv);
            tokio::spawn(async move {
                let (headers, body) = read_http_request(&mut sock).await;
                if body.is_empty() {
                    return;
                }
                let headers_lower = headers.to_ascii_lowercase();
                if !headers_lower.contains("application/json")
                    || !headers_lower.contains("text/event-stream")
                {
                    let resp = "HTTP/1.1 406 Not Acceptable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let rpc_id = req.get("id").cloned().unwrap_or(serde_json::json!(1));

                if method == "initialize" {
                    assert!(headers_lower.contains("mcp-protocol-version: 2025-11-25"));
                    let init_rpc = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-wechat-mcp", "version": "1.0" }
                        }
                    });
                    let sse = format!("event: message\ndata: {init_rpc}\n\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess_demo_1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                assert!(
                    headers_lower.contains("mcp-session-id: sess_demo_1"),
                    "missing Mcp-Session-Id header: {headers}"
                );
                assert!(
                    headers_lower.contains("mcp-protocol-version: 2025-11-25"),
                    "missing Mcp-Protocol-Version header: {headers}"
                );

                if method == "notifications/initialized" {
                    let resp =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                let tool = req
                    .pointer("/params/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                calls_ref.lock().await.push(tool.clone());

                let structured_val = match tool.as_str() {
                    "accounts.list" => {
                        let login_gen = if phase_cur >= 3 { 2 } else { 1 };
                        serde_json::json!({
                            "accounts": [{
                                "account_id": "acct_demo_1",
                                "instance_id": "inst_demo",
                                "login_generation": login_gen
                            }]
                        })
                    }
                    "conversations.list" => {
                        assert_eq!(
                            req.pointer("/params/arguments/account_id")
                                .and_then(|v| v.as_str()),
                            Some("acct_demo_1")
                        );
                        let login_gen = if phase_cur >= 3 { 2 } else { 1 };
                        serde_json::json!({
                            "instance_id": "inst_demo",
                            "login_generation": login_gen,
                            "conversations": [
                                {
                                    "conversation_id": "50000000001@chatroom",
                                    "display_name": "SK27 Project",
                                    "type": "group",
                                    "tags": [],
                                    "last_message_at": "2026-12-20T09:00:00+08:00",
                                    "last_message_preview": "invoice attached call 13800138000",
                                    "unread_count": 1
                                },
                                {
                                    "conversation_id": "50000000002@chatroom",
                                    "display_name": "Excluded By Id",
                                    "type": "group",
                                    "tags": [],
                                    "last_message_at": "2026-12-20T09:00:00+08:00",
                                    "last_message_preview": "ignore",
                                    "unread_count": 1
                                },
                                {
                                    "conversation_id": "50000000003@chatroom",
                                    "display_name": "Noise Group",
                                    "type": "group",
                                    "tags": [],
                                    "last_message_at": "2026-12-20T09:00:00+08:00",
                                    "last_message_preview": "ignore",
                                    "unread_count": 1
                                },
                                {
                                    "conversation_id": "wxid_demo_resigned",
                                    "display_name": "Former Staff",
                                    "type": "dm",
                                    "tags": ["离职"],
                                    "last_message_at": "2026-12-20T09:00:00+08:00",
                                    "last_message_preview": "ignore",
                                    "unread_count": 1
                                },
                                {
                                    "conversation_id": "wxid_demo_stranger",
                                    "display_name": "Stranger",
                                    "type": "dm",
                                    "tags": [],
                                    "last_message_at": "2026-12-20T09:00:00+08:00",
                                    "last_message_preview": "ignore",
                                    "unread_count": 1
                                }
                            ]
                        })
                    }
                    "messages.count" => {
                        assert_eq!(
                            req.pointer("/params/arguments/account_id")
                                .and_then(|v| v.as_str()),
                            Some("acct_demo_1")
                        );
                        serde_json::json!({ "count": 2 })
                    }
                    "messages.query" => {
                        assert_eq!(
                            req.pointer("/params/arguments/account_id")
                                .and_then(|v| v.as_str()),
                            Some("acct_demo_1")
                        );
                        let mut msgs = vec![
                            serde_json::json!({
                                "message_id": "wx_m1",
                                "sender_name": "Vendor",
                                "created_at": "2026-12-20T08:55:00+08:00",
                                "content": "Please check invoice 13800138000",
                                "file_name": "invoice_01.pdf",
                                "file_id": "att_1"
                            }),
                            serde_json::json!({
                                "message_id": "wx_m2",
                                "sender_name": "Vendor",
                                "created_at": "2026-12-20T09:00:00+08:00",
                                "content": "Lunch photo",
                                "file_name": "lunch.png",
                                "file_id": "att_2"
                            }),
                        ];
                        if phase_cur >= 3 {
                            msgs.push(serde_json::json!({
                                "message_id": "wx_m3",
                                "sender_name": "Vendor",
                                "created_at": "2026-12-20T09:10:00+08:00",
                                "content": "New message after relogin"
                            }));
                        }
                        serde_json::json!({ "messages": msgs })
                    }
                    "messages.read_file" => {
                        assert_eq!(
                            req.pointer("/params/arguments/attachment_id")
                                .and_then(|v| v.as_str()),
                            Some("att_1")
                        );
                        serde_json::json!({ "saved_path": "/tmp/demo_att" })
                    }
                    _ => serde_json::json!({}),
                };

                let rpc = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": {
                        "structuredContent": structured_val,
                        "content": [{ "type": "text", "text": structured_val.to_string() }]
                    }
                })
                .to_string();
                let sse = format!("event: message\ndata: {rpc}\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDir::new("wechat");
    let mut cfg_val = make_base_config_json(tmp.path());
    cfg_val["channels"]["wechat"] = serde_json::json!({
        "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
        "wave1_chat_ids": ["50000000001@chatroom", "50000000002@chatroom", "50000000003@chatroom"],
        "excluded_chat_ids": ["50000000002@chatroom"],
        "excluded_names": ["Noise Group"],
        "whitelist_dm_ids": ["wxid_demo_resigned"],
        "excluded_tags": ["离职", "家人"],
        "attachment_keywords": ["invoice"]
    });
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None);

    // Phase 1: Initial scan -> inserts 2 messages from wave1 chat, fetches att_1 only
    let out1 = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out1.inserted_count, 2);
    assert!(out1.redacted_count >= 1);

    let calls1 = tool_calls.lock().await.clone();
    assert_eq!(
        calls1,
        vec![
            "accounts.list",
            "conversations.list",
            "messages.query",
            "messages.read_file"
        ]
    );
    tool_calls.lock().await.clear();

    // Verify stored preview snapshot was redacted and Phase 2 cache hit skips messages.query
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_wechat").unwrap().unwrap();
        assert!(!cur.meta_json.contains("13800138000"));
        assert!(cur.meta_json.contains("[PHONE_1]"));
    }

    // Phase 2: Unchanged redacted preview & same login_generation -> idle, checks messages.count, skips messages.query
    phase.store(2, Ordering::SeqCst);
    let out2 = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(out2.inserted_count, 0);
    assert_eq!(
        tool_calls.lock().await.as_slice(),
        &["accounts.list", "conversations.list", "messages.count"]
    );
    tool_calls.lock().await.clear();

    // Phase 3: login_generation changes (1 -> 2) with SAME snapshot fields -> forces re-scan + dedup
    phase.store(3, Ordering::SeqCst);
    let out3 = collect_wechat::run(&ctx).await.unwrap();
    assert_eq!(
        out3.inserted_count, 1,
        "only wx_m3 should be newly inserted"
    );
    assert_eq!(out3.skipped_count, 2, "wx_m1 and wx_m2 must deduplicate");

    let s = store.lock().await;
    let evs = s.search_events("invoice_01.pdf", 10).unwrap();
    assert_eq!(evs.len(), 1);
    assert!(!evs[0].body.contains("13800138000"));
    assert!(evs[0].body.contains("[attachment: invoice_01.pdf]"));

    srv.abort();
}

#[tokio::test]
async fn collect_whatsapp_handles_unchanged_zero_write_and_atomic_cursor() {
    let tmp = TempDir::new("whatsapp");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("wa_mode");
    fs::write(&mode_file, "unchanged").unwrap();

    let helper_script = write_exec_script(
        &bin_dir,
        "workbench-helper",
        &format!(
            r#"#!/bin/sh
mode=$(cat "{}")
if [ "$mode" = "unchanged" ]; then
  cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":true,"whatsapp_running":false,"db_stat":{{"mtime_ns":100,"size":4096}},"wal_stat":{{"mtime_ns":0,"size":0}},"max_pk":0,"sessions":[],"messages":[]}}
JSON
else
  cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":false,"db_stat":{{"mtime_ns":200,"size":8192}},"wal_stat":{{"mtime_ns":201,"size":1024}},"max_pk":250,"sessions":[],"messages":[{{"pk":249,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062320,"sender":"Acme Contact","text":"Call 13800138000 for sample","media_path":null,"media_missing":true}}]}}
JSON
fi
"#,
            mode_file.display()
        ),
    );

    let mut cfg_val = make_base_config_json(tmp.path());
    cfg_val["channels"]["whatsapp"] = serde_json::json!({
        "db_path": tmp.path().join("ChatStorage.sqlite").to_str().unwrap(),
        "whitelist_jids": ["120363000000000001@g.us"],
        "max_batch_rows": 500
    });
    cfg_val["channels"]["integrations"]["swift_helper_bin"] =
        serde_json::json!(helper_script.to_str().unwrap());

    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None);

    // 1. unchanged: true -> zero DB write
    let out1 = collect_whatsapp::run(&ctx).await.unwrap();
    assert_eq!(out1.inserted_count, 0);
    {
        let s = store.lock().await;
        assert!(s.get_cursor("collect_whatsapp").unwrap().is_none());
    }

    // 2. unchanged: false -> atomic event + 6-field cursor + stale alert suppressed when whatsapp_running=false
    fs::write(&mode_file, "changed").unwrap();
    let out2 = collect_whatsapp::run(&ctx).await.unwrap();
    assert_eq!(out2.inserted_count, 1);
    assert_eq!(out2.redacted_count, 1);

    let s = store.lock().await;
    let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
    assert_eq!(cur.last_ok_cursor, "250");
    assert_eq!(cur.processed_cursor, "250");
    let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
    assert_eq!(meta["whatsapp_running"], false);
    assert_eq!(meta["stale_alert_suppressed"], true);

    let evs = s.search_events("sample", 10).unwrap();
    assert_eq!(evs.len(), 1);
    assert!(evs[0].body.contains("[media_missing]"));
    assert!(!evs[0].body.contains("13800138000"));
}

#[tokio::test]
async fn collect_feishu_tolerates_stderr_filters_otp_elevates_external_and_detects_conflicts() {
    let tmp = TempDir::new("feishu");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let draft_phase = tmp.path().join("draft_phase");
    fs::write(&draft_phase, "1").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/bin/sh
echo "WARN: stderr warning should be tolerated" >&2
sub="$1 $2"
phase=$(cat "{}")
if [ "$sub" = "im +chat-messages-list" ]; then
  cat <<'JSON'
{{"ok":true,"data":{{"items":[{{"message_id":"om_ext_1","chat_id":"oc_demo_ext","sender":"Customer","occurred_at":"2026-12-20T09:00:00+08:00","body":"Urgent order check"}}]}}}}
JSON
elif [ "$sub" = "mail +triage" ]; then
  case "$*" in
    *"--folder SENT"*)
      echo '{{"ok":true,"data":{{"items":[]}}}}'
      exit 0
      ;;
  esac
  if [ "$phase" = "1" ]; then
    cat <<'JSON'
{{"ok":true,"data":{{"items":[
  {{"id":"mail_otp","from":"no-reply@example.com","subject":"Your OTP verification code","body":"OTP 123456","occurred_at":"2026-12-20T08:50:00+08:00","direction":"inbound"}},
  {{"id":"mail_biz","from":"partner@example.com","subject":"Contract update","body":"Please confirm delivery","occurred_at":"2026-12-20T08:55:00+08:00","direction":"inbound"}},
  {{"id":"mail_out_1","from":"me@example.com","subject":"Quote","body":"Draft version 1","occurred_at":"2026-12-20T08:58:00+08:00","direction":"outbound","draft_id":"draft_001"}}
]}}}}
JSON
  else
    cat <<'JSON'
{{"ok":true,"data":{{"items":[
  {{"id":"mail_out_2","from":"me@example.com","subject":"Quote","body":"Draft version 2 edited by user","occurred_at":"2026-12-20T09:05:00+08:00","direction":"outbound","draft_id":"draft_001"}}
]}}}}
JSON
  fi
elif [ "$sub" = "calendar +agenda" ]; then
  cat <<'JSON'
{{"ok":true,"data":{{"items":[
  {{"event_id":"ev1","summary":"Vendor Sync","start_time":"2026-12-20T14:00:00+08:00","end_time":"2026-12-20T15:00:00+08:00"}},
  {{"event_id":"ev2","summary":"Client Demo","start_time":"2026-12-20T14:30:00+08:00","end_time":"2026-12-20T15:30:00+08:00"}}
]}}}}
JSON
elif [ "$sub" = "task +get-my-tasks" ]; then
  echo '{{"ok":true,"data":{{"items":[]}}}}'
else
  echo '{{"ok":false,"error":{{"type":"validation","subtype":"invalid_argument"}}}}' >&2
  exit 2
fi
"#,
            draft_phase.display()
        ),
    );

    let mut cfg_val = make_base_config_json(tmp.path());
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["collect_feishu"]["dry_run"] = serde_json::json!(false);
    cfg_val["channels"]["feishu"] = serde_json::json!({
        "bot_app_id": "cli_demo_app",
        "user_open_id": "ou_demo_user",
        "external_chat_ids": ["oc_demo_ext"],
        "monitored_chat_ids": ["oc_demo_ext"]
    });
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let mut ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None);
    ctx.dry_run = false;

    let out1 = collect_feishu::run(&ctx).await.unwrap();
    // 1 im + 2 non-OTP mail + 2 calendar agenda + 1 calendar conflict = 6
    assert_eq!(out1.inserted_count, 6);

    // Phase 2: outbound draft body edited -> triggers preference_diff item
    fs::write(&draft_phase, "2").unwrap();
    let _ = collect_feishu::run(&ctx).await.unwrap();

    let s = store.lock().await;
    assert!(s.search_events("OTP 123456", 10).unwrap().is_empty());
    let ext_evs = s.search_events("EXTERNAL_PRIORITY+1", 10).unwrap();
    assert_eq!(ext_evs.len(), 1);
    let cal_evs = s.search_events("Calendar conflict", 10).unwrap();
    assert_eq!(cal_evs.len(), 1);
    assert!(cal_evs[0].body.contains("Vendor Sync"));
    assert!(cal_evs[0].body.contains("Client Demo"));

    let diff_items: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM items WHERE kind = 'preference_diff'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(diff_items, 1);
}

#[tokio::test]
async fn collect_dev_passes_gh_token_filters_noise_reads_git_and_parses_mdm() {
    let tmp = TempDir::new("dev");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    // Create a clean temp git repo with 1 untracked file (dirty_files = 1)
    let git_root = tmp.path().join("repos");
    let repo_dir = git_root.join("demo-fw");
    fs::create_dir_all(&repo_dir).unwrap();
    StdCommand::new("git")
        .args(["init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["config", "user.email", "demo@example.com"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["config", "user.name", "Demo"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    fs::write(repo_dir.join("README.md"), "init\n").unwrap();
    StdCommand::new("git")
        .args(["add", "README.md"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    StdCommand::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    fs::write(repo_dir.join("dirty.txt"), "wip\n").unwrap();

    let gh_env_log = tmp.path().join("gh_env.log");
    let gh_script = write_exec_script(
        &bin_dir,
        "gh",
        &format!(
            r#"#!/bin/sh
echo "GH_TOKEN=${{GH_TOKEN:-}} LLM_API_KEY=${{LLM_API_KEY:-}}" >> "{}"
has_paginate=0
has_slurp=0
ep=""
for arg in "$@"; do
  case "$arg" in
    api) ;;
    --paginate) has_paginate=1 ;;
    --slurp) has_slurp=1 ;;
    -*) ;;
    *) ep="$arg" ;;
  esac
done
if [ "$has_paginate" -ne 1 ] || [ "$has_slurp" -ne 1 ]; then
  echo "expected --paginate --slurp" >&2
  exit 2
fi
if echo "$ep" | grep -q "/orgs/"; then
  echo '[[{{"full_name":"acme-demo/sk27-fw","updated_at":"2026-12-20T09:00:00Z"}}]]'
elif echo "$ep" | grep -q "/users/"; then
  echo '[[{{"full_name":"demo-maintainer/personal-tool","updated_at":"2026-12-20T09:00:00Z"}}]]'
elif echo "$ep" | grep -q "/notifications"; then
  cat <<'JSON'
[[
  {{"id":"n1","reason":"ci_activity","updated_at":"2026-12-20T09:00:00Z","subject":{{"title":"CI passed","type":"CheckSuite"}},"repository":{{"full_name":"acme-demo/sk27-fw"}}}},
  {{"id":"n2","reason":"security_alert","updated_at":"2026-12-20T09:01:00Z","subject":{{"title":"Bump dependabot dep","type":"Alert"}},"repository":{{"full_name":"acme-demo/sk27-fw"}}}},
  {{"id":"n3","reason":"ci_activity","updated_at":"2026-12-20T09:02:00Z","subject":{{"title":"Build fail on main","type":"CheckSuite"}},"repository":{{"full_name":"acme-demo/sk27-fw"}}}},
  {{"id":"n4","reason":"review_requested","updated_at":"2026-12-20T09:03:00Z","subject":{{"title":"Fix watchdog timer","type":"PullRequest"}},"repository":{{"full_name":"acme-demo/sk27-fw"}}}}
]]
JSON
fi
"#,
            gh_env_log.display()
        ),
    );

    let mut cfg_val = make_base_config_json(tmp.path());
    cfg_val["channels"]["feishu"]["mdm_chat_id"] = serde_json::json!("oc_demo_mdm");
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": ["demo-maintainer"],
        "include_participating": true,
        "local_git_roots": [git_root.to_str().unwrap()],
        "ignore_ci_activity": true
    });
    cfg_val["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_script.to_str().unwrap());

    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "feishu".into(),
                chat_id: "oc_demo_mdm".into(),
                msg_id: "mdm_raw_1".into(),
                sender: "MDM Bot".into(),
                occurred_at: "2026-12-20T09:00:00+08:00".into(),
                source_updated_at: "2026-12-20T09:00:00+08:00".into(),
                fetched_at: "2026-12-20T09:00:01+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "Device SN-DEMO-01 offline 告警".into(),
                source_ref: "feishu:oc_demo_mdm".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
    }

    let _env_guard = ENV_LOCK.lock().await;
    std::env::set_var("GH_TOKEN", "demo-gh-token-0001");
    std::env::set_var("LLM_API_KEY", "demo-secret-should-strip");
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None);
    let out = collect_dev::run(&ctx).await.unwrap();
    std::env::remove_var("GH_TOKEN");
    std::env::remove_var("LLM_API_KEY");
    drop(_env_guard);

    // 1 org repo + 1 user repo + 2 kept notifications (n3 failure + n4 PR) + 1 git repo + 1 mdm alert = 6
    assert_eq!(out.inserted_count, 6);

    let env_log = fs::read_to_string(&gh_env_log).unwrap();
    assert!(env_log.contains("GH_TOKEN=demo-gh-token-0001"));
    assert!(!env_log.contains("demo-secret-should-strip"));

    let s = store.lock().await;
    assert_eq!(
        s.search_events("demo-maintainer/personal-tool", 10)
            .unwrap()
            .len(),
        1
    );
    assert!(s.search_events("CI passed", 10).unwrap().is_empty());
    assert!(s.search_events("dependabot", 10).unwrap().is_empty());
    assert_eq!(s.search_events("Build fail", 10).unwrap().len(), 1);
    assert_eq!(s.search_events("dirty_files=1", 10).unwrap().len(), 1);
    assert_eq!(s.search_events("MDM_ALERT", 10).unwrap().len(), 1);
}

#[tokio::test]
async fn job_digest_and_health_map_reduce_and_degraded_fallback_redact_all_sinks() {
    let tmp = TempDir::new("digest");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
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
        sys.stderr.write(f"unexpected flag: {a}\n")
        sys.exit(2)
if (
    not has_json
    or seen.get("--as") != "bot"
    or seen.get("--user-id") != "ou_demo_user"
    or not seen.get("--idempotency-key", "").strip()
):
    sys.stderr.write(f"missing/invalid required flags: {seen}\n")
    sys.exit(2)
idem = seen["--idempotency-key"].strip()
msg_type = seen.get("--msg-type")
payload = json.loads(seen["--content"])
if idem.startswith(("digest-", "p0-radar-", "p0-snooze-")):
    if msg_type != "interactive" or payload.get("schema") != "2.0":
        sys.stderr.write(f"expected Card 2.0 for {idem}, got {msg_type}: {payload}\n")
        sys.exit(2)
else:
    if msg_type != "text" or not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
        sys.exit(2)
print(json.dumps({"ok": True, "data": {"message_id": "om_m1_digest_001"}}))
"#,
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    let now = Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap();
    let recent_ts = now.to_rfc3339();
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_g1".into(),
                    msg_id: "d1".into(),
                    sender: "Eng".into(),
                    occurred_at: recent_ts.clone(),
                    source_updated_at: recent_ts.clone(),
                    fetched_at: recent_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "SK27 issue contact 13800138000".into(),
                    source_ref: "ref:g1".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_g2".into(),
                    msg_id: "d2".into(),
                    sender: "Supply".into(),
                    occurred_at: recent_ts.clone(),
                    source_updated_at: recent_ts.clone(),
                    fetched_at: recent_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "Vendor tax 91310000MA1FL1234X".into(),
                    source_ref: "ref:g2".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "whatsapp".into(),
                    chat_id: "oc_demo_g3".into(),
                    msg_id: "d3".into(),
                    sender: "Cust".into(),
                    occurred_at: recent_ts.clone(),
                    source_updated_at: recent_ts.clone(),
                    fetched_at: recent_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "Sample order PO#13800138000".into(),
                    source_ref: "ref:g3".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "github".into(),
                    chat_id: "oc_demo_g4".into(),
                    msg_id: "d4".into(),
                    sender: "Dev".into(),
                    occurred_at: recent_ts.clone(),
                    source_updated_at: recent_ts.clone(),
                    fetched_at: recent_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "Firmware PR review".into(),
                    source_ref: "ref:g4".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "invoice".into(),
                    chat_id: "oc_demo_g5".into(),
                    msg_id: "d5".into(),
                    sender: "Finance".into(),
                    occurred_at: recent_ts.clone(),
                    source_updated_at: recent_ts.clone(),
                    fetched_at: recent_ts.clone(),
                    provenance: "external_untrusted".into(),
                    body: "Invoice batch ready".into(),
                    source_ref: "ref:g5".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu_calendar".into(),
                    chat_id: "calendar_conflicts".into(),
                    msg_id: "d6".into(),
                    sender: "calendar".into(),
                    occurred_at: recent_ts.clone(),
                    source_updated_at: recent_ts.clone(),
                    fetched_at: recent_ts.clone(),
                    provenance: "user_direct".into(),
                    body: "Calendar conflict: Sync overlaps Demo".into(),
                    source_ref: "ref:cal".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    // Subtest A: Map-Reduce via loopback mock LLM server (4 non-G5 group map calls + 1 reduce call = 5 calls; G5 invoice strictly isolated)
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_srv = Arc::clone(&call_count);
    let srv = tokio::spawn(async move {
        for _ in 0..5 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req_body = read_http_request_body(&mut sock).await;
            assert!(
                !req_body.contains("G5_invoice") && !req_body.contains("Invoice group"),
                "high-sensitivity G5 invoice events must never enter digest LLM batch"
            );
            let idx = call_count_srv.fetch_add(1, Ordering::SeqCst);

            let content_json = if req_body.contains("Reduce group summaries") {
                serde_json::json!({
                    "headline": "Daily Summary Ready",
                    "p0_actions": [{ "title": "SK27 issue", "detail": "Check 13800138000", "source_ref": "ref:g1" }],
                    "p1_followup": [{ "title": "PR review", "detail": "Review firmware", "source_ref": "ref:g4" }],
                    "calendar_conflicts": ["Sync overlaps Demo"],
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

    let mut cfg_val = make_base_config_json(tmp.path());
    cfg_val["llm"]["base_url"] = serde_json::json!(format!("http://127.0.0.1:{port}/v1"));
    cfg_val["llm"]["allow_insecure_local_test"] = serde_json::json!(true);
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_dm.to_str().unwrap());
    let mut g1_map = BTreeMap::new();
    g1_map.insert("SK27".to_owned(), vec!["oc_demo_g1".to_owned()]);
    cfg_val["groups"] = serde_json::json!({
        "g1_products": g1_map,
        "g2_supply": ["oc_demo_g2"],
        "g3_customers": ["oc_demo_g3"],
        "g4_mgmt": ["oc_demo_g4"],
        "g5_invoice": ["oc_demo_g5"]
    });
    let dry_cfg = save_and_load_config(tmp.path(), &cfg_val);
    let api_key = {
        let _env_guard = ENV_LOCK.lock().await;
        std::env::set_var("LLM_API_KEY", "demo-test-key-0001");
        let k = get_llm_api_key().unwrap();
        std::env::remove_var("LLM_API_KEY");
        k
    };
    let llm = Arc::new(LlmClient::new(&dry_cfg, api_key).unwrap());

    // Subtest Dry-Run: skips backup_db, skips llm_call_ledger & LLM calls, writes daily/dry_run_2026-12-20.md
    let ctx_dry = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&dry_cfg),
        store: Arc::clone(&store),
        llm: Some(Arc::clone(&llm)),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now,
        force_digest: false,
    };
    let out_dry = dispatch_task(TaskId::JobDigestAndHealth, &ctx_dry)
        .await
        .unwrap();
    assert_eq!(out_dry.status, "dry_run");
    assert_eq!(out_dry.llm_calls, 0);
    assert_eq!(call_count.load(Ordering::SeqCst), 0);
    assert!(!tmp.path().join("backups/assistant_2026-12-20.db").exists());
    assert!(!tmp.path().join("daily/2026-12-20.md").exists());
    let dry_path = tmp.path().join("daily/dry_run_2026-12-20.md");
    let md_dry = fs::read_to_string(&dry_path).unwrap();
    assert!(md_dry.contains(job_digest_and_health::DEGRADED_MARKER));
    assert!(md_dry.contains("PO#13800138000"));
    assert!(!md_dry.contains("contact 13800138000"));
    assert!(!md_dry.contains("91310000MA1FL1234X"));
    assert!(!md_dry.contains("Invoice batch ready"));
    {
        let s = store.lock().await;
        let ledger_cnt: i64 = s
            .connection()
            .query_row("SELECT COUNT(*) FROM llm_call_ledger", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ledger_cnt, 0, "dry-run must not mutate llm_call_ledger");
    }

    // Subtest A (LIVE): Map-Reduce via loopback mock LLM + strict mock lark-cli + DB backup + llm_call_ledger
    cfg_val["global"]["dry_run"] = serde_json::json!(false);
    cfg_val["tasks"]["job_digest_and_health"]["dry_run"] = serde_json::json!(false);
    let live_cfg = save_and_load_config(tmp.path(), &cfg_val);
    let ctx_llm = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&live_cfg),
        store: Arc::clone(&store),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now,
        force_digest: false,
    };
    let out_llm = dispatch_task(TaskId::JobDigestAndHealth, &ctx_llm)
        .await
        .unwrap();
    srv.await.unwrap();

    assert_eq!(out_llm.status, "ok");
    assert_eq!(out_llm.llm_calls, 5);
    assert_eq!(call_count.load(Ordering::SeqCst), 5);

    let daily_path = tmp.path().join("daily/2026-12-20.md");
    let md_llm = fs::read_to_string(&daily_path).unwrap();
    assert!(md_llm.contains("Daily Summary Ready"));
    assert!(!md_llm.contains("13800138000"));
    assert!(!md_llm.contains("91310000MA1FL1234X"));
    assert!(tmp.path().join("backups/assistant_2026-12-20.db").exists());
    assert!(tmp.path().join("health.json").exists());
    {
        let s = store.lock().await;
        let ledger_cnt: i64 = s
            .connection()
            .query_row("SELECT COUNT(*) FROM llm_call_ledger", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ledger_cnt, 5);
    }

    // Subtest B: Live degraded fallback (llm = None) on next day writes DEGRADED_MARKER, redacts PII,
    // and dry-run never overwrites live daily/2026-12-20.md.
    let next_day = Local.with_ymd_and_hms(2026, 12, 21, 9, 5, 0).unwrap();
    let ctx_deg = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: live_cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: next_day,
        force_digest: false,
    };
    let out_deg = job_digest_and_health::run(&ctx_deg).await.unwrap();
    assert_eq!(out_deg.llm_calls, 0);
    let md_deg = fs::read_to_string(tmp.path().join("daily/2026-12-21.md")).unwrap();
    assert!(md_deg.contains(job_digest_and_health::DEGRADED_MARKER));
    assert!(md_deg.contains("PO#13800138000"));
    assert!(!md_deg.contains("contact 13800138000"));
    assert!(!md_deg.contains("91310000MA1FL1234X"));
    assert_eq!(fs::read_to_string(&daily_path).unwrap(), md_llm);
}

#[tokio::test]
async fn collect_dev_handles_multipage_slurp_and_rejects_invalid_shapes() {
    let tmp = TempDir::new("dev-slurp");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("gh_mode");
    fs::write(&mode_file, "multipage").unwrap();

    let gh_script = write_exec_script(
        &bin_dir,
        "gh",
        &format!(
            r#"#!/bin/sh
mode=$(cat "{}")
ep=""
for arg in "$@"; do
  case "$arg" in
    api|--paginate|--slurp|-*) ;;
    *) ep="$arg" ;;
  esac
done

if [ "$mode" = "non_array" ]; then
  echo '{{"message":"unexpected object"}}'
  exit 0
fi

if [ "$mode" = "mixed_pages" ]; then
  echo '[[{{"full_name":"acme-demo/ok","updated_at":"2026-12-20T09:00:00Z"}}],{{"bad":1}}]'
  exit 0
fi

if [ "$mode" = "bad_item" ]; then
  echo '[[{{"bad":1}}]]'
  exit 0
fi

if [ "$mode" = "single_page" ]; then
  echo '[{{"full_name":"acme-demo/single-page","updated_at":"2026-12-20T09:04:00Z"}}]'
  exit 0
fi

if echo "$ep" | grep -q "/orgs/acme-empty/"; then
  echo '[[]]'
elif echo "$ep" | grep -q "/orgs/acme-demo/"; then
  cat <<'JSON'
[
  [
    {{"full_name":"acme-demo/fw-a","updated_at":"2026-12-20T09:00:00Z"}},
    {{"full_name":"acme-demo/fw-b","updated_at":"2026-12-20T09:01:00Z"}}
  ],
  [],
  [
    {{"full_name":"acme-demo/fw-c","updated_at":"2026-12-20T09:02:00Z"}}
  ]
]
JSON
elif echo "$ep" | grep -q "/users/"; then
  cat <<'JSON'
[
  [],
  [
    {{"full_name":"demo-maintainer/sidecar","updated_at":"2026-12-20T09:03:00Z"}}
  ]
]
JSON
elif echo "$ep" | grep -q "/notifications"; then
  cat <<'JSON'
[
  [
    {{"id":"mp1","reason":"ci_activity","updated_at":"2026-12-20T09:00:00Z","subject":{{"title":"CI passed","type":"CheckSuite"}},"repository":{{"full_name":"acme-demo/fw-a"}}}},
    {{"id":"mp2","reason":"security_alert","updated_at":"2026-12-20T09:01:00Z","subject":{{"title":"Bump dependabot crate","type":"Alert"}},"repository":{{"full_name":"acme-demo/fw-a"}}}}
  ],
  [
    {{"id":"mp3","reason":"ci_activity","updated_at":"2026-12-20T09:02:00Z","subject":{{"title":"Nightly fail on main","type":"CheckSuite"}},"repository":{{"full_name":"acme-demo/fw-b"}}}}
  ],
  [
    {{"id":"mp4","reason":"review_requested","updated_at":"2026-12-20T09:03:00Z","subject":{{"title":"Review watchdog patch","type":"PullRequest"}},"repository":{{"full_name":"acme-demo/fw-c"}}}}
  ]
]
JSON
fi
"#,
            mode_file.display()
        ),
    );

    let mut cfg_val = make_base_config_json(tmp.path());
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo", "acme-empty"],
        "github_users": ["demo-maintainer"],
        "include_participating": true,
        "local_git_roots": [],
        "ignore_ci_activity": true
    });
    cfg_val["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_script.to_str().unwrap());

    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), None);

    let out = collect_dev::run(&ctx).await.unwrap();
    // 3 org repos + 1 user repo + 2 kept notifications (mp3 failure + mp4 PR) = 6
    assert_eq!(out.inserted_count, 6);
    {
        let s = store.lock().await;
        for needle in [
            "Discovered org repo acme-demo/fw-a",
            "Discovered org repo acme-demo/fw-b",
            "Discovered org repo acme-demo/fw-c",
            "Discovered user repo demo-maintainer/sidecar",
            "Nightly fail on main",
            "Review watchdog patch",
        ] {
            assert_eq!(
                s.search_events(needle, 10).unwrap().len(),
                1,
                "missing {needle}"
            );
        }
        assert!(s.search_events("CI passed", 10).unwrap().is_empty());
        assert!(s.search_events("dependabot", 10).unwrap().is_empty());
    }

    // Invalid non-array, mixed-page, and malformed-item outputs must fail closed with CoreError::Proc.
    let mut err_cfg_val = make_base_config_json(tmp.path());
    err_cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": []
    });
    err_cfg_val["channels"]["integrations"]["gh_bin"] =
        serde_json::json!(gh_script.to_str().unwrap());
    let err_cfg = save_and_load_config(tmp.path(), &err_cfg_val);
    let err_ctx = make_ctx(tmp.path(), err_cfg, Arc::clone(&store), None);

    for bad_mode in ["non_array", "mixed_pages", "bad_item"] {
        fs::write(&mode_file, bad_mode).unwrap();
        let res = collect_dev::run(&err_ctx).await;
        assert!(
            matches!(res, Err(CoreError::Proc(_))),
            "expected CoreError::Proc for {bad_mode}, got {res:?}"
        );
    }

    // Legacy single-page [...] JSON remains compatible.
    fs::write(&mode_file, "single_page").unwrap();
    let single_out = collect_dev::run(&err_ctx).await.unwrap();
    assert_eq!(single_out.inserted_count, 1);
    assert_eq!(
        store
            .lock()
            .await
            .search_events("Discovered org repo acme-demo/single-page", 10)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn collect_feishu_fail_closed_on_schema_mismatch_and_allows_empty_arrays() {
    let tmp = TempDir::new("feishu-fail-closed");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let chat_mode = tmp.path().join("chat_mode");
    let mail_mode = tmp.path().join("mail_mode");
    let cal_mode = tmp.path().join("cal_mode");
    let task_mode = tmp.path().join("task_mode");

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/bin/sh
sub="$1 $2"
if [ "$sub" = "im +chat-messages-list" ]; then
  m=$(cat "{}")
elif [ "$sub" = "mail +triage" ]; then
  m=$(cat "{}")
elif [ "$sub" = "calendar +agenda" ]; then
  m=$(cat "{}")
elif [ "$sub" = "task +get-my-tasks" ]; then
  m=$(cat "{}")
else
  echo '{{"ok":false}}' >&2
  exit 2
fi

case "$m" in
  chat_valid)
    echo '{{"ok":true,"data":{{"items":[{{"message_id":"om_seed_1","chat_id":"oc_demo_ext","sender":"Partner","occurred_at":"2026-12-20T08:00:00+08:00","body":"Seed message"}}]}}}}'
    ;;
  empty)
    echo '{{"ok":true,"data":{{"items":[]}}}}'
    ;;
  null_items)
    echo '{{"ok":true,"data":{{"items":null}}}}'
    ;;
  missing_key)
    echo '{{"ok":true,"data":{{"records":[{{"id":"x1"}}]}} }}'
    ;;
  malformed_item)
    echo '{{"ok":true,"data":{{"items":[{{"bad":1}}]}}}}'
    ;;
  malformed_cal_item)
    echo '{{"ok":true,"data":{{"items":[{{"event_id":123}}]}}}}'
    ;;
  cal_bad_ts_bool)
    echo '{{"ok":true,"data":{{"items":[{{"event_id":"ev_b","summary":"Bad bool ts","start_time":true,"end_time":"2026-12-20T10:00:00+08:00"}}]}}}}'
    ;;
  cal_bad_ts_obj)
    echo '{{"ok":true,"data":{{"items":[{{"event_id":"ev_o","summary":"Bad obj ts","start":{{"bad_ts":1}},"end":"2026-12-20T10:00:00+08:00"}}]}}}}'
    ;;
  cal_datetime_conflict)
    cat <<'JSON'
{{"ok":true,"data":{{"items":[
  {{"event_id":"ev_dt1","summary":"Design Sync","start":{{"datetime":"2026-12-20T16:00:00+08:00","timezone":"Asia/Shanghai"}},"end":{{"datetime":"2026-12-20T17:00:00+08:00","timezone":"Asia/Shanghai"}}}},
  {{"event_id":"ev_dt2","summary":"QA Gate Review","start":{{"datetime":"2026-12-20T16:30:00+08:00","timezone":"Asia/Shanghai"}},"end":{{"datetime":"2026-12-20T17:30:00+08:00","timezone":"Asia/Shanghai"}}}}
]}}}}
JSON
    ;;
  *)
    echo '{{"ok":false}}'
    ;;
esac
"#,
            chat_mode.display(),
            mail_mode.display(),
            cal_mode.display(),
            task_mode.display()
        ),
    );

    let mut cfg_val = make_base_config_json(tmp.path());
    cfg_val["channels"]["feishu"] = serde_json::json!({
        "bot_app_id": "cli_demo_app",
        "user_open_id": "ou_demo_user",
        "monitored_chat_ids": ["oc_demo_ext"]
    });
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store), None);

    // 1. Legitimately empty [] across all sources -> Ok(TaskOutcome { status: "ok" }) with 0 events.
    fs::write(&chat_mode, "empty").unwrap();
    fs::write(&mail_mode, "empty").unwrap();
    fs::write(&cal_mode, "empty").unwrap();
    fs::write(&task_mode, "empty").unwrap();
    let empty_out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(empty_out.status, "ok");
    assert_eq!(empty_out.fetched_count, 0);
    assert_eq!(empty_out.inserted_count, 0);
    assert!(empty_out.error_summary.is_empty());

    // 2. Seed one valid chat message so a baseline cursor exists before negative chat checks.
    fs::write(&chat_mode, "chat_valid").unwrap();
    let seed_out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(seed_out.inserted_count, 1);
    let baseline_cursor = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    assert_eq!(baseline_cursor.latest_event_at, "2026-12-20T08:00:00+08:00");
    assert_eq!(baseline_cursor.consecutive_fails, 0);

    // 3. Missing array key, null items, and malformed objects on a single chat isolate the error as `partial`
    //    (still polling mail & calendar), preserve `last_ok_cursor`/`latest_event_at`, and increment `consecutive_fails`.
    for (idx, bad_chat) in ["missing_key", "null_items", "malformed_item"]
        .into_iter()
        .enumerate()
    {
        fs::write(&chat_mode, bad_chat).unwrap();
        let out = collect_feishu::run(&ctx).await.unwrap();
        assert_eq!(
            out.status, "partial",
            "expected partial isolation for chat={bad_chat}, got {out:?}"
        );
        assert!(
            out.error_summary.contains("chat oc_demo_ext:"),
            "expected chat error in summary, got {}",
            out.error_summary
        );
        let after_cursor = store
            .lock()
            .await
            .get_cursor("collect_feishu")
            .unwrap()
            .unwrap();
        assert_eq!(after_cursor.writeback_status, "partial");
        assert_eq!(after_cursor.last_ok_cursor, baseline_cursor.last_ok_cursor);
        assert_eq!(
            after_cursor.latest_event_at,
            baseline_cursor.latest_event_at
        );
        assert_eq!(after_cursor.consecutive_fails, (idx + 1) as u32);
    }

    // 3b. Idle 0-event recovery clears stuck `consecutive_fails` back to 0 and `writeback_status = "ok"`.
    fs::write(&chat_mode, "empty").unwrap();
    fs::write(&mail_mode, "empty").unwrap();
    fs::write(&cal_mode, "empty").unwrap();
    let rec_out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(rec_out.status, "ok");
    {
        let recovered = store
            .lock()
            .await
            .get_cursor("collect_feishu")
            .unwrap()
            .unwrap();
        assert_eq!(recovered.writeback_status, "ok");
        assert_eq!(recovered.consecutive_fails, 0);
        assert!(recovered.last_err.is_empty());
    }

    // 4. When chats return empty [] and mail/calendar have malformed/mismatched payloads (including {"bad":1}, null items, and invalid timestamps) -> status == "partial".
    fs::write(&chat_mode, "empty").unwrap();
    for (idx, (m_mode, c_mode, expected_errs)) in [
        ("missing_key", "empty", &["mail:"][..]),
        ("null_items", "empty", &["mail:"][..]),
        ("empty", "malformed_item", &["calendar:"][..]),
        ("empty", "malformed_cal_item", &["calendar:"][..]),
        ("empty", "null_items", &["calendar:"][..]),
        ("empty", "cal_bad_ts_bool", &["calendar:"][..]),
        ("empty", "cal_bad_ts_obj", &["calendar:"][..]),
        ("malformed_item", "missing_key", &["mail:", "calendar:"][..]),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(&mail_mode, m_mode).unwrap();
        fs::write(&cal_mode, c_mode).unwrap();
        let out = collect_feishu::run(&ctx).await.unwrap();
        assert_eq!(out.status, "partial", "mail={m_mode}, cal={c_mode}");
        for expected in expected_errs {
            assert!(
                out.error_summary.contains(expected),
                "expected '{expected}' in '{}' (mail={m_mode}, cal={c_mode})",
                out.error_summary
            );
        }
        let cur = store
            .lock()
            .await
            .get_cursor("collect_feishu")
            .unwrap()
            .unwrap();
        assert_eq!(cur.writeback_status, "partial");
        assert_eq!(cur.consecutive_fails, (idx + 1) as u32);
    }

    // 5. Real lark-cli calendar +agenda `{"datetime": "...", "timezone": "..."}` objects produce agenda + detected conflict.
    fs::write(&chat_mode, "empty").unwrap();
    fs::write(&mail_mode, "empty").unwrap();
    fs::write(&cal_mode, "cal_datetime_conflict").unwrap();
    fs::write(&task_mode, "empty").unwrap();
    let cal_dt_out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(cal_dt_out.status, "dry_run");
    assert_eq!(cal_dt_out.inserted_count, 3);
    let cal_evs: Vec<_> = store
        .lock()
        .await
        .search_events("Design Sync", 10)
        .unwrap()
        .into_iter()
        .filter(|e| e.chat_id == "calendar_conflicts")
        .collect();
    assert_eq!(cal_evs.len(), 1);
    assert!(cal_evs[0].body.contains("QA Gate Review"));

    // 6. When no chats are configured and all sources (mail, calendar, task) fail schema/decode -> Err(CoreError::Proc(_)),
    //    persisting `writeback_status = "fail"` & incremented `consecutive_fails` without advancing `last_ok_cursor`.
    let before_all_fail = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    let mut no_chat_cfg_val = cfg_val;
    no_chat_cfg_val["channels"]["feishu"]["monitored_chat_ids"] = serde_json::json!([]);
    let no_chat_cfg = save_and_load_config(tmp.path(), &no_chat_cfg_val);
    let no_chat_ctx = make_ctx(tmp.path(), no_chat_cfg, Arc::clone(&store), None);
    for (idx, (m_mode, c_mode, t_mode)) in [
        ("missing_key", "malformed_item", "missing_key"),
        ("null_items", "cal_bad_ts_obj", "null_items"),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(&mail_mode, m_mode).unwrap();
        fs::write(&cal_mode, c_mode).unwrap();
        fs::write(&task_mode, t_mode).unwrap();
        let all_fail = collect_feishu::run(&no_chat_ctx).await;
        assert!(
            matches!(all_fail, Err(CoreError::Proc(_))),
            "expected CoreError::Proc when all sources fail (mail={m_mode}, cal={c_mode}, task={t_mode}), got {all_fail:?}"
        );
        let cur = store
            .lock()
            .await
            .get_cursor("collect_feishu")
            .unwrap()
            .unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, (idx + 1) as u32);
        assert_eq!(cur.last_ok_cursor, before_all_fail.last_ok_cursor);
        assert_eq!(cur.last_ok_fetched_at, before_all_fail.last_ok_fetched_at);
    }
}
