#![allow(clippy::unwrap_used, clippy::expect_used)]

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
    InvoiceConfig, InvoiceWidgetsConfig, LlmConfig, VoiceConfig,
};
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::rusqlite::params;
use workbench_core::store::Store;
use workbench_tasks::pipeline_invoice::{
    self, apply_card_classification, capture_dm_receipt_description, extract_pdf_text_tier1,
    get_invoice_job, insert_invoice_job_if_new, CardCallbackPayload, ParsedInvoiceCandidate,
};
use workbench_tasks::pipeline_voice::{
    self, process_voice_input, VoiceInputItem, VoiceProcessDisposition,
};
use workbench_tasks::TaskContext;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("wb_b04_{prefix}_{}_{}", std::process::id(), id));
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

fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut cursor);
        for (name, data) in entries {
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file(*name, opts).expect("start zip entry");
            zw.write_all(data).expect("write zip entry");
        }
        zw.finish().expect("finish zip");
    }
    cursor.into_inner()
}

/// Construct a valid minimal PDF 1.4 with an uncompressed text stream so Tier-1 PDF extraction succeeds.
fn build_synthetic_text_pdf(line: &str) -> Vec<u8> {
    let escaped = line
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    let stream_body = format!("BT\n/F1 12 Tf\n72 720 Td\n({escaped}) Tj\nET\n");

    let mut buf = Vec::new();
    buf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = Vec::new();
    let objs = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_string(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n".to_string(),
        format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
            stream_body.len(),
            stream_body
        ),
        "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_string(),
    ];

    for obj in &objs {
        offsets.push(buf.len());
        buf.extend_from_slice(obj.as_bytes());
    }

    let xref_pos = buf.len();
    buf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        buf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    buf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objs.len() + 1,
            xref_pos
        )
        .as_bytes(),
    );
    buf
}

