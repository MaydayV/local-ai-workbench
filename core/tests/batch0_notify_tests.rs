#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use workbench_core::config::Config;
use workbench_core::notify::{
    patch_feishu_card, reap_stale_sending, send_feishu_card, NotifyDispatcher, NotifyOutcome,
    NotifyRequest,
};
use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::rusqlite::params;
use workbench_core::store::Store;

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
            "wb-b01-{prefix}-{}-{nanos}-{seq}",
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
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    p
}

/// Strict Python mock for `lark-cli` validating exact live CLI subcommands, required flags,
/// `--idempotency-key` <= 50 ASCII chars, JSON payload schema, and exiting 2 on any fabricated
/// command (`im messages create`) or unknown/missing flag.
fn write_strict_lark_mock(dir: &Path, mode_file: &Path, call_log: &Path) -> PathBuf {
    let script = format!(
        r#"#!/usr/bin/env python3
import json
import os
import sys
import time

MODE_FILE = {mode_file:?}
CALL_LOG = {call_log:?}

def fail_contract(msg: str) -> None:
    sys.stderr.write(f"contract violation: {{msg}}\n")
    sys.exit(2)

args = sys.argv[1:]
if len(args) < 2:
    fail_contract(f"too few args: {{args}}")

mode = "ok"
if os.path.exists(MODE_FILE):
    mode = open(MODE_FILE, "r", encoding="utf-8").read().strip() or "ok"

def parse_flags(rest, value_flags, bool_flags):
    vals = {{}}
    bools = set()
    i = 0
    while i < len(rest):
        tok = rest[i]
        if tok in bool_flags:
            if tok in bools:
                fail_contract(f"duplicate flag: {{tok}}")
            bools.add(tok)
            i += 1
        elif tok in value_flags:
            if tok in vals:
                fail_contract(f"duplicate flag: {{tok}}")
            if i + 1 >= len(rest):
                fail_contract(f"missing value for flag: {{tok}}")
            vals[tok] = rest[i + 1]
            i += 2
        else:
            fail_contract(f"unexpected flag/arg: {{tok}}")
    return vals, bools

if args[:2] == ["im", "+messages-send"]:
    vals, bools = parse_flags(
        args[2:],
        {{"--as", "--user-id", "--msg-type", "--content", "--idempotency-key"}},
        {{"--json"}},
    )
    if "--json" not in bools:
        fail_contract("--json is required")
    if vals.get("--as") != "bot":
        fail_contract(f"--as must be bot, got {{vals.get('--as')!r}}")
    if not vals.get("--user-id"):
        fail_contract("--user-id is required")
    idem = vals.get("--idempotency-key", "")
    if not idem or len(idem) > 50 or not idem.isascii():
        fail_contract(f"invalid --idempotency-key: {{idem!r}}")

    msg_type = vals.get("--msg-type")
    if msg_type not in ("text", "interactive") or "--content" not in vals:
        fail_contract("must pass --msg-type (text|interactive) and --content <json>")
    raw_content = vals["--content"]
    if not raw_content.startswith("{{"):
        fail_contract("--content must start with '{{' JSON object")
    try:
        content_obj = json.loads(raw_content)
    except Exception as exc:
        fail_contract(f"--content must be valid JSON: {{exc}}")
    if not isinstance(content_obj, dict):
        fail_contract("--content JSON must be an object")
    if msg_type == "text":
        if set(content_obj.keys()) != {{"text"}} or not isinstance(content_obj.get("text"), str):
            fail_contract(f"text --content must be {{'text': str}}, got {{content_obj!r}}")

    with open(CALL_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({{"cmd": "im +messages-send", "vals": vals}}) + "\n")

    if mode == "fail":
        sys.stderr.write("error: auth token rejected\n")
        sys.exit(1)
    elif mode == "eof":
        sys.stderr.write("Post \"https://open.feishu.cn/open-apis/im/v1/messages\": unexpected EOF\n")
        sys.exit(1)
    elif mode == "gateway_timeout_504":
        sys.stderr.write("HTTP 504 Gateway Timeout from open.feishu.cn\n")
        sys.exit(1)
    elif mode == "sleep":
        time.sleep(5)
        print(json.dumps({{"ok": True, "data": {{"message_id": "om_late_001"}}}}))
    elif mode.startswith("wait_then_fail:"):
        _, started_path, release_path = mode.split(":", 2)
        with open(started_path, "w", encoding="utf-8") as sf:
            sf.write("started\n")
        deadline = time.time() + 10.0
        while not os.path.exists(release_path) and time.time() < deadline:
            time.sleep(0.02)
        sys.stderr.write("error: auth token rejected after reap\n")
        sys.exit(1)
    elif mode == "truncated_json":
        sys.stdout.write('{{"ok":true,"data":{{"message_id":')
        sys.stdout.flush()
    elif mode == "code_zero_top_id":
        print(json.dumps({{"code": 0, "message_id": "om_top_002"}}))
    elif mode == "ok_false":
        print(json.dumps({{"ok": False, "data": {{"message_id": "om_should_reject"}}}}))
    elif mode == "code_nonzero":
        print(json.dumps({{"code": 230001, "data": {{"message_id": "om_should_reject"}}}}))
    elif mode == "missing_msg_id":
        print(json.dumps({{"ok": True, "data": {{}}}}))
    else:
        print(json.dumps({{"ok": True, "data": {{"message_id": "om_demo_001"}}}}))

elif args[:3] == ["im", "messages", "patch"]:
    vals, bools = parse_flags(
        args[3:],
        {{"--as", "--message-id", "--data"}},
        {{"--json"}},
    )
    if "--json" not in bools:
        fail_contract("--json is required for patch")
    if vals.get("--as") != "bot":
        fail_contract("--as must be bot for patch")
    if not vals.get("--message-id"):
        fail_contract("--message-id is required for patch")
    if "--data" not in vals:
        fail_contract("--data is required for patch")
    try:
        outer = json.loads(vals["--data"])
    except Exception as exc:
        fail_contract(f"--data must be valid JSON: {{exc}}")
    if not isinstance(outer, dict) or not isinstance(outer.get("content"), str):
        fail_contract("--data must be JSON object with string 'content'")
    try:
        inner = json.loads(outer["content"])
    except Exception as exc:
        fail_contract(f"--data.content must be JSON string: {{exc}}")
    if not isinstance(inner, dict):
        fail_contract("--data.content must parse to JSON object")

    with open(CALL_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({{"cmd": "im messages patch", "vals": vals}}) + "\n")

    if mode == "fail":
        sys.stderr.write("patch failed\n")
        sys.exit(1)
    elif mode == "ok_false":
        print(json.dumps({{"ok": False, "error": "rejected"}}))
    elif mode == "code_nonzero":
        print(json.dumps({{"code": 99991663, "msg": "invalid token"}}))
    elif mode == "code_zero_top_id":
        print(json.dumps({{"code": 0}}))
    else:
        print(json.dumps({{"ok": True}}))

else:
    fail_contract(f"fabricated or unsupported subcommand: {{args}}")
"#,
        mode_file = mode_file.display().to_string(),
        call_log = call_log.display().to_string(),
    );
    write_exec_script(dir, "strict_lark_cli.py", &script)
}

