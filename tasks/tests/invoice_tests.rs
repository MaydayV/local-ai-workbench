use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Local};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use workbench_core::config::{
    ChannelsConfig, Config, GlobalConfig, GroupsConfig, IntegrationsConfig, InvoiceConfig,
    InvoiceWidgetsConfig, LlmConfig, VoiceConfig,
};
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::rusqlite::params;
use workbench_core::store::Store;
use workbench_tasks::pipeline_invoice::{
    ack_card_callback, apply_buyer_title_gate, apply_card_classification, build_approval_batches,
    capture_dm_receipt_description, extract_archive_safe, extract_pdf_text_tier1, get_invoice_job,
    insert_invoice_job_if_new, mark_batch_pending_submit, move_collision_safe, normalize_uscc,
    parse_text_into_invoices, parse_xml_invoice, reconcile_pending_submit, run,
    submit_approval_batch, sync_excel_with_lock, target_folder_for, validate_uscc,
    BatchSubmitStatus, CardCallbackPayload, ParsedInvoiceCandidate,
};
use workbench_tasks::TaskContext;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("wb_{prefix}_{}_{}", std::process::id(), id));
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

fn demo_config(root_dir: &Path) -> Config {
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
            dry_run: true,
            ipc_socket_path: None,
            workspace_dir: String::new(),
        },
        llm: LlmConfig {
            timeout_sec: 30,
            ..LlmConfig::default()
        },
        tasks: Default::default(),
        channels: ChannelsConfig {
            invoice: InvoiceConfig {
                chat_id: "50000000003@chatroom".into(),
                root_dir: root_dir.display().to_string(),
                ledger_filename: "reimbursement_ledger.xlsx".into(),
                expected_buyer_name: "Acme Corp".into(),
                expected_buyer_tax_id: String::new(),
                approval_code: "00000000-0000-0000-0000-000000000000".into(),
                widgets: InvoiceWidgetsConfig {
                    expense_type: "widget_type".into(),
                    expense_content: "widget_content".into(),
                    summary: "widget_sum".into(),
                    details: "widget_det".into(),
                    attachment: "widget_att".into(),
                },
                max_archive_depth: 2,
                max_extract_bytes: 30 * 1024 * 1024,
                max_archive_entries: 500,
                ..InvoiceConfig::default()
            },
            feishu: workbench_core::config::FeishuConfig {
                bot_app_id: "cli_demo_app".into(),
                user_open_id: "ou_demo_user".into(),
                ..Default::default()
            },
            voice: VoiceConfig::default(),
            integrations: IntegrationsConfig {
                swift_helper_bin: "workbench-helper".into(),
                python_bin: "python3".into(),
                lark_cli_bin: "lark-cli".into(),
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

fn write_strict_lark_dm_mock(dir: &Path, expected_user: &str) -> PathBuf {
    let p = dir.join("mock_lark_dm.py");
    let script = format!(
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
    or seen.get("--user-id") != {expected_user:?}
    or not seen.get("--idempotency-key", "").strip()
):
    sys.stderr.write(f"missing/invalid required flags: {{seen}}\n")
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
    for tok in ("{{{{job_id}}}}", "{{{{vendor}}}}", "{{{{amount_display}}}}", "{{{{summary}}}}", "{{{{warnings}}}}", "{{{{batch_id}}}}"):
        if tok in raw:
            sys.stderr.write(f"unresolved placeholder {{tok}}\n")
            sys.exit(2)
else:
    if msg_type != "text":
        sys.stderr.write(f"expected plain text DM for {{idem}}, got {{msg_type}}\n")
        sys.exit(2)
    if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
        sys.exit(2)
print(json.dumps({{"ok": True, "data": {{"message_id": "om_inv_demo_001"}}}}))
"#
    );
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn live_demo_config(home: &Path, root_dir: &Path) -> Config {
    let mut cfg = demo_config(root_dir);
    cfg.global.dry_run = false;
    cfg.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(home, "ou_demo_user")
        .display()
        .to_string();
    cfg
}

fn build_zip_bytes(entries: &[(&str, &[u8], Option<u32>)]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut cursor);
        for (name, data, mode) in entries {
            let mut opts =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            if let Some(m) = mode {
                opts = opts.unix_permissions(*m);
            }
            zw.start_file(*name, opts).expect("start zip file");
            zw.write_all(data).expect("write zip data");
        }
        zw.finish().expect("finish zip");
    }
    cursor.into_inner()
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

#[test]
fn test_safe_zip_rejects_malicious_inputs() {
    let dir = TempDir::new("inv_zip_malicious");
    let dest = dir.path().join("out");

    // 1. Path traversal ../evil.pdf
    let slip_zip = dir.path().join("slip.zip");
    fs::write(&slip_zip, build_zip_bytes(&[("../evil.pdf", b"bad", None)])).unwrap();
    assert!(extract_archive_safe(&slip_zip, &dest, 2, 100, 30 * 1024 * 1024).is_err());

    // 2. Absolute path /etc/passwd
    let abs_zip = dir.path().join("abs.zip");
    fs::write(&abs_zip, build_zip_bytes(&[("/etc/passwd", b"bad", None)])).unwrap();
    assert!(extract_archive_safe(&abs_zip, &dest, 2, 100, 30 * 1024 * 1024).is_err());

    // 3. Symlink unix_mode 0o120777
    let sym_zip = dir.path().join("symlink.zip");
    {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor);
            zw.add_symlink("link.pdf", "/etc/passwd", SimpleFileOptions::default())
                .unwrap();
            zw.finish().unwrap();
        }
        fs::write(&sym_zip, cursor.into_inner()).unwrap();
    }
    assert!(extract_archive_safe(&sym_zip, &dest, 2, 100, 30 * 1024 * 1024).is_err());

    // 4. Disallowed extension (.sh)
    let bad_ext_zip = dir.path().join("bad_ext.zip");
    fs::write(
        &bad_ext_zip,
        build_zip_bytes(&[("run.sh", b"#!/bin/sh", None)]),
    )
    .unwrap();
    assert!(extract_archive_safe(&bad_ext_zip, &dest, 2, 100, 30 * 1024 * 1024).is_err());

    // 5. 3-layer nested zip (> max_archive_depth = 2)
    let layer3 = build_zip_bytes(&[("deep.xml", b"<xml/>", None)]);
    let layer2 = build_zip_bytes(&[("layer3.zip", &layer3, None)]);
    let layer1 = build_zip_bytes(&[("layer2.zip", &layer2, None)]);
    let deep_zip = dir.path().join("deep3.zip");
    fs::write(&deep_zip, layer1).unwrap();
    assert!(extract_archive_safe(&deep_zip, &dest, 2, 100, 30 * 1024 * 1024).is_err());

    // 6. Entry count > max_archive_entries
    let mut many = Vec::new();
    let names: Vec<String> = (0..12).map(|i| format!("f_{i}.xml")).collect();
    for n in &names {
        many.push((n.as_str(), b"<EInvoice/>".as_slice(), None));
    }
    let many_zip = dir.path().join("many.zip");
    fs::write(&many_zip, build_zip_bytes(&many)).unwrap();
    assert!(extract_archive_safe(&many_zip, &dest, 2, 10, 30 * 1024 * 1024).is_err());

    // 7. Streaming size bomb > max_extract_bytes
    let big_payload = vec![b'A'; 4096];
    let bomb_zip = dir.path().join("bomb.zip");
    fs::write(
        &bomb_zip,
        build_zip_bytes(&[("big.xml", &big_payload, None)]),
    )
    .unwrap();
    assert!(extract_archive_safe(&bomb_zip, &dest, 2, 100, 1024).is_err());

    // 8. Encrypted zip entry (flag bit 0 set in local & central header)
    let mut enc_bytes = build_zip_bytes(&[("secret.xml", b"<EInvoice/>", None)]);
    // Patch general purpose bit flag (bit 0 = encrypted) at local header (+6) and central dir (+8)
    assert!(enc_bytes.len() > 30);
    enc_bytes[6] |= 0x01;
    if let Some(cd_pos) = enc_bytes.windows(4).position(|w| w == b"PK\x01\x02") {
        enc_bytes[cd_pos + 8] |= 0x01;
    }
    let enc_zip = dir.path().join("encrypted.zip");
    fs::write(&enc_zip, enc_bytes).unwrap();
    assert!(extract_archive_safe(&enc_zip, &dest, 2, 100, 30 * 1024 * 1024).is_err());
}

