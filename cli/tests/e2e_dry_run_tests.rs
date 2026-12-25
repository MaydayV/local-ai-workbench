#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use workbench_core::store::{NewEvent, NewRun, Store};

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
        let path = std::env::temp_dir().join(format!("wb-e2e-{prefix}-{nanos}-{seq}"));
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

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_assistant-core")
}

fn run_cli(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin_path())
        .env("ASSISTANT_HOME", home)
        .env_remove("LLM_API_KEY")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn e2e_init_eval_redact_health_and_local_queries() {
    let tmp = TempDir::new("cli-queries");
    let home = tmp.path();

    // 1. init --demo
    let init_out = run_cli(home, &["init", "--demo"]);
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(home.join("monitor_config.json").exists());
    assert!(home.join("entities.json").exists());
    assert!(home.join("logs").is_dir());
    let locks_mode = fs::metadata(home.join("locks"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(locks_mode, 0o700);
    let run_mode = fs::metadata(home.join("run")).unwrap().permissions().mode() & 0o777;
    assert_eq!(run_mode, 0o700);
    let db_path = home.join("assistant.db");
    assert!(db_path.exists());
    let db_mode = fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(db_mode, 0o600);

    // 2. eval --fixtures examples/eval
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let eval_dir = repo_root.join("examples/eval");
    let eval_out = run_cli(home, &["eval", "--fixtures", eval_dir.to_str().unwrap()]);
    assert!(
        eval_out.status.success(),
        "eval failed: {}",
        String::from_utf8_lossy(&eval_out.stderr)
    );
    let eval_json: serde_json::Value = serde_json::from_slice(&eval_out.stdout).unwrap();
    assert!(eval_json["total"].as_u64().unwrap() >= 16);
    assert_eq!(eval_json["failed"], 0);

    // 3. redact-test --text / --file --json
    let red_out = run_cli(
        home,
        &[
            "redact-test",
            "--text",
            "Call 13800138000 for PO#13800138000 and SK27",
            "--json",
        ],
    );
    assert!(red_out.status.success());
    let red_json: serde_json::Value = serde_json::from_slice(&red_out.stdout).unwrap();
    assert_eq!(red_json["total_replacements"], 1);
    let red_str = red_json["redacted"].as_str().unwrap();
    assert!(red_str.contains("[PHONE_1]"));
    assert!(red_str.contains("PO#13800138000"));
    assert!(red_str.contains("SK27"));

    let sample_file = home.join("redact_sample.txt");
    fs::write(&sample_file, "税号: 91310000MA1FL1234X 验证码 482910").unwrap();
    let red_file_out = run_cli(
        home,
        &[
            "redact-test",
            "--file",
            sample_file.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(red_file_out.status.success());
    let red_file_json: serde_json::Value = serde_json::from_slice(&red_file_out.stdout).unwrap();
    assert_eq!(red_file_json["total_replacements"], 2);

    // 4. health --json
    let health_out = run_cli(home, &["health", "--json"]);
    assert!(health_out.status.success());
    let health_json: serde_json::Value = serde_json::from_slice(&health_out.stdout).unwrap();
    assert_eq!(health_json["integrity"]["sqlite_integrity_ok"], true);
    assert_eq!(health_json["integrity"]["counts_match"], true);

    // 5. Seed DB rows & verify search, promises, issues, notifications, runs
    {
        let mut store = Store::open(&db_path).unwrap();
        store
            .insert_events_with_cursor(
                &[NewEvent {
                    channel: "wechat".into(),
                    chat_id: "oc_demo_001".into(),
                    msg_id: "e2e_m1".into(),
                    sender: "Tester".into(),
                    occurred_at: "2026-12-20T09:00:00+08:00".into(),
                    source_updated_at: "2026-12-20T09:00:00+08:00".into(),
                    fetched_at: "2026-12-20T09:00:01+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "SK-27 yield 99% confirmed".into(),
                    source_ref: "ref:e2e".into(),
                    group_id: "G1".into(),
                    is_self: false,
                }],
                None,
            )
            .unwrap();
        store
            .insert_promise(
                "outbound",
                "Deliver SK-27 firmware",
                "Acme Corp",
                "me",
                "2026-12-22",
                "ref:p1",
            )
            .unwrap();
        store
            .upsert_recurring_issue(
                "hardware",
                "SK-27",
                "Boot delay",
                "Updated bootloader",
                "2026-12-20T09:00:00+08:00",
            )
            .unwrap();
        store
            .record_run(&NewRun {
                task_id: "collect_wechat".into(),
                started_at: "2026-12-20T09:00:00+08:00".into(),
                finished_at: "2026-12-20T09:00:01+08:00".into(),
                duration_ms: 1000,
                exit_code: 0,
                status: "ok".into(),
                coverage_range: String::new(),
                fetched_count: 1,
                inserted_count: 1,
                skipped_count: 0,
                redacted_count: 0,
                llm_calls: 0,
                est_tokens: 0,
                error_summary: String::new(),
            })
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                 ) VALUES ('e2e-n1', 'wechat', 'P1', 'Sample title', 'Sample body', 'dry_run', '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00')",
                [],
            )
            .unwrap();
    }

    let search_fts = run_cli(home, &["search", "SK-27", "--json"]);
    assert!(search_fts.status.success());
    let fts_rows: serde_json::Value = serde_json::from_slice(&search_fts.stdout).unwrap();
    assert_eq!(fts_rows.as_array().unwrap().len(), 1);

    let search_like = run_cli(home, &["search", "%", "--json"]);
    assert!(search_like.status.success());
    let like_rows: serde_json::Value = serde_json::from_slice(&search_like.stdout).unwrap();
    assert_eq!(like_rows.as_array().unwrap().len(), 1);

    let prom_out = run_cli(home, &["promises", "--json"]);
    assert!(prom_out.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&prom_out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let iss_out = run_cli(home, &["issues", "--json"]);
    assert!(iss_out.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&iss_out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let notif_out = run_cli(home, &["notifications", "--json"]);
    assert!(notif_out.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&notif_out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let runs_out = run_cli(home, &["runs", "--json"]);
    assert!(runs_out.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&runs_out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn e2e_dry_run_tick_single_pass_catchup_and_flood_merge() {
    let tmp = TempDir::new("cli-tick");
    let home = tmp.path();

    assert!(run_cli(home, &["init", "--demo"]).status.success());

    // Ensure notify_window is open 24/7 for deterministic test execution at any hour.
    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["global"]["notify_window"] = serde_json::json!("00:00-23:59");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // Seed 55 due pending_queue items
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let conn = store.connection();
        for i in 0..55 {
            let key = format!("tick-flood-{i:03}");
            conn.execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                 ) VALUES (?1, 'wechat', 'P2', ?2, 'Body', 'queued', '2026-12-20T01:00:00+00:00', '2026-12-20T01:00:00+00:00')",
                workbench_core::rusqlite::params![key, format!("Queued msg {i} 13800138000")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pending_queue (
                    dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at
                 ) VALUES (?1, 'P2', ?2, '{\"body_summary\":\"Body\"}', '2020-01-01T00:00:00+00:00', 'queued', '2026-12-20T01:00:00+00:00', '2026-12-20T01:00:00+00:00')",
                workbench_core::rusqlite::params![key, format!("Queued msg {i} 13800138000")],
            )
            .unwrap();
        }
    }

    let tick_out = run_cli(home, &["--dry-run", "tick"]);
    assert!(
        tick_out.status.success(),
        "tick failed: {}",
        String::from_utf8_lossy(&tick_out.stderr)
    );
    let tick_json: serde_json::Value = serde_json::from_slice(&tick_out.stdout).unwrap();
    assert_eq!(tick_json["paused"], false);
    assert_eq!(tick_json["flushed_pending"], 55);
    assert_eq!(tick_json["flood_collapsed"], true);
    assert_eq!(tick_json["failed_tasks"], 0);

    let outcomes = tick_json["outcomes"].as_array().unwrap();
    assert!(
        outcomes
            .iter()
            .any(|o| o["task_id"] == "JobDigestAndHealth"),
        "expected job_digest_and_health in tick outcomes: {outcomes:?}"
    );

    let flood_files: Vec<_> = fs::read_dir(home.join("daily"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("flood_dry_run_") || name.starts_with("flood_")
        })
        .collect();
    assert_eq!(flood_files.len(), 1);
    let flood_content = fs::read_to_string(flood_files[0].path()).unwrap();
    assert!(!flood_content.contains("13800138000"));
    // Dry-run tick must never overwrite live daily/YYYY-MM-DD.md or create production DB backups.
    let today_live = home
        .join("daily")
        .join(format!("{}.md", chrono::Local::now().format("%Y-%m-%d")));
    assert!(!today_live.exists());
    let today_backup = home.join("backups").join(format!(
        "assistant_{}.db",
        chrono::Local::now().format("%Y-%m-%d")
    ));
    assert!(!today_backup.exists());
}

#[tokio::test]
async fn e2e_daemon_unix_ipc_socket_status_pause_resume_reload_and_clean_shutdown() {
    let tmp = TempDir::new("cli-daemon");
    let home = tmp.path();

    assert!(run_cli(home, &["init", "--demo"]).status.success());

    let mut child = Command::new(bin_path())
        .env("ASSISTANT_HOME", home)
        .args(["--dry-run", "daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let sock_path = home.join("run/ipc.sock");
    let mut ready = false;
    for _ in 0..50 {
        if sock_path.exists() {
            ready = true;
            break;
        }
        if let Ok(Some(st)) = child.try_wait() {
            panic!("daemon exited prematurely with {st}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "ipc.sock did not appear in time");

    let run_mode = fs::metadata(home.join("run")).unwrap().permissions().mode() & 0o777;
    assert_eq!(run_mode, 0o700, "run dir must be 0700");
    let mut sock_mode = 0;
    for _ in 0..20 {
        sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        if sock_mode == 0o600 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(sock_mode, 0o600, "ipc.sock must be 0600");

    let stream = UnixStream::connect(&sock_path).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    async fn send_cmd(
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
        req: serde_json::Value,
    ) -> serde_json::Value {
        let mut s = serde_json::to_string(&req).unwrap();
        s.push('\n');
        writer.write_all(s.as_bytes()).await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    let r1 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"1","cmd":"status"}),
    )
    .await;
    assert_eq!(r1["ok"], true);
    assert_eq!(r1["data"]["paused"], false);

    let r2 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"2","cmd":"pause"}),
    )
    .await;
    assert_eq!(r2["ok"], true);
    assert_eq!(r2["data"]["paused"], true);

    let r3 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"3","cmd":"status"}),
    )
    .await;
    assert_eq!(r3["ok"], true);
    assert_eq!(r3["data"]["paused"], true);

    let r4 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"4","cmd":"resume"}),
    )
    .await;
    assert_eq!(r4["ok"], true);
    assert_eq!(r4["data"]["paused"], false);

    let r5 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"5","cmd":"reload"}),
    )
    .await;
    assert_eq!(r5["ok"], true);
    assert_eq!(r5["data"]["reloaded"], true);

    let r6 = send_cmd(
        &mut writer,
        &mut lines,
        serde_json::json!({"id":"6","cmd":"unknown_cmd"}),
    )
    .await;
    assert_eq!(r6["ok"], false);

    drop(writer);
    drop(lines);

    // Send SIGTERM for graceful shutdown
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();

    let mut exited = false;
    for _ in 0..30 {
        if let Ok(Some(status)) = child.try_wait() {
            assert!(status.success(), "daemon shutdown status: {status}");
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
        panic!("daemon did not exit cleanly after SIGTERM");
    }

    assert!(
        !sock_path.exists(),
        "ipc.sock should be removed on clean shutdown"
    );
}