fn write_mock_helper(dir: &Path, helper_log: &Path) -> PathBuf {
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
        helper_log.display()
    );
    write_exec_script(dir, "mock_helper.sh", &script)
}

fn make_config(home: &Path, lark_bin: &Path, helper_bin: &Path) -> Config {
    let cfg_val = serde_json::json!({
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
            "default_model": "gpt-4o-mini"
        },
        "tasks": {},
        "channels": {
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_001"
            },
            "integrations": {
                "lark_cli_bin": lark_bin.to_str().unwrap(),
                "swift_helper_bin": helper_bin.to_str().unwrap()
            }
        },
        "groups": {}
    });
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(&cfg_val).unwrap(),
    )
    .unwrap();
    Config::load_snapshot(home).unwrap()
}

fn count_log_lines(path: &Path) -> usize {
    if !path.exists() {
        return 0;
    }
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count()
}

#[tokio::test]
async fn test1_strict_lark_cli_contract_dm_card_and_patch() {
    let tmp = TempDir::new("contract");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    // Verify strict mock itself rejects fabricated `im messages create` with exit 2.
    let bad_out = run_command(ProcRequest {
        program: lark_bin.to_str().unwrap(),
        args: &[
            "im",
            "messages",
            "create",
            "--receive-id-type",
            "open_id",
            "--receive-id",
            "ou_demo_001",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(5),
        max_output_bytes: 64 * 1024,
    })
    .await
    .unwrap();
    assert_eq!(bad_out.exit_code, 2);

    // Verify strict mock also rejects unsafe `--text` flag with exit 2 (P0 #1).
    let text_flag_out = run_command(ProcRequest {
        program: lark_bin.to_str().unwrap(),
        args: &[
            "im",
            "+messages-send",
            "--as",
            "bot",
            "--user-id",
            "ou_demo_001",
            "--text",
            "@Cargo.toml",
            "--idempotency-key",
            "bad-text-flag",
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(5),
        max_output_bytes: 64 * 1024,
    })
    .await
    .unwrap();
    assert_eq!(text_flag_out.exit_code, 2);

    let dispatcher = NotifyDispatcher::new();
    let day = Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();

    // 1. Live text DM with >50-char + unicode dedup_key -> normalized <=50 ASCII idempotency key.
    let long_key = format!("通知-digest-{}", "a".repeat(80));
    let res_ok = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: long_key,
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "Acme Corp Alert".into(),
                body_summary: "Contact 13800138000 for status".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        res_ok,
        NotifyOutcome::Sent {
            open_message_id: "om_demo_001".into()
        }
    );

    // 2. Accept `code == 0` + top-level `/message_id`.
    fs::write(&mode_file, "code_zero_top_id").unwrap();
    let res_code0 = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "dm-code-zero".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "Code Zero".into(),
                body_summary: "Top-level message_id".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        res_code0,
        NotifyOutcome::Sent {
            open_message_id: "om_top_002".into()
        }
    );

    // 3. send_feishu_card & patch_feishu_card pass strict contract checks.
    fs::write(&mode_file, "ok").unwrap();
    let card = serde_json::json!({
        "config": { "wide_screen_mode": true },
        "header": { "title": { "tag": "plain_text", "content": "Acme Corp Approval" } },
        "elements": [{ "tag": "markdown", "content": "Review batch #1" }]
    });
    let card_msg_id = send_feishu_card(&cfg, &card, &"card-dedup-".repeat(10))
        .await
        .unwrap();
    assert_eq!(card_msg_id, "om_demo_001");

    let updated_card = serde_json::json!({
        "config": { "wide_screen_mode": true },
        "header": { "title": { "tag": "plain_text", "content": "Acme Corp Approved" } },
        "elements": [{ "tag": "markdown", "content": "Approved" }]
    });
    patch_feishu_card(&cfg, &card_msg_id, &updated_card)
        .await
        .unwrap();

    // Also accept `code == 0` for patch_feishu_card.
    fs::write(&mode_file, "code_zero_top_id").unwrap();
    patch_feishu_card(&cfg, &card_msg_id, &updated_card)
        .await
        .unwrap();

    // 4. Fail closed on `ok == false`, non-zero `code`, or missing `message_id`.
    for bad_mode in ["ok_false", "code_nonzero", "missing_msg_id"] {
        fs::write(&mode_file, bad_mode).unwrap();
        assert!(
            send_feishu_card(&cfg, &card, &format!("card-{bad_mode}"))
                .await
                .is_err(),
            "send_feishu_card must fail closed on {bad_mode}"
        );
    }
    for bad_mode in ["ok_false", "code_nonzero"] {
        fs::write(&mode_file, bad_mode).unwrap();
        assert!(
            patch_feishu_card(&cfg, "om_demo_001", &updated_card)
                .await
                .is_err(),
            "patch_feishu_card must fail closed on {bad_mode}"
        );
    }

    // Verify outbound text DM redacted the phone number before invoking lark-cli.
    let log_content = fs::read_to_string(&call_log).unwrap();
    assert!(!log_content.contains("13800138000"));
    assert!(log_content.contains("[PHONE_1]"));
}

