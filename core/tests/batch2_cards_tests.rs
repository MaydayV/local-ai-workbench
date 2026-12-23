#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use workbench_core::config::Config;
use workbench_core::notify::{
    patch_feishu_card, render_card_template, update_card_via_token, NotifyDispatcher,
    NotifyOutcome, NotifyRequest,
};
use workbench_core::proc::{run_command, ProcRequest};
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
            "wb-b2-cards-{prefix}-{}-{nanos}-{seq}",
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

fn templates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("templates/feishu_cards")
}

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    p
}

/// Strict Python mock for `lark-cli` validating exact live CLI subcommands, required flags,
/// `--idempotency-key` <= 50 ASCII chars, JSON payload schema for:
/// - `im +messages-send --as bot --user-id ... --msg-type interactive|text --content ... --idempotency-key ... --json`
/// - `api POST /open-apis/interactive/v1/card/update --as bot --data <{"token":...,"card":...}> --json`
/// - `im messages patch --as bot --message-id ... --data <{"content":"<json>"}> --json`
///
/// Exits 2 on ANY unknown/fabricated subcommand, unexpected/missing/duplicate flag, or bad schema.
fn write_strict_lark_card_mock(dir: &Path, mode_file: &Path, call_log: &Path) -> PathBuf {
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
    try:
        content_obj = json.loads(vals["--content"])
    except Exception as exc:
        fail_contract(f"--content must be valid JSON: {{exc}}")
    if not isinstance(content_obj, dict):
        fail_contract("--content must be a JSON object")
    if msg_type == "interactive":
        if content_obj.get("schema") != "2.0" or "body" not in content_obj:
            fail_contract("interactive card --content must be Card 2.0 with schema=2.0 and body")

    with open(CALL_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({{"cmd": "im +messages-send", "vals": vals}}, ensure_ascii=False) + "\n")

    if mode == "fail":
        sys.stderr.write("error: permission denied\n")
        sys.exit(1)
    elif mode == "sleep":
        time.sleep(5)
        print(json.dumps({{"ok": True, "data": {{"message_id": "om_late_card"}}}}))
    elif mode == "ok_false":
        print(json.dumps({{"ok": False, "data": {{"message_id": "om_bad"}}}}))
    elif mode == "code_nonzero":
        print(json.dumps({{"code": 230001, "msg": "bad request"}}))
    else:
        print(json.dumps({{"ok": True, "data": {{"message_id": "om_card_001"}}}}))

elif args[:3] == ["api", "POST", "/open-apis/interactive/v1/card/update"]:
    vals, bools = parse_flags(
        args[3:],
        {{"--as", "--data"}},
        {{"--json"}},
    )
    if "--json" not in bools:
        fail_contract("--json is required for api POST card/update")
    if vals.get("--as") != "bot":
        fail_contract("--as must be bot for api POST card/update")
    if "--data" not in vals:
        fail_contract("--data is required for api POST card/update")
    try:
        payload = json.loads(vals["--data"])
    except Exception as exc:
        fail_contract(f"--data must be valid JSON: {{exc}}")
    if not isinstance(payload, dict) or set(payload.keys()) != {{"token", "card"}}:
        fail_contract(f"--data must have exact keys token and card, got {{payload!r}}")
    if not isinstance(payload["token"], str) or not payload["token"].strip():
        fail_contract("--data.token must be non-empty string")
    if not isinstance(payload["card"], dict):
        fail_contract("--data.card must be a JSON object")

    with open(CALL_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({{"cmd": "api POST card/update", "payload": payload}}, ensure_ascii=False) + "\n")

    if mode == "fail":
        sys.stderr.write("error: token update failed\n")
        sys.exit(1)
    elif mode == "code_zero":
        print(json.dumps({{"code": 0, "msg": "success", "data": {{}}}}))
    elif mode == "ok_false":
        print(json.dumps({{"ok": False, "msg": "token expired"}}))
    elif mode == "code_nonzero":
        print(json.dumps({{"code": 200340, "msg": "token expired"}}))
    elif mode == "nested_data_code_nonzero":
        print(json.dumps({{"ok": True, "data": {{"code": 200340, "msg": "token expired"}}}}))
    elif mode == "missing_status":
        print(json.dumps({{"data": {{}}}}))
    elif mode == "truncated_json":
        sys.stdout.write('{{"ok":true')
        sys.stdout.flush()
    else:
        print(json.dumps({{"ok": True, "data": {{}}}}))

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
    if not isinstance(outer, dict) or set(outer.keys()) != {{"content"}} or not isinstance(outer["content"], str):
        fail_contract("--data must be {{'content': '<card_json_str>'}}")
    try:
        inner = json.loads(outer["content"])
    except Exception as exc:
        fail_contract(f"--data.content must be JSON string: {{exc}}")
    if not isinstance(inner, dict):
        fail_contract("--data.content must parse to JSON object")

    with open(CALL_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({{"cmd": "im messages patch", "message_id": vals["--message-id"], "card": inner}}, ensure_ascii=False) + "\n")

    if mode == "fail":
        sys.stderr.write("error: patch failed\n")
        sys.exit(1)
    elif mode == "code_zero":
        print(json.dumps({{"code": 0}}))
    elif mode == "ok_false":
        print(json.dumps({{"ok": False}}))
    elif mode == "code_nonzero":
        print(json.dumps({{"code": 99991663}}))
    elif mode == "missing_status":
        print(json.dumps({{}}))
    elif mode == "truncated_json":
        sys.stdout.write('{{"code":0')
        sys.stdout.flush()
    else:
        print(json.dumps({{"ok": True}}))

else:
    fail_contract(f"fabricated or unsupported subcommand: {{args}}")
"#,
        mode_file = mode_file.display().to_string(),
        call_log = call_log.display().to_string(),
    );
    write_exec_script(dir, "strict_lark_cards.py", &script)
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

