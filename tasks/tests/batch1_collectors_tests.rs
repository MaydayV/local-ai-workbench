#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::Store;
use workbench_core::CoreError;
use workbench_tasks::{collect_feishu, collect_wechat, TaskContext};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wb-b1-collectors-{label}-{}-{nanos}-{seq}",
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

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
    path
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

fn make_feishu_config(lark_bin: &Path, chats: &[&str]) -> serde_json::Value {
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
            "collect_feishu": { "enabled": true, "interval_sec": 900, "timeout_sec": 60, "dry_run": false }
        },
        "channels": {
            "wechat": {},
            "whatsapp": {},
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_001",
                "internal_mail_domains": ["acme.example"],
                "external_chat_ids": [],
                "monitored_chat_ids": chats
            },
            "dev": {},
            "invoice": {},
            "voice": {},
            "integrations": {
                "lark_cli_bin": lark_bin.to_str().unwrap()
            }
        },
        "groups": {}
    })
}

fn make_wechat_config(port: u16, wave1: &[&str]) -> serde_json::Value {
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
            "collect_wechat": { "enabled": true, "interval_sec": 300, "timeout_sec": 60, "dry_run": false }
        },
        "channels": {
            "wechat": {
                "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
                "wave1_chat_ids": wave1,
                "wave2_chat_ids": [],
                "wave3_chat_ids": [],
                "excluded_chat_ids": [],
                "excluded_names": [],
                "whitelist_dm_ids": [],
                "excluded_tags": []
            },
            "whatsapp": {},
            "feishu": {},
            "dev": {},
            "invoice": {},
            "voice": {},
            "integrations": {}
        },
        "groups": {}
    })
}