#[tokio::test]
async fn test2_timeout_and_ambiguous_outcomes_set_uncertain_timeout_and_block_retry() {
    let tmp = TempDir::new("uncertain");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    // Seed an existing durable failure count = 1 to verify uncertain timeout does NOT reset it to 0.
    store.set_kv("notify_consecutive_failures", "1").unwrap();

    let dispatcher = NotifyDispatcher::with_send_timeout(Duration::from_millis(800));
    let day = Local.with_ymd_and_hms(2026, 12, 20, 11, 0, 0).unwrap();

    // Case A: Real subprocess timeout -> UncertainTimeout + dedup lock retained.
    fs::write(&mode_file, "sleep").unwrap();
    let out_timeout = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "timeout-key-1".into(),
                channel: "feishu".into(),
                priority: "P0".into(),
                title: "Timeout Alert".into(),
                body_summary: "May have been delivered".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(out_timeout, NotifyOutcome::UncertainTimeout);
    assert_eq!(count_log_lines(&call_log), 1);

    let st_a: String = store
        .connection()
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = 'timeout-key-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(st_a, "uncertain_timeout");

    // Durable failure count must remain "1" (not reset to 0 by uncertain outcome).
    assert_eq!(
        store.get_kv("notify_consecutive_failures").unwrap(),
        Some("1".into())
    );

    // Retry same key after network recovers -> MUST return Deduplicated and NOT invoke lark-cli!
    fs::write(&mode_file, "ok").unwrap();
    let retry_a = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "timeout-key-1".into(),
                channel: "feishu".into(),
                priority: "P0".into(),
                title: "Timeout Alert".into(),
                body_summary: "Retry must be blocked".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(retry_a, NotifyOutcome::Deduplicated);
    assert_eq!(count_log_lines(&call_log), 1);

    // Case B: Exit 0 with truncated/unparseable JSON -> UncertainTimeout + retry blocked.
    fs::write(&mode_file, "truncated_json").unwrap();
    let out_trunc = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "trunc-json-key".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "Truncated".into(),
                body_summary: "Half JSON".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(out_trunc, NotifyOutcome::UncertainTimeout);
    fs::write(&mode_file, "ok").unwrap();
    let retry_b = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "trunc-json-key".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "Truncated".into(),
                body_summary: "Retry blocked".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(retry_b, NotifyOutcome::Deduplicated);
    assert_eq!(count_log_lines(&call_log), 2);

    // Case C: Non-zero exit with stderr EOF disconnect -> UncertainTimeout + retry blocked.
    fs::write(&mode_file, "eof").unwrap();
    let out_eof = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "eof-disconnect-key".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "EOF Disconnect".into(),
                body_summary: "Post-send EOF".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(out_eof, NotifyOutcome::UncertainTimeout);
    fs::write(&mode_file, "ok").unwrap();
    let retry_c = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "eof-disconnect-key".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "EOF Disconnect".into(),
                body_summary: "Retry blocked".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(retry_c, NotifyOutcome::Deduplicated);
    assert_eq!(count_log_lines(&call_log), 3);

    let integrity = store.check_integrity().unwrap();
    assert!(integrity.sqlite_integrity_ok);
    assert!(integrity.fts_integrity_ok);
}

