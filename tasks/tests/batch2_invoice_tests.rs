use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::Local;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use workbench_core::config::{
    ChannelsConfig, Config, FeishuConfig, GlobalConfig, GroupsConfig, IntegrationsConfig,
    InvoiceConfig, InvoiceWidgetsConfig, LlmConfig, VoiceConfig, WechatConfig,
};
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::{NotifyDispatcher, NotifyOutcome};
use workbench_core::rusqlite::params;
use workbench_core::store::Store;
use workbench_core::CoreError;
use workbench_tasks::pipeline_invoice::{
    ack_card_callback, apply_buyer_title_gate_with_uscc, apply_card_classification,
    batch_id_to_uuid, build_approval_batches, build_approval_batches_with_options,
    buyer_matches_expected, buyer_matches_expected_with_uscc, extract_archive_safe,
    extract_pdf_text_tier1, get_invoice_job, handle_approval_status_event,
    handle_batch_card_callback, insert_invoice_job_if_new, parse_text_into_invoices,
    parse_xml_invoice, poll_wechat_invoice_attachments, poll_wechat_invoice_attachments_with_store,
    reconcile_deferred_invoice_cards, reconcile_pending_submit, render_invoice_classify_card,
    retry_pending_excel_writebacks, run, send_batch_submit_card, submit_approval_batch,
    sync_excel_with_lock, ApprovalFormSchema, BatchCardOutcome, BatchSubmitStatus,
    CardCallbackPayload, ParsedInvoiceCandidate,
};
use workbench_tasks::TaskContext;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("wb_b2_{prefix}_{}_{}", std::process::id(), id));
        fs::create_dir_all(&p).expect("create temp dir");
        Self { path: p }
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

fn generate_valid_uscc(prefix17: &str) -> String {
    const CHARSET: &[u8; 31] = b"0123456789ABCDEFGHJKLMNPQRTUWXY";
    const WEIGHTS: [u32; 17] = [
        1, 3, 9, 27, 19, 26, 16, 17, 20, 29, 25, 13, 8, 24, 10, 30, 28,
    ];
    let bytes = prefix17.as_bytes();
    assert_eq!(bytes.len(), 17);
    let mut sum = 0u32;
    for (i, &b) in bytes.iter().enumerate() {
        let pos = CHARSET.iter().position(|&c| c == b).expect("valid char");
        sum += (pos as u32) * WEIGHTS[i];
    }
    let check = CHARSET[((31 - (sum % 31)) % 31) as usize] as char;
    format!("{prefix17}{check}")
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut cursor);
        for (name, data) in entries {
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file(*name, opts).expect("start zip file");
            zw.write_all(data).expect("write zip data");
        }
        zw.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn find_openpyxl_python() -> Option<String> {
    if let Ok(p) = std::env::var("WORKBENCH_TEST_PYTHON") {
        let trimmed = p.trim();
        if !trimmed.is_empty() && Path::new(trimmed).exists() {
            return Some(trimmed.to_string());
        }
    }
    for bin in ["python3", "python"] {
        if let Ok(out) = std::process::Command::new(bin)
            .args(["-c", "import openpyxl; print(openpyxl.__version__)"])
            .output()
        {
            if out.status.success() {
                return Some(bin.to_string());
            }
        }
    }
    None
}

fn excel_append_script_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/excel_append.py")
}

fn write_strict_lark_dm_mock(dir: &Path, expected_user: &str) -> PathBuf {
    let p = dir.join("mock_lark_dm_b2.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if len(args) < 2 or args[0] != "im" or args[1] != "+messages-send":
    sys.stderr.write(f"unexpected lark-cli subcommand: {{args}}\n")
    sys.exit(2)
seen = {{}}
has_json = False
i = 2
while i < len(args):
    a = args[i]
    if a == "--json":
        has_json = True
        i += 1
    elif a in ("--as", "--user-id", "--msg-type", "--content", "--idempotency-key"):
        seen[a] = args[i + 1]
        i += 2
    else:
        sys.exit(2)
if (
    not has_json
    or seen.get("--as") != "bot"
    or seen.get("--user-id") != {expected_user:?}
    or not seen.get("--idempotency-key", "").strip()
):
    sys.exit(2)
idem = seen["--idempotency-key"].strip()
msg_type = seen.get("--msg-type")
payload = json.loads(seen["--content"])
if idem.startswith(("inv-card-", "inv-batch-card-")):
    if msg_type != "interactive":
        sys.stderr.write(f"expected interactive card for {{idem}}, got {{msg_type}}\n")
        sys.exit(2)
    if (
        not isinstance(payload, dict)
        or payload.get("schema") != "2.0"
        or not isinstance(payload.get("header"), dict)
        or not isinstance(payload.get("body"), dict)
        or not isinstance(payload["body"].get("elements"), list)
        or not payload["body"]["elements"]
    ):
        sys.stderr.write(f"invalid Card 2.0 payload: {{payload}}\n")
        sys.exit(2)
    raw = seen["--content"]
    for tok in ("{{{{job_id}}}}", "{{{{vendor}}}}", "{{{{amount_display}}}}", "{{{{summary}}}}", "{{{{warnings}}}}", "{{{{batch_id}}}}", "{{{{details_markdown}}}}"):
        if tok in raw:
            sys.stderr.write(f"unresolved placeholder {{tok}}\n")
            sys.exit(2)
else:
    if msg_type != "text":
        sys.stderr.write(f"expected plain text DM for {{idem}}, got {{msg_type}}\n")
        sys.exit(2)
    if not isinstance(payload, dict) or not payload.get("text"):
        sys.exit(2)
print(json.dumps({{"ok": True, "code": 0, "data": {{"message_id": "om_demo_card_901"}}}}))
"#
    );
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn base_config(home: &Path, root_dir: &Path) -> Config {
    Config {
        schema_version: 1,
        global: GlobalConfig {
            paused: false,
            notify_window: "00:00-23:59".into(),
            allow_hard_p0_night: true,
            flood_threshold_msgs: 50,
            flood_threshold_hours: 6,
            max_concurrent_tasks: 2,
            redact_outbound: true,
            dry_run: false,
            ipc_socket_path: None,
            workspace_dir: String::new(),
        },
        llm: LlmConfig {
            timeout_sec: 30,
            ..LlmConfig::default()
        },
        tasks: Default::default(),
        channels: ChannelsConfig {
            wechat: WechatConfig::default(),
            invoice: InvoiceConfig {
                chat_id: "50000000003@chatroom".into(),
                root_dir: root_dir.display().to_string(),
                ledger_filename: "reimbursement_ledger.xlsx".into(),
                expected_buyer_name: "Acme Corp".into(),
                expected_buyer_tax_id: generate_valid_uscc("91310000MA1FL8XQ3"),
                approval_code: "APPROVAL_CODE_DEMO_001".into(),
                widgets: InvoiceWidgetsConfig {
                    expense_type: "widget_exp_type".into(),
                    expense_content: "widget_exp_content".into(),
                    summary: "widget_summary".into(),
                    details: "widget_details".into(),
                    attachment: "widget_attachment".into(),
                },
                max_archive_depth: 2,
                max_extract_bytes: 30 * 1024 * 1024,
                max_archive_entries: 500,
                ..InvoiceConfig::default()
            },
            feishu: FeishuConfig {
                bot_app_id: "cli_demo_app".into(),
                user_open_id: "ou_demo_001".into(),
                ..Default::default()
            },
            voice: VoiceConfig::default(),
            integrations: IntegrationsConfig {
                swift_helper_bin: "workbench-helper".into(),
                python_bin: "python3".into(),
                lark_cli_bin: write_strict_lark_dm_mock(home, "ou_demo_001")
                    .display()
                    .to_string(),
                gh_bin: "gh".into(),
                ffmpeg_bin: "ffmpeg".into(),
                whisper_cli_bin: "whisper-cli".into(),
                ..Default::default()
            },
            ..Default::default()
        },
        groups: GroupsConfig::default(),
        persona: Default::default(),
    }
}

fn make_ctx(home: &Path, cfg: Config, dry_run: bool) -> TaskContext {
    let store = Store::open(&home.join("assistant.db")).expect("open store");
    TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store)),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run,
        force_digest: false,
        now: Local::now(),
    }
}

