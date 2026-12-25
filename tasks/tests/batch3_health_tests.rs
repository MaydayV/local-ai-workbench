use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::rusqlite::Connection;
use workbench_core::state::{
    process_fd_and_rss, read_json_or_quarantine, rss_bytes_to_mb, update_health_locked,
    DaemonHealth, HealthChecks, HealthState, ResourceHealth,
};
use workbench_core::store::{NewEvent, Store};
use workbench_tasks::context::collect_g5_chat_ids;
use workbench_tasks::job_digest_and_health::{lark_auth_status_json_ok, run_hourly_health_check};
use workbench_tasks::TaskContext;

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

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
            "wb_b3_health_{label}_{}_{nanos}_{seq}",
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

fn make_strict_lark_auth_mock(
    dir: &Path,
    name: &str,
    exit_code: i32,
    stdout_json: &str,
) -> PathBuf {
    let body = format!(
        r#"#!/usr/bin/env python3
import os, sys
if sys.argv[1:] != ["auth", "status", "--json"]:
    sys.stderr.write(f"unexpected lark-cli argv: {{sys.argv[1:]}}\n")
    sys.exit(2)
if (
    os.environ.get("LARKSUITE_CLI_NO_UPDATE_NOTIFIER") != "1"
    or os.environ.get("LARKSUITE_CLI_NO_SKILLS_NOTIFIER") != "1"
):
    sys.stderr.write("missing lark-cli notifier suppression env vars\n")
    sys.exit(2)
sys.stdout.write({stdout_json:?})
sys.exit({exit_code})
"#
    );
    write_exec_script(dir, name, &body)
}

fn make_strict_gh_auth_mock(dir: &Path, name: &str, exit_code: i32, stdout_text: &str) -> PathBuf {
    let body = format!(
        r#"#!/usr/bin/env python3
import sys
if sys.argv[1:] != ["auth", "status"]:
    sys.stderr.write(f"unexpected gh argv: {{sys.argv[1:]}}\n")
    sys.exit(2)
sys.stdout.write({stdout_text:?})
sys.exit({exit_code})
"#
    );
    write_exec_script(dir, name, &body)
}

async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (String, String, String) {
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
        let head = String::from_utf8_lossy(&raw[..hend - 4]).to_string();
        let req_line = head.lines().next().unwrap_or("").to_string();
        let end = (hend + content_len).min(raw.len());
        let body = String::from_utf8_lossy(&raw[hend..end]).to_string();
        (req_line, head, body)
    } else {
        (String::new(), String::new(), String::new())
    }
}

async fn spawn_strict_mcp_mock(
    status_line: &'static str,
    extra_headers: &'static str,
) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (req_line, headers, body) = read_http_request(&mut sock).await;
            hits_srv.fetch_add(1, Ordering::SeqCst);

            let lower_headers = headers.to_ascii_lowercase();
            let valid_method = req_line.starts_with("POST /mcp ");
            let has_accept = lower_headers.contains("accept:")
                && lower_headers.contains("application/json")
                && lower_headers.contains("text/event-stream");
            let has_proto = lower_headers.contains("mcp-protocol-version: 2025-11-25");
            let parsed_body: Result<serde_json::Value, _> = serde_json::from_str(&body);
            let valid_rpc = parsed_body.as_ref().is_ok_and(|v| {
                v.get("jsonrpc").and_then(|x| x.as_str()) == Some("2.0")
                    && v.get("method").and_then(|x| x.as_str()) == Some("initialize")
                    && v.pointer("/params/protocolVersion")
                        .and_then(|x| x.as_str())
                        == Some("2025-11-25")
            });

            let resp = if valid_method && has_accept && has_proto && valid_rpc {
                let payload =
                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#;
                format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            } else {
                let err_payload = r#"{"error":"strict MCP contract violation"}"#;
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_payload}",
                    err_payload.len()
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    (port, hits)
}