fn demo_config(root_dir: &Path, llm_url: &str, allow_local_llm: bool) -> Config {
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
            base_url: llm_url.into(),
            default_model: "gpt-4o-mini".into(),
            timeout_sec: 15,
            allow_insecure_local_test: allow_local_llm,
            ..LlmConfig::default()
        },
        tasks: Default::default(),
        channels: ChannelsConfig {
            invoice: InvoiceConfig {
                chat_id: "50000000001@chatroom".into(),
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
                max_archive_entries: 100,
                ..InvoiceConfig::default()
            },
            feishu: FeishuConfig {
                bot_app_id: "cli_demo_001".into(),
                user_open_id: "ou_demo_001".into(),
                ..Default::default()
            },
            voice: VoiceConfig {
                whisper_model_path: "$ASSISTANT_HOME/models/ggml-base.bin".into(),
                hotwords_prompt: "SK27, Acme".into(),
                segment_threshold_sec: 1800,
                short_threshold_sec: 60,
                short_threshold_chars: 150,
                sensitive_keywords: vec!["薪资保密".into()],
                excluded_topics: vec!["闲聊咖啡".into()],
                ..Default::default()
            },
            integrations: IntegrationsConfig {
                swift_helper_bin: "/nonexistent/workbench-helper".into(),
                python_bin: "/nonexistent/python3".into(),
                lark_cli_bin: "/nonexistent/lark-cli".into(),
                gh_bin: "/nonexistent/gh".into(),
                ffmpeg_bin: "/nonexistent/ffmpeg".into(),
                whisper_cli_bin: "/nonexistent/whisper-cli".into(),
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
if idem.startswith(("inv-card-", "inv-batch-card-", "voice-confirm-", "digest-", "p0-radar-", "p0-snooze-")):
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
    for tok in ("{{{{job_id}}}}", "{{{{vendor}}}}", "{{{{amount_display}}}}", "{{{{summary}}}}", "{{{{warnings}}}}", "{{{{batch_id}}}}", "{{{{voice_job_id}}}}", "{{{{recorded_date}}}}", "{{{{source_ref}}}}", "{{{{summary_markdown}}}}"):
        if tok in raw:
            sys.stderr.write(f"unresolved placeholder {{tok}}\n")
            sys.exit(2)
else:
    if msg_type != "text":
        sys.stderr.write(f"expected plain text DM for {{idem}}, got {{msg_type}}\n")
        sys.exit(2)
    if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
        sys.exit(2)
print(json.dumps({{"ok": True, "data": {{"message_id": "om_b0_dry_001"}}}}))
"#
    );
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

async fn spawn_counting_llm_server(
    body_json: String,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://127.0.0.1:{}/v1", addr.port());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let payload = serde_json::json!({
                "choices": [{ "message": { "content": body_json } }],
                "usage": { "total_tokens": 111 }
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
    (url, hits, handle)
}

#[tokio::test]
async fn dry_run_pipeline_invoice_zero_mutations_with_pdf_and_etc_zip() {
    let dir = TempDir::new("inv_dry");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    let archive_non_reimb = root_dir.join("非报销归档");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&archive_non_reimb).unwrap();

    // Seed synthetic Excel ledger to ensure it remains byte-for-byte untouched.
    let ledger_path = root_dir.join("reimbursement_ledger.xlsx");
    let ledger_orig = b"PK\x03\x04-synthetic-ledger-sentinel-bytes";
    fs::write(&ledger_path, ledger_orig).unwrap();

    // 1. Real synthetic Tier-1 text-extractable PDF
    let pdf_bytes =
        build_synthetic_text_pdf("Invoice No: 26442000000888888888 Buyer: Acme Corp Total: 199.00");
    assert!(
        extract_pdf_text_tier1(&pdf_bytes).is_some(),
        "synthetic PDF must pass Tier-1 text extraction"
    );
    let pdf_path = staging.join("synthetic_invoice.pdf");
    fs::write(&pdf_path, &pdf_bytes).unwrap();

    // 2. Real 2-layer ETC ZIP (detail.zip/trans.pdf + apply.zip/inv.xml)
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
    let detail_zip = build_zip_bytes(&[("trans.pdf", b"%PDF-1.4\n%%trip-detail")]);
    let apply_zip = build_zip_bytes(&[("inv.xml", inv_xml.as_bytes())]);
    let outer_zip_bytes = build_zip_bytes(&[
        ("uuid-etc-demo/detail.zip", &detail_zip),
        ("uuid-etc-demo/apply.zip", &apply_zip),
    ]);
    let zip_path = staging.join("etc_bundle.zip");
    fs::write(&zip_path, &outer_zip_bytes).unwrap();

    let (llm_url, llm_hits, llm_handle) =
        spawn_counting_llm_server(r#"{"invoice_number":"000"}"#.into()).await;
    let cfg = demo_config(&root_dir, &llm_url, true);
    std::env::set_var("LLM_API_KEY", "demo-test-key");
    let llm = Arc::new(LlmClient::new(&cfg, get_llm_api_key().unwrap()).unwrap());

    let store = Store::open(&home.join("assistant.db")).unwrap();
    // Also verify config.global.dry_run=true cannot be bypassed when ctx.dry_run=false!
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store)),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let outcome = pipeline_invoice::run(&ctx).await.unwrap();
    assert_eq!(outcome.status, "dry_run");
    assert_eq!(outcome.fetched_count, 2);
    assert_eq!(outcome.inserted_count, 0);
    assert_eq!(outcome.skipped_count, 0);
    assert_eq!(outcome.llm_calls, 0);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 0);
    assert!(outcome.summary.contains("[dry-run]"));
    assert!(outcome.summary.contains("would_ingest=3"));
    assert!(outcome.summary.contains("26442000000123456789"));
    assert!(outcome.summary.contains("26442000000888888888"));

    // 待分类/ files MUST be byte-for-byte intact, with zero _extracted dir and zero extra files
    assert_eq!(fs::read(&pdf_path).unwrap(), pdf_bytes);
    assert_eq!(fs::read(&zip_path).unwrap(), outer_zip_bytes);
    assert!(!staging.join("_extracted").exists());
    let staging_entries: Vec<_> = fs::read_dir(&staging)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(staging_entries.len(), 2);

    // 非报销归档/ MUST stay empty and Excel MUST be byte-for-byte untouched
    assert_eq!(fs::read_dir(&archive_non_reimb).unwrap().count(), 0);
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger_orig);

    // Zero DB mutations: invoice_jobs, cursors, notifications, llm_call_ledger all 0
    {
        let store = ctx.store.lock().await;
        for table in [
            "invoice_jobs",
            "cursors",
            "notifications",
            "llm_call_ledger",
        ] {
            let cnt: i64 = store
                .connection()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(cnt, 0, "dry-run must leave {table} untouched");
        }
    }

    // Zero leftover temp extraction dirs for our PID
    let leftover_prefix = format!("wb_inv_dry_extract_{}_", std::process::id());
    let leftovers: Vec<_> = fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&leftover_prefix)
        })
        .collect();
    assert!(leftovers.is_empty(), "temp extract dirs must drop cleanly");

    llm_handle.abort();
}