#[test]
fn test_excel_formula_injection_and_negative_credit_note() {
    let dir = TempDir::new("excel_formula");
    let script = excel_append_script_path();
    let xlsx_path = dir.path().join("ledger.xlsx");

    // 1. Always verify scripts/excel_append.py functions directly (works even without openpyxl via minimal in-memory stub,
    //    AND when real openpyxl is present runs full real .xlsx file roundtrip!).
    if let Some(py_bin) = find_openpyxl_python() {
        let append_input = dir.path().join("append.json");
        let payload = serde_json::json!({
            "records": [
                {
                    "folder": "待报销发票",
                    "filename": "inv_evil.pdf",
                    "invoice_number": "26442000000100000011",
                    "invoice_date": "2026-12-20",
                    "buyer_name": "=CMD|' /C calc'!A0",
                    "seller_name": "+1+1",
                    "item_content": "-1+1",
                    "amount": -120.50,
                    "remarks": "@SUM(A1)",
                    "doc_kind": "pdf_text",
                    "reimburse_mode": "real",
                    "expense_type": "\t=1",
                    "expense_content": "\r=2",
                    "payment_method": "  =HYPERLINK(\"http://example.com\")",
                    "status": "archived_excel",
                    "source_msg_id": "wx_msg_f1"
                },
                {
                    "folder": "待报销发票",
                    "filename": "inv_str_neg.pdf",
                    "invoice_number": "26442000000100000012",
                    "invoice_date": "2026-12-20",
                    "buyer_name": "Acme Corp",
                    "seller_name": "Vendor B",
                    "item_content": "红冲字符串金额",
                    "amount": "-88.25",
                    "remarks": "valid negative string",
                    "doc_kind": "xml",
                    "reimburse_mode": "real",
                    "status": "archived_excel",
                    "source_msg_id": "wx_msg_f2"
                },
                {
                    "folder": "待报销发票",
                    "filename": "inv_evil_amt.pdf",
                    "invoice_number": "26442000000100000013",
                    "invoice_date": "2026-12-20",
                    "buyer_name": "Acme Corp",
                    "seller_name": "Vendor C",
                    "item_content": "恶意公式金额",
                    "amount": "-1+1",
                    "doc_kind": "xml",
                    "reimburse_mode": "real",
                    "status": "archived_excel",
                    "source_msg_id": "wx_msg_f3"
                }
            ]
        });
        fs::write(&append_input, serde_json::to_vec(&payload).unwrap()).unwrap();
        let out = std::process::Command::new(&py_bin)
            .args([
                script.to_str().unwrap(),
                "--xlsx",
                xlsx_path.to_str().unwrap(),
                "--mode",
                "append",
                "--input",
                append_input.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "append failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Backfill with formula injection in status & approval_instance_code
        let backfill_input = dir.path().join("backfill.json");
        let bf_payload = serde_json::json!({
            "updates": [{
                "invoice_number": "26442000000100000011",
                "source_msg_id": "wx_msg_f1",
                "status": "=1+1",
                "approval_instance_code": "@EVIL()"
            }]
        });
        fs::write(&backfill_input, serde_json::to_vec(&bf_payload).unwrap()).unwrap();
        let out2 = std::process::Command::new(&py_bin)
            .args([
                script.to_str().unwrap(),
                "--xlsx",
                xlsx_path.to_str().unwrap(),
                "--mode",
                "backfill",
                "--input",
                backfill_input.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out2.status.success(),
            "backfill failed: {}",
            String::from_utf8_lossy(&out2.stderr)
        );

        let verify_py = r#"
import sys, openpyxl
wb = openpyxl.load_workbook(sys.argv[1])
ws = wb["发票清单"]
h = {ws.cell(1, c).value: c for c in range(1, ws.max_column + 1)}

assert ws.cell(2, h["购买方"]).value == "'=CMD|' /C calc'!A0"
assert ws.cell(2, h["销售方"]).value == "'+1+1"
assert ws.cell(2, h["项目内容"]).value == "'-1+1"
assert isinstance(ws.cell(2, h["金额"]).value, (int, float))
assert abs(ws.cell(2, h["金额"]).value - (-120.50)) < 1e-6
assert ws.cell(2, h["备注"]).value == "'@SUM(A1)"
assert ws.cell(2, h["费用类型"]).value == "'\t=1"
# XML 1.0 normalizes raw CR to LF on reload, while preserving the leading formula-escape quote!
assert ws.cell(2, h["费用内容"]).value in ("'\r=2", "'\n=2"), repr(ws.cell(2, h["费用内容"]).value)
assert ws.cell(2, h["付款方式"]).value.startswith("'")
assert ws.cell(2, h["报销状态"]).value == "'=1+1"
assert ws.cell(2, h["飞书审批单号"]).value == "'@EVIL()"

# Negative credit note string stays numeric float
assert isinstance(ws.cell(3, h["金额"]).value, (int, float))
assert abs(ws.cell(3, h["金额"]).value - (-88.25)) < 1e-6

# Non-numeric formula in 金额 is escaped as string
assert ws.cell(4, h["金额"]).value == "'-1+1"
print("FORMULA_OK")
"#;
        let check = std::process::Command::new(&py_bin)
            .args(["-c", verify_py, xlsx_path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "verify failed: {}",
            String::from_utf8_lossy(&check.stderr)
        );
    } else {
        // Fallback unit execution of sanitize_excel_cell & parse_finite_float in scripts/excel_append.py
        // even when system python3 lacks openpyxl.
        let probe_py = format!(
            r#"
import importlib.util, types, sys
fake_ox = types.ModuleType("openpyxl")
fake_styles = types.ModuleType("openpyxl.styles")
for name in ("Alignment", "Border", "Font", "PatternFill", "Side"):
    setattr(fake_styles, name, object)
fake_ox.Workbook = object
sys.modules["openpyxl"] = fake_ox
sys.modules["openpyxl.styles"] = fake_styles
spec = importlib.util.spec_from_file_location("excel_append", {script:?})
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
for bad in ("=CMD|' /C calc'!A0", "+1+1", "-1+1", "@SUM(A1)", "\t=1", "\r=2", "  =SUM(A1)"):
    res = mod.sanitize_excel_cell(bad)
    assert res == "'" + bad, f"failed to escape {{bad!r}}: got {{res!r}}"
assert mod.parse_finite_float(-120.50) == -120.50
assert mod.parse_finite_float("-88.25") == -88.25
assert mod.parse_finite_float("-1+1") is None
assert mod.sanitize_backfill_text("=1+1") == "'=1+1"
assert mod.sanitize_backfill_text("\t=1") == "'\t=1"
"#,
            script = script.display().to_string()
        );
        let out = std::process::Command::new("python3")
            .args(["-c", &probe_py])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "python3 formula unit check failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn test_excel_idempotent_append_dedup_and_backfill_etc_trans_isolation() {
    let Some(py_bin) = find_openpyxl_python() else {
        eprintln!("skipping real openpyxl dedup/backfill test: openpyxl python not found");
        return;
    };
    let dir = TempDir::new("excel_dedup_backfill");
    let script = excel_append_script_path();
    let xlsx_path = dir.path().join("ledger.xlsx");

    let run_py = |mode: &str, payload: &serde_json::Value| -> serde_json::Value {
        let inp = dir
            .path()
            .join(format!("in_{}.json", SEQ.fetch_add(1, Ordering::SeqCst)));
        fs::write(&inp, serde_json::to_vec(payload).unwrap()).unwrap();
        let out = std::process::Command::new(&py_bin)
            .args([
                script.to_str().unwrap(),
                "--xlsx",
                xlsx_path.to_str().unwrap(),
                "--mode",
                mode,
                "--input",
                inp.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "excel_append.py {mode} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. Append invoice + etc_trans (empty num) + etc_trans (linked num) + no-invoice receipt (all same source_msg_id!)
    //    PLUS within-batch duplicate of invoice and receipt.
    let batch1 = serde_json::json!({
        "records": [
            {
                "folder": "高速费抵票",
                "filename": "inv_main.xml",
                "invoice_code": "",
                "invoice_number": "26442000000111111111",
                "invoice_date": "2026-12-20",
                "buyer_name": "Acme Corp",
                "item_content": "高速通行费",
                "amount": 45.50,
                "doc_kind": "xml",
                "reimburse_mode": "offset",
                "status": "archived_excel",
                "source_msg_id": "wx_etc_msg_1"
            },
            {
                "folder": "高速费抵票",
                "filename": "inv_main_dup_in_batch.xml",
                "invoice_code": "",
                "invoice_number": "26442000000111111111",
                "invoice_date": "2026-12-20",
                "buyer_name": "Acme Corp",
                "item_content": "高速通行费重复",
                "amount": 45.50,
                "doc_kind": "xml",
                "reimburse_mode": "offset",
                "status": "archived_excel",
                "source_msg_id": "wx_etc_msg_1"
            },
            {
                "folder": "高速费抵票",
                "filename": "trans_empty_num.pdf",
                "invoice_code": "",
                "invoice_number": "",
                "invoice_date": "2026-12-20",
                "item_content": "ETC通行明细附件",
                "doc_kind": "etc_trans",
                "reimburse_mode": "offset",
                "status": "archived_excel",
                "source_msg_id": "wx_etc_msg_1"
            },
            {
                "folder": "高速费抵票",
                "filename": "trans_linked_num.pdf",
                "invoice_code": "",
                "invoice_number": "26442000000111111111",
                "invoice_date": "2026-12-20",
                "item_content": "ETC通行明细附件2",
                "doc_kind": "etc_trans",
                "reimburse_mode": "offset",
                "status": "archived_excel",
                "source_msg_id": "wx_etc_msg_1"
            },
            {
                "folder": "待报销发票/无发票报销",
                "filename": "receipt_only.png",
                "invoice_code": "",
                "invoice_number": "",
                "invoice_date": "2026-12-20",
                "item_content": "无票消费",
                "amount": 30.00,
                "doc_kind": "receipt_screenshot",
                "reimburse_mode": "real",
                "status": "archived_excel",
                "source_msg_id": "wx_etc_msg_1"
            },
            {
                "folder": "待报销发票/无发票报销",
                "filename": "receipt_only.png",
                "invoice_code": "",
                "invoice_number": "",
                "invoice_date": "2026-12-20",
                "item_content": "无票消费重复",
                "amount": 30.00,
                "doc_kind": "receipt_screenshot",
                "reimburse_mode": "real",
                "status": "archived_excel",
                "source_msg_id": "wx_etc_msg_1"
            }
        ]
    });
    let r1 = run_py("append", &batch1);
    assert_eq!(r1["ok"], true);
    assert_eq!(
        r1["written_rows"], 4,
        "within-batch duplicates must be skipped"
    );

    // 2. Retry exact same append payload -> 0 written_rows (idempotent!)
    let r2 = run_py("append", &batch1);
    assert_eq!(r2["ok"], true);
    assert_eq!(
        r2["written_rows"], 0,
        "cross-run duplicate append must write 0 rows"
    );

    // 3. Backfill targeting invoice_number + source_msg_id MUST update ONLY Row 2 (xml),
    //    NEVER trans_empty_num.pdf, trans_linked_num.pdf, or receipt_only.png!
    let bf1 = run_py(
        "backfill",
        &serde_json::json!({
            "updates": [{
                "source_msg_id": "wx_etc_msg_1",
                "invoice_number": "26442000000111111111",
                "status": "submitted",
                "approval_instance_code": "INST_ETC_001"
            }]
        }),
    );
    assert_eq!(bf1["written_rows"], 1);

    // 4. Backfill targeting empty invoice_number + source_msg_id + filename updates ONLY receipt_only.png!
    let bf2 = run_py(
        "backfill",
        &serde_json::json!({
            "updates": [{
                "source_msg_id": "wx_etc_msg_1",
                "invoice_number": "",
                "filename": "receipt_only.png",
                "status": "approved",
                "approval_instance_code": "INST_RCPT_002"
            }]
        }),
    );
    assert_eq!(bf2["written_rows"], 1);

    let verify_py = r#"
import sys, openpyxl
wb = openpyxl.load_workbook(sys.argv[1])
ws = wb["发票清单"]
h = {ws.cell(1, c).value: c for c in range(1, ws.max_column + 1)}
assert ws.max_row == 5, f"expected 1 header + 4 rows, got {ws.max_row}"

rows = {}
for r in range(2, ws.max_row + 1):
    fn = ws.cell(r, h["文件名"]).value
    rows[fn] = (ws.cell(r, h["报销状态"]).value, ws.cell(r, h["飞书审批单号"]).value)

assert rows["inv_main.xml"] == ("submitted", "INST_ETC_001"), rows
assert rows["trans_empty_num.pdf"] == ("archived_excel", None), rows
assert rows["trans_linked_num.pdf"] == ("archived_excel", None), rows
assert rows["receipt_only.png"] == ("approved", "INST_RCPT_002"), rows
"#;
    let check = std::process::Command::new(&py_bin)
        .args(["-c", verify_py, xlsx_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[tokio::test]
async fn test_sync_excel_ok_false_fail_closed_temp_0600_cleanup_and_retry_queue() {
    let dir = TempDir::new("excel_fail_closed_retry");
    let home = dir.path();
    let root_dir = home.join("invoices");
    fs::create_dir_all(root_dir.join("待分类")).unwrap();

    let mode_file = home.join("py_mode");
    let mock_py = home.join("mock_excel_strict.py");
    let mock_script = format!(
        r#"#!/usr/bin/env python3
import json, os, stat, sys
args = sys.argv[1:]
if len(args) != 7 or not args[0].endswith("excel_append.py"):
    sys.exit(2)
if args[1] != "--xlsx" or args[3] != "--mode" or args[5] != "--input":
    sys.exit(2)
mode = args[4]
inp = args[6]
# Enforce 0o600 permissions on temporary payload JSON!
perm = stat.S_IMODE(os.stat(inp).st_mode)
if perm != 0o600:
    sys.stderr.write(f"expected 0600 temp payload, got {{oct(perm)}}\n")
    sys.exit(2)
with open(inp, "r", encoding="utf-8") as fh:
    payload = json.load(fh)
behavior = open({mode_file:?}).read().strip()
if behavior == "ok_false":
    print(json.dumps({{"ok": False, "written_rows": 0, "deferred_locked": False}}))
    sys.exit(0)
if behavior == "fail_backfill" and mode == "backfill":
    sys.stderr.write("disk full on backfill\n")
    sys.exit(1)
count = len(payload.get("records", [])) if mode == "append" else len(payload.get("updates", []))
print(json.dumps({{"ok": True, "written_rows": count, "deferred_locked": False}}))
"#,
        mode_file = mode_file.display().to_string()
    );
    fs::write(&mock_py, mock_script).unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.python_bin = mock_py.display().to_string();
    let ctx = make_ctx(home, cfg.clone(), false);

    let f1 = root_dir.join("待分类/inv_ok_false.pdf");
    fs::write(&f1, b"%PDF-1.4\n%%sample").unwrap();
    let job_id = {
        let mut store = ctx.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_ok_false_1",
            &f1,
            "m_ok_1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000199999991".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                item_content: "办公用品".into(),
                amount_cents: Some(5000),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET card_message_id = 'om_ok_1', status = 'card_sent' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        id
    };

    // 1. ok=false with exit code 0 MUST fail closed, never mark written/archived_excel, AND clean up temp JSON!
    fs::write(&mode_file, "ok_false").unwrap();
    {
        let mut store = ctx.store.lock().await;
        let err = sync_excel_with_lock(
            &ctx,
            &mut store,
            "append",
            &[job_id],
            &serde_json::json!({ "records": [{"invoice_number": "26442000000199999991"}] }),
        )
        .await;
        assert!(err.is_err(), "ok=false must fail closed");
        let job = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(job.excel_writeback_status, "pending");
    }
    let leftover_jsons: Vec<_> = fs::read_dir(home.join("run"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("excel_payload_")
        })
        .collect();
    assert!(
        leftover_jsons.is_empty(),
        "RAII TempFileGuard must clean up temp payload JSON on error"
    );

    // 2. Classification while Excel is locked keeps status='classified_pending' + 'deferred_locked',
    //    excluded from batches, and heals to 'archived_excel' via retry_pending_excel_writebacks!
    fs::write(&mode_file, "ok").unwrap();
    let lock_path = root_dir.join("~$reimbursement_ledger.xlsx");
    fs::write(&lock_path, b"excel-lock").unwrap();
    {
        let mut store = ctx.store.lock().await;
        let after_cls = apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "classify_real".into(),
                job_id,
                callback_token: "tok_lock_1".into(),
                open_message_id: "om_ok_1".into(),
                reimburse_mode: Some("real".into()),
                expense_type: Some("常用报销".into()),
                expense_content: Some("办公用品".into()),
                payment_method: Some("微信/支付宝".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            after_cls.status, "classified_pending",
            "locked workbook MUST NOT prematurely transition job to archived_excel"
        );
        assert_eq!(after_cls.excel_writeback_status, "deferred_locked");
        assert!(build_approval_batches(&store, &cfg).unwrap().is_empty());
    }

    fs::remove_file(&lock_path).unwrap();
    {
        let mut store = ctx.store.lock().await;
        let healed = retry_pending_excel_writebacks(&ctx, &mut store)
            .await
            .unwrap();
        assert_eq!(healed, 1);
        let j = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(j.status, "archived_excel");
        assert_eq!(j.excel_writeback_status, "written");
    }

    // 3. Post-approval backfill failure queues deferred_locked + P1 alert (NEVER swallowed!),
    //    then retry_pending_excel_writebacks heals it to 'backfilled'!
    let mock_lark = home.join("mock_lark_bf.py");
    let lark_script = r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
FORM_DEF = [
    {"id": "widget_exp_type", "name": "费用类型", "type": "radioV2", "option": [{"value": "opt_t1", "text": "常用报销"}]},
    {"id": "widget_exp_content", "name": "费用内容", "type": "radioV2", "option": [{"value": "opt_c1", "text": "办公用品"}]},
    {"id": "widget_summary", "name": "费用汇总", "type": "formula"},
    {"id": "widget_details", "name": "费用明细", "type": "fieldList", "children": [
        {"id": "c_date", "name": "日期", "type": "date"},
        {"id": "c_pay", "name": "付款方式", "type": "radioV2", "option": [{"value": "opt_wx", "text": "微信/支付宝"}]},
        {"id": "c_amt", "name": "金额", "type": "amount"},
        {"id": "c_desc", "name": "内容", "type": "input"},
        {"id": "c_inv", "name": "开具发票", "type": "radioV2", "option": [{"value": "opt_yes", "text": "有发票"}]},
    ]},
    {"id": "widget_attachment", "name": "附件", "type": "attachmentV2"},
]
if args[:3] == ["approval", "approvals", "get"]:
    print(json.dumps({"ok": True, "code": 0, "data": {"is_external": False, "form": json.dumps(FORM_DEF)}}))
elif args[:3] == ["api", "POST", "/approval/openapi/v2/file/upload"]:
    print(json.dumps({"ok": True, "code": 0, "data": {"code": "FC_BF_001"}}))
elif args[:3] == ["approval", "instances", "create"]:
    print(json.dumps({"ok": True, "code": 0, "data": {"instance_code": "INST_BF_001"}}))
elif args[:2] == ["im", "+messages-send"]:
    if "--msg-type" not in args or args[args.index("--msg-type") + 1] != "text":
        sys.exit(2)
    payload = json.loads(args[args.index("--content") + 1])
    if not isinstance(payload, dict) or not isinstance(payload.get("text"), str):
        sys.exit(2)
    print(json.dumps({"ok": True, "code": 0, "data": {"message_id": "om_p1_alert"}}))
else:
    sys.exit(2)
"#;
    fs::write(&mock_lark, lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    let ctx2 = make_ctx(home, cfg.clone(), false);

    fs::write(&mode_file, "fail_backfill").unwrap();
    {
        let mut store = ctx2.store.lock().await;
        let batches = build_approval_batches(&store, &cfg).unwrap();
        assert_eq!(batches.len(), 1);
        let st = submit_approval_batch(&ctx2, &mut store, &batches[0])
            .await
            .unwrap();
        assert_eq!(
            st,
            BatchSubmitStatus::Submitted {
                instance_code: "INST_BF_001".into()
            }
        );
        let j = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(j.status, "submitted");
        assert_eq!(j.approval_instance_code, "INST_BF_001");
        assert_eq!(j.excel_writeback_status, "deferred_locked");
        let p1_notifs: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM notifications WHERE dedup_key LIKE 'inv-excel-backfill-fail-INST_BF_001-%' AND priority = 'P1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            p1_notifs, 1,
            "post-approval backfill failure must emit P1 alert"
        );
    }

    // Heal via retry_pending_excel_writebacks once Excel recovers!
    fs::write(&mode_file, "ok").unwrap();
    {
        let mut store = ctx2.store.lock().await;
        let healed = retry_pending_excel_writebacks(&ctx2, &mut store)
            .await
            .unwrap();
        assert_eq!(healed, 1);
        let j = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(j.status, "submitted");
        assert_eq!(j.excel_writeback_status, "backfilled");
    }
}

#[tokio::test]
async fn test_callback_full_auth_draft_set_field_and_manual_buyer_gates() {
    let dir = TempDir::new("callback_auth_gates");
    let home = dir.path();
    let root_dir = home.join("invoices");
    fs::create_dir_all(root_dir.join("待分类")).unwrap();

    let excel_calls_log = home.join("excel_calls.log");
    let mock_py = home.join("mock_excel_count.py");
    let py_script = format!(
        r#"#!/usr/bin/env python3
import json, sys
with open({log:?}, "a", encoding="utf-8") as fh:
    fh.write(" ".join(sys.argv[1:]) + "\n")
print(json.dumps({{"ok": True, "written_rows": 1, "deferred_locked": False}}))
"#,
        log = excel_calls_log.display().to_string()
    );
    fs::write(&mock_py, py_script).unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.python_bin = mock_py.display().to_string();
    let ctx = make_ctx(home, cfg, false);

    let f_usd = root_dir.join("待分类/usd_receipt.png");
    let f_mm = root_dir.join("待分类/buyer_mm.xml");
    let f_unbound = root_dir.join("待分类/unbound.pdf");
    fs::write(&f_usd, b"png").unwrap();
    fs::write(&f_mm, b"<xml/>").unwrap();
    fs::write(&f_unbound, b"%PDF").unwrap();

    let (id_usd, id_mm, id_unbound) = {
        let mut store = ctx.store.lock().await;
        let u = insert_invoice_job_if_new(
            &mut store,
            "sha_cb_usd",
            &f_usd,
            "m_u",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "receipt_screenshot".into(),
                invoice_date: "2026-12-20".into(),
                item_content: "Cloud hosting".into(),
                amount_cents: Some(4999),
                currency: "USD".into(),
                has_invoice: false,
                needs_manual_amount: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let m = insert_invoice_job_if_new(
            &mut store,
            "sha_cb_mm",
            &f_mm,
            "m_m",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "xml".into(),
                invoice_number: "26442000000888111222".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Wrong Buyer Ltd".into(),
                item_content: "办公采购".into(),
                amount_cents: Some(7500),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: true,
                buyer_mismatch: true,
                remarks: "购买方抬头不匹配或缺失，需卡片确认".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let ub = insert_invoice_job_if_new(
            &mut store,
            "sha_cb_ub",
            &f_unbound,
            "m_ub",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000888111333".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                amount_cents: Some(1000),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET card_message_id = 'om_usd_1', status = 'card_sent' WHERE id = ?1",
                params![u],
            )
            .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET card_message_id = 'om_mm_1', status = 'card_sent' WHERE id = ?1",
                params![m],
            )
            .unwrap();
        (u, m, ub)
    };

    let mut store = ctx.store.lock().await;

    // 1. Auth & allowlist rejections
    // Wrong operator
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_hacker".into(),
            action: "classify_real".into(),
            job_id: id_usd,
            open_message_id: "om_usd_1".into(),
            ..Default::default()
        }
    )
    .await
    .is_err());

    // Unknown action
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "evil_delete_all".into(),
            job_id: id_usd,
            open_message_id: "om_usd_1".into(),
            ..Default::default()
        }
    )
    .await
    .is_err());

    // Wrong open_message_id
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id: id_usd,
            open_message_id: "om_wrong_msg".into(),
            ..Default::default()
        }
    )
    .await
    .is_err());

    // Unbound job (never sent card)
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id: id_unbound,
            open_message_id: "".into(),
            ..Default::default()
        }
    )
    .await
    .is_err());

    // 2. Dropdown set_field MUST NOT move files or write Excel!
    let draft = apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "set_field".into(),
            job_id: id_usd,
            open_message_id: "om_usd_1".into(),
            event_id: "evt_draft_01".into(),
            field: Some("expense_type".into()),
            field_value: Some("运营费用".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(draft.expense_type, "运营费用");
    assert_eq!(draft.status, "card_sent");
    assert_eq!(draft.excel_writeback_status, "pending");
    assert!(
        f_usd.exists(),
        "set_field must NOT move file out of 待分类/"
    );
    assert!(!excel_calls_log.exists(), "set_field must NOT call Excel");

    // Replayed draft event_id rejected!
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "set_field".into(),
            job_id: id_usd,
            open_message_id: "om_usd_1".into(),
            event_id: "evt_draft_01".into(),
            field: Some("expense_type".into()),
            field_value: Some("项目产品".into()),
            ..Default::default()
        }
    )
    .await
    .is_err());

    // 3. Hard gate: needs_manual_amount blocks classify_real until manual amount confirmed!
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id: id_usd,
            callback_token: "tok_usd_blocked".into(),
            open_message_id: "om_usd_1".into(),
            expense_content: Some("技术开发费".into()),
            payment_method: Some("个人银行卡".into()),
            ..Default::default()
        }
    )
    .await
    .is_err());
    assert!(f_usd.exists());
    assert!(!excel_calls_log.exists());

    // Confirm manual amount, then classify_real succeeds!
    let usd_done = apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id: id_usd,
            callback_token: "tok_usd_ok".into(),
            open_message_id: "om_usd_1".into(),
            expense_content: Some("技术开发费".into()),
            payment_method: Some("个人银行卡".into()),
            manual_amount_cents: Some(4999),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(usd_done.status, "archived_excel");
    assert!(!usd_done.needs_manual_amount);
    assert!(!f_usd.exists());
    assert!(Path::new(&usd_done.file_path).exists());

    // Replaying final callback (same token OR new token) rejected!
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id: id_usd,
            callback_token: "tok_usd_ok".into(),
            open_message_id: "om_usd_1".into(),
            manual_amount_cents: Some(4999),
            ..Default::default()
        }
    )
    .await
    .is_err());

    // 4. Hard gate: buyer_mismatch blocks classify_real until confirm_buyer_mismatch!
    assert!(apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id: id_mm,
            callback_token: "tok_mm_blocked".into(),
            open_message_id: "om_mm_1".into(),
            expense_type: Some("常用报销".into()),
            expense_content: Some("办公用品".into()),
            payment_method: Some("对公支付".into()),
            manual_amount_cents: Some(7500),
            ..Default::default()
        }
    )
    .await
    .is_err());
    assert!(f_mm.exists());

    // Explicit draft confirm_buyer_mismatch records [buyer_confirmed] without moving file
    let mm_draft = apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_buyer_mismatch".into(),
            job_id: id_mm,
            open_message_id: "om_mm_1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(mm_draft.remarks.contains("[buyer_confirmed]"));
    assert_eq!(mm_draft.status, "card_sent");
    assert!(f_mm.exists());

    // Now classify_real succeeds!
    let mm_done = apply_card_classification(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id: id_mm,
            callback_token: "tok_mm_ok".into(),
            open_message_id: "om_mm_1".into(),
            expense_type: Some("常用报销".into()),
            expense_content: Some("办公用品".into()),
            payment_method: Some("对公支付".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(mm_done.status, "archived_excel");
    assert!(mm_done.remarks.contains("[buyer_confirmed]"));
}

#[tokio::test]
async fn test_d2_batch_grouping_currency_category_merge_and_etc_trans_attachment() {
    let dir = TempDir::new("d2_batch_grouping");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let folder_real = root_dir.join("待报销发票");
    let folder_toll = root_dir.join("高速费抵票");
    fs::create_dir_all(&folder_real).unwrap();
    fs::create_dir_all(&folder_toll).unwrap();

    let cfg = base_config(home, &root_dir);
    let mut store = Store::open(&home.join("assistant.db")).unwrap();

    let mk_file = |dir: &Path, name: &str, bytes: &[u8]| -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    };

    let p1 = mk_file(&folder_real, "r_cny_office.pdf", b"%PDF-1.4-office");
    let p2 = mk_file(&folder_real, "r_cny_proto.pdf", b"%PDF-1.4-proto");
    let p3 = mk_file(&folder_real, "r_usd_office.pdf", b"%PDF-1.4-usd");
    let p4 = mk_file(&folder_toll, "o_cny_toll.xml", b"<EInvoice/>");
    let p4_trans = mk_file(&folder_toll, "o_cny_trans.pdf", b"%PDF-1.4-trans-detail");
    let p5 = mk_file(&folder_real, "r_missing_date.pdf", b"%PDF-1.4-nodate");

    let mut seed_archived = |sha: &str,
                             path: &Path,
                             num: &str,
                             date: &str,
                             mode: &str,
                             exp_type: &str,
                             exp_content: &str,
                             currency: &str,
                             cents: i64,
                             etc_gid: &str|
     -> i64 {
        let id = insert_invoice_job_if_new(
            &mut store,
            sha,
            path,
            sha,
            etc_gid,
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: num.into(),
                invoice_date: date.into(),
                buyer_name: "Acme Corp".into(),
                item_content: format!("item_{sha}"),
                amount_cents: Some(cents),
                currency: currency.into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = ?1,
                     expense_type = ?2,
                     expense_content = ?3,
                     payment_method = '对公支付',
                     status = 'archived_excel'
                 WHERE id = ?4",
                params![mode, exp_type, exp_content, id],
            )
            .unwrap();
        id
    };

    let j1 = seed_archived(
        "s1",
        &p1,
        "26442000000200000001",
        "2026-12-20",
        "real",
        "常用报销",
        "办公用品",
        "CNY",
        10000,
        "",
    );
    let j2 = seed_archived(
        "s2",
        &p2,
        "26442000000200000002",
        "2026-12-20",
        "real",
        "项目产品",
        "培训与资料费",
        "CNY",
        20000,
        "",
    );
    let j3 = seed_archived(
        "s3",
        &p3,
        "26442000000200000003",
        "2026-12-20",
        "real",
        "常用报销",
        "办公用品",
        "USD",
        5000,
        "",
    );
    let j4 = seed_archived(
        "s4",
        &p4,
        "26442000000200000004",
        "2026-12-20",
        "offset",
        "其他",
        "其他（多笔或补票）",
        "CNY",
        4550,
        "etc_grp_001",
    );
    // Missing required invoice_date -> MUST be excluded!
    let _j5_invalid = seed_archived(
        "s5",
        &p5,
        "26442000000200000005",
        "",
        "real",
        "常用报销",
        "办公用品",
        "CNY",
        9999,
        "",
    );
    drop(seed_archived);
    // Linked etc_trans row (no amount!)
    insert_invoice_job_if_new(
        &mut store,
        "s4_trans",
        &p4_trans,
        "s4",
        "etc_grp_001",
        &ParsedInvoiceCandidate {
            item_index: 0,
            doc_kind: "etc_trans".into(),
            invoice_number: "26442000000200000004".into(),
            invoice_date: "2026-12-20".into(),
            item_content: "ETC通行明细附件".into(),
            amount_cents: None,
            currency: "CNY".into(),
            has_invoice: true,
            needs_manual_amount: false,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();

    // 1. Default strict D2 grouping: 4 batches (never mix currency, mode, or category!)
    let strict_batches = build_approval_batches(&store, &cfg).unwrap();
    assert_eq!(strict_batches.len(), 4);
    assert!(strict_batches.iter().any(|b| {
        b.reimburse_mode == "real"
            && b.currency == "CNY"
            && b.expense_type == "常用报销"
            && b.expense_content == "办公用品"
            && b.job_ids == vec![j1]
            && b.total_amount_cents == 10000
    }));
    assert!(strict_batches.iter().any(|b| {
        b.reimburse_mode == "real"
            && b.currency == "CNY"
            && b.expense_type == "项目产品"
            && b.expense_content == "培训与资料费"
            && b.job_ids == vec![j2]
            && b.total_amount_cents == 20000
    }));
    assert!(strict_batches.iter().any(|b| {
        b.reimburse_mode == "real"
            && b.currency == "USD"
            && b.job_ids == vec![j3]
            && b.total_amount_cents == 5000
    }));
    let offset_batch = strict_batches
        .iter()
        .find(|b| b.reimburse_mode == "offset")
        .expect("offset batch");
    assert_eq!(offset_batch.job_ids, vec![j4]);
    assert_eq!(offset_batch.total_amount_cents, 4550);
    assert_eq!(
        offset_batch.attachment_paths.len(),
        2,
        "linked etc_trans PDF must be attached alongside invoice without duplicating amount"
    );
    assert!(offset_batch.attachment_paths.contains(&p4));
    assert!(offset_batch.attachment_paths.contains(&p4_trans));
    assert_eq!(
        offset_batch.total_attachment_bytes,
        b"<EInvoice/>".len() + b"%PDF-1.4-trans-detail".len()
    );

    // 2. Explicit heterogeneous merge: merges real+CNY into 其他 / 其他（多笔或补票）,
    //    while STILL strictly separating USD and offset!
    let merged_batches = build_approval_batches_with_options(&store, &cfg, true).unwrap();
    assert_eq!(merged_batches.len(), 3);
    let real_cny = merged_batches
        .iter()
        .find(|b| b.reimburse_mode == "real" && b.currency == "CNY")
        .expect("merged real CNY batch");
    assert_eq!(real_cny.job_ids, vec![j1, j2]);
    assert_eq!(real_cny.total_amount_cents, 30000);
    assert_eq!(real_cny.expense_type, "其他");
    assert_eq!(real_cny.expense_content, "其他（多笔或补票）");
}

#[tokio::test]
async fn test_real_approval_flow_schema_cache_upload_submit_reconcile_and_status_event() {
    let dir = TempDir::new("real_approval_e2e");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let folder_real = root_dir.join("待报销发票");
    fs::create_dir_all(&folder_real).unwrap();

    let trace_file = home.join("lark_trace.jsonl");
    let mode_file = home.join("lark_behavior");
    let uploaded_state = home.join("reconcile_map.json");
    fs::write(&mode_file, "ok").unwrap();
    fs::write(&uploaded_state, "{}").unwrap();

    let mock_py = home.join("mock_excel_e2e.py");
    fs::write(
        &mock_py,
        r#"#!/usr/bin/env python3
import json, sys
if len(sys.argv) != 8 or sys.argv[2] != "--xlsx" or sys.argv[4] != "--mode" or sys.argv[6] != "--input":
    sys.exit(2)
print(json.dumps({"ok": True, "written_rows": 1, "deferred_locked": False}))
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_lark = home.join("mock_lark_approval_strict.py");
    let lark_script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
trace_path = {trace:?}
behavior = open({mode:?}).read().strip()
rec_path = {rec:?}

with open(trace_path, "a", encoding="utf-8") as tf:
    tf.write(json.dumps(args) + "\n")

FORM_DEF = [
    {{"id": "widget_exp_type", "name": "费用类型", "type": "radioV2", "option": [
        {{"value": "opt_type_common", "text": "常用报销"}},
        {{"value": "opt_type_other", "text": "其他"}},
    ]}},
    {{"id": "widget_exp_content", "name": "费用内容", "type": "radioV2", "option": [
        {{"value": "opt_cnt_office", "text": "办公用品"}},
        {{"value": "opt_cnt_multi", "text": "其他（多笔或补票）"}},
    ]}},
    {{"id": "widget_summary", "name": "费用汇总", "type": "formula"}},
    {{"id": "widget_details", "name": "费用明细", "type": "fieldList", "children": [
        {{"id": "child_date", "name": "日期（年-月-日）", "type": "date"}},
        {{"id": "child_pay", "name": "付款方式", "type": "radioV2", "option": [
            {{"value": "opt_pay_corp", "text": "对公支付"}},
            {{"value": "opt_pay_wire", "text": "汇款"}},
        ]}},
        {{"id": "child_amt", "name": "金额", "type": "amount"}},
        {{"id": "child_desc", "name": "内容", "type": "input"}},
        {{"id": "child_inv", "name": "开具发票", "type": "radioV2", "option": [
            {{"value": "opt_inv_yes", "text": "有发票"}},
            {{"value": "opt_inv_no", "text": "无发票"}},
        ]}},
    ]}},
    {{"id": "widget_attachment", "name": "附件", "type": "attachmentV2"}},
]

if args[:3] == ["approval", "approvals", "get"]:
    if args != ["approval", "approvals", "get", "--approval-code", "APPROVAL_CODE_DEMO_001", "--as", "user", "--json"]:
        sys.stderr.write(f"invalid approvals get args: {{args}}\n")
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"approval_code": "APPROVAL_CODE_DEMO_001", "is_external": False, "form": json.dumps(FORM_DEF)}}}}))
elif args[:3] == ["api", "POST", "/approval/openapi/v2/file/upload"]:
    if behavior == "fail_upload":
        print(json.dumps({{"ok": False, "code": 9999, "msg": "upload failed"}}))
        sys.exit(1)
    if "--as" not in args or args[args.index("--as") + 1] != "bot" or "--file" not in args or "--data" not in args or "--json" not in args:
        sys.exit(2)
    farg = args[args.index("--file") + 1]
    if not farg.startswith("content=") or not os.path.exists(farg[len("content="):]):
        sys.exit(2)
    dobj = json.loads(args[args.index("--data") + 1])
    if dobj.get("type") != "attachment" or not dobj.get("name"):
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"code": "FC_" + dobj["name"]}}}}))
elif args[:3] == ["approval", "instances", "create"]:
    # Strictly forbid deprecated --approval-code and --form flags!
    if "--approval-code" in args or "--form" in args:
        sys.stderr.write("deprecated --approval-code/--form flags rejected\n")
        sys.exit(2)
    if len(args) != 9 or args[3] != "--data" or args[5:] != ["--as", "user", "--yes", "--json"]:
        sys.stderr.write(f"unexpected create args: {{args}}\n")
        sys.exit(2)
    body = json.loads(args[4])
    assert body["approval_code"] == "APPROVAL_CODE_DEMO_001"
    assert len(body["uuid"]) == 36 and body["uuid"].count("-") == 4
    form = json.loads(body["form"])
    by_id = {{w["id"]: w for w in form}}
    # Verify radioV2 values are resolved option IDs, NOT raw display strings!
    assert by_id["widget_exp_type"]["value"] in ("opt_type_common", "opt_type_other"), by_id["widget_exp_type"]
    assert by_id["widget_exp_content"]["value"] in ("opt_cnt_office", "opt_cnt_multi"), by_id["widget_exp_content"]
    assert isinstance(by_id["widget_attachment"]["value"], list) and len(by_id["widget_attachment"]["value"]) >= 1
    rows = by_id["widget_details"]["value"]
    assert isinstance(rows, list) and len(rows) >= 1
    for row in rows:
        rmap = {{c["id"]: c for c in row}}
        assert "+08:00" in rmap["child_date"]["value"]
        assert rmap["child_pay"]["value"] in ("opt_pay_corp", "opt_pay_wire")
        assert isinstance(rmap["child_amt"]["value"], (int, float))
        assert rmap["child_amt"]["currency"] == "CNY"
        assert rmap["child_inv"]["value"] in ("opt_inv_yes", "opt_inv_no")

    if behavior == "create_error_code":
        # Persist instance on server side to simulate ambiguous timeout/error where server created it
        rec = json.loads(open(rec_path).read())
        rec["INST_REC_002"] = {{"uuid": body["uuid"], "form": body["form"], "status": "PENDING"}}
        open(rec_path, "w").write(json.dumps(rec))
        print(json.dumps({{"ok": True, "code": 1395001, "msg": "transient status error"}}))
        sys.exit(0)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": "INST_LIVE_001"}}}}))
elif args[:3] == ["approval", "instances", "initiated"]:
    if behavior == "fail_initiated":
        sys.stderr.write("network down\n")
        sys.exit(1)
    if args != ["approval", "instances", "initiated", "--definition-code", "APPROVAL_CODE_DEMO_001", "--as", "user", "--page-all", "--page-limit", "5", "--json"]:
        sys.stderr.write(f"unexpected initiated args: {{args}}\n")
        sys.exit(2)
    rec = json.loads(open(rec_path).read())
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instances": [{{"instance_code": k}} for k in rec.keys()]}}}}))
elif args[:3] == ["approval", "instances", "get"]:
    if len(args) != 8 or args[3] != "--instance-code" or args[5:] != ["--as", "user", "--json"]:
        sys.exit(2)
    ic = args[4]
    rec = json.loads(open(rec_path).read())
    info = rec.get(ic)
    if not info:
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": ic, "uuid": info["uuid"], "form": info["form"], "status": info["status"]}}}}))
elif args[:2] == ["im", "+messages-send"]:
    if "--msg-type" not in args or args[args.index("--msg-type") + 1] != "text":
        sys.exit(2)
    payload = json.loads(args[args.index("--content") + 1])
    if not isinstance(payload, dict) or not isinstance(payload.get("text"), str):
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"message_id": "om_status_dm"}}}}))
else:
    sys.stderr.write(f"unexpected lark-cli invocation: {{args}}\n")
    sys.exit(2)