#[tokio::test]
async fn test_etc_two_layer_zip_and_dedup() {
    let dir = TempDir::new("inv_etc");
    let root_dir = dir.path().join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let buyer_uscc = generate_valid_uscc("91310000MA1FL8XQ3");
    let seller_uscc = generate_valid_uscc("91440101MA5D01234");
    let inv_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <EInvoice>
            <Header>
                <InvoiceNumber>26442000000123456789</InvoiceNumber>
                <IssueTime>2026-12-20</IssueTime>
            </Header>
            <BuyerInformation>
                <BuyerName>Acme Corp</BuyerName>
                <BuyerIdNum>{buyer_uscc}</BuyerIdNum>
            </BuyerInformation>
            <SellerInformation>
                <SellerName>Highway Toll Co</SellerName>
                <SellerIdNum>{seller_uscc}</SellerIdNum>
            </SellerInformation>
            <BasicInformation>
                <TotalAmtn>45.50</TotalAmtn>
                <ItemName>通行费</ItemName>
            </BasicInformation>
        </EInvoice>"#
    );

    let detail_zip = build_zip_bytes(&[
        ("apply.pdf", b"%PDF-1.4\n%%fake-empty", None),
        ("trans.pdf", b"%PDF-1.4\n%%trip-detail", None),
    ]);
    let apply_zip = build_zip_bytes(&[("inv.xml", inv_xml.as_bytes(), None)]);
    let outer_zip = build_zip_bytes(&[
        ("uuid-etc-001/detail.zip", &detail_zip, None),
        ("uuid-etc-001/apply.zip", &apply_zip, None),
    ]);
    fs::write(staging.join("etc_bundle.zip"), outer_zip).unwrap();

    let cfg = live_demo_config(dir.path(), &root_dir);
    let ctx = make_ctx(dir.path(), cfg, false);
    let outcome = run(&ctx).await.expect("run invoice pipeline");
    assert!(outcome.inserted_count >= 2);

    let store = ctx.store.lock().await;
    let count_main: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM invoice_jobs WHERE doc_kind = 'xml' AND invoice_number = '26442000000123456789'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count_main, 1);

    let (trans_kind, trans_amt, trans_num, trans_group): (String, Option<i64>, String, String) = store
        .connection()
        .query_row(
            "SELECT doc_kind, amount_cents, invoice_number, etc_group_id FROM invoice_jobs WHERE doc_kind = 'etc_trans'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(trans_kind, "etc_trans");
    assert_eq!(trans_amt, None, "trans.pdf must NOT carry duplicate amount");
    assert_eq!(trans_num, "26442000000123456789");
    assert!(trans_group.contains("uuid-etc-001"));
}

#[test]
fn test_uscc_normalization_check_digit_and_tamper_rejection() {
    let valid = generate_valid_uscc("91310000MA1FL8XQ3");
    assert_eq!(validate_uscc(&valid), Some(valid.clone()));

    // Simulate OCR confusion O->0, I/l->1, Z->2, S->5
    let ocr_noisy = "9l31OOOOMA1FL8XQ3O"; // might not match check digit of above, so test explicit construction
    let base_with_0125 = generate_valid_uscc("91310000MA1250001");
    let noisy = base_with_0125
        .replacen('0', "O", 2)
        .replacen('1', "l", 1)
        .replacen('2', "z", 1)
        .replacen('5', "s", 1);
    assert_eq!(normalize_uscc(&noisy), base_with_0125);
    assert_eq!(validate_uscc(&noisy), Some(base_with_0125.clone()));
    let _ = ocr_noisy;

    // Single-character tamper rejection across all 18 positions
    let mut chars: Vec<char> = valid.chars().collect();
    for i in 0..18 {
        let orig = chars[i];
        chars[i] = if orig == '0' { '1' } else { '0' };
        let tampered: String = chars.iter().collect();
        assert_eq!(
            validate_uscc(&tampered),
            None,
            "tamper at pos {i} must be rejected: {tampered}"
        );
        chars[i] = orig;
    }
}

#[test]
fn test_red_ink_xml_buyer_gate_foreign_screenshot_and_multi_invoice() {
    // 1. Red-ink negative XML
    let red_xml = r#"<EInvoice>
        <InvoiceNumber>26442000000999999999</InvoiceNumber>
        <IssueTime>2026-12-20</IssueTime>
        <BuyerName>Other Corp</BuyerName>
        <SellerName>Vendor Ltd</SellerName>
        <TotalAmtn>-128.45</TotalAmtn>
        <ItemName>红冲退款</ItemName>
    </EInvoice>"#;
    let mut cand = parse_xml_invoice(red_xml).unwrap();
    assert_eq!(cand.amount_cents, Some(-12845));
    apply_buyer_title_gate(&mut cand, "Acme Corp");
    assert!(cand.buyer_mismatch);
    assert!(cand.needs_manual_amount);

    // 2. English / foreign-currency screenshot -> forced manual confirmation gate
    let en_ocr = "Acme Corp\nReceipt #9921\nSubtotal: USD 40.00\nTotal: $49.99";
    let en_cands = parse_text_into_invoices(en_ocr, "image_ocr");
    assert_eq!(en_cands.len(), 1);
    assert_eq!(en_cands[0].doc_kind, "receipt_screenshot");
    assert_eq!(en_cands[0].currency, "USD");
    assert!(en_cands[0].needs_manual_amount);

    // 3. Multi-invoice in single image ("一图多票")
    let multi_ocr = "发票号码: 26442000000111111111\n购买方名称: Acme Corp\n价税合计: 88.00\n\
                     发票号码: 26442000000222222222\n购买方名称: Acme Corp\n价税合计: 120.50";
    let multi = parse_text_into_invoices(multi_ocr, "image_ocr");
    assert_eq!(multi.len(), 2);
    assert_eq!(multi[0].item_index, 0);
    assert_eq!(multi[0].invoice_number, "26442000000111111111");
    assert_eq!(multi[0].amount_cents, Some(8800));
    assert_eq!(multi[1].item_index, 1);
    assert_eq!(multi[1].invoice_number, "26442000000222222222");
    assert_eq!(multi[1].amount_cents, Some(12050));

    // Verify DB accepts both (source_sha256, 0) and (source_sha256, 1)
    let dir = TempDir::new("inv_multi_db");
    let mut store = Store::open(&dir.path().join("assistant.db")).unwrap();
    let p = dir.path().join("combo.png");
    fs::write(&p, b"png").unwrap();
    let id0 = insert_invoice_job_if_new(&mut store, "sha_multi_1", &p, "msg1", "", &multi[0])
        .unwrap()
        .unwrap();
    let id1 = insert_invoice_job_if_new(&mut store, "sha_multi_1", &p, "msg1", "", &multi[1])
        .unwrap()
        .unwrap();
    assert_ne!(id0, id1);

    // Verify idx_invoice_dedup prevents duplicate invoice_number across different files
    let dup =
        insert_invoice_job_if_new(&mut store, "sha_other_file", &p, "msg2", "", &multi[0]).unwrap();
    assert_eq!(dup, None);
}

