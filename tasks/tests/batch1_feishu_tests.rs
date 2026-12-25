#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone};
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::Store;
use workbench_core::CoreError;
use workbench_tasks::collect_feishu::{
    self, detect_calendar_conflicts, normalize_feishu_timestamp, LarkCalEvent,
};
use workbench_tasks::TaskContext;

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
        let path = std::env::temp_dir().join(format!("wb-b1-feishu-{prefix}-{nanos}-{seq}"));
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

fn make_config_json(lark_bin: &Path, chats: &[&str], external: &[&str]) -> serde_json::Value {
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
                "external_chat_ids": external,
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

fn save_and_load_config(home: &Path, val: &serde_json::Value) -> Arc<Config> {
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

fn make_ctx(home: &Path, config: Arc<Config>, store: Arc<Mutex<Store>>) -> TaskContext {
    TaskContext {
        assistant_home: home.to_path_buf(),
        config,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap(),
    }
}

#[test]
fn normalize_feishu_timestamp_handles_all_live_formats_and_sqlite_unixepoch() {
    let tmp = TempDir::new("ts-norm");
    let store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let fallback = "2026-12-20T09:15:00+08:00";

    let samples = [
        ("2026-12-20T09:13:00+08:00", true),
        ("2026-12-20T01:13:00Z", true),
        ("Fri, 21 Mar 2026 11:40:00 +0800", true),
        ("2026-12-20 09:13", true),
        ("2026-12-20 09:13:45", true),
        ("2026-12-12", true),
        ("1766196000", true),
        ("1766196000500", true),
        ("0", false),
        ("", false),
        ("not-a-date", false),
    ];

    for (raw, expect_parsed) in samples {
        let norm = normalize_feishu_timestamp(raw, fallback);
        assert!(
            DateTime::parse_from_rfc3339(&norm).is_ok(),
            "normalized '{raw}' -> '{norm}' must be valid RFC3339"
        );
        if !expect_parsed {
            assert_eq!(norm, fallback, "unparseable '{raw}' must use fallback");
        }
        let epoch: Option<i64> = store
            .connection()
            .query_row("SELECT unixepoch(?1)", [norm.as_str()], |r| r.get(0))
            .unwrap();
        assert!(
            epoch.is_some(),
            "SQLite unixepoch('{norm}') from raw '{raw}' must be non-NULL"
        );
    }

    // Verify naive "YYYY-MM-DD HH:MM" and "YYYY-MM-DD" preserve date/time components.
    let hm = normalize_feishu_timestamp("2026-12-20 09:13", fallback);
    assert!(hm.starts_with("2026-12-20T09:13:00"), "got {hm}");
    let all_day = normalize_feishu_timestamp("2026-12-12", fallback);
    assert!(all_day.starts_with("2026-12-12T00:00:00"), "got {all_day}");

    // Verify detect_calendar_conflicts works on non-RFC3339 timestamps directly too.
    let conflicts = detect_calendar_conflicts(&[
        LarkCalEvent {
            event_id: "e1".into(),
            summary: "Alpha".into(),
            start_time: "2026-12-20 14:00".into(),
            end_time: "2026-12-20 15:00".into(),
        },
        LarkCalEvent {
            event_id: "e2".into(),
            summary: "Beta".into(),
            start_time: "2026-12-20 14:30".into(),
            end_time: "2026-12-20 15:30".into(),
        },
    ]);
    assert_eq!(conflicts.len(), 1);
    assert!(conflicts[0].contains("Alpha"));
    assert!(conflicts[0].contains("Beta"));
}

#[tokio::test]
async fn feishu_live_golden_payloads_normalize_timestamps_triage_mail_agenda_tasks_and_incremental_start(
) {
    let tmp = TempDir::new("golden");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let phase_file = tmp.path().join("phase");
    let calls_log = tmp.path().join("lark_calls.jsonl");
    fs::write(&phase_file, "1").unwrap();

    // Compute epoch timestamps relative to local timezone for 2026-12-20 14:00 / 15:00,
    // overdue task (2026-12-19 18:00), and future task (2026-12-21 18:00).
    let cal_start_sec = Local
        .with_ymd_and_hms(2026, 12, 20, 14, 0, 0)
        .unwrap()
        .timestamp();
    let cal_end_sec = Local
        .with_ymd_and_hms(2026, 12, 20, 15, 0, 0)
        .unwrap()
        .timestamp();
    let task_overdue_ms = Local
        .with_ymd_and_hms(2026, 12, 19, 18, 0, 0)
        .unwrap()
        .timestamp_millis();
    let task_future_sec = Local
        .with_ymd_and_hms(2026, 12, 21, 18, 0, 0)
        .unwrap()
        .timestamp();
    let task_completed_ms = Local
        .with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
        .unwrap()
        .timestamp_millis();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys
from datetime import datetime

args = sys.argv[1:]
phase = open("{phase}").read().strip()

with open("{log}", "a") as fh:
    fh.write(json.dumps({{"phase": phase, "args": args}}) + "\n")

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
                sys.stderr.write(f"duplicate flag: {{tok}}\n")
                sys.exit(2)
            flags.add(tok)
            i += 1
        elif tok in value_flags:
            if tok in parsed or i + 1 >= len(tokens):
                sys.stderr.write(f"bad value flag: {{tok}}\n")
                sys.exit(2)
            parsed[tok] = tokens[i + 1]
            i += 2
        else:
            sys.stderr.write(f"unexpected flag: {{tok}} in {{tokens}}\n")
            sys.exit(2)
    return parsed, flags

if cmd == ("im", "+chat-messages-list"):
    kv, fl = parse_flags(
        rest,
        {{"--as", "--chat-id", "--order", "--page-limit", "--start"}},
        {{"--no-reactions", "--page-all", "--json"}},
    )
    expected_order = "asc" if "--start" in kv else "desc"
    expected_limit = "5" if "--start" in kv else "1"
    if (
        kv.get("--as") != "user"
        or not kv.get("--chat-id")
        or kv.get("--order") != expected_order
        or kv.get("--page-limit") != expected_limit
        or fl != {{"--no-reactions", "--page-all", "--json"}}
    ):
        sys.stderr.write(f"invalid im flags: kv={{kv}} fl={{fl}} expected_order={{expected_order}}\n")
        sys.exit(2)
    if "--start" in kv:
        # Validate RFC3339 strictly
        datetime.fromisoformat(kv["--start"].replace("Z", "+00:00"))

    chat_id = kv["--chat-id"]
    if phase == "1" and chat_id == "oc_demo_001":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "chat_name": "Acme Customer Group 13800138000",
                "items": [
                    {{
                        "message_id": "om_live_obj_1",
                        "chat_id": "oc_demo_001",
                        "sender": {{
                            "id": "ou_demo_001",
                            "id_type": "open_id",
                            "name": "Alice Demo",
                            "sender_type": "user"
                        }},
                        "create_time": "2026-12-20 09:13",
                        "content": "Need shipment confirmation today"
                    }},
                    {{
                        "message_id": "om_live_bot_2",
                        "chat_id": "oc_demo_001",
                        "sender": {{
                            "id": "cli_demo_bot",
                            "id_type": "app_id",
                            "name": "",
                            "sender_type": "app"
                        }},
                        "create_time": "2026-12-20 09:05:30",
                        "content": "Automated build alert"
                    }},
                    {{
                        "message_id": "om_live_sys_3",
                        "chat_id": "oc_demo_001",
                        "sender": {{"sender_type": "system"}},
                        "create_time": "2026-12-20 09:01",
                        "content": "Member joined chat"
                    }},
                    {{
                        "message_id": "om_live_str_4",
                        "chat_id": "oc_demo_001",
                        "sender": "Legacy Plain Sender",
                        "create_time": "2026-12-20T08:55:00+08:00",
                        "content": "Plain sender compat"
                    }},
                    {{
                        "message_id": "om_live_null_5",
                        "chat_id": "oc_demo_001",
                        "sender": None,
                        "create_time": "2026-12-20 08:50",
                        "content": "Null sender compat"
                    }}
                ]
            }}
        }}))
    elif phase == "1" and chat_id == "oc_demo_002":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [
                    {{
                        "message_id": "om_int_1",
                        "chat_id": "oc_demo_002",
                        "chat_name": "Acme Eng Internal",
                        "sender": {{
                            "id": "ou_demo_002",
                            "id_type": "open_id",
                            "name": "Bob Eng",
                            "sender_type": "user"
                        }},
                        "create_time": "2026-12-20 09:10",
                        "content": "Internal status update"
                    }}
                ]
            }}
        }}))
    else:
        print(json.dumps({{"ok": True, "data": {{"items": []}}}}))