fn read_call_log(path: &Path) -> Vec<serde_json::Value> {
    if !path.exists() {
        return Vec::new();
    }
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn walk_card_elements<'a>(
    node: &'a serde_json::Value,
    buttons: &mut Vec<&'a serde_json::Value>,
    selects: &mut Vec<&'a serde_json::Value>,
    forbidden_hits: &mut Vec<String>,
) {
    match node {
        serde_json::Value::Array(arr) => {
            for item in arr {
                walk_card_elements(item, buttons, selects, forbidden_hits);
            }
        }
        serde_json::Value::Object(map) => {
            if map.contains_key("wide_screen_mode") {
                forbidden_hits.push("wide_screen_mode".into());
            }
            if let Some(tag) = map.get("tag").and_then(serde_json::Value::as_str) {
                if matches!(tag, "action" | "note" | "div") {
                    forbidden_hits.push(format!("tag:{tag}"));
                }
                if tag == "column_set" {
                    let cols = map
                        .get("columns")
                        .and_then(serde_json::Value::as_array)
                        .expect("column_set must have columns array");
                    assert!(!cols.is_empty(), "column_set.columns must not be empty");
                    for col in cols {
                        assert_eq!(
                            col.get("tag").and_then(serde_json::Value::as_str),
                            Some("column"),
                            "column_set direct children must only have tag=column"
                        );
                    }
                }
                if tag == "button" {
                    assert!(
                        !map.contains_key("value"),
                        "Card 2.0 button must NOT have bare top-level value"
                    );
                    let behaviors = map
                        .get("behaviors")
                        .and_then(serde_json::Value::as_array)
                        .expect("Card 2.0 button must have behaviors array");
                    assert!(!behaviors.is_empty(), "button.behaviors must not be empty");
                    assert_eq!(
                        behaviors[0].get("type").and_then(serde_json::Value::as_str),
                        Some("callback"),
                        "button.behaviors[0].type must be callback"
                    );
                    assert!(
                        behaviors[0]
                            .get("value")
                            .is_some_and(serde_json::Value::is_object),
                        "button.behaviors[0].value must be a JSON object"
                    );
                    buttons.push(node);
                }
                if tag == "select_static" {
                    assert!(
                        !map.contains_key("value"),
                        "Card 2.0 select_static must NOT have bare top-level value"
                    );
                    assert!(
                        map.get("name")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|s| !s.is_empty()),
                        "select_static must have non-empty name"
                    );
                    assert_eq!(
                        node.pointer("/placeholder/tag")
                            .and_then(serde_json::Value::as_str),
                        Some("plain_text"),
                        "select_static must have plain_text placeholder"
                    );
                    let options = map
                        .get("options")
                        .and_then(serde_json::Value::as_array)
                        .expect("select_static must have options array");
                    assert!(!options.is_empty());
                    let mut seen_vals = HashSet::new();
                    for opt in options {
                        let v = opt
                            .get("value")
                            .and_then(serde_json::Value::as_str)
                            .expect("option.value must be string");
                        assert!(
                            seen_vals.insert(v.to_owned()),
                            "duplicate select_static option value: {v}"
                        );
                    }
                    let behaviors = map
                        .get("behaviors")
                        .and_then(serde_json::Value::as_array)
                        .expect("select_static must have behaviors callback");
                    assert_eq!(
                        behaviors[0].get("type").and_then(serde_json::Value::as_str),
                        Some("callback")
                    );
                    assert!(behaviors[0]
                        .get("value")
                        .is_some_and(serde_json::Value::is_object));
                    selects.push(node);
                }
            }
            for v in map.values() {
                walk_card_elements(v, buttons, selects, forbidden_hits);
            }
        }
        _ => {}
    }
}