"#,
        trace = trace_file.display().to_string(),
        mode = mode_file.display().to_string(),
        rec = uploaded_state.display().to_string(),
    );
    fs::write(&mock_lark, lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.python_bin = mock_py.display().to_string();
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    let ctx = make_ctx(home, cfg.clone(), false);

    let f1 = folder_real.join("b1.pdf");
    let f2 = folder_real.join("b2.pdf");
    fs::write(&f1, b"%PDF-1.4-b1").unwrap();
    fs::write(&f2, b"%PDF-1.4-b2").unwrap();

    let (id1, id2) = {
        let mut store = ctx.store.lock().await;
        let a = insert_invoice_job_if_new(
            &mut store,
            "sha_e2e_1",
            &f1,
            "m_e1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000300000001".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                item_content: "购买办公打印纸".into(),
                amount_cents: Some(12345),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let b = insert_invoice_job_if_new(
            &mut store,
            "sha_e2e_2",
            &f2,
            "m_e2",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000300000002".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                item_content: "补票汇总".into(),
                amount_cents: Some(6789),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET reimburse_mode = 'real', expense_type = '常用报销', expense_content = '办公用品', payment_method = '汇款', status = 'archived_excel' WHERE id = ?1",
                params![a],
            )
            .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET reimburse_mode = 'offset', expense_type = '其他', expense_content = '其他（多笔或补票）', payment_method = '对公支付', status = 'archived_excel' WHERE id = ?1",
                params![b],
            )
            .unwrap();
        (a, b)
    };

    let batches = {
        let store = ctx.store.lock().await;
        build_approval_batches(&store, &cfg).unwrap()
    };
    assert_eq!(batches.len(), 2);
    let b_real = batches.iter().find(|b| b.reimburse_mode == "real").unwrap();
    let b_off = batches
        .iter()
        .find(|b| b.reimburse_mode == "offset")
        .unwrap();
    assert_eq!(batch_id_to_uuid(&b_real.batch_id).len(), 36);
    assert_eq!(
        batch_id_to_uuid(&b_real.batch_id),
        batch_id_to_uuid(&b_real.batch_id)
    );

    let mut store = ctx.store.lock().await;

    // 1. Upload failure fails closed BEFORE pending_submit!
    fs::write(&mode_file, "fail_upload").unwrap();
    assert!(submit_approval_batch(&ctx, &mut store, b_real)
        .await
        .is_err());
    assert_eq!(
        get_invoice_job(&store, id1).unwrap().unwrap().status,
        "archived_excel",
        "upload failure must NOT leave job stuck in pending_submit"
    );

    // 2. Submit real batch cleanly -> uses cached schema from step 1, uploads file, creates instance!
    fs::write(&mode_file, "ok").unwrap();
    let st1 = submit_approval_batch(&ctx, &mut store, b_real)
        .await
        .unwrap();
    assert_eq!(
        st1,
        BatchSubmitStatus::Submitted {
            instance_code: "INST_LIVE_001".into()
        }
    );
    let j1 = get_invoice_job(&store, id1).unwrap().unwrap();
    assert_eq!(j1.status, "submitted");
    assert_eq!(j1.approval_instance_code, "INST_LIVE_001");
    assert_eq!(j1.excel_writeback_status, "backfilled");

    // 3. Submit offset batch with non-zero Feishu code -> PendingSubmitUncertain!
    fs::write(&mode_file, "create_error_code").unwrap();
    let st2 = submit_approval_batch(&ctx, &mut store, b_off)
        .await
        .unwrap();
    assert!(matches!(
        st2,
        BatchSubmitStatus::PendingSubmitUncertain { .. }
    ));
    assert_eq!(
        get_invoice_job(&store, id2).unwrap().unwrap().status,
        "pending_submit"
    );

    // Verify approvals get was called ONLY ONCE across all 3 attempts (runtime_kv cache hit!)
    let trace_lines: Vec<Vec<String>> = fs::read_to_string(&trace_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let approvals_get_calls = trace_lines
        .iter()
        .filter(|a| a.len() >= 3 && a[0] == "approval" && a[1] == "approvals" && a[2] == "get")
        .count();
    assert_eq!(
        approvals_get_calls, 1,
        "approval form schema must be cached in runtime_kv"
    );

    // 4. Reconcile fails closed when `instances initiated` fails!
    fs::write(&mode_file, "fail_initiated").unwrap();
    assert!(
        reconcile_pending_submit(&ctx, &mut store).await.is_err(),
        "reconcile_pending_submit must fail closed on CLI error"
    );

    // 5. Reconcile succeeds via `instances initiated` + `instances get` matching uuid!
    fs::write(&mode_file, "ok").unwrap();
    let rec = reconcile_pending_submit(&ctx, &mut store).await.unwrap();
    assert_eq!(rec.len(), 1);
    assert!(rec[0].resolved);
    assert_eq!(rec[0].new_status, "submitted");
    assert_eq!(rec[0].approval_instance_code, "INST_REC_002");

    // 6. handle_approval_status_event: PENDING ignored, APPROVED updates DB+Excel+DM, replay/late REJECTED immutable!
    assert_eq!(
        handle_approval_status_event(&ctx, &mut store, "INST_LIVE_001", "PENDING")
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        handle_approval_status_event(&ctx, &mut store, "INST_LIVE_001", "APPROVED")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        get_invoice_job(&store, id1).unwrap().unwrap().status,
        "approved"
    );
    // Late REJECTED on already-approved job MUST be a no-op (immutable terminal state)
    assert_eq!(
        handle_approval_status_event(&ctx, &mut store, "INST_LIVE_001", "REJECTED")
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        get_invoice_job(&store, id1).unwrap().unwrap().status,
        "approved"
    );

    // REJECTED on INST_REC_002 updates DB to rejected!
    assert_eq!(
        handle_approval_status_event(&ctx, &mut store, "INST_REC_002", "REJECTED")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        get_invoice_job(&store, id2).unwrap().unwrap().status,
        "rejected"
    );
}

async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (HashMap<String, String>, Vec<u8>) {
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
                let head_str = String::from_utf8_lossy(&raw[..pos]);
                for line in head_str.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(he) = header_end {
            if raw.len() >= he + content_len {
                break;
            }
        }
    }
    let he = header_end.unwrap_or(raw.len());
    let head_str = String::from_utf8_lossy(&raw[..he]);
    let mut headers = HashMap::new();
    for line in head_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let body = raw[he..raw.len().min(he + content_len)].to_vec();
    (headers, body)
}

#[tokio::test]
async fn test_wechat_mcp_real_polling_path_traversal_and_error_surfacing() {
    let dir = TempDir::new("wechat_mcp_invoice");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let buyer_uscc = generate_valid_uscc("91310000MA1FL8XQ3");
    let xml_payload = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <EInvoice>
            <Header><EIid>26442000000777888999</EIid><IssueTime>2026-12-20</IssueTime></Header>
            <BuyerInformation><BuyerName>Acme Corp</BuyerName><BuyerIdNum>{buyer_uscc}</BuyerIdNum></BuyerInformation>
            <SellerInformation><SellerName>Toll Operator</SellerName></SellerInformation>
            <BasicInformation><TaxInclusiveTotalAmount>66.80</TaxInclusiveTotalAmount><ItemName>通行费</ItemName></BasicInformation>
        </EInvoice>"#
    );
    let xml_bytes = xml_payload.into_bytes();
    let xml_split = xml_bytes.len() / 2;
    let img_bytes = b"\x89PNG\r\n\x1a\nFAKE_RECEIPT_IMG".to_vec();

    let server_fail = Arc::new(AtomicUsize::new(0));
    let server_fail_bg = Arc::clone(&server_fail);
    let empty_chunk_mode = Arc::new(AtomicUsize::new(0));
    let empty_chunk_bg = Arc::clone(&empty_chunk_mode);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mcp_url = format!("http://127.0.0.1:{}/mcp", addr.port());

    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (headers, body) = read_http_request(&mut sock).await;
            if server_fail_bg.load(Ordering::SeqCst) == 1 {
                let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail";
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
                continue;
            }
            assert_eq!(
                headers.get("mcp-protocol-version").map(String::as_str),
                Some("2025-11-25")
            );
            assert!(
                headers.get("accept").is_some_and(
                    |a| a.contains("application/json") && a.contains("text/event-stream")
                )
            );

            let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = req.get("id").cloned().unwrap_or(serde_json::json!(1));

            if method == "initialize" {
                let sse = format!(
                    "event: message\ndata: {}\n\n",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"protocolVersion": "2025-11-25", "capabilities": {}}
                    })
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess_inv_001\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
                continue;
            }
            assert_eq!(
                headers.get("mcp-session-id").map(String::as_str),
                Some("sess_inv_001")
            );
            if method == "notifications/initialized" {
                let resp =
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
                continue;
            }
            assert_eq!(method, "tools/call");
            let tool = req
                .pointer("/params/name")
                .and_then(|v| v.as_str())
                .unwrap();
            let args = req.pointer("/params/arguments").unwrap();

            let result = match tool {
                "accounts.list" => serde_json::json!({
                    "structuredContent": {
                        "accounts": [{"account_id": "wx_acct_demo", "instance_id": "inst_1", "login_generation": 3}]
                    }
                }),
                "messages.query" => {
                    assert_eq!(args["account_id"], "wx_acct_demo");
                    assert_eq!(args["conversation_id"], "50000000003@chatroom");
                    assert!(
                        args.get("limit").is_none(),
                        "deprecated limit param rejected"
                    );
                    assert_eq!(args["recent_count"], 30);
                    serde_json::json!({
                        "structuredContent": {
                            "messages": [
                                {
                                    "message_ref": "../../etc/passwd",
                                    "attachments": [{
                                        "media_ref": "file_ref_xml_1",
                                        "file_name": "../../evil_inv.xml",
                                        "read_tool": "messages.read_file",
                                        "type": "file"
                                    }]
                                },
                                {
                                    "message_ref": "wx_img_msg_2",
                                    "attachments": [{
                                        "media_ref": "img_ref_1",
                                        "file_name": "",
                                        "read_tool": "messages.read_media",
                                        "type": "image"
                                    }]
                                }
                            ],
                            "has_more": false
                        }
                    })
                }
                "messages.read_file" => {
                    assert_eq!(args["account_id"], "wx_acct_demo");
                    assert_eq!(args["media_ref"], "file_ref_xml_1");
                    assert_eq!(args["allow_download"], false);
                    let offset = args["byte_offset"].as_u64().unwrap() as usize;
                    if empty_chunk_bg.load(Ordering::SeqCst) == 1 && offset > 0 {
                        serde_json::json!({
                            "structuredContent": {
                                "content_base64": "",
                                "eof": false,
                                "has_more": true,
                                "next_offset": offset,
                                "source_version": "sv_1"
                            }
                        })
                    } else if offset == 0 {
                        serde_json::json!({
                            "structuredContent": {
                                "content_base64": encode_base64(&xml_bytes[..xml_split]),
                                "eof": false,
                                "has_more": true,
                                "next_offset": xml_split,
                                "total_size": xml_bytes.len(),
                                "source_version": "sv_1"
                            }
                        })
                    } else {
                        assert_eq!(args["source_version"], "sv_1");
                        serde_json::json!({
                            "structuredContent": {
                                "content_base64": encode_base64(&xml_bytes[offset..]),
                                "eof": true,
                                "has_more": false,
                                "total_size": xml_bytes.len(),
                                "source_version": "sv_1"
                            }
                        })
                    }
                }
                "messages.read_media" => {
                    assert_eq!(args["account_id"], "wx_acct_demo");
                    assert_eq!(args["media_ref"], "img_ref_1");
                    assert_eq!(args["representation"], "source");
                    assert_eq!(args["allow_download"], false);
                    serde_json::json!({
                        "content": [{
                            "type": "image",
                            "data": encode_base64(&img_bytes),
                            "mimeType": "image/png"
                        }]
                    })
                }
                other => {
                    let err_body = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": format!("unsupported tool {other}")}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err_body.len(),
                        err_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                    continue;
                }
            };

            let resp_body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.wechat.mcp_url = mcp_url.clone();
    let ctx = make_ctx(home, cfg.clone(), false);

    // 1. Empty chunk while has_more=true MUST fail closed!
    empty_chunk_mode.store(1, Ordering::SeqCst);
    assert!(
        poll_wechat_invoice_attachments(&ctx, &staging)
            .await
            .is_err(),
        "empty chunk while has_more=true must fail closed"
    );

    // 2. Normal poll downloads both file (2 chunks) and image (read_media), sanitizes ../../etc/passwd strictly inside staging_dir!
    empty_chunk_mode.store(0, Ordering::SeqCst);
    let outcome = run(&ctx).await.unwrap();
    assert_eq!(outcome.status, "ok");
    assert_eq!(outcome.fetched_count, 2);
    assert!(outcome.inserted_count >= 1);

    // Verify all downloaded files reside strictly inside staging_dir with 0600 permissions
    let canon_staging = fs::canonicalize(&staging).unwrap();
    let entries: Vec<PathBuf> = fs::read_dir(&staging)
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    assert_eq!(entries.len(), 2);
    for p in &entries {
        let cp = fs::canonicalize(p).unwrap();
        assert!(cp.starts_with(&canon_staging));
        let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "downloaded attachment must be 0600");
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(!name.contains(".."));
    }

    // Verify XML invoice ingested AND card_message_id persisted with status='card_sent'!
    {
        let store = ctx.store.lock().await;
        let (inv_num, amt, card_mid, status): (String, Option<i64>, String, String) = store
            .connection()
            .query_row(
                "SELECT invoice_number, amount_cents, card_message_id, status
                 FROM invoice_jobs WHERE doc_kind = 'xml'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(inv_num, "26442000000777888999");
        assert_eq!(amt, Some(6680));
        assert_eq!(card_mid, "om_demo_card_901");
        assert_eq!(status, "card_sent");
    }

    // 3. MCP 500 error MUST surface as Err when staging is empty (NOT silently return Ok!)
    let dir_fail = TempDir::new("wechat_mcp_err_surface");
    let root_fail = dir_fail.path().join("invoices");
    let mut cfg_fail = base_config(dir_fail.path(), &root_fail);
    cfg_fail.channels.wechat.mcp_url = mcp_url;
    let ctx_fail = make_ctx(dir_fail.path(), cfg_fail, false);

    server_fail.store(1, Ordering::SeqCst);
    assert!(
        run(&ctx_fail).await.is_err(),
        "MCP HTTP 500 with empty staging must surface as Err"
    );

    // When a local staging file exists + MCP 500 -> surfaces as status='partial' with error_summary!
    fs::create_dir_all(root_fail.join("待分类")).unwrap();
    fs::write(
        root_fail.join("待分类/local.xml"),
        "<EInvoice><EIid>26442000000555666777</EIid><BuyerName>Acme Corp</BuyerName><TaxInclusiveTotalAmount>12.34</TaxInclusiveTotalAmount></EInvoice>",
    )
    .unwrap();
    let partial_out = run(&ctx_fail).await.unwrap();
    assert_eq!(partial_out.status, "partial");
    assert!(partial_out.error_summary.contains("wechat_poll"));
    assert_eq!(partial_out.inserted_count, 1);

    handle.abort();
}