#[tokio::test]
async fn test3_durable_consecutive_failures_across_separate_dispatchers_triggers_fallback() {
    let tmp = TempDir::new("durable-fails");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    fs::write(&mode_file, "fail").unwrap();
    let day = Local.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();

    // Process 1 / Dispatcher instance 1 -> 1st failure persists "1", no fallback yet.
    {
        let d1 = NotifyDispatcher::new();
        let o1 = d1
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: "fail-proc-1".into(),
                    channel: "wechat".into(),
                    priority: "P1".into(),
                    title: "Tick 1 fail".into(),
                    body_summary: "Body 1".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                day,
            )
            .await
            .unwrap();
        assert_eq!(o1, NotifyOutcome::Failed);
        assert_eq!(d1.consecutive_failures(), 1);
    }
    assert_eq!(
        store.get_kv("notify_consecutive_failures").unwrap(),
        Some("1".into())
    );
    assert!(!helper_log.exists());

    // Process 2 / Brand-new NotifyDispatcher::new() -> 2nd failure reads durable "1", increments to "2", triggers fallback!
    {
        let d2 = NotifyDispatcher::new();
        let o2 = d2
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: "fail-proc-2".into(),
                    channel: "wechat".into(),
                    priority: "P0".into(),
                    title: "Tick 2 fail 13800138000".into(),
                    body_summary: "Body 2".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                day,
            )
            .await
            .unwrap();
        assert_eq!(o2, NotifyOutcome::FailedFallbackTriggered);
        assert_eq!(d2.consecutive_failures(), 2);
    }
    assert_eq!(
        store.get_kv("notify_consecutive_failures").unwrap(),
        Some("2".into())
    );
    let helper_text = fs::read_to_string(&helper_log).unwrap();
    assert!(helper_text.contains("notify"));
    assert!(helper_text.contains("[PHONE_1]"));
    assert!(!helper_text.contains("13800138000"));

    // Process 3 / Recovery succeeds -> resets durable counter to "0".
    fs::write(&mode_file, "ok").unwrap();
    {
        let d3 = NotifyDispatcher::new();
        let o3 = d3
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: "recover-proc-3".into(),
                    channel: "wechat".into(),
                    priority: "P1".into(),
                    title: "Recovered".into(),
                    body_summary: "Back online".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                day,
            )
            .await
            .unwrap();
        assert_eq!(
            o3,
            NotifyOutcome::Sent {
                open_message_id: "om_demo_001".into()
            }
        );
        assert_eq!(d3.consecutive_failures(), 0);
    }
    assert_eq!(
        store.get_kv("notify_consecutive_failures").unwrap(),
        Some("0".into())
    );

    // Next isolated failure starts at "1" again (no immediate fallback).
    fs::write(&mode_file, "fail").unwrap();
    {
        let d4 = NotifyDispatcher::new();
        let o4 = d4
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: "fail-after-reset".into(),
                    channel: "wechat".into(),
                    priority: "P1".into(),
                    title: "Single fail".into(),
                    body_summary: "Should not trigger fallback".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                day,
            )
            .await
            .unwrap();
        assert_eq!(o4, NotifyOutcome::Failed);
    }
    assert_eq!(
        store.get_kv("notify_consecutive_failures").unwrap(),
        Some("1".into())
    );
}