#[test]
fn test1_all_three_card_templates_are_strict_card_2_0() {
    let dir = templates_dir();
    let files = [
        "invoice_classify_card.json",
        "invoice_batch_submit_card.json",
        "voice_confirm_card.json",
    ];

    for file in files {
        let raw = fs::read_to_string(dir.join(file))
            .unwrap_or_else(|e| panic!("failed to read {file}: {e}"));
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{file} invalid JSON: {e}"));

        assert_eq!(
            parsed.get("schema").and_then(serde_json::Value::as_str),
            Some("2.0"),
            "{file} must declare schema 2.0"
        );
        assert_eq!(
            parsed
                .pointer("/config/update_multi")
                .and_then(serde_json::Value::as_bool),
            Some(true),
            "{file} must set config.update_multi = true"
        );
        assert!(
            parsed.get("elements").is_none(),
            "{file} must use body.elements (not Card 1.0 top-level elements)"
        );
        assert_eq!(
            parsed
                .pointer("/header/title/tag")
                .and_then(serde_json::Value::as_str),
            Some("plain_text"),
            "{file} header.title must be plain_text"
        );
        assert!(
            parsed
                .pointer("/header/template")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.is_empty()),
            "{file} header.template must be set"
        );
        let body_elements = parsed
            .pointer("/body/elements")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| panic!("{file} must have body.elements array"));
        assert!(!body_elements.is_empty(), "{file} body.elements non-empty");

        let mut buttons = Vec::new();
        let mut selects = Vec::new();
        let mut forbidden_hits = Vec::new();
        walk_card_elements(&parsed, &mut buttons, &mut selects, &mut forbidden_hits);
        assert!(
            forbidden_hits.is_empty(),
            "{file} contains forbidden Card 1.0 constructs: {forbidden_hits:?}"
        );
        assert!(
            !buttons.is_empty(),
            "{file} must contain interactive callback buttons"
        );
    }

    // Specific contract checks for invoice_classify_card.json
    let inv_raw = fs::read_to_string(dir.join("invoice_classify_card.json")).unwrap();
    let inv_val: serde_json::Value = serde_json::from_str(&inv_raw).unwrap();
    let mut inv_buttons = Vec::new();
    let mut inv_selects = Vec::new();
    let mut inv_forbidden = Vec::new();
    walk_card_elements(
        &inv_val,
        &mut inv_buttons,
        &mut inv_selects,
        &mut inv_forbidden,
    );
    assert_eq!(inv_selects.len(), 4);
    let select_by_name = |name: &str| -> &serde_json::Value {
        inv_selects
            .iter()
            .copied()
            .find(|s| s.get("name").and_then(serde_json::Value::as_str) == Some(name))
            .unwrap_or_else(|| panic!("missing select_static name={name}"))
    };
    let option_values = |sel: &serde_json::Value| -> Vec<String> {
        sel["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["value"].as_str().unwrap().to_owned())
            .collect()
    };

    assert_eq!(
        option_values(select_by_name("expense_type")),
        vec![
            "常用报销",
            "工资福利",
            "业务差旅",
            "项目产品",
            "市场费用",
            "运营费用",
            "其他"
        ]
    );
    let exp_contents = option_values(select_by_name("expense_content"));
    assert!(exp_contents.contains(&"办公用品".to_owned()));
    assert!(exp_contents.contains(&"电脑器材".to_owned()));
    assert!(exp_contents.contains(&"其他（多笔或补票）".to_owned()));
    assert_eq!(exp_contents.len(), 13);

    let pay_methods = option_values(select_by_name("payment_method"));
    assert!(
        pay_methods.contains(&"汇款".to_owned()),
        "payment_method must include 汇款"
    );
    assert_eq!(
        pay_methods,
        vec![
            "对公支付",
            "汇款",
            "个人银行卡",
            "微信/支付宝",
            "电商平台采购"
        ]
    );
    assert_eq!(
        option_values(select_by_name("offset_folder")),
        vec!["加油餐饮等抵票", "高速费抵票", "无票截图-待抵票"]
    );

    assert_eq!(inv_buttons.len(), 3);
    assert_eq!(
        inv_buttons[0]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "invoice_classify",
            "action": "classify_real",
            "job_id": "{{job_id}}",
            "reimburse_mode": "real"
        })
    );
    assert_eq!(
        inv_buttons[1]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "invoice_classify",
            "action": "classify_offset",
            "job_id": "{{job_id}}",
            "reimburse_mode": "offset"
        })
    );
    assert_eq!(
        inv_buttons[2]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "invoice_classify",
            "action": "classify_ignore",
            "job_id": "{{job_id}}",
            "reimburse_mode": "ignore"
        })
    );

    // Rendering with documented placeholders leaves zero unreplaced `{{...}}` tokens.
    let inv_rendered = render_card_template(
        &inv_raw,
        &[
            ("job_id", "101"),
            ("summary", "办公耗材采购"),
            ("amount_display", "¥199.00"),
            ("vendor", "Acme Corp"),
            ("warnings", "无异常"),
        ],
    )
    .unwrap();
    assert!(!serde_json::to_string(&inv_rendered).unwrap().contains("{{"));

    // Specific contract checks for invoice_batch_submit_card.json
    let batch_raw = fs::read_to_string(dir.join("invoice_batch_submit_card.json")).unwrap();
    let batch_val: serde_json::Value = serde_json::from_str(&batch_raw).unwrap();
    let mut batch_buttons = Vec::new();
    let mut batch_selects = Vec::new();
    let mut batch_forbidden = Vec::new();
    walk_card_elements(
        &batch_val,
        &mut batch_buttons,
        &mut batch_selects,
        &mut batch_forbidden,
    );
    assert_eq!(batch_buttons.len(), 2);
    assert_eq!(
        batch_buttons[0]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "invoice_batch",
            "action": "confirm_submit_batch",
            "batch_id": "{{batch_id}}"
        })
    );
    assert_eq!(
        batch_buttons[1]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "invoice_batch",
            "action": "cancel_batch",
            "batch_id": "{{batch_id}}"
        })
    );
    let batch_rendered = render_card_template(
        &batch_raw,
        &[
            ("batch_id", "batch-20261220-01"),
            ("reimburse_mode", "real"),
            ("currency", "CNY"),
            ("expense_type", "常用报销"),
            ("expense_content", "办公用品"),
            ("item_count", "3"),
            ("total_amount", "520.00"),
            ("details_markdown", "- #101 Acme Corp ¥520.00"),
        ],
    )
    .unwrap();
    assert!(!serde_json::to_string(&batch_rendered)
        .unwrap()
        .contains("{{"));

    // Specific contract checks for voice_confirm_card.json
    let voice_raw = fs::read_to_string(dir.join("voice_confirm_card.json")).unwrap();
    let voice_val: serde_json::Value = serde_json::from_str(&voice_raw).unwrap();
    let mut voice_buttons = Vec::new();
    let mut voice_selects = Vec::new();
    let mut voice_forbidden = Vec::new();
    walk_card_elements(
        &voice_val,
        &mut voice_buttons,
        &mut voice_selects,
        &mut voice_forbidden,
    );
    assert_eq!(voice_buttons.len(), 3);
    assert_eq!(
        voice_buttons[0]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "voice_confirm",
            "action": "voice_commit_items",
            "voice_job_id": "{{voice_job_id}}"
        })
    );
    assert_eq!(
        voice_buttons[1]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "voice_confirm",
            "action": "voice_daily_only",
            "voice_job_id": "{{voice_job_id}}"
        })
    );
    assert_eq!(
        voice_buttons[2]["behaviors"][0]["value"],
        serde_json::json!({
            "kind": "voice_confirm",
            "action": "voice_discard",
            "voice_job_id": "{{voice_job_id}}"
        })
    );
    let voice_rendered = render_card_template(
        &voice_raw,
        &[
            ("voice_job_id", "vj-20261220-01"),
            ("source_ref", "demo_meeting.m4a"),
            ("recorded_date", "2026-12-20"),
            ("summary_markdown", "- 已确认下周发版"),
        ],
    )
    .unwrap();
    assert!(!serde_json::to_string(&voice_rendered)
        .unwrap()
        .contains("{{"));
}

