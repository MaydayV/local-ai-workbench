use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::Local;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use workbench_core::config::{
    ChannelsConfig, Config, FeishuConfig, GlobalConfig, GroupsConfig, IntegrationsConfig,
    LlmConfig, VoiceConfig,
};
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::Store;
use workbench_tasks::pipeline_voice::{
    handle_voice_card_callback, parse_ffmpeg_duration_secs, process_voice_input,
    resample_and_segment_audio, run, transcribe_wav_chunks, PendingVoiceJob, VoiceInputItem,
    VoiceProcessDisposition,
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

fn demo_voice_config(llm_url: &str, allow_local_llm: bool) -> Config {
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
            feishu: FeishuConfig {
                bot_app_id: "cli_demo_app".into(),
                user_open_id: "ou_demo_user".into(),
                ..Default::default()
            },
            voice: VoiceConfig {
                whisper_model_path: "$ASSISTANT_HOME/models/ggml-base.bin".into(),
                hotwords_prompt: "SK27, RK3576, EDLA, Acme".into(),
                segment_threshold_sec: 1800,
                short_threshold_sec: 60,
                short_threshold_chars: 150,
                sensitive_keywords: vec!["薪资保密".into(), "股权激励".into()],
                excluded_topics: vec!["闲聊咖啡".into(), "AOBIOA_DEMO".into()],
                ..Default::default()
            },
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
if idem.startswith("voice-confirm-"):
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
    for tok in ("{{{{voice_job_id}}}}", "{{{{recorded_date}}}}", "{{{{source_ref}}}}", "{{{{summary_markdown}}}}"):
        if tok in raw:
            sys.stderr.write(f"unresolved placeholder {{tok}}\n")
            sys.exit(2)
else:
    if msg_type != "text":
        sys.stderr.write(f"expected plain text DM for {{idem}}, got {{msg_type}}\n")
        sys.exit(2)
    if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
        sys.exit(2)
print(json.dumps({{"ok": True, "data": {{"message_id": "om_voice_demo_001"}}}}))
"#
    );
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

async fn spawn_mock_llm_server(body_json: String) -> (String, tokio::task::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://127.0.0.1:{}/v1", addr.port());

    let handle = tokio::spawn(async move {
        let mut calls = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            calls += 1;
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let payload = serde_json::json!({
                "choices": [{ "message": { "content": body_json } }],
                "usage": { "total_tokens": 256 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
            if calls >= 4 {
                break;
            }
        }
        calls
    });
    (url, handle)
}

#[test]
fn test_ffmpeg_duration_parser() {
    let stderr = "  Duration: 00:45:12.34, start: 0.000000, bitrate: 128 kb/s";
    assert_eq!(parse_ffmpeg_duration_secs(stderr), Some(45 * 60 + 12));
    assert_eq!(parse_ffmpeg_duration_secs("no duration here"), None);
}

#[tokio::test]
async fn test_channel_b_resample_segmentation_hotwords_redaction_and_archive() {
    let dir = TempDir::new("voice_chan_b");
    let home = dir.path();
    let inbox = home.join("voice_inbox");
    let archive_old = inbox.join("archive/2026-11");
    fs::create_dir_all(&archive_old).unwrap();
    fs::create_dir_all(home.join("models")).unwrap();
    fs::write(home.join("models/ggml-base.bin"), b"dummy-model").unwrap();

    // Put an audio file inside archive/ (MUST be ignored!) and a .tmp file (MUST be ignored!)
    fs::write(archive_old.join("already_archived.m4a"), b"old-audio").unwrap();
    fs::write(inbox.join("partial.m4a.tmp"), b"tmp-audio").unwrap();

    // Put a real inbox audio file
    let audio_file = inbox.join("meeting_long.m4a");
    fs::write(&audio_file, b"fake-m4a-payload-long").unwrap();

    let log_file = dir.path().join("invocations.log");
    let mock_ffmpeg = dir.path().join("mock_ffmpeg.py");
    let ffmpeg_script = format!(
        r#"#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
with open({log:?}, "a") as lf:
    lf.write("FFMPEG: " + " ".join(args) + "\n")
if len(args) >= 2 and args[-2] == "-i":
    # Probe duration > 1800s (00:35:00 = 2100s)
    sys.stderr.write("  Duration: 00:35:00.00, start: 0.000000\n")
    sys.exit(0)
if "-f" in args and "segment" in args:
    pat = args[-1]
    for i in range(2):
        out = pat % i
        open(out, "wb").write(b"WAVCHUNK")
    sys.exit(0)
out_wav = args[-1]
open(out_wav, "wb").write(b"WAV16KMONO")
"#,
        log = log_file.display().to_string()
    );
    fs::write(&mock_ffmpeg, ffmpeg_script).unwrap();
    fs::set_permissions(&mock_ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_whisper = dir.path().join("mock_whisper.py");
    let whisper_script = format!(
        r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
with open({log:?}, "a") as lf:
    lf.write("WHISPER: " + " ".join(args) + "\n")
if "chunk_000" in " ".join(args):
    print("关于 SK27 样机测试，供应商确认下周三发货，联系手机 13800138000。")
else:
    print("另外客户确认下周安排现场评审，请跟进并确认排期。")
"#,
        log = log_file.display().to_string()
    );
    fs::write(&mock_whisper, whisper_script).unwrap();
    fs::set_permissions(&mock_whisper, fs::Permissions::from_mode(0o755)).unwrap();

    // Also test direct resample_and_segment_audio + transcribe_wav_chunks
    let work = dir.path().join("work_direct");
    let (dur, chunks) = resample_and_segment_audio(
        mock_ffmpeg.to_str().unwrap(),
        &audio_file,
        &work,
        1800,
        None,
    )
    .await
    .unwrap();
    assert_eq!(dur, 2100);
    assert_eq!(chunks.len(), 2);
    let txt = transcribe_wav_chunks(
        mock_whisper.to_str().unwrap(),
        &home.join("models/ggml-base.bin"),
        "SK27, RK3576",
        &chunks,
    )
    .await
    .unwrap();
    assert!(txt.contains("SK27"));
    assert!(txt.contains("[段 2]"));

    let mock_lark = dir.path().join("mock_lark_empty.py");
    let lark_script = r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if "--limit" in args or "--minute-token" in args:
    sys.stderr.write(f"deprecated flag rejected: {args}\n")
    sys.exit(2)
if args == [
    "minutes",
    "+search",
    "--as",
    "user",
    "--owner-ids",
    "me",
    "--page-size",
    "20",
    "--json",
]:
    print(json.dumps({"ok": True, "data": {"items": []}}))
    sys.exit(0)
if len(args) >= 2 and args[0] == "im" and args[1] == "+messages-send":
    if "--text" in args:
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
            sys.exit(2)
    if (
        not has_json
        or seen.get("--as") != "bot"
        or seen.get("--user-id") != "ou_demo_user"
        or not seen.get("--idempotency-key", "").strip()
    ):
        sys.exit(2)
    idem = seen["--idempotency-key"].strip()
    msg_type = seen.get("--msg-type")
    payload = json.loads(seen["--content"])
    if idem.startswith("voice-confirm-"):
        if msg_type != "interactive":
            sys.exit(2)
        if not isinstance(payload, dict) or payload.get("schema") != "2.0" or not isinstance(payload.get("body"), dict):
            sys.exit(2)
        for tok in ("{{voice_job_id}}", "{{recorded_date}}", "{{source_ref}}", "{{summary_markdown}}"):
            if tok in seen["--content"]:
                sys.exit(2)
    else:
        if msg_type != "text":
            sys.exit(2)
        if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
            sys.exit(2)
    print(json.dumps({"ok": True, "data": {"message_id": "om_voice_chan_b_001"}}))
    sys.exit(0)
sys.exit(2)
"#;
    fs::write(&mock_lark, lark_script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = demo_voice_config("https://api.example.com/v1", false);
    cfg.global.dry_run = false;
    cfg.channels.integrations.ffmpeg_bin = mock_ffmpeg.display().to_string();
    cfg.channels.integrations.whisper_cli_bin = mock_whisper.display().to_string();
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();

    let store = Store::open(&home.join("assistant.db")).unwrap();
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store)),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let outcome = run(&ctx).await.unwrap();
    assert_eq!(outcome.status, "ok");
    assert_eq!(
        outcome.fetched_count, 1,
        "archive/ and .tmp must be ignored"
    );
    assert_eq!(outcome.inserted_count, 1);

    // Pre-confirmation gate: items table remains 0 until card confirmation; pending JSON is staged.
    {
        let store = ctx.store.lock().await;
        let items_count: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            items_count, 0,
            "unconfirmed voice note must not write to items"
        );
    }
    let pending_files: Vec<PathBuf> = fs::read_dir(home.join("voice_pending"))
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    assert_eq!(pending_files.len(), 1);

    // Check hotwords prompt passed to whisper-cli and 16kHz mono passed to ffmpeg
    let inv_log = fs::read_to_string(&log_file).unwrap();
    assert!(inv_log.contains("-ar 16000 -ac 1"));
    assert!(inv_log.contains("--prompt SK27, RK3576, EDLA, Acme"));

    // Check voice_text/*.txt exists and phone was redacted BEFORE disk write!
    let voice_text_files: Vec<PathBuf> = fs::read_dir(home.join("voice_text"))
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "txt"))
        .collect();
    assert_eq!(voice_text_files.len(), 1);
    let txt_content = fs::read_to_string(&voice_text_files[0]).unwrap();
    assert!(!txt_content.contains("13800138000"));
    assert!(txt_content.contains("[PHONE_1]"));

    // Check audio moved to archive/YYYY-MM/
    assert!(!audio_file.exists());
    let month_archive = inbox
        .join("archive")
        .join(ctx.now.format("%Y-%m").to_string())
        .join("meeting_long.m4a");
    assert!(month_archive.exists());

    // Re-running run() with same audio in inbox deduplicates by SHA256
    fs::write(&audio_file, b"fake-m4a-payload-long").unwrap();
    let outcome2 = run(&ctx).await.unwrap();
    assert_eq!(outcome2.fetched_count, 1);
    assert_eq!(outcome2.inserted_count, 0);
    assert_eq!(outcome2.skipped_count, 1);
}