elif cmd == ("mail", "+triage"):
    kv, fl = parse_flags(
        rest,
        {{"--as", "--folder", "--max"}},
        {{"--json"}},
    )
    if (
        kv.get("--as") != "user"
        or kv.get("--folder") != "INBOX"
        or kv.get("--max") != "50"
        or fl != {{"--json"}}
    ):
        sys.stderr.write(f"invalid mail flags: kv={{kv}} fl={{fl}}\n")
        sys.exit(2)

    if phase == "1":
        # Golden live `mail +triage --json` payload (no `ok`, no `body` on live messages)
        print(json.dumps({{
            "count": 13,
            "mailbox_id": "me",
            "has_more": False,
            "messages": [
                {{
                    "message_id": "mail_ext_p0_24h",
                    "thread_id": "th_ext_p0",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-18 09:03",
                    "from": "External Buyer <buyer@outside.example>",
                    "subject": "PO delivery schedule",
                    "labels": ["INBOX", "UNREAD"]
                }},
                {{
                    "message_id": "mail_ext_imp_recent",
                    "thread_id": "th_ext_imp",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-20 08:30",
                    "from": "vip@outside.example",
                    "subject": "Priority escalation",
                    "labels": "INBOX,IMPORTANT"
                }},
                {{
                    "message_id": "mail_ext_replied_lbl",
                    "thread_id": "th_ext_rep_lbl",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-18 08:00",
                    "from": "client@outside.example",
                    "subject": "Already answered inquiry",
                    "labels": ["INBOX", "REPLIED"]
                }},
                {{
                    "message_id": "mail_ext_th_old",
                    "thread_id": "th_ext_internal_reply",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-18 07:00",
                    "from": "partner@outside.example",
                    "subject": "Spec clarification",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_int_th_latest",
                    "thread_id": "th_ext_internal_reply",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-19 11:00",
                    "from": "Alice <alice@acme.example>",
                    "subject": "Re: Spec clarification",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_subj_ext_old",
                    "thread_id": "",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-18 06:00",
                    "from": "customer@outside.example",
                    "subject": "Sample Pricing",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_subj_int_reply",
                    "thread_id": "",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-19 12:00",
                    "from": "sales@acme.example",
                    "subject": "Re: Sample Pricing",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_spoof_ext",
                    "thread_id": "th_spoof",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-18 08:00",
                    "from": "ceo@acme.example <phisher@evil.example>",
                    "subject": "Urgent wire transfer",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_int_p1_48h",
                    "thread_id": "th_int_48h",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-17 09:00",
                    "from": "Teammate <eng@acme.example>",
                    "subject": "Internal roadmap signoff",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_int_48h_replied",
                    "thread_id": "th_int_48h_rep",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-17 08:00",
                    "from": "ops@acme.example",
                    "subject": "Quarterly audit checklist",
                    "labels": ["INBOX", "REPLIED"]
                }},
                {{
                    "message_id": "mail_int_recent",
                    "thread_id": "th_int_recent",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-19 10:00",
                    "from": "qa@acme.example",
                    "subject": "Test build uploaded",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_otp_noise",
                    "thread_id": "th_otp",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-20 09:00",
                    "from": "no-reply@notify.example",
                    "subject": "Your OTP verification code 482910",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_out_draft_1",
                    "thread_id": "th_out_1",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-20 08:58",
                    "from": "me@acme.example",
                    "subject": "Acme Quote",
                    "body": "Call 13800138000 for quote v1",
                    "direction": "outbound",
                    "draft_id": "draft_b1_001",
                    "labels": ["SENT"]
                }}
            ]
        }}))
    else:
        print(json.dumps({{
            "count": 1,
            "mailbox_id": "me",
            "messages": [
                {{
                    "message_id": "mail_out_draft_2",
                    "thread_id": "th_out_1",
                    "mailbox_id": "me",
                    "folder": "INBOX",
                    "date": "2026-12-20 09:14",
                    "from": "me@acme.example",
                    "subject": "Acme Quote",
                    "body": "Updated quote v2 call 13800138000",
                    "direction": "outbound",
                    "draft_id": "draft_b1_001",
                    "labels": ["SENT"]
                }}
            ]
        }}))

elif cmd == ("calendar", "+agenda"):
    kv, fl = parse_flags(rest, {{"--as"}}, {{"--json"}})
    if kv.get("--as") != "user" or fl != {{"--json"}}:
        sys.stderr.write(f"invalid calendar flags: kv={{kv}} fl={{fl}}\n")
        sys.exit(2)

    if phase == "1":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [
                    {{
                        "event_id": "ev_allday_1",
                        "summary": "Acme Release Freeze",
                        "start_time": {{"date": "2026-12-20"}},
                        "end_time": {{"date": "2026-12-20"}}
                    }},
                    {{
                        "event_id": "ev_epoch_1",
                        "summary": "Vendor Sync",
                        "start_time": {{"timestamp": "{cal_start_sec}"}},
                        "end_time": {{"timestamp": "{cal_end_sec}"}}
                    }},
                    {{
                        "event_id": "ev_dt_2",
                        "summary": "Client Demo",
                        "start": {{"datetime": "2026-12-20T14:30:00+08:00", "timezone": "Asia/Shanghai"}},
                        "end": {{"datetime": "2026-12-20T15:30:00+08:00", "timezone": "Asia/Shanghai"}}
                    }},
                    {{
                        "event_id": "ev_solo_3",
                        "summary": "Evening Wrap-up",
                        "start_time": "2026-12-20 17:00",
                        "end_time": "2026-12-20 17:30"
                    }}
                ]
            }}
        }}))
    else:
        print(json.dumps({{"ok": True, "data": {{"items": []}}}}))

elif cmd == ("task", "+get-my-tasks"):
    kv, fl = parse_flags(rest, {{"--as"}}, {{"--json"}})
    if kv.get("--as") != "user" or fl != {{"--json"}}:
        sys.stderr.write(f"invalid task flags: kv={{kv}} fl={{fl}}\n")
        sys.exit(2)

    if phase == "1":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [
                    {{
                        "guid": "task_overdue_1",
                        "summary": "Approve BOM revision",
                        "due": {{"timestamp": "{task_overdue_ms}", "is_all_day": False}},
                        "completed_at": "0"
                    }},
                    {{
                        "guid": "task_open_2",
                        "summary": "Prepare weekly KPI sheet",
                        "due": {{"timestamp": "{task_future_sec}", "is_all_day": True}},
                        "completed_at": ""
                    }},
                    {{
                        "guid": "task_nodue_3",
                        "summary": "Review vendor catalog",
                        "due": None,
                        "completed_at": "0"
                    }},
                    {{
                        "guid": "task_done_4",
                        "summary": "Already completed task",
                        "due": {{"timestamp": "{task_overdue_ms}", "is_all_day": False}},
                        "completed_at": "{task_completed_ms}"
                    }},
                    {{
                        "guid": "task_done_5",
                        "summary": "Boolean completed task",
                        "due": None,
                        "completed": True
                    }}
                ]
            }}
        }}))
    else:
        print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
else:
    sys.stderr.write(f"unexpected subcommand: {{cmd}}\n")
    sys.exit(2)