#[test]
fn test2_render_card_template_escapes_hostile_strings_and_blocks_double_expansion() {
    let raw = fs::read_to_string(templates_dir().join("invoice_classify_card.json")).unwrap();
    let hostile_vendor = "Acme \"Super\" Corp\nLine2\\Path\t{brace} {{warnings}}";
    let hostile_summary = "Line A \"quoted\"\r\nLine B \\\\ end";

    let rendered = render_card_template(
        &raw,
        &[
            ("job_id", "42"),
            ("vendor", hostile_vendor),
            ("summary", hostile_summary),
            ("amount_display", "¥1,234.56"),
            ("warnings", "SECRET_WARNING_SHOULD_NOT_EXPAND_IN_VENDOR"),
        ],
    )
    .unwrap();

    // Re-serializing and re-parsing proves JSON escaping is 100% valid.
    let serialized = serde_json::to_string(&rendered).unwrap();
    let reparsed: serde_json::Value = serde_json::from_str(&serialized).unwrap();
    assert_eq!(reparsed, rendered);

    let md = reparsed["body"]["elements"][0]["content"].as_str().unwrap();
    assert!(
        md.contains(hostile_vendor),
        "vendor quotes/newlines/backslashes and literal {{{{warnings}}}} must survive intact"
    );
    assert!(md.contains(hostile_summary));
    assert_eq!(
        md.matches("SECRET_WARNING_SHOULD_NOT_EXPAND_IN_VENDOR")
            .count(),
        1,
        "substituted vendor must NOT trigger double-substitution of warnings"
    );

    // Callback button job_id is also cleanly substituted.
    assert_eq!(
        reparsed["body"]["elements"][5]["columns"][0]["elements"][0]["behaviors"][0]["value"]
            ["job_id"],
        "42"
    );

    // Invalid template JSON or non-object template fails closed.
    assert!(render_card_template("{not valid json", &[("a", "b")]).is_err());
    assert!(render_card_template("[\"not\", \"object\"]", &[("a", "b")]).is_err());
}