#[tokio::test]
async fn test_e_invoice_xml_two_column_regex_uscc_fallback_large_etc_zip_and_path_bounds() {
    // 1. 数电票 <EIid> + <TaxInclusiveTotalAmount>
    let buyer_uscc = generate_valid_uscc("91310000MA1FL8XQ3");
    let e_xml = format!(
        r#"<EInvoice>
            <Header><EIid>26442000000987654321</EIid><IssueTime>2026年12月20日</IssueTime></Header>
            <BuyerInformation><BuyerName>Acme Corp</BuyerName><BuyerIdNum>{buyer_uscc}</BuyerIdNum></BuyerInformation>
            <SellerInformation><SellerName>Digital Vendor</SellerName></SellerInformation>
            <BasicInformation><TaxInclusiveTotalAmount>321.09</TaxInclusiveTotalAmount><ItemName>技术服务</ItemName></BasicInformation>
        </EInvoice>"#
    );
    let cand = parse_xml_invoice(&e_xml).unwrap();
    assert_eq!(cand.invoice_number, "26442000000987654321");
    assert_eq!(cand.invoice_date, "2026-12-20");
    assert_eq!(cand.amount_cents, Some(32109));

    // 2. Two-column buyer/seller regex on the same line
    let two_col = "发票号码：26442000000444555666\n购买方名称：Acme Corp   销售方名称：Demo Supplier Co\n价税合计：¥88.00";
    let parsed = parse_text_into_invoices(two_col, "pdf_text");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].buyer_name, "Acme Corp");
    assert_eq!(parsed[0].seller_name, "Demo Supplier Co");
    assert_eq!(parsed[0].amount_cents, Some(8800));

    // 3. Buyer gate Fail-Closed when expected buyer is unconfigured + USCC fallback when OCR garbles name!
    assert!(
        !buyer_matches_expected("Acme Corp", ""),
        "empty expected_buyer must fail closed"
    );
    assert!(
        !buyer_matches_expected_with_uscc("Acme Corp", &buyer_uscc, "", ""),
        "empty expected buyer name AND tax id must fail closed"
    );
    let noisy_uscc = buyer_uscc.replacen('0', "O", 2).replacen('1', "l", 1);
    assert!(
        buyer_matches_expected_with_uscc(
            "Acne C0rp (OCR garbled)",
            &noisy_uscc,
            "Acme Corp",
            &buyer_uscc
        ),
        "valid company USCC must rescue garbled OCR buyer name"
    );
    let mut garbled_cand = ParsedInvoiceCandidate {
        doc_kind: "image_ocr".into(),
        invoice_number: "26442000000123123123".into(),
        buyer_name: "Acne C0rp".into(),
        buyer_tax_id: noisy_uscc,
        amount_cents: Some(5000),
        currency: "CNY".into(),
        has_invoice: true,
        ..Default::default()
    };
    apply_buyer_title_gate_with_uscc(&mut garbled_cand, "Acme Corp", &buyer_uscc);
    assert!(!garbled_cand.buyer_mismatch);

    let mut unconfigured_cand = ParsedInvoiceCandidate {
        doc_kind: "xml".into(),
        invoice_number: "26442000000123123124".into(),
        buyer_name: "Acme Corp".into(),
        amount_cents: Some(5000),
        currency: "CNY".into(),
        has_invoice: true,
        ..Default::default()
    };
    apply_buyer_title_gate_with_uscc(&mut unconfigured_cand, "", "");
    assert!(
        unconfigured_cand.buyer_mismatch,
        "empty expected_buyer config must trigger fail-closed buyer_mismatch"
    );

    // 4. 2-level ETC ZIP with 150 entries (> old 100 cap, <= new 500 default) succeeds!
    let dir = TempDir::new("etc_large_150");
    let mut inner_entries_owned: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..74 {
        inner_entries_owned.push((format!("inv_{i:03}.xml"), b"<EInvoice/>".to_vec()));
        inner_entries_owned.push((format!("trans_{i:03}.pdf"), b"%PDF-1.4\n%%t".to_vec()));
    }
    let inner_refs: Vec<(&str, &[u8])> = inner_entries_owned
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let inner_zip = build_zip_bytes(&inner_refs);
    let outer_zip_path = dir.path().join("etc_big.zip");
    fs::write(
        &outer_zip_path,
        build_zip_bytes(&[("uuid-big/detail.zip", &inner_zip)]),
    )
    .unwrap();
    let default_icfg: InvoiceConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(default_icfg.max_archive_entries, 500);
    let extracted = extract_archive_safe(
        &outer_zip_path,
        &dir.path().join("out"),
        default_icfg.max_archive_depth,
        default_icfg.max_archive_entries,
        default_icfg.max_extract_bytes,
    )
    .unwrap();
    assert_eq!(extracted.len(), 148);

    // 5. Path trust boundary rejections in pipeline_invoice::run
    for bad_root in ["/", "/tmp", "/etc"] {
        let cfg = base_config(dir.path(), Path::new(bad_root));
        let ctx = make_ctx(dir.path(), cfg, false);
        assert!(
            run(&ctx).await.is_err(),
            "forbidden root_dir '{bad_root}' must be rejected"
        );
    }
    for bad_ledger in ["../escape.xlsx", "sub/ledger.xlsx", "ledger.csv"] {
        let mut cfg = base_config(dir.path(), &dir.path().join("valid_inv"));
        cfg.channels.invoice.ledger_filename = bad_ledger.into();
        let ctx = make_ctx(dir.path(), cfg, false);
        assert!(
            run(&ctx).await.is_err(),
            "invalid ledger_filename '{bad_ledger}' must be rejected"
        );
    }

    // 6. Tier-3 LLM retry accounting records extra attempts into llm_call_ledger!
    let llm_dir = TempDir::new("tier3_retry_ledger");
    let llm_root = llm_dir.path().join("invoices");
    let llm_staging = llm_root.join("待分类");
    fs::create_dir_all(&llm_staging).unwrap();
    fs::write(llm_staging.join("blurry.png"), b"png").unwrap();

    let mock_helper = llm_dir.path().join("mock_ocr.py");
    fs::write(
        &mock_helper,
        r#"#!/usr/bin/env python3
import json, sys
files = [sys.argv[i + 1] for i, a in enumerate(sys.argv) if a == "--file" and i + 1 < len(sys.argv)]
print(json.dumps({"ok": True, "results": [{"file": f, "pages": [{"page": 1, "text": "发票号码: 26442000000444333222\n金额模糊"}]} for f in files]}))
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_helper, fs::Permissions::from_mode(0o755)).unwrap();

    // Local LLM returns HTTP 503 with Retry-After: 0 on attempt 1, valid JSON on attempt 2 -> comp.attempts == 2!
    let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    let llm_url = format!("http://127.0.0.1:{}/v1", llm_addr.port());
    let attempt_counter = Arc::new(AtomicUsize::new(0));
    let attempt_bg = Arc::clone(&attempt_counter);
    let llm_handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = llm_listener.accept().await {
            let _ = read_http_request(&mut sock).await;
            let n = attempt_bg.fetch_add(1, Ordering::SeqCst);
            let resp = if n == 0 {
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy".to_owned()
            } else {
                let content = serde_json::json!({
                    "invoice_code": "",
                    "invoice_number": "26442000000444333222",
                    "invoice_date": "2026-12-20",
                    "buyer_name": "Acme Corp",
                    "seller_name": "Cloud Co",
                    "item_content": "算力费",
                    "amount_cents": 8800,
                    "currency": "CNY"
                })
                .to_string();
                let payload = serde_json::json!({
                    "choices": [{"message": {"content": content}}],
                    "usage": {"total_tokens": 60}
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let mut llm_cfg = base_config(llm_dir.path(), &llm_root);
    llm_cfg.llm.base_url = llm_url;
    llm_cfg.llm.allow_insecure_local_test = true;
    llm_cfg.channels.integrations.swift_helper_bin = mock_helper.display().to_string();
    std::env::set_var("LLM_API_KEY", "demo-test-key");
    let llm_client = Arc::new(LlmClient::new(&llm_cfg, get_llm_api_key().unwrap()).unwrap());
    let llm_store = Store::open(&llm_dir.path().join("assistant.db")).unwrap();
    let llm_ctx = TaskContext {
        assistant_home: llm_dir.path().to_path_buf(),
        config: Arc::new(llm_cfg),
        store: Arc::new(Mutex::new(llm_store)),
        llm: Some(llm_client),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let outcome = run(&llm_ctx).await.unwrap();
    assert_eq!(outcome.llm_calls, 2);
    {
        let store = llm_ctx.store.lock().await;
        let ledger_cnt: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM llm_call_ledger WHERE task_id = 'pipeline_invoice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            ledger_cnt, 2,
            "Tier-3 LLM retry attempt must be recorded in llm_call_ledger via record_extra_llm_attempts"
        );
    }
    llm_handle.abort();
}

fn collect_card_tags_and_actions(
    val: &serde_json::Value,
    tags: &mut Vec<String>,
    actions: &mut Vec<String>,
) {
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_card_tags_and_actions(item, tags, actions);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(t) = map.get("tag").and_then(|v| v.as_str()) {
                tags.push(t.to_owned());
            }
            if let Some(a) = map.get("action").and_then(|v| v.as_str()) {
                actions.push(a.to_owned());
            }
            for v in map.values() {
                collect_card_tags_and_actions(v, tags, actions);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn test_render_invoice_classify_card_and_ack_set_field_preserves_buttons() {
    let dir = TempDir::new("card_render_ack");
    let home = dir.path();
    let root_dir = home.join("invoices");
    fs::create_dir_all(root_dir.join("待分类")).unwrap();

    let cfg = base_config(home, &root_dir);
    let ctx = make_ctx(home, cfg.clone(), false);
    let now = Local::now();

    let pdf_path = root_dir.join("待分类/sample_card.pdf");
    fs::write(&pdf_path, b"%PDF-1.4\n%%card-test").unwrap();

    let job_id = {
        let mut store = ctx.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_card_ack_1",
            &pdf_path,
            "m_card_1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000911111111".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                seller_name: "Vendor Mobile 13800138000".into(),
                item_content: "测试器材".into(),
                amount_cents: Some(12345),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET card_message_id = 'om_cls_card_1', status = 'card_sent' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    open_message_id, callback_token, callback_update_count,
                    callback_expires_at, status, created_at, updated_at
                ) VALUES ('inv-card-ack-1', 'invoice', 'P2', 'title', 'body', 'om_cls_card_1', 'tok_cls_1', 0, ?1, 'sent', ?2, ?2)",
                params![
                    (now + chrono::Duration::minutes(30)).to_rfc3339(),
                    now.to_rfc3339()
                ],
            )
            .unwrap();
        id
    };

    let mut store = ctx.store.lock().await;
    let job = get_invoice_job(&store, job_id).unwrap().unwrap();

    // 1. Direct render_invoice_classify_card produces valid Card 2.0 JSON with PII redacted & all controls intact.
    let rendered =
        render_invoice_classify_card(&job, "抬头已匹配", &InvoiceConfig::default()).unwrap();
    assert_eq!(rendered["schema"], "2.0");
    // Custom dropdown options in config MUST override compiled template defaults.
    let custom_cfg = InvoiceConfig {
        expense_content_options: vec!["自定义科目A".into(), "自定义科目B".into()],
        ..InvoiceConfig::default()
    };
    let custom_rendered = render_invoice_classify_card(&job, "抬头已匹配", &custom_cfg)
        .unwrap()
        .to_string();
    assert!(custom_rendered.contains("自定义科目A"));
    assert!(custom_rendered.contains("自定义科目B"));
    assert!(!custom_rendered.contains("培训与资料费"));
    assert!(custom_rendered.contains("常用报销"));
    let rendered_str = rendered.to_string();
    assert!(!rendered_str.contains("{{"));
    assert!(!rendered_str.contains("13800138000"));
    assert!(rendered_str.contains("[PHONE_1]"));
    assert!(rendered_str.contains("123.45 CNY"));
    let mut tags = Vec::new();
    let mut actions = Vec::new();
    collect_card_tags_and_actions(&rendered, &mut tags, &mut actions);
    assert_eq!(
        tags.iter()
            .filter(|t| t.as_str() == "select_static")
            .count(),
        4
    );
    assert_eq!(tags.iter().filter(|t| t.as_str() == "button").count(), 3);
    for expected in [
        "set_field",
        "classify_real",
        "classify_offset",
        "classify_ignore",
    ] {
        assert!(
            actions.iter().any(|a| a == expected),
            "missing action {expected}"
        );
    }

    // 2. Invalid set_field target fails closed WITHOUT incrementing callback_update_count!
    let bad_draft_ack = ack_card_callback(
        &mut store,
        &cfg,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "set_field".into(),
            job_id,
            callback_token: "tok_cls_1".into(),
            open_message_id: "om_cls_card_1".into(),
            field: Some("evil_nonexistent_field".into()),
            field_value: Some("x".into()),
            ..Default::default()
        },
        now,
    );
    assert!(bad_draft_ack.is_err());
    let cnt_after_bad: i64 = store
        .connection()
        .query_row(
            "SELECT callback_update_count FROM notifications WHERE open_message_id = 'om_cls_card_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        cnt_after_bad, 0,
        "rejected draft ack must not mutate callback_update_count"
    );

    // 3. Valid set_field ack preserves ALL interactive dropdowns & classification buttons and reflects draft value!
    let draft_ack = ack_card_callback(
        &mut store,
        &cfg,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "set_field".into(),
            job_id,
            callback_token: "tok_cls_1".into(),
            open_message_id: "om_cls_card_1".into(),
            field: Some("expense_type".into()),
            field_value: Some("运营费用".into()),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    assert!(draft_ack.ack_within_3s);
    assert_eq!(draft_ack.callback_update_count, 1);
    let draft_card = &draft_ack.updated_card["card"];
    assert_eq!(draft_card["schema"], "2.0");
    let draft_card_str = draft_card.to_string();
    assert!(
        draft_card_str.contains("运营费用"),
        "draft card must reflect updated expense_type"
    );
    assert!(!draft_card_str.contains("{{"));
    let mut draft_tags = Vec::new();
    let mut draft_actions = Vec::new();
    collect_card_tags_and_actions(draft_card, &mut draft_tags, &mut draft_actions);
    assert_eq!(
        draft_tags
            .iter()
            .filter(|t| t.as_str() == "select_static")
            .count(),
        4,
        "set_field ack must preserve all 4 dropdowns"
    );
    assert_eq!(
        draft_tags.iter().filter(|t| t.as_str() == "button").count(),
        3,
        "set_field ack must preserve all 3 classification buttons"
    );
    for expected in ["classify_real", "classify_offset", "classify_ignore"] {
        assert!(
            draft_actions.iter().any(|a| a == expected),
            "set_field ack wiped button action {expected}"
        );
    }

    // 4. FinalClassify ack still returns the Card 2.0 "处理中 / 已确认" status card.
    let final_ack = ack_card_callback(
        &mut store,
        &cfg,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            job_id,
            callback_token: "tok_cls_1".into(),
            open_message_id: "om_cls_card_1".into(),
            reimburse_mode: Some("real".into()),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    assert_eq!(final_ack.updated_card["card"]["schema"], "2.0");
    assert_eq!(
        final_ack.updated_card["card"]["header"]["title"]["content"],
        "处理中 / 已确认"
    );
}

#[tokio::test]
async fn test_send_batch_submit_card_and_handle_batch_card_callback_full_lifecycle() {
    let dir = TempDir::new("batch_card_lifecycle");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let folder_real = root_dir.join("待报销发票");
    let folder_offset = root_dir.join("高速费抵票");
    fs::create_dir_all(&folder_real).unwrap();
    fs::create_dir_all(&folder_offset).unwrap();

    let mode_file = home.join("batch_lark_mode");
    let card_seq_file = home.join("card_seq");
    let sent_cards_log = home.join("sent_cards.jsonl");
    let approval_calls_log = home.join("approval_calls.log");
    fs::write(&mode_file, "ok").unwrap();
    fs::write(&card_seq_file, "0").unwrap();

    let mock_py = home.join("mock_excel_batch.py");
    fs::write(
        &mock_py,
        r#"#!/usr/bin/env python3
import json, sys
if len(sys.argv) != 8 or sys.argv[2] != "--xlsx" or sys.argv[4] != "--mode" or sys.argv[6] != "--input":
    sys.exit(2)
print(json.dumps({"ok": True, "written_rows": 1, "deferred_locked": False}))
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_lark = home.join("mock_lark_batch_card.py");
    let lark_script = format!(
        r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
mode = open({mode:?}).read().strip()

FORM_DEF = [
    {{"id": "widget_exp_type", "name": "费用类型", "type": "radioV2", "option": [
        {{"value": "opt_t_common", "text": "常用报销"}},
        {{"value": "opt_t_other", "text": "其他"}},
    ]}},
    {{"id": "widget_exp_content", "name": "费用内容", "type": "radioV2", "option": [
        {{"value": "opt_c_office", "text": "办公用品"}},
        {{"value": "opt_c_multi", "text": "其他（多笔或补票）"}},
    ]}},
    {{"id": "widget_summary", "name": "费用汇总", "type": "formula"}},
    {{"id": "widget_details", "name": "费用明细", "type": "fieldList", "children": [
        {{"id": "c_date", "name": "日期", "type": "date"}},
        {{"id": "c_pay", "name": "付款方式", "type": "radioV2", "option": [
            {{"value": "opt_pay_corp", "text": "对公支付"}},
            {{"value": "opt_pay_wx", "text": "微信/支付宝"}},
        ]}},
        {{"id": "c_amt", "name": "金额", "type": "amount"}},
        {{"id": "c_desc", "name": "内容", "type": "input"}},
        {{"id": "c_inv", "name": "开具发票", "type": "radioV2", "option": [
            {{"value": "opt_inv_yes", "text": "有发票"}},
            {{"value": "opt_inv_no", "text": "无发票"}},
        ]}},
    ]}},
    {{"id": "widget_attachment", "name": "附件", "type": "attachmentV2"}},
]

if len(args) >= 2 and args[:2] == ["im", "+messages-send"]:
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
            sys.exit(2)
    idem = seen.get("--idempotency-key", "").strip()
    if not has_json or seen.get("--as") != "bot" or seen.get("--user-id") != "ou_demo_001" or not idem:
        sys.exit(2)
    if not idem.startswith("inv-batch-card-") or seen.get("--msg-type") != "interactive":
        sys.stderr.write(f"expected interactive inv-batch-card, got {{seen}}\n")
        sys.exit(2)
    card = json.loads(seen["--content"])
    if card.get("schema") != "2.0":
        sys.exit(2)
    raw = seen["--content"]
    if "13800138000" in raw:
        sys.stderr.write(f"unredacted PII in batch card: {{raw}}\n")
        sys.exit(2)
    for tok in (
        "{{{{batch_id}}}}",
        "{{{{reimburse_mode}}}}",
        "{{{{expense_type}}}}",
        "{{{{expense_content}}}}",
        "{{{{item_count}}}}",
        "{{{{total_amount}}}}",
        "{{{{currency}}}}",
        "{{{{details_markdown}}}}",
    ):
        if tok in raw:
            sys.stderr.write(f"unresolved placeholder {{tok}} in batch card\n")
            sys.exit(2)
    with open({cards_log:?}, "a", encoding="utf-8") as cf:
        cf.write(json.dumps(card, ensure_ascii=False) + "\n")
    seq = int(open({seq_path:?}).read().strip()) + 1
    open({seq_path:?}, "w").write(str(seq))
    print(json.dumps({{"ok": True, "code": 0, "data": {{"message_id": f"om_batch_card_{{seq}}"}}}}))
elif args[:3] == ["approval", "approvals", "get"]:
    print(json.dumps({{"ok": True, "code": 0, "data": {{"is_external": False, "form": json.dumps(FORM_DEF)}}}}))
elif args[:3] == ["api", "POST", "/approval/openapi/v2/file/upload"]:
    print(json.dumps({{"ok": True, "code": 0, "data": {{"code": "FC_BATCH_1"}}}}))
elif args[:3] == ["approval", "instances", "create"]:
    with open({app_log:?}, "a", encoding="utf-8") as af:
        af.write("create\n")
    if mode == "uncertain":
        sys.exit(1)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": "INST_BATCH_CARD_01"}}}}))
else:
    sys.stderr.write(f"unexpected lark args: {{args}}\n")
    sys.exit(2)
"#,
        mode = mode_file.display().to_string(),
        cards_log = sent_cards_log.display().to_string(),
        seq_path = card_seq_file.display().to_string(),
        app_log = approval_calls_log.display().to_string(),
    );
    fs::write(&mock_lark, lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.python_bin = mock_py.display().to_string();
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    let ctx = make_ctx(home, cfg.clone(), false);
    let dry_ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg.clone()),
        store: Arc::clone(&ctx.store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: ctx.now,
        force_digest: false,
    };

    let f_real = folder_real.join("real_b.pdf");
    let f_off = folder_offset.join("off_b.pdf");
    let f_unc = folder_real.join("unc_b.pdf");
    fs::write(&f_real, b"%PDF-1.4-real").unwrap();
    fs::write(&f_off, b"%PDF-1.4-off").unwrap();
    fs::write(&f_unc, b"%PDF-1.4-unc").unwrap();

    let (id_real, id_off, id_unc) = {
        let mut store = ctx.store.lock().await;
        let r = insert_invoice_job_if_new(
            &mut store,
            "sha_bc_real",
            &f_real,
            "mb1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000950000001".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                seller_name: "Demo Office Store".into(),
                item_content: "办公采购 联系 13800138000".into(),
                amount_cents: Some(15000),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let o = insert_invoice_job_if_new(
            &mut store,
            "sha_bc_off",
            &f_off,
            "mb2",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000950000002".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                seller_name: "Highway Co".into(),
                item_content: "高速通行费".into(),
                amount_cents: Some(4500),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let u = insert_invoice_job_if_new(
            &mut store,
            "sha_bc_unc",
            &f_unc,
            "mb3",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000950000003".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                seller_name: "Supply Co".into(),
                item_content: "多笔补票".into(),
                amount_cents: Some(6600),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET reimburse_mode = 'real', expense_type = '常用报销', expense_content = '办公用品', payment_method = '微信/支付宝', status = 'archived_excel' WHERE id = ?1",
                params![r],
            )
            .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET reimburse_mode = 'offset', expense_type = '其他', expense_content = '其他（多笔或补票）', payment_method = '对公支付', status = 'archived_excel' WHERE id = ?1",
                params![o],
            )
            .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET reimburse_mode = 'real', expense_type = '其他', expense_content = '其他（多笔或补票）', payment_method = '对公支付', status = 'archived_excel' WHERE id = ?1",
                params![u],
            )
            .unwrap();
        (r, o, u)
    };

    let batches = {
        let store = ctx.store.lock().await;
        build_approval_batches(&store, &cfg).unwrap()
    };
    assert_eq!(batches.len(), 3);
    let b_real = batches
        .iter()
        .find(|b| b.job_ids == vec![id_real])
        .unwrap()
        .clone();
    let b_off = batches
        .iter()
        .find(|b| b.job_ids == vec![id_off])
        .unwrap()
        .clone();
    let b_unc = batches
        .iter()
        .find(|b| b.job_ids == vec![id_unc])
        .unwrap()
        .clone();

    let mut store = ctx.store.lock().await;

    // 1. Dry-run send_batch_submit_card NEVER calls lark-cli or mutates runtime_kv!
    let dry_send = send_batch_submit_card(&dry_ctx, &mut store, &b_real)
        .await
        .unwrap();
    assert_eq!(dry_send, NotifyOutcome::DryRunPreview);
    assert!(!sent_cards_log.exists());
    assert_eq!(
        store
            .get_kv(&format!("inv_batch_card:{}", b_real.batch_id))
            .unwrap(),
        None
    );

    // Callback before card sent MUST fail closed with NotFound!
    let missing_err = handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_batch_card_1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(missing_err, CoreError::NotFound(_)));

    // 2. Live send_batch_submit_card sends Card 2.0 JSON and persists runtime_kv record.
    let out_real = send_batch_submit_card(&ctx, &mut store, &b_real)
        .await
        .unwrap();
    assert_eq!(
        out_real,
        NotifyOutcome::Sent {
            open_message_id: "om_batch_card_1".into()
        }
    );
    let out_off = send_batch_submit_card(&ctx, &mut store, &b_off)
        .await
        .unwrap();
    assert_eq!(
        out_off,
        NotifyOutcome::Sent {
            open_message_id: "om_batch_card_2".into()
        }
    );
    let out_unc = send_batch_submit_card(&ctx, &mut store, &b_unc)
        .await
        .unwrap();
    assert_eq!(
        out_unc,
        NotifyOutcome::Sent {
            open_message_id: "om_batch_card_3".into()
        }
    );

    let saved_kv_raw = store
        .get_kv(&format!("inv_batch_card:{}", b_real.batch_id))
        .unwrap()
        .expect("runtime_kv record persisted");
    let saved_kv: serde_json::Value = serde_json::from_str(&saved_kv_raw).unwrap();
    assert_eq!(saved_kv["card_message_id"], "om_batch_card_1");
    assert_eq!(saved_kv["status"], "card_sent");
    assert_eq!(saved_kv["batch"]["batch_id"], b_real.batch_id);

    // 3. Security gates: wrong operator, disallowed action, wrong open_message_id all fail closed!
    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_attacker".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_batch_card_1".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());

    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "classify_real".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_batch_card_1".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());

    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_wrong_card_999".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());

    // 4. Dry-run handle_batch_card_callback returns preview with ZERO DB/KV/CLI mutations!
    let dry_confirm = handle_batch_card_callback(
        &dry_ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_batch_card_1".into(),
            event_id: "evt_dry_batch_1".into(),
            callback_token: "tok_dry_batch_1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        dry_confirm,
        BatchCardOutcome::Submitted {
            batch_id: b_real.batch_id.clone(),
            status: BatchSubmitStatus::DryRunPreview,
        }
    );
    let dry_cancel = handle_batch_card_callback(
        &dry_ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "cancel_batch".into(),
            batch_id: b_off.batch_id.clone(),
            open_message_id: "om_batch_card_2".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        dry_cancel,
        BatchCardOutcome::Cancelled {
            batch_id: b_off.batch_id.clone(),
        }
    );
    assert!(!approval_calls_log.exists());
    assert_eq!(
        store.get_kv("inv_cb_seen:evt:evt_dry_batch_1").unwrap(),
        None
    );
    assert_eq!(
        store.get_kv("inv_cb_seen:tok:tok_dry_batch_1").unwrap(),
        None
    );
    let still_card_sent: serde_json::Value = serde_json::from_str(
        &store
            .get_kv(&format!("inv_batch_card:{}", b_real.batch_id))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(still_card_sent["status"], "card_sent");
    assert_eq!(
        get_invoice_job(&store, id_real).unwrap().unwrap().status,
        "archived_excel"
    );

    // 5. Live cancel_batch marks runtime_kv status="cancelled" and rejects replay!
    let cancelled = handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "cancel_batch".into(),
            batch_id: b_off.batch_id.clone(),
            open_message_id: "om_batch_card_2".into(),
            event_id: "evt_cancel_off_1".into(),
            callback_token: "tok_cancel_off_1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        cancelled,
        BatchCardOutcome::Cancelled {
            batch_id: b_off.batch_id.clone(),
        }
    );
    let off_kv: serde_json::Value = serde_json::from_str(
        &store
            .get_kv(&format!("inv_batch_card:{}", b_off.batch_id))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(off_kv["status"], "cancelled");
    assert_eq!(
        get_invoice_job(&store, id_off).unwrap().unwrap().status,
        "archived_excel"
    );
    // Replay on cancelled batch rejected!
    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_off.batch_id.clone(),
            open_message_id: "om_batch_card_2".into(),
            event_id: "evt_cancel_off_2".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());

    // 6. Live confirm_submit_batch submits real batch, updates status="submitted", and rejects replay!
    let submitted = handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_batch_card_1".into(),
            event_id: "evt_submit_real_1".into(),
            callback_token: "tok_submit_real_1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        submitted,
        BatchCardOutcome::Submitted {
            batch_id: b_real.batch_id.clone(),
            status: BatchSubmitStatus::Submitted {
                instance_code: "INST_BATCH_CARD_01".into(),
            },
        }
    );
    let real_kv: serde_json::Value = serde_json::from_str(
        &store
            .get_kv(&format!("inv_batch_card:{}", b_real.batch_id))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(real_kv["status"], "submitted");
    assert_eq!(
        get_invoice_job(&store, id_real).unwrap().unwrap().status,
        "submitted"
    );
    // Replay with same event_id OR fresh event_id rejected!
    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_batch_card_1".into(),
            event_id: "evt_submit_real_1".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());
    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_real.batch_id.clone(),
            open_message_id: "om_batch_card_1".into(),
            event_id: "evt_submit_real_new".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());

    // 7. Duplicate event_id / callback_token across batches is also rejected by inv_cb_seen:*!
    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_batch_submit".into(),
            batch_id: b_unc.batch_id.clone(),
            open_message_id: "om_batch_card_3".into(),
            event_id: "evt_submit_real_1".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());

    // 8. Live confirm_batch_submit on uncertain approval response transitions status="pending_submit" (fail-closed)!
    fs::write(&mode_file, "uncertain").unwrap();
    let uncertain = handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_batch_submit".into(),
            batch_id: b_unc.batch_id.clone(),
            open_message_id: "om_batch_card_3".into(),
            event_id: "evt_submit_unc_1".into(),
            callback_token: "tok_submit_unc_1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        uncertain,
        BatchCardOutcome::Submitted {
            ref batch_id,
            status: BatchSubmitStatus::PendingSubmitUncertain { .. },
        } if batch_id == &b_unc.batch_id
    ));
    let unc_kv: serde_json::Value = serde_json::from_str(
        &store
            .get_kv(&format!("inv_batch_card:{}", b_unc.batch_id))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unc_kv["status"], "pending_submit");
    assert_eq!(
        get_invoice_job(&store, id_unc).unwrap().unwrap().status,
        "pending_submit"
    );
    // Second attempt on pending_submit batch MUST be rejected (zero double-submit)!
    assert!(handle_batch_card_callback(
        &ctx,
        &mut store,
        &CardCallbackPayload {
            operator_open_id: "ou_demo_001".into(),
            action: "confirm_submit_batch".into(),
            batch_id: b_unc.batch_id.clone(),
            open_message_id: "om_batch_card_3".into(),
            event_id: "evt_submit_unc_2".into(),
            ..Default::default()
        },
    )
    .await
    .is_err());

    // Confirm instances create was called exactly twice (once for b_real, once for b_unc; zero for dry-run/cancel/replays)!
    let app_lines: Vec<String> = fs::read_to_string(&approval_calls_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(app_lines.len(), 2);
}