"#,
            phase = phase_file.display(),
            log = calls_log.display(),
            cal_start_sec = cal_start_sec,
            cal_end_sec = cal_end_sec,
            task_overdue_ms = task_overdue_ms,
            task_future_sec = task_future_sec,
            task_completed_ms = task_completed_ms,
        ),
    );

    let cfg_val = make_config_json(
        &lark_script,
        &["oc_demo_001", "oc_demo_002"],
        &["oc_demo_001"],
    );
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store));

    // Phase 1: full ingestion
    let out1 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "ok", "unexpected outcome: {out1:?}");
    assert!(out1.error_summary.is_empty());
    // 6 chat msgs + 12 non-OTP mails + 4 calendar agenda + 1 calendar conflict + 3 open tasks = 26
    assert_eq!(out1.inserted_count, 26);

    {
        let s = store.lock().await;

        // (1) Verify ALL stored events produce non-NULL SQLite unixepoch(occurred_at)
        let null_epoch_cnt: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE unixepoch(occurred_at) IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            null_epoch_cnt, 0,
            "every ingested event must have canonical RFC3339 occurred_at accepted by SQLite unixepoch()"
        );

        // (2) Verify object, string, and null sender deserialization + external tag
        let get_event = |channel: &str, msg_id: &str| -> (String, String, String, String) {
            s.connection()
                .query_row(
                    "SELECT chat_id, sender, occurred_at, body FROM events WHERE channel = ?1 AND msg_id = ?2",
                    [channel, msg_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap()
        };

        let (_, sender1, ts1, body1) = get_event("feishu", "om_live_obj_1");
        assert_eq!(sender1, "Alice Demo");
        assert!(ts1.starts_with("2026-12-20T09:13:00"), "ts1={ts1}");
        assert!(body1.starts_with("[EXTERNAL_PRIORITY+1] "));

        let (_, sender2, ts2, _) = get_event("feishu", "om_live_bot_2");
        assert_eq!(sender2, "cli_demo_bot");
        assert!(ts2.starts_with("2026-12-20T09:05:30"), "ts2={ts2}");

        let (_, sender3, _, _) = get_event("feishu", "om_live_sys_3");
        assert_eq!(sender3, "system");

        let (_, sender4, _, _) = get_event("feishu", "om_live_str_4");
        assert_eq!(sender4, "Legacy Plain Sender");

        let (_, sender5, _, _) = get_event("feishu", "om_live_null_5");
        assert_eq!(sender5, "");

        // (3) Verify mail triage rules (external P0 >24h / IMPORTANT, internal P1 >48h, replied/thread suppression, spoof resistance, OTP filtered)
        let (_, _, mail_ts, body_p0) = get_event("feishu_mail", "mail_ext_p0_24h");
        assert!(
            mail_ts.starts_with("2026-12-18T09:03:00"),
            "mail_ts={mail_ts}"
        );
        assert!(
            body_p0.contains("[MAIL_P0_UNREPLIED_24H]"),
            "body_p0={body_p0}"
        );
        assert!(!body_p0.contains("[MAIL_IMPORTANT]"));

        let (_, _, _, body_imp) = get_event("feishu_mail", "mail_ext_imp_recent");
        assert!(
            body_imp.contains("[MAIL_P0_UNREPLIED_24H]"),
            "body_imp={body_imp}"
        );
        assert!(body_imp.contains("[MAIL_IMPORTANT]"), "body_imp={body_imp}");

        let (_, _, _, body_rep_lbl) = get_event("feishu_mail", "mail_ext_replied_lbl");
        assert!(
            !body_rep_lbl.contains("[MAIL_P0_UNREPLIED_24H]"),
            "REPLIED label must suppress P0: {body_rep_lbl}"
        );

        let (_, _, _, body_th_old) = get_event("feishu_mail", "mail_ext_th_old");
        assert!(
            !body_th_old.contains("[MAIL_P0_UNREPLIED_24H]"),
            "internal latest reply in thread must suppress P0: {body_th_old}"
        );

        let (_, _, _, body_subj_old) = get_event("feishu_mail", "mail_subj_ext_old");
        assert!(
            !body_subj_old.contains("[MAIL_P0_UNREPLIED_24H]"),
            "subject-grouped internal reply must suppress P0: {body_subj_old}"
        );

        let (_, _, _, body_spoof) = get_event("feishu_mail", "mail_spoof_ext");
        assert!(
            body_spoof.contains("[MAIL_P0_UNREPLIED_24H]"),
            "spoofed display name with external address must NOT bypass P0: {body_spoof}"
        );

        let (_, _, _, body_int_p1) = get_event("feishu_mail", "mail_int_p1_48h");
        assert!(
            body_int_p1.contains("[MAIL_P1_UNREPLIED_48H]"),
            "internal >48h unreplied must get P1: {body_int_p1}"
        );
        assert!(!body_int_p1.contains("[MAIL_P0_UNREPLIED_24H]"));

        let (_, _, _, body_int_rep) = get_event("feishu_mail", "mail_int_48h_replied");
        assert!(
            !body_int_rep.contains("[MAIL_P1_UNREPLIED_48H]"),
            "replied internal >48h must not get P1: {body_int_rep}"
        );

        let (_, _, _, body_int_recent) = get_event("feishu_mail", "mail_int_recent");
        assert!(
            !body_int_recent.contains("[MAIL_P1_UNREPLIED_48H]"),
            "internal <48h must not get P1: {body_int_recent}"
        );

        let otp_cnt: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE msg_id = 'mail_otp_noise'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(otp_cnt, 0, "OTP / no-reply mail must never be stored");

        // (4) Verify ALL calendar events ingested as [CALENDAR_AGENDA] AND conflict as [CALENDAR_CONFLICT]
        for (ev_id, expected_title) in [
            ("cal-event-ev_allday_1", "Acme Release Freeze"),
            ("cal-event-ev_epoch_1", "Vendor Sync"),
            ("cal-event-ev_dt_2", "Client Demo"),
            ("cal-event-ev_solo_3", "Evening Wrap-up"),
        ] {
            let (cid, _, ts, body) = get_event("feishu_calendar", ev_id);
            assert_eq!(cid, "calendar_agenda");
            assert!(DateTime::parse_from_rfc3339(&ts).is_ok(), "cal ts={ts}");
            assert!(body.starts_with("[CALENDAR_AGENDA] "), "body={body}");
            assert!(body.contains(expected_title), "body={body}");
        }

        let (conflict_cid, _, _, conflict_body) =
            get_event("feishu_calendar", "conflict-20261220-0");
        assert_eq!(conflict_cid, "calendar_conflicts");
        assert!(
            conflict_body.starts_with("[CALENDAR_CONFLICT] Calendar conflict:"),
            "conflict_body={conflict_body}"
        );
        assert!(conflict_body.contains("Vendor Sync"));
        assert!(conflict_body.contains("Client Demo"));

        // (5) Verify open tasks ingested (overdue, open, no-due) and completed tasks skipped
        let (t1_cid, _, t1_ts, t1_body) = get_event("feishu_task", "task-task_overdue_1");
        assert_eq!(t1_cid, "my_tasks");
        assert!(DateTime::parse_from_rfc3339(&t1_ts).is_ok());
        assert!(
            t1_body.starts_with("[TASK_OVERDUE] Approve BOM revision"),
            "t1={t1_body}"
        );

        let (_, _, t2_ts, t2_body) = get_event("feishu_task", "task-task_open_2");
        assert!(DateTime::parse_from_rfc3339(&t2_ts).is_ok());
        assert!(
            t2_body.starts_with("[TASK_OPEN] Prepare weekly KPI sheet"),
            "t2={t2_body}"
        );

        let (_, _, t3_ts, t3_body) = get_event("feishu_task", "task-task_nodue_3");
        assert!(DateTime::parse_from_rfc3339(&t3_ts).is_ok());
        assert_eq!(t3_body, "[NO_DUE] Review vendor catalog");

        let done_task_cnt: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE channel = 'feishu_task' AND msg_id IN ('task-task_done_4', 'task-task_done_5')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(done_task_cnt, 0, "completed tasks must be skipped");

        // (6) Verify cursor meta_json recorded redacted seen_chat_names, chat_cursors, and hashed outbound_drafts
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert!(!cur.meta_json.contains("13800138000"));
        assert!(!cur.meta_json.contains("for quote v1"));
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(
            meta["seen_chat_names"]["oc_demo_001"],
            "Acme Customer Group [PHONE_1]"
        );
        assert_eq!(meta["seen_chat_names"]["oc_demo_002"], "Acme Eng Internal");
        let draft_fp = &meta["outbound_drafts"]["draft_b1_001"];
        assert_eq!(
            draft_fp["sha256"].as_str().map(str::len),
            Some(64),
            "outbound_drafts must store sha256 digest: {draft_fp}"
        );
        assert!(draft_fp["len"].as_u64().is_some_and(|n| n > 0));
        let c1 = meta["chat_cursors"]["oc_demo_001"].as_str().unwrap();
        let c2 = meta["chat_cursors"]["oc_demo_002"].as_str().unwrap();
        assert!(c1.starts_with("2026-12-20T09:13:00"), "c1={c1}");
        assert!(c2.starts_with("2026-12-20T09:10:00"), "c2={c2}");
    }

    // Phase 2: incremental run MUST pass `--order asc --start <prev_chat_cursor - 60s>` to `im +chat-messages-list`
    // and trigger redacted outbound draft preference_diff.
    fs::write(&phase_file, "2").unwrap();
    let out2 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out2.status, "ok");
    assert_eq!(out2.inserted_count, 1);

    let log_lines: Vec<serde_json::Value> = fs::read_to_string(&calls_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let phase1_im: Vec<&serde_json::Value> = log_lines
        .iter()
        .filter(|e| e["phase"] == "1" && e["args"][0] == "im")
        .collect();
    assert_eq!(phase1_im.len(), 2);
    for entry in phase1_im {
        let args_arr = entry["args"].as_array().unwrap();
        assert!(
            !args_arr.iter().any(|v| v == "--start"),
            "first run without prior cursor must not pass --start: {args_arr:?}"
        );
        assert!(
            args_arr
                .windows(2)
                .any(|w| w[0] == "--order" && w[1] == "desc"),
            "initial seed without --start must pass --order desc: {args_arr:?}"
        );
    }

    let phase2_im: Vec<&serde_json::Value> = log_lines
        .iter()
        .filter(|e| e["phase"] == "2" && e["args"][0] == "im")
        .collect();
    assert_eq!(phase2_im.len(), 2);
    for (chat_id, expected_prefix) in [
        ("oc_demo_001", "2026-12-20T09:12:00"),
        ("oc_demo_002", "2026-12-20T09:09:00"),
    ] {
        let entry = phase2_im
            .iter()
            .find(|e| {
                let a = e["args"].as_array().unwrap();
                a.windows(2).any(|w| w[0] == "--chat-id" && w[1] == chat_id)
            })
            .expect("missing phase 2 im call for chat");
        let a = entry["args"].as_array().unwrap();
        assert!(
            a.windows(2).any(|w| w[0] == "--order" && w[1] == "asc"),
            "incremental run with --start must pass --order asc: {a:?}"
        );
        let start_val = a
            .windows(2)
            .find(|w| w[0] == "--start")
            .and_then(|w| w[1].as_str())
            .expect("phase 2 must pass --start from chat_cursors");
        assert!(
            start_val.starts_with(expected_prefix),
            "chat {chat_id} --start={start_val}"
        );
    }

    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert!(!cur.meta_json.contains("13800138000"));
        let diff_cnt: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE kind = 'preference_diff'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(diff_cnt, 1);
    }
}

#[tokio::test]
async fn single_chat_error_and_malformed_sender_isolate_as_partial_without_advancing_cursor() {
    let tmp = TempDir::new("partial-isolation");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    fs::write(&mode_file, "ok").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
mode = open("{mode}").read().strip()

if len(args) < 2:
    sys.exit(2)

cmd = (args[0], args[1])
rest = args[2:]

if cmd == ("im", "+chat-messages-list"):
    if "--as" not in rest or "--chat-id" not in rest or "--order" not in rest or "--no-reactions" not in rest or "--page-all" not in rest or "--page-limit" not in rest or "--json" not in rest:
        sys.exit(2)
    order = rest[rest.index("--order") + 1]
    expected_order = "asc" if "--start" in rest else "desc"
    if order != expected_order:
        sys.stderr.write(f"expected --order {{expected_order}}, got {{order}}\n")
        sys.exit(2)
    chat_id = rest[rest.index("--chat-id") + 1]
    if mode == "all_fail":
        sys.stderr.write("upstream down 13800138000\n")
        sys.exit(1)
    if mode == "one_chat_fail" and chat_id == "oc_demo_bad":
        sys.stderr.write("chat permission denied\n")
        sys.exit(1)
    if mode == "bad_sender" and chat_id == "oc_demo_bad":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [{{
                    "message_id": "om_bad_sender",
                    "chat_id": "oc_demo_bad",
                    "sender": 12345,
                    "create_time": "2026-12-20 09:12",
                    "content": "Invalid numeric sender"
                }}]
            }}
        }}))
        sys.exit(0)
    if chat_id == "oc_demo_good":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [{{
                    "message_id": f"om_good_{{mode}}",
                    "chat_id": "oc_demo_good",
                    "sender": {{"id": "ou_demo_001", "name": "Good Partner", "sender_type": "user"}},
                    "create_time": "2026-12-20 09:10",
                    "content": f"Surviving message {{mode}}"
                }}]
            }}
        }}))
    else:
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [{{
                    "message_id": "om_bad_seed",
                    "chat_id": "oc_demo_bad",
                    "sender": {{"id": "ou_demo_002", "name": "Seed User", "sender_type": "user"}},
                    "create_time": "2026-12-20 08:40",
                    "content": "Initial ok message"
                }}]
            }}
        }}))