#[tokio::test]
async fn test_tier1_fallthrough_to_tier2_vision_ocr_mock() {
    let dir = TempDir::new("inv_ocr_fallthrough");
    let root_dir = dir.path().join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    // Scanned/minimal PDF (< 20 non-whitespace chars)
    let scanned_pdf = b"%PDF-1.4\n1 0 obj <<>> endobj\ntrailer <<>>\n%%EOF";
    assert!(extract_pdf_text_tier1(scanned_pdf).is_none());
    let pdf_path = staging.join("scan_01.pdf");
    fs::write(&pdf_path, scanned_pdf).unwrap();

    // Mock workbench-helper executable (strictly validates subcommand and flags)
    let helper_path = dir.path().join("mock_helper.py");
    let helper_script = r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if not args or args[0] != "vision-ocr":
    sys.exit(2)
files = []
i = 1
while i < len(args):
    if args[i] == "--dpi" and i + 1 < len(args):
        int(args[i + 1])
        i += 2
    elif args[i] == "--file" and i + 1 < len(args):
        files.append(args[i + 1])
        i += 2
    else:
        sys.exit(2)
if not files:
    sys.exit(2)
out = {
    "ok": True,
    "languages": ["zh-Hans", "en-US"],
    "uses_language_correction": True,
    "results": [
        {
            "file": f,
            "pages": [{"page": 1, "text": "发票号码: 26442000000777777777\n购买方: Acme Corp\n价税合计: 256.00", "confidence": 0.96}]
        }
        for f in files
    ]
}
print(json.dumps(out))
"#;
    fs::write(&helper_path, helper_script).unwrap();
    fs::set_permissions(&helper_path, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = live_demo_config(dir.path(), &root_dir);
    cfg.channels.integrations.swift_helper_bin = helper_path.display().to_string();
    let ctx = make_ctx(dir.path(), cfg, false);
    let outcome = run(&ctx).await.unwrap();
    assert_eq!(outcome.inserted_count, 1);

    let store = ctx.store.lock().await;
    let job = get_invoice_job(&store, 1).unwrap().unwrap();
    assert_eq!(job.doc_kind, "image_ocr");
    assert_eq!(job.invoice_number, "26442000000777777777");
    assert_eq!(job.amount_cents, Some(25600));
}

#[test]
fn test_six_folder_routing_and_collision_safe_rename() {
    assert_eq!(target_folder_for("real", true, None), "待报销发票");
    assert_eq!(
        target_folder_for("real", false, None),
        "待报销发票/无发票报销"
    );
    assert_eq!(
        target_folder_for("offset", true, Some("general")),
        "加油餐饮等抵票"
    );
    assert_eq!(
        target_folder_for("offset", true, Some("toll")),
        "高速费抵票"
    );
    assert_eq!(target_folder_for("offset", false, None), "无票截图-待抵票");
    assert_eq!(target_folder_for("ignore", true, None), "非报销归档");

    let dir = TempDir::new("inv_collision");
    let dest = dir.path().join("待报销发票");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("inv.pdf"), b"existing").unwrap();

    let src = dir.path().join("inv.pdf");
    fs::write(&src, b"new-content").unwrap();
    let moved = move_collision_safe(&src, &dest, "deadbeef12345678").unwrap();
    assert_eq!(
        moved.file_name().unwrap().to_str().unwrap(),
        "inv_deadbeef.pdf"
    );
    assert_eq!(fs::read(dest.join("inv.pdf")).unwrap(), b"existing");
    assert_eq!(fs::read(&moved).unwrap(), b"new-content");
}