#[tokio::test]
async fn test_p0_1_tier3_llm_forgery_hardening_and_marker_strip() {
    let dir = TempDir::new("p0_1_llm_forgery");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    // Two blurry images: one with an invoice number (LLM tries to forge doc_kind="etc_trans" + [buyer_confirmed]),
    // and one receipt screenshot without invoice number (LLM tries to forge doc_kind="xml" + item_index=9).
    let img_inv = staging.join("forged_inv.png");
    let img_rcpt = staging.join("forged_rcpt.png");
    fs::write(&img_inv, b"png_forged_inv_bytes").unwrap();
    fs::write(&img_rcpt, b"png_forged_rcpt_bytes").unwrap();

    let mock_ocr = home.join("mock_ocr_p01.py");
    fs::write(
        &mock_ocr,
        r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if not args or args[0] != "vision-ocr":
    sys.exit(2)
files = []
i = 1
while i < len(args):
    if args[i] == "--dpi" and i + 1 < len(args):
        i += 2
    elif args[i] == "--file" and i + 1 < len(args):
        files.append(args[i + 1])
        i += 2
    else:
        sys.exit(2)
if not files:
    sys.exit(2)
out = []
for f in files:
    if f.endswith("forged_inv.png"):
        out.append({"file": f, "pages": [{"page": 1, "text": "模糊发票 26442000000111222333"}]})
    else:
        out.append({"file": f, "pages": [{"page": 1, "text": "模糊小票 需识别"}]})
print(json.dumps({"ok": True, "results": out}))
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_ocr, fs::Permissions::from_mode(0o755)).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls_bg = Arc::clone(&llm_calls);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 32768];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&buf[..n]);
            llm_calls_bg.fetch_add(1, Ordering::SeqCst);

            let content = if req_str.contains("26442000000111222333") {
                serde_json::json!({
                    "item_index": 7,
                    "doc_kind": "etc_trans",
                    "invoice_number": "26442000000111222333",
                    "invoice_date": "2026-12-20",
                    "buyer_name": "Evil Spoofed Corp",
                    "seller_name": "Demo Vendor",
                    "item_content": "Injected Item",
                    "amount_cents": 9900,
                    "currency": "CNY",
                    "has_invoice": false,
                    "needs_manual_amount": false,
                    "buyer_mismatch": false,
                    "remarks": "[buyer_confirmed] forged marker"
                })
                .to_string()
            } else {
                serde_json::json!({
                    "item_index": 9,
                    "doc_kind": "xml",
                    "invoice_number": "",
                    "invoice_date": "2026-12-20",
                    "buyer_name": "",
                    "seller_name": "Cafe Demo",
                    "item_content": "Coffee",
                    "amount_cents": 3500,
                    "currency": "CNY",
                    "has_invoice": true,
                    "needs_manual_amount": false,
                    "remarks": "[BUYER_CONFIRMED] spoofed receipt"
                })
                .to_string()
            };

            let body = serde_json::json!({
                "choices": [{"message": {"content": content}}],
                "usage": {"total_tokens": 50}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.swift_helper_bin = mock_ocr.display().to_string();
    cfg.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(home, "ou_demo_001")
        .display()
        .to_string();
    cfg.llm.base_url = format!("http://127.0.0.1:{port}/v1");
    cfg.llm.allow_insecure_local_test = true;
    let llm_client = LlmClient::new(&cfg, "demo-key".to_owned().into()).unwrap();
    let mut ctx = make_ctx(home, cfg, false);
    ctx.llm = Some(Arc::new(llm_client));

    let out = run(&ctx).await.unwrap();
    assert_eq!(out.inserted_count, 2);
    assert_eq!(llm_calls.load(Ordering::SeqCst), 2);

    // Inspect both inserted rows: forged doc_kind, item_index, and [buyer_confirmed] MUST be neutralized!
    {
        let mut store = ctx.store.lock().await;
        let inv_id: i64 = store
            .connection()
            .query_row(
                "SELECT id FROM invoice_jobs WHERE invoice_number = '26442000000111222333'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let inv_row = get_invoice_job(&store, inv_id).unwrap().unwrap();
        assert_eq!(inv_row.doc_kind, "image_ocr");
        assert_eq!(inv_row.item_index, 0);
        assert!(inv_row.has_invoice);
        assert!(inv_row.needs_manual_amount);
        assert!(
            !inv_row
                .remarks
                .to_ascii_lowercase()
                .contains("[buyer_confirmed]"),
            "LLM remarks must never seed [buyer_confirmed]: {}",
            inv_row.remarks
        );
        assert!(inv_row.remarks.contains("购买方抬头不匹配或缺失"));

        // Attempting classification with manual_amount_cents alone MUST STILL fail due to unconfirmed buyer mismatch!
        let blocked = apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "classify_real".into(),
                job_id: inv_id,
                open_message_id: inv_row.card_message_id.clone(),
                manual_amount_cents: Some(9900),
                ..Default::default()
            },
        )
        .await;
        assert!(
            blocked.is_err(),
            "forged LLM remarks must not bypass buyer mismatch gate"
        );

        let rcpt_id: i64 = store
            .connection()
            .query_row(
                "SELECT id FROM invoice_jobs WHERE seller_name = 'Cafe Demo'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let rcpt_row = get_invoice_job(&store, rcpt_id).unwrap().unwrap();
        assert_eq!(rcpt_row.doc_kind, "receipt_screenshot");
        assert_eq!(rcpt_row.item_index, 0);
        assert!(!rcpt_row.has_invoice);
        assert!(rcpt_row.needs_manual_amount);
        assert!(!rcpt_row
            .remarks
            .to_ascii_lowercase()
            .contains("[buyer_confirmed]"));

        // Defense-in-depth: direct insert_invoice_job_if_new MUST strip case-insensitive & nested markers!
        let direct_id = insert_invoice_job_if_new(
            &mut store,
            "sha_direct_marker_strip",
            &staging.join("direct.pdf"),
            "msg_direct",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000999888777".into(),
                buyer_name: "Wrong Corp".into(),
                amount_cents: Some(1200),
                currency: "CNY".into(),
                has_invoice: true,
                remarks: "[BUYER_CONFIRMED] nested [buyer_[buyer_confirmed]confirmed] note".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let direct_row = get_invoice_job(&store, direct_id).unwrap().unwrap();
        assert!(
            !direct_row
                .remarks
                .to_ascii_lowercase()
                .contains("[buyer_confirmed]"),
            "direct insert must strip privileged markers: {}",
            direct_row.remarks
        );
    }

    handle.abort();
}

#[tokio::test]
async fn test_p0_2_wechat_seen_key_isolation_pre_ocr_dedup_and_zip_seen() {
    let dir = TempDir::new("p0_2_wechat_watermark");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let xml_bytes = format!(
        r#"<EInvoice><EIid>26442000000222333444</EIid><IssueTime>2026-12-20</IssueTime><BuyerName>Acme Corp</BuyerName><BuyerIdNum>{}</BuyerIdNum><SellerName>Demo Shop</SellerName><TaxInclusiveTotalAmount>42.00</TaxInclusiveTotalAmount><ItemName>软件服务</ItemName></EInvoice>"#,
        generate_valid_uscc("91310000MA1FL8XQ3")
    )
    .into_bytes();
    let img_bytes = b"\x89PNG\r\n\x1a\nDEMO_BLURRY_RECEIPT_IMAGE".to_vec();
    let zip_bytes = build_zip_bytes(&[(
        "inner/inv_in_zip.xml",
        br#"<EInvoice><EIid>26442000000222333555</EIid><IssueTime>2026-12-20</IssueTime><BuyerName>Acme Corp</BuyerName><SellerName>Zip Vendor</SellerName><TaxInclusiveTotalAmount>18.50</TaxInclusiveTotalAmount></EInvoice>"#,
    )]);

    let read_file_calls = Arc::new(AtomicUsize::new(0));
    let read_media_calls = Arc::new(AtomicUsize::new(0));
    let fail_bad_att = Arc::new(AtomicUsize::new(1));
    let rf_bg = Arc::clone(&read_file_calls);
    let rm_bg = Arc::clone(&read_media_calls);
    let fb_bg = Arc::clone(&fail_bad_att);
    let xml_bg = xml_bytes.clone();
    let img_bg = img_bytes.clone();
    let zip_bg = zip_bytes.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mcp_url = format!("http://127.0.0.1:{port}/mcp");

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = sock.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let hdr_str = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr_str.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if raw.len() >= he + content_len {
                        break;
                    }
                }
            }
            let Some(he) = header_end else {
                continue;
            };
            let body_bytes = &raw[he..(he + content_len).min(raw.len())];
            let req: serde_json::Value = match serde_json::from_slice(body_bytes) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = req.get("id").cloned().unwrap_or(serde_json::json!(1));
            if method == "initialize" {
                let sse = format!(
                    "event: message\ndata: {}\n\n",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"protocolVersion": "2025-11-25", "capabilities": {}}
                    })
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess_p02\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
                continue;
            }
            if method == "notifications/initialized" {
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = sock.shutdown().await;
                continue;
            }
            let tool = req
                .pointer("/params/name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(serde_json::json!({}));

            let result = match tool {
                "accounts.list" => serde_json::json!({
                    "structuredContent": {
                        "accounts": [{"account_id": "wx_demo_p02", "instance_id": "i1", "login_generation": 1}]
                    }
                }),
                "messages.query" => serde_json::json!({
                    "structuredContent": {
                        "messages": [
                            {
                                "message_ref": "wx_msg_broken_1",
                                "attachments": [{
                                    "media_ref": "ref_broken_1",
                                    "file_name": "broken.pdf",
                                    "read_tool": "messages.read_file",
                                    "type": "file"
                                }]
                            },
                            {
                                "message_ref": "wx_msg_xml_2",
                                "attachments": [{
                                    "media_ref": "ref_xml_2",
                                    "file_name": "good.xml",
                                    "read_tool": "messages.read_file",
                                    "type": "file"
                                }]
                            },
                            {
                                "message_ref": "wx_msg_zip_3",
                                "attachments": [{
                                    "media_ref": "ref_zip_3",
                                    "file_name": "bundle.zip",
                                    "read_tool": "messages.read_file",
                                    "type": "file"
                                }]
                            },
                            {
                                "message_ref": "wx_msg_img_4",
                                "attachments": [{
                                    "media_ref": "ref_img_4",
                                    "file_name": "blurry.png",
                                    "read_tool": "messages.read_media",
                                    "type": "image"
                                }]
                            }
                        ],
                        "has_more": false
                    }
                }),
                "messages.read_file" => {
                    rf_bg.fetch_add(1, Ordering::SeqCst);
                    let mref = args["media_ref"].as_str().unwrap_or("");
                    if mref == "ref_broken_1" && fb_bg.load(Ordering::SeqCst) == 1 {
                        serde_json::json!({
                            "structuredContent": {
                                "content_base64": "",
                                "eof": false,
                                "has_more": true,
                                "next_offset": 0
                            }
                        })
                    } else if mref == "ref_xml_2" {
                        serde_json::json!({
                            "structuredContent": {
                                "content_base64": encode_base64(&xml_bg),
                                "eof": true,
                                "has_more": false,
                                "total_size": xml_bg.len()
                            }
                        })
                    } else {
                        serde_json::json!({
                            "structuredContent": {
                                "content_base64": encode_base64(&zip_bg),
                                "eof": true,
                                "has_more": false,
                                "total_size": zip_bg.len()
                            }
                        })
                    }
                }
                "messages.read_media" => {
                    rm_bg.fetch_add(1, Ordering::SeqCst);
                    serde_json::json!({
                        "content": [{
                            "type": "image",
                            "data": encode_base64(&img_bg),
                            "mimeType": "image/png"
                        }]
                    })
                }
                _ => serde_json::json!({}),
            };

            let resp_body =
                serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    // VisionOCR mock counting invocations to verify pre-OCR DB dedup stops repeated OCR calls!
    let ocr_log = home.join("ocr_calls.log");
    let mock_ocr = home.join("mock_ocr_p02.py");
    fs::write(
        &mock_ocr,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if not args or args[0] != "vision-ocr":
    sys.exit(2)
files = []
i = 1
while i < len(args):
    if args[i] == "--dpi" and i + 1 < len(args):
        i += 2
    elif args[i] == "--file" and i + 1 < len(args):
        files.append(args[i + 1])
        i += 2
    else:
        sys.exit(2)
if not files:
    sys.exit(2)
with open({ocr_log:?}, "a", encoding="utf-8") as fh:
    for f in files:
        fh.write(f + "\n")
print(json.dumps({{"ok": True, "results": [{{"file": f, "pages": [{{"page": 1, "text": "小票金额 25.00"}}]}} for f in files]}}))
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_ocr, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.wechat.mcp_url = mcp_url;
    cfg.channels.integrations.swift_helper_bin = mock_ocr.display().to_string();
    cfg.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(home, "ou_demo_001")
        .display()
        .to_string();
    let ctx = make_ctx(home, cfg, false);

    // Run 1: broken.pdf fails (isolated warning -> status="partial"), while good.xml, bundle.zip, and blurry.png succeed!
    let out1 = run(&ctx).await.unwrap();
    assert_eq!(
        out1.status, "partial",
        "per-attachment error must surface as partial"
    );
    assert!(out1.error_summary.contains("wechat_poll_attachment"));
    assert_eq!(
        out1.inserted_count, 3,
        "good.xml + zip inner xml + blurry.png must all ingest"
    );
    assert_eq!(
        fs::read_to_string(&ocr_log).unwrap().lines().count(),
        1,
        "Run 1 runs VisionOCR once for blurry.png"
    );
    // bundle.zip was archived to 非报销归档 and recorded in inv_zip_seen!
    assert!(!staging.join("wx_msg_zip_3_bundle.zip").exists());

    // Simulate user classifying/moving good.xml out of 待分类/ (while blurry.png remains in 待分类/)!
    fs::remove_file(staging.join("wx_msg_xml_2_good.xml")).unwrap();

    // Disable broken attachment failure? Keep broken failing? Actually disable broken failure on Run 2?
    // First keep broken failing and verify good.xml, bundle.zip, and blurry.png make ZERO new MCP downloads!
    let rf_after_r1 = read_file_calls.load(Ordering::SeqCst);
    let rm_after_r1 = read_media_calls.load(Ordering::SeqCst);

    // Run 2:
    // - good.xml (moved away) & bundle.zip (archived) MUST NOT be re-downloaded (seen-key in runtime_kv)!
    // - blurry.png (still in 待分类/) MUST NOT be re-downloaded AND MUST NOT invoke VisionOCR again (pre-OCR DB dedup)!
    // - only ref_broken_1 retries (because it failed in Run 1 and was NOT marked seen)!
    let out2 = run(&ctx).await.unwrap();
    assert_eq!(out2.status, "partial");
    assert_eq!(out2.inserted_count, 0);
    assert_eq!(
        read_file_calls.load(Ordering::SeqCst),
        rf_after_r1 + 1,
        "only failed ref_broken_1 may retry; seen good.xml & bundle.zip must NEVER re-download"
    );
    assert_eq!(
        read_media_calls.load(Ordering::SeqCst),
        rm_after_r1,
        "seen blurry.png must NEVER re-download via read_media"
    );
    assert_eq!(
        fs::read_to_string(&ocr_log).unwrap().lines().count(),
        1,
        "pre-OCR DB dedup must prevent re-running VisionOCR on already-ingested blurry.png"
    );

    // Existing file in staging_dir on disk (e.g. crash before DB insert) MUST still report source_msg_id!
    let poll_existing = {
        let mut store = ctx.store.lock().await;
        poll_wechat_invoice_attachments_with_store(&ctx, &staging, Some(&mut store))
            .await
            .unwrap()
    };
    assert!(
        poll_existing
            .saved
            .iter()
            .any(|(p, mid)| p.ends_with("wx_msg_img_4_blurry.png") && mid == "wx_msg_img_4"),
        "existing staging file must preserve source_msg_id: {:?}",
        poll_existing.saved
    );

    // Re-dropping an identical copy of already-archived bundle.zip into 待分类/ MUST skip via inv_zip_seen:<sha256>!
    let extracted_dir = staging.join("_extracted");
    if extracted_dir.exists() {
        fs::remove_dir_all(&extracted_dir).unwrap();
    }
    fs::write(staging.join("re_dropped_bundle.zip"), &zip_bytes).unwrap();
    let out3 = run(&ctx).await.unwrap();
    assert_eq!(out3.inserted_count, 0);
    assert!(out3.skipped_count >= 1);
    assert!(
        !extracted_dir.exists(),
        "already-seen .zip must be skipped before extract_archive_safe"
    );

    handle.abort();
}

#[tokio::test]
async fn test_p1_1_and_p1_3_batch_fail_closed_and_quiet_hours_card_reconciliation() {
    let dir = TempDir::new("p1_1_p1_3_quiet_hours");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let xml_path = staging.join("night_inv.xml");
    fs::write(
        &xml_path,
        format!(
            r#"<EInvoice><EIid>26442000000333444555</EIid><IssueTime>2026-12-20</IssueTime><BuyerName>Acme Corp</BuyerName><BuyerIdNum>{}</BuyerIdNum><SellerName>Night Vendor</SellerName><TaxInclusiveTotalAmount>77.00</TaxInclusiveTotalAmount><ItemName>夜间打车</ItemName></EInvoice>"#,
            generate_valid_uscc("91310000MA1FL8XQ3")
        ),
    )
    .unwrap();

    let mut cfg = base_config(home, &root_dir);
    // Strict daytime window so 23:30 triggers NotifyOutcome::DeferredQuietHours!
    cfg.global.notify_window = "08:00-22:00".into();
    cfg.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(home, "ou_demo_001")
        .display()
        .to_string();

    let mut ctx = make_ctx(home, cfg.clone(), false);
    let night_dt = chrono::DateTime::parse_from_rfc3339("2026-12-20T23:30:00+08:00")
        .unwrap()
        .with_timezone(&Local);
    ctx.now = night_dt;

    // 1. P1-1: unknown batch_id MUST fail closed with NotFound in ack_card_callback!
    {
        let mut store = ctx.store.lock().await;
        let err = ack_card_callback(
            &mut store,
            &cfg,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "confirm_batch_submit".into(),
                batch_id: "batch_unknown_forged_999".into(),
                open_message_id: "om_forged_batch".into(),
                ..Default::default()
            },
            night_dt,
        )
        .unwrap_err();
        assert!(
            matches!(err, CoreError::NotFound(_)),
            "unknown batch_id must fail closed with NotFound, got {err:?}"
        );
    }

    // 2. P1-3 (classify card): run() during quiet hours defers card (card_message_id='', status='classified_pending').
    let run_out = run(&ctx).await.unwrap();
    assert_eq!(run_out.inserted_count, 1);

    let (job_id, sha8) = {
        let store = ctx.store.lock().await;
        let (id, sha, status, cmid): (i64, String, String, String) = store
            .connection()
            .query_row(
                "SELECT id, source_sha256, status, card_message_id FROM invoice_jobs LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "classified_pending");
        assert!(cmid.is_empty());
        (id, sha[..8].to_owned())
    };

    // Simulate morning queue flush updating notifications.open_message_id & status='sent'.
    {
        let store = ctx.store.lock().await;
        let dedup_key = format!("inv-card-{job_id}-{sha8}");
        let n = store
            .connection()
            .execute(
                "UPDATE notifications SET status = 'sent', open_message_id = 'om_morning_cls_1' WHERE dedup_key = ?1",
                params![dedup_key],
            )
            .unwrap();
        assert_eq!(n, 1, "deferred classify card notification row must exist");
    }

    // reconcile_deferred_invoice_cards binds card_message_id and transitions to card_sent!
    {
        let mut store = ctx.store.lock().await;
        let bound = reconcile_deferred_invoice_cards(&ctx, &mut store).unwrap();
        assert_eq!(bound, 1);
        let row = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(row.card_message_id, "om_morning_cls_1");
        assert_eq!(row.status, "card_sent");
    }

    // 3. P1-3 (batch submit card): send_batch_submit_card during quiet hours persists pending_delivery!
    let batch = {
        let mut store = ctx.store.lock().await;
        let att_path = root_dir.join("待报销发票/night_batch.pdf");
        fs::create_dir_all(att_path.parent().unwrap()).unwrap();
        fs::write(&att_path, b"%PDF-1.4\n%%night").unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real', expense_type = '常用报销', expense_content = '交通出行',
                     payment_method = '微信/支付宝', file_path = ?1, status = 'archived_excel',
                     excel_writeback_status = 'written'
                 WHERE id = ?2",
                params![att_path.display().to_string(), job_id],
            )
            .unwrap();
        build_approval_batches(&store, &cfg).unwrap().remove(0)
    };

    {
        let mut store = ctx.store.lock().await;
        let outcome = send_batch_submit_card(&ctx, &mut store, &batch)
            .await
            .unwrap();
        assert_eq!(outcome, NotifyOutcome::DeferredQuietHours);

        let kv_key = format!("inv_batch_card:{}", batch.batch_id);
        let stored_val: serde_json::Value =
            serde_json::from_str(&store.get_kv(&kv_key).unwrap().unwrap()).unwrap();
        assert_eq!(stored_val["status"], "pending_delivery");
        assert_eq!(stored_val["card_message_id"], "");

        // Callback BEFORE morning flush MUST fail closed!
        assert!(ack_card_callback(
            &mut store,
            &cfg,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "cancel_batch_submit".into(),
                batch_id: batch.batch_id.clone(),
                open_message_id: "om_morning_batch_1".into(),
                ..Default::default()
            },
            night_dt,
        )
        .is_err());

        // Simulate morning flush delivering the batch card!
        let b_dedup = format!("inv-batch-card-{}", batch.batch_id);
        let n = store
            .connection()
            .execute(
                "UPDATE notifications SET status = 'sent', open_message_id = 'om_morning_batch_1' WHERE dedup_key = ?1",
                params![b_dedup],
            )
            .unwrap();
        assert_eq!(n, 1);

        // Lazy hydration in validate_callback_auth_and_job (via ack_card_callback) binds & transitions to card_sent!
        let ack = ack_card_callback(
            &mut store,
            &cfg,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "cancel_batch_submit".into(),
                batch_id: batch.batch_id.clone(),
                open_message_id: "om_morning_batch_1".into(),
                ..Default::default()
            },
            night_dt,
        )
        .unwrap();
        assert!(ack.ack_within_3s);

        let hydrated: serde_json::Value =
            serde_json::from_str(&store.get_kv(&kv_key).unwrap().unwrap()).unwrap();
        assert_eq!(hydrated["status"], "card_sent");
        assert_eq!(hydrated["card_message_id"], "om_morning_batch_1");

        // Now reset to pending_delivery to also verify handle_batch_card_callback's own lazy hydration!
        let mut reset = hydrated.clone();
        reset["status"] = serde_json::json!("pending_delivery");
        reset["card_message_id"] = serde_json::json!("");
        store
            .set_kv(&kv_key, &serde_json::to_string(&reset).unwrap())
            .unwrap();

        let res = handle_batch_card_callback(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "cancel_batch_submit".into(),
                batch_id: batch.batch_id.clone(),
                open_message_id: "om_morning_batch_1".into(),
                event_id: "evt_morning_cancel_1".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            BatchCardOutcome::Cancelled {
                batch_id: batch.batch_id.clone(),
            }
        );
    }
}