elif cmd == ("mail", "+triage"):
    if rest != ["--as", "user", "--folder", "INBOX", "--max", "50", "--json"]:
        sys.exit(2)
    if mode == "all_fail":
        sys.exit(1)
    print(json.dumps({{"count": 0, "messages": []}}))
elif cmd == ("calendar", "+agenda"):
    if rest != ["--as", "user", "--json"]:
        sys.exit(2)
    if mode == "all_fail":
        sys.exit(1)
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
elif cmd == ("task", "+get-my-tasks"):
    if rest != ["--as", "user", "--json"]:
        sys.exit(2)
    if mode == "all_fail":
        sys.exit(1)
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
else:
    sys.exit(2)
"#,
            mode = mode_file.display()
        ),
    );

    let cfg_val = make_config_json(&lark_script, &["oc_demo_bad", "oc_demo_good"], &[]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store));

    // 1. Baseline healthy run
    let ok_out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(ok_out.status, "ok");
    assert_eq!(ok_out.inserted_count, 2);
    let base_cur = store
        .lock()
        .await
        .get_cursor("collect_feishu")
        .unwrap()
        .unwrap();
    assert_eq!(base_cur.consecutive_fails, 0);
    assert!(!base_cur.last_ok_cursor.is_empty());
    let base_meta: serde_json::Value = serde_json::from_str(&base_cur.meta_json).unwrap();
    let bad_chat_cursor_before = base_meta["chat_cursors"]["oc_demo_bad"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Single-chat subprocess error -> partial, surviving chat inserted, last_ok_cursor preserved
    fs::write(&mode_file, "one_chat_fail").unwrap();
    let part1 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(part1.status, "partial");
    assert!(part1.error_summary.contains("chat oc_demo_bad:"));
    assert_eq!(part1.inserted_count, 1);
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "partial");
        assert_eq!(cur.consecutive_fails, 1);
        assert_eq!(cur.last_ok_cursor, base_cur.last_ok_cursor);
        assert_eq!(cur.last_ok_fetched_at, base_cur.last_ok_fetched_at);
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(meta["chat_cursors"]["oc_demo_bad"], bad_chat_cursor_before);
    }

    // 3. Malformed numeric `sender: 12345` -> fail closed as partial, cursor still preserved
    fs::write(&mode_file, "bad_sender").unwrap();
    let part2 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(part2.status, "partial");
    assert!(part2.error_summary.contains("chat oc_demo_bad:"));
    assert_eq!(part2.inserted_count, 1);
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "partial");
        assert_eq!(cur.consecutive_fails, 2);
        assert_eq!(cur.last_ok_cursor, base_cur.last_ok_cursor);
        assert_eq!(cur.last_ok_fetched_at, base_cur.last_ok_fetched_at);
    }

    // 4. All sources fail -> Err(CoreError::Proc), writeback_status == "fail", PII redacted, cursor preserved
    fs::write(&mode_file, "all_fail").unwrap();
    let fail_res = collect_feishu::run(&ctx).await;
    assert!(matches!(fail_res, Err(CoreError::Proc(_))));
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 3);
        assert_eq!(cur.last_ok_cursor, base_cur.last_ok_cursor);
        assert_eq!(cur.last_ok_fetched_at, base_cur.last_ok_fetched_at);
        assert!(!cur.last_err.contains("13800138000"));
    }
}

#[tokio::test]
async fn feishu_start_overlap_dedup_and_live_task_schema_and_data_tasks() {
    let tmp = TempDir::new("overlap-and-tasks");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let phase_file = tmp.path().join("phase");
    let start_log = tmp.path().join("im_starts.log");
    fs::write(&phase_file, "1").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
phase = open("{phase}").read().strip()

if len(args) < 2:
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
        {{"--as", "--chat-id", "--order", "--page-limit", "--start"}},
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
        sys.stderr.write(f"invalid im flags: kv={{kv}} fl={{fl}} expected_order={{expected_order}}\n")
        sys.exit(2)
    with open("{start_log}", "a") as fh:
        fh.write(f"{{phase}}|{{kv['--order']}}|{{kv.get('--start', '')}}\n")
    if phase == "1":
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [{{
                    "message_id": "om_orig_1",
                    "chat_id": "oc_demo_001",
                    "sender": {{"id": "ou_demo_001", "name": "Alice Demo", "sender_type": "user"}},
                    "create_time": "2026-12-20T09:13:00+08:00",
                    "content": "Initial message at 09:13"
                }}]
            }}
        }}))
    elif phase == "2":
        # Strictly validate -60s overlap window: 09:13:00+08:00 - 60s == 09:12:00+08:00
        if kv.get("--start") != "2026-12-20T09:12:00+08:00":
            sys.stderr.write(f"expected --start=2026-12-20T09:12:00+08:00, got {{kv.get('--start')}}\n")
            sys.exit(2)
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [
                    {{
                        "message_id": "om_orig_1",
                        "chat_id": "oc_demo_001",
                        "sender": {{"id": "ou_demo_001", "name": "Alice Demo", "sender_type": "user"}},
                        "create_time": "2026-12-20T09:13:00+08:00",
                        "content": "Initial message at 09:13"
                    }},
                    {{
                        "message_id": "om_late_overlap",
                        "chat_id": "oc_demo_001",
                        "sender": {{"id": "ou_demo_002", "name": "Bob Demo", "sender_type": "user"}},
                        "create_time": "2026-12-20T09:12:30+08:00",
                        "content": "Late message captured by 60s overlap"
                    }}
                ]
            }}
        }}))
    else:
        print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
elif cmd == ("mail", "+triage"):
    if rest != ["--as", "user", "--folder", "INBOX", "--max", "50", "--json"]:
        sys.exit(2)
    print(json.dumps({{"count": 0, "messages": []}}))
elif cmd == ("calendar", "+agenda"):
    if rest != ["--as", "user", "--json"]:
        sys.exit(2)
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
elif cmd == ("task", "+get-my-tasks"):
    if rest != ["--as", "user", "--json"]:
        sys.exit(2)
    if phase == "1":
        # Live `task +get-my-tasks` schema: /data/items with {{completed, created_at, guid, members, summary, url}} and due absent/null
        print(json.dumps({{
            "ok": True,
            "data": {{
                "items": [
                    {{
                        "completed": False,
                        "created_at": "2026-12-19 10:00",
                        "guid": "live_task_absent_due",
                        "members": [{{"id": "ou_demo_001", "role": "assignee"}}],
                        "summary": "Live task without due field",
                        "url": "https://open.example.com/task/1"
                    }},
                    {{
                        "completed": None,
                        "created_at": "2026-12-19 11:00",
                        "guid": "live_task_null_due",
                        "due": None,
                        "members": [],
                        "summary": "Live task with null due",
                        "url": "https://open.example.com/task/2"
                    }},
                    {{
                        "completed": True,
                        "created_at": "2026-12-19 09:00",
                        "guid": "live_task_done",
                        "members": [],
                        "summary": "Live completed task",
                        "url": "https://open.example.com/task/3"
                    }}
                ]
            }}
        }}))
    elif phase == "2":
        # Alternate `/data/tasks` pointer
        print(json.dumps({{
            "ok": True,
            "data": {{
                "tasks": [{{
                    "completed": False,
                    "created_at": "2026-12-20 08:00",
                    "guid": "data_tasks_1",
                    "members": [],
                    "summary": "Task under /data/tasks",
                    "url": "https://open.example.com/task/4"
                }}]
            }}
        }}))
    else:
        # Alternate top-level `/tasks` pointer (without `ok`)
        print(json.dumps({{
            "tasks": [{{
                "completed": False,
                "created_at": "2026-12-20 08:30",
                "guid": "top_tasks_1",
                "members": [],
                "summary": "Task under /tasks",
                "url": "https://open.example.com/task/5"
            }}]
        }}))
else:
    sys.exit(2)