#[tokio::test]
async fn test3_dispatch_card_at_live_redaction_dry_run_pause_timeout_failures_and_quiet_hours() {
    let tmp = TempDir::new("dispatch-card");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_card_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();

    // Verify strict mock itself exits 2 on invalid flags/subcommands.
    let bad_flag = run_command(ProcRequest {
        program: lark_bin.to_str().unwrap(),
        args: &[
            "im",
            "+messages-send",
            "--as",
            "bot",
            "--user-id",
            "ou_demo_001",
            "--bogus-flag",
            "1",
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(5),
        max_output_bytes: 64 * 1024,
    })
    .await
    .unwrap();
    assert_eq!(bad_flag.exit_code, 2);

    let tpl = fs::read_to_string(templates_dir().join("invoice_classify_card.json")).unwrap();
    // Adversarial: job_id looks like a 11-digit phone number to ensure redaction
    // redacts display markdown/title/body WITHOUT corrupting callback behaviors!
    let card_with_pii = render_card_template(
        &tpl,
        &[
            ("job_id", "13800138000"),
            ("vendor", "Acme Corp 联系13800138000"),
            ("amount_display", "¥350.00"),
            ("summary", "税号 91310000MA1FL1234X 采购"),
            ("warnings", "无异常"),
        ],
    )
    .unwrap();

    let dispatcher = NotifyDispatcher::new();
    let day = Local.with_ymd_and_hms(2026, 12, 20, 10, 30, 0).unwrap();
    let night = Local.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap();
    let next_morning = Local.with_ymd_and_hms(2026, 12, 21, 9, 5, 0).unwrap();

    // 1. Live send via dispatch_card_at: redacts display text, preserves callback IDs, stores open_message_id.
    let live_out = dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-live-1".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "报销归类 13800138000".into(),
                body_summary: "税号 91310000MA1FL1234X".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        live_out,
        NotifyOutcome::Sent {
            open_message_id: "om_card_001".into()
        }
    );

    let (db_status, db_msg_id, db_title, db_body): (String, String, String, String) = store
        .connection()
        .query_row(
            "SELECT status, open_message_id, title, body_summary FROM notifications WHERE dedup_key = 'inv-card-live-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(db_status, "sent");
    assert_eq!(db_msg_id, "om_card_001");
    assert!(!db_title.contains("13800138000"));
    assert!(db_title.contains("[PHONE_1]"));
    assert!(!db_body.contains("91310000MA1FL1234X"));
    assert!(db_body.contains("[TAX_ID_1]"));

    let calls_after_live = read_call_log(&call_log);
    assert_eq!(calls_after_live.len(), 1);
    assert_eq!(calls_after_live[0]["vals"]["--msg-type"], "interactive");
    let sent_card: serde_json::Value =
        serde_json::from_str(calls_after_live[0]["vals"]["--content"].as_str().unwrap()).unwrap();
    let sent_md = sent_card["body"]["elements"][0]["content"]
        .as_str()
        .unwrap();
    assert!(!sent_md.contains("13800138000"));
    assert!(sent_md.contains("[PHONE_1]"));
    assert!(!sent_md.contains("91310000MA1FL1234X"));
    assert!(sent_md.contains("[TAX_ID_1]"));
    assert_eq!(
        sent_card["body"]["elements"][5]["columns"][0]["elements"][0]["behaviors"][0]["value"]
            ["job_id"],
        "13800138000",
        "callback behaviors.value.job_id must NOT be corrupted by outbound redaction"
    );

    // Duplicate key is deduplicated with 0 additional calls.
    let dup_out = dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-live-1".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Duplicate".into(),
                body_summary: "Duplicate".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(dup_out, NotifyOutcome::Deduplicated);
    assert_eq!(read_call_log(&call_log).len(), 1);

    // 2. dry_run isolation: no live send and never poisons live dedup_key.
    let dry_out = dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-dry-then-live".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Dry Card 13800138000".into(),
                body_summary: "Preview card".into(),
                is_hard_p0: false,
                dry_run: true,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(dry_out, NotifyOutcome::DryRunPreview);
    assert_eq!(read_call_log(&call_log).len(), 1);
    let preview_log = fs::read_to_string(tmp.path().join("daily/dry_run_notify.log")).unwrap();
    assert!(preview_log.contains("[PHONE_1]"));
    assert!(!preview_log.contains("13800138000"));

    // Same key live immediately after dry_run MUST send live!
    let live_after_dry = dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-dry-then-live".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Live Card".into(),
                body_summary: "Live after dry".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        live_after_dry,
        NotifyOutcome::Sent {
            open_message_id: "om_card_001".into()
        }
    );
    assert_eq!(read_call_log(&call_log).len(), 2);

    // 3. Pause check: global.paused=true blocks live sends without poisoning dedup_key.
    let mut paused_cfg = cfg.clone();
    paused_cfg.global.paused = true;
    let paused_card_out = dispatcher
        .dispatch_card_at(
            &mut store,
            &paused_cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-paused".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Paused Card".into(),
                body_summary: "Should not send while paused".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(paused_card_out, NotifyOutcome::Paused);
    assert_eq!(read_call_log(&call_log).len(), 2);

    let paused_dm_out = dispatcher
        .dispatch_at(
            &mut store,
            &paused_cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "dm-paused".into(),
                channel: "feishu".into(),
                priority: "P1".into(),
                title: "Paused DM".into(),
                body_summary: "Should not send".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            day,
        )
        .await
        .unwrap();
    assert_eq!(paused_dm_out, NotifyOutcome::Paused);
    assert_eq!(read_call_log(&call_log).len(), 2);

    // Unpaused later -> previously paused dedup_key can now send cleanly!
    let unpaused_out = dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-paused".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Unpaused Card".into(),
                body_summary: "Now live".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(
        unpaused_out,
        NotifyOutcome::Sent {
            open_message_id: "om_card_001".into()
        }
    );
    assert_eq!(read_call_log(&call_log).len(), 3);

    // 4. Quiet hours deferral stores redacted card payload in pending_queue & morning flush sends interactive card!
    let quiet_out = dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-quiet-1".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Night Card".into(),
                body_summary: "Deferred to morning".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            night,
        )
        .await
        .unwrap();
    assert_eq!(quiet_out, NotifyOutcome::DeferredQuietHours);
    assert_eq!(read_call_log(&call_log).len(), 3);

    let pq_payload_raw: String = store
        .connection()
        .query_row(
            "SELECT payload_json FROM pending_queue WHERE dedup_key = 'inv-card-quiet-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let pq_payload: serde_json::Value = serde_json::from_str(&pq_payload_raw).unwrap();
    assert_eq!(pq_payload["msg_type"], "interactive");
    assert_eq!(pq_payload["card"]["schema"], "2.0");
    assert!(!pq_payload["card"]["body"]["elements"][0]["content"]
        .as_str()
        .unwrap()
        .contains("13800138000"));

    let flush_out = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), next_morning, false)
        .await
        .unwrap();
    assert_eq!(flush_out.flushed_count, 1);
    assert!(!flush_out.collapsed);
    let calls_after_flush = read_call_log(&call_log);
    assert_eq!(calls_after_flush.len(), 4);
    assert_eq!(
        calls_after_flush[3]["vals"]["--msg-type"], "interactive",
        "flushed queued card must be delivered as interactive card"
    );
    let (flushed_status, flushed_msg_id): (String, String) = store
        .connection()
        .query_row(
            "SELECT status, open_message_id FROM notifications WHERE dedup_key = 'inv-card-quiet-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(flushed_status, "sent");
    assert_eq!(flushed_msg_id, "om_card_001");

    // 5. Timeout -> uncertain_timeout (fail closed, retry blocked!).
    fs::write(&mode_file, "sleep").unwrap();
    let short_dispatcher = NotifyDispatcher::with_send_timeout(Duration::from_millis(700));
    let timeout_out = short_dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-timeout".into(),
                channel: "invoice".into(),
                priority: "P0".into(),
                title: "Timeout Card".into(),
                body_summary: "May have been sent".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(timeout_out, NotifyOutcome::UncertainTimeout);
    let timeout_status: String = store
        .connection()
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = 'inv-card-timeout'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(timeout_status, "uncertain_timeout");

    fs::write(&mode_file, "ok").unwrap();
    let retry_after_timeout = short_dispatcher
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-timeout".into(),
                channel: "invoice".into(),
                priority: "P0".into(),
                title: "Timeout Card Retry".into(),
                body_summary: "Must be blocked".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(retry_after_timeout, NotifyOutcome::Deduplicated);
    assert_eq!(read_call_log(&call_log).len(), 5);

    // 6. Durable consecutive failures across separate dispatchers -> triggers local fallback on 2nd failure.
    fs::write(&mode_file, "fail").unwrap();
    let d1 = NotifyDispatcher::new();
    let f1 = d1
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-fail-1".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Card Fail 1".into(),
                body_summary: "Fail body 1".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(f1, NotifyOutcome::Failed);
    assert_eq!(
        store.get_kv("notify_consecutive_failures").unwrap(),
        Some("1".into())
    );
    assert!(!helper_log.exists());

    let d2 = NotifyDispatcher::new();
    let f2 = d2
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-fail-2".into(),
                channel: "invoice".into(),
                priority: "P0".into(),
                title: "Card Fail 2 13800138000".into(),
                body_summary: "Fail body 2".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &card_with_pii,
            day,
        )
        .await
        .unwrap();
    assert_eq!(f2, NotifyOutcome::FailedFallbackTriggered);
    assert_eq!(
        store.get_kv("notify_consecutive_failures").unwrap(),
        Some("2".into())
    );
    let helper_text = fs::read_to_string(&helper_log).unwrap();
    assert!(helper_text.contains("[PHONE_1]"));
    assert!(!helper_text.contains("13800138000"));

    // Non-object card_json fails closed before any DB write or subprocess call.
    let bad_card_res = d2
        .dispatch_card_at(
            &mut store,
            &cfg,
            tmp.path(),
            NotifyRequest {
                dedup_key: "inv-card-bad-json".into(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "Bad Card".into(),
                body_summary: "Not object".into(),
                is_hard_p0: false,
                dry_run: false,
            },
            &serde_json::json!("not-an-object"),
            day,
        )
        .await;
    assert!(bad_card_res.is_err());
}