#[tokio::test]
async fn dry_run_apply_card_classification_and_dm_capture_zero_mutations() {
    let dir = TempDir::new("inv_card_dry");
    let home = dir.path();
    let root_dir = home.join("invoices");
    let staging = root_dir.join("待分类");
    let target_dir = root_dir.join("待报销发票");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    let src_pdf = staging.join("sample_receipt.pdf");
    let orig_bytes = b"%PDF-1.4\n%%sample-receipt-bytes";
    fs::write(&src_pdf, orig_bytes).unwrap();

    let cfg = demo_config(&root_dir, "https://api.example.com/v1", false);
    let store = Store::open(&home.join("assistant.db")).unwrap();
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store)),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local::now(),
        force_digest: false,
    };

    // Seed one classified_pending row directly
    let job_id = {
        let mut store = ctx.store.lock().await;
        let id = insert_invoice_job_if_new(
            &mut store,
            "sha_dry_card_01",
            &src_pdf,
            "msg_demo_1",
            "",
            &ParsedInvoiceCandidate {
                item_index: 0,
                doc_kind: "receipt_screenshot".into(),
                invoice_number: String::new(),
                buyer_name: "Acme Corp".into(),
                amount_cents: None,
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
                "UPDATE invoice_jobs SET card_message_id = 'om_dry_card_1', status = 'card_sent' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        id
    };

    // 1. Validation still fails closed in dry-run (unauthorized operator / invalid mode)
    {
        let mut store = ctx.store.lock().await;
        let bad_op = apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_attacker".into(),
                action: "classify".into(),
                job_id,
                open_message_id: "om_dry_card_1".into(),
                reimburse_mode: Some("real".into()),
                manual_amount_cents: Some(8800),
                ..Default::default()
            },
        )
        .await;
        assert!(bad_op.is_err());

        let bad_mode = apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "classify".into(),
                job_id,
                open_message_id: "om_dry_card_1".into(),
                reimburse_mode: Some("invalid_mode".into()),
                manual_amount_cents: Some(8800),
                ..Default::default()
            },
        )
        .await;
        assert!(bad_mode.is_err());

        // 2. Valid dry-run classification returns preview WITHOUT moving files, updating DB, or syncing Excel
        let preview = apply_card_classification(
            &ctx,
            &mut store,
            &CardCallbackPayload {
                operator_open_id: "ou_demo_001".into(),
                action: "classify".into(),
                job_id,
                open_message_id: "om_dry_card_1".into(),
                reimburse_mode: Some("real".into()),
                expense_type: Some("常用报销".into()),
                expense_content: Some("办公用品".into()),
                payment_method: Some("微信/支付宝".into()),
                manual_amount_cents: Some(8800),
                item_content: Some("办公键盘 13800138000".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(preview.reimburse_mode.as_deref(), Some("real"));
        assert_eq!(preview.target_folder, "待报销发票/无发票报销");
        assert_eq!(preview.status, "archived_excel");
        assert_eq!(preview.amount_cents, Some(8800));
        assert!(!preview.needs_manual_amount);
        assert!(preview.item_content.contains("[PHONE_1]"));

        // 3. Dry-run DM capture returns matched job_id WITHOUT mutating DB
        let bad_dm = capture_dm_receipt_description(
            &ctx,
            &mut store,
            "ou_demo_attacker",
            "采购测试线",
            Some("om_dry_card_1"),
        );
        assert!(bad_dm.is_err());

        let dm_preview = capture_dm_receipt_description(
            &ctx,
            &mut store,
            "ou_demo_001",
            "采购测试线",
            Some("om_dry_card_1"),
        )
        .unwrap();
        assert_eq!(dm_preview, Some(job_id));

        // Verify SQLite row is 100% UNCHANGED
        let stored = get_invoice_job(&store, job_id).unwrap().unwrap();
        assert_eq!(stored.status, "card_sent");
        assert_eq!(stored.reimburse_mode, None);
        assert_eq!(stored.target_folder, "");
        assert_eq!(stored.file_path, src_pdf.display().to_string());
        assert_eq!(stored.amount_cents, None);
        assert!(stored.needs_manual_amount);
        assert_eq!(stored.item_content, "");
    }

    // Source file stays in 待分类/ byte-for-byte intact; target folder stays empty
    assert_eq!(fs::read(&src_pdf).unwrap(), orig_bytes);
    assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 0);
}