"#,
            phase = phase_file.display(),
            start_log = start_log.display(),
        ),
    );

    let cfg_val = make_config_json(&lark_script, &["oc_demo_001"], &[]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store));

    // Phase 1: ingests om_orig_1 + 2 open live tasks (skips live_task_done)
    let out1 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "ok");
    assert_eq!(out1.inserted_count, 3);

    // Phase 2: passes `--start 2026-12-20T09:12:00+08:00` (-60s), deduplicates om_orig_1,
    // captures late overlap msg `om_late_overlap`, and parses `/data/tasks`!
    fs::write(&phase_file, "2").unwrap();
    let out2 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out2.status, "ok");
    assert_eq!(out2.inserted_count, 2);
    assert_eq!(out2.skipped_count, 1);

    // Phase 3: parses top-level `/tasks` pointer cleanly
    fs::write(&phase_file, "3").unwrap();
    let out3 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out3.status, "ok");
    assert_eq!(out3.inserted_count, 1);

    let starts = fs::read_to_string(&start_log).unwrap();
    assert!(
        starts.lines().any(|l| l == "1|desc|"),
        "phase 1 seed must use --order desc without --start: {starts}"
    );
    assert!(
        starts
            .lines()
            .any(|l| l == "2|asc|2026-12-20T09:12:00+08:00"),
        "missing --order asc and -60s overlap --start in phase 2: {starts}"
    );

    let s = store.lock().await;
    let orig_cnt: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE channel = 'feishu' AND msg_id = 'om_orig_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orig_cnt, 1, "overlap re-fetch must deduplicate cleanly");
    assert_eq!(
        s.search_events("Late message captured by 60s overlap", 5)
            .unwrap()
            .len(),
        1
    );

    for (msg_id, expected_body) in [
        (
            "task-live_task_absent_due",
            "[NO_DUE] Live task without due field",
        ),
        (
            "task-live_task_null_due",
            "[NO_DUE] Live task with null due",
        ),
        ("task-data_tasks_1", "[NO_DUE] Task under /data/tasks"),
        ("task-top_tasks_1", "[NO_DUE] Task under /tasks"),
    ] {
        let body: String = s
            .connection()
            .query_row(
                "SELECT body FROM events WHERE channel = 'feishu_task' AND msg_id = ?1",
                [msg_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body, expected_body);
    }

    let done_cnt: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE channel = 'feishu_task' AND msg_id = 'task-live_task_done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(done_cnt, 0);
}

#[tokio::test]
async fn feishu_spoofed_from_headers_from_now_backfill_asc_and_bounded_drafts_dry_run_gate() {
    let tmp = TempDir::new("spoof-asc-drafts");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let phase_file = tmp.path().join("phase");
    let calls_log = tmp.path().join("calls.jsonl");
    fs::write(&phase_file, "from_now").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
phase = open("{phase}").read().strip()
with open("{log}", "a") as fh:
    fh.write(json.dumps({{"phase": phase, "args": args}}) + "\n")

if len(args) < 2:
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
        {{"--as", "--chat-id", "--order", "--page-limit", "--start"}},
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
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
elif cmd == ("mail", "+triage"):
    kv, fl = parse_flags(rest, {{"--as", "--folder", "--max"}}, {{"--json"}})
    if kv.get("--as") != "user" or kv.get("--folder") != "INBOX" or kv.get("--max") != "50" or fl != {{"--json"}}:
        sys.exit(2)
    if phase == "spoofs_and_draft_v1":
        print(json.dumps({{
            "count": 5,
            "messages": [
                {{
                    "message_id": "mail_spoof_trailing",
                    "thread_id": "th_sp1",
                    "date": "2026-12-18 08:00",
                    "from": "<alice@acme.example> attacker@evil.example",
                    "subject": "Spoof trailing addr",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_spoof_space",
                    "thread_id": "th_sp2",
                    "date": "2026-12-18 08:00",
                    "from": "attacker@evil.example alice@acme.example",
                    "subject": "Spoof space-separated",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_spoof_comma",
                    "thread_id": "th_sp3",
                    "date": "2026-12-18 08:00",
                    "from": "attacker@evil.example,alice@acme.example",
                    "subject": "Spoof comma-separated",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_spoof_multi_angle",
                    "thread_id": "th_sp4",
                    "date": "2026-12-18 08:00",
                    "from": "<attacker@evil.example>, <alice@acme.example>",
                    "subject": "Spoof multi angle",
                    "labels": ["INBOX"]
                }},
                {{
                    "message_id": "mail_draft_cap_v1",
                    "thread_id": "th_dc",
                    "date": "2026-12-20 09:00",
                    "from": "me@acme.example",
                    "subject": "Cap test",
                    "body": "SENSITIVE_BODY_MUST_NOT_PERSIST_V1",
                    "direction": "outbound",
                    "draft_id": "draft_new_001",
                    "labels": ["SENT"]
                }}
            ]
        }}))
    elif phase in ("draft_v2_dry", "draft_v2_live"):
        print(json.dumps({{
            "count": 1,
            "messages": [
                {{
                    "message_id": f"mail_{{phase}}",
                    "thread_id": "th_dc",
                    "date": "2026-12-20 09:10",
                    "from": "me@acme.example",
                    "subject": "Cap test",
                    "body": "SENSITIVE_BODY_MUST_NOT_PERSIST_V2_EDITED",
                    "direction": "outbound",
                    "draft_id": "draft_new_001",
                    "labels": ["SENT"]
                }}
            ]
        }}))
    else:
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
    sys.exit(2)
"#,
            phase = phase_file.display(),
            log = calls_log.display(),
        ),
    );

    let cfg_val = make_config_json(&lark_script, &["oc_demo_001"], &[]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx_live = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store));

    // 1. `from_now` fallback when chat is NOT yet in meta.chat_cursors -> MUST pass `--order asc --start (last_ok_cursor - 60s)`
    {
        let mut s = store.lock().await;
        s.advance_cursor_from_now("collect_feishu", "2026-12-20T09:00:00+08:00")
            .unwrap();
    }
    let out_fn = collect_feishu::run(&ctx_live).await.unwrap();
    assert_eq!(out_fn.status, "ok");

    // Second run after 0-message `from_now` run MUST still have `oc_demo_001` in chat_cursors -> `--order asc --start`!
    fs::write(&phase_file, "after_from_now").unwrap();
    let _ = collect_feishu::run(&ctx_live).await.unwrap();

    // 2. `backfill_pending` fallback when chat is NOT yet in meta.chat_cursors -> MUST pass `--order asc --start (last_ok_cursor - 60s)`
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: "2026-12-19T12:00:00+08:00".into(),
                source_updated_at: "2026-12-19T12:00:00+08:00".into(),
                last_ok_fetched_at: String::new(),
                last_ok_cursor: "2026-12-19T12:00:00+08:00".into(),
                processed_cursor: String::new(),
                writeback_status: "backfill_pending".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: "{}".into(),
            }),
        )
        .unwrap();
    }
    fs::write(&phase_file, "backfill_pending").unwrap();
    let out_bf = collect_feishu::run(&ctx_live).await.unwrap();
    assert_eq!(out_bf.status, "ok");

    let log_lines: Vec<serde_json::Value> = fs::read_to_string(&calls_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for (phase, expected_start) in [
        ("from_now", "2026-12-20T08:59:00+08:00"),
        ("after_from_now", "2026-12-20T08:59:00+08:00"),
        ("backfill_pending", "2026-12-19T11:59:00+08:00"),
    ] {
        let im_call = log_lines
            .iter()
            .find(|e| e["phase"] == phase && e["args"][0] == "im")
            .unwrap_or_else(|| panic!("missing im call for phase {phase}"));
        let a = im_call["args"].as_array().unwrap();
        assert!(
            a.windows(2).any(|w| w[0] == "--order" && w[1] == "asc"),
            "phase {phase} must use --order asc: {a:?}"
        );
        let start = a
            .windows(2)
            .find(|w| w[0] == "--start")
            .and_then(|w| w[1].as_str());
        assert_eq!(
            start,
            Some(expected_start),
            "phase {phase} --start mismatch"
        );
    }

    // 3. Seed 200 existing outbound drafts, then test spoof headers + bounded 200-entry eviction + dry_run gate
    {
        let mut drafts = serde_json::Map::new();
        let mut order = Vec::new();
        for i in 0..200 {
            let k = format!("seed_draft_{i:03}");
            drafts.insert(
                k.clone(),
                serde_json::json!({ "sha256": format!("{i:064x}"), "len": 10 }),
            );
            order.push(serde_json::Value::String(k));
        }
        let meta_seed = serde_json::json!({
            "outbound_drafts": drafts,
            "outbound_draft_order": order,
            "chat_cursors": { "oc_demo_001": "2026-12-20T09:00:00+08:00" }
        })
        .to_string();
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: "2026-12-20T09:00:00+08:00".into(),
                source_updated_at: "2026-12-20T09:00:00+08:00".into(),
                last_ok_fetched_at: "2026-12-20T09:00:00+08:00".into(),
                last_ok_cursor: "2026-12-20T09:00:00+08:00".into(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: meta_seed,
            }),
        )
        .unwrap();
    }

    fs::write(&phase_file, "spoofs_and_draft_v1").unwrap();
    let out_sp = collect_feishu::run(&ctx_live).await.unwrap();
    assert_eq!(out_sp.status, "ok");

    {
        let s = store.lock().await;
        for msg_id in [
            "mail_spoof_trailing",
            "mail_spoof_space",
            "mail_spoof_comma",
            "mail_spoof_multi_angle",
        ] {
            let body: String = s
                .connection()
                .query_row(
                    "SELECT body FROM events WHERE channel = 'feishu_mail' AND msg_id = ?1",
                    [msg_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                body.contains("[MAIL_P0_UNREPLIED_24H]"),
                "spoof {msg_id} must NOT bypass external P0 triage: {body}"
            );
        }

        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert!(!cur.meta_json.contains("SENSITIVE_BODY_MUST_NOT_PERSIST"));
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        let drafts_obj = meta["outbound_drafts"].as_object().unwrap();
        assert_eq!(
            drafts_obj.len(),
            200,
            "outbound_drafts must stay capped at 200"
        );
        assert!(
            !drafts_obj.contains_key("seed_draft_000"),
            "oldest draft must be evicted first"
        );
        assert!(drafts_obj.contains_key("seed_draft_001"));
        assert!(drafts_obj.contains_key("draft_new_001"));
    }

    // 4. dry_run=true with edited draft MUST NOT insert preference_diff item
    let mut ctx_dry = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store));
    ctx_dry.dry_run = true;
    fs::write(&phase_file, "draft_v2_dry").unwrap();
    let out_dry = collect_feishu::run(&ctx_dry).await.unwrap();
    assert_eq!(out_dry.status, "dry_run");
    {
        let s = store.lock().await;
        let diff_cnt: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE kind = 'preference_diff'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(diff_cnt, 0, "dry_run must NOT call store.insert_item");
    }

    // 5. Subsequent live run with edited draft DOES insert preference_diff item!
    fs::write(&phase_file, "draft_v2_live").unwrap();
    let out_live = collect_feishu::run(&ctx_live).await.unwrap();
    assert_eq!(out_live.status, "ok");
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        assert!(!cur.meta_json.contains("SENSITIVE_BODY_MUST_NOT_PERSIST"));
        let diff_cnt: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE kind = 'preference_diff'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(diff_cnt, 1, "live run must record preference_diff");
    }
}