#[tokio::test]
async fn test4_flood_collapse_safety_and_overnight_false_positive_fix() {
    let tmp = TempDir::new("flood-safety");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let dispatcher = NotifyDispatcher::new();

    // 4A. Overnight 2 alerts spaced 7 hours apart during 23:00-09:00 MUST NOT trigger flood collapse!
    let t_night_1 = Local.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap();
    let t_night_2 = Local.with_ymd_and_hms(2026, 12, 21, 6, 30, 0).unwrap();
    let t_morning = Local.with_ymd_and_hms(2026, 12, 21, 9, 5, 0).unwrap();

    for (idx, ts) in [(1, t_night_1), (2, t_night_2)] {
        let out = dispatcher
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: format!("overnight-{idx}"),
                    channel: "wechat".into(),
                    priority: "P1".into(),
                    title: format!("Overnight alert {idx}"),
                    body_summary: format!("Body {idx}"),
                    is_hard_p0: false,
                    dry_run: false,
                },
                ts,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    let overnight_flush = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), t_morning, false)
        .await
        .unwrap();
    assert!(!overnight_flush.collapsed);
    assert_eq!(overnight_flush.flushed_count, 2);
    assert_eq!(count_log_lines(&call_log), 2);
    assert!(
        !tmp.path().join("daily").exists()
            || fs::read_dir(tmp.path().join("daily")).unwrap().count() == 0,
        "2 overnight alerts must not create flood_*.md"
    );

    // 4B. Mixed timezone `available_after` epoch comparison (UTC vs local offset).
    {
        let conn = store.connection();
        conn.execute(
            "INSERT INTO notifications (
                dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
             ) VALUES ('tz-due', 'wechat', 'P1', 'TZ Due', 'Body', 'queued', '2026-12-21T00:00:00Z', '2026-12-21T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_queue (
                dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at
             ) VALUES ('tz-due', 'P1', 'TZ Due', '{\"body_summary\":\"Body\"}', '2026-12-21T01:00:00Z', 'queued', '2026-12-21T00:00:00Z', '2026-12-21T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO notifications (
                dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
             ) VALUES ('tz-future', 'wechat', 'P1', 'TZ Future', 'Body', 'queued', '2026-12-21T00:00:00Z', '2026-12-21T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_queue (
                dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at
             ) VALUES ('tz-future', 'P1', 'TZ Future', '{\"body_summary\":\"Body\"}', '2099-01-01T00:00:00Z', 'queued', '2026-12-21T00:00:00Z', '2026-12-21T00:00:00Z')",
            [],
        )
        .unwrap();
    }
    let tz_flush = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), t_morning, false)
        .await
        .unwrap();
    assert!(!tz_flush.collapsed);
    assert_eq!(tz_flush.flushed_count, 1);
    // Clean up future row so it does not affect next subcase.
    store
        .connection()
        .execute(
            "DELETE FROM pending_queue WHERE dedup_key = 'tz-future'",
            [],
        )
        .unwrap();
    store
        .connection()
        .execute(
            "DELETE FROM notifications WHERE dedup_key = 'tz-future'",
            [],
        )
        .unwrap();

    // 4C. Exact threshold (50 queued alerts): if summary DM fails, pending_queue rows MUST stay 'queued'!
    for i in 0..50 {
        let out = dispatcher
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: format!("burst-{i:03}"),
                    channel: "wechat".into(),
                    priority: "P2".into(),
                    title: format!("Burst msg {i}"),
                    body_summary: format!("Burst body {i}"),
                    is_hard_p0: false,
                    dry_run: false,
                },
                t_night_1,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    fs::write(&mode_file, "fail").unwrap();
    let failed_collapse = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), t_morning, false)
        .await
        .unwrap();
    assert!(!failed_collapse.collapsed);
    assert_eq!(failed_collapse.flushed_count, 0);

    let still_queued_pq: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM pending_queue WHERE status = 'queued' AND dedup_key LIKE 'burst-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let still_queued_n: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE status = 'queued' AND dedup_key LIKE 'burst-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(still_queued_pq, 50);
    assert_eq!(still_queued_n, 50);

    let first_flood_file = tmp.path().join("daily/flood_2026-12-21_090500.md");
    assert!(first_flood_file.exists());
    let mode1 = fs::metadata(&first_flood_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode1, 0o600);

    // Retry at the exact same timestamp once lark-cli recovers -> succeeds, writes non-clobbering file, marks all 50 flushed/sent!
    fs::write(&mode_file, "ok").unwrap();
    let ok_collapse = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), t_morning, false)
        .await
        .unwrap();
    assert!(ok_collapse.collapsed);
    assert_eq!(ok_collapse.flushed_count, 50);

    let flushed_pq: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM pending_queue WHERE status = 'flushed' AND dedup_key LIKE 'burst-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let sent_n: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE status = 'sent' AND dedup_key LIKE 'burst-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(flushed_pq, 50);
    assert_eq!(sent_n, 50);

    let second_flood_file = tmp.path().join("daily/flood_2026-12-21_090500_1.md");
    assert!(
        second_flood_file.exists(),
        "second flood write at same second must not clobber first file"
    );
    let mode2 = fs::metadata(&second_flood_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode2, 0o600);

    // 4D. >=10 alerts spanning >=6 hours DOES trigger flood collapse.
    for i in 0..10 {
        let ts = if i == 0 { t_night_1 } else { t_night_2 };
        let out = dispatcher
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: format!("hours-collapse-{i:02}"),
                    channel: "wechat".into(),
                    priority: "P2".into(),
                    title: format!("Span msg {i}"),
                    body_summary: "Body".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                ts,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }
    let span_collapse = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), t_morning, false)
        .await
        .unwrap();
    assert!(span_collapse.collapsed);
    assert_eq!(span_collapse.flushed_count, 10);
}

#[tokio::test]
async fn test5_dry_run_never_poisons_live_dedup_key() {
    let tmp = TempDir::new("dry-run-safe");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let dispatcher = NotifyDispatcher::new();

    let day = Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();

    // 1. Run dry_run for `digest-2026-12-20` -> DryRunPreview, 0 lark-cli calls.
    let dry_out = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "digest-2026-12-20".into(),
                channel: "digest".into(),
                priority: "P1".into(),
                title: "Morning Digest (Preview)".into(),
                body_summary: "Preview body".into(),
                is_hard_p0: false,
                dry_run: true,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(dry_out, NotifyOutcome::DryRunPreview);
    assert_eq!(count_log_lines(&call_log), 0);

    // 2. Run LIVE for the exact same `digest-2026-12-20` -> MUST send live, NOT Deduplicated!
    let live_out = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "digest-2026-12-20".into(),
                channel: "digest".into(),
                priority: "P1".into(),
                title: "Morning Digest (Live)".into(),
                body_summary: "Live body".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        live_out,
        NotifyOutcome::Sent {
            open_message_id: "om_demo_001".into()
        }
    );
    assert_eq!(count_log_lines(&call_log), 1);

    // 3. Subsequent live dispatch for `digest-2026-12-20` IS deduplicated.
    let dup_out = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "digest-2026-12-20".into(),
                channel: "digest".into(),
                priority: "P1".into(),
                title: "Morning Digest (Dup)".into(),
                body_summary: "Dup body".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(dup_out, NotifyOutcome::Deduplicated);
    assert_eq!(count_log_lines(&call_log), 1);

    // 4. dry_run against an already-queued live key MUST NOT clobber its live 'queued' status.
    let night = Local.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap();
    let next_morning = Local.with_ymd_and_hms(2026, 12, 21, 9, 5, 0).unwrap();
    let q_live = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "quiet-live-key".into(),
                channel: "wechat".into(),
                priority: "P1".into(),
                title: "Live Queued".into(),
                body_summary: "Must survive dry-run".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            night,
        )
        .await
        .unwrap();
    assert_eq!(q_live, NotifyOutcome::DeferredQuietHours);

    let q_dry = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "quiet-live-key".into(),
                channel: "wechat".into(),
                priority: "P1".into(),
                title: "Dry Preview".into(),
                body_summary: "Should not poison live queue".into(),
                is_hard_p0: false,
                dry_run: true,
            },
            night,
        )
        .await
        .unwrap();
    assert_eq!(q_dry, NotifyOutcome::DryRunPreview);

    let live_status: String = store
        .connection()
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = 'quiet-live-key'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(live_status, "queued");

    let flush_res = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), next_morning, false)
        .await
        .unwrap();
    assert_eq!(flush_res.flushed_count, 1);
    assert_eq!(count_log_lines(&call_log), 2);
}