fn build_config(
    home: &Path,
    wa_db_path: &str,
    mcp_url: &str,
    whisper_model_path: &str,
    lark_bin: &str,
    gh_bin: &str,
    dry_run: bool,
) -> Arc<Config> {
    let val = serde_json::json!({
        "schema_version": 1,
        "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "allow_hard_p0_night": false,
            "flood_threshold_msgs": 50,
            "flood_threshold_hours": 6,
            "max_concurrent_tasks": 2,
            "redact_outbound": true,
            "dry_run": dry_run
        },
        "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini",
            "task_models": {},
            "daily_call_cap": 120,
            "monthly_call_cap": 2500,
            "max_response_bytes": 1048576,
            "timeout_sec": 30,
            "allow_insecure_local_test": false
        },
        "tasks": {
            "job_digest_and_health": {
                "enabled": true,
                "interval_sec": 3600,
                "timeout_sec": 60,
                "dry_run": dry_run
            }
        },
        "channels": {
            "wechat": {
                "mcp_url": mcp_url
            },
            "whatsapp": {
                "db_path": wa_db_path
            },
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_001"
            },
            "dev": {},
            "invoice": {
                "chat_id": "50000000003@chatroom",
                "expected_buyer_name": "Acme Corp"
            },
            "voice": {
                "whisper_model_path": whisper_model_path
            },
            "integrations": {
                "swift_helper_bin": "/nonexistent/workbench-helper",
                "lark_cli_bin": lark_bin,
                "gh_bin": gh_bin
            }
        },
        "groups": {
            "g5_invoice": ["50000000003@chatroom"]
        }
    });
    fs::create_dir_all(home).unwrap();
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(&val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

#[tokio::test]
async fn test1_all_7_health_checks_positive_and_dry_run_read_only() {
    let tmp = TempDir::new("all7-pos");
    let home = tmp.path();
    let bin_dir = home.join("mock_bin");

    // 1. Real SQLite WhatsApp fixture (read-only probe must not mutate mtime/size or create WAL).
    let wa_path = home.join("fixtures/ChatStorage.sqlite");
    fs::create_dir_all(wa_path.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&wa_path).unwrap();
        conn.execute_batch("CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY, ZTEXT TEXT);")
            .unwrap();
    }
    let wa_meta_before = fs::metadata(&wa_path).unwrap();

    // 2. Non-empty Whisper model fixture referenced via $ASSISTANT_HOME template.
    let model_path = home.join("models/ggml-base.bin");
    fs::create_dir_all(model_path.parent().unwrap()).unwrap();
    fs::write(&model_path, b"ggml-demo-model-bytes").unwrap();

    // 3. Strict local loopback MCP mock server.
    let (mcp_port, mcp_hits) = spawn_strict_mcp_mock("200 OK", "").await;

    // 4. Strict lark-cli and gh mocks.
    let lark_bin = make_strict_lark_auth_mock(
        &bin_dir,
        "lark-ok",
        0,
        r#"{"ok":true,"logged_in":true,"identity":"user"}"#,
    );
    let gh_bin = make_strict_gh_auth_mock(&bin_dir, "gh-ok", 0, "github.com\n  Logged in\n");

    let cfg = build_config(
        home,
        "$ASSISTANT_HOME/fixtures/ChatStorage.sqlite",
        &format!("http://127.0.0.1:{mcp_port}/mcp"),
        "$ASSISTANT_HOME/models/ggml-base.bin",
        lark_bin.to_str().unwrap(),
        gh_bin.to_str().unwrap(),
        true,
    );

    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap(),
        force_digest: false,
    };

    let warnings = run_hourly_health_check(&ctx).await.unwrap();
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert_eq!(mcp_hits.load(Ordering::SeqCst), 1);

    let health: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(health.checks.tcc_whatsapp_ok);
    assert!(health.checks.wechat_mcp_ok);
    assert!(health.checks.lark_cli_ok);
    assert!(health.checks.gh_ok);
    assert!(health.checks.whisper_model_ok);
    assert!(health.checks.db_integrity_ok);
    assert!(health.checks.disk_free_gb > 0.0);

    // Dry-run safety: no DB backup created and WhatsApp DB untouched.
    assert!(!home.join("backups/assistant_2026-12-20.db").exists());
    let wa_meta_after = fs::metadata(&wa_path).unwrap();
    assert_eq!(wa_meta_before.len(), wa_meta_after.len());
    assert_eq!(
        wa_meta_before.modified().unwrap(),
        wa_meta_after.modified().unwrap()
    );
    assert!(!home.join("fixtures/ChatStorage.sqlite-wal").exists());
}

