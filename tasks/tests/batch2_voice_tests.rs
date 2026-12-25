#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::rusqlite::params;
use workbench_core::store::Store;
use workbench_tasks::pipeline_voice::{
    bind_deferred_voice_card_message_id, handle_voice_card_callback, is_sensitive_voice_content,
    process_voice_input, run, should_route_short_fragment, strip_excluded_topic_text,
    PendingVoiceItem, PendingVoiceJob, PendingVoicePromise, VoiceInputItem,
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
        let p = std::env::temp_dir().join(format!("wb_b2v_{prefix}_{}_{}", std::process::id(), id));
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

fn demo_config(llm_url: &str, allow_local_llm: bool) -> Config {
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
            base_url: llm_url.into(),
            default_model: "gpt-4o-mini".into(),
            timeout_sec: 15,
            allow_insecure_local_test: allow_local_llm,
            ..LlmConfig::default()
        },
        tasks: Default::default(),
        channels: ChannelsConfig {
            feishu: FeishuConfig {
                bot_app_id: "cli_demo_001".into(),
                user_open_id: "ou_demo_001".into(),
                ..Default::default()
            },
            voice: VoiceConfig {
                whisper_model_path: "$ASSISTANT_HOME/models/ggml-base.bin".into(),
                hotwords_prompt: "SK27, RK3576, EDLA, Acme".into(),
                segment_threshold_sec: 1800,
                short_threshold_sec: 60,
                short_threshold_chars: 150,
                sensitive_keywords: vec![],
                excluded_topics: vec!["aobioa".into(), "澳比".into()],
                ..Default::default()
            },
            integrations: IntegrationsConfig {
                swift_helper_bin: "/nonexistent/workbench-helper".into(),
                python_bin: "python3".into(),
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

fn write_strict_lark_dm_mock(dir: &Path, expected_user: &str, msg_id: &str) -> PathBuf {
    let p = dir.join("mock_lark_dm.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if "--limit" in args or "--minute-token" in args or "--text" in args:
    sys.stderr.write(f"rejected deprecated flag: {{args}}\n")
    sys.exit(2)
if len(args) < 2 or args[0] != "im" or args[1] != "+messages-send":
    sys.stderr.write(f"unexpected lark-cli subcommand: {{args}}\n")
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
    sys.stderr.write(f"invalid required flags: {{seen}}\n")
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
print(json.dumps({{"ok": True, "data": {{"message_id": {msg_id:?}}}}}))
"#
    );
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

async fn spawn_mock_llm_server(
    body_json: String,
    fail_first_n: usize,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://127.0.0.1:{}/v1", addr.port());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let n = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let mut buf = [0u8; 16384];
            let _ = sock.read(&mut buf).await;
            if n <= fail_first_n {
                let err_body = r#"{"error":"transient upstream 500"}"#;
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else {
                let payload = serde_json::json!({
                    "choices": [{ "message": { "content": body_json } }],
                    "usage": { "total_tokens": 320 }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
            let _ = sock.shutdown().await;
        }
    });
    (url, hits, handle)
}

#[tokio::test]
async fn test_channel_a_disk_transcript_and_zero_duration_routes_to_six_category_llm() {
    // Direct unit checks for should_route_short_fragment
    let text_150 = "测".repeat(150);
    let text_151 = "测".repeat(151);
    assert!(should_route_short_fragment(0, &text_150, 60, 150));
    assert!(
        !should_route_short_fragment(0, &text_151, 60, 150),
        "duration_sec == 0 with >150 chars MUST route to 6-category LLM, NOT short fragment"
    );
    assert!(should_route_short_fragment(30, &text_151, 60, 150));
    assert!(!should_route_short_fragment(120, &text_151, 60, 150));
    assert!(should_route_short_fragment(120, &text_150, 60, 150));

    let dir = TempDir::new("chan_a_disk");
    let home = dir.path();
    let out_dir_record = dir.path().join("recorded_output_dir.txt");

    let long_meeting_transcript = "本次 SK27 硬件量产评审会由研发、采购与客户支持共同参加。首先确认样机主板已完成贴片与老化测试，核心温升指标符合规格书要求。其次与 Acme Corp 确认下周三开始小批量试产，供应商电池交期延后三天需要提前锁定备选电芯，客户反馈读卡偶发超时需要在下周五前完成新固件回归验证并交付现场升级包。".repeat(2);
    assert!(long_meeting_transcript.chars().count() > 150);

    let mock_lark = dir.path().join("mock_lark_strict_minutes.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
if "--limit" in args or "--minute-token" in args or "--text" in args:
    sys.stderr.write(f"fabricated/deprecated flag rejected: {{args}}\n")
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
    print(json.dumps({{
        "ok": True,
        "data": {{
            "items": [{{
                "token": "min_long_001",
                "display_info": "SK27 Mass Production Review",
                "meta_data": {{
                    "description": "SK27 Review",
                    "app_link": "https://feishu.example/minutes/min_long_001"
                }},
                "create_time": "2026-12-20T14:30:00+08:00"
            }}]
        }}
    }}))
    sys.exit(0)

if (
    len(args) == 13
    and args[0:6] == ["minutes", "+detail", "--as", "user", "--minute-tokens", "min_long_001"]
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
        sys.stderr.write(f"output-dir outside allowed roots (cwd, /tmp, ~/files): {{out_dir}}\n")
        sys.exit(2)
    os.makedirs(out_dir, exist_ok=True)
    with open({out_dir_rec:?}, "w", encoding="utf-8") as rec:
        rec.write(resolved_out)
    transcript_rel = "min_long_001_transcript.txt"
    with open(os.path.join(out_dir, transcript_rel), "w", encoding="utf-8") as tf:
        tf.write({transcript:?})
    print(json.dumps({{
        "ok": True,
        "data": {{
            "minutes": [{{
                "minute_token": "min_long_001",
                "artifacts": {{
                    "transcript_file": transcript_rel
                }},
                "summary": "short fallback summary"
            }}]
        }}
    }}))
    sys.exit(0)

if len(args) >= 2 and args[0] == "im" and args[1] == "+messages-send":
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
    if (
        not has_json
        or seen.get("--as") != "bot"
        or seen.get("--user-id") != "ou_demo_001"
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
        for tok in ("{{{{voice_job_id}}}}", "{{{{recorded_date}}}}", "{{{{source_ref}}}}", "{{{{summary_markdown}}}}"):
            if tok in seen["--content"]:
                sys.exit(2)
    else:
        if msg_type != "text":
            sys.exit(2)
        if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
            sys.exit(2)
    print(json.dumps({{"ok": True, "data": {{"message_id": "om_b2_voice_001"}}}}))
    sys.exit(0)

sys.stderr.write(f"unexpected lark-cli invocation: {{args}}\n")
sys.exit(2)
"#,
        out_dir_rec = out_dir_record.display().to_string(),
        transcript = long_meeting_transcript,
    );
    fs::write(&mock_lark, script).unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    // Verify strict mock enforces real lark-cli --output-dir allowlist (rejects /var/folders outside cwd with exit 2).
    let bad_out_dir = run_command(ProcRequest {
        program: mock_lark.to_str().unwrap(),
        args: &[
            "minutes",
            "+detail",
            "--as",
            "user",
            "--minute-tokens",
            "min_long_001",
            "--transcript",
            "--summary",
            "--todo",
            "--output-dir",
            "/var/folders/zz/forbidden_tmpdir",
            "--overwrite",
            "--json",
        ],
        cwd: Some(Path::new("/tmp")),
        extra_env: &[],
        timeout: std::time::Duration::from_secs(5),
        max_output_bytes: 64 * 1024,
    })
    .await
    .unwrap();
    assert_eq!(
        bad_out_dir.exit_code, 2,
        "strict lark-cli mock must reject /var/folders/... outside cwd with exit 2"
    );

    let mock_llm_body = serde_json::json!({
        "facts": [{ "topic": "SK27", "detail": "样机主板已完成贴片与老化测试", "source_ref": "00:05" }],
        "decisions_with_quote": [{ "decision": "下周三启动小批量试产", "quote": "下周三开始小批量试产", "speaker": "Alice", "timestamp": "00:20" }],
        "todos": [{ "text": "完成新固件回归验证并交付升级包", "owner": "Bob", "due": "2026-12-25", "board": "B1" }],
        "procurement_changes": [{ "material": "电池", "vendor": "Vendor Demo", "change_detail": "交期延后三天" }],
        "customer_issues": [{ "customer": "Acme Corp", "model": "SK27", "issue": "读卡偶发超时", "next_step": "下周五前交付新固件" }],
        "opinions_by_date": [{ "date": "2026-12-20", "view": "需要提前锁定备选电芯" }]
    })
    .to_string();

    let (llm_url, llm_hits, llm_handle) = spawn_mock_llm_server(mock_llm_body, 0).await;
    let mut cfg = demo_config(&llm_url, true);
    cfg.channels.integrations.lark_cli_bin = mock_lark.display().to_string();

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

    let outcome = run(&ctx).await.unwrap();
    assert_eq!(outcome.status, "ok");
    assert_eq!(outcome.fetched_count, 1);
    assert_eq!(outcome.inserted_count, 1);
    assert_eq!(
        outcome.llm_calls, 1,
        "duration_sec==0 with >150 chars MUST invoke 6-category LLM"
    );
    assert_eq!(llm_hits.load(Ordering::SeqCst), 1);

    // RAII temp dir passed to --output-dir MUST be cleaned up on drop!
    let used_out_dir = fs::read_to_string(&out_dir_record).unwrap();
    assert!(
        !Path::new(used_out_dir.trim()).exists(),
        "RAII temp output-dir must be removed after reading transcript"
    );

    // Pending confirmation job staged with 0o600 and is_short == false; store.items stays 0!
    let pending_path = home.join("voice_pending/min_long_001.json");
    assert!(pending_path.is_file());
    let mode = fs::metadata(&pending_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "pending voice job file must be 0o600");
    let staged: PendingVoiceJob =
        serde_json::from_slice(&fs::read(&pending_path).unwrap()).unwrap();
    assert!(!staged.is_short);
    assert_eq!(staged.status, "pending_confirm");
    assert_eq!(staged.card_message_id, "om_b2_voice_001");
    assert_eq!(staged.extracted_items.len(), 3);
    assert_eq!(staged.extracted_promises.len(), 1);

    {
        let store = ctx.store.lock().await;
        let items_cnt: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items_cnt, 0);
    }

    llm_handle.abort();
}

#[tokio::test]
async fn test_channel_a_path_escape_fails_closed_and_outage_is_visible() {
    let dir = TempDir::new("chan_a_sec");
    let home = dir.path();

    let outside_secret = dir.path().join("outside_secret.txt");
    fs::write(&outside_secret, "TOP_SECRET_OUTSIDE_TOKEN_NEVER_READ").unwrap();

    // Part A: mock minutes +detail returns symlink pointing outside --output-dir -> MUST fail closed!
    let mock_escape = dir.path().join("mock_lark_escape.py");
    let escape_script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
if args == [
    "minutes", "+search", "--as", "user", "--owner-ids", "me", "--page-size", "20", "--json"
]:
    print(json.dumps({{"ok": True, "data": {{"minutes": [{{"token": "min_escape_01", "display_info": "Trap"}}]}} }}))
    sys.exit(0)
if len(args) == 13 and args[0:2] == ["minutes", "+detail"] and args[9] == "--output-dir":
    out_dir = args[10]
    resolved_out = os.path.realpath(out_dir)
    allowed_roots = [
        os.path.realpath(os.getcwd()),
        os.path.realpath("/tmp"),
        os.path.realpath(os.path.expanduser("~/files")),
    ]
    if not any(resolved_out == root or resolved_out.startswith(root + os.sep) for root in allowed_roots):
        sys.stderr.write(f"output-dir outside allowed roots: {{out_dir}}\n")
        sys.exit(2)
    link_rel = "evil_link.txt"
    os.symlink({secret:?}, os.path.join(out_dir, link_rel))
    print(json.dumps({{
        "ok": True,
        "data": {{
            "minutes": [{{
                "minute_token": "min_escape_01",
                "artifacts": {{"transcript_file": link_rel}},
                "summary": "should not fall back on path escape"
            }}]
        }}
    }}))
    sys.exit(0)
sys.exit(2)
"#,
        secret = outside_secret.display().to_string()
    );
    fs::write(&mock_escape, escape_script).unwrap();
    fs::set_permissions(&mock_escape, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = demo_config("https://api.example.com/v1", false);
    cfg.channels.integrations.lark_cli_bin = mock_escape.display().to_string();
    let store = Store::open(&home.join("assistant.db")).unwrap();
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg.clone()),
        store: Arc::new(Mutex::new(store)),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let out_escape = run(&ctx).await.unwrap();
    assert_eq!(out_escape.status, "partial");
    assert_eq!(out_escape.inserted_count, 0);
    assert!(out_escape.error_summary.contains("escapes output-dir"));
    assert!(
        !home.join("voice_pending/min_escape_01.json").exists(),
        "path escape must never produce pending job"
    );
    {
        let store = ctx.store.lock().await;
        let cur = store.get_cursor("voice_channel_a").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 1);
    }

    // Part B: minutes +search returns exit 1 with phone PII -> error visible & redacted, cursor incremented!
    let mock_down = dir.path().join("mock_lark_down.py");
    fs::write(
        &mock_down,
        "#!/usr/bin/env python3\nimport sys\nsys.stderr.write('auth expired for 13800138000\\n')\nsys.exit(1)\n",
    )
    .unwrap();
    fs::set_permissions(&mock_down, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg_down = cfg.clone();
    cfg_down.channels.integrations.lark_cli_bin = mock_down.display().to_string();
    let ctx_down = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg_down),
        store: Arc::clone(&ctx.store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };
    let out_down = run(&ctx_down).await.unwrap();
    assert_eq!(out_down.status, "partial");
    assert!(!out_down.error_summary.contains("13800138000"));
    assert!(out_down.error_summary.contains("[PHONE_1]"));
    {
        let store = ctx.store.lock().await;
        let cur = store.get_cursor("voice_channel_a").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 2);
    }

    // Part C: Channel A recovers cleanly -> cursor resets to ok / consecutive_fails == 0!
    let mock_ok = dir.path().join("mock_lark_ok.py");
    fs::write(
        &mock_ok,
        r#"#!/usr/bin/env python3
import json, sys
if sys.argv[1:] == ["minutes", "+search", "--as", "user", "--owner-ids", "me", "--page-size", "20", "--json"]:
    print(json.dumps({"ok": True, "data": {"items": []}}))
    sys.exit(0)
sys.exit(2)
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_ok, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg_ok = cfg;
    cfg_ok.channels.integrations.lark_cli_bin = mock_ok.display().to_string();
    let ctx_ok = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg_ok),
        store: Arc::clone(&ctx.store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };
    let out_ok = run(&ctx_ok).await.unwrap();
    assert_eq!(out_ok.status, "ok");
    {
        let store = ctx.store.lock().await;
        let cur = store.get_cursor("voice_channel_a").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "ok");
        assert_eq!(cur.consecutive_fails, 0);
        assert!(cur.last_err.is_empty());
    }
}

#[tokio::test]
async fn test_per_file_error_isolation_in_voice_inbox() {
    let dir = TempDir::new("per_file_iso");
    let home = dir.path();
    let inbox = home.join("voice_inbox");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(home.join("models")).unwrap();
    fs::write(home.join("models/ggml-base.bin"), b"dummy-model").unwrap();

    // 1st file (sorted first!) is corrupt; 2nd file is valid!
    let corrupt_audio = inbox.join("01_corrupt.m4a");
    let valid_audio = inbox.join("02_valid.m4a");
    fs::write(&corrupt_audio, b"CORRUPT_HEADER_BYTES").unwrap();
    fs::write(&valid_audio, b"VALID_M4A_BYTES").unwrap();

    let mock_ffmpeg = dir.path().join("mock_ffmpeg_iso.py");
    fs::write(
        &mock_ffmpeg,
        r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if len(args) >= 2 and args[-2] == "-i":
    if "01_corrupt.m4a" in args[-1]:
        sys.stderr.write("Invalid data found when processing input\n")
        sys.exit(1)
    sys.stderr.write("  Duration: 00:00:35.00, start: 0.000000\n")
    sys.exit(0)
if len(args) == 12 and args[0:3] == ["-y", "-protocol_whitelist", "file"] and args[3] == "-i":
    if "01_corrupt.m4a" in args[4]:
        sys.stderr.write("moov atom not found\n")
        sys.exit(1)
    open(args[11], "wb").write(b"WAV16K")
    sys.exit(0)
sys.exit(2)
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_whisper = dir.path().join("mock_whisper_iso.py");
    fs::write(
        &mock_whisper,
        r#"#!/usr/bin/env python3
import sys
print("确认 SK27 样品明天发给 Acme Corp。")
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_whisper, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_lark = dir.path().join("mock_lark_iso.py");
    fs::write(
        &mock_lark,
        r#"#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if args == ["minutes", "+search", "--as", "user", "--owner-ids", "me", "--page-size", "20", "--json"]:
    print(json.dumps({"ok": True, "data": {"items": []}}))
    sys.exit(0)
if len(args) >= 2 and args[0] == "im" and args[1] == "+messages-send":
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
        or seen.get("--user-id") != "ou_demo_001"
        or seen.get("--msg-type") != "interactive"
        or not seen.get("--idempotency-key", "").startswith("voice-confirm-")
    ):
        sys.exit(2)
    payload = json.loads(seen["--content"])
    if not isinstance(payload, dict) or payload.get("schema") != "2.0" or not isinstance(payload.get("body"), dict):
        sys.exit(2)
    print(json.dumps({"ok": True, "data": {"message_id": "om_iso_001"}}))
    sys.exit(0)
sys.exit(2)
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = demo_config("https://api.example.com/v1", false);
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
    assert_eq!(outcome.status, "partial");
    assert_eq!(outcome.fetched_count, 2);
    assert_eq!(outcome.inserted_count, 1);
    assert!(outcome.error_summary.contains("01_corrupt.m4a"));

    // Corrupt file stays unarchived in inbox; valid file WAS archived and staged in voice_pending!
    assert!(corrupt_audio.exists());
    assert!(!valid_audio.exists());
    let archived_valid = inbox
        .join("archive")
        .join(ctx.now.format("%Y-%m").to_string())
        .join("02_valid.m4a");
    assert!(archived_valid.exists());

    let pending_count = fs::read_dir(home.join("voice_pending"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .count();
    assert_eq!(pending_count, 1);
}

#[tokio::test]
async fn test_confirmation_gate_all_actions_security_replay_and_dry_run() {
    let dir = TempDir::new("confirm_gate");
    let home = dir.path();

    let mock_llm_body = serde_json::json!({
        "facts": [{ "topic": "SK27", "detail": "主板已完成贴片", "source_ref": "00:10" }],
        "decisions_with_quote": [{ "decision": "下周三量产试产", "quote": "定在下周三开始试产", "speaker": "张三", "timestamp": "01:05" }],
        "todos": [{ "text": "联系 Acme Corp 确认出货排期 13800138000", "owner": "张三", "due": "2026-12-26", "board": "B2" }],
        "procurement_changes": [{ "material": "电池", "vendor": "Vendor Demo", "change_detail": "交期提前 2 天" }],
        "customer_issues": [{ "customer": "Acme Corp", "model": "SK27", "issue": "读卡超时", "next_step": "发新版固件" }],
        "opinions_by_date": [{ "date": "2026-12-20", "view": "建议增加老化抽检比例" }]
    })
    .to_string();

    let (llm_url, _hits, llm_handle) = spawn_mock_llm_server(mock_llm_body, 0).await;
    let mut cfg = demo_config(&llm_url, true);
    cfg.channels.integrations.lark_cli_bin =
        write_strict_lark_dm_mock(dir.path(), "ou_demo_001", "om_card_001")
            .display()
            .to_string();

    std::env::set_var("LLM_API_KEY", "demo-test-key");
    let llm = Arc::new(LlmClient::new(&cfg, get_llm_api_key().unwrap()).unwrap());
    let store = Store::open(&home.join("assistant.db")).unwrap();
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg.clone()),
        store: Arc::new(Mutex::new(store)),
        llm: Some(llm),
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local::now(),
        force_digest: false,
    };

    let long_text = "今天召开 SK27 项目评审会，确认主板贴片完成并安排下周三量产试产，联系 Acme Corp 确认出货排期，同时跟踪供应商电池交期与客户读卡超时问题。".repeat(3);

    for job_id in ["job_commit", "job_daily", "job_discard"] {
        let res = process_voice_input(
            &ctx,
            &VoiceInputItem {
                source_key: format!("voice_sha256:{job_id}"),
                item_id: job_id.into(),
                channel: "voice_inbox".into(),
                is_offline: true,
                duration_sec: 180,
                raw_transcript: long_text.clone(),
                recorded_date: "2026-12-20".into(),
                source_ref: format!("audio:{job_id}.m4a"),
                audio_path: None,
                sha256: Some(job_id.into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(res.disposition, VoiceProcessDisposition::LongStructured);
        assert_eq!(res.voice_job_id.as_deref(), Some(job_id));
    }

    // Before callback: ZERO items, ZERO promises, ZERO daily files!
    {
        let mut store = ctx.store.lock().await;
        let items_cnt: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        let promises_cnt: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM promises", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items_cnt, 0);
        assert_eq!(promises_cnt, 0);
        assert!(!home.join("daily").exists());

        // 1. Unauthorized operator rejected
        assert!(handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_attacker",
            "job_commit",
            "voice_commit_items",
            Some("om_card_001"),
        )
        .await
        .is_err());

        // 2. Empty configured user_open_id fails closed
        let mut cfg_empty_uid = cfg.clone();
        cfg_empty_uid.channels.feishu.user_open_id = String::new();
        let ctx_empty_uid = TaskContext {
            assistant_home: home.to_path_buf(),
            config: Arc::new(cfg_empty_uid),
            store: Arc::clone(&ctx.store),
            llm: None,
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: false,
            now: ctx.now,
            force_digest: false,
        };
        assert!(handle_voice_card_callback(
            &ctx_empty_uid,
            &mut store,
            "",
            "job_commit",
            "voice_commit_items",
            Some("om_card_001"),
        )
        .await
        .is_err());

        // 3. Unknown action rejected
        assert!(handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_commit",
            "voice_delete_all",
            Some("om_card_001"),
        )
        .await
        .is_err());

        // 4. Path-traversal voice_job_id rejected
        for bad_id in ["../evil", "a/b", "..", "", "job_commit.json", "foo bar"] {
            assert!(
                handle_voice_card_callback(
                    &ctx,
                    &mut store,
                    "ou_demo_001",
                    bad_id,
                    "voice_commit_items",
                    Some("om_card_001"),
                )
                .await
                .is_err(),
                "must reject unsafe voice_job_id: {bad_id}"
            );
        }

        // 5. Symlink placed inside voice_pending/ pointing outside fails closed
        let outside_json = dir.path().join("outside_job.json");
        fs::write(
            &outside_json,
            fs::read(home.join("voice_pending/job_commit.json")).unwrap(),
        )
        .unwrap();
        symlink(&outside_json, home.join("voice_pending/symlink_evil.json")).unwrap();
        assert!(handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "symlink_evil",
            "voice_commit_items",
            Some("om_card_001"),
        )
        .await
        .is_err());

        // 6. open_message_id mismatch rejected
        assert!(handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_commit",
            "voice_commit_items",
            Some("om_wrong_card"),
        )
        .await
        .is_err());

        // 7. Dry-run callback validates & returns preview with ZERO mutations
        let ctx_dry = TaskContext {
            assistant_home: home.to_path_buf(),
            config: Arc::new(cfg.clone()),
            store: Arc::clone(&ctx.store),
            llm: None,
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: true,
            now: ctx.now,
            force_digest: false,
        };
        let dry_out = handle_voice_card_callback(
            &ctx_dry,
            &mut store,
            "ou_demo_001",
            "job_commit",
            "voice_commit_items",
            Some("om_card_001"),
        )
        .await
        .unwrap();
        assert!(dry_out.dry_run);
        assert_eq!(dry_out.new_status, "committed");
        assert_eq!(dry_out.inserted_items, 3);
        assert_eq!(dry_out.inserted_promises, 1);
        let still_zero_items: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(still_zero_items, 0);
        assert!(!home.join("daily").exists());
        let still_pending: PendingVoiceJob =
            serde_json::from_slice(&fs::read(home.join("voice_pending/job_commit.json")).unwrap())
                .unwrap();
        assert_eq!(still_pending.status, "pending_confirm");

        // 8. Live voice_commit_items -> inserts redacted items + promises + confirmed markdown!
        let commit_out = handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_commit",
            "voice_commit_items",
            Some("om_card_001"),
        )
        .await
        .unwrap();
        assert!(!commit_out.dry_run);
        assert_eq!(commit_out.new_status, "committed");
        assert_eq!(commit_out.inserted_items, 3);
        assert_eq!(commit_out.inserted_promises, 1);
        let confirmed_md = home.join("daily/voice_confirmed_2026-12-20.md");
        assert_eq!(commit_out.written_markdown_path, Some(confirmed_md.clone()));
        assert!(confirmed_md.is_file());
        assert_eq!(
            fs::metadata(&confirmed_md).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let confirmed_text = fs::read_to_string(&confirmed_md).unwrap();
        assert!(!confirmed_text.contains("13800138000"));
        assert!(confirmed_text.contains("[PHONE_1]"));

        let items_after_commit: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        let promises_after_commit: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM promises", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items_after_commit, 3);
        assert_eq!(promises_after_commit, 1);

        // Replay MUST be rejected idempotently with zero extra inserts!
        assert!(handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_commit",
            "voice_commit_items",
            Some("om_card_001"),
        )
        .await
        .is_err());
        let items_after_replay: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items_after_replay, 3);

        // 9. Live voice_daily_only -> writes daily material ONLY, ZERO new items/promises!
        let daily_out = handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_daily",
            "voice_daily_only",
            Some("om_card_001"),
        )
        .await
        .unwrap();
        assert_eq!(daily_out.new_status, "daily_only");
        assert_eq!(daily_out.inserted_items, 0);
        assert_eq!(daily_out.inserted_promises, 0);
        let daily_md = home.join("daily/voice_daily_material_2026-12-20.md");
        assert_eq!(daily_out.written_markdown_path, Some(daily_md.clone()));
        assert!(daily_md.is_file());
        assert_eq!(
            fs::metadata(&daily_md).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let items_after_daily: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items_after_daily, 3);
        // Replay rejected
        assert!(handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_daily",
            "voice_commit_items",
            Some("om_card_001"),
        )
        .await
        .is_err());

        // 10. Live voice_discard -> ZERO writes to items/promises/daily!
        let daily_md_before_discard = fs::read_to_string(&daily_md).unwrap();
        let confirmed_md_before_discard = fs::read_to_string(&confirmed_md).unwrap();
        let discard_out = handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_discard",
            "voice_discard",
            Some("om_card_001"),
        )
        .await
        .unwrap();
        assert_eq!(discard_out.new_status, "discarded");
        assert_eq!(discard_out.inserted_items, 0);
        assert_eq!(discard_out.inserted_promises, 0);
        assert_eq!(discard_out.written_markdown_path, None);
        assert_eq!(
            fs::read_to_string(&daily_md).unwrap(),
            daily_md_before_discard
        );
        assert_eq!(
            fs::read_to_string(&confirmed_md).unwrap(),
            confirmed_md_before_discard
        );
        let items_after_discard: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items_after_discard, 3);
        // Replay rejected
        assert!(handle_voice_card_callback(
            &ctx,
            &mut store,
            "ou_demo_001",
            "job_discard",
            "voice_discard",
            Some("om_card_001"),
        )
        .await
        .is_err());
    }

    llm_handle.abort();
}