#[tokio::test]
async fn test6_stale_sending_reaper_transitions_old_rows_to_uncertain_timeout() {
    let tmp = TempDir::new("stale-reaper");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    let now = Local.with_ymd_and_hms(2026, 12, 20, 14, 0, 0).unwrap();
    let old_601s = (now - chrono::Duration::seconds(601)).to_rfc3339();
    let exact_600s = (now - chrono::Duration::seconds(600)).to_rfc3339();
    let old_nanos = (now - chrono::Duration::seconds(650)
        + chrono::Duration::nanoseconds(123_456_789))
    .to_rfc3339();
    let fresh_599s = (now - chrono::Duration::seconds(599)).to_rfc3339();

    {
        let conn = store.connection();
        for (key, ts) in [
            ("stale-601", &old_601s),
            ("stale-600", &exact_600s),
            ("stale-nanos", &old_nanos),
            ("fresh-599", &fresh_599s),
        ] {
            conn.execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                 ) VALUES (?1, 'feishu', 'P0', 'Crash Test', 'Body', 'sending', ?2, ?2)",
                params![key, ts],
            )
            .unwrap();
        }
        // Pair `stale-601` with a queued pending_queue row to verify cleanup consistency.
        conn.execute(
            "INSERT INTO pending_queue (
                dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at
             ) VALUES ('stale-601', 'P0', 'Crash Test', '{\"body_summary\":\"Body\"}', ?1, 'queued', ?1, ?1)",
            params![old_601s],
        )
        .unwrap();
    }

    // Reap via direct call.
    let reaped = reap_stale_sending(&mut store, now).unwrap();
    assert_eq!(reaped, 3);

    let status_of = |s: &Store, key: &str| -> String {
        s.connection()
            .query_row(
                "SELECT status FROM notifications WHERE dedup_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(status_of(&store, "stale-601"), "uncertain_timeout");
    assert_eq!(status_of(&store, "stale-600"), "uncertain_timeout");
    assert_eq!(status_of(&store, "stale-nanos"), "uncertain_timeout");
    assert_eq!(status_of(&store, "fresh-599"), "sending");

    let pq_status: String = store
        .connection()
        .query_row(
            "SELECT status FROM pending_queue WHERE dedup_key = 'stale-601'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pq_status, "cancelled");

    // Reaped row must remain fail-closed (never silently re-sent).
    let dispatcher = NotifyDispatcher::new();
    let retry_reaped = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "stale-601".into(),
                channel: "feishu".into(),
                priority: "P0".into(),
                title: "Crash Test".into(),
                body_summary: "Must not duplicate".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            now,
        )
        .await
        .unwrap();
    assert_eq!(retry_reaped, NotifyOutcome::Deduplicated);
    assert_eq!(count_log_lines(&call_log), 0);

    // 10 minutes later, `flush_pending_queue_at` automatically reaps `fresh-599` too!
    let later = now + chrono::Duration::seconds(601);
    let _ = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), later, false)
        .await
        .unwrap();
    assert_eq!(status_of(&store, "fresh-599"), "uncertain_timeout");

    let integrity = store.check_integrity().unwrap();
    assert!(integrity.sqlite_integrity_ok);
}

#[tokio::test]
async fn test7_p0_at_filepath_and_mention_sent_literally_via_msg_type_text_content() {
    let tmp = TempDir::new("at-content");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let dispatcher = NotifyDispatcher::new();
    let day = Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();

    // 1. Title "@Cargo.toml" with empty body must pass literal text inside JSON `--content`.
    let out1 = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "at-cargo-toml".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "@Cargo.toml".into(),
                body_summary: String::new(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        out1,
        NotifyOutcome::Sent {
            open_message_id: "om_demo_001".into()
        }
    );

    // 2. Title "@demo hello" must pass literal text without `@mention` syntax failure.
    let out2 = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "at-mention-literal".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "@demo hello".into(),
                body_summary: "Literal mention body".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        out2,
        NotifyOutcome::Sent {
            open_message_id: "om_demo_001".into()
        }
    );

    let log_lines: Vec<serde_json::Value> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(log_lines.len(), 2);

    assert_eq!(log_lines[0]["vals"]["--msg-type"], "text");
    assert!(log_lines[0]["vals"].get("--text").is_none());
    let content1: serde_json::Value =
        serde_json::from_str(log_lines[0]["vals"]["--content"].as_str().unwrap()).unwrap();
    assert_eq!(content1["text"], "@Cargo.toml\n");
    assert!(!content1["text"].as_str().unwrap().contains("[package]"));

    assert_eq!(log_lines[1]["vals"]["--msg-type"], "text");
    let content2: serde_json::Value =
        serde_json::from_str(log_lines[1]["vals"]["--content"].as_str().unwrap()).unwrap();
    assert_eq!(content2["text"], "@demo hello\nLiteral mention body");
}