#[tokio::test]
async fn test2_all_7_health_checks_negative_and_adversarial_edge_cases() {
    let tmp = TempDir::new("all7-neg");
    let home = tmp.path();
    let bin_dir = home.join("mock_bin");

    // Non-SQLite file (>= 16 bytes), empty 0-byte whisper model, closed MCP port,
    // lark-cli reporting logged_in:false, gh exiting 1.
    let bad_wa = home.join("bad_wa.sqlite");
    fs::write(&bad_wa, b"NOT_A_SQLITE_FILE_HEADER_1234567890").unwrap();
    let empty_model = home.join("models/empty.bin");
    fs::create_dir_all(empty_model.parent().unwrap()).unwrap();
    fs::write(&empty_model, b"").unwrap();

    // Ephemeral closed loopback port for MCP failure.
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };

    let lark_logged_out = make_strict_lark_auth_mock(
        &bin_dir,
        "lark-logged-out",
        0,
        r#"{"ok":true,"logged_in":false}"#,
    );
    let gh_fail = make_strict_gh_auth_mock(&bin_dir, "gh-fail", 1, "not logged into any hosts\n");

    let cfg = build_config(
        home,
        bad_wa.to_str().unwrap(),
        &format!("http://127.0.0.1:{closed_port}/mcp"),
        empty_model.to_str().unwrap(),
        lark_logged_out.to_str().unwrap(),
        gh_fail.to_str().unwrap(),
        true,
    );

    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 11, 0, 0).unwrap(),
        force_digest: false,
    };

    let _warnings = run_hourly_health_check(&ctx).await.unwrap();
    let h1: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(!h1.checks.tcc_whatsapp_ok);
    assert!(!h1.checks.wechat_mcp_ok);
    assert!(!h1.checks.lark_cli_ok);
    assert!(!h1.checks.gh_ok);
    assert!(!h1.checks.whisper_model_ok);
    assert!(h1.checks.db_integrity_ok);
    assert!(h1.checks.disk_free_gb > 0.0);

    // Adversarial pass 2:
    // - MCP 302 redirect to a healthy loopback endpoint MUST be rejected (Policy::none()) -> false
    // - lark-cli exit 0 with nested {"ok": true, "data": {"logged_in": false}} -> false
    // - WhatsApp path is a directory -> false
    // - Whisper path is a directory -> false
    // - DB FTS mismatch -> db_integrity_ok == false + warning emitted!
    let (ok_mcp_port, ok_mcp_hits) = spawn_strict_mcp_mock("200 OK", "").await;
    let redir_header: &'static str =
        Box::leak(format!("Location: http://127.0.0.1:{ok_mcp_port}/mcp\r\n").into_boxed_str());
    let (redir_port, redir_hits) = spawn_strict_mcp_mock("302 Found", redir_header).await;

    let lark_nested_false = make_strict_lark_auth_mock(
        &bin_dir,
        "lark-nested-false",
        0,
        r#"{"ok":true,"data":{"logged_in":false}}"#,
    );
    let lark_ok_false = make_strict_lark_auth_mock(&bin_dir, "lark-ok-false", 0, r#"{"ok":false}"#);

    // Corrupt FTS count parity so db_integrity_ok becomes false.
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "wechat".into(),
                chat_id: "50000000001@chatroom".into(),
                msg_id: "m1".into(),
                sender: "Demo".into(),
                occurred_at: "2026-12-20T09:00:00+08:00".into(),
                source_updated_at: "2026-12-20T09:00:00+08:00".into(),
                fetched_at: "2026-12-20T09:00:00+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "hello integrity test".into(),
                source_ref: "ref:1".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
        s.connection()
            .execute_batch(
                "DROP TRIGGER IF EXISTS events_ad; DELETE FROM events WHERE msg_id = 'm1';",
            )
            .unwrap();
    }

    let cfg2 = build_config(
        home,
        home.join("models").to_str().unwrap(),
        &format!("http://127.0.0.1:{redir_port}/mcp"),
        home.join("models").to_str().unwrap(),
        lark_nested_false.to_str().unwrap(),
        "/nonexistent/gh-bin-missing",
        true,
    );
    let ctx2 = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg2,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap(),
        force_digest: false,
    };
    let warnings2 = run_hourly_health_check(&ctx2).await.unwrap();
    assert!(
        warnings2
            .iter()
            .any(|w| w.contains("DB/FTS5 integrity check failed")),
        "expected DB integrity warning, got: {warnings2:?}"
    );
    assert_eq!(redir_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        ok_mcp_hits.load(Ordering::SeqCst),
        0,
        "redirect Policy::none() must never follow 302 to another endpoint"
    );

    let h2: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(!h2.checks.tcc_whatsapp_ok);
    assert!(!h2.checks.wechat_mcp_ok);
    assert!(!h2.checks.lark_cli_ok);
    assert!(!h2.checks.gh_ok);
    assert!(!h2.checks.whisper_model_ok);
    assert!(!h2.checks.db_integrity_ok);

    // Adversarial pass 3: lark-cli {"ok": false} + MCP HTTP 500 + short (<16B) WhatsApp file.
    let short_wa = home.join("short_wa.sqlite");
    fs::write(&short_wa, b"SQLite format").unwrap();
    let (err_mcp_port, _) = spawn_strict_mcp_mock("500 Internal Server Error", "").await;
    let cfg3 = build_config(
        home,
        short_wa.to_str().unwrap(),
        &format!("http://127.0.0.1:{err_mcp_port}/mcp"),
        "",
        lark_ok_false.to_str().unwrap(),
        "/nonexistent/gh",
        true,
    );
    let ctx3 = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg3,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 13, 0, 0).unwrap(),
        force_digest: false,
    };
    let _ = run_hourly_health_check(&ctx3).await.unwrap();
    let h3: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(!h3.checks.tcc_whatsapp_ok);
    assert!(!h3.checks.wechat_mcp_ok);
    assert!(!h3.checks.lark_cli_ok);
    assert!(!h3.checks.whisper_model_ok);
}