#[tokio::test]
async fn feishu_incremental_pagination_continues_via_page_token_and_fails_closed_on_truncation() {
    let tmp = TempDir::new("feishu-trunc");
    let home = tmp.path();
    let bin_dir = home.join("bin");
    let phase_file = home.join("phase");
    let calls_log = home.join("im_calls.jsonl");

    let lark_bin = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys
from datetime import datetime

args = sys.argv[1:]
phase = open({phase:?}).read().strip()

if len(args) < 2:
    sys.stderr.write(f"missing subcommand: {{args}}\n")
    sys.exit(2)

cmd = (args[0], args[1])
rest = args[2:]

def parse_flags(tokens, value_flags, bool_flags):
    parsed = {{}}
    flags = set()
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in bool_flags:
            if tok in flags:
                sys.exit(2)
            flags.add(tok)
            i += 1
        elif tok in value_flags:
            if tok in parsed or i + 1 >= len(tokens):
                sys.exit(2)
            parsed[tok] = tokens[i + 1]
            i += 2
        else:
            sys.stderr.write(f"unexpected flag: {{tok}}\n")
            sys.exit(2)
    return parsed, flags

if cmd == ("im", "+chat-messages-list"):
    kv, fl = parse_flags(
        rest,
        {{"--as", "--chat-id", "--order", "--page-limit", "--start", "--page-token"}},
        {{"--no-reactions", "--page-all", "--json"}},
    )
    expected_order = "asc" if "--start" in kv else "desc"
    expected_limit = "5" if "--start" in kv else "1"
    if (
        kv.get("--as") != "user"
        or kv.get("--chat-id") != "oc_demo_001"
        or kv.get("--order") != expected_order
        or kv.get("--page-limit") != expected_limit
        or fl != {{"--no-reactions", "--page-all", "--json"}}
    ):
        sys.stderr.write(f"invalid im flags: kv={{kv}} fl={{fl}}\n")
        sys.exit(2)
    if "--start" in kv:
        datetime.fromisoformat(kv["--start"].replace("Z", "+00:00"))

    with open({log:?}, "a") as fh:
        fh.write(json.dumps({{"phase": phase, "order": kv["--order"], "start": kv.get("--start"), "page_token": kv.get("--page-token")}}) + "\n")

    pt = kv.get("--page-token")
    if phase == "bootstrap":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "has_more": True,
                "page_token": "pt_older_ignored",
                "items": [{{
                    "message_id": "om_boot_1",
                    "chat_id": "oc_demo_001",
                    "sender": {{"name": "Alice Demo"}},
                    "create_time": "2026-12-20T09:00:00+08:00",
                    "content": "Initial bootstrap message"
                }}]
            }}
        }}))
    elif phase == "inc_two_batches":
        if pt is None:
            print(json.dumps({{
                "ok": True,
                "data": {{
                    "has_more": True,
                    "page_token": "pt_batch_2",
                    "items": [{{
                        "message_id": "om_inc_1",
                        "chat_id": "oc_demo_001",
                        "sender": {{"name": "Alice Demo"}},
                        "create_time": "2026-12-20T09:05:00+08:00",
                        "content": "Incremental batch 1"
                    }}]
                }}
            }}))
        elif pt == "pt_batch_2":
            print(json.dumps({{
                "ok": True,
                "data": {{
                    "has_more": False,
                    "items": [{{
                        "message_id": "om_inc_2",
                        "chat_id": "oc_demo_001",
                        "sender": {{"name": "Bob Demo"}},
                        "create_time": "2026-12-20T09:10:00+08:00",
                        "content": "Incremental batch 2"
                    }}]
                }}
            }}))
        else:
            sys.exit(2)
    elif phase == "inc_missing_token":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "has_more": True,
                "items": [{{
                    "message_id": "om_trunc_no_tok",
                    "chat_id": "oc_demo_001",
                    "sender": {{"name": "Alice Demo"}},
                    "create_time": "2026-12-20T09:20:00+08:00",
                    "content": "Truncated without page_token"
                }}]
            }}
        }}))
    elif phase == "inc_hit_cap":
        idx = 1 if pt is None else int(pt.split("_")[-1])
        print(json.dumps({{
            "ok": True,
            "data": {{
                "has_more": True,
                "page_token": f"pt_{{idx + 1}}",
                "items": [{{
                    "message_id": f"om_cap_{{idx}}",
                    "chat_id": "oc_demo_001",
                    "sender": {{"name": "Alice Demo"}},
                    "create_time": f"2026-12-20T09:{{20 + idx:02d}}:00+08:00",
                    "content": f"Cap batch {{idx}}"
                }}]
            }}
        }}))
    elif phase == "inc_repeat_token":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "has_more": True,
                "page_token": "pt_stuck",
                "items": [{{
                    "message_id": "om_repeat_1",
                    "chat_id": "oc_demo_001",
                    "sender": {{"name": "Alice Demo"}},
                    "create_time": "2026-12-20T09:40:00+08:00",
                    "content": "Repeating page token"
                }}]
            }}
        }}))
    else:
        sys.exit(2)
elif cmd == ("mail", "+triage"):
    kv, fl = parse_flags(rest, {{"--as", "--folder", "--max"}}, {{"--json"}})
    if kv.get("--as") != "user" or kv.get("--folder") != "INBOX" or kv.get("--max") != "50" or fl != {{"--json"}}:
        sys.exit(2)
    print(json.dumps({{"count": 0, "messages": []}}))
elif cmd == ("calendar", "+agenda"):
    kv, fl = parse_flags(rest, {{"--as"}}, {{"--json"}})
    if kv.get("--as") != "user" or fl != {{"--json"}}:
        sys.exit(2)
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
elif cmd == ("task", "+get-my-tasks"):
    kv, fl = parse_flags(rest, {{"--as"}}, {{"--json"}})
    if kv.get("--as") != "user" or fl != {{"--json"}}:
        sys.exit(2)
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
else:
    sys.stderr.write(f"unexpected lark-cli command: {{args}}\n")
    sys.exit(2)