#[tokio::test]
async fn test_excel_lock_deferral_and_openpyxl_roundtrip() {
    let Some(py_bin) = find_openpyxl_python() else {
        eprintln!(
            "skipping test_excel_lock_deferral_and_openpyxl_roundtrip: openpyxl python not found"
        );
        return;
    };

    let dir = TempDir::new("inv_excel");
    let root_dir = dir.path().join("invoices");
    fs::create_dir_all(&root_dir).unwrap();
    let xlsx_path = root_dir.join("reimbursement_ledger.xlsx");

    // Create styled baseline workbook (13 columns A1:M1 + 1 data row + A2 freeze pane)
    let setup_py = r#"
import sys, openpyxl
from openpyxl.styles import Font, PatternFill, Border, Side
wb = openpyxl.Workbook()
ws = wb.active
ws.title = "发票清单"
headers = ["序号", "文件夹", "文件名", "发票代码", "发票号码", "开票日期", "购买方", "购买方税号", "销售方", "销售方税号", "项目内容", "金额", "备注"]
thin = Side(style="thin", color="000000")
border = Border(left=thin, right=thin, top=thin, bottom=thin)
for idx, h in enumerate(headers, 1):
    c = ws.cell(1, idx, h)
    c.font = Font(name="Arial", size=11, bold=True)
    c.fill = PatternFill(start_color="D9E1F2", end_color="D9E1F2", fill_type="solid")
    c.border = border
    ws.column_dimensions[openpyxl.utils.get_column_letter(idx)].width = 20
row1 = [1, "待报销发票", "old.pdf", "", "26442000000000000001", "2026-12-19", "Acme Corp", "91310000MA1FL8XQ30", "Vendor A", "", "办公用品", 50.0, ""]
for idx, v in enumerate(row1, 1):
    c = ws.cell(2, idx, v)
    c.border = border
ws.freeze_panes = "A2"
wb.save(sys.argv[1])
"#;
    let status = std::process::Command::new(&py_bin)
        .args(["-c", setup_py, xlsx_path.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());

    let mut cfg = live_demo_config(dir.path(), &root_dir);
    cfg.channels.integrations.python_bin = py_bin.clone();
    let ctx = make_ctx(dir.path(), cfg.clone(), false);

    // Insert a sample invoice_job
    let dummy_file = root_dir.join("待报销发票/new.pdf");
    fs::create_dir_all(dummy_file.parent().unwrap()).unwrap();
    fs::write(&dummy_file, b"%PDF").unwrap();
    let job_id = {
        let mut store = ctx.store.lock().await;
        insert_invoice_job_if_new(
            &mut store,
            "sha_excel_1",
            &dummy_file,
            "wx_msg_9001",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_code: String::new(),
                invoice_number: "26442000000000000002".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                buyer_tax_id: "91310000MA1FL8XQ30".into(),
                seller_name: "Vendor B".into(),
                seller_tax_id: String::new(),
                item_content: "样机运费".into(),
                amount_cents: Some(12345),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                buyer_mismatch: false,
                uncertain_split: false,
                remarks: String::new(),
            },
        )
        .unwrap()
        .unwrap()
    };

    // 1. Lock deferral test (~$reimbursement_ledger.xlsx)
    let lock_file = root_dir.join("~$reimbursement_ledger.xlsx");
    fs::write(&lock_file, b"lock").unwrap();
    let orig_bytes = fs::read(&xlsx_path).unwrap();
    {
        let mut store = ctx.store.lock().await;
        let res = sync_excel_with_lock(
            &ctx,
            &mut store,
            "append",
            &[job_id],
            &serde_json::json!({ "records": [] }),
        )
        .await
        .unwrap();
        assert!(res.deferred_locked);
        assert_eq!(res.written_rows, 0);
        let job = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(job.excel_writeback_status, "deferred_locked");
    }
    assert_eq!(fs::read(&xlsx_path).unwrap(), orig_bytes);
    fs::remove_file(&lock_file).unwrap();

    // Also test .~ WPS lock file directly in python script
    let wps_lock = root_dir.join(".~reimbursement_ledger.xlsx");
    fs::write(&wps_lock, b"wps").unwrap();
    {
        let mut store = ctx.store.lock().await;
        let res = sync_excel_with_lock(
            &ctx,
            &mut store,
            "append",
            &[job_id],
            &serde_json::json!({ "records": [] }),
        )
        .await
        .unwrap();
        assert!(res.deferred_locked);
    }
    fs::remove_file(&wps_lock).unwrap();

    // 2. Append mode live roundtrip (with sibling sharing source_msg_id) + daily backup verification
    let append_payload = serde_json::json!({
        "records": [
            {
                "folder": "待报销发票",
                "filename": "new.pdf",
                "invoice_number": "26442000000000000002",
                "invoice_date": "2026-12-20",
                "buyer_name": "Acme Corp",
                "seller_name": "Vendor B",
                "item_content": "样机运费",
                "amount": 123.45,
                "doc_kind": "pdf_text",
                "reimburse_mode": "real",
                "expense_type": "项目产品",
                "payment_method": "对公支付",
                "status": "archived_excel",
                "source_msg_id": "wx_msg_9001"
            },
            {
                "folder": "待报销发票",
                "filename": "sibling.pdf",
                "invoice_number": "26442000000000000003",
                "invoice_date": "2026-12-20",
                "buyer_name": "Acme Corp",
                "seller_name": "Vendor B",
                "item_content": "同消息第二张",
                "amount": 67.89,
                "doc_kind": "pdf_text",
                "reimburse_mode": "real",
                "expense_type": "项目产品",
                "payment_method": "对公支付",
                "status": "archived_excel",
                "source_msg_id": "wx_msg_9001"
            }
        ]
    });
    {
        let mut store = ctx.store.lock().await;
        let res = sync_excel_with_lock(&ctx, &mut store, "append", &[job_id], &append_payload)
            .await
            .unwrap();
        assert!(!res.deferred_locked);
        assert_eq!(res.written_rows, 2);
    }
    let backup_file = dir.path().join("backups").join(format!(
        "reimbursement_ledger_{}.xlsx",
        ctx.now.format("%Y-%m-%d")
    ));
    assert!(backup_file.exists());

    // 3. Backfill mode roundtrip: updates ONLY invoice 26442000000000000002, NOT sibling ...0003!
    let backfill_payload = serde_json::json!({
        "updates": [{
            "source_msg_id": "wx_msg_9001",
            "invoice_number": "26442000000000000002",
            "status": "submitted",
            "approval_instance_code": "INST_DEMO_1001"
        }]
    });
    {
        let mut store = ctx.store.lock().await;
        let res = sync_excel_with_lock(&ctx, &mut store, "backfill", &[job_id], &backfill_payload)
            .await
            .unwrap();
        assert_eq!(res.written_rows, 1);
        let job = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(job.excel_writeback_status, "backfilled");
    }

    // Verify preserved freeze_panes, widths, header styles, appended rows & sibling isolation
    let verify_py = r#"
import sys, openpyxl
wb = openpyxl.load_workbook(sys.argv[1])
ws = wb["发票清单"]
assert ws.freeze_panes == "A2", f"freeze={ws.freeze_panes}"
assert ws.column_dimensions["A"].width == 20
assert ws["A1"].font.bold is True
assert ws["A1"].fill.start_color.rgb.endswith("D9E1F2")
assert ws.max_row == 4
assert ws.cell(3, 1).value == 2
assert ws.cell(3, 5).value == "26442000000000000002"
assert abs(float(ws.cell(3, 12).value) - 123.45) < 1e-6
headers = {ws.cell(1, c).value: c for c in range(1, ws.max_column + 1)}
assert ws.cell(3, headers["报销状态"]).value == "submitted"
assert ws.cell(3, headers["飞书审批单号"]).value == "INST_DEMO_1001"
assert ws.cell(4, 5).value == "26442000000000000003"
assert ws.cell(4, headers["报销状态"]).value == "archived_excel"
assert ws.cell(4, headers["飞书审批单号"]).value in (None, "")
print("OK")
"#;
    let out = std::process::Command::new(&py_bin)
        .args(["-c", verify_py, xlsx_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn test_callbacks_dm_capture_batch_separation_and_three_state_approval() {
    let dir = TempDir::new("inv_callbacks");
    let root_dir = dir.path().join("invoices");
    fs::create_dir_all(root_dir.join("待分类")).unwrap();

    let mock_py = dir.path().join("mock_excel_py.py");
    let mock_py_script = r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if len(args) != 7 or not args[0].endswith("excel_append.py"):
    sys.exit(2)
if args[1] != "--xlsx" or args[3] != "--mode" or args[5] != "--input":
    sys.exit(2)
mode = args[4]
if mode not in ("append", "backfill"):
    sys.exit(2)
with open(args[6], "r", encoding="utf-8") as fh:
    payload = json.load(fh)
if mode == "append":
    recs = payload.get("records")
    if not isinstance(recs, list):
        sys.exit(2)
    written = len(recs)
else:
    upds = payload.get("updates")
    if not isinstance(upds, list):
        sys.exit(2)
    written = len(upds)
print(json.dumps({"ok": True, "written_rows": written, "deferred_locked": False}))
"#;
    fs::write(&mock_py, mock_py_script).unwrap();
    fs::set_permissions(&mock_py, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = live_demo_config(dir.path(), &root_dir);
    cfg.channels.integrations.python_bin = mock_py.display().to_string();
    let ctx = make_ctx(dir.path(), cfg.clone(), false);
    let dry_ctx = make_ctx(dir.path(), cfg.clone(), true);

    // Seed notification row AND bound card_sent invoice_job for card callback tracking (30 min / max 2 token updates)
    let now = Local::now();
    let ack_dummy_file = root_dir.join("待分类/ack_probe.pdf");
    fs::write(&ack_dummy_file, b"%PDF-1.4\n%%ack").unwrap();
    let ack_job_id = {
        let mut store = ctx.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_ack_probe",
            &ack_dummy_file,
            "m_ack",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000444444444".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                amount_cents: Some(1200),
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
                "UPDATE invoice_jobs SET card_message_id = 'om_demo_1', status = 'card_sent' WHERE id = ?1",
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
                ) VALUES ('k1', 'invoice', 'P2', 'title', 'body', 'om_demo_1', 'tok_1', 0, ?1, 'sent', ?2, ?2)",
                params![
                    (now + ChronoDuration::minutes(30)).to_rfc3339(),
                    now.to_rfc3339()
                ],
            )
            .unwrap();
        id
    };

    // Wrong operator rejected
    {
        let mut store = ctx.store.lock().await;
        let bad = ack_card_callback(
            &mut store,
            &cfg,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_attacker".into(),
                action: "classify_real".into(),
                job_id: ack_job_id,
                callback_token: "tok_1".into(),
                open_message_id: "om_demo_1".into(),
                reimburse_mode: Some("real".into()),
                ..Default::default()
            },
            now,
        );
        assert!(bad.is_err());

        // Update 1 & 2 use token; update 3 switches to open_message_id PATCH
        let mut payload = CardCallbackPayload {
            operator_open_id: "ou_demo_user".into(),
            action: "classify_real".into(),
            job_id: ack_job_id,
            callback_token: "tok_1".into(),
            open_message_id: "om_demo_1".into(),
            reimburse_mode: Some("real".into()),
            ..Default::default()
        };
        let ack1 = ack_card_callback(&mut store, &cfg, &payload, now).unwrap();
        assert!(ack1.ack_within_3s);
        assert!(!ack1.patch_via_open_message_id);
        assert_eq!(ack1.callback_update_count, 1);

        let ack2 = ack_card_callback(&mut store, &cfg, &payload, now).unwrap();
        assert!(!ack2.patch_via_open_message_id);
        assert_eq!(ack2.callback_update_count, 2);

        let ack3 = ack_card_callback(&mut store, &cfg, &payload, now).unwrap();
        assert!(ack3.patch_via_open_message_id);

        // Expired window (> 30 min) also forces open_message_id PATCH
        payload.open_message_id = "om_demo_1".into();
        let ack_exp = ack_card_callback(
            &mut store,
            &cfg,
            &payload,
            now + ChronoDuration::minutes(35),
        )
        .unwrap();
        assert!(ack_exp.patch_via_open_message_id);
    }

    // Create 1 real job (has_invoice=0, DM capture) + 1 offset job + 1 buyer-mismatch job
    let f_real = root_dir.join("待分类/receipt.png");
    let f_offset = root_dir.join("待分类/toll.pdf");
    let f_mismatch = root_dir.join("待分类/wrong_buyer.xml");
    fs::write(&f_real, b"img").unwrap();
    fs::write(&f_offset, b"pdf").unwrap();
    fs::write(&f_mismatch, b"xml").unwrap();

    let (id_real, id_offset, id_mismatch) = {
        let mut store = ctx.store.lock().await;
        let r = insert_invoice_job_if_new(
            &mut store,
            "sha_real",
            &f_real,
            "m1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "receipt_screenshot".into(),
                invoice_date: "2026-12-20".into(),
                amount_cents: Some(5000),
                currency: "CNY".into(),
                has_invoice: false,
                needs_manual_amount: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        store
            .connection_mut()
            .execute(
                "UPDATE invoice_jobs SET card_message_id = 'om_dm_1', status = 'card_sent' WHERE id = ?1",
                params![r],
            )
            .unwrap();

        // DM capture helper
        let captured = capture_dm_receipt_description(
            &ctx,
            &mut store,
            "ou_demo_user",
            "购买办公鼠标 联系 13800138000",
            Some("om_dm_1"),
        )
        .unwrap();
        assert_eq!(captured, Some(r));
        let updated_r = get_invoice_job(&store, r).unwrap().unwrap();
        assert!(updated_r.item_content.contains("[PHONE_1]"));
        assert!(!updated_r.item_content.contains("13800138000"));

        let o = insert_invoice_job_if_new(
            &mut store,
            "sha_offset",
            &f_offset,
            "m2",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000555555555".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                item_content: "高速通行费".into(),
                amount_cents: Some(3000),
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
                "UPDATE invoice_jobs SET card_message_id = 'om_offset_1', status = 'card_sent' WHERE id = ?1",
                params![o],
            )
            .unwrap();

        let mm = insert_invoice_job_if_new(
            &mut store,
            "sha_mm",
            &f_mismatch,
            "m3",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "xml".into(),
                invoice_number: "26442000000666666666".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Unauthorized Corp".into(),
                item_content: "测试杂费".into(),
                amount_cents: Some(9900),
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
                "UPDATE invoice_jobs SET card_message_id = 'om_mm_1', status = 'card_sent' WHERE id = ?1",
                params![mm],
            )
            .unwrap();
        (r, o, mm)
    };

    // Classify real & offset via apply_card_classification; buyer-mismatch refuses to archive without confirmation!
    {
        let mut store = ctx.store.lock().await;
        apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_user".into(),
                action: "classify_real".into(),
                job_id: id_real,
                callback_token: "tok_real_1".into(),
                open_message_id: "om_dm_1".into(),
                reimburse_mode: Some("real".into()),
                expense_type: Some("常用报销".into()),
                expense_content: Some("办公用品".into()),
                payment_method: Some("微信/支付宝".into()),
                manual_amount_cents: Some(5000),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_user".into(),
                action: "classify_offset".into(),
                job_id: id_offset,
                callback_token: "tok_offset_1".into(),
                open_message_id: "om_offset_1".into(),
                reimburse_mode: Some("offset".into()),
                expense_type: Some("其他".into()),
                expense_content: Some("其他（多笔或补票）".into()),
                payment_method: Some("个人银行卡".into()),
                offset_subkind: Some("toll".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mm_res = apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_user".into(),
                action: "classify_real".into(),
                job_id: id_mismatch,
                callback_token: "tok_mm_1".into(),
                open_message_id: "om_mm_1".into(),
                reimburse_mode: Some("real".into()),
                expense_type: Some("常用报销".into()),
                expense_content: Some("办公用品".into()),
                payment_method: Some("对公支付".into()),
                ..Default::default()
            },
        )
        .await;
        assert!(
            mm_res.is_err(),
            "buyer mismatch must refuse Excel write without explicit confirmation"
        );
    }

    // Build approval batches: real & offset strictly separated; mismatch excluded!
    let batches = {
        let store = ctx.store.lock().await;
        build_approval_batches(&store, &cfg).unwrap()
    };
    assert_eq!(batches.len(), 2);
    assert!(batches
        .iter()
        .any(|b| b.reimburse_mode == "real" && b.job_ids == vec![id_real]));
    assert!(batches
        .iter()
        .any(|b| b.reimburse_mode == "offset" && b.job_ids == vec![id_offset]));

    // Dry-run submit NEVER calls lark-cli or transitions to pending_submit
    {
        let mut store = dry_ctx.store.lock().await;
        let st = submit_approval_batch(&dry_ctx, &mut store, &batches[0])
            .await
            .unwrap();
        assert_eq!(st, BatchSubmitStatus::DryRunPreview);
        let j = get_invoice_job(&store, batches[0].job_ids[0])
            .unwrap()
            .unwrap();
        assert_eq!(j.status, "archived_excel");
    }

    let real_batch = batches.iter().find(|b| b.reimburse_mode == "real").unwrap();
    let mock_lark = dir.path().join("mock_lark.py");
    let flag_file = dir.path().join("lark_mode");
    fs::write(&flag_file, "fail").unwrap();
    let mock_lark_script = format!(
        r#"#!/usr/bin/env python3
import json, sys
mode = open({flag:?}).read().strip()
args = sys.argv[1:]

FORM_DEF = [
    {{"id": "widget_type", "name": "费用类型", "type": "radioV2", "option": [
        {{"value": "opt_common", "text": "常用报销"}},
        {{"value": "opt_other", "text": "其他"}},
    ]}},
    {{"id": "widget_content", "name": "费用内容", "type": "radioV2", "option": [
        {{"value": "opt_office", "text": "办公用品"}},
        {{"value": "opt_multi", "text": "其他（多笔或补票）"}},
    ]}},
    {{"id": "widget_sum", "name": "费用汇总", "type": "formula"}},
    {{"id": "widget_det", "name": "费用明细", "type": "fieldList", "children": [
        {{"id": "c_date", "name": "日期", "type": "date"}},
        {{"id": "c_pay", "name": "付款方式", "type": "radioV2", "option": [
            {{"value": "opt_wx", "text": "微信/支付宝"}},
            {{"value": "opt_card", "text": "个人银行卡"}},
            {{"value": "opt_corp", "text": "对公支付"}},
        ]}},
        {{"id": "c_amt", "name": "金额", "type": "amount"}},
        {{"id": "c_desc", "name": "内容", "type": "input"}},
        {{"id": "c_inv", "name": "开具发票", "type": "radioV2", "option": [
            {{"value": "opt_yes", "text": "有发票"}},
            {{"value": "opt_no", "text": "无发票"}},
        ]}},
    ]}},
    {{"id": "widget_att", "name": "附件", "type": "attachmentV2"}},
]

if args[:3] == ["approval", "approvals", "get"]:
    if "--approval-code" not in args or "--as" not in args or "--json" not in args:
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"is_external": False, "form": json.dumps(FORM_DEF)}}}}))
elif args[:3] == ["api", "POST", "/approval/openapi/v2/file/upload"]:
    if "--as" not in args or "bot" not in args or "--file" not in args or "--data" not in args or "--json" not in args:
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"code": "FILE_CODE_DEMO_1"}}}}))
elif args[:3] == ["approval", "instances", "create"]:
    if "--approval-code" in args or "--form" in args:
        sys.exit(2)
    if "--data" not in args or "--as" not in args or "--yes" not in args or "--json" not in args:
        sys.exit(2)
    body = json.loads(args[args.index("--data") + 1])
    assert body.get("approval_code") and body.get("uuid") and body.get("form")
    if mode == "fail":
        sys.exit(1)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": "INST_OK_1"}}}}))