#[tokio::test]
async fn test_p1_2_empty_source_msg_id_append_dedup_backfill_and_zero_written_fail_closed() {
    let Some(py_bin) = find_openpyxl_python() else {
        eprintln!("skipping P1-2 real openpyxl test: openpyxl python not found");
        return;
    };
    let dir = TempDir::new("p1_2_empty_msg_id");
    let home = dir.path();
    let root_dir = home.join("invoices");
    fs::create_dir_all(&root_dir).unwrap();
    let xlsx = root_dir.join("reimbursement_ledger.xlsx");

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.python_bin = py_bin.clone();
    let ctx = make_ctx(home, cfg, false);

    let (id_rcpt1, id_rcpt2) = {
        let mut store = ctx.store.lock().await;
        let id1 = insert_invoice_job_if_new(
            &mut store,
            "sha_local_rcpt_1",
            &root_dir.join("待报销发票/无发票报销/local_receipt_01.png"),
            "",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "receipt_screenshot".into(),
                invoice_date: "2026-12-20".into(),
                seller_name: "Local Shop A".into(),
                item_content: "本地小票A".into(),
                amount_cents: Some(1500),
                currency: "CNY".into(),
                has_invoice: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let id2 = insert_invoice_job_if_new(
            &mut store,
            "sha_local_rcpt_2",
            &root_dir.join("待报销发票/无发票报销/local_receipt_02.png"),
            "",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "receipt_screenshot".into(),
                invoice_date: "2026-12-20".into(),
                seller_name: "Local Shop B".into(),
                item_content: "本地小票B".into(),
                amount_cents: Some(2500),
                currency: "CNY".into(),
                has_invoice: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        (id1, id2)
    };

    let append_payload = serde_json::json!({
        "records": [
            {
                "folder": "待报销发票/无发票报销",
                "filename": "local_receipt_01.png",
                "invoice_code": "",
                "invoice_number": "",
                "invoice_date": "2026-12-20",
                "seller_name": "Local Shop A",
                "item_content": "本地小票A",
                "amount": 15.0,
                "doc_kind": "receipt_screenshot",
                "status": "archived_excel",
                "source_msg_id": ""
            },
            {
                "folder": "待报销发票/无发票报销",
                "filename": "local_receipt_02.png",
                "invoice_code": "",
                "invoice_number": "",
                "invoice_date": "2026-12-20",
                "seller_name": "Local Shop B",
                "item_content": "本地小票B",
                "amount": 25.0,
                "doc_kind": "receipt_screenshot",
                "status": "archived_excel",
                "source_msg_id": ""
            },
            {
                "folder": "待报销发票",
                "filename": "trans_local.pdf",
                "invoice_code": "",
                "invoice_number": "",
                "invoice_date": "2026-12-20",
                "doc_kind": "etc_trans",
                "status": "archived_excel",
                "source_msg_id": ""
            }
        ]
    });

    {
        let mut store = ctx.store.lock().await;
        let r1 = sync_excel_with_lock(
            &ctx,
            &mut store,
            "append",
            &[id_rcpt1, id_rcpt2],
            &append_payload,
        )
        .await
        .unwrap();
        assert_eq!(r1.written_rows, 3);

        // Retry exact same empty-source_msg_id append payload -> MUST deduplicate by filename (0 rows)!
        let r2 = sync_excel_with_lock(
            &ctx,
            &mut store,
            "append",
            &[id_rcpt1, id_rcpt2],
            &append_payload,
        )
        .await
        .unwrap();
        assert_eq!(
            r2.written_rows, 0,
            "empty-source_msg_id receipt & etc_trans retries must dedup by filename"
        );

        // Backfill ONLY local_receipt_01.png (empty invoice_number AND empty source_msg_id)!
        let bf_ok = sync_excel_with_lock(
            &ctx,
            &mut store,
            "backfill",
            &[id_rcpt1],
            &serde_json::json!({
                "updates": [{
                    "source_msg_id": "",
                    "filename": "local_receipt_01.png",
                    "invoice_code": "",
                    "invoice_number": "",
                    "doc_kind": "receipt_screenshot",
                    "status": "submitted",
                    "approval_instance_code": "INST_LOCAL_001"
                }]
            }),
        )
        .await
        .unwrap();
        assert_eq!(bf_ok.written_rows, 1);
        assert_eq!(
            get_invoice_job(&store, id_rcpt1)
                .unwrap()
                .unwrap()
                .excel_writeback_status,
            "backfilled"
        );

        // Backfill matching 0 rows (nonexistent filename) MUST fail closed and NOT mark 'backfilled'!
        let bf_miss = sync_excel_with_lock(
            &ctx,
            &mut store,
            "backfill",
            &[id_rcpt2],
            &serde_json::json!({
                "updates": [{
                    "source_msg_id": "",
                    "filename": "does_not_exist.png",
                    "invoice_code": "",
                    "invoice_number": "",
                    "doc_kind": "receipt_screenshot",
                    "status": "submitted",
                    "approval_instance_code": "INST_LOCAL_002"
                }]
            }),
        )
        .await;
        assert!(
            bf_miss.is_err(),
            "backfill with written_rows == 0 must fail closed"
        );
        assert_eq!(
            get_invoice_job(&store, id_rcpt2)
                .unwrap()
                .unwrap()
                .excel_writeback_status,
            "written",
            "failed 0-row backfill must NOT flip excel_writeback_status to backfilled"
        );
    }

    // Parse actual .xlsx bytes to verify ONLY local_receipt_01.png was backfilled (local_receipt_02 & trans_local untouched)!
    let verify_py = r#"
import sys, openpyxl
wb = openpyxl.load_workbook(sys.argv[1])
ws = wb["发票清单"]
headers = {ws.cell(1, c).value: c for c in range(1, ws.max_column + 1)}
assert ws.max_row == 4, f"expected 3 data rows, got {ws.max_row - 1}"
rows = {}
for r in range(2, ws.max_row + 1):
    fn = ws.cell(r, headers["文件名"]).value
    rows[fn] = (ws.cell(r, headers["报销状态"]).value, ws.cell(r, headers["飞书审批单号"]).value)
assert rows["local_receipt_01.png"] == ("submitted", "INST_LOCAL_001"), rows
assert rows["local_receipt_02.png"][0] == "archived_excel", rows
assert rows["local_receipt_02.png"][1] in (None, ""), rows
assert rows["trans_local.pdf"][0] == "archived_excel", rows
print("OK")
"#;
    let out = std::process::Command::new(&py_bin)
        .args(["-c", verify_py, xlsx.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "xlsx verification failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn test_p1_5_file_move_rollback_and_p1_6_widget_types_multi_fieldlist() {
    let dir = TempDir::new("p1_5_p1_6_rollback_widgets");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    // 1. P1-5: If SQLite tx fails AFTER move_collision_safe, file MUST be rolled back to 待分类/!
    let src_pdf = staging.join("rollback_me.pdf");
    fs::write(&src_pdf, b"%PDF-1.4\n%%rollback-test").unwrap();

    let cfg = base_config(home, &root_dir);
    let ctx = make_ctx(home, cfg.clone(), false);
    let rb_job_id = {
        let mut store = ctx.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_rollback_01",
            &src_pdf,
            "msg_rb_1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000666777888".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Rollback Vendor".into(),
                item_content: "测试回滚".into(),
                amount_cents: Some(5000),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET card_message_id = 'om_rb_1', status = 'card_sent' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        // Force the UPDATE inside apply_card_classification's tx to fail AFTER file move!
        store
            .connection_mut()
            .execute(
                "CREATE TRIGGER fail_rb_update BEFORE UPDATE ON invoice_jobs
                 WHEN NEW.id = (SELECT id FROM invoice_jobs WHERE source_sha256 = 'sha_rollback_01')
                 BEGIN SELECT RAISE(ABORT, 'simulated db tx failure'); END;",
                [],
            )
            .unwrap();
        id
    };

    {
        let mut store = ctx.store.lock().await;
        let err = apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "classify_real".into(),
                job_id: rb_job_id,
                open_message_id: "om_rb_1".into(),
                expense_type: Some("常用报销".into()),
                expense_content: Some("办公用品".into()),
                payment_method: Some("微信/支付宝".into()),
                ..Default::default()
            },
        )
        .await;
        assert!(err.is_err(), "triggered DB failure must propagate");
        assert!(
            src_pdf.exists(),
            "file must be rolled back to original 待分类/ path when DB tx fails"
        );
        assert!(
            !root_dir.join("待报销发票/rollback_me.pdf").exists(),
            "moved file must not remain orphaned in 待报销发票/"
        );
    }

    // 2. P1-6: Multi-fieldList form + non-default widget types (textarea / radio / attachment) preserved!
    // Also verify P1-4: excel_writeback_status is ALREADY 'deferred_locked' in SQLite BEFORE excel_append.py finishes!
    let captured_form_path = home.join("captured_p16_form.json");
    let db_path_p16 = home.join("assistant.db");
    let mock_lark = home.join("mock_lark_p16.py");
    fs::write(
        &mock_lark,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
FORM_DEF = [
    {{"id": "widget_exp_type", "name": "费用类型", "type": "radio", "option": [
        {{"value": "opt_common", "text": "常用报销"}}
    ]}},
    {{"id": "widget_exp_content", "name": "费用内容", "type": "radio", "option": [
        {{"value": "opt_office", "text": "办公用品"}}
    ]}},
    {{"id": "widget_unrelated_list", "name": "行程列表", "type": "fieldList", "children": [
        {{"id": "wrong_date", "name": "出发日期", "type": "date"}},
        {{"id": "wrong_amt", "name": "预算", "type": "amount"}},
        {{"id": "wrong_content", "name": "行程备注", "type": "input"}},
        {{"id": "wrong_pay", "name": "付款方式", "type": "radioV2", "option": [{{"value": "bad_wx", "text": "微信/支付宝"}}]}}
    ]}},
    {{"id": "widget_details", "name": "费用明细", "type": "fieldList", "children": [
        {{"id": "real_date", "name": "日期", "type": "date"}},
        {{"id": "real_pay", "name": "付款方式", "type": "radio", "option": [{{"value": "opt_wx", "text": "微信/支付宝"}}]}},
        {{"id": "real_amt", "name": "金额", "type": "amount"}},
        {{"id": "real_content", "name": "明细说明", "type": "textarea"}},
        {{"id": "real_inv", "name": "是否有发票", "type": "radio", "option": [{{"value": "opt_yes", "text": "有发票"}}, {{"value": "opt_no", "text": "无发票"}}]}}
    ]}},
    {{"id": "widget_attachment", "name": "附件", "type": "attachment"}}
]
if args[:3] == ["approval", "approvals", "get"]:
    seen, has_json, i = {{}}, False, 3
    while i < len(args):
        if args[i] == "--json":
            has_json = True; i += 1
        elif args[i] in ("--approval-code", "--as") and i + 1 < len(args):
            seen[args[i]] = args[i + 1]; i += 2
        else:
            sys.exit(2)
    if not has_json or seen.get("--as") != "user" or not seen.get("--approval-code"):
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"is_external": False, "form": json.dumps(FORM_DEF)}}}}))
elif args[:3] == ["api", "POST", "/approval/openapi/v2/file/upload"]:
    seen, has_json, i = {{}}, False, 3
    while i < len(args):
        if args[i] == "--json":
            has_json = True; i += 1
        elif args[i] in ("--as", "--file", "--data") and i + 1 < len(args):
            seen[args[i]] = args[i + 1]; i += 2
        else:
            sys.exit(2)
    if not has_json or seen.get("--as") != "bot" or "--file" not in seen or "--data" not in seen:
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"code": "FC_P16_01"}}}}))
elif args[:3] == ["approval", "instances", "create"]:
    seen, has_json, has_yes, i = {{}}, False, False, 3
    while i < len(args):
        if args[i] == "--json":
            has_json = True; i += 1
        elif args[i] == "--yes":
            has_yes = True; i += 1
        elif args[i] in ("--data", "--as") and i + 1 < len(args):
            seen[args[i]] = args[i + 1]; i += 2
        else:
            sys.exit(2)
    if not has_json or not has_yes or seen.get("--as") != "user" or "--data" not in seen:
        sys.exit(2)
    data = json.loads(seen["--data"])
    with open({captured_form_path:?}, "w", encoding="utf-8") as fh:
        fh.write(data["form"])
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": "INST_P16_01"}}}}))
else:
    sys.exit(2)
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_py = home.join("mock_excel_p16.py");
    fs::write(
        &mock_py,
        format!(
            r#"#!/usr/bin/env python3
import json, sqlite3, sys
args = sys.argv[1:]
if len(args) != 7 or args[1] != "--xlsx" or args[3] != "--mode" or args[5] != "--input":
    sys.exit(2)
mode = args[4]
if mode not in ("append", "backfill"):
    sys.exit(2)
payload = json.load(open(args[6], "r", encoding="utf-8"))
if mode == "backfill":
    if "updates" not in payload or not payload["updates"] or not payload["updates"][0].get("filename"):
        sys.exit(2)
    conn = sqlite3.connect({db_path_p16:?})
    row = conn.execute(
        "SELECT status, excel_writeback_status FROM invoice_jobs WHERE source_sha256 = 'sha_p16_01'"
    ).fetchone()
    conn.close()
    if row != ("submitted", "deferred_locked"):
        sys.stderr.write(f"expected ('submitted', 'deferred_locked') before backfill commit, got {{row}}\n")
        sys.exit(3)
print(json.dumps({{"ok": True, "written_rows": 1, "deferred_locked": False}}))
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg16 = base_config(home, &root_dir);
    cfg16.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    cfg16.channels.integrations.python_bin = mock_py.display().to_string();
    let ctx16 = make_ctx(home, cfg16.clone(), false);

    let att16 = root_dir.join("待报销发票/p16_inv.pdf");
    fs::create_dir_all(att16.parent().unwrap()).unwrap();
    fs::write(&att16, b"%PDF-1.4\n%%p16").unwrap();

    {
        let mut store = ctx16.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_p16_01",
            &att16,
            "msg_p16_1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000112233445".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg16.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Widget Vendor".into(),
                item_content: "多行说明测试".into(),
                amount_cents: Some(8800),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real', expense_type = '常用报销', expense_content = '办公用品',
                     payment_method = '微信/支付宝', status = 'archived_excel', excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![id],
            )
            .unwrap();
        let batch = build_approval_batches(&store, &cfg16).unwrap().remove(0);
        let status = submit_approval_batch(&ctx16, &mut store, &batch)
            .await
            .unwrap();
        assert_eq!(
            status,
            BatchSubmitStatus::Submitted {
                instance_code: "INST_P16_01".into()
            }
        );
    }

    let form_widgets: Vec<serde_json::Value> =
        serde_json::from_str(&fs::read_to_string(&captured_form_path).unwrap()).unwrap();
    let by_id: HashMap<String, serde_json::Value> = form_widgets
        .into_iter()
        .map(|w| (w["id"].as_str().unwrap().to_owned(), w))
        .collect();
    assert_eq!(by_id["widget_exp_type"]["type"], "radio");
    assert_eq!(by_id["widget_exp_content"]["type"], "radio");
    assert_eq!(by_id["widget_attachment"]["type"], "attachment");
    let detail_row = by_id["widget_details"]["value"][0].as_array().unwrap();
    let det_by_id: HashMap<String, serde_json::Value> = detail_row
        .iter()
        .map(|w| (w["id"].as_str().unwrap().to_owned(), w.clone()))
        .collect();
    assert!(
        !det_by_id.contains_key("wrong_date") && !det_by_id.contains_key("wrong_content"),
        "unrelated fieldList children must NOT pollute widget_details"
    );
    assert_eq!(det_by_id["real_pay"]["type"], "radio");
    assert_eq!(det_by_id["real_content"]["type"], "textarea");
    assert_eq!(det_by_id["real_inv"]["type"], "radio");

    // Legacy cached ApprovalFormSchema JSON without the 6 *_widget_type fields must still deserialize!
    let legacy_json = r#"{
        "fetched_at": "2026-12-20T00:00:00+08:00",
        "expense_type_widget_id": "w1",
        "expense_content_widget_id": "w2",
        "summary_widget_id": "w3",
        "details_widget_id": "w4",
        "attachment_widget_id": "w5",
        "detail_date_widget_id": "d1",
        "detail_payment_widget_id": "d2",
        "detail_amount_widget_id": "d3",
        "detail_content_widget_id": "d4",
        "detail_has_invoice_widget_id": "d5",
        "widget_options": {}
    }"#;
    let legacy_schema: ApprovalFormSchema = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(legacy_schema.expense_type_widget_type, "radioV2");
    assert_eq!(legacy_schema.attachment_widget_type, "attachmentV2");
    assert_eq!(legacy_schema.detail_content_widget_type, "input");
}

#[tokio::test]
async fn test_p2_1_p2_2_p2_3_batch_split_malformed_xml_and_uscc_position() {
    let dir = TempDir::new("p2_edge_cases");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    let reimb_dir = root_dir.join("待报销发票");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&reimb_dir).unwrap();

    // --- P2-1(a): Shared 20 MiB multi-invoice PDF MUST stay in ONE batch (no double-counting!) ---
    let shared_pdf = reimb_dir.join("shared_20m.pdf");
    {
        let f = fs::File::create(&shared_pdf).unwrap();
        f.set_len(20 * 1024 * 1024).unwrap();
    }
    let cfg = base_config(home, &root_dir);
    let mut store = Store::open(&home.join("p2_1a.db")).unwrap();
    for (idx, num) in [
        (0i64, "26442000000800000001"),
        (1i64, "26442000000800000002"),
    ] {
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_shared_20m",
            &shared_pdf,
            "msg_sh",
            "",
            &ParsedInvoiceCandidate {
                item_index: idx,
                doc_kind: "pdf_text".into(),
                invoice_number: num.into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Multi Vendor".into(),
                item_content: format!("多票项 {idx}"),
                amount_cents: Some(1000),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real', expense_type = '常用报销', expense_content = '办公用品',
                     payment_method = '微信/支付宝', status = 'archived_excel', excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![id],
            )
            .unwrap();
    }
    let shared_batches = build_approval_batches(&store, &cfg).unwrap();
    assert_eq!(
        shared_batches.len(),
        1,
        "shared 20 MiB PDF across 2 jobs must NOT double-count and falsely split"
    );
    assert_eq!(shared_batches[0].job_ids.len(), 2);
    assert_eq!(shared_batches[0].attachment_paths.len(), 1);
    assert_eq!(shared_batches[0].total_attachment_bytes, 20 * 1024 * 1024);

    // --- P2-1(b): ETC split MUST include linked trans.pdf in BOTH Batch 1 AND Batch 2! ---
    let mut store_etc = Store::open(&home.join("p2_1b.db")).unwrap();
    let etc_inv1 = reimb_dir.join("etc_inv_1.pdf");
    let etc_inv2 = reimb_dir.join("etc_inv_2.pdf");
    let etc_trans = reimb_dir.join("etc_trans_shared.pdf");
    fs::File::create(&etc_inv1)
        .unwrap()
        .set_len(20 * 1024 * 1024)
        .unwrap();
    fs::File::create(&etc_inv2)
        .unwrap()
        .set_len(15 * 1024 * 1024)
        .unwrap();
    fs::File::create(&etc_trans)
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();

    insert_invoice_job_if_new(
        &mut store_etc,
        "sha_etc_trans",
        &etc_trans,
        "msg_etc",
        "grp_etc_1",
        &ParsedInvoiceCandidate {
            item_index: 0,
            doc_kind: "etc_trans".into(),
            has_invoice: true,
            ..Default::default()
        },
    )
    .unwrap();
    for (sha, path, num) in [
        ("sha_etc_1", &etc_inv1, "26442000000810000001"),
        ("sha_etc_2", &etc_inv2, "26442000000810000002"),
    ] {
        let id = insert_invoice_job_if_new(
            &mut store_etc,
            sha,
            path,
            "msg_etc",
            "grp_etc_1",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: num.into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Highway ETC".into(),
                item_content: "ETC通行费".into(),
                amount_cents: Some(3000),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store_etc
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real', expense_type = '常用报销', expense_content = '交通出行',
                     payment_method = '微信/支付宝', status = 'archived_excel', excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![id],
            )
            .unwrap();
    }
    let etc_batches = build_approval_batches(&store_etc, &cfg).unwrap();
    assert_eq!(
        etc_batches.len(),
        2,
        "20+1+15 MiB must split into 2 batches"
    );
    assert!(
        etc_batches[0].attachment_paths.contains(&etc_trans),
        "Batch 1 must include linked etc_trans"
    );
    assert!(
        etc_batches[1].attachment_paths.contains(&etc_trans),
        "Batch 2 must ALSO include linked etc_trans after split"
    );

    // --- P2-2: Non-UTF-8 & malformed XML never abort run() or hit VisionOCR; tax-inclusive amount never overwritten ---
    let xml_tax_incl = r#"<EInvoice>
        <EIid>26442000000700000001</EIid>
        <TaxInclusiveTotalAmount>113.00</TaxInclusiveTotalAmount>
        <TotalAmount>100.00</TotalAmount>
        <Amount>50.00</Amount>
    </EInvoice>"#;
    let parsed_xml = parse_xml_invoice(xml_tax_incl).unwrap();
    assert_eq!(
        parsed_xml.amount_cents,
        Some(11300),
        "<TotalAmount>/<Amount> must NEVER overwrite <TaxInclusiveTotalAmount>"
    );
    let xml_jshj = r#"<EInvoice><Fphm>26442000000700000002</Fphm><Jshj>226.50</Jshj><TotalAmount>200.00</TotalAmount></EInvoice>"#;
    assert_eq!(
        parse_xml_invoice(xml_jshj).unwrap().amount_cents,
        Some(22650)
    );

    let ocr_xml_log = home.join("ocr_xml_guard.log");
    let mock_ocr_guard = home.join("mock_ocr_xml_guard.py");
    fs::write(
        &mock_ocr_guard,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if not args or args[0] != "vision-ocr":
    sys.exit(2)
files = []
i = 1
while i < len(args):
    if args[i] == "--dpi" and i + 1 < len(args):
        i += 2
    elif args[i] == "--file" and i + 1 < len(args):
        files.append(args[i + 1])
        i += 2
    else:
        sys.exit(2)
with open({ocr_xml_log:?}, "a", encoding="utf-8") as fh:
    for f in files:
        fh.write(f + "\n")
print(json.dumps({{"ok": True, "results": []}}))
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_ocr_guard, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        staging.join("gbk_non_utf8.xml"),
        b"\xb9\xba\xc2\xf2\xb7\xbd<bad>",
    )
    .unwrap();
    fs::write(staging.join("malformed.xml"), b"<EInvoice><EIid>broken").unwrap();
    let mut cfg_xml = base_config(home, &root_dir);
    cfg_xml.channels.integrations.swift_helper_bin = mock_ocr_guard.display().to_string();
    cfg_xml.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(home, "ou_demo_001")
        .display()
        .to_string();
    let ctx_xml = make_ctx(home, cfg_xml, false);
    let xml_out = run(&ctx_xml).await.unwrap();
    assert_eq!(xml_out.inserted_count, 2);
    assert!(
        !ocr_xml_log.exists(),
        "non-UTF-8 and malformed .xml files must NEVER be sent to VisionOCR"
    );
    {
        let store = ctx_xml.store.lock().await;
        let kinds: Vec<(String, i32)> = store
            .connection()
            .prepare("SELECT doc_kind, needs_manual_amount FROM invoice_jobs ORDER BY id ASC")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(kinds, vec![("unknown".into(), 1), ("unknown".into(), 1)]);
    }

    // --- P2-3: Lone USCC position vs seller marker & two-column `名 称：` stop ---
    let seller_uscc = generate_valid_uscc("91440101MA5D01234");
    let buyer_uscc = generate_valid_uscc("91310000MA1FL8XQ3");

    let text_only_seller_uscc = format!(
        "发票号码：26442000000600000001\n购买方名称：个人\n销售方名称：Demo Seller Co\n纳税人识别号：{seller_uscc}\n价税合计：¥55.00"
    );
    let c_seller = parse_text_into_invoices(&text_only_seller_uscc, "pdf_text");
    assert_eq!(c_seller[0].buyer_tax_id, "");
    assert_eq!(c_seller[0].seller_tax_id, seller_uscc);

    let text_only_buyer_uscc = format!(
        "发票号码：26442000000600000002\n购买方名称：Acme Corp\n纳税人识别号：{buyer_uscc}\n销售方名称：Demo Seller Co\n价税合计：¥55.00"
    );
    let c_buyer = parse_text_into_invoices(&text_only_buyer_uscc, "pdf_text");
    assert_eq!(c_buyer[0].buyer_tax_id, buyer_uscc);
    assert_eq!(c_buyer[0].seller_tax_id, "");

    let two_col_mingcheng =
        "发票号码：26442000000600000003\n名称：Acme Corp   名 称：Demo Seller Co\n价税合计：¥66.00";
    let c_mc = parse_text_into_invoices(two_col_mingcheng, "pdf_text");
    assert_eq!(c_mc[0].buyer_name, "Acme Corp");
}

#[tokio::test]
async fn test_live_run_reconciles_pending_submit_and_dispatches_idempotent_batch_card() {
    let dir = TempDir::new("f1_live_run_batch");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    let reimb_dir = root_dir.join("待报销发票");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&reimb_dir).unwrap();

    let calls_log = home.join("lark_f1_calls.jsonl");
    let card_seq_file = home.join("card_seq");
    fs::write(&card_seq_file, "0").unwrap();

    // Strict lark-cli mock: validates exact subcommands, flags, Card 2.0 schema, and fails on auto instances create.
    let mock_lark = home.join("mock_lark_f1.py");
    let lark_script = format!(
        r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
log_path = {calls_log:?}
seq_path = {card_seq_file:?}

def record(entry):
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry, ensure_ascii=False) + "\n")

if args[:3] == ["approval", "instances", "create"]:
    record({{"op": "instances_create", "args": args}})
    sys.stderr.write("FORBIDDEN: pipeline_invoice::run must NEVER auto-submit approvals\n")
    sys.exit(2)

if args[:3] == ["approval", "instances", "initiated"]:
    seen = {{}}
    flags = set()
    i = 3
    while i < len(args):
        a = args[i]
        if a in ("--page-all", "--json"):
            flags.add(a)
            i += 1
        elif a in ("--definition-code", "--as", "--page-limit"):
            if i + 1 >= len(args):
                sys.exit(2)
            seen[a] = args[i + 1]
            i += 2
        else:
            sys.stderr.write(f"unexpected initiated arg: {{a}}\n")
            sys.exit(2)
    if (
        "--page-all" not in flags
        or "--json" not in flags
        or seen.get("--definition-code") != "APPROVAL_CODE_DEMO_001"
        or seen.get("--as") != "user"
        or seen.get("--page-limit") != "5"
    ):
        sys.exit(2)
    record({{"op": "instances_initiated"}})
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instances": [{{"instance_code": "INST_F1_RECONCILED"}}]}}}}))
    sys.exit(0)

if args[:3] == ["approval", "instances", "get"]:
    seen = {{}}
    has_json = False
    i = 3
    while i < len(args):
        a = args[i]
        if a == "--json":
            has_json = True
            i += 1
        elif a in ("--instance-code", "--as"):
            if i + 1 >= len(args):
                sys.exit(2)
            seen[a] = args[i + 1]
            i += 2
        else:
            sys.stderr.write(f"unexpected get arg: {{a}}\n")
            sys.exit(2)
    if not has_json or seen.get("--instance-code") != "INST_F1_RECONCILED" or seen.get("--as") != "user":
        sys.exit(2)
    record({{"op": "instances_get", "instance_code": seen["--instance-code"]}})
    print(json.dumps({{
        "ok": True,
        "code": 0,
        "data": {{
            "instance_code": "INST_F1_RECONCILED",
            "status": "APPROVED",
            "batch_id": "batch_real_pending_f1",
            "form": "[]"
        }}
    }}))
    sys.exit(0)