#[tokio::test]
async fn dry_run_pipeline_voice_zero_mutations_with_audio_fixture() {
    let dir = TempDir::new("voice_dry");
    let home = dir.path();
    let inbox = home.join("voice_inbox");
    let archive_dir = inbox.join("archive");
    let voice_text_dir = home.join("voice_text");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    fs::create_dir_all(&voice_text_dir).unwrap();
    fs::create_dir_all(home.join("models")).unwrap();
    fs::write(home.join("models/ggml-base.bin"), b"dummy-model").unwrap();

    let audio_normal = inbox.join("01_meeting_demo.m4a");
    let audio_sensitive = inbox.join("02_sensitive_demo.m4a");
    let normal_bytes = b"synthetic-m4a-normal-payload";
    let sensitive_bytes = b"synthetic-m4a-sensitive-payload";
    fs::write(&audio_normal, normal_bytes).unwrap();
    fs::write(&audio_sensitive, sensitive_bytes).unwrap();

    // Strict contract-validating mock ffmpeg (exits 2 on unexpected flags)
    let mock_ffmpeg = dir.path().join("mock_ffmpeg_dry.py");
    let ffmpeg_script = r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if len(args) >= 2 and args[-2] == "-i":
    sys.stderr.write("  Duration: 00:03:00.00, start: 0.000000\n")
    sys.exit(0)
if (
    len(args) == 12
    and args[0:3] == ["-y", "-protocol_whitelist", "file"]
    and args[3] == "-i"
    and args[5:11] == ["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"]
):
    src = open(args[4], "rb").read()
    open(args[11], "wb").write(b"WAV:" + src)
    sys.exit(0)
sys.exit(2)
"#;
    fs::write(&mock_ffmpeg, ffmpeg_script).unwrap();
    fs::set_permissions(&mock_ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    // Strict contract-validating mock whisper-cli (exits 2 on unexpected flags)
    let mock_whisper = dir.path().join("mock_whisper_dry.py");
    let whisper_script = r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if (
    len(args) != 8
    or args[0] != "-m"
    or args[2] != "-f"
    or args[4:6] != ["-l", "zh"]
    or args[6] != "--prompt"
):
    sys.exit(2)
wav_data = open(args[3], "rb").read()
if b"sensitive" in wav_data:
    print("本次讨论涉及薪资保密方案，请勿外传。")
else:
    print("关于 SK27 样机评审，请联系 13800138000 确认下周三发货排期。")
"#;
    fs::write(&mock_whisper, whisper_script).unwrap();
    fs::set_permissions(&mock_whisper, fs::Permissions::from_mode(0o755)).unwrap();

    // lark-cli must NEVER be invoked in dry-run (exits 99 if called)
    let mock_lark = dir.path().join("mock_lark_forbidden.py");
    fs::write(
        &mock_lark,
        "#!/usr/bin/env python3\nimport sys\nsys.exit(99)\n",
    )
    .unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let (llm_url, llm_hits, llm_handle) = spawn_counting_llm_server("{}".into()).await;
    let mut cfg = demo_config(&home.join("invoices"), &llm_url, true);
    cfg.channels.integrations.ffmpeg_bin = mock_ffmpeg.display().to_string();
    cfg.channels.integrations.whisper_cli_bin = mock_whisper.display().to_string();
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();

    std::env::set_var("LLM_API_KEY", "demo-test-key");
    let llm = Arc::new(LlmClient::new(&cfg, get_llm_api_key().unwrap()).unwrap());
    let store = Store::open(&home.join("assistant.db")).unwrap();
    // Also verify config.global.dry_run=true cannot be bypassed when ctx.dry_run=false!
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store)),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let outcome = pipeline_voice::run(&ctx).await.unwrap();
    assert_eq!(outcome.status, "dry_run");
    assert_eq!(outcome.fetched_count, 2);
    assert_eq!(outcome.inserted_count, 0);
    assert_eq!(outcome.llm_calls, 0);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 0);
    assert!(outcome.redacted_count >= 1);
    assert!(outcome.summary.contains("[dry-run]"));
    assert!(outcome.summary.contains("quarantined=1"));
    assert!(outcome.summary.contains("fragment=1"));

    // Audio fixtures stay in voice_inbox/ byte-for-byte intact
    assert_eq!(fs::read(&audio_normal).unwrap(), normal_bytes);
    assert_eq!(fs::read(&audio_sensitive).unwrap(), sensitive_bytes);

    // archive/, voice_text/, daily/, and run/ remain completely empty / absent
    assert_eq!(fs::read_dir(&archive_dir).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&voice_text_dir).unwrap().count(), 0);
    assert!(!home.join("daily").exists());
    assert!(!home.join("run").exists());

    // Zero DB mutations: items, cursors, notifications, llm_call_ledger all 0
    {
        let store = ctx.store.lock().await;
        for table in ["items", "cursors", "notifications", "llm_call_ledger"] {
            let cnt: i64 = store
                .connection()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(cnt, 0, "dry-run must leave {table} untouched");
        }
    }

    // Zero leftover temp work dirs for our PID
    let leftover_prefix = format!("wb_voice_dry_work_{}_", std::process::id());
    let leftovers: Vec<_> = fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&leftover_prefix)
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "voice dry-run temp dirs must drop cleanly"
    );

    llm_handle.abort();
}