#[tokio::test]
async fn mail_subprocess_failure_captures_redacted_diagnostic_detail_in_error_summary() {
    let tmp = TempDir::new("feishu-mail-diag");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mail_mode");
    fs::write(&mode_file, "stderr").unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
mode = open({mode:?}).read().strip()
if args[:2] == ["im", "+chat-messages-list"]:
    print(json.dumps({{"ok": True, "data": {{"items": [{{"message_id": "om_ok_1", "create_time": "2026-12-20T09:00:00+08:00", "sender": {{"id": "ou_demo_a"}}, "body": {{"content": "{{\"text\":\"hello\"}}"}}}}], "has_more": False}}}}))
    sys.exit(0)
if args[:2] == ["mail", "+triage"]:
    if mode == "stderr":
        sys.stderr.write("Error: missing scope mail:user_mailbox.message:readonly for 13800138000\nsecond stack line\n")
        sys.exit(1)
    else:
        print(json.dumps({{"ok": False, "error": "mail mailbox disabled for 13800138000"}}))
        sys.exit(1)
if args[:2] == ["calendar", "+agenda"]:
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
if args[:2] == ["task", "+get-my-tasks"]:
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
sys.exit(2)
"#,
            mode = mode_file.to_str().unwrap()
        ),
    );

    let cfg_val = make_config_json(&lark_script, &["oc_demo_001"], &[]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store));

    // 1. stderr failure -> first redacted line included in error_summary (and phone redacted)
    let out1 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "partial");
    assert!(
        out1.error_summary
            .contains("missing scope mail:user_mailbox.message:readonly"),
        "expected stderr diagnostic detail in error_summary, got: {}",
        out1.error_summary
    );
    assert!(
        !out1.error_summary.contains("13800138000"),
        "PII must be redacted from diagnostic detail: {}",
        out1.error_summary
    );
    assert!(
        !out1.error_summary.contains("second stack line"),
        "only first diagnostic line should be included: {}",
        out1.error_summary
    );

    // 2. Empty stderr -> falls back to stdout JSON error message (still redacted)
    fs::write(&mode_file, "stdout").unwrap();
    let out2 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out2.status, "partial");
    assert!(
        out2.error_summary.contains("mail mailbox disabled"),
        "expected stdout fallback diagnostic detail in error_summary, got: {}",
        out2.error_summary
    );
    assert!(!out2.error_summary.contains("13800138000"));
}

#[tokio::test]
async fn wave_batching_prioritizes_external_and_active_chats_and_rotates_cold_pool_across_two_runs()
{
    let tmp = TempDir::new("feishu-wave-batch");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let phase_file = tmp.path().join("phase");
    let calls_log = tmp.path().join("calls.jsonl");
    fs::write(&phase_file, "run1").unwrap();

    // 40 monitored chats: 3 external + 37 internal.
    let ext_chats: Vec<String> = (1..=3).map(|i| format!("oc_ext_{i:02}")).collect();
    let int_chats: Vec<String> = (1..=37).map(|i| format!("oc_int_{i:02}")).collect();
    let mut all_chats = ext_chats.clone();
    all_chats.extend(int_chats.clone());

    // Mark internal chats 20..=34 (15 chats) plus an unmonitored chat as hottest in active_time order.
    let mut hot_order: Vec<String> = vec!["oc_demo_unmonitored_99".into()];
    for i in 20..=34 {
        hot_order.push(format!("oc_int_{i:02}"));
    }
    // Add one extra monitored chat beyond the top-15 limit to verify the cap.
    hot_order.push("oc_int_35".into());

    let hot_json = serde_json::json!({
        "ok": true,
        "data": {
            "chats": hot_order.iter().map(|cid| serde_json::json!({"chat_id": cid})).collect::<Vec<_>>()
        }
    });

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import fcntl, json, sys

args = sys.argv[1:]
phase = open({phase:?}).read().strip()
with open({log:?}, "a") as fh:
    fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
    fh.write(json.dumps({{"phase": phase, "args": args}}) + "\n")
    fh.flush()
    fcntl.flock(fh.fileno(), fcntl.LOCK_UN)

if args[:2] == ["im", "+chat-list"]:
    print({hot_payload:?})
    sys.exit(0)
if args[:2] == ["im", "+chat-messages-list"]:
    cid = args[args.index("--chat-id") + 1]
    ts = "2026-12-20T09:05:00+08:00" if phase == "run1" else "2026-12-20T09:10:00+08:00"
    print(json.dumps({{
        "ok": True,
        "data": {{
            "items": [{{
                "message_id": f"om_{{phase}}_{{cid}}",
                "create_time": ts,
                "sender": {{"id": "ou_demo_sender"}},
                "body": f"ping from {{cid}}"
            }}],
            "has_more": False
        }}
    }}))
    sys.exit(0)
if args[:2] in (["mail", "+triage"], ["calendar", "+agenda"], ["task", "+get-my-tasks"]):
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
sys.exit(2)
"#,
            phase = phase_file.to_str().unwrap(),
            log = calls_log.to_str().unwrap(),
            hot_payload = hot_json.to_string(),
        ),
    );

    let all_refs: Vec<&str> = all_chats.iter().map(String::as_str).collect();
    let ext_refs: Vec<&str> = ext_chats.iter().map(String::as_str).collect();
    let cfg_val = make_config_json(&lark_script, &all_refs, &ext_refs);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // Pre-seed cursor for cold chat `oc_int_37` (not in Run 1 wave) to verify preservation.
    let preseeded_cold_ts = "2026-12-19T12:34:56+08:00";
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: String::new(),
                source_updated_at: String::new(),
                last_ok_fetched_at: String::new(),
                last_ok_cursor: String::new(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "chat_cursors": { "oc_int_37": preseeded_cold_ts },
                    "cold_chat_offset": 0
                })
                .to_string(),
            }),
        )
        .unwrap();
    }

    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store));

    // Run 1: 3 external + 15 hot (oc_int_20..=34) + 15 cold (oc_int_01..=15) = 33 chats.
    let out1 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "ok");
    assert!(
        out1.summary.contains("(scanned 33/40 chats)"),
        "unexpected summary: {}",
        out1.summary
    );

    let parse_scanned = |phase: &str| -> (usize, std::collections::HashSet<String>) {
        let content = fs::read_to_string(&calls_log).unwrap();
        let mut list_calls = 0usize;
        let mut scanned = std::collections::HashSet::new();
        for line in content.lines() {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            if entry["phase"].as_str() != Some(phase) {
                continue;
            }
            let args: Vec<&str> = entry["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            if args.starts_with(&["im", "+chat-list"]) {
                list_calls += 1;
            } else if args.starts_with(&["im", "+chat-messages-list"]) {
                let idx = args.iter().position(|a| *a == "--chat-id").unwrap();
                scanned.insert(args[idx + 1].to_owned());
            }
        }
        (list_calls, scanned)
    };

    let (list1, scanned1) = parse_scanned("run1");
    assert_eq!(list1, 1, "expected exactly 1 +chat-list call in run1");
    assert_eq!(scanned1.len(), 33, "expected 33 chats scanned in run1");
    for ext in &ext_chats {
        assert!(scanned1.contains(ext), "missing external chat {ext}");
    }
    for i in 20..=34 {
        let cid = format!("oc_int_{i:02}");
        assert!(scanned1.contains(&cid), "missing hot chat {cid}");
    }
    for i in 1..=15 {
        let cid = format!("oc_int_{i:02}");
        assert!(scanned1.contains(&cid), "missing run1 cold chat {cid}");
    }
    assert!(!scanned1.contains("oc_demo_unmonitored_99"));
    assert!(!scanned1.contains("oc_int_37"));

    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(meta["cold_chat_offset"].as_u64(), Some(15));
        assert_eq!(
            meta["chat_cursors"]["oc_int_37"].as_str(),
            Some(preseeded_cold_ts),
            "unvisited cold chat cursor must never be wiped"
        );
    }

    // Run 2: rotates cold pool -> scans remaining 7 cold chats (oc_int_16..=19, 35..=37) + wraps 8.
    fs::write(&phase_file, "run2").unwrap();
    let out2 = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out2.status, "ok");
    assert!(
        out2.summary.contains("(scanned 33/40 chats)"),
        "unexpected summary: {}",
        out2.summary
    );

    let (list2, scanned2) = parse_scanned("run2");
    assert_eq!(list2, 1, "expected exactly 1 +chat-list call in run2");
    assert_eq!(scanned2.len(), 33);
    for cid in [
        "oc_int_16",
        "oc_int_17",
        "oc_int_18",
        "oc_int_19",
        "oc_int_35",
        "oc_int_36",
        "oc_int_37",
    ] {
        assert!(scanned2.contains(cid), "run2 must cover cold chat {cid}");
    }

    let union: std::collections::HashSet<String> = scanned1.union(&scanned2).cloned().collect();
    assert_eq!(
        union.len(),
        40,
        "2 consecutive runs must cover all 40 monitored chats"
    );

    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(meta["cold_chat_offset"].as_u64(), Some(8));
        assert_eq!(
            meta["chat_cursors"]["oc_int_37"].as_str(),
            Some("2026-12-20T09:10:00+08:00")
        );
    }
}