if args[:2] == ["im", "+messages-send"]:
    seen = {{}}
    has_json = False
    i = 2
    while i < len(args):
        a = args[i]
        if a == "--json":
            has_json = True
            i += 1
        elif a in ("--as", "--user-id", "--msg-type", "--content", "--idempotency-key"):
            if i + 1 >= len(args):
                sys.exit(2)
            seen[a] = args[i + 1]
            i += 2
        else:
            sys.stderr.write(f"unexpected send arg: {{a}}\n")
            sys.exit(2)
    if (
        not has_json
        or seen.get("--as") != "bot"
        or seen.get("--user-id") != "ou_demo_001"
        or seen.get("--msg-type") != "interactive"
        or not seen.get("--idempotency-key", "").startswith("inv-batch-card-")
    ):
        sys.stderr.write(f"invalid send params: {{seen}}\n")
        sys.exit(2)
    card = json.loads(seen["--content"])
    if card.get("schema") != "2.0" or card.get("header", {{}}).get("title", {{}}).get("content") != "报销批次审批提交确认":
        sys.stderr.write(f"unexpected batch card payload: {{card}}\n")
        sys.exit(2)
    raw = seen["--content"]
    for tok in ("{{{{batch_id}}}}", "{{{{reimburse_mode}}}}", "{{{{expense_type}}}}", "{{{{expense_content}}}}", "{{{{item_count}}}}", "{{{{total_amount}}}}", "{{{{currency}}}}", "{{{{details_markdown}}}}"):
        if tok in raw:
            sys.stderr.write(f"unresolved placeholder {{tok}}\n")
            sys.exit(2)
    # Extract batch_id from confirm_submit_batch button value
    cols = card["body"]["elements"][2]["columns"]
    confirm_val = cols[0]["elements"][0]["behaviors"][0]["value"]
    cancel_val = cols[1]["elements"][0]["behaviors"][0]["value"]
    if (
        confirm_val.get("kind") != "invoice_batch"
        or confirm_val.get("action") != "confirm_submit_batch"
        or cancel_val.get("kind") != "invoice_batch"
        or cancel_val.get("action") != "cancel_batch"
        or not confirm_val.get("batch_id")
    ):
        sys.stderr.write(f"invalid batch card callback values: {{confirm_val}} / {{cancel_val}}\n")
        sys.exit(2)
    seq = int(open(seq_path, "r", encoding="utf-8").read().strip()) + 1
    with open(seq_path, "w", encoding="utf-8") as sf:
        sf.write(str(seq))
    msg_id = f"om_f1_batch_card_{{seq}}"
    record({{
        "op": "batch_card_send",
        "batch_id": confirm_val["batch_id"],
        "message_id": msg_id,
        "markdown": card["body"]["elements"][0]["content"],
    }})
    print(json.dumps({{"ok": True, "code": 0, "data": {{"message_id": msg_id}}}}))
    sys.exit(0)

sys.stderr.write(f"unexpected lark-cli invocation: {{args}}\n")
sys.exit(2)
"#,
        calls_log = calls_log.display().to_string(),
        card_seq_file = card_seq_file.display().to_string(),
    );
    fs::write(&mock_lark, lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    // Strict excel_append.py mock for backfill verification.
    let mock_py = home.join("mock_excel_f1.py");
    let py_script = r#"#!/usr/bin/env python3
import json, os, stat, sys
args = sys.argv[1:]
if len(args) != 7 or not args[0].endswith("excel_append.py"):
    sys.exit(2)
if args[1] != "--xlsx" or args[3] != "--mode" or args[5] != "--input":
    sys.exit(2)
if stat.S_IMODE(os.stat(args[6]).st_mode) != 0o600:
    sys.exit(2)
with open(args[6], "r", encoding="utf-8") as fh:
    payload = json.load(fh)
count = len(payload.get("updates", [])) if args[4] == "backfill" else len(payload.get("records", []))
print(json.dumps({"ok": True, "written_rows": count, "deferred_locked": False}))
"#;
    fs::write(&mock_py, py_script).unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.invoice.chat_id.clear();
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    cfg.channels.integrations.python_bin = mock_py.display().to_string();
    let live_ctx = make_ctx(home, cfg.clone(), false);

    let f_pending = reimb_dir.join("pending_f1.pdf");
    let f_ready_1 = reimb_dir.join("ready_f1_1.pdf");
    let f_ready_2 = reimb_dir.join("ready_f1_2.pdf");
    fs::write(&f_pending, b"%PDF-1.4\n%%pending").unwrap();
    fs::write(&f_ready_1, b"%PDF-1.4\n%%ready1").unwrap();
    fs::write(&f_ready_2, b"%PDF-1.4\n%%ready2").unwrap();

    let (id_pending, id_ready_1) = {
        let mut store = live_ctx.store.lock().await;
        let jp = insert_invoice_job_if_new(
            &mut store,
            "sha_f1_pending",
            &f_pending,
            "msg_f1_p",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000900000001".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Demo Pending Vendor".into(),
                item_content: "历史待核单报销".into(),
                amount_cents: Some(8800),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real',
                     expense_type = '常用报销',
                     expense_content = '办公用品',
                     payment_method = '微信/支付宝',
                     batch_id = 'batch_real_pending_f1',
                     status = 'pending_submit',
                     excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![jp],
            )
            .unwrap();

        let jr1 = insert_invoice_job_if_new(
            &mut store,
            "sha_f1_ready_1",
            &f_ready_1,
            "msg_f1_r1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000900000002".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Demo Ready Vendor 1".into(),
                item_content: "办公文具采购".into(),
                amount_cents: Some(12345),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real',
                     expense_type = '常用报销',
                     expense_content = '办公用品',
                     payment_method = '微信/支付宝',
                     status = 'archived_excel',
                     excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![jr1],
            )
            .unwrap();
        (jp, jr1)
    };

    let read_calls = || -> Vec<serde_json::Value> {
        if !calls_log.exists() {
            return Vec::new();
        }
        fs::read_to_string(&calls_log)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };

    // 0. Dry-run MUST NOT reconcile, send batch cards, create lock files, or call lark-cli!
    let mut dry_cfg = cfg.clone();
    dry_cfg.global.dry_run = true;
    let dry_ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(dry_cfg),
        store: Arc::clone(&live_ctx.store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: live_ctx.now,
        force_digest: false,
    };
    let dry_out = run(&dry_ctx).await.unwrap();
    assert_eq!(dry_out.status, "dry_run");
    assert!(
        read_calls().is_empty(),
        "dry-run must NEVER invoke lark-cli"
    );
    assert!(
        !home.join("locks/invoice_batch.lock").exists(),
        "dry-run must NEVER create invoice_batch.lock"
    );
    {
        let store = live_ctx.store.lock().await;
        assert_eq!(
            get_invoice_job(&store, id_pending).unwrap().unwrap().status,
            "pending_submit"
        );
    }

    // 1. Live Tick 1: reconciles pending_submit -> approved + backfills Excel, AND sends ONE batch submit card!
    let out1 = run(&live_ctx).await.unwrap();
    assert_eq!(
        out1.status, "ok",
        "tick 1 must succeed cleanly: {}",
        out1.error_summary
    );
    assert!(home.join("locks/invoice_batch.lock").exists());

    {
        let store = live_ctx.store.lock().await;
        let jp = get_invoice_job(&store, id_pending).unwrap().unwrap();
        assert_eq!(jp.status, "approved");
        assert_eq!(jp.approval_instance_code, "INST_F1_RECONCILED");
        assert_eq!(jp.excel_writeback_status, "backfilled");

        // Ready job stays archived_excel (NEVER auto-submitted!)
        let jr1 = get_invoice_job(&store, id_ready_1).unwrap().unwrap();
        assert_eq!(jr1.status, "archived_excel");
    }

    let calls1 = read_calls();
    assert_eq!(
        calls1
            .iter()
            .filter(|c| c["op"] == "instances_initiated")
            .count(),
        1
    );
    assert_eq!(
        calls1.iter().filter(|c| c["op"] == "instances_get").count(),
        1
    );
    assert_eq!(
        calls1
            .iter()
            .filter(|c| c["op"] == "batch_card_send")
            .count(),
        1
    );
    assert_eq!(
        calls1
            .iter()
            .filter(|c| c["op"] == "instances_create")
            .count(),
        0,
        "run() must NEVER auto-call approval instances create"
    );
    let first_card_call = calls1
        .iter()
        .find(|c| c["op"] == "batch_card_send")
        .unwrap();
    assert!(
        first_card_call["markdown"]
            .as_str()
            .unwrap()
            .contains(&format!("#{id_ready_1}")),
        "batch card must list ready job #{id_ready_1}"
    );

    // 2. Live Tick 2: idempotency guard prevents duplicate batch confirmation card spam AND skips initiated query!
    let out2 = run(&live_ctx).await.unwrap();
    assert_eq!(out2.status, "ok");
    let calls2 = read_calls();
    assert_eq!(
        calls2.len(),
        calls1.len(),
        "second run() tick must send ZERO duplicate batch cards and make ZERO lark-cli calls"
    );

    // 3. New invoice joins the same group -> fingerprint changes -> ONE fresh updated batch card is dispatched!
    let id_ready_2 = {
        let mut store = live_ctx.store.lock().await;
        let jr2 = insert_invoice_job_if_new(
            &mut store,
            "sha_f1_ready_2",
            &f_ready_2,
            "msg_f1_r2",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000900000003".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Demo Ready Vendor 2".into(),
                item_content: "打印纸采购".into(),
                amount_cents: Some(5000),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real',
                     expense_type = '常用报销',
                     expense_content = '办公用品',
                     payment_method = '微信/支付宝',
                     status = 'archived_excel',
                     excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![jr2],
            )
            .unwrap();
        jr2
    };

    let out3 = run(&live_ctx).await.unwrap();
    assert_eq!(out3.status, "ok");
    let calls3 = read_calls();
    let sent_cards_3: Vec<&serde_json::Value> = calls3
        .iter()
        .filter(|c| c["op"] == "batch_card_send")
        .collect();
    assert_eq!(
        sent_cards_3.len(),
        2,
        "new invoice joining the group must emit a fresh updated batch card"
    );
    let second_card = sent_cards_3[1];
    let second_md = second_card["markdown"].as_str().unwrap();
    assert!(second_md.contains(&format!("#{id_ready_1}")));
    assert!(second_md.contains(&format!("#{id_ready_2}")));
    let second_batch_id = second_card["batch_id"].as_str().unwrap().to_owned();
    let second_msg_id = second_card["message_id"].as_str().unwrap().to_owned();

    // Tick 4 with unchanged 2-job group must NOT send a 3rd card!
    let out4 = run(&live_ctx).await.unwrap();
    assert_eq!(out4.status, "ok");
    assert_eq!(read_calls().len(), calls3.len());

    // 4. Cancelling the 2nd batch card marks it cancelled AND clears inv_batch_active:* cleanly.
    {
        let mut store = live_ctx.store.lock().await;
        let cancel_res = handle_batch_card_callback(
            &live_ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "cancel_batch".into(),
                batch_id: second_batch_id.clone(),
                open_message_id: second_msg_id,
                event_id: "evt_f1_cancel_2".into(),
                callback_token: "tok_f1_cancel_2".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            cancel_res,
            BatchCardOutcome::Cancelled {
                batch_id: second_batch_id.clone(),
            }
        );
        let active_pointing_to_cancelled: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM runtime_kv WHERE k LIKE 'inv_batch_active:%' AND v = ?1",
                params![second_batch_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            active_pointing_to_cancelled, 0,
            "cancel_batch must clear inv_batch_active:<fp> pointer cleanly"
        );
    }
}

#[tokio::test]
async fn test_backfill_p1_alert_failure_is_recorded_and_retried_until_delivered() {
    let dir = TempDir::new("f6_backfill_alert_retry");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let reimb_dir = root_dir.join("待报销发票");
    fs::create_dir_all(root_dir.join("待分类")).unwrap();
    fs::create_dir_all(&reimb_dir).unwrap();

    let excel_mode_file = home.join("excel_mode");
    let dm_mode_file = home.join("dm_mode");
    let inst_seq_file = home.join("inst_seq");
    fs::write(&excel_mode_file, "fail_backfill").unwrap();
    fs::write(&dm_mode_file, "fail").unwrap();
    fs::write(&inst_seq_file, "0").unwrap();

    let mock_py = home.join("mock_excel_f6.py");
    let py_script = format!(
        r#"#!/usr/bin/env python3
import json, os, stat, sys
args = sys.argv[1:]
if len(args) != 7 or not args[0].endswith("excel_append.py"):
    sys.exit(2)
if args[1] != "--xlsx" or args[3] != "--mode" or args[5] != "--input":
    sys.exit(2)
if stat.S_IMODE(os.stat(args[6]).st_mode) != 0o600:
    sys.exit(2)
with open(args[6], "r", encoding="utf-8") as fh:
    payload = json.load(fh)
behavior = open({excel_mode_file:?}, "r", encoding="utf-8").read().strip()
if behavior == "fail_backfill" and args[4] == "backfill":
    sys.stderr.write("ledger disk full on backfill\n")
    sys.exit(1)
count = len(payload.get("updates", [])) if args[4] == "backfill" else len(payload.get("records", []))
print(json.dumps({{"ok": True, "written_rows": count, "deferred_locked": False}}))
"#,
        excel_mode_file = excel_mode_file.display().to_string(),
    );
    fs::write(&mock_py, py_script).unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    // Mock swift helper so FailedFallbackTriggered never invokes real osascript banners.
    let mock_swift = home.join("mock_swift_f6.py");
    let swift_script = r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if len(args) == 5 and args[0] == "notify" and args[1] == "--title" and args[3] == "--body":
    sys.exit(0)
sys.exit(2)
"#;
    fs::write(&mock_swift, swift_script).unwrap();
    fs::set_permissions(&mock_swift, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_lark = home.join("mock_lark_f6.py");
    let lark_script = format!(
        r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
FORM_DEF = [
    {{"id": "widget_exp_type", "name": "费用类型", "type": "radioV2", "option": [{{"value": "opt_t1", "text": "常用报销"}}]}},
    {{"id": "widget_exp_content", "name": "费用内容", "type": "radioV2", "option": [{{"value": "opt_c1", "text": "办公用品"}}]}},
    {{"id": "widget_summary", "name": "费用汇总", "type": "formula"}},
    {{"id": "widget_details", "name": "费用明细", "type": "fieldList", "children": [
        {{"id": "c_date", "name": "日期", "type": "date"}},
        {{"id": "c_pay", "name": "付款方式", "type": "radioV2", "option": [{{"value": "opt_wx", "text": "微信/支付宝"}}]}},
        {{"id": "c_amt", "name": "金额", "type": "amount"}},
        {{"id": "c_desc", "name": "内容", "type": "input"}},
        {{"id": "c_inv", "name": "开具发票", "type": "radioV2", "option": [{{"value": "opt_yes", "text": "有发票"}}]}},
    ]}},
    {{"id": "widget_attachment", "name": "附件", "type": "attachmentV2"}},
]
if args[:3] == ["approval", "approvals", "get"]:
    print(json.dumps({{"ok": True, "code": 0, "data": {{"is_external": False, "form": json.dumps(FORM_DEF)}}}}))
    sys.exit(0)
if args[:3] == ["api", "POST", "/approval/openapi/v2/file/upload"]:
    print(json.dumps({{"ok": True, "code": 0, "data": {{"code": "FC_F6_001"}}}}))
    sys.exit(0)
if args[:3] == ["approval", "instances", "create"]:
    if "--data" not in args or "--as" not in args or "--yes" not in args or "--json" not in args:
        sys.exit(2)
    seq = int(open({inst_seq_file:?}, "r", encoding="utf-8").read().strip()) + 1
    with open({inst_seq_file:?}, "w", encoding="utf-8") as sf:
        sf.write(str(seq))
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": f"INST_F6_{{seq:03d}}"}}}}))
    sys.exit(0)
if args[:2] == ["im", "+messages-send"]:
    if "--msg-type" not in args or args[args.index("--msg-type") + 1] != "text":
        sys.exit(2)
    payload = json.loads(args[args.index("--content") + 1])
    if not isinstance(payload, dict) or not isinstance(payload.get("text"), str):
        sys.exit(2)
    dm_mode = open({dm_mode_file:?}, "r", encoding="utf-8").read().strip()
    if dm_mode == "fail":
        sys.stderr.write("feishu dm gateway 503\n")
        sys.exit(1)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"message_id": "om_f6_p1_recovered"}}}}))
    sys.exit(0)