#[tokio::test]
async fn test8_p0_dry_run_flush_never_destroys_live_queued_alerts() {
    let tmp = TempDir::new("dry-flush-preserve");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let dispatcher = NotifyDispatcher::new();

    let night = Local.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap();
    let morning = Local.with_ymd_and_hms(2026, 12, 21, 9, 5, 0).unwrap();

    // Queue 3 live overnight alerts (`dry_run: false`).
    for i in 1..=3 {
        let out = dispatcher
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: format!("live-overnight-{i}"),
                    channel: "wechat".into(),
                    priority: "P1".into(),
                    title: format!("Overnight Live {i}"),
                    body_summary: format!("Live alert body {i}"),
                    is_hard_p0: false,
                    dry_run: false,
                },
                night,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    // Run dry-run flush at 09:05 -> writes preview log ONLY, 0 lark calls, leaves all 3 'queued'!
    let dry_flush = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), morning, true)
        .await
        .unwrap();
    assert_eq!(dry_flush.flushed_count, 3);
    assert!(!dry_flush.collapsed);
    assert_eq!(count_log_lines(&call_log), 0);

    let preview_log = fs::read_to_string(tmp.path().join("daily/dry_run_notify.log")).unwrap();
    assert!(preview_log.contains("Overnight Live 1"));
    assert!(preview_log.contains("Overnight Live 2"));
    assert!(preview_log.contains("Overnight Live 3"));

    let pq_still_queued: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM pending_queue WHERE status = 'queued'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let notif_still_queued: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE status = 'queued'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        pq_still_queued, 3,
        "dry-run flush must keep pending_queue rows queued"
    );
    assert_eq!(
        notif_still_queued, 3,
        "dry-run flush must keep notifications rows queued"
    );

    // Now run live flush -> all 3 real alerts MUST be delivered!
    let live_flush = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), morning, false)
        .await
        .unwrap();
    assert_eq!(live_flush.flushed_count, 3);
    assert!(!live_flush.collapsed);
    assert_eq!(count_log_lines(&call_log), 3);

    let pq_flushed: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM pending_queue WHERE status = 'flushed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let notif_sent: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE status = 'sent'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pq_flushed, 3);
    assert_eq!(notif_sent, 3);

    // Also verify flood-collapse dry-run writes `flood_dry_run_*.md` without mutating queued rows!
    let mut flood_cfg = cfg.clone();
    flood_cfg.global.flood_threshold_msgs = 3;
    for i in 1..=3 {
        let out = dispatcher
            .dispatch_at(
                &mut store,
                &flood_cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: format!("live-flood-dry-{i}"),
                    channel: "wechat".into(),
                    priority: "P2".into(),
                    title: format!("Flood Dry {i}"),
                    body_summary: format!("Flood body {i}"),
                    is_hard_p0: false,
                    dry_run: false,
                },
                night,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    let dry_collapse = dispatcher
        .flush_pending_queue_at(&mut store, &flood_cfg, tmp.path(), morning, true)
        .await
        .unwrap();
    assert!(dry_collapse.collapsed);
    assert_eq!(dry_collapse.flushed_count, 3);
    assert_eq!(count_log_lines(&call_log), 3);
    assert!(tmp
        .path()
        .join("daily/flood_dry_run_2026-12-21_090500.md")
        .exists());
    assert!(!tmp.path().join("daily/flood_2026-12-21_090500.md").exists());

    let still_queued_flood: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM pending_queue WHERE status = 'queued' AND dedup_key LIKE 'live-flood-dry-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(still_queued_flood, 3);

    // Live collapse immediately afterwards delivers the real summary and creates live `flood_*.md`.
    let live_collapse = dispatcher
        .flush_pending_queue_at(&mut store, &flood_cfg, tmp.path(), morning, false)
        .await
        .unwrap();
    assert!(live_collapse.collapsed);
    assert_eq!(live_collapse.flushed_count, 3);
    assert_eq!(count_log_lines(&call_log), 4);
    assert!(tmp.path().join("daily/flood_2026-12-21_090500.md").exists());
}