#[tokio::test]
async fn test_quarantine_narrowed_uscc_redacted_and_excluded_topic_stripping() {
    let dir = TempDir::new("quarantine_narrow");
    let home = dir.path();

    let supplier_uscc = generate_valid_uscc("91310000MA1FL8XQ3");

    // 1. Supplier USCC is NOT quarantined; explicit private keywords ARE quarantined!
    assert!(!is_sensitive_voice_content(
        &format!("供应商 Acme Corp 统一社会信用代码 {supplier_uscc}，请财务核对开票抬头。"),
        &[]
    ));
    for secret_sample in [
        "系统管理员登录密码已更新，请注意保管。",
        "今天核对个人薪酬调整方案与绩效奖金。",
        "员工工资条明细请不要外传。",
        "生产环境证书私钥绝对不能上传。",
        "请记录我的银行卡号用于报销。",
        "登记参会人身份证号信息。",
    ] {
        assert!(
            is_sensitive_voice_content(secret_sample, &[]),
            "must quarantine explicit private secret: {secret_sample}"
        );
    }

    // 2. Narrow excluded topic stripping preserves multi-topic notes while dropping purely excluded notes
    let excl = vec!["aobioa".into(), "澳比".into()];
    let (cleaned_mix, drop_mix) = strip_excluded_topic_text(
        "明天给 Acme Corp 发 SK27 测试报告。顺便提一句澳比旧项目不用再跟了。",
        &excl,
    );
    assert!(!drop_mix);
    assert!(cleaned_mix.contains("SK27"));
    assert!(!cleaned_mix.contains("澳比"));

    let (cleaned_only, drop_only) =
        strip_excluded_topic_text("关于澳比旧项目和 aobioa 的跟进都停止。", &excl);
    assert!(drop_only);
    assert!(cleaned_only.is_empty());

    // 3. End-to-end: business meeting with supplier USCC + passing excluded sentence -> NOT quarantined, USCC redacted to [TAX_ID_1]!
    let mock_llm_body = serde_json::json!({
        "facts": [{ "topic": "供应商开票", "detail": "已核对 Acme Corp 开票信息", "source_ref": "00:15" }],
        "decisions_with_quote": [],
        "todos": [{ "text": "跟进 SK27 合同盖章", "owner": "责任人待确认", "due": "2026-12-24", "board": "B2" }],
        "procurement_changes": [],
        "customer_issues": [],
        "opinions_by_date": []
    })
    .to_string();

    let (llm_url, llm_hits, llm_handle) = spawn_mock_llm_server(mock_llm_body, 0).await;
    let mut cfg = demo_config(&llm_url, true);
    cfg.channels.integrations.lark_cli_bin =
        write_strict_lark_dm_mock(dir.path(), "ou_demo_001", "om_uscc_001")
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

    let meeting_with_uscc = format!(
        "今天和供应商 Acme Corp 核对年度采购框架合同与开票资料，统一社会信用代码是 {supplier_uscc}，联系人电话 13800138000，确认下周完成 SK27 首批物料交付、来料检验报告归档和合同盖章，技术团队同步确认样机测试标准、可靠性老化抽检规则与现场验收时间表，质量部与供应链团队按里程碑节点推进并每日同步异常风险。另外旧的澳比项目本次会议不讨论。"
    );
    assert!(meeting_with_uscc.chars().count() > 150);

    let res_uscc = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:uscc_ok".into(),
            item_id: "uscc_ok".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 180,
            raw_transcript: meeting_with_uscc,
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:uscc_ok.m4a".into(),
            audio_path: None,
            sha256: Some("uscc_ok".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        res_uscc.disposition,
        VoiceProcessDisposition::LongStructured
    );
    assert_eq!(res_uscc.llm_calls, 1);

    let written_txt = fs::read_to_string(res_uscc.voice_text_path.unwrap()).unwrap();
    assert!(!written_txt.contains(&supplier_uscc));
    assert!(written_txt.contains("[TAX_ID_1]"));
    assert!(!written_txt.contains("13800138000"));
    assert!(written_txt.contains("[PHONE_1]"));
    assert!(!written_txt.contains("澳比"));
    assert!(written_txt.contains("SK27"));

    // 3b. Short note mentioning excluded topic in passing keeps substantive SK27 work item (not dropped!)
    let res_short_mix = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:short_mix".into(),
            item_id: "short_mix".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 20,
            raw_transcript: "明天给 Acme Corp 发 SK27 样品报告，顺便说一下 aobioa 那边不用管了"
                .into(),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:short_mix.m4a".into(),
            audio_path: None,
            sha256: Some("short_mix".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        res_short_mix.disposition,
        VoiceProcessDisposition::FragmentQueued
    );
    let mix_txt = fs::read_to_string(res_short_mix.voice_text_path.unwrap()).unwrap();
    assert!(mix_txt.contains("SK27"));
    assert!(!mix_txt.to_ascii_lowercase().contains("aobioa"));

    // 3c. Short note predominantly about excluded topic IS dropped!
    let res_short_excl = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:short_excl".into(),
            item_id: "short_excl".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 20,
            raw_transcript: "好的。关于澳比旧项目和 aobioa 的事项全部停止跟进。".into(),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:short_excl.m4a".into(),
            audio_path: None,
            sha256: Some("short_excl".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        res_short_excl.disposition,
        VoiceProcessDisposition::ExcludedTopicSkipped
    );
    assert!(!home.join("voice_pending/short_excl.json").exists());

    // 4. End-to-end: explicit private 密码 and 个人薪酬 ARE quarantined with 0 LLM calls!
    let res_pwd = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:pwd_q".into(),
            item_id: "pwd_q".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 180,
            raw_transcript: "提醒一下后台密码不要放进共享文档里，本地保存即可。".repeat(5),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:pwd_q.m4a".into(),
            audio_path: None,
            sha256: Some("pwd_q".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(res_pwd.disposition, VoiceProcessDisposition::Quarantined);
    assert_eq!(res_pwd.llm_calls, 0);
    assert!(!home.join("voice_pending/pwd_q.json").exists());

    let res_comp = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:comp_q".into(),
            item_id: "comp_q".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 180,
            raw_transcript: "私下沟通过个人薪酬方案调整，暂不对外公开。".repeat(5),
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:comp_q.m4a".into(),
            audio_path: None,
            sha256: Some("comp_q".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(res_comp.disposition, VoiceProcessDisposition::Quarantined);
    assert_eq!(res_comp.llm_calls, 0);
    assert!(!home.join("voice_pending/comp_q.json").exists());

    // Only the 1 legitimate USCC business meeting called LLM!
    assert_eq!(llm_hits.load(Ordering::SeqCst), 1);

    llm_handle.abort();
}

#[tokio::test]
async fn test_extra_llm_retry_attempts_recorded_in_ledger() {
    let dir = TempDir::new("llm_retry_ledger");
    let home = dir.path();

    let mock_llm_body = serde_json::json!({
        "facts": [{ "topic": "SK27", "detail": "通过复测", "source_ref": "00:08" }],
        "decisions_with_quote": [],
        "todos": [],
        "procurement_changes": [],
        "customer_issues": [],
        "opinions_by_date": []
    })
    .to_string();

    // First attempt returns HTTP 500 -> LlmClient retries -> 2nd attempt succeeds (attempts == 2).
    let (llm_url, llm_hits, llm_handle) = spawn_mock_llm_server(mock_llm_body, 1).await;
    let mut cfg = demo_config(&llm_url, true);
    cfg.channels.integrations.lark_cli_bin =
        write_strict_lark_dm_mock(dir.path(), "ou_demo_001", "om_retry_001")
            .display()
            .to_string();

    std::env::set_var("LLM_API_KEY", "demo-test-key");
    let llm = Arc::new(
        LlmClient::new(&cfg, get_llm_api_key().unwrap())
            .unwrap()
            .with_base_backoff_ms(0),
    );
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

    let long_text = "今天组织了 SK27 硬件可靠性复测评审，记录所有测试节点、样机异常排查结果及下一阶段试产安排。".repeat(4);
    let res = process_voice_input(
        &ctx,
        &VoiceInputItem {
            source_key: "voice_sha256:retry1".into(),
            item_id: "retry1".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 180,
            raw_transcript: long_text,
            recorded_date: "2026-12-20".into(),
            source_ref: "audio:retry1.m4a".into(),
            audio_path: None,
            sha256: Some("retry1".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(res.disposition, VoiceProcessDisposition::LongStructured);
    assert_eq!(res.llm_calls, 2);
    assert_eq!(llm_hits.load(Ordering::SeqCst), 2);

    let store = ctx.store.lock().await;
    let total_rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM llm_call_ledger WHERE task_id = 'pipeline_voice'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let retry_rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM llm_call_ledger WHERE task_id = 'pipeline_voice' AND status = 'retry'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(total_rows, 2, "must record initial reservation + 1 retry");
    assert_eq!(
        retry_rows, 1,
        "record_extra_llm_attempts must log retry row"
    );

    llm_handle.abort();
}

#[tokio::test]
async fn test_voice_callback_fail_closed_message_id_and_lazy_hydration() {
    let dir = TempDir::new("voice_cb_fail_closed");
    let home = dir.path();
    let cfg = demo_config("https://api.example.com/v1", false);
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

    let pending_dir = home.join("voice_pending");
    fs::create_dir_all(&pending_dir).unwrap();

    let make_job = |id: &str, card_msg_id: &str| PendingVoiceJob {
        voice_job_id: id.into(),
        source_ref: format!("audio:{id}.m4a"),
        recorded_date: "2026-12-20".into(),
        is_short: true,
        summary_markdown: "- 确认样品交付".into(),
        extracted_items: vec![PendingVoiceItem {
            channel: "voice".into(),
            chat_id: "voice_inbox".into(),
            priority: "P2".into(),
            kind: "voice_todo".into(),
            relation: "B1".into(),
            title: format!("待办 {id}"),
            summary: "跟进 Acme Corp 测试".into(),
            source_ref: format!("audio:{id}.m4a"),
            provenance: "user_direct".into(),
            entity: "Acme Corp".into(),
            action_needed: "确认交期".into(),
            owner: "责任人待确认".into(),
            due: "2026-12-25".into(),
        }],
        extracted_promises: vec![],
        card_message_id: card_msg_id.into(),
        status: "pending_confirm".into(),
    };

    // 1. Bound job rejects None, Some(""), and Some("   ")!
    fs::write(
        pending_dir.join("vj_bound_01.json"),
        serde_json::to_vec_pretty(&make_job("vj_bound_01", "om_bound_01")).unwrap(),
    )
    .unwrap();
    // 2. Unbound job (card_message_id == "" and no notifications row) fails closed even with non-empty message_id!
    fs::write(
        pending_dir.join("vj_unbound_01.json"),
        serde_json::to_vec_pretty(&make_job("vj_unbound_01", "")).unwrap(),
    )
    .unwrap();
    // 3. Quiet-hours deferred job (card_message_id == "") with sent notifications row lazily hydrates!
    fs::write(
        pending_dir.join("vj_lazy_01.json"),
        serde_json::to_vec_pretty(&make_job("vj_lazy_01", "")).unwrap(),
    )
    .unwrap();
    // 4. Direct helper bind_deferred_voice_card_message_id binds once and refuses overwrite!
    fs::write(
        pending_dir.join("vj_helper_01.json"),
        serde_json::to_vec_pretty(&make_job("vj_helper_01", "")).unwrap(),
    )
    .unwrap();

    assert!(bind_deferred_voice_card_message_id(
        home,
        "voice-confirm-vj_helper_01",
        "om_helper_01"
    )
    .unwrap());
    assert!(!bind_deferred_voice_card_message_id(
        home,
        "voice-confirm-vj_helper_01",
        "om_overwrite"
    )
    .unwrap());
    let bound_helper: PendingVoiceJob =
        serde_json::from_slice(&fs::read(pending_dir.join("vj_helper_01.json")).unwrap()).unwrap();
    assert_eq!(bound_helper.card_message_id, "om_helper_01");

    let mut store = ctx.store.lock().await;
    for bad_msg in [None, Some(""), Some("   ")] {
        assert!(
            handle_voice_card_callback(
                &ctx,
                &mut store,
                "ou_demo_001",
                "vj_bound_01",
                "voice_commit_items",
                bad_msg,
            )
            .await
            .is_err(),
            "bound job must reject open_message_id={bad_msg:?}"
        );
    }

    for msg in [None, Some(""), Some("om_forged_01")] {
        assert!(
            handle_voice_card_callback(
                &ctx,
                &mut store,
                "ou_demo_001",
                "vj_unbound_01",
                "voice_commit_items",
                msg,
            )
            .await
            .is_err(),
            "unbound job without sent notifications row must fail closed for {msg:?}"
        );
    }

    // Seed authoritative sent notification row for vj_lazy_01 (quiet-hours flush outcome).
    let now_rfc = Local::now().to_rfc3339();
    store
        .connection()
        .execute(
            "INSERT INTO notifications (
                dedup_key, channel, priority, title, body_summary,
                open_message_id, status, created_at, updated_at
            ) VALUES (
                'voice-confirm-vj_lazy_01', 'voice', 'P2', 'Deferred card', 'Summary',
                'om_lazy_hydrated_01', 'sent', ?1, ?1
            )",
            params![now_rfc],
        )
        .unwrap();

    // Wrong message_id still fails closed even after lazy hydration!
    assert!(handle_voice_card_callback(
        &ctx,
        &mut store,
        "ou_demo_001",
        "vj_lazy_01",
        "voice_commit_items",
        Some("om_wrong_id"),
    )
    .await
    .is_err());

    // Exact matching message_id succeeds cleanly!
    let ok = handle_voice_card_callback(
        &ctx,
        &mut store,
        "ou_demo_001",
        "vj_lazy_01",
        "voice_commit_items",
        Some("om_lazy_hydrated_01"),
    )
    .await
    .unwrap();
    assert_eq!(ok.new_status, "committed");
    assert_eq!(ok.inserted_items, 1);

    let lazy_after: PendingVoiceJob =
        serde_json::from_slice(&fs::read(pending_dir.join("vj_lazy_01.json")).unwrap()).unwrap();
    assert_eq!(lazy_after.card_message_id, "om_lazy_hydrated_01");
    assert_eq!(lazy_after.status, "committed");
}

#[tokio::test]
async fn test_channel_b_audio_stays_in_inbox_on_pre_commit_failure() {
    let dir = TempDir::new("audio_precommit_safe");
    let home = dir.path();
    let inbox = home.join("voice_inbox");
    fs::create_dir_all(&inbox).unwrap();
    let audio_file = inbox.join("precommit_fail.m4a");
    fs::write(&audio_file, b"AUDIO_MUST_NOT_BE_LOST").unwrap();

    // Force pre-commit failure by putting a regular file at `voice_pending` so staging fails!
    let blocker = home.join("voice_pending");
    fs::write(&blocker, b"blocker-not-a-dir").unwrap();

    let mut cfg = demo_config("https://api.example.com/v1", false);
    cfg.channels.integrations.lark_cli_bin =
        write_strict_lark_dm_mock(dir.path(), "ou_demo_001", "om_audio_retry_01")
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

    let item = VoiceInputItem {
        source_key: "voice_sha256:precommit_fail_01".into(),
        item_id: "precommit_fail_01".into(),
        channel: "voice_inbox".into(),
        is_offline: true,
        duration_sec: 20,
        raw_transcript: "提醒明天给 Acme Corp 发样品清单。".into(),
        recorded_date: "2026-12-20".into(),
        source_ref: "audio:precommit_fail.m4a".into(),
        audio_path: Some(audio_file.clone()),
        sha256: Some("abcdef1234567890".into()),
    };

    assert!(
        process_voice_input(&ctx, &item).await.is_err(),
        "staging failure must return Err"
    );
    assert!(
        audio_file.exists(),
        "audio file MUST remain in voice_inbox/ when persistence fails before commit"
    );
    assert!(
        !inbox.join("archive").exists(),
        "audio must NOT be moved to archive/ on pre-commit failure"
    );

    // Remove blocker and retry -> succeeds and archives audio cleanly!
    fs::remove_file(&blocker).unwrap();
    let ok_res = process_voice_input(&ctx, &item).await.unwrap();
    assert_eq!(ok_res.disposition, VoiceProcessDisposition::FragmentQueued);
    assert!(!audio_file.exists());
    assert!(ok_res.archived_audio_path.is_some_and(|p| p.is_file()));
}

#[tokio::test]
async fn test_voice_callback_atomic_single_tx_and_idempotent_crash_recovery() {
    let dir = TempDir::new("voice_cb_atomic");
    let home = dir.path();
    let cfg = demo_config("https://api.example.com/v1", false);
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

    let pending_dir = home.join("voice_pending");
    fs::create_dir_all(&pending_dir).unwrap();
    let job_path = pending_dir.join("vj_atomic_01.json");
    let pending_job = PendingVoiceJob {
        voice_job_id: "vj_atomic_01".into(),
        source_ref: "audio:atomic.m4a".into(),
        recorded_date: "2026-12-20".into(),
        is_short: false,
        summary_markdown: "# 原子提交测试\n- 确认两项待办与一项承诺".into(),
        extracted_items: vec![
            PendingVoiceItem {
                channel: "voice".into(),
                chat_id: "voice_inbox".into(),
                priority: "P1".into(),
                kind: "voice_todo".into(),
                relation: "B1".into(),
                title: "事项一".into(),
                summary: "完成样机联调".into(),
                source_ref: "audio:atomic.m4a".into(),
                provenance: "user_direct".into(),
                entity: "Acme Corp".into(),
                action_needed: "联调".into(),
                owner: "责任人待确认".into(),
                due: "2026-12-25".into(),
            },
            PendingVoiceItem {
                channel: "voice".into(),
                chat_id: "voice_inbox".into(),
                priority: "P2".into(),
                kind: "voice_todo".into(),
                relation: "B2".into(),
                title: "事项二".into(),
                summary: "确认电芯交期".into(),
                source_ref: "audio:atomic.m4a".into(),
                provenance: "user_direct".into(),
                entity: "Vendor Demo".into(),
                action_needed: "确认交期".into(),
                owner: "责任人待确认".into(),
                due: "2026-12-26".into(),
            },
        ],
        extracted_promises: vec![PendingVoicePromise {
            direction: "i_owe".into(),
            status: "todo".into(),
            text: "周五前交付 SK27 测试报告".into(),
            counterpart: "Acme Corp".into(),
            owner: "责任人待确认".into(),
            due: "2026-12-25".into(),
            source_ref: "audio:atomic.m4a".into(),
        }],
        card_message_id: "om_atomic_01".into(),
        status: "pending_confirm".into(),
    };
    fs::write(&job_path, serde_json::to_vec_pretty(&pending_job).unwrap()).unwrap();

    let mut store = ctx.store.lock().await;

    // Part A: Trigger fails mid-transaction on `promises` insert -> ALL `items` inserts MUST roll back!
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_promise_insert BEFORE INSERT ON promises
             BEGIN SELECT RAISE(ABORT, 'simulated_mid_tx_failure'); END;",
        )
        .unwrap();
    assert!(handle_voice_card_callback(
        &ctx,
        &mut store,
        "ou_demo_001",
        "vj_atomic_01",
        "voice_commit_items",
        Some("om_atomic_01"),
    )
    .await
    .is_err());

    let items_after_abort: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap();
    let promises_after_abort: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM promises", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        items_after_abort, 0,
        "single-tx rollback must leave 0 partial items"
    );
    assert_eq!(promises_after_abort, 0);
    assert_eq!(store.get_kv("voice_cb_done:vj_atomic_01").unwrap(), None);

    // Drop trigger -> commit succeeds atomically!
    store
        .connection()
        .execute_batch("DROP TRIGGER fail_promise_insert;")
        .unwrap();
    let out1 = handle_voice_card_callback(
        &ctx,
        &mut store,
        "ou_demo_001",
        "vj_atomic_01",
        "voice_commit_items",
        Some("om_atomic_01"),
    )
    .await
    .unwrap();
    assert_eq!(out1.inserted_items, 2);
    assert_eq!(out1.inserted_promises, 1);
    assert_eq!(out1.new_status, "committed");

    // Part B: Simulate crash after DB + markdown commit and BEFORE status JSON update!
    fs::write(&job_path, serde_json::to_vec_pretty(&pending_job).unwrap()).unwrap();

    // Conflicting action after DB commit must fail closed!
    assert!(handle_voice_card_callback(
        &ctx,
        &mut store,
        "ou_demo_001",
        "vj_atomic_01",
        "voice_discard",
        Some("om_atomic_01"),
    )
    .await
    .is_err());

    // Retrying voice_commit_items recovers cleanly with ZERO duplicate items, promises, or markdown!
    let out_retry = handle_voice_card_callback(
        &ctx,
        &mut store,
        "ou_demo_001",
        "vj_atomic_01",
        "voice_commit_items",
        Some("om_atomic_01"),
    )
    .await
    .unwrap();
    assert_eq!(out_retry.inserted_items, 0);
    assert_eq!(out_retry.inserted_promises, 0);
    assert_eq!(out_retry.new_status, "committed");

    let items_final: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap();
    let promises_final: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM promises", [], |r| r.get(0))
        .unwrap();
    assert_eq!(items_final, 2);
    assert_eq!(promises_final, 1);

    let confirmed_md =
        fs::read_to_string(home.join("daily/voice_confirmed_2026-12-20.md")).unwrap();
    assert_eq!(
        confirmed_md
            .matches("<!-- voice_job_id:vj_atomic_01 -->")
            .count(),
        1,
        "markdown append must be idempotent across crash recovery"
    );

    let recovered_job: PendingVoiceJob =
        serde_json::from_slice(&fs::read(&job_path).unwrap()).unwrap();
    assert_eq!(recovered_job.status, "committed");
}

#[tokio::test]
async fn test_channel_a_artifacts_summary_fallback_and_long_filename_hash_uniqueness() {
    let dir = TempDir::new("summary_and_long_stem");
    let home = dir.path();
    let inbox = home.join("voice_inbox");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(home.join("models")).unwrap();
    fs::write(home.join("models/ggml-base.bin"), b"dummy-model").unwrap();

    // Two distinct audio files sharing an identical >130-char ASCII prefix!
    let long_prefix = "weekly_hardware_sync_".repeat(7); // 147 chars > MAX_VOICE_JOB_ID_LEN (128)
    assert!(long_prefix.len() > 130);
    let audio_a = inbox.join(format!("{long_prefix}partA.m4a"));
    let audio_b = inbox.join(format!("{long_prefix}partB.m4a"));
    fs::write(&audio_a, b"AUDIO_CONTENT_ALPHA_001").unwrap();
    fs::write(&audio_b, b"AUDIO_CONTENT_BETA_002").unwrap();

    let mock_ffmpeg = dir.path().join("mock_ffmpeg_long.py");
    fs::write(
        &mock_ffmpeg,
        r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if len(args) >= 2 and args[-2] == "-i":
    sys.stderr.write("  Duration: 00:00:20.00, start: 0.000000\n")
    sys.exit(0)
if "-ar" in args and "16000" in args:
    open(args[-1], "wb").write(b"WAV16K")
    sys.exit(0)
sys.exit(2)
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_whisper = dir.path().join("mock_whisper_long.py");
    fs::write(
        &mock_whisper,
        r#"#!/usr/bin/env python3
print("确认 SK27 长文件名录音归档与哈希唯一性。")
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_whisper, fs::Permissions::from_mode(0o755)).unwrap();

    // Channel A mock returns ONLY `/artifacts/summary` (no transcript_file, no top-level transcript/summary)!
    let mock_lark = dir.path().join("mock_lark_artifacts_summary.py");
    fs::write(
        &mock_lark,
        r#"#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
if args == ["minutes", "+search", "--as", "user", "--owner-ids", "me", "--page-size", "20", "--json"]:
    print(json.dumps({
        "ok": True,
        "data": {
            "items": [{
                "token": "min_art_sum_01",
                "display_info": "Artifacts Summary Fallback",
                "duration_sec": 30,
                "create_time": "2026-12-20T10:00:00+08:00"
            }]
        }
    }))
    sys.exit(0)
if (
    len(args) == 13
    and args[0:6] == ["minutes", "+detail", "--as", "user", "--minute-tokens", "min_art_sum_01"]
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
        sys.exit(2)
    print(json.dumps({
        "ok": True,
        "data": {
            "minutes": [{
                "minute_token": "min_art_sum_01",
                "artifacts": {
                    "summary": "从 artifacts.summary 兜底提取的会议摘要内容。"
                }
            }]
        }
    }))
    sys.exit(0)
if len(args) >= 2 and args[0] == "im" and args[1] == "+messages-send":
    print(json.dumps({"ok": True, "data": {"message_id": "om_art_sum_01"}}))
    sys.exit(0)
sys.exit(2)
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_lark, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = demo_config("https://api.example.com/v1", false);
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
        outcome.inserted_count, 3,
        "expected 1 Channel A artifacts.summary item + 2 distinct long-filename Channel B items"
    );

    // 1. Channel A `/artifacts/summary` fallback produced pending job + transcript text!
    let chan_a_job_path = home.join("voice_pending/min_art_sum_01.json");
    assert!(chan_a_job_path.is_file());
    let chan_a_job: PendingVoiceJob =
        serde_json::from_slice(&fs::read(&chan_a_job_path).unwrap()).unwrap();
    assert!(chan_a_job.summary_markdown.contains("artifacts.summary"));

    // 2. Both >=130-char Channel B files produced 2 DISTINCT voice_pending/*.json files with unique SHA-256 suffixes!
    let chan_b_jobs: Vec<PendingVoiceJob> = fs::read_dir(home.join("voice_pending"))
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "json")
                && p.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s != "min_art_sum_01")
        })
        .map(|p| serde_json::from_slice(&fs::read(p).unwrap()).unwrap())
        .collect();
    assert_eq!(
        chan_b_jobs.len(),
        2,
        "long filenames sharing >130-char prefix must NOT collide into a single voice_job_id"
    );
    assert_ne!(chan_b_jobs[0].voice_job_id, chan_b_jobs[1].voice_job_id);
    for job in &chan_b_jobs {
        assert!(job.voice_job_id.len() <= 128);
        let suffix = job.voice_job_id.rsplit('_').next().unwrap();
        assert_eq!(
            suffix.len(),
            8,
            "voice_job_id must preserve its 8-char SHA-256 suffix: {}",
            job.voice_job_id
        );
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