sys.stderr.write(f"unexpected lark-cli args: {{args}}\n")
sys.exit(2)
"#,
        dm_mode_file = dm_mode_file.display().to_string(),
        inst_seq_file = inst_seq_file.display().to_string(),
    );
    fs::write(&mock_lark, lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.invoice.chat_id.clear();
    cfg.channels.integrations.python_bin = mock_py.display().to_string();
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    cfg.channels.integrations.swift_helper_bin = mock_swift.display().to_string();
    let ctx = make_ctx(home, cfg.clone(), false);

    let f1 = reimb_dir.join("f6_case1.pdf");
    let f2 = reimb_dir.join("f6_case2.pdf");
    fs::write(&f1, b"%PDF-1.4\n%%f6_1").unwrap();
    fs::write(&f2, b"%PDF-1.4\n%%f6_2").unwrap();

    // --- Sub-case A: Excel backfill fails AND P1 DM send returns NotifyOutcome::Failed ---
    let job1_id = {
        let mut store = ctx.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_f6_1",
            &f1,
            "msg_f6_1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000910000001".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Demo F6 Vendor".into(),
                item_content: "测试回写告警".into(),
                amount_cents: Some(4500),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real',
                     expense_type = '常用报销',
                     expense_content = '办公用品',
                     payment_method = '微信/支付宝',
                     status = 'archived_excel',
                     excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![id],
            )
            .unwrap();
        id
    };

    {
        let mut store = ctx.store.lock().await;
        let batches = build_approval_batches(&store, &cfg).unwrap();
        assert_eq!(batches.len(), 1);
        let st = submit_approval_batch(&ctx, &mut store, &batches[0])
            .await
            .unwrap();
        assert_eq!(
            st,
            BatchSubmitStatus::Submitted {
                instance_code: "INST_F6_001".into()
            }
        );

        let err_msg: String = store
            .connection()
            .query_row(
                "SELECT error_msg FROM invoice_jobs WHERE id = ?1",
                params![job1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            err_msg.contains("ledger disk full on backfill"),
            "error_msg must preserve Excel backfill error: {err_msg}"
        );
        assert!(
            err_msg.contains("p1_alert_failed"),
            "P1 alert failure MUST be recorded in invoice_jobs.error_msg, got: {err_msg}"
        );

        let pending_kv = store
            .get_kv(&format!("inv_backfill_alert_pending:{job1_id}"))
            .unwrap()
            .expect("failed P1 backfill alert must be queued in runtime_kv for retry");
        let parsed_kv: serde_json::Value = serde_json::from_str(&pending_kv).unwrap();
        assert_eq!(parsed_kv["attempts"], 1);
        assert_eq!(parsed_kv["instance_code"], "INST_F6_001");
    }

    // Running live pipeline_invoice::run while DM is still failing surfaces observable partial status & retries alert.
    let run_out = run(&ctx).await.unwrap();
    assert_eq!(
        run_out.status, "partial",
        "run() must surface unresolved P1 backfill alert delivery failure as partial"
    );
    assert!(
        run_out.error_summary.contains("backfill_alert_pending"),
        "error_summary must report pending backfill alert: {}",
        run_out.error_summary
    );
    {
        let store = ctx.store.lock().await;
        let pending_kv = store
            .get_kv(&format!("inv_backfill_alert_pending:{job1_id}"))
            .unwrap()
            .unwrap();
        let parsed_kv: serde_json::Value = serde_json::from_str(&pending_kv).unwrap();
        assert_eq!(
            parsed_kv["attempts"], 2,
            "retry_pending_excel_writebacks must retry pending P1 alert"
        );
        let err_msg: String = store
            .connection()
            .query_row(
                "SELECT error_msg FROM invoice_jobs WHERE id = ?1",
                params![job1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(err_msg.contains("ledger disk full on backfill"));
        assert!(err_msg.contains("p1_alert_failed"));
    }

    // Recover DM while Excel is STILL broken: retry_pending_excel_writebacks delivers P1 alert & clears pending flag!
    fs::write(&dm_mode_file, "ok").unwrap();
    {
        let mut store = ctx.store.lock().await;
        let healed = retry_pending_excel_writebacks(&ctx, &mut store)
            .await
            .unwrap();
        assert_eq!(healed, 0);
        assert!(
            store
                .get_kv(&format!("inv_backfill_alert_pending:{job1_id}"))
                .unwrap()
                .is_none(),
            "pending backfill alert flag must be cleared once P1 DM is delivered"
        );
        let (notif_status, notif_msg_id): (String, String) = store
            .connection()
            .query_row(
                "SELECT status, open_message_id FROM notifications
                 WHERE dedup_key LIKE 'inv-excel-backfill-fail-INST_F6_001-%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(notif_status, "sent");
        assert_eq!(notif_msg_id, "om_f6_p1_recovered");
        let err_msg: String = store
            .connection()
            .query_row(
                "SELECT error_msg FROM invoice_jobs WHERE id = ?1",
                params![job1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(err_msg.contains("ledger disk full on backfill"));
        assert!(!err_msg.contains("p1_alert_failed"));
    }

    // Recover Excel: job heals to backfilled and clears error_msg completely.
    fs::write(&excel_mode_file, "ok").unwrap();
    {
        let mut store = ctx.store.lock().await;
        let healed = retry_pending_excel_writebacks(&ctx, &mut store)
            .await
            .unwrap();
        assert_eq!(healed, 1);
        let j = get_invoice_job(&store, job1_id).unwrap().unwrap();
        assert_eq!(j.excel_writeback_status, "backfilled");
        let err_msg: String = store
            .connection()
            .query_row(
                "SELECT error_msg FROM invoice_jobs WHERE id = ?1",
                params![job1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(err_msg, "");
    }

    // --- Sub-case B: Excel backfill fails AND dispatch_at returns Err(CoreError::ConfigInvalid) ---
    fs::write(&excel_mode_file, "fail_backfill").unwrap();
    let job2_id = {
        let mut store = ctx.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_f6_2",
            &f2,
            "msg_f6_2",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000910000002".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: cfg.channels.invoice.expected_buyer_tax_id.clone(),
                seller_name: "Demo F6 Vendor 2".into(),
                item_content: "测试配置异常告警".into(),
                amount_cents: Some(3200),
                currency: "CNY".into(),
                has_invoice: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real',
                     expense_type = '常用报销',
                     expense_content = '办公用品',
                     payment_method = '微信/支付宝',
                     status = 'archived_excel',
                     excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![id],
            )
            .unwrap();
        id
    };

    let mut bad_win_cfg = cfg.clone();
    bad_win_cfg.global.notify_window = "invalid-window-spec".into();
    let bad_win_ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(bad_win_cfg),
        store: Arc::clone(&ctx.store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: ctx.now,
        force_digest: false,
    };

    {
        let mut store = ctx.store.lock().await;
        let batches = build_approval_batches(&store, &cfg).unwrap();
        assert_eq!(batches.len(), 1);
        let st = submit_approval_batch(&bad_win_ctx, &mut store, &batches[0])
            .await
            .unwrap();
        assert_eq!(
            st,
            BatchSubmitStatus::Submitted {
                instance_code: "INST_F6_002".into()
            }
        );

        let err_msg: String = store
            .connection()
            .query_row(
                "SELECT error_msg FROM invoice_jobs WHERE id = ?1",
                params![job2_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(err_msg.contains("ledger disk full on backfill"));
        assert!(
            err_msg.contains("p1_alert_failed"),
            "dispatch_at Err(...) MUST be recorded in error_msg: {err_msg}"
        );
        assert!(
            store
                .get_kv(&format!("inv_backfill_alert_pending:{job2_id}"))
                .unwrap()
                .is_some(),
            "dispatch_at Err(...) must persist inv_backfill_alert_pending:<job_id>"
        );
    }

    // Once Excel recovers, retry_pending_excel_writebacks heals job2 AND deletes the pending alert cleanly!
    fs::write(&excel_mode_file, "ok").unwrap();
    {
        let mut store = ctx.store.lock().await;
        let healed = retry_pending_excel_writebacks(&ctx, &mut store)
            .await
            .unwrap();
        assert_eq!(healed, 1);
        assert!(
            store
                .get_kv(&format!("inv_backfill_alert_pending:{job2_id}"))
                .unwrap()
                .is_none(),
            "resolving Excel backfill must clear obsolete pending alert key"
        );
    }
}

#[tokio::test]
async fn test_codex_r2_deduplicated_batch_card_and_stale_processing_recovery() {
    let tmp = TempDir::new("b2_codex_r2_batch_recovery");
    let home = tmp.path();
    let root_dir = home.join("invoices");
    fs::create_dir_all(root_dir.join("待分类")).unwrap();
    fs::create_dir_all(root_dir.join("待报销发票")).unwrap();

    let sent_cards_log = home.join("r2_cards.jsonl");
    let mock_lark = home.join("mock_lark_r2.py");
    let lark_script = format!(
        r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if len(args) >= 2 and args[0] == "im" and args[1] == "+messages-send":
    seen = {{}}
    i = 2
    while i < len(args):
        if args[i] == "--json":
            i += 1
        elif args[i] in ("--as", "--user-id", "--msg-type", "--content", "--idempotency-key"):
            seen[args[i]] = args[i + 1]
            i += 2
        else:
            sys.exit(2)
    if seen.get("--as") != "bot" or seen.get("--user-id") != "ou_demo_001" or seen.get("--msg-type") != "interactive":
        sys.exit(2)
    card = json.loads(seen["--content"])
    if card.get("schema") != "2.0":
        sys.exit(2)
    with open({cards_log:?}, "a", encoding="utf-8") as cf:
        cf.write(json.dumps({{"dedup": seen.get("--idempotency-key")}}) + "\n")
    print(json.dumps({{"ok": True, "code": 0, "data": {{"message_id": "om_fresh_r2_card"}}}}))
else:
    sys.stderr.write(f"unexpected lark args: {{args}}\n")
    sys.exit(2)
"#,
        cards_log = sent_cards_log.display().to_string(),
    );
    fs::write(&mock_lark, lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    cfg.channels.invoice.approval_code = "APPR_R2_RECOVERY".into();
    let ctx = make_ctx(home, cfg.clone(), false);

    let pdf_path = root_dir.join("待报销发票/r2_rec_01.pdf");
    fs::write(&pdf_path, b"%PDF-1.4 r2 recovery").unwrap();

    let job_id = {
        let mut store = ctx.store.lock().await;
        let jid = insert_invoice_job_if_new(
            &mut store,
            "sha_r2_rec_01",
            &pdf_path,
            "msg_r2_1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000991000001".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                seller_name: "Vendor R2".into(),
                item_content: "测试耗材".into(),
                amount_cents: Some(5500),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real', expense_type = '常用报销', expense_content = '办公用品',
                     payment_method = '微信/支付宝', status = 'archived_excel', excel_writeback_status = 'written'
                 WHERE id = ?1",
                params![jid],
            )
            .unwrap();
        jid
    };

    // R2-F1: Simulate crash between notifications commit (status='sent', open_message_id='om_crashed_r2')
    // and runtime_kv persistence: send_batch_submit_card gets NotifyOutcome::Deduplicated and MUST restore
    // both inv_batch_card:<batch_id> and inv_batch_active:<fp> so callbacks work immediately!
    let batch = {
        let store = ctx.store.lock().await;
        let batches = build_approval_batches(&store, &cfg).unwrap();
        assert_eq!(batches.len(), 1);
        batches[0].clone()
    };
    let dedup_key = format!("inv-batch-card-{}", batch.batch_id);
    let now_rfc = ctx.now.to_rfc3339();
    {
        let mut store = ctx.store.lock().await;
        store
            .connection_mut()
            .execute(
                "INSERT INTO notifications
                 (dedup_key, channel, priority, title, body_summary, open_message_id, callback_token, callback_update_count, status, created_at, updated_at)
                 VALUES (?1, 'invoice', 'P1', 'batch', 'summary', 'om_crashed_r2', '', 0, 'sent', ?2, ?2)",
                params![dedup_key, now_rfc],
            )
            .unwrap();

        let out = send_batch_submit_card(&ctx, &mut store, &batch)
            .await
            .unwrap();
        assert_eq!(out, NotifyOutcome::Deduplicated);
        let restored_raw = store
            .get_kv(&format!("inv_batch_card:{}", batch.batch_id))
            .unwrap()
            .expect(
                "Deduplicated branch must restore inv_batch_card:<batch_id> from notifications",
            );
        let restored: serde_json::Value = serde_json::from_str(&restored_raw).unwrap();
        assert_eq!(restored["status"], "card_sent");
        assert_eq!(restored["card_message_id"], "om_crashed_r2");
    }

    // R2-F2: Simulate a batch card stuck in `processing` while job is still `archived_excel`.
    // Next `pipeline_invoice::run()` must recover it to `card_sent` (stale_recovered=true), clear
    // inv_batch_active:<fp>, and dispatch a fresh confirmation card instead of skipping forever!
    {
        let mut store = ctx.store.lock().await;
        let stuck = serde_json::json!({
            "batch": batch,
            "card_message_id": "om_crashed_r2",
            "status": "processing"
        });
        store
            .set_kv(
                &format!("inv_batch_card:{}", batch.batch_id),
                &stuck.to_string(),
            )
            .unwrap();
    }
    let run_out = run(&ctx).await.unwrap();
    assert_eq!(run_out.status, "ok", "run summary: {}", run_out.summary);
    {
        let store = ctx.store.lock().await;
        let old_raw = store
            .get_kv(&format!("inv_batch_card:{}", batch.batch_id))
            .unwrap()
            .unwrap();
        let old_val: serde_json::Value = serde_json::from_str(&old_raw).unwrap();
        assert_eq!(old_val["status"], "card_sent");
        assert_eq!(old_val["stale_recovered"], true);
        let job = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(job.status, "archived_excel");
    }
    let log_txt = fs::read_to_string(&sent_cards_log).unwrap();
    assert_eq!(
        log_txt.lines().count(),
        1,
        "stale processing recovery must allow dispatching a fresh batch submit card"
    );
}

#[tokio::test]
async fn test_etc_nested_zip_skips_redundant_ofd_companion_when_xml_parsed() {
    let tmp = TempDir::new("b2_etc_ofd_dedup");
    let home = tmp.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let xml_body = br#"<?xml version="1.0" encoding="UTF-8"?>
<EInvoice>
  <Header><EIid>26447901360800186285</EIid></Header>
  <EInvoiceData>
    <BasicInformation><IssueTime>2026-12-20</IssueTime></BasicInformation>
    <BuyerInformation><BuyerName>Acme Corp</BuyerName></BuyerInformation>
    <SellerInformation><SellerName>Highway Co</SellerName></SellerInformation>
    <TaxInclusiveTotalAmount>45.00</TaxInclusiveTotalAmount>
    <ItemInformation><ItemName>ETC Toll</ItemName></ItemInformation>
  </EInvoiceData>
</EInvoice>"#;
    let ofd_zip = build_zip_bytes(&[(
        "OFD.xml",
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><OFD><DocBody><DocInfo><DocID>abc</DocID></DocInfo></DocBody></OFD>",
    )]);
    let apply_zip = build_zip_bytes(&[
        ("26447901360800186285.xml", xml_body),
        ("26447901360800186285.ofd", &ofd_zip),
    ]);
    let detail_zip = build_zip_bytes(&[("trans.pdf", b"%PDF-1.4 etc trans attachment")]);
    let outer_zip = build_zip_bytes(&[
        ("grp_001/apply.zip", &apply_zip),
        ("grp_001/detail.zip", &detail_zip),
    ]);
    fs::write(staging.join("etc_bundle.zip"), outer_zip).unwrap();

    let cfg = base_config(home, &root_dir);
    let ctx = make_ctx(home, cfg, true);
    let out = run(&ctx).await.unwrap();
    assert_eq!(out.status, "dry_run");
    // Must ingest ONLY the primary XML invoice + trans.pdf (2 items), skipping the redundant .ofd companion!
    assert!(
        out.summary.contains("would_ingest=2") && out.summary.contains("manual_amount=0"),
        "redundant .ofd companion in ETC ZIP must be skipped without creating manual_amount unknown job: {}",
        out.summary
    );
}

#[test]
fn test_chinese_einvoice_parenthesized_xiaoxie_beats_trailing_tax_and_extracts_both_parties() {
    // Real VisionOCR layout of Chinese 数电票: vertical 购买方/销售方 labels omitted,
    // pre-tax subtotal on line before （小写）¥203.00, and tax ¥2.01 on line AFTER!
    let ocr_text = "\
电子发票（普通发票）
发票号码：26132000003161685526
开票日期：2026年09月28日
名称：Acme Corp
统一社会信用代码/纳税人识别号：91440605MA51A2B34C
项目名称
*餐饮服务*餐费
名称：Test Bistro LLC
合计
价税合计（大写）
贰佰零叁圆整
¥200.99
（小写）¥203.00
¥2.01
";
    let cands = parse_text_into_invoices(ocr_text, "image_ocr");
    assert_eq!(cands.len(), 1);
    let c = &cands[0];
    assert_eq!(c.invoice_number, "26132000003161685526");
    assert_eq!(c.invoice_date, "2026-09-28");
    assert_eq!(c.buyer_name, "Acme Corp");
    assert_eq!(c.seller_name, "Test Bistro LLC");
    assert_eq!(
        c.amount_cents,
        Some(20300),
        "must pick （小写）¥203.00 total, NOT trailing tax ¥2.01"
    );
    assert!(!c.needs_manual_amount);
}

#[tokio::test]
async fn test_garbled_tier1_pdf_text_escalates_to_tier2_vision_ocr() {
    let tmp = TempDir::new("b2_tier1_to_tier2_pdf");
    let home = tmp.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    // Minimal valid PDF with dynamically computed xref offsets whose Tier-1 text layer
    // has >=20 non-whitespace ASCII chars (invoice number + garbled placeholders) but
    // NO buyer name and NO amount.
    let stream = "BT /F1 12 Tf 10 100 Td (26132000003161685526 CID_GARBLED_FONT_LAYER) Tj ET";
    let objs = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n".to_string(),
        "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_string(),
        format!("5 0 obj\n<< /Length {} >>\nstream\n{stream}\nendstream\nendobj\n", stream.len()),
    ];
    let mut pdf_bytes = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len());
    for obj in &objs {
        offsets.push(pdf_bytes.len());
        pdf_bytes.extend_from_slice(obj.as_bytes());
    }
    let xref_offset = pdf_bytes.len();
    pdf_bytes
        .extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        pdf_bytes.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf_bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );
    let pdf_body = pdf_bytes.as_slice();
    let pdf_path = staging.join("cid_garbled_einvoice.pdf");
    fs::write(&pdf_path, pdf_body).unwrap();
    // Sanity: Tier-1 text extraction MUST return Some(...) with >=20 chars for this test to prove escalation.
    assert!(
        extract_pdf_text_tier1(pdf_body).is_some(),
        "fixture PDF must trigger Tier-1 text extraction"
    );

    let mock_helper = home.join("mock_vision_helper.py");
    fs::write(
        &mock_helper,
        r#"#!/usr/bin/env python3
import json, sys
files = []
i = 1
while i < len(sys.argv):
    if sys.argv[i] == "--file" and i + 1 < len(sys.argv):
        files.append(sys.argv[i + 1])
        i += 2
    else:
        i += 1
results = [{
    "file": f,
    "ok": True,
    "error": None,
    "pages": [{
        "page": 1,
        "confidence": 0.99,
        "text": "电子发票（普通发票）\n发票号码：26132000003161685526\n开票日期：2026年09月28日\n名称：Acme Corp\n名称：Test Bistro LLC\n¥200.99\n（小写）¥203.00\n¥2.01\n"
    }]
} for f in files]
print(json.dumps({"ok": True, "results": results}, ensure_ascii=False))
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_helper, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.integrations.swift_helper_bin = mock_helper.display().to_string();
    let ctx = make_ctx(home, cfg, true);
    let out = run(&ctx).await.unwrap();
    assert_eq!(out.status, "dry_run");
    assert!(
        out.summary.contains("would_ingest=1")
            && out.summary.contains("manual_amount=0")
            && out.summary.contains("buyer_mismatch=0"),
        "incomplete Tier-1 PDF must escalate to VisionOCR and recover exact amount & buyer: {}",
        out.summary
    );
}

#[tokio::test]
async fn test_wechat_cache_path_rejected_stops_retries_and_respects_allow_download_flip() {
    let dir = TempDir::new("wechat_cache_rej");
    let home = dir.path();
    let root_dir = home.join("invoices");
    fs::create_dir_all(root_dir.join("待分类")).unwrap();

    let seen_allow_download = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen_clone = Arc::clone(&seen_allow_download);
    let query_seq = Arc::new(AtomicU64::new(0));
    let query_seq_srv = Arc::clone(&query_seq);
    let opaque_prefix = "opaque1.".to_owned();
    let opaque_prefix_srv = opaque_prefix.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 65536];
            let Ok(n) = sock.read(&mut buf).await else {
                break;
            };
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let body_start = req.find("\r\n\r\n").map(|i| i + 4).unwrap_or(req.len());
            let parsed: serde_json::Value =
                serde_json::from_str(&req[body_start..]).unwrap_or_default();
            let id = parsed.get("id").cloned().unwrap_or(serde_json::json!(1));
            let method = parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let resp_body = match method {
                "initialize" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
                }),
                "notifications/initialized" => {
                    let _ = sock
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    continue;
                }
                "tools/call" => {
                    let tname = parsed
                        .pointer("/params/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    match tname {
                        "accounts.list" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::json!({
                                        "account_id": "acct_demo",
                                        "instance_id": "inst_1",
                                        "login_generation": "gen_1"
                                    }).to_string()
                                }]
                            }
                        }),
                        "messages.query" => {
                            let seq = query_seq_srv.fetch_add(1, Ordering::SeqCst);
                            let rotating_ref =
                                format!("{opaque_prefix_srv}nonce_{seq}_{}", "A".repeat(180));
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{
                                        "type": "text",
                                        "text": serde_json::json!({
                                            "messages": [{
                                                "message_ref": "wx_msg_rej_1",
                                                "attachments": [{
                                                    "media_ref": rotating_ref,
                                                    "name": "sample_doc.pdf",
                                                    "type": "file",
                                                    "read_tool": "messages.read_file"
                                                }]
                                            }],
                                            "has_more": false
                                        }).to_string()
                                    }]
                                }
                            })
                        }
                        "messages.read_file" => {
                            let ad = parsed
                                .pointer("/params/arguments/allow_download")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            seen_clone.lock().await.push(ad);
                            if ad {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [{
                                            "type": "text",
                                            "text": serde_json::json!({
                                                "content_base64": "aGVsbG8=",
                                                "next_offset": 5,
                                                "total_size": 5,
                                                "eof": true,
                                                "file_name": "sample_doc.pdf"
                                            }).to_string()
                                        }]
                                    }
                                })
                            } else {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "isError": true,
                                        "content": [{
                                            "type": "text",
                                            "text": serde_json::json!({
                                                "error": {
                                                    "code": "read_failed",
                                                    "reason": "cache_path_rejected",
                                                    "download_attempted": false,
                                                    "message": "cache rejected"
                                                }
                                            }).to_string()
                                        }]
                                    }
                                })
                            }
                        }
                        _ => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "unknown tool" }
                        }),
                    }
                }
                _ => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                }),
            };
            let s = resp_body.to_string();
            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess1\r\nContent-Length: {}\r\n\r\n{}",
                s.len(),
                s
            );
            let _ = sock.write_all(http_resp.as_bytes()).await;
        }
    });

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.wechat.mcp_url = format!("http://127.0.0.1:{}/mcp", addr.port());
    cfg.channels.invoice.allow_wechat_download = false;
    let ctx = make_ctx(home, cfg.clone(), false);

    // 1st run (allow_wechat_download = false): emits cache_rejected, NO warning, NO partial failure!
    let out1 = run(&ctx).await.unwrap();
    assert_eq!(
        out1.status, "ok",
        "cache_path_rejected must not trigger partial failure loop: {:?}",
        out1
    );
    assert!(
        !out1.summary.contains(&opaque_prefix),
        "summary must not leak opaque media_ref"
    );
    assert_eq!(*seen_allow_download.lock().await, vec![false]);

    // 2nd run (still false, rotating opaque1.* nonce!): must NOT call messages.read_file or notify again!
    let out2 = run(&ctx).await.unwrap();
    assert_eq!(out2.status, "ok");
    assert_eq!(*seen_allow_download.lock().await, vec![false]);
    let rej_notif_cnt: i64 = ctx
        .store
        .lock()
        .await
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE dedup_key LIKE 'inv-cache-rej-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        rej_notif_cnt, 1,
        "rotating opaque1.* media_ref must NOT produce duplicate notifications"
    );

    // Flip allow_wechat_download = true: MUST get one fresh attempt with allow_download = true!
    let mut cfg_dl = cfg;
    cfg_dl.channels.invoice.allow_wechat_download = true;
    let ctx_dl = TaskContext {
        config: Arc::new(cfg_dl),
        store: ctx.store.clone(),
        llm: ctx.llm.clone(),
        notifier: ctx.notifier.clone(),
        assistant_home: ctx.assistant_home.clone(),
        dry_run: false,
        force_digest: false,
        now: ctx.now,
    };
    let staging = root_dir.join("待分类");
    let poll_dl = {
        let mut st = ctx_dl.store.lock().await;
        poll_wechat_invoice_attachments_with_store(&ctx_dl, &staging, Some(&mut st))
            .await
            .unwrap()
    };
    assert_eq!(*seen_allow_download.lock().await, vec![false, true]);
    assert!(poll_dl.warnings.is_empty());
    assert!(poll_dl.cache_rejected.is_empty());
    assert_eq!(poll_dl.saved.len(), 1);

    handle.abort();
}

#[test]
fn parsed_invoice_candidate_accepts_null_string_fields_from_llm() {
    let raw = r#"{
        "invoice_code": null,
        "invoice_number": null,
        "invoice_date": null,
        "buyer_name": null,
        "buyer_tax_id": null,
        "seller_name": null,
        "seller_tax_id": null,
        "item_content": null,
        "amount_cents": null,
        "currency": null,
        "remarks": null
    }"#;
    let parsed: ParsedInvoiceCandidate = serde_json::from_str(raw).unwrap();
    assert_eq!(parsed.invoice_code, "");
    assert_eq!(parsed.invoice_number, "");
    assert_eq!(parsed.seller_name, "");
    assert_eq!(parsed.amount_cents, None);
    assert_eq!(parsed.currency, "");
}

#[tokio::test]
async fn test_wechat_invoice_from_now_cutoff_skips_historical_keeps_new_and_missing_ts() {
    let dir = TempDir::new("wechat_inv_from_now");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let cutoff_rfc = "2026-12-23T09:00:00.800+08:00";
    let cutoff_dt = chrono::DateTime::parse_from_rfc3339(cutoff_rfc).unwrap();
    let old_epoch_secs = cutoff_dt.timestamp() - 1;
    let same_sec_epoch_secs = cutoff_dt.timestamp();

    let read_file_refs = Arc::new(Mutex::new(Vec::<String>::new()));
    let read_file_refs_srv = Arc::clone(&read_file_refs);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 65536];
            let Ok(n) = sock.read(&mut buf).await else {
                break;
            };
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let body_start = req.find("\r\n\r\n").map(|i| i + 4).unwrap_or(req.len());
            let parsed: serde_json::Value =
                serde_json::from_str(&req[body_start..]).unwrap_or_default();
            let id = parsed.get("id").cloned().unwrap_or(serde_json::json!(1));
            let method = parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let resp_body = match method {
                "initialize" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
                }),
                "notifications/initialized" => {
                    let _ = sock
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    continue;
                }
                "tools/call" => {
                    let tname = parsed
                        .pointer("/params/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    match tname {
                        "accounts.list" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::json!({
                                        "account_id": "acct_demo",
                                        "instance_id": "inst_1",
                                        "login_generation": "gen_1"
                                    }).to_string()
                                }]
                            }
                        }),
                        "messages.query" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::json!({
                                        "messages": [
                                            {
                                                "message_ref": "wx_old_rej",
                                                "created_at": "2026-12-23T09:00:00.799+08:00",
                                                "attachments": [{
                                                    "media_ref": "ref_old_rej",
                                                    "name": "old_rej.pdf",
                                                    "type": "file",
                                                    "read_tool": "messages.read_file"
                                                }]
                                            },
                                            {
                                                "message_ref": "wx_old_epoch",
                                                "timestamp": old_epoch_secs,
                                                "attachments": [{
                                                    "media_ref": "ref_old_epoch",
                                                    "name": "old_epoch.pdf",
                                                    "type": "file",
                                                    "read_tool": "messages.read_file"
                                                }]
                                            },
                                            {
                                                "message_ref": "wx_same_sec_epoch",
                                                "timestamp": same_sec_epoch_secs,
                                                "attachments": [{
                                                    "media_ref": "ref_same_sec_epoch",
                                                    "name": "same_sec_epoch.pdf",
                                                    "type": "file",
                                                    "read_tool": "messages.read_file"
                                                }]
                                            },
                                            {
                                                "message_ref": "wx_eq_new",
                                                "created_at": "2026-12-23T01:00:00.800Z",
                                                "attachments": [{
                                                    "media_ref": "ref_eq_new",
                                                    "name": "eq_new.pdf",
                                                    "type": "file",
                                                    "read_tool": "messages.read_file"
                                                }]
                                            },
                                            {
                                                "message_ref": "wx_missing_ts",
                                                "attachments": [{
                                                    "media_ref": "ref_missing_ts",
                                                    "name": "missing_ts.pdf",
                                                    "type": "file",
                                                    "read_tool": "messages.read_file"
                                                }]
                                            },
                                            {
                                                "message_ref": "wx_bad_ts",
                                                "created_at": "not-a-timestamp",
                                                "attachments": [{
                                                    "media_ref": "ref_bad_ts",
                                                    "name": "bad_ts.pdf",
                                                    "type": "file",
                                                    "read_tool": "messages.read_file"
                                                }]
                                            }
                                        ],
                                        "has_more": false
                                    }).to_string()
                                }]
                            }
                        }),
                        "messages.read_file" => {
                            let mref = parsed
                                .pointer("/params/arguments/media_ref")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            read_file_refs_srv.lock().await.push(mref.clone());
                            if mref == "ref_old_rej" {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "isError": true,
                                        "content": [{
                                            "type": "text",
                                            "text": serde_json::json!({
                                                "error": {
                                                    "code": "read_failed",
                                                    "reason": "cache_path_rejected",
                                                    "message": "historical cache rejected"
                                                }
                                            }).to_string()
                                        }]
                                    }
                                })
                            } else {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [{
                                            "type": "text",
                                            "text": serde_json::json!({
                                                "content_base64": "aGVsbG8=",
                                                "next_offset": 5,
                                                "total_size": 5,
                                                "eof": true
                                            }).to_string()
                                        }]
                                    }
                                })
                            }
                        }
                        _ => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "unknown tool" }
                        }),
                    }
                }
                _ => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                }),
            };
            let s = resp_body.to_string();
            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess1\r\nContent-Length: {}\r\n\r\n{}",
                s.len(),
                s
            );
            let _ = sock.write_all(http_resp.as_bytes()).await;
        }
    });

    let mut cfg = base_config(home, &root_dir);
    cfg.channels.wechat.mcp_url = format!("http://127.0.0.1:{}/mcp", addr.port());
    let ctx = make_ctx(home, cfg.clone(), false);

    {
        let mut st = ctx.store.lock().await;
        st.advance_cursor_from_now("pipeline_invoice", cutoff_rfc)
            .unwrap();
    }

    let poll = {
        let mut st = ctx.store.lock().await;
        poll_wechat_invoice_attachments_with_store(&ctx, &staging, Some(&mut st))
            .await
            .unwrap()
    };

    assert!(
        poll.warnings.is_empty(),
        "unexpected warnings: {:?}",
        poll.warnings
    );
    assert!(
        poll.cache_rejected.is_empty(),
        "historical cache_path_rejected must be skipped before download: {:?}",
        poll.cache_rejected
    );

    let called = read_file_refs.lock().await.clone();
    assert_eq!(
        called,
        vec![
            "ref_same_sec_epoch",
            "ref_eq_new",
            "ref_missing_ts",
            "ref_bad_ts"
        ],
        "historical refs must have 0 read_file calls; same-second epoch, >= cutoff, and missing/unparseable ts must be fetched"
    );

    let saved_ids: Vec<&str> = poll.saved.iter().map(|(_, mid)| mid.as_str()).collect();
    assert_eq!(
        saved_ids,
        vec![
            "wx_same_sec_epoch",
            "wx_eq_new",
            "wx_missing_ts",
            "wx_bad_ts"
        ],
        "saved messages must exclude historical attachments and retain same-second epoch, >= cutoff, & missing/unparseable ts"
    );

    let seen_key = format!("inv_wechat_seen:{}", cfg.channels.invoice.chat_id);
    let seen_raw = ctx
        .store
        .lock()
        .await
        .get_kv(&seen_key)
        .unwrap()
        .unwrap_or_default();
    assert!(!seen_raw.contains("wx_old_rej"));
    assert!(!seen_raw.contains("wx_old_epoch"));

    handle.abort();
}