#[tokio::test]
async fn test_sensitive_keyword_and_pii_quarantine_skips_disk_llm_and_items() {
    let dir = TempDir::new("voice_quarantine");
    let home = dir.path();

    let mock_llm_body = r#"{"facts":[{"topic":"X","detail":"Y","source_ref":"r"}]}"#.to_owned();
    let (llm_url, llm_handle) = spawn_mock_llm_server(mock_llm_body).await;
    let mut cfg = demo_voice_config(&llm_url, true);
    cfg.global.dry_run = false;
    cfg.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(dir.path(), "ou_demo_user")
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

    // Case 1: matches sensitive_keywords ("薪资保密")
    let res1 = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:q1".into(),
            item_id: "q1".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 180,
            raw_transcript: "今天讨论下年度薪资保密调整方案，涉及团队内部考核细节，请不要外传。"
                .repeat(4),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:q1.m4a".into(),
            audio_path: None,
            sha256: Some("q1".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(res1.disposition, VoiceProcessDisposition::Quarantined);
    assert_eq!(res1.voice_text_path, None);
    assert_eq!(res1.markdown_path, None);
    assert_eq!(res1.llm_calls, 0);

    // Case 2: matches PII bank account
    let res2 = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:q2".into(),
            item_id: "q2".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 180,
            raw_transcript: "银行账号: 6222021234567890123 请记录一下付款账户细节，记得核对户名。"
                .repeat(4),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:q2.m4a".into(),
            audio_path: None,
            sha256: Some("q2".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(res2.disposition, VoiceProcessDisposition::Quarantined);
    assert_eq!(res2.voice_text_path, None);
    assert_eq!(res2.markdown_path, None);
    assert_eq!(res2.llm_calls, 0);

    // Verify ZERO files written in voice_text/ and voice_pending/, ZERO items in DB, and only redacted quarantine notice logged!
    assert!(
        !home.join("voice_text").exists()
            || fs::read_dir(home.join("voice_text")).unwrap().count() == 0
    );
    assert!(
        !home.join("voice_pending").exists()
            || fs::read_dir(home.join("voice_pending")).unwrap().count() == 0
    );
    {
        let store = ctx.store.lock().await;
        let items_count: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items_count, 0);
        let notifs = store.list_notifications(10).unwrap();
        assert_eq!(notifs.len(), 2);
        assert!(!notifs[0].body_summary.contains("6222021234567890123"));
        assert!(!notifs[1].body_summary.contains("薪资保密"));
    }

    llm_handle.abort();
}

#[tokio::test]
async fn test_short_vs_long_split_six_category_llm_offline_speaker_and_excluded_topics() {
    let dir = TempDir::new("voice_split");
    let home = dir.path();

    let mock_llm_json = serde_json::json!({
        "facts": [
            { "topic": "SK27", "detail": "样机主板已完成贴片", "source_ref": "00:12" },
            { "topic": "AOBIOA_DEMO", "detail": "旧主题不应入库", "source_ref": "01:00" }
        ],
        "decisions_with_quote": [
            { "decision": "确认下周量产试产", "quote": "就定下周三开始试产", "speaker": "张三", "timestamp": "02:15" }
        ],
        "todos": [
            { "text": "联系供应商确认交期", "owner": "张三", "due": "2026-12-25", "board": "B2" },
            { "text": "顺便聊聊闲聊咖啡团建", "owner": "李四", "due": "2026-12-26", "board": "B4" }
        ],
        "procurement_changes": [
            { "material": "电池", "vendor": "Vendor X", "change_detail": "交期延后3天" }
        ],
        "customer_issues": [
            { "customer": "Acme Client", "model": "SK27", "issue": "读卡偶发超时", "next_step": "升级固件" }
        ],
        "opinions_by_date": [
            { "date": "", "view": "需要提前备货关键IC" }
        ]
    })
    .to_string();

    let (llm_url, llm_handle) = spawn_mock_llm_server(mock_llm_json).await;
    let mut cfg = demo_voice_config(&llm_url, true);
    cfg.global.dry_run = false;
    cfg.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(dir.path(), "ou_demo_user")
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

    // 1. Short recording (< 60s) -> fragment queue, ZERO LLM calls
    let short_res = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:short1".into(),
            item_id: "short1".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 25,
            raw_transcript: "提醒下周给 Acme 发样品测试报告".into(),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:short1.m4a".into(),
            audio_path: None,
            sha256: Some("short1".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        short_res.disposition,
        VoiceProcessDisposition::FragmentQueued
    );
    assert_eq!(short_res.llm_calls, 0);

    // 2. Long recording (>= 60s and > 150 chars) -> 6-category LLM extraction
    let long_text = "今天我们召开了 SK27 项目评审会，确认样机主板已完成贴片，需要跟进供应商电池交期以及客户现场读卡偶发超时的固件升级方案，就定下周三开始试产，联系供应商确认交期并提前备货关键芯片。".repeat(3);
    let long_res = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:long1".into(),
            item_id: "long1".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 240,
            raw_transcript: long_text,
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:long1.m4a".into(),
            audio_path: None,
            sha256: Some("long1".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        long_res.disposition,
        VoiceProcessDisposition::LongStructured
    );
    assert_eq!(long_res.llm_calls, 1);
    assert_eq!(long_res.est_tokens, 256);

    {
        let store = ctx.store.lock().await;
        let reserved_rows: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM llm_call_ledger WHERE task_id = 'pipeline_voice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reserved_rows, 1);
    }

    let md_text = fs::read_to_string(long_res.markdown_path.unwrap()).unwrap();
    assert!(md_text.contains("就定下周三开始试产"));
    assert!(md_text.contains("责任人待确认"));
    assert!(!md_text.contains("AOBIOA_DEMO"));
    assert!(!md_text.contains("闲聊咖啡"));
    assert!(md_text.contains("## 6. 观点 / 想法 / 复盘"));

    // Before human confirmation: ZERO items/promises in DB; pending JSON staged with status=pending_confirm!
    let pending_long_path = home.join("voice_pending/long1.json");
    assert!(pending_long_path.is_file());
    let pending_long: PendingVoiceJob =
        serde_json::from_slice(&fs::read(&pending_long_path).unwrap()).unwrap();
    assert_eq!(pending_long.status, "pending_confirm");
    assert_eq!(pending_long.card_message_id, "om_voice_demo_001");
    assert!(!pending_long.is_short);

    let pending_short_path = home.join("voice_pending/short1.json");
    assert!(pending_short_path.is_file());
    let pending_short: PendingVoiceJob =
        serde_json::from_slice(&fs::read(&pending_short_path).unwrap()).unwrap();
    assert_eq!(pending_short.status, "pending_confirm");
    assert!(pending_short.is_short);

    {
        let mut store = ctx.store.lock().await;
        let pre_items: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pre_items, 0, "items MUST stay empty until human confirms");
        let pre_promises: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM promises", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pre_promises, 0);

        // Verify confirmation card dispatched cleanly through strict mock lark-cli
        let notifs = store.list_notifications(10).unwrap();
        assert!(notifs
            .iter()
            .any(|n| n.dedup_key == "voice-confirm-long1" && n.status == "sent"));
        assert!(notifs
            .iter()
            .any(|n| n.dedup_key == "voice-confirm-short1" && n.status == "sent"));

        // Now confirm long1 via voice_commit_items callback -> items & promises populated!
        let cb_out = handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_user",
            "long1",
            "voice_commit_items",
            Some("om_voice_demo_001"),
        )
        .await
        .unwrap();
        assert_eq!(cb_out.new_status, "committed");
        assert!(cb_out.inserted_items >= 1);
        assert_eq!(cb_out.inserted_promises, 1);

        // Verify excluded topic todo was NOT inserted into items DB; offline owner defaulted to 责任人待确认
        let todo_titles: Vec<String> = store
            .connection()
            .prepare("SELECT title || ' | ' || summary FROM items WHERE kind = 'voice_todo'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(todo_titles.len(), 1);
        assert!(todo_titles[0].contains("责任人待确认"));
        assert!(!todo_titles[0].contains("闲聊咖啡"));

        let confirmed_md = home.join("daily/voice_confirmed_2026-12-20.md");
        assert!(confirmed_md.is_file());
    }

    let committed_long: PendingVoiceJob =
        serde_json::from_slice(&fs::read(&pending_long_path).unwrap()).unwrap();
    assert_eq!(committed_long.status, "committed");

    llm_handle.abort();
}