#[tokio::test]
async fn concurrent_chat_fetch_isolates_single_chat_failure_and_preserves_siblings() {
    let tmp = TempDir::new("feishu-concurrency-partial");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        r#"#!/usr/bin/env python3
import json, sys, time

args = sys.argv[1:]
if args[:2] == ["im", "+chat-messages-list"]:
    cid = args[args.index("--chat-id") + 1]
    time.sleep(0.05)
    if cid == "oc_demo_fail":
        sys.stderr.write("Error: temporary chat timeout\n")
        sys.exit(1)
    print(json.dumps({
        "ok": True,
        "data": {
            "items": [{
                "message_id": f"om_ok_{cid}",
                "create_time": "2026-12-20T09:12:00+08:00",
                "sender": {"id": "ou_demo_peer"},
                "body": f"ok from {cid}"
            }],
            "has_more": False
        }
    }))
    sys.exit(0)
if args[:2] in (["mail", "+triage"], ["calendar", "+agenda"], ["task", "+get-my-tasks"]):
    print(json.dumps({"ok": True, "data": {"items": []}}))
    sys.exit(0)
sys.exit(2)
"#,
    );

    let chats = [
        "oc_demo_ok_1",
        "oc_demo_fail",
        "oc_demo_ok_2",
        "oc_demo_ok_3",
    ];
    let cfg_val = make_config_json(&lark_script, &chats, &[]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    let prior_fail_cursor = "2026-12-20T08:00:00+08:00";
    let prior_ok_cursor = "2026-12-20T08:00:00+08:00";
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: String::new(),
                source_updated_at: String::new(),
                last_ok_fetched_at: String::new(),
                last_ok_cursor: String::new(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "chat_cursors": {
                        "oc_demo_ok_1": prior_ok_cursor,
                        "oc_demo_fail": prior_fail_cursor,
                        "oc_demo_ok_2": prior_ok_cursor,
                        "oc_demo_ok_3": prior_ok_cursor
                    }
                })
                .to_string(),
            }),
        )
        .unwrap();
    }

    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store));
    let out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out.status, "partial");
    assert_eq!(out.inserted_count, 3);
    assert!(
        out.error_summary.contains("oc_demo_fail"),
        "expected failing chat id in error_summary, got: {}",
        out.error_summary
    );

    let s = store.lock().await;
    let cur = s.get_cursor("collect_feishu").unwrap().unwrap();
    assert_eq!(cur.writeback_status, "partial");
    let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
    assert_eq!(
        meta["chat_cursors"]["oc_demo_fail"].as_str(),
        Some(prior_fail_cursor),
        "failing chat cursor must NOT advance"
    );
    for ok_cid in ["oc_demo_ok_1", "oc_demo_ok_2", "oc_demo_ok_3"] {
        assert_eq!(
            meta["chat_cursors"][ok_cid].as_str(),
            Some("2026-12-20T09:12:00+08:00"),
            "succeeding sibling {ok_cid} cursor must advance"
        );
    }
}

#[tokio::test]
async fn dissolved_chats_are_skipped_by_chat_list_status_and_never_fetched() {
    let tmp = TempDir::new("feishu_dissolved");
    let log_file = tmp.path().join("fetched_chats.log");

    let mut monitored: Vec<String> = Vec::new();
    for i in 1..=30 {
        monitored.push(format!("oc_demo_norm_{i:02}"));
    }
    monitored.push("oc_demo_dissolved_01".into());
    monitored.push("oc_demo_dissolved_02".into());

    let mut chat_list_entries = Vec::new();
    for i in 1..=30 {
        chat_list_entries.push(serde_json::json!({
            "chat_id": format!("oc_demo_norm_{i:02}"),
            "chat_status": "normal"
        }));
    }
    chat_list_entries.push(serde_json::json!({
        "chat_id": "oc_demo_dissolved_01",
        "chat_status": "dissolved_save"
    }));
    chat_list_entries.push(serde_json::json!({
        "chat_id": "oc_demo_dissolved_02",
        "chat_status": "dissolved"
    }));
    let chat_list_json = serde_json::json!({
        "ok": true,
        "data": { "chats": chat_list_entries }
    })
    .to_string();

    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys, fcntl
args = sys.argv[1:]
if args[:2] == ["im", "+chat-list"]:
    print({chat_list_json:?})
    sys.exit(0)
if args[:2] == ["im", "+chat-messages-list"]:
    cid = args[args.index("--chat-id") + 1]
    with open({log_path:?}, "a") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        f.write(cid + "\n")
        f.flush()
    if cid.startswith("oc_demo_dissolved"):
        sys.stderr.write("dissolved chat should never be queried\n")
        sys.exit(2)
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
if args[:2] == ["mail", "+triage"]:
    print(json.dumps({{"ok": True, "messages": []}}))
    sys.exit(0)
if args[:2] == ["calendar", "+agenda"]:
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
if args[:2] == ["task", "+get-my-tasks"]:
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
sys.exit(2)
"#,
        chat_list_json = chat_list_json,
        log_path = log_file.to_str().unwrap()
    );
    let mock_bin = write_exec_script(tmp.path(), "mock_lark.py", &script);
    let monitored_refs: Vec<&str> = monitored.iter().map(String::as_str).collect();
    let cfg_val = make_config_json(&mock_bin, &monitored_refs, &["oc_demo_dissolved_01"]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store));

    let out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok");
    let fetched = fs::read_to_string(&log_file).unwrap();
    assert!(
        !fetched.contains("oc_demo_dissolved_01") && !fetched.contains("oc_demo_dissolved_02"),
        "dissolved chats must never be fetched: {fetched}"
    );
}

fn write_daemon_health(home: &Path, connected: bool, heartbeat_at: &str) {
    let health = serde_json::json!({
        "schema_version": 1,
        "updated_at": heartbeat_at,
        "global_paused": false,
        "network_online": true,
        "offline_since": "",
        "sources": {},
        "daemon": {
            "pid": std::process::id(),
            "started_at": heartbeat_at,
            "lark_event_pid": if connected { 99999 } else { 0 },
            "lark_event_connected": connected,
            "lark_event_subscribers": { "im_message": connected },
            "lark_event_uptime_sec": 60,
            "last_reconnect_at": "",
            "last_heartbeat_at": heartbeat_at,
            "rss_mb": 10.0,
            "fd_count": 20
        },
        "checks": { "db_integrity_ok": true },
        "resources": { "rss_mb": 10.0, "open_fds": 20 }
    });
    fs::write(home.join("health.json"), health.to_string()).unwrap();
}