"#,
            phase = phase_file.to_str().unwrap(),
            log = calls_log.to_str().unwrap(),
        ),
    );

    let cfg = save_and_load_config(home, &make_feishu_config(&lark_bin, &["oc_demo_001"]));
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let make_ctx = || TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap(),
        force_digest: false,
    };

    // 1. Initial bootstrap (`order=desc`, `has_more=true`) succeeds as bounded recent history.
    fs::write(&phase_file, "bootstrap").unwrap();
    let out_boot = collect_feishu::run(&make_ctx()).await.unwrap();
    assert_eq!(out_boot.status, "ok");
    let cur_boot = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    let meta_boot: serde_json::Value = serde_json::from_str(&cur_boot.meta_json).unwrap();
    assert_eq!(
        meta_boot.pointer("/chat_cursors/oc_demo_001"),
        Some(&serde_json::json!("2026-12-20T09:00:00+08:00"))
    );

    // 2. Incremental pull continues via `--page-token` until `has_more=false`, then advances cursor.
    fs::write(&phase_file, "inc_two_batches").unwrap();
    let out_inc = collect_feishu::run(&make_ctx()).await.unwrap();
    assert_eq!(out_inc.status, "ok");
    assert_eq!(out_inc.inserted_count, 2);
    let cur_inc = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    let ok_cursor_before_trunc = cur_inc.last_ok_cursor.clone();
    let meta_inc: serde_json::Value = serde_json::from_str(&cur_inc.meta_json).unwrap();
    assert_eq!(
        meta_inc.pointer("/chat_cursors/oc_demo_001"),
        Some(&serde_json::json!("2026-12-20T09:10:00+08:00"))
    );

    // 3. Incremental pull with `has_more=true` and missing `page_token` MUST fail closed:
    //    partial status, `last_ok_cursor` unchanged, `chat_cursors["oc_demo_001"]` NOT advanced!
    fs::write(&phase_file, "inc_missing_token").unwrap();
    let out_missing = collect_feishu::run(&make_ctx()).await.unwrap();
    assert_eq!(out_missing.status, "partial");
    assert!(
        out_missing.error_summary.contains("has_more=true"),
        "expected truncation error, got: {}",
        out_missing.error_summary
    );
    let cur_missing = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    assert_eq!(cur_missing.writeback_status, "partial");
    assert_eq!(cur_missing.consecutive_fails, 1);
    assert_eq!(cur_missing.last_ok_cursor, ok_cursor_before_trunc);
    let meta_missing: serde_json::Value = serde_json::from_str(&cur_missing.meta_json).unwrap();
    assert_eq!(
        meta_missing.pointer("/chat_cursors/oc_demo_001"),
        Some(&serde_json::json!("2026-12-20T09:10:00+08:00")),
        "truncated incremental pull must NOT advance chat_cursors"
    );

    // 4. Incremental pull hitting 10-batch (50-page) cap with `has_more=true` MUST fail closed.
    fs::write(&phase_file, "inc_hit_cap").unwrap();
    let out_cap = collect_feishu::run(&make_ctx()).await.unwrap();
    assert_eq!(out_cap.status, "partial");
    assert!(
        out_cap
            .error_summary
            .contains("truncated at page limit (has_more=true, fail-closed)"),
        "expected page limit truncation error, got: {}",
        out_cap.error_summary
    );
    let cur_cap = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    assert_eq!(cur_cap.writeback_status, "partial");
    assert_eq!(cur_cap.consecutive_fails, 2);
    assert_eq!(cur_cap.last_ok_cursor, ok_cursor_before_trunc);
    let meta_cap: serde_json::Value = serde_json::from_str(&cur_cap.meta_json).unwrap();
    assert_eq!(
        meta_cap.pointer("/chat_cursors/oc_demo_001"),
        Some(&serde_json::json!("2026-12-20T09:10:00+08:00")),
        "page-cap truncated incremental pull must NOT advance chat_cursors"
    );

    // Verify bounded at exactly 10 batches during `inc_hit_cap`.
    let log_lines: Vec<serde_json::Value> = fs::read_to_string(&calls_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let cap_calls = log_lines
        .iter()
        .filter(|v| v.get("phase").and_then(|x| x.as_str()) == Some("inc_hit_cap"))
        .count();
    assert_eq!(cap_calls, 10, "expected exactly 10 batches (50 pages)");

    // 5. Repeating `page_token` MUST fail closed immediately after 2 calls without advancing cursor.
    fs::write(&phase_file, "inc_repeat_token").unwrap();
    let out_rep = collect_feishu::run(&make_ctx()).await.unwrap();
    assert_eq!(out_rep.status, "partial");
    assert!(
        out_rep.error_summary.contains("repeating page_token"),
        "expected repeating page_token error, got: {}",
        out_rep.error_summary
    );
    let cur_rep = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    let meta_rep: serde_json::Value = serde_json::from_str(&cur_rep.meta_json).unwrap();
    assert_eq!(
        meta_rep.pointer("/chat_cursors/oc_demo_001"),
        Some(&serde_json::json!("2026-12-20T09:10:00+08:00"))
    );
    let log_lines_after: Vec<serde_json::Value> = fs::read_to_string(&calls_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let repeat_calls = log_lines_after
        .iter()
        .filter(|v| v.get("phase").and_then(|x| x.as_str()) == Some("inc_repeat_token"))
        .count();
    assert_eq!(repeat_calls, 2);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WechatTruncMode {
    HealthyBaseline,
    Chat2MessagePageCap,
    Chat2MissingNextCursor,
    ConversationsPageCap,
    ConversationsMissingNextCursor,
}

struct StrictWechatMockState {
    mode: WechatTruncMode,
    conv_calls: usize,
    msg_calls_chat1: usize,
    msg_calls_chat2: usize,
}

async fn read_http_req(sock: &mut tokio::net::TcpStream) -> (String, String) {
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
        (
            String::from_utf8_lossy(&raw[..hend]).to_string(),
            String::from_utf8_lossy(&raw[hend..end]).to_string(),
        )
    } else {
        (String::new(), String::new())
    }
}

fn validate_keys(args: &serde_json::Value, allowed: &[&str]) -> Result<(), String> {
    let Some(obj) = args.as_object() else {
        return Err("arguments must be JSON object".into());
    };
    let set: HashSet<&str> = allowed.iter().copied().collect();
    for k in obj.keys() {
        if !set.contains(k.as_str()) {
            return Err(format!("unexpected key '{k}'"));
        }
    }
    Ok(())
}

async fn spawn_strict_wechat_trunc_server(
    state: Arc<Mutex<StrictWechatMockState>>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let st_ref = Arc::clone(&state);
            tokio::spawn(async move {
                let (headers, body) = read_http_req(&mut sock).await;
                if body.is_empty() {
                    return;
                }
                let lower = headers.to_ascii_lowercase();
                if !lower.contains("application/json")
                    || !lower.contains("text/event-stream")
                    || !lower.contains("mcp-protocol-version: 2025-11-25")
                {
                    let _ = sock
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let rpc_id = req.get("id").cloned().unwrap_or(serde_json::json!(1));

                let payload = if method == "initialize" {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": {} }
                        }
                    })
                } else if method == "notifications/initialized" {
                    let _ = sock
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                } else if method == "tools/call" {
                    let tool = req
                        .pointer("/params/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let args = req
                        .pointer("/params/arguments")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));

                    let mut st = st_ref.lock().await;
                    let result: Result<serde_json::Value, String> = match tool {
                        "accounts.list" => validate_keys(&args, &[]).map(|()| {
                            serde_json::json!({
                                "structuredContent": {
                                    "accounts": [{
                                        "account_id": "wx_demo_acct",
                                        "instance_id": "inst_demo",
                                        "login_generation": 1
                                    }]
                                }
                            })
                        }),
                        "conversations.list" => {
                            st.conv_calls += 1;
                            validate_keys(
                                &args,
                                &["account_id", "page_size", "cursor", "instance_id", "login_generation"],
                            )
                            .map(|()| {
                                let cursor = args
                                    .get("cursor")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                match st.mode {
                                    WechatTruncMode::ConversationsPageCap => {
                                        let idx: usize = cursor
                                            .strip_prefix("conv_p_")
                                            .and_then(|n| n.parse().ok())
                                            .unwrap_or(1);
                                        serde_json::json!({
                                            "structuredContent": {
                                                "instance_id": "inst_demo",
                                                "login_generation": 1,
                                                "conversations": [{
                                                    "conversation_id": format!("500000000{:02}@chatroom", idx % 90 + 1),
                                                    "display_name": format!("Demo Group {idx}"),
                                                    "type": "group",
                                                    "last_message_at": "2026-12-20T09:00:00+08:00",
                                                    "last_message_preview": "hello",
                                                    "unread_count": 0,
                                                    "message_count": 10
                                                }],
                                                "has_more": true,
                                                "next_cursor": format!("conv_p_{}", idx + 1)
                                            }
                                        })
                                    }
                                    WechatTruncMode::ConversationsMissingNextCursor => {
                                        serde_json::json!({
                                            "structuredContent": {
                                                "instance_id": "inst_demo",
                                                "login_generation": 1,
                                                "conversations": [],
                                                "has_more": true,
                                                "next_cursor": null
                                            }
                                        })
                                    }
                                    WechatTruncMode::HealthyBaseline => {
                                        serde_json::json!({
                                            "structuredContent": {
                                                "instance_id": "inst_demo",
                                                "login_generation": 1,
                                                "conversations": [
                                                    {
                                                        "conversation_id": "50000000001@chatroom",
                                                        "display_name": "Acme Ops",
                                                        "type": "group",
                                                        "last_message_at": "2026-12-20T09:00:00+08:00",
                                                        "last_message_preview": "baseline 1",
                                                        "unread_count": 0,
                                                        "message_count": 10
                                                    },
                                                    {
                                                        "conversation_id": "50000000002@chatroom",
                                                        "display_name": "Acme Sales",
                                                        "type": "group",
                                                        "last_message_at": "2026-12-20T09:00:00+08:00",
                                                        "last_message_preview": "baseline 2",
                                                        "unread_count": 0,
                                                        "message_count": 20
                                                    }
                                                ],
                                                "has_more": false
                                            }
                                        })
                                    }
                                    WechatTruncMode::Chat2MessagePageCap
                                    | WechatTruncMode::Chat2MissingNextCursor => {
                                        serde_json::json!({
                                            "structuredContent": {
                                                "instance_id": "inst_demo",
                                                "login_generation": 1,
                                                "conversations": [
                                                    {
                                                        "conversation_id": "50000000001@chatroom",
                                                        "display_name": "Acme Ops",
                                                        "type": "group",
                                                        "last_message_at": "2026-12-20T09:30:00+08:00",
                                                        "last_message_preview": "updated 1",
                                                        "unread_count": 1,
                                                        "message_count": 11
                                                    },
                                                    {
                                                        "conversation_id": "50000000002@chatroom",
                                                        "display_name": "Acme Sales",
                                                        "type": "group",
                                                        "last_message_at": "2026-12-20T09:30:00+08:00",
                                                        "last_message_preview": "burst 2",
                                                        "unread_count": 99,
                                                        "message_count": 2000
                                                    }
                                                ],
                                                "has_more": false
                                            }
                                        })
                                    }
                                }
                            })
                        }
                        "messages.query" => {
                            let valid_keys = validate_keys(
                                &args,
                                &[
                                    "account_id",
                                    "conversation_id",
                                    "cursor",
                                    "recent_count",
                                    "page_size",
                                    "order",
                                    "instance_id",
                                    "login_generation",
                                ],
                            );
                            if let Err(e) = valid_keys {
                                Err(e)
                            } else if args.get("cursor").is_some()
                                && args.get("recent_count").is_some()
                            {
                                Err("cursor and recent_count are mutually exclusive".into())
                            } else {
                                let cid = args
                                    .get("conversation_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let cursor =
                                    args.get("cursor").and_then(|v| v.as_str()).unwrap_or("");
                                if cid == "50000000001@chatroom" {
                                    st.msg_calls_chat1 += 1;
                                    Ok(serde_json::json!({
                                        "structuredContent": {
                                            "messages": [{
                                                "message_ref": format!("wx_c1_{}", st.msg_calls_chat1),
                                                "sender_name": "Alice Demo",
                                                "text": "Normal update",
                                                "created_at": "2026-12-20T09:30:00+08:00"
                                            }],
                                            "has_more": false
                                        }
                                    }))
                                } else if cid == "50000000002@chatroom" {
                                    st.msg_calls_chat2 += 1;
                                    match st.mode {
                                        WechatTruncMode::HealthyBaseline => Ok(serde_json::json!({
                                            "structuredContent": {
                                                "messages": [{
                                                    "message_ref": "wx_c2_base",
                                                    "sender_name": "Bob Demo",
                                                    "text": "Baseline msg",
                                                    "created_at": "2026-12-20T09:00:00+08:00"
                                                }],
                                                "has_more": false
                                            }
                                        })),
                                        WechatTruncMode::Chat2MessagePageCap => {
                                            let idx: usize = cursor
                                                .strip_prefix("msg_p_")
                                                .and_then(|n| n.parse().ok())
                                                .unwrap_or(1);
                                            Ok(serde_json::json!({
                                                "structuredContent": {
                                                    "messages": [{
                                                        "message_ref": format!("wx_c2_cap_{idx}"),
                                                        "sender_name": "Bob Demo",
                                                        "text": format!("Burst page {idx}"),
                                                        "created_at": "2026-12-20T09:30:00+08:00"
                                                    }],
                                                    "has_more": true,
                                                    "next_cursor": format!("msg_p_{}", idx + 1)
                                                }
                                            }))
                                        }
                                        WechatTruncMode::Chat2MissingNextCursor => Ok(serde_json::json!({
                                            "structuredContent": {
                                                "messages": [{
                                                    "message_ref": "wx_c2_missing_cur",
                                                    "sender_name": "Bob Demo",
                                                    "text": "Missing cursor",
                                                    "created_at": "2026-12-20T09:30:00+08:00"
                                                }],
                                                "has_more": true,
                                                "next_cursor": null
                                            }
                                        })),
                                        _ => Err("unexpected messages.query during conversations failure".into()),
                                    }
                                } else {
                                    Err(format!("unexpected conversation_id '{cid}'"))
                                }
                            }
                        }
                        other => Err(format!("unexpected tool '{other}'")),
                    };

                    match result {
                        Ok(res) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": rpc_id,
                            "result": res
                        }),
                        Err(msg) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": rpc_id,
                            "error": { "code": -32602, "message": msg }
                        }),
                    }
                } else {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "error": { "code": -32601, "message": "unknown method" }
                    })
                };

                let text = serde_json::to_string(&payload).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess_demo_1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    (port, handle)
}