#[tokio::test]
async fn test3_daemon_rss_fd_telemetry_cold_start_default_and_legacy_health_compat() {
    let tmp = TempDir::new("rss-fd-compat");
    let home = tmp.path();

    // 1. Cold-start default must not report false db_integrity_ok=false before first health check.
    assert!(HealthChecks::default().db_integrity_ok);
    assert!(HealthState::default().checks.db_integrity_ok);

    // 2. Legacy health.json missing resources, daemon.rss_mb, daemon.fd_count, and checks.db_integrity_ok
    //    must deserialize cleanly with safe defaults.
    let legacy_json = serde_json::json!({
        "schema_version": 1,
        "updated_at": "2026-12-20T08:00:00+08:00",
        "global_paused": false,
        "sources": {},
        "daemon": {
            "pid": 1234,
            "started_at": "2026-12-20T08:00:00+08:00",
            "lark_event_pid": 0,
            "lark_event_connected": false,
            "lark_event_uptime_sec": 0,
            "last_reconnect_at": "",
            "last_heartbeat_at": "2026-12-20T08:00:00+08:00"
        },
        "checks": {
            "tcc_whatsapp_ok": false,
            "wechat_mcp_ok": false,
            "lark_cli_ok": false,
            "gh_ok": false,
            "whisper_model_ok": false,
            "scys_last_used_at": "",
            "disk_free_gb": 50.0
        }
    });
    fs::write(
        home.join("health.json"),
        serde_json::to_string_pretty(&legacy_json).unwrap(),
    )
    .unwrap();

    let parsed: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(parsed.checks.db_integrity_ok);
    assert_eq!(parsed.daemon.rss_mb, 0.0);
    assert_eq!(parsed.daemon.fd_count, 0);
    assert_eq!(parsed.resources, ResourceHealth::default());

    // 3. Populating real process RSS/FD via update_health_locked flushes telemetry on first populate,
    //    then suppresses sub-hour jitter while flushing on >= 1h heartbeat.
    let (fd_count, rss_bytes) = process_fd_and_rss();
    let rss_mb = rss_bytes_to_mb(rss_bytes);
    assert!(fd_count > 0, "expected open FD count > 0");
    assert!(rss_mb > 0.0, "expected RSS MiB > 0.0");

    let (written_first, corrupt) = update_health_locked(home, |h| {
        h.updated_at = "2026-12-20T08:05:00+08:00".into();
        h.daemon = DaemonHealth {
            rss_mb,
            fd_count,
            last_heartbeat_at: "2026-12-20T08:05:00+08:00".into(),
            ..h.daemon.clone()
        };
        h.resources = ResourceHealth {
            rss_mb,
            open_fds: fd_count,
        };
    })
    .unwrap();
    assert!(
        written_first,
        "transitioning from unpopulated 0 telemetry to real RSS/FD must flush"
    );
    assert!(!corrupt);

    let after_first: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert_eq!(after_first.daemon.rss_mb, rss_mb);
    assert_eq!(after_first.daemon.fd_count, fd_count);
    assert_eq!(after_first.resources.rss_mb, rss_mb);
    assert_eq!(after_first.resources.open_fds, fd_count);

    // Minor sub-hour RSS/FD jitter within < 3600s does not churn health.json.
    let (written_jitter, _) = update_health_locked(home, |h| {
        h.updated_at = "2026-12-20T08:30:00+08:00".into();
        h.daemon.last_heartbeat_at = "2026-12-20T08:30:00+08:00".into();
        h.daemon.rss_mb = rss_mb + 0.5;
        h.daemon.fd_count = fd_count + 1;
        h.resources.rss_mb = rss_mb + 0.5;
        h.resources.open_fds = fd_count + 1;
    })
    .unwrap();
    assert!(!written_jitter);

    // Hourly heartbeat (>= 3600s) MUST flush the updated RSS/FD telemetry.
    let (written_hourly, _) = update_health_locked(home, |h| {
        h.updated_at = "2026-12-20T09:05:00+08:00".into();
        h.daemon.last_heartbeat_at = "2026-12-20T09:05:00+08:00".into();
        h.daemon.rss_mb = rss_mb + 1.5;
        h.daemon.fd_count = fd_count + 2;
        h.resources.rss_mb = rss_mb + 1.5;
        h.resources.open_fds = fd_count + 2;
    })
    .unwrap();
    assert!(written_hourly);
    let after_hourly: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert_eq!(after_hourly.daemon.rss_mb, rss_mb + 1.5);
    assert_eq!(after_hourly.daemon.fd_count, fd_count + 2);
    assert_eq!(after_hourly.resources.rss_mb, rss_mb + 1.5);
    assert_eq!(after_hourly.resources.open_fds, fd_count + 2);

    // 4. High daemon RSS/FD triggers health warning during run_hourly_health_check without clobbering daemon telemetry.
    let _ = update_health_locked(home, |h| {
        h.updated_at = "2026-12-20T10:05:00+08:00".into();
        h.daemon.last_heartbeat_at = "2026-12-20T10:05:00+08:00".into();
        h.daemon.rss_mb = 600.0;
        h.daemon.fd_count = 600;
        h.resources.rss_mb = 600.0;
        h.resources.open_fds = 600;
    })
    .unwrap();

    let cfg = build_config(
        home,
        "",
        "",
        "",
        "/nonexistent/lark",
        "/nonexistent/gh",
        true,
    );
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let ctx = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 10, 10, 0).unwrap(),
        force_digest: false,
    };
    let warnings = run_hourly_health_check(&ctx).await.unwrap();
    assert!(
        warnings.iter().any(|w| w.contains("Daemon high FD count")),
        "expected daemon FD warning, got: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("Daemon high RSS memory")),
        "expected daemon RSS warning, got: {warnings:?}"
    );
    let after_check: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert_eq!(after_check.daemon.rss_mb, 600.0);
    assert_eq!(after_check.resources.open_fds, 600);
}