elif args[:3] == ["approval", "instances", "initiated"]:
    if "--definition-code" not in args or "--as" not in args or "--page-all" not in args or "--json" not in args:
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instances": [{{"instance_code": "INST_RECONCILED"}}]}}}}))
elif args[:3] == ["approval", "instances", "get"]:
    if "--instance-code" not in args or "--as" not in args or "--json" not in args:
        sys.exit(2)
    ic = args[args.index("--instance-code") + 1]
    if ic != "INST_RECONCILED":
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": ic, "status": "PENDING", "form": json.dumps([{{"value": [{{"value": "desc [" + {batch_id:?} + "]"}}]}}] )}}}}))
else:
    sys.stderr.write(f"unexpected lark-cli args: {{args}}\n")
    sys.exit(2)
"#,
        flag = flag_file.display().to_string(),
        batch_id = real_batch.batch_id
    );
    fs::write(&mock_lark, mock_lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut live_cfg = cfg.clone();
    live_cfg.global.dry_run = false;
    live_cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    let live_ctx = make_ctx(dir.path(), live_cfg, false);

    {
        let mut store = live_ctx.store.lock().await;
        let res = submit_approval_batch(&live_ctx, &mut store, real_batch)
            .await
            .unwrap();
        assert!(matches!(
            res,
            BatchSubmitStatus::PendingSubmitUncertain { .. }
        ));
        let j = get_invoice_job(&store, id_real).unwrap().unwrap();
        assert_eq!(j.status, "pending_submit");

        // Blind retry refused while in pending_submit
        assert!(mark_batch_pending_submit(&mut store, &real_batch.batch_id, &[id_real]).is_err());

        // Reconcile resolves pending_submit -> submitted
        let rec = reconcile_pending_submit(&live_ctx, &mut store)
            .await
            .unwrap();
        assert_eq!(rec.len(), 1);
        assert!(rec[0].resolved);
        assert_eq!(rec[0].new_status, "submitted");
        assert_eq!(rec[0].approval_instance_code, "INST_RECONCILED");
    }

    // Also test store.unlock_invoice_job on offset batch
    let offset_batch = batches
        .iter()
        .find(|b| b.reimburse_mode == "offset")
        .unwrap();
    {
        let mut store = live_ctx.store.lock().await;
        let res = submit_approval_batch(&live_ctx, &mut store, offset_batch)
            .await
            .unwrap();
        assert!(matches!(
            res,
            BatchSubmitStatus::PendingSubmitUncertain { .. }
        ));
        store
            .unlock_invoice_job(id_offset, "allow-retry", None)
            .unwrap();
        let j = get_invoice_job(&store, id_offset).unwrap().unwrap();
        assert_eq!(j.status, "archived_excel");
    }
}