#[tokio::test]
async fn llm_quota_reservation_enforces_daily_cap_in_invoice_and_voice() {
    // Part A: pipeline_invoice Tier-3 LLM respects daily_call_cap = 1 across 2 blurry images
    {
        let dir = TempDir::new("quota_inv");
        let home = dir.path();
        let root_dir = home.join("invoices");
        let staging = root_dir.join("待分类");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("01_blur.png"), b"png-1").unwrap();
        fs::write(staging.join("02_blur.png"), b"png-2").unwrap();

        let mock_helper = dir.path().join("mock_helper_q.py");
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
results = []
for idx, f in enumerate(files):
    num = f"2644200000044400000{idx + 1}"
    results.append({
        "file": f,
        "pages": [{"page": 1, "text": f"发票号码: {num}\n购买方名称: Acme Corp\n金额区域模糊", "confidence": 0.4}]
    })
print(json.dumps({"ok": True, "languages": ["zh-Hans", "en-US"], "uses_language_correction": True, "results": results}))
"#;
        fs::write(&mock_helper, helper_script).unwrap();
        fs::set_permissions(&mock_helper, fs::Permissions::from_mode(0o755)).unwrap();

        let llm_body = serde_json::json!({
            "invoice_code": "",
            "invoice_number": "26442000000444000001",
            "invoice_date": "2026-12-20",
            "buyer_name": "Acme Corp",
            "seller_name": "Vendor Q",
            "item_content": "服务费",
            "amount_cents": 5000,
            "currency": "CNY"
        })
        .to_string();
        let (llm_url, llm_hits, llm_handle) = spawn_counting_llm_server(llm_body).await;

        let mut cfg = demo_config(&root_dir, &llm_url, true);
        cfg.global.dry_run = false;
        cfg.llm.daily_call_cap = 1;
        cfg.channels.integrations.swift_helper_bin = mock_helper.display().to_string();
        cfg.channels.integrations.lark_cli_bin =
            write_strict_lark_dm_mock(dir.path(), "ou_demo_001")
                .display()
                .to_string();
        std::env::set_var("LLM_API_KEY", "demo-test-key");
        let llm = Arc::new(LlmClient::new(&cfg, get_llm_api_key().unwrap()).unwrap());
        let store = Store::open(&home.join("assistant.db")).unwrap();

        let ctx = TaskContext {
            assistant_home: home.to_path_buf(),
            config: Arc::new(cfg),
            store: Arc::new(Mutex::new(store)),
            llm: Some(llm),
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: false,
            now: Local::now(),
            force_digest: false,
        };

        let outcome = pipeline_invoice::run(&ctx).await.unwrap();
        assert_eq!(outcome.inserted_count, 2);
        assert_eq!(outcome.llm_calls, 1);
        assert_eq!(outcome.est_tokens, 111);
        assert_eq!(
            llm_hits.load(Ordering::SeqCst),
            1,
            "2nd Tier-3 invoice LLM call must be blocked by reserve_llm_call daily cap"
        );
        let store = ctx.store.lock().await;
        let ledger_cnt: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM llm_call_ledger WHERE task_id = 'pipeline_invoice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ledger_cnt, 1);
        llm_handle.abort();
    }

    // Part B: pipeline_voice 6-category LLM respects daily_call_cap = 1 across 2 long recordings
    {
        let dir = TempDir::new("quota_voice");
        let home = dir.path();
        let llm_body = serde_json::json!({
            "facts": [{ "topic": "SK27", "detail": "完成首轮验证", "source_ref": "00:10" }],
            "decisions_with_quote": [],
            "todos": [],
            "procurement_changes": [],
            "customer_issues": [],
            "opinions_by_date": []
        })
        .to_string();
        let (llm_url, llm_hits, llm_handle) = spawn_counting_llm_server(llm_body).await;

        let mut cfg = demo_config(&home.join("invoices"), &llm_url, true);
        cfg.global.dry_run = false;
        cfg.llm.daily_call_cap = 1;
        cfg.channels.integrations.lark_cli_bin =
            write_strict_lark_dm_mock(dir.path(), "ou_demo_001")
                .display()
                .to_string();
        std::env::set_var("LLM_API_KEY", "demo-test-key");
        let llm = Arc::new(LlmClient::new(&cfg, get_llm_api_key().unwrap()).unwrap());
        let store = Store::open(&home.join("assistant.db")).unwrap();

        let ctx = TaskContext {
            assistant_home: home.to_path_buf(),
            config: Arc::new(cfg),
            store: Arc::new(Mutex::new(store)),
            llm: Some(llm),
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: false,
            now: Local::now(),
            force_digest: false,
        };

        let long_text = "今天我们评审了 SK27 固件测试进度并确认下一阶段交付计划，各模块责任人按节点同步风险并跟进客户反馈。".repeat(4);
        let res1 = process_voice_input(
            &ctx,
            &VoiceInputItem {
                source_key: "voice_sha256:cap1".into(),
                item_id: "cap1".into(),
                channel: "voice_inbox".into(),
                is_offline: true,
                duration_sec: 180,
                raw_transcript: long_text.clone(),
                recorded_date: "2026-12-20".into(),
                source_ref: "audio:cap1.m4a".into(),
                audio_path: None,
                sha256: Some("cap1".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(res1.disposition, VoiceProcessDisposition::LongStructured);
        assert_eq!(res1.llm_calls, 1);
        assert_eq!(res1.est_tokens, 111);

        let res2 = process_voice_input(
            &ctx,
            &VoiceInputItem {
                source_key: "voice_sha256:cap2".into(),
                item_id: "cap2".into(),
                channel: "voice_inbox".into(),
                is_offline: true,
                duration_sec: 180,
                raw_transcript: long_text,
                recorded_date: "2026-12-20".into(),
                source_ref: "audio:cap2.m4a".into(),
                audio_path: None,
                sha256: Some("cap2".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(res2.disposition, VoiceProcessDisposition::LongDegraded);
        assert_eq!(res2.llm_calls, 0);
        assert_eq!(
            llm_hits.load(Ordering::SeqCst),
            1,
            "2nd voice LLM call must be blocked by reserve_llm_call daily cap"
        );
        let store = ctx.store.lock().await;
        let ledger_cnt: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM llm_call_ledger WHERE task_id = 'pipeline_voice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ledger_cnt, 1);
        llm_handle.abort();
    }
}