#[test]
fn test4_legacy_config_with_unknown_wechat_invoice_chat_id_loads_cleanly() {
    let tmp = TempDir::new("legacy-cfg");
    let home = tmp.path();

    let legacy_cfg = serde_json::json!({
        "schema_version": 1,
        "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "redact_outbound": true,
            "dry_run": true
        },
        "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini"
        },
        "tasks": {},
        "channels": {
            "wechat": {
                "mcp_url": "http://127.0.0.1:21454/mcp",
                "invoice_chat_id": "50000000003@chatroom"
            },
            "invoice": {
                "chat_id": "50000000003@chatroom",
                "expected_buyer_name": "Acme Corp"
            }
        },
        "groups": {
            "g5_invoice": ["50000000003@chatroom"]
        }
    });
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(&legacy_cfg).unwrap(),
    )
    .unwrap();

    // Must load cleanly ignoring unknown legacy channels.wechat.invoice_chat_id.
    let cfg = Config::load_snapshot(home).unwrap();
    assert_eq!(cfg.channels.invoice.chat_id, "50000000003@chatroom");
    let g5 = collect_g5_chat_ids(&cfg);
    assert!(g5.contains("50000000003@chatroom"));

    // Re-serialized config must not emit duplicate channels.wechat.invoice_chat_id.
    let serialized = serde_json::to_value(&cfg).unwrap();
    assert!(
        serialized
            .pointer("/channels/wechat/invoice_chat_id")
            .is_none(),
        "duplicate channels.wechat.invoice_chat_id must not be serialized"
    );

    // Repository examples/monitor_config.example.json must also validate cleanly without duplicate field.
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/monitor_config.example.json");
    let raw_example = fs::read_to_string(&example_path).unwrap();
    let example_val: serde_json::Value = serde_json::from_str(&raw_example).unwrap();
    assert!(
        example_val
            .pointer("/channels/wechat/invoice_chat_id")
            .is_none(),
        "examples/monitor_config.example.json must not contain duplicate wechat.invoice_chat_id"
    );
    let example_cfg: Config = serde_json::from_str(&raw_example).unwrap();
    example_cfg.validate().unwrap();
    assert_eq!(example_cfg.channels.invoice.chat_id, "50000000003@chatroom");
}

#[tokio::test]
async fn test5_health_probes_enforce_ssrf_unreadable_non_json_and_concurrent_timeouts() {
    let tmp = TempDir::new("all7-adversarial");
    let home = tmp.path();
    let bin_dir = home.join("mock_bin");

    // 1. Unreadable WhatsApp DB (simulates TCC EACCES/EPERM) + non-loopback MCP URL (defense-in-depth SSRF)
    //    + lark-cli exit 0 printing non-JSON garbage (must fail closed).
    let locked_wa = home.join("tcc_denied.sqlite");
    {
        let conn = Connection::open(&locked_wa).unwrap();
        conn.execute_batch("CREATE TABLE T (id INTEGER);").unwrap();
    }
    fs::set_permissions(&locked_wa, Permissions::from_mode(0o000)).unwrap();

    let lark_garbage =
        make_strict_lark_auth_mock(&bin_dir, "lark-garbage", 0, "not-valid-json-output\n");
    let gh_ok = make_strict_gh_auth_mock(&bin_dir, "gh-ok", 0, "Logged in\n");

    let mut cfg_ssrf = (*build_config(
        home,
        locked_wa.to_str().unwrap(),
        "",
        "",
        lark_garbage.to_str().unwrap(),
        gh_ok.to_str().unwrap(),
        true,
    ))
    .clone();
    // Inject non-loopback URL directly into Config struct to test probe defense-in-depth.
    cfg_ssrf.channels.wechat.mcp_url = "http://10.0.0.1:21454/mcp".into();

    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));
    let ctx_ssrf = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg_ssrf),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 14, 0, 0).unwrap(),
        force_digest: false,
    };

    let _ = run_hourly_health_check(&ctx_ssrf).await.unwrap();
    let eacces_enforced = fs::File::open(&locked_wa).is_err();
    // Restore permissions before assertions so TempDir cleanup always succeeds.
    let _ = fs::set_permissions(&locked_wa, Permissions::from_mode(0o600));

    let h_ssrf: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    if eacces_enforced {
        assert!(!h_ssrf.checks.tcc_whatsapp_ok);
    }
    assert!(!h_ssrf.checks.wechat_mcp_ok);
    assert!(!h_ssrf.checks.lark_cli_ok);
    assert!(h_ssrf.checks.gh_ok);

    // 2. Concurrent timeout enforcement: slow MCP (>2s) + slow lark-cli (>3s) + slow gh (>3s)
    //    must run concurrently (total < 6s, well below 8s sequential sum) and all report false.
    let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_port = slow_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((_sock, _)) = slow_listener.accept().await {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        }
    });

    let slow_lark = write_exec_script(
        &bin_dir,
        "lark-slow",
        "#!/usr/bin/env python3\nimport sys, time\nif sys.argv[1:] != ['auth', 'status', '--json']: sys.exit(2)\ntime.sleep(10)\n",
    );
    let slow_gh = write_exec_script(
        &bin_dir,
        "gh-slow",
        "#!/usr/bin/env python3\nimport sys, time\nif sys.argv[1:] != ['auth', 'status']: sys.exit(2)\ntime.sleep(10)\n",
    );

    let cfg_slow = build_config(
        home,
        "",
        &format!("http://127.0.0.1:{slow_port}/mcp"),
        "",
        slow_lark.to_str().unwrap(),
        slow_gh.to_str().unwrap(),
        true,
    );
    let ctx_slow = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg_slow,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 15, 0, 0).unwrap(),
        force_digest: false,
    };

    let t0 = std::time::Instant::now();
    let _ = run_hourly_health_check(&ctx_slow).await.unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(6),
        "health probes must time out concurrently within ~3s, took {elapsed:?}"
    );
    let h_slow: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(!h_slow.checks.wechat_mcp_ok);
    assert!(!h_slow.checks.lark_cli_ok);
    assert!(!h_slow.checks.gh_ok);
}