#[tokio::test]
async fn test4_update_card_via_token_and_patch_feishu_card_strict_mocks_and_fail_closed() {
    let tmp = TempDir::new("update-patch-card");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_card_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let cfg = make_config(tmp.path(), &lark_bin, &helper_bin);

    // Verify strict mock rejects invalid flag on api POST card/update with exit 2.
    let bad_api = run_command(ProcRequest {
        program: lark_bin.to_str().unwrap(),
        args: &[
            "api",
            "POST",
            "/open-apis/interactive/v1/card/update",
            "--as",
            "bot",
            "--invalid-flag",
            "oops",
            "--data",
            "{\"token\":\"t\",\"card\":{}}",
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(5),
        max_output_bytes: 64 * 1024,
    })
    .await
    .unwrap();
    assert_eq!(bad_api.exit_code, 2);

    let tpl = fs::read_to_string(templates_dir().join("voice_confirm_card.json")).unwrap();
    let updated_card = render_card_template(
        &tpl,
        &[
            ("voice_job_id", "13800138000"),
            ("source_ref", "meeting_01.m4a"),
            ("recorded_date", "2026-12-20"),
            ("summary_markdown", "已确认联系 13800138000"),
        ],
    )
    .unwrap();

    // 1. update_card_via_token succeeds on {"ok": true} and {"code": 0}, redacting display text only.
    fs::write(&mode_file, "ok").unwrap();
    update_card_via_token(&cfg, "c-demo-token-001", &updated_card)
        .await
        .unwrap();

    fs::write(&mode_file, "code_zero").unwrap();
    update_card_via_token(&cfg, "c-demo-token-002", &updated_card)
        .await
        .unwrap();

    // 2. patch_feishu_card succeeds on {"ok": true} and {"code": 0}, redacting display text only.
    fs::write(&mode_file, "ok").unwrap();
    patch_feishu_card(&cfg, "om_card_001", &updated_card)
        .await
        .unwrap();

    fs::write(&mode_file, "code_zero").unwrap();
    patch_feishu_card(&cfg, "om_card_001", &updated_card)
        .await
        .unwrap();

    let calls = read_call_log(&call_log);
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0]["cmd"], "api POST card/update");
    assert_eq!(calls[0]["payload"]["token"], "c-demo-token-001");
    let token_md = calls[0]["payload"]["card"]["body"]["elements"][0]["content"]
        .as_str()
        .unwrap();
    assert!(!token_md.contains("13800138000"));
    assert!(token_md.contains("[PHONE_1]"));
    assert_eq!(
        calls[0]["payload"]["card"]["body"]["elements"][2]["columns"][0]["elements"][0]
            ["behaviors"][0]["value"]["voice_job_id"],
        "13800138000",
        "token update must preserve callback voice_job_id"
    );

    assert_eq!(calls[2]["cmd"], "im messages patch");
    assert_eq!(calls[2]["message_id"], "om_card_001");
    let patch_md = calls[2]["card"]["body"]["elements"][0]["content"]
        .as_str()
        .unwrap();
    assert!(!patch_md.contains("13800138000"));
    assert!(patch_md.contains("[PHONE_1]"));
    assert_eq!(
        calls[2]["card"]["body"]["elements"][2]["columns"][0]["elements"][0]["behaviors"][0]
            ["value"]["voice_job_id"],
        "13800138000",
        "patch update must preserve callback voice_job_id"
    );

    // 3. Fail-closed checks for update_card_via_token & patch_feishu_card.
    assert!(update_card_via_token(&cfg, "   ", &updated_card)
        .await
        .is_err());
    assert!(
        update_card_via_token(&cfg, "c-demo-token", &serde_json::json!([]))
            .await
            .is_err()
    );
    assert!(patch_feishu_card(&cfg, "   ", &updated_card).await.is_err());
    assert!(
        patch_feishu_card(&cfg, "om_card_001", &serde_json::json!(null))
            .await
            .is_err()
    );

    for bad_mode in [
        "fail",
        "ok_false",
        "code_nonzero",
        "nested_data_code_nonzero",
        "missing_status",
        "truncated_json",
    ] {
        fs::write(&mode_file, bad_mode).unwrap();
        assert!(
            update_card_via_token(&cfg, "c-demo-token", &updated_card)
                .await
                .is_err(),
            "update_card_via_token must fail closed on {bad_mode}"
        );
    }

    for bad_mode in [
        "fail",
        "ok_false",
        "code_nonzero",
        "missing_status",
        "truncated_json",
    ] {
        fs::write(&mode_file, bad_mode).unwrap();
        assert!(
            patch_feishu_card(&cfg, "om_card_001", &updated_card)
                .await
                .is_err(),
            "patch_feishu_card must fail closed on {bad_mode}"
        );
    }
}