#[tokio::test]
async fn test_etc_root_level_zip_links_trans_pdf() {
    let dir = TempDir::new("inv_etc_root_level");
    let root_dir = dir.path().join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let buyer_uscc = generate_valid_uscc("91310000MA1FL8XQ3");
    let seller_uscc = generate_valid_uscc("91440101MA5D01234");
    let inv_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
        <EInvoice>
            <Header>
                <InvoiceNumber>26442000000123456789</InvoiceNumber>
                <IssueTime>2026-12-20</IssueTime>
            </Header>
            <BuyerInformation>
                <BuyerName>Acme Corp</BuyerName>
                <BuyerIdNum>{buyer_uscc}</BuyerIdNum>
            </BuyerInformation>
            <SellerInformation>
                <SellerName>Highway Toll Co</SellerName>
                <SellerIdNum>{seller_uscc}</SellerIdNum>
            </SellerInformation>
            <BasicInformation>
                <TotalAmtn>45.50</TotalAmtn>
                <ItemName>通行费</ItemName>
            </BasicInformation>
        </EInvoice>"#
    );

    let detail_zip = build_zip_bytes(&[("trans.pdf", b"%PDF-1.4\n%%trip-detail", None)]);
    let outer_zip = build_zip_bytes(&[
        ("inv.xml", inv_xml.as_bytes(), None),
        ("detail.zip", &detail_zip, None),
    ]);
    fs::write(staging.join("etc_root.zip"), outer_zip).unwrap();

    let cfg = live_demo_config(dir.path(), &root_dir);
    let ctx = make_ctx(dir.path(), cfg, false);
    let outcome = run(&ctx).await.expect("run invoice pipeline");
    assert_eq!(outcome.inserted_count, 2);

    let store = ctx.store.lock().await;
    let (trans_num, trans_amt): (String, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT invoice_number, amount_cents FROM invoice_jobs WHERE doc_kind = 'etc_trans'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(trans_amt, None);
    assert_eq!(
        trans_num, "26442000000123456789",
        "root-level inv.xml and detail.zip/trans.pdf must share the same etc_group_id"
    );
}