async fn spawn_strict_mcp_mock_custom(
    status_line: &'static str,
    content_type: &'static str,
    payload: String,
) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (req_line, headers, body) = read_http_request(&mut sock).await;
            hits_srv.fetch_add(1, Ordering::SeqCst);

            let lower_headers = headers.to_ascii_lowercase();
            let valid_method = req_line.starts_with("POST /mcp ");
            let has_accept = lower_headers.contains("accept:")
                && lower_headers.contains("application/json")
                && lower_headers.contains("text/event-stream");
            let has_proto = lower_headers.contains("mcp-protocol-version: 2025-11-25");
            let parsed_body: Result<serde_json::Value, _> = serde_json::from_str(&body);
            let valid_rpc = parsed_body.as_ref().is_ok_and(|v| {
                v.get("jsonrpc").and_then(|x| x.as_str()) == Some("2.0")
                    && v.get("method").and_then(|x| x.as_str()) == Some("initialize")
                    && v.pointer("/params/protocolVersion")
                        .and_then(|x| x.as_str())
                        == Some("2025-11-25")
            });

            let resp = if valid_method && has_accept && has_proto && valid_rpc {
                format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            } else {
                let err_payload = r#"{"error":"strict MCP contract violation"}"#;
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_payload}",
                    err_payload.len()
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    (port, hits)
}