#[tokio::test]
async fn test5_flood_collapse_never_collapses_interactive_cards_and_populates_sent_deliveries() {
    let tmp = TempDir::new("flood-cards");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mode_file = tmp.path().join("mode");
    let call_log = tmp.path().join("calls.jsonl");
    let helper_log = tmp.path().join("helper.log");

    let lark_bin = write_strict_lark_card_mock(&bin_dir, &mode_file, &call_log);
    let helper_bin = write_mock_helper(&bin_dir, &helper_log);
    let mut cfg = make_config(tmp.path(), &lark_bin, &helper_bin);
    cfg.global.flood_threshold_msgs = 2;

    let mut store = Store::open(&tmp.path().join("assistant.db")).unwrap();
    let dispatcher = NotifyDispatcher::new();
    let night = Local.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap();
    let next_morning = Local.with_ymd_and_hms(2026, 12, 21, 9, 5, 0).unwrap();

    let voice_tpl = fs::read_to_string(templates_dir().join("voice_confirm_card.json")).unwrap();
    let voice_card = render_card_template(
        &voice_tpl,
        &[
            ("voice_job_id", "vj_flood_01"),
            ("source_ref", "audio:flood.m4a"),
            ("recorded_date", "2026-12-20"),
            ("summary_markdown", "- 关键纪要不可折叠"),
        ],
    )
    .unwrap();
    let inv_tpl = fs::read_to_string(templates_dir().join("invoice_classify_card.json")).unwrap();
    let inv_card = render_card_template(
        &inv_tpl,
        &[
            ("job_id", "42"),
            ("vendor", "Acme Corp"),
            ("amount_display", "¥128.00"),
            ("summary", "办公用品发票"),
            ("warnings", "无异常"),
        ],
    )
    .unwrap();

    // Defer 3 plain-text alerts + 2 interactive cards during quiet hours.
    for i in 0..3 {
        let out = dispatcher
            .dispatch_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: format!("q-text-{i}"),
                    channel: "wechat".into(),
                    priority: "P2".into(),
                    title: format!("Text alert {i}"),
                    body_summary: format!("Plain text body {i}"),
                    is_hard_p0: false,
                    dry_run: false,
                },
                night,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    for (dedup_key, card) in [
        ("voice-confirm-vj_flood_01", &voice_card),
        ("inv-card-42-abcdef12", &inv_card),
    ] {
        let out = dispatcher
            .dispatch_card_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: dedup_key.into(),
                    channel: "invoice".into(),
                    priority: "P1".into(),
                    title: format!("Interactive {dedup_key}"),
                    body_summary: "Actionable card".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                card,
                night,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    // Morning flush: the 3 text items collapse into 1 flood summary,
    // while BOTH interactive cards MUST be delivered individually as `--msg-type interactive`!
    let flush = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), next_morning, false)
        .await
        .unwrap();
    assert!(
        flush.collapsed,
        "text backlog >= threshold should flood-collapse"
    );
    assert_eq!(flush.flushed_count, 5);
    assert_eq!(flush.sent_deliveries.len(), 3);

    assert!(flush.sent_deliveries.iter().any(|d| {
        d.dedup_key == "voice-confirm-vj_flood_01"
            && d.open_message_id == "om_card_001"
            && d.is_interactive
    }));
    assert!(flush.sent_deliveries.iter().any(|d| {
        d.dedup_key == "inv-card-42-abcdef12"
            && d.open_message_id == "om_card_001"
            && d.is_interactive
    }));
    assert!(flush.sent_deliveries.iter().any(|d| {
        d.dedup_key.starts_with("flood-summary-")
            && d.open_message_id == "om_card_001"
            && !d.is_interactive
    }));

    let calls = read_call_log(&call_log);
    assert_eq!(calls.len(), 3);
    let interactive_calls: Vec<_> = calls
        .iter()
        .filter(|c| c["vals"]["--msg-type"] == "interactive")
        .collect();
    let text_calls: Vec<_> = calls
        .iter()
        .filter(|c| c["vals"]["--msg-type"] == "text")
        .collect();
    assert_eq!(
        interactive_calls.len(),
        2,
        "both interactive cards must be sent individually"
    );
    assert_eq!(
        text_calls.len(),
        1,
        "text rows should collapse into 1 summary"
    );

    // Flood archive markdown must contain ONLY the 3 text keys, NEVER the interactive cards!
    let flood_files: Vec<PathBuf> = fs::read_dir(tmp.path().join("daily"))
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("flood_") && n.ends_with(".md"))
        })
        .collect();
    assert_eq!(flood_files.len(), 1);
    let flood_md = fs::read_to_string(&flood_files[0]).unwrap();
    assert!(flood_md.contains("q-text-0"));
    assert!(flood_md.contains("q-text-2"));
    assert!(!flood_md.contains("voice-confirm-vj_flood_01"));
    assert!(!flood_md.contains("inv-card-42-abcdef12"));

    // Case 2: 3 interactive cards and 0 text items with flood_threshold_msgs=2 -> NEVER collapsed!
    let night2 = Local.with_ymd_and_hms(2026, 12, 21, 23, 30, 0).unwrap();
    let morning2 = Local.with_ymd_and_hms(2026, 12, 22, 9, 5, 0).unwrap();
    for i in 0..3 {
        let out = dispatcher
            .dispatch_card_at(
                &mut store,
                &cfg,
                tmp.path(),
                NotifyRequest {
                    dedup_key: format!("voice-confirm-onlycard-{i}"),
                    channel: "voice".into(),
                    priority: "P2".into(),
                    title: format!("Card only {i}"),
                    body_summary: "Interactive card".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                &voice_card,
                night2,
            )
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::DeferredQuietHours);
    }

    let flush2 = dispatcher
        .flush_pending_queue_at(&mut store, &cfg, tmp.path(), morning2, false)
        .await
        .unwrap();
    assert!(
        !flush2.collapsed,
        "interactive-only backlog must never trigger flood collapse"
    );
    assert_eq!(flush2.flushed_count, 3);
    assert_eq!(flush2.sent_deliveries.len(), 3);
    assert!(flush2.sent_deliveries.iter().all(|d| d.is_interactive));
}