#[tokio::test]
async fn test9_p1_in_flight_reap_race_and_504_gateway_timeout_fail_closed() {
    let tmp = TempDir::new("race-504");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let db_path = tmp.path().join("assistant.db");
    let mut store = Store::open(&db_path).unwrap();
    let dispatcher = NotifyDispatcher::new();
    let day = Local.with_ymd_and_hms(2026, 12, 20, 14, 0, 0).unwrap();

    // Part A (P2 #16): HTTP 504 Gateway Timeout -> UncertainTimeout + retry blocked.
    fs::write(&mode_file, "gateway_timeout_504").unwrap();
    let out_504 = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "key-504".into(),
                channel: "feishu".into(),
                priority: "P0".into(),
                title: "Gateway 504".into(),
                body_summary: "Uncertain proxy timeout".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(out_504, NotifyOutcome::UncertainTimeout);
    fs::write(&mode_file, "ok").unwrap();
    let retry_504 = dispatcher
        .dispatch_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "key-504".into(),
                channel: "feishu".into(),
                priority: "P0".into(),
                title: "Gateway 504".into(),
                body_summary: "Must not resend".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(retry_504, NotifyOutcome::Deduplicated);
    assert_eq!(count_log_lines(&call_log), 1);

    // Part B (P1 #5): Live in-flight race — mock starts, concurrent Store reaps 'sending' ->
    // 'uncertain_timeout', then mock exits 1. dispatch_at MUST return UncertainTimeout, NOT
    // downgrade to 'failed', NOT increment consecutive_failures, and next dispatch stays Deduplicated.
    let started_flag = tmp.path().join("in_flight_started");
    let release_flag = tmp.path().join("in_flight_release");
    fs::write(
        &mode_file,
        format!(
            "wait_then_fail:{}:{}",
            started_flag.display(),
            release_flag.display()
        ),
    )
    .unwrap();

    let db_path_reap = db_path.clone();
    let started_watch = started_flag.clone();
    let release_signal = release_flag.clone();
    let reap_handle = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !started_watch.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(started_watch.exists(), "mock lark-cli never started");
        let mut s2 = Store::open(&db_path_reap).unwrap();
        let reaped = reap_stale_sending(&mut s2, day + chrono::Duration::seconds(601)).unwrap();
        assert_eq!(reaped, 1);
        fs::write(&release_signal, "go\n").unwrap();
    });

    let race_req = NotifyRequest {
        dedup_key: "reap-race-key".into(),
        channel: "feishu".into(),
        priority: "P0".into(),
        title: "Race Alert".into(),
        body_summary: "Late exit 1 must not downgrade".into(),
        is_hard_p0: false,
        dry_run: false,
    };
    let race_out = dispatcher
        .dispatch_at(&mut store, &cfg, tmp.path(), race_req.clone(), day)
        .await
        .unwrap();
    reap_handle.await.unwrap();

    assert_eq!(race_out, NotifyOutcome::UncertainTimeout);
    assert_eq!(store.get_kv("notify_consecutive_failures").unwrap(), None);
    let race_status: String = store
        .connection()
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = 'reap-race-key'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(race_status, "uncertain_timeout");

    fs::write(&mode_file, "ok").unwrap();
    let post_race = dispatcher
        .dispatch_at(&mut store, &cfg, tmp.path(), race_req, day)
        .await
        .unwrap();
    assert_eq!(post_race, NotifyOutcome::Deduplicated);
    assert_eq!(count_log_lines(&call_log), 2);
}

#[tokio::test]
async fn queue_flush_with_options_supports_quiet_hours_force_and_single_item_id() {
    let tmp = TempDir::new("notify-flush-opts");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let call_log = tmp.path().join("calls.log");
    let mode_file = tmp.path().join("mode");
    fs::write(&mode_file, "ok").unwrap();
    let helper_log = tmp.path().join("helper.log");
    let mock_bin = write_strict_lark_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &mock_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let dispatcher = NotifyDispatcher::new();

    let night = Local.with_ymd_and_hms(2026, 12, 21, 23, 30, 0).unwrap();
    for (k, t) in [("q-opt-1", "Queued One"), ("q-opt-2", "Queued Two")] {
        let out = dispatcher
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: k.into(),
                    channel: "feishu".into(),
                    priority: "P1".into(),
                    title: t.into(),
                    body_summary: "Quiet-hours deferred body".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                night,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    let id1: i64 = store
        .connection()
        .query_row(
            "SELECT id FROM pending_queue WHERE dedup_key = 'q-opt-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let id2: i64 = store
        .connection()
        .query_row(
            "SELECT id FROM pending_queue WHERE dedup_key = 'q-opt-2'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    // 1. Non-positive item_id fails closed
    assert!(dispatcher
        .flush_pending_queue_with_options_at(
            &mut store,
            &cfg,
            tmp.path(),
            night,
            false,
            true,
            Some(0)
        )
        .await
        .is_err());

    // 2. force=false outside notify_window (23:30) skips and leaves both queued
    let skipped = dispatcher
        .flush_pending_queue_with_options_at(
            &mut store,
            &cfg,
            tmp.path(),
            night,
            false,
            false,
            None,
        )
        .await
        .unwrap();
    assert!(skipped.skipped_outside_window);
    assert_eq!(skipped.flushed_count, 0);
    assert_eq!(count_log_lines(&call_log), 0);

    // 3. force=true, item_id=Some(id1) flushes ONLY id1, leaving id2 queued
    let one = dispatcher
        .flush_pending_queue_with_options_at(
            &mut store,
            &cfg,
            tmp.path(),
            night,
            false,
            true,
            Some(id1),
        )
        .await
        .unwrap();
    assert!(!one.skipped_outside_window);
    assert_eq!(one.flushed_count, 1);
    assert_eq!(count_log_lines(&call_log), 1);
    let st1: String = store
        .connection()
        .query_row(
            "SELECT status FROM pending_queue WHERE id = ?1",
            [id1],
            |r| r.get(0),
        )
        .unwrap();
    let st2: String = store
        .connection()
        .query_row(
            "SELECT status FROM pending_queue WHERE id = ?1",
            [id2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(st1, "flushed");
    assert_eq!(st2, "queued");

    // 4. force=true, item_id=None flushes remaining id2
    let rest = dispatcher
        .flush_pending_queue_with_options_at(&mut store, &cfg, tmp.path(), night, false, true, None)
        .await
        .unwrap();
    assert!(!rest.skipped_outside_window);
    assert_eq!(rest.flushed_count, 1);
    assert_eq!(count_log_lines(&call_log), 2);
    let st2_after: String = store
        .connection()
        .query_row(
            "SELECT status FROM pending_queue WHERE id = ?1",
            [id2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(st2_after, "flushed");
}