#[tokio::test]
async fn test_ocr_batch_partial_failure_does_not_drop_valid_invoices() {
    let dir = TempDir::new("inv_ocr_partial_fail");
    let root_dir = dir.path().join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();

    let valid_png = staging.join("01_valid.png");
    let corrupt_ofd = staging.join("02_corrupt.ofd");
    fs::write(&valid_png, b"fake-valid-png-bytes").unwrap();
    fs::write(&corrupt_ofd, b"ofd-container-not-image").unwrap();

    // Mirrors real workbench-helper VisionOCR.swift contract: fails batch with exit 2 if any
    // non-image/corrupt file is in --file list, succeeds when invoked on valid PNG alone.
    let mock_helper = dir.path().join("mock_helper.py");
    let helper_script = r#"#!/usr/bin/env python3
import json, sys
files = []
args = sys.argv[1:]
i = 0
while i < len(args):
    if args[i] == "--file" and i + 1 < len(args):
        files.append(args[i + 1])
        i += 2
    else:
        i += 1
if any(f.endswith(".ofd") or "corrupt" in f for f in files):
    print(json.dumps({"ok": False, "error": "Unable to decode image", "results": []}))
    sys.exit(2)
results = [{
    "file": f,
    "pages": [{
        "page": 1,
        "text": "发票号码: 26442000000888777666\n购买方名称: Acme Corp\n价税合计: 88.50",
        "confidence": 0.95,
    }]
} for f in files]
print(json.dumps({"ok": True, "languages": ["zh-Hans", "en-US"], "uses_language_correction": True, "results": results}))
"#;
    fs::write(&mock_helper, helper_script).unwrap();
    fs::set_permissions(&mock_helper, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = live_demo_config(dir.path(), &root_dir);
    cfg.channels.integrations.swift_helper_bin = mock_helper.display().to_string();
    let ctx = make_ctx(dir.path(), cfg, false);
    let _outcome = run(&ctx).await.expect("run invoice pipeline");

    let store = ctx.store.lock().await;
    let (doc_kind, inv_num, amt): (String, String, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT doc_kind, invoice_number, amount_cents FROM invoice_jobs WHERE file_path LIKE '%01_valid.png'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(doc_kind, "image_ocr");
    assert_eq!(inv_num, "26442000000888777666");
    assert_eq!(amt, Some(8850));
}

#[tokio::test]
async fn test_batch_id_uniqueness_prevents_false_reconciliation() {
    let dir = TempDir::new("inv_batch_unique");
    let root_dir = dir.path().join("invoices");
    let folder_real = root_dir.join("待报销发票");
    fs::create_dir_all(&folder_real).unwrap();

    let f1 = folder_real.join("r1.pdf");
    let f2 = folder_real.join("r2.pdf");
    fs::write(&f1, b"%PDF-1.4\n1").unwrap();
    fs::write(&f2, b"%PDF-1.4\n2").unwrap();

    let mut cfg = demo_config(&root_dir);
    cfg.global.dry_run = false;
    let ctx = make_ctx(dir.path(), cfg.clone(), false);

    let (id1, id2) = {
        let mut store = ctx.store.lock().await;
        let j1 = insert_invoice_job_if_new(
            &mut store,
            "sha_u1",
            &f1,
            "mu1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000100000001".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                item_content: "测试采购1".into(),
                amount_cents: Some(1000),
                currency: "CNY".into(),
                has_invoice: true,
                needs_manual_amount: false,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let j2 = insert_invoice_job_if_new(
            &mut store,
            "sha_u2",
            &f2,
            "mu2",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "pdf_text".into(),
                invoice_number: "26442000000100000002".into(),
                invoice_date: "2026-12-20".into(),
                buyer_name: "Acme Corp".into(),
                item_content: "测试采购2".into(),
                amount_cents: Some(2000),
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
                 SET reimburse_mode = 'real',
                     expense_type = '常用报销',
                     expense_content = '办公用品',
                     payment_method = '对公支付',
                     status = 'archived_excel'
                 WHERE id = ?1",
                params![j1],
            )
            .unwrap();
        (j1, j2)
    };

    // Run 1 batch
    let batch1 = {
        let store = ctx.store.lock().await;
        build_approval_batches(&store, &cfg).unwrap()
    };
    assert_eq!(batch1.len(), 1);
    let batch1_id = batch1[0].batch_id.clone();

    // Mark Run 1 submitted with INST_RUN1
    {
        let store = ctx.store.lock().await;
        store
            .connection()
            .execute(
                "UPDATE invoice_jobs SET status = 'submitted', batch_id = ?1, approval_instance_code = 'INST_RUN1' WHERE id = ?2",
                params![batch1_id, id1],
            )
            .unwrap();
        // Now Run 2 job becomes archived_excel
        store
            .connection()
            .execute(
                "UPDATE invoice_jobs
                 SET reimburse_mode = 'real',
                     expense_type = '常用报销',
                     expense_content = '办公用品',
                     payment_method = '对公支付',
                     status = 'archived_excel'
                 WHERE id = ?1",
                params![id2],
            )
            .unwrap();
    }

    // Run 2 batch MUST have a distinct batch_id
    let batch2 = {
        let store = ctx.store.lock().await;
        build_approval_batches(&store, &cfg).unwrap()
    };
    assert_eq!(batch2.len(), 1);
    assert_ne!(batch2[0].batch_id, batch1_id);

    // Strict mock lark-cli fails on create, and instances initiated/get returns ONLY Run 1's INST_RUN1
    let mock_lark = dir.path().join("mock_lark_unique.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
FORM_DEF = [
    {{"id": "widget_type", "name": "费用类型", "type": "radioV2", "option": [{{"value": "opt_common", "text": "常用报销"}}]}},
    {{"id": "widget_content", "name": "费用内容", "type": "radioV2", "option": [{{"value": "opt_office", "text": "办公用品"}}]}},
    {{"id": "widget_sum", "name": "费用汇总", "type": "formula"}},
    {{"id": "widget_det", "name": "费用明细", "type": "fieldList", "children": [
        {{"id": "c_date", "name": "日期", "type": "date"}},
        {{"id": "c_pay", "name": "付款方式", "type": "radioV2", "option": [{{"value": "opt_corp", "text": "对公支付"}}]}},
        {{"id": "c_amt", "name": "金额", "type": "amount"}},
        {{"id": "c_desc", "name": "内容", "type": "input"}},
        {{"id": "c_inv", "name": "开具发票", "type": "radioV2", "option": [{{"value": "opt_yes", "text": "有发票"}}]}},
    ]}},
    {{"id": "widget_att", "name": "附件", "type": "attachmentV2"}},
]
if args[:3] == ["approval", "approvals", "get"]:
    print(json.dumps({{"ok": True, "code": 0, "data": {{"is_external": False, "form": json.dumps(FORM_DEF)}}}}))
elif args[:3] == ["api", "POST", "/approval/openapi/v2/file/upload"]:
    print(json.dumps({{"ok": True, "code": 0, "data": {{"code": "FILE_CODE_U2"}}}}))
elif args[:3] == ["approval", "instances", "create"]:
    if "--data" not in args or "--as" not in args or "--yes" not in args or "--json" not in args:
        sys.exit(2)
    sys.exit(1)
elif args[:3] == ["approval", "instances", "initiated"]:
    if "--definition-code" not in args or "--as" not in args or "--page-all" not in args or "--json" not in args:
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instances": [{{"instance_code": "INST_RUN1"}}]}}}}))
elif args[:3] == ["approval", "instances", "get"]:
    if "--instance-code" not in args or "--as" not in args or "--json" not in args:
        sys.exit(2)
    print(json.dumps({{"ok": True, "code": 0, "data": {{"instance_code": "INST_RUN1", "status": "PENDING", "batch_id": {b1:?}, "form": "[]"}}}}))
else:
    sys.stderr.write(f"unexpected lark-cli args: {{args}}\n")
    sys.exit(2)
"#,
        b1 = batch1_id
    );
    fs::write(&mock_lark, script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut live_cfg = cfg.clone();
    live_cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();
    let live_ctx = make_ctx(dir.path(), live_cfg, false);

    {
        let mut store = live_ctx.store.lock().await;
        let res = submit_approval_batch(&live_ctx, &mut store, &batch2[0])
            .await
            .unwrap();
        assert!(matches!(
            res,
            BatchSubmitStatus::PendingSubmitUncertain { .. }
        ));

        let rec = reconcile_pending_submit(&live_ctx, &mut store)
            .await
            .unwrap();
        assert_eq!(rec.len(), 1);
        assert!(
            !rec[0].resolved,
            "Run 2 must NOT falsely reconcile against Run 1's batch_id"
        );
        assert_eq!(rec[0].new_status, "pending_submit");
        assert_eq!(rec[0].approval_instance_code, "");
    }
}

#[tokio::test]
async fn test_tier2_incomplete_falls_through_to_tier3_llm() {
    let dir = TempDir::new("inv_tier3_llm");
    let root_dir = dir.path().join("invoices");
    let staging = root_dir.join("待分类");
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join("blurry_invoice.png"), b"png-bytes").unwrap();

    // Tier 2 OCR returns non-empty text, but amount is illegible / missing
    let mock_helper = dir.path().join("mock_helper_t3.py");
    let helper_script = r#"#!/usr/bin/env python3
import json, sys
files = [sys.argv[i + 1] for i, a in enumerate(sys.argv) if a == "--file" and i + 1 < len(sys.argv)]
print(json.dumps({
    "ok": True,
    "languages": ["zh-Hans", "en-US"],
    "uses_language_correction": True,
    "results": [{
        "file": f,
        "pages": [{"page": 1, "text": "发票号码: 26442000000333444555\n购买方名称: Acme Corp\n金额区域模糊", "confidence": 0.45}]
    } for f in files]
}))
"#;
    fs::write(&mock_helper, helper_script).unwrap();
    fs::set_permissions(&mock_helper, fs::Permissions::from_mode(0o755)).unwrap();

    // Local mock LLM recovers structured fields including amount_cents=4200
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let llm_url = format!("http://127.0.0.1:{}/v1", addr.port());
    let llm_handle = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let body = serde_json::json!({
                "invoice_code": "",
                "invoice_number": "26442000000333444555",
                "invoice_date": "2026-12-20",
                "buyer_name": "Acme Corp",
                "seller_name": "Cloud Vendor",
                "item_content": "云服务费",
                "amount_cents": 4200,
                "currency": "CNY"
            })
            .to_string();
            let payload = serde_json::json!({
                "choices": [{ "message": { "content": body } }],
                "usage": { "total_tokens": 100 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let mut cfg = live_demo_config(dir.path(), &root_dir);
    cfg.llm.base_url = llm_url;
    cfg.llm.allow_insecure_local_test = true;
    cfg.channels.integrations.swift_helper_bin = mock_helper.display().to_string();
    std::env::set_var("LLM_API_KEY", "demo-test-key");
    let llm = Arc::new(LlmClient::new(&cfg, get_llm_api_key().unwrap()).unwrap());

    let store = Store::open(&dir.path().join("assistant.db")).unwrap();
    let ctx = TaskContext {
        assistant_home: dir.path().to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store)),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let outcome = run(&ctx).await.unwrap();
    assert_eq!(outcome.inserted_count, 1);
    assert_eq!(outcome.llm_calls, 1);
    assert_eq!(outcome.est_tokens, 100);

    let store = ctx.store.lock().await;
    let reserved_rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM llm_call_ledger WHERE task_id = 'pipeline_invoice'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reserved_rows, 1);
    let job = get_invoice_job(&store, 1).unwrap().unwrap();
    assert_eq!(job.invoice_number, "26442000000333444555");
    assert_eq!(job.amount_cents, Some(4200));
    assert_eq!(job.seller_name, "Cloud Vendor");
    assert!(
        job.needs_manual_amount,
        "LLM fallback still requires confirmation card"
    );
    llm_handle.abort();
}