#[tokio::test]
async fn test6_lark_auth_status_real_identities_contract_and_fail_closed() {
    // 1. Direct contract checks against real `lark-cli auth status --json` shapes (fail-closed).
    let bot_ready_user_refresh = br#"{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"needs_refresh","available":true,"tokenStatus":"needs_refresh"}}}"#;
    assert!(lark_auth_status_json_ok(bot_ready_user_refresh, true));
    assert!(lark_auth_status_json_ok(bot_ready_user_refresh, false));

    let bot_ready_user_logged_out = br#"{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"not_logged_in","available":false}}}"#;
    assert!(!lark_auth_status_json_ok(bot_ready_user_logged_out, true));
    assert!(lark_auth_status_json_ok(bot_ready_user_logged_out, false));

    let bot_ready_user_expired = br#"{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"ready","available":true,"tokenStatus":"expired"}}}"#;
    assert!(!lark_auth_status_json_ok(bot_ready_user_expired, true));
    assert!(lark_auth_status_json_ok(bot_ready_user_expired, false));

    let bot_down_user_ready = br#"{"identities":{"bot":{"status":"not_logged_in","available":false},"user":{"status":"ready","available":true}}}"#;
    assert!(!lark_auth_status_json_ok(bot_down_user_ready, true));
    assert!(!lark_auth_status_json_ok(bot_down_user_ready, false));

    // Empty object / bare {"ok": true} without positive auth proof MUST fail closed.
    assert!(!lark_auth_status_json_ok(b"{}", true));
    assert!(!lark_auth_status_json_ok(b"{}", false));
    assert!(!lark_auth_status_json_ok(br#"{"ok":true}"#, true));
    assert!(!lark_auth_status_json_ok(br#"{"identities":null}"#, false));

    // Nested /data/identities shape also works.
    let nested_ok = br#"{"data":{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"ready","available":true,"tokenStatus":"valid"}}}}"#;
    assert!(lark_auth_status_json_ok(nested_ok, true));

    // 2. End-to-end health probe tests via `run_hourly_health_check`.
    let tmp = TempDir::new("lark-identities");
    let home = tmp.path();
    let bin_dir = home.join("mock_bin");
    let gh_ok = make_strict_gh_auth_mock(&bin_dir, "gh-ok", 0, "Logged in\n");
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let cases: &[(&str, &str, bool, bool)] = &[
        (
            "lark-real-refresh",
            r#"{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"needs_refresh","available":true}}}"#,
            false,
            true,
        ),
        (
            "lark-user-out-required",
            r#"{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"not_logged_in","available":false}}}"#,
            false,
            false,
        ),
        (
            "lark-user-out-bot-only",
            r#"{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"not_logged_in","available":false}}}"#,
            true,
            true,
        ),
        (
            "lark-user-expired",
            r#"{"identities":{"bot":{"status":"ready","available":true},"user":{"status":"ready","available":true,"tokenStatus":"expired"}}}"#,
            false,
            false,
        ),
        ("lark-empty-obj", r#"{}"#, false, false),
        ("lark-bare-ok", r#"{"ok":true}"#, false, false),
    ];

    for (name, json_body, disable_user_tasks, expected_ok) in cases {
        let lark_bin = make_strict_lark_auth_mock(&bin_dir, name, 0, json_body);
        let mut cfg = (*build_config(
            home,
            "",
            "",
            "",
            lark_bin.to_str().unwrap(),
            gh_ok.to_str().unwrap(),
            true,
        ))
        .clone();
        if *disable_user_tasks {
            for t in ["collect_feishu", "pipeline_invoice", "pipeline_voice"] {
                cfg.tasks.insert(
                    t.into(),
                    workbench_core::config::TaskConfig {
                        enabled: false,
                        interval_sec: 900,
                        timeout_sec: 60,
                        dry_run: true,
                    },
                );
            }
        }
        let ctx = TaskContext {
            assistant_home: home.to_path_buf(),
            config: Arc::new(cfg),
            store: Arc::clone(&store),
            llm: None,
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: true,
            now: Local.with_ymd_and_hms(2026, 12, 20, 16, 0, 0).unwrap(),
            force_digest: false,
        };
        run_hourly_health_check(&ctx).await.unwrap();
        let h: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
        assert_eq!(
            h.checks.lark_cli_ok, *expected_ok,
            "case '{name}' expected lark_cli_ok={expected_ok}"
        );
    }
}

#[tokio::test]
async fn test7_wechat_mcp_probe_parses_bounded_json_and_sse_fail_closed() {
    let tmp = TempDir::new("mcp-body-parse");
    let home = tmp.path();
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let oversize_json = format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-11-25","pad":"{}"}}}}"#,
        "x".repeat(70 * 1024)
    );

    let cases: Vec<(&str, &'static str, String, bool)> = vec![
        (
            "http200-jsonrpc-error",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}"#.into(),
            false,
        ),
        (
            "http200-html",
            "text/html",
            "<html><body>ok</body></html>".into(),
            false,
        ),
        (
            "http200-null-result",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"result":null}"#.into(),
            false,
        ),
        (
            "http200-missing-jsonrpc-version",
            "application/json",
            r#"{"id":1,"result":{"protocolVersion":"2025-11-25"}}"#.into(),
            false,
        ),
        (
            "http200-valid-json",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25"}}"#.into(),
            true,
        ),
        (
            "http200-valid-sse",
            "text/event-stream",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\"}}\n\n".into(),
            true,
        ),
        (
            "http200-sse-jsonrpc-error",
            "text/event-stream",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32000}}\n\n".into(),
            false,
        ),
        (
            "http200-oversize-over-64kib",
            "application/json",
            oversize_json,
            false,
        ),
    ];

    for (label, ct, payload, expected_ok) in cases {
        let (port, hits) = spawn_strict_mcp_mock_custom("200 OK", ct, payload).await;
        let cfg = build_config(
            home,
            "",
            &format!("http://127.0.0.1:{port}/mcp"),
            "",
            "/nonexistent/lark",
            "/nonexistent/gh",
            true,
        );
        let ctx = TaskContext {
            assistant_home: home.to_path_buf(),
            config: cfg,
            store: Arc::clone(&store),
            llm: None,
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: true,
            now: Local.with_ymd_and_hms(2026, 12, 20, 17, 0, 0).unwrap(),
            force_digest: false,
        };
        run_hourly_health_check(&ctx).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1, "case '{label}'");
        let h: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
        assert_eq!(
            h.checks.wechat_mcp_ok, expected_ok,
            "case '{label}' expected wechat_mcp_ok={expected_ok}"
        );
    }
}