#[tokio::test]
async fn test_channel_a_minutes_dry_run_skip_and_live_mock() {
    let dir = TempDir::new("voice_chan_a");
    let home = dir.path();

    let mock_lark = dir.path().join("mock_lark_min.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
if "--limit" in args or "--minute-token" in args:
    sys.stderr.write(f"deprecated flag rejected: {args}\n")
    sys.exit(2)
if args == [
    "minutes",
    "+search",
    "--as",
    "user",
    "--owner-ids",
    "me",
    "--page-size",
    "20",
    "--json",
]:
    print(json.dumps({
        "ok": True,
        "data": {
            "items": [{
                "token": "min_demo_01",
                "display_info": "Weekly Sync",
                "meta_data": {"description": "Weekly Sync", "app_link": "https://feishu.example/minutes/min_demo_01"},
                "duration_sec": 30,
                "create_time": "2026-12-20T10:00:00+08:00"
            }]
        }
    }))
elif (
    len(args) == 13
    and args[0:6] == ["minutes", "+detail", "--as", "user", "--minute-tokens", "min_demo_01"]
    and args[6:10] == ["--transcript", "--summary", "--todo", "--output-dir"]
    and args[11:13] == ["--overwrite", "--json"]
):
    out_dir = args[10]
    resolved_out = os.path.realpath(out_dir)
    allowed_roots = [
        os.path.realpath(os.getcwd()),
        os.path.realpath("/tmp"),
        os.path.realpath(os.path.expanduser("~/files")),
    ]
    if not any(resolved_out == root or resolved_out.startswith(root + os.sep) for root in allowed_roots):
        sys.stderr.write(f"output-dir outside allowed roots (cwd, /tmp, ~/files): {out_dir}\n")
        sys.exit(2)
    os.makedirs(out_dir, exist_ok=True)
    transcript_rel = "min_demo_01_transcript.txt"
    with open(os.path.join(out_dir, transcript_rel), "w", encoding="utf-8") as f:
        f.write("确认 SK27 样机测试按计划推进。")
    print(json.dumps({
        "ok": True,
        "data": {
            "minutes": [{
                "minute_token": "min_demo_01",
                "artifacts": {"transcript_file": transcript_rel}
            }]
        }
    }))
elif len(args) >= 2 and args[0] == "im" and args[1] == "+messages-send":
    if "--text" in args:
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
            sys.exit(2)
    if (
        not has_json
        or seen.get("--as") != "bot"
        or seen.get("--user-id") != "ou_demo_user"
        or not seen.get("--idempotency-key", "").strip()
    ):
        sys.exit(2)
    idem = seen["--idempotency-key"].strip()
    msg_type = seen.get("--msg-type")
    payload = json.loads(seen["--content"])
    if idem.startswith("voice-confirm-"):
        if msg_type != "interactive":
            sys.exit(2)
        if not isinstance(payload, dict) or payload.get("schema") != "2.0" or not isinstance(payload.get("body"), dict):
            sys.exit(2)
        for tok in ("{{voice_job_id}}", "{{recorded_date}}", "{{source_ref}}", "{{summary_markdown}}"):
            if tok in seen["--content"]:
                sys.exit(2)
    else:
        if msg_type != "text":
            sys.exit(2)
        if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
            sys.exit(2)
    print(json.dumps({"ok": True, "data": {"message_id": "om_voice_min_001"}}))
else:
    sys.stderr.write(f"unexpected lark-cli args: {args}\n")
    sys.exit(2)
"#;
    fs::write(&mock_lark, script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = demo_voice_config("https://api.example.com/v1", false);
    cfg.global.dry_run = false;
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();

    // 1. --dry-run skips Channel A completely
    let store_dry = Store::open(&home.join("assistant.db")).unwrap();
    let ctx_dry = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg.clone()),
        store: Arc::new(Mutex::new(store_dry)),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local::now(),
        force_digest: false,
    };
    let out_dry = run(&ctx_dry).await.unwrap();
    assert_eq!(out_dry.fetched_count, 0);

    // 2. Non-dry-run fetches Channel A minutes and deduplicates on second run
    let store_live = Store::open(&home.join("assistant.db")).unwrap();
    let ctx_live = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store_live)),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };
    let out1 = run(&ctx_live).await.unwrap();
    assert_eq!(out1.status, "ok");
    assert_eq!(out1.fetched_count, 1);
    assert_eq!(out1.inserted_count, 1);

    let out2 = run(&ctx_live).await.unwrap();
    assert_eq!(out2.status, "ok");
    assert_eq!(out2.fetched_count, 0);
}