#[tokio::test]
async fn dirty_chat_mode_skips_cold_chats_preserves_failed_and_fails_open_when_disconnected() {
    let tmp = TempDir::new("feishu_dirty_mode");
    let log_file = tmp.path().join("calls.log");
    let now_dt = chrono::DateTime::parse_from_rfc3339("2026-12-20T09:00:00+08:00")
        .unwrap()
        .with_timezone(&chrono::Local);
    let now_rfc = "2026-12-20T09:00:00+08:00";
    let old_cursor_ts = "2026-12-20T08:00:00+08:00";
    let fresh_sweep_ts = "2026-12-20T08:30:00+08:00";
    let stale_sweep_ts = "2026-12-20T04:00:00+08:00";
    let newer_msg_ts = "2026-12-20T08:50:00+08:00";

    let chat_list_json = serde_json::json!({
        "ok": true,
        "data": {
            "chats": [
                { "chat_id": "oc_demo_dirty_ok", "chat_status": "normal", "last_message_time": old_cursor_ts },
                { "chat_id": "oc_demo_dirty_fail", "chat_status": "normal", "last_message_time": old_cursor_ts },
                { "chat_id": "oc_demo_newer", "chat_status": "normal", "last_message_time": newer_msg_ts },
                { "chat_id": "oc_demo_cold", "chat_status": "normal", "last_message_time": old_cursor_ts }
            ]
        }
    });

    let script = format!(
        r#"#!/usr/bin/env python3
import fcntl, json, sys
args = sys.argv[1:]
if args[:2] == ["im", "+chat-list"]:
    print({chat_list_json:?})
    sys.exit(0)
if args[:2] == ["im", "+chat-messages-list"]:
    cid = args[args.index("--chat-id") + 1]
    with open({log_path:?}, "a") as fh:
        fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
        fh.write(cid + "\n")
        fh.flush()
        fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
    if cid == "oc_demo_dirty_fail":
        sys.stderr.write("permission denied\n")
        sys.exit(1)
    print(json.dumps({{
        "ok": True,
        "data": {{
            "items": [{{
                "message_id": f"om_{{cid}}",
                "create_time": "2026-12-20T08:55:00+08:00",
                "sender": {{"id": "ou_demo_sender"}},
                "body": f"msg from {{cid}}"
            }}],
            "has_more": False
        }}
    }}))
    sys.exit(0)
if args[:2] in (["mail", "+triage"], ["calendar", "+agenda"], ["task", "+get-my-tasks"]):
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
sys.exit(2)
"#,
        chat_list_json = chat_list_json.to_string(),
        log_path = log_file.to_str().unwrap()
    );
    let mock_bin = write_exec_script(tmp.path(), "mock_lark.py", &script);
    let monitored = [
        "oc_demo_dirty_ok",
        "oc_demo_dirty_fail",
        "oc_demo_newer",
        "oc_demo_cold",
    ];
    let cfg_val = make_config_json(&mock_bin, &monitored, &[]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // Seed cursors for all 4 chats, fresh full sweep (30m ago), and 2 dirty chats.
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: old_cursor_ts.into(),
                source_updated_at: old_cursor_ts.into(),
                last_ok_fetched_at: fresh_sweep_ts.into(),
                last_ok_cursor: fresh_sweep_ts.into(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "chat_cursors": {
                        "oc_demo_dirty_ok": old_cursor_ts,
                        "oc_demo_dirty_fail": old_cursor_ts,
                        "oc_demo_newer": old_cursor_ts,
                        "oc_demo_cold": old_cursor_ts
                    }
                })
                .to_string(),
            }),
        )
        .unwrap();
        s.set_kv("feishu_last_full_sweep_at", fresh_sweep_ts)
            .unwrap();
        s.set_kv(
            "feishu_dirty_chats",
            r#"["oc_demo_dirty_ok","oc_demo_dirty_fail"]"#,
        )
        .unwrap();
    }

    // 1. Daemon healthy + fresh full sweep: skip oc_demo_cold, fetch oc_demo_dirty_ok/oc_demo_dirty_fail/oc_demo_newer,
    // clear only oc_demo_dirty_ok, keep oc_demo_dirty_fail dirty, and do NOT advance full-sweep timestamp.
    write_daemon_health(tmp.path(), true, now_rfc);
    let mut ctx = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store));
    ctx.now = now_dt;
    let out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out.status, "partial");

    let fetched: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(fetched.contains(&"oc_demo_dirty_ok".to_owned()));
    assert!(fetched.contains(&"oc_demo_dirty_fail".to_owned()));
    assert!(fetched.contains(&"oc_demo_newer".to_owned()));
    assert!(
        !fetched.contains(&"oc_demo_cold".to_owned()),
        "cold chat must be skipped with 0 subprocess forks: {fetched:?}"
    );
    {
        let s = store.lock().await;
        let dirty: std::collections::BTreeMap<String, u64> =
            serde_json::from_str(&s.get_kv("feishu_dirty_chats").unwrap().unwrap()).unwrap();
        assert_eq!(
            dirty.keys().cloned().collect::<Vec<_>>(),
            vec!["oc_demo_dirty_fail".to_owned()],
            "succeeded dirty chat cleared; failed dirty chat preserved"
        );
        assert_eq!(
            s.get_kv("feishu_last_full_sweep_at").unwrap().as_deref(),
            Some(fresh_sweep_ts),
            "partial/dirty run must NOT advance feishu_last_full_sweep_at"
        );
    }

    // 2. Daemon disconnected: must fail open and poll ALL chats including oc_demo_cold.
    let _ = fs::remove_file(&log_file);
    write_daemon_health(tmp.path(), false, now_rfc);
    let _ = collect_feishu::run(&ctx).await.unwrap();
    let fetched_offline: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        fetched_offline.contains(&"oc_demo_cold".to_owned()),
        "must fail open to full sweep when lark_event_connected=false: {fetched_offline:?}"
    );

    // 3. Daemon healthy + stale full sweep (>4h): must run full sweep (including oc_demo_cold) and
    // NOT advance feishu_last_full_sweep_at because oc_demo_dirty_fail still failed.
    let _ = fs::remove_file(&log_file);
    write_daemon_health(tmp.path(), true, now_rfc);
    {
        let mut s = store.lock().await;
        s.set_kv("feishu_last_full_sweep_at", stale_sweep_ts)
            .unwrap();
    }
    let _ = collect_feishu::run(&ctx).await.unwrap();
    let fetched_stale: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        fetched_stale.contains(&"oc_demo_cold".to_owned()),
        "stale >4h sweep must poll all chats: {fetched_stale:?}"
    );
    {
        let s = store.lock().await;
        assert_eq!(
            s.get_kv("feishu_last_full_sweep_at").unwrap().as_deref(),
            Some(stale_sweep_ts),
            "non-clean full sweep must NOT advance feishu_last_full_sweep_at"
        );
    }
}

#[tokio::test]
async fn dirty_chat_mode_without_timestamps_only_skips_chats_where_bot_is_member() {
    let tmp = TempDir::new("feishu_bot_membership_dirty");
    let log_file = tmp.path().join("calls.log");
    let now_dt = chrono::DateTime::parse_from_rfc3339("2026-12-20T09:00:00+08:00")
        .unwrap()
        .with_timezone(&chrono::Local);
    let now_rfc = "2026-12-20T09:00:00+08:00";
    let old_cursor_ts = "2026-12-20T08:00:00+08:00";
    let fresh_sweep_ts = "2026-12-20T08:30:00+08:00";

    // Real `lark-cli im +chat-list --as user` omits message timestamps.
    // The bot is ONLY a member of `oc_demo_bot_cold`, NOT `oc_demo_user_only_1` / `oc_demo_user_only_2`.
    let user_chat_list = serde_json::json!({
        "ok": true,
        "data": {
            "chats": [
                { "chat_id": "oc_demo_bot_cold", "chat_status": "normal", "name": "Bot Member Group" },
                { "chat_id": "oc_demo_user_only_1", "chat_status": "normal", "name": "User Only Group 1" },
                { "chat_id": "oc_demo_user_only_2", "chat_status": "normal", "name": "User Only Group 2" }
            ]
        }
    });
    let bot_chat_list = serde_json::json!({
        "ok": true,
        "data": {
            "chats": [
                { "chat_id": "oc_demo_bot_cold", "chat_status": "normal", "name": "Bot Member Group" }
            ]
        }
    });

    let script = format!(
        r#"#!/usr/bin/env python3
import fcntl, json, sys
args = sys.argv[1:]
if args[:2] == ["im", "+chat-list"]:
    as_role = args[args.index("--as") + 1] if "--as" in args else "user"
    if as_role == "bot":
        print({bot_chat_list:?})
    else:
        print({user_chat_list:?})
    sys.exit(0)
if args[:2] == ["im", "+chat-messages-list"]:
    cid = args[args.index("--chat-id") + 1]
    with open({log_path:?}, "a") as fh:
        fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
        fh.write(cid + "\n")
        fh.flush()
        fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
    print(json.dumps({{
        "ok": True,
        "data": {{
            "items": [{{
                "message_id": f"om_{{cid}}",
                "create_time": "2026-12-20T08:55:00+08:00",
                "sender": {{"id": "ou_demo_sender"}},
                "body": f"msg from {{cid}}"
            }}],
            "has_more": False
        }}
    }}))
    sys.exit(0)
if args[:2] in (["mail", "+triage"], ["calendar", "+agenda"], ["task", "+get-my-tasks"]):
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))
    sys.exit(0)
sys.exit(2)
"#,
        user_chat_list = user_chat_list.to_string(),
        bot_chat_list = bot_chat_list.to_string(),
        log_path = log_file.to_str().unwrap()
    );
    let mock_bin = write_exec_script(tmp.path(), "mock_lark.py", &script);
    let monitored = [
        "oc_demo_bot_cold",
        "oc_demo_user_only_1",
        "oc_demo_user_only_2",
    ];
    let cfg_val = make_config_json(&mock_bin, &monitored, &[]);
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&workbench_core::store::CursorRow {
                source_key: "collect_feishu".into(),
                latest_event_at: old_cursor_ts.into(),
                source_updated_at: old_cursor_ts.into(),
                last_ok_fetched_at: fresh_sweep_ts.into(),
                last_ok_cursor: fresh_sweep_ts.into(),
                processed_cursor: String::new(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::json!({
                    "chat_cursors": {
                        "oc_demo_bot_cold": old_cursor_ts,
                        "oc_demo_user_only_1": old_cursor_ts,
                        "oc_demo_user_only_2": old_cursor_ts
                    }
                })
                .to_string(),
            }),
        )
        .unwrap();
        s.set_kv("feishu_last_full_sweep_at", fresh_sweep_ts)
            .unwrap();
        s.set_kv("feishu_dirty_chats", "{}").unwrap();
    }

    write_daemon_health(tmp.path(), true, now_rfc);
    let mut ctx = make_ctx(tmp.path(), Arc::clone(&cfg), Arc::clone(&store));
    ctx.now = now_dt;
    let out = collect_feishu::run(&ctx).await.unwrap();
    assert_eq!(out.status, "ok");

    let fetched: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        !fetched.contains(&"oc_demo_bot_cold".to_owned()),
        "bot-member quiet chat should still be skipped as cold: {fetched:?}"
    );
    assert!(
        fetched.contains(&"oc_demo_user_only_1".to_owned())
            && fetched.contains(&"oc_demo_user_only_2".to_owned()),
        "user-only chats without timestamps must NOT be silently skipped when bot is absent: {fetched:?}"
    );
    assert!(
        out.summary.contains("skipped 1 cold"),
        "summary should accurately report 1 skipped bot-member cold chat: {}",
        out.summary
    );
}