#[tokio::test]
async fn test8_tcc_whatsapp_probe_uses_workbench_helper_and_rejects_symlink_fallback() {
    let tmp = TempDir::new("wa-helper-symlink");
    let home = tmp.path();
    let bin_dir = home.join("mock_bin");
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    let wa_path = home.join("fixtures/ChatStorage.sqlite");
    fs::create_dir_all(wa_path.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&wa_path).unwrap();
        conn.execute_batch("CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY);")
            .unwrap();
    }
    let wa_symlink = home.join("fixtures/ChatStorage.link.sqlite");
    std::os::unix::fs::symlink(&wa_path, &wa_symlink).unwrap();

    // 1. Direct fallback (missing helper): symlink MUST be rejected while real regular SQLite file passes.
    let cfg_sym = build_config(
        home,
        wa_symlink.to_str().unwrap(),
        "",
        "",
        "/nonexistent/lark",
        "/nonexistent/gh",
        true,
    );
    let ctx_sym = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg_sym,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 18, 0, 0).unwrap(),
        force_digest: false,
    };
    run_hourly_health_check(&ctx_sym).await.unwrap();
    let h_sym: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(
        !h_sym.checks.tcc_whatsapp_ok,
        "direct fallback must reject symlink to SQLite DB"
    );

    // 2. Strict mock `workbench-helper` returning {"ok": true} -> tcc_whatsapp_ok == true.
    let helper_log = home.join("helper_calls.log");
    let make_helper = |name: &str, exit_code: i32, payload: &str| {
        let body = format!(
            r#"#!/usr/bin/env python3
import sys
expected = ["whatsapp-read", "--db", {db:?}, "--after-pk", "0", "--sessions-only"]
if sys.argv[1:] != expected:
    sys.stderr.write(f"unexpected workbench-helper argv: {{sys.argv[1:]}}\n")
    sys.exit(2)
with open({log:?}, "a") as fh:
    fh.write({name:?} + "\n")
sys.stdout.write({payload:?})
sys.exit({exit_code})
"#,
            db = wa_path.to_str().unwrap(),
            log = helper_log.to_str().unwrap(),
        );
        write_exec_script(&bin_dir, name, &body)
    };

    let helper_ok = make_helper(
        "workbench-helper-ok",
        0,
        r#"{"ok":true,"error_code":null,"sessions":[]}"#,
    );
    let mut cfg_ok = (*build_config(
        home,
        wa_path.to_str().unwrap(),
        "",
        "",
        "/nonexistent/lark",
        "/nonexistent/gh",
        true,
    ))
    .clone();
    cfg_ok.channels.integrations.swift_helper_bin = helper_ok.to_str().unwrap().to_owned();
    let ctx_ok = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg_ok),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 18, 5, 0).unwrap(),
        force_digest: false,
    };
    run_hourly_health_check(&ctx_ok).await.unwrap();
    let h_ok: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(h_ok.checks.tcc_whatsapp_ok);

    // 3. Strict mock `workbench-helper` returning {"ok": false, "error_code": "tcc_denied"}
    //    MUST report false (never silently fall back to direct file read!).
    let helper_denied = make_helper(
        "workbench-helper-denied",
        0,
        r#"{"ok":false,"error_code":"tcc_denied"}"#,
    );
    let mut cfg_denied = (*build_config(
        home,
        wa_path.to_str().unwrap(),
        "",
        "",
        "/nonexistent/lark",
        "/nonexistent/gh",
        true,
    ))
    .clone();
    cfg_denied.channels.integrations.swift_helper_bin = helper_denied.to_str().unwrap().to_owned();
    let ctx_denied = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg_denied),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 18, 10, 0).unwrap(),
        force_digest: false,
    };
    run_hourly_health_check(&ctx_denied).await.unwrap();
    let h_denied: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(
        !h_denied.checks.tcc_whatsapp_ok,
        "tcc_denied from workbench-helper must report false without direct fallback"
    );

    let logged = fs::read_to_string(&helper_log).unwrap();
    assert!(logged.contains("workbench-helper-ok"));
    assert!(logged.contains("workbench-helper-denied"));

    // 4. Existing non-executable helper path MUST fail closed (not silently fall back).
    let nonexec_helper = bin_dir.join("workbench-helper-nonexec");
    fs::write(&nonexec_helper, "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(&nonexec_helper, Permissions::from_mode(0o644)).unwrap();
    let mut cfg_nonexec = (*build_config(
        home,
        wa_path.to_str().unwrap(),
        "",
        "",
        "/nonexistent/lark",
        "/nonexistent/gh",
        true,
    ))
    .clone();
    cfg_nonexec.channels.integrations.swift_helper_bin =
        nonexec_helper.to_str().unwrap().to_owned();
    let ctx_nonexec = TaskContext {
        assistant_home: home.to_path_buf(),
        config: Arc::new(cfg_nonexec),
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 18, 15, 0).unwrap(),
        force_digest: false,
    };
    run_hourly_health_check(&ctx_nonexec).await.unwrap();
    let h_nonexec: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(!h_nonexec.checks.tcc_whatsapp_ok);
}

#[tokio::test]
async fn test9_db_integrity_error_persists_false_in_health_json_without_bailing() {
    let tmp = TempDir::new("db-integrity-err");
    let home = tmp.path();
    let store = Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap()));

    // First run healthy check so health.json explicitly starts with db_integrity_ok = true.
    let cfg_dry = build_config(
        home,
        "",
        "",
        "",
        "/nonexistent/lark",
        "/nonexistent/gh",
        true,
    );
    let ctx_ok = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg_dry,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 19, 0, 0).unwrap(),
        force_digest: false,
    };
    run_hourly_health_check(&ctx_ok).await.unwrap();
    let h_before: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(h_before.checks.db_integrity_ok);

    // Drop events_fts so `store.check_integrity()` returns `Err(...)`.
    {
        let s = store.lock().await;
        s.connection()
            .execute_batch("DROP TABLE events_fts;")
            .unwrap();
        assert!(
            s.check_integrity().is_err(),
            "check_integrity must return Err after dropping events_fts"
        );
    }

    // Live mode (`dry_run = false`) must still persist `db_integrity_ok = false` without bailing
    // and must NOT create a corrupted daily backup.
    let cfg_live = build_config(
        home,
        "",
        "",
        "",
        "/nonexistent/lark",
        "/nonexistent/gh",
        false,
    );
    let ctx_err = TaskContext {
        assistant_home: home.to_path_buf(),
        config: cfg_live,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 19, 5, 0).unwrap(),
        force_digest: false,
    };
    let warnings = run_hourly_health_check(&ctx_err).await.unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("DB/FTS5 integrity check errored:")),
        "expected integrity errored warning, got: {warnings:?}"
    );
    let h_after: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(
        !h_after.checks.db_integrity_ok,
        "health.json must persist db_integrity_ok = false when check_integrity() errors"
    );
    assert!(
        !home.join("backups/assistant_2026-12-20.db").exists(),
        "must not write a daily backup when DB integrity check errored"
    );
}