#[tokio::test]
async fn test_short_excluded_topic_skips_voice_text_markdown_items_and_notification() {
    let dir = TempDir::new("voice_excl_short");
    let home = dir.path();

    let mut cfg = demo_voice_config("https://api.example.com/v1", false);
    cfg.global.dry_run = false;
    cfg.channels.integrations.lark_cli_bin = write_strict_lark_dm_mock(dir.path(), "ou_demo_user")
        .display()
        .to_string();
    let store = Store::open(&home.join("assistant.db")).unwrap();
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg),
        store: Arc::new(Mutex::new(store)),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let res = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:excl1".into(),
            item_id: "excl1".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 15,
            raw_transcript: "今天下午大家去楼下闲聊咖啡休息一下".into(),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:excl1.m4a".into(),
            audio_path: None,
            sha256: Some("excl1".into()),
        },
    )
    .await
    .unwrap();

    assert_eq!(
        res.disposition,
        VoiceProcessDisposition::ExcludedTopicSkipped
    );
    assert_eq!(res.voice_text_path, None);
    assert_eq!(res.markdown_path, None);

    // Zero files written under voice_text/ or voice_pending/
    assert!(
        !home.join("voice_text").exists()
            || fs::read_dir(home.join("voice_text")).unwrap().count() == 0
    );
    assert!(
        !home.join("voice_pending").exists()
            || fs::read_dir(home.join("voice_pending")).unwrap().count() == 0
    );

    // Zero items and zero voice-frag notifications in DB
    let store = ctx.store.lock().await;
    let items_count: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(items_count, 0);
    let notifs = store.list_notifications(10).unwrap();
    assert!(
        notifs.is_empty(),
        "excluded short topic must NOT emit voice-frag notification"
    );
}