#[tokio::test]
async fn wechat_messages_query_and_conversations_list_truncation_fail_closed() {
    let tmp = TempDir::new("wechat-trunc");
    let home = tmp.path();

    let state = Arc::new(Mutex::new(StrictWechatMockState {
        mode: WechatTruncMode::HealthyBaseline,
        conv_calls: 0,
        msg_calls_chat1: 0,
        msg_calls_chat2: 0,
    }));
    let (port, srv_handle) = spawn_strict_wechat_trunc_server(Arc::clone(&state)).await;

    let cfg = save_and_load_config(
        home,
        &make_wechat_config(port, &["50000000001@chatroom", "50000000002@chatroom"]),
    );
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let make_ctx = |minute: u32| TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 10, minute, 0).unwrap(),
        force_digest: false,
    };

    // 1. Baseline healthy run populates snapshots for both chats.
    let out_base = collect_wechat::run(&make_ctx(0)).await.unwrap();
    assert_eq!(out_base.status, "dry_run");
    let cur_base = store
        .lock()
        .await
        .get_cursor("collect_wechat")
        .unwrap()
        .unwrap();
    let baseline_fetched_at = cur_base.last_ok_fetched_at.clone();
    let meta_base: serde_json::Value = serde_json::from_str(&cur_base.meta_json).unwrap();
    assert_eq!(
        meta_base.pointer("/chat_snapshots/50000000002@chatroom/last_message_at"),
        Some(&serde_json::json!("2026-12-20T09:00:00+08:00"))
    );

    // 2. Chat 2 hits MAX_MESSAGE_PAGES (20) with `has_more=true`: MUST fail closed!
    //    Healthy Chat 1 advances; truncated Chat 2 snapshot MUST NOT advance; cursor status == "partial".
    {
        let mut st = state.lock().await;
        st.mode = WechatTruncMode::Chat2MessagePageCap;
        st.msg_calls_chat1 = 0;
        st.msg_calls_chat2 = 0;
    }
    let out_cap = collect_wechat::run(&make_ctx(5)).await.unwrap();
    assert_eq!(out_cap.status, "partial");
    assert!(
        out_cap
            .error_summary
            .contains("truncated at page limit (fail-closed)"),
        "expected messages.query truncation error, got: {}",
        out_cap.error_summary
    );
    {
        let st = state.lock().await;
        assert_eq!(st.msg_calls_chat1, 1);
        assert_eq!(st.msg_calls_chat2, 20, "expected exactly MAX_MESSAGE_PAGES");
    }
    let cur_cap = store
        .lock()
        .await
        .get_cursor("collect_wechat")
        .unwrap()
        .unwrap();
    assert_eq!(cur_cap.writeback_status, "partial");
    assert_eq!(cur_cap.consecutive_fails, 1);
    assert_eq!(cur_cap.last_ok_fetched_at, baseline_fetched_at);
    let meta_cap: serde_json::Value = serde_json::from_str(&cur_cap.meta_json).unwrap();
    assert_eq!(
        meta_cap.pointer("/chat_snapshots/50000000001@chatroom/last_message_at"),
        Some(&serde_json::json!("2026-12-20T09:30:00+08:00")),
        "healthy chat 1 snapshot should advance"
    );
    assert_eq!(
        meta_cap.pointer("/chat_snapshots/50000000002@chatroom/last_message_at"),
        Some(&serde_json::json!("2026-12-20T09:00:00+08:00")),
        "truncated chat 2 snapshot MUST NOT advance"
    );

    // 3. Chat 2 returns `has_more=true` without `next_cursor` -> MUST fail closed (only chat 2 changed now).
    {
        let mut st = state.lock().await;
        st.mode = WechatTruncMode::Chat2MissingNextCursor;
        st.msg_calls_chat2 = 0;
    }
    let err_missing = collect_wechat::run(&make_ctx(10)).await.unwrap_err();
    assert!(
        matches!(&err_missing, CoreError::Proc(msg) if msg.contains("without next_cursor")),
        "expected missing next_cursor error, got: {err_missing:?}"
    );
    let cur_after_missing = store
        .lock()
        .await
        .get_cursor("collect_wechat")
        .unwrap()
        .unwrap();
    assert_eq!(cur_after_missing.writeback_status, "fail");
    let meta_after_missing: serde_json::Value =
        serde_json::from_str(&cur_after_missing.meta_json).unwrap();
    assert_eq!(
        meta_after_missing.pointer("/chat_snapshots/50000000002@chatroom/last_message_at"),
        Some(&serde_json::json!("2026-12-20T09:00:00+08:00"))
    );

    // 4. `conversations.list` hits MAX_CONVERSATION_PAGES (100) with `has_more=true` -> MUST fail closed.
    {
        let mut st = state.lock().await;
        st.mode = WechatTruncMode::ConversationsPageCap;
        st.conv_calls = 0;
        st.msg_calls_chat1 = 0;
        st.msg_calls_chat2 = 0;
    }
    let err_conv_cap = collect_wechat::run(&make_ctx(15)).await.unwrap_err();
    assert!(
        matches!(&err_conv_cap, CoreError::Proc(msg) if msg.contains("conversations.list truncated at page limit")),
        "expected conversations.list truncation error, got: {err_conv_cap:?}"
    );
    {
        let st = state.lock().await;
        assert_eq!(
            st.conv_calls, 100,
            "expected exactly MAX_CONVERSATION_PAGES"
        );
        assert_eq!(st.msg_calls_chat1, 0);
        assert_eq!(st.msg_calls_chat2, 0);
    }

    // 5. `conversations.list` with `has_more=true` and `next_cursor: null` -> MUST fail closed.
    {
        let mut st = state.lock().await;
        st.mode = WechatTruncMode::ConversationsMissingNextCursor;
        st.conv_calls = 0;
    }
    let err_conv_missing = collect_wechat::run(&make_ctx(20)).await.unwrap_err();
    assert!(
        matches!(&err_conv_missing, CoreError::Proc(msg) if msg.contains("conversations.list reported has_more=true without next_cursor")),
        "expected conversations.list missing cursor error, got: {err_conv_missing:?}"
    );

    srv_handle.abort();
}
