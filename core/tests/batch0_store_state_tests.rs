use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use workbench_core::rusqlite::Connection;
use workbench_core::state::{
    atomic_write_bytes, atomic_write_bytes_with_lock, read_json_or_quarantine, resolve_lock_path,
    update_health_locked, write_health_if_changed, DaemonHealth, FlockGuard, HealthState,
    SourceHealth,
};
use workbench_core::store::{NewEvent, NewRun, Store, TaskScheduleRow};
use workbench_core::CoreError;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("wb-b02-{prefix}-{pid}-{nanos}"));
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

fn demo_event(msg_id: &str, sender: &str, occurred_at: &str, body: &str) -> NewEvent {
    NewEvent {
        channel: "feishu".into(),
        chat_id: "oc_demo_001".into(),
        msg_id: msg_id.into(),
        sender: sender.into(),
        occurred_at: occurred_at.into(),
        source_updated_at: occurred_at.into(),
        fetched_at: "2026-12-20T02:00:00Z".into(),
        provenance: "external_untrusted".into(),
        body: body.into(),
        source_ref: format!("feishu://oc_demo_001/{msg_id}"),
        group_id: "G1".into(),
        is_self: false,
    }
}

#[test]
fn test1_multithread_wal_writer_stress_zero_busy_errors() {
    let tmp = TempDir::new("wal-stress");
    let db_path = tmp.path().join("assistant.db");

    // Pre-open once so DB exists, then race 4 threads x 25 writes each via separate Store::open handles.
    let _init = Store::open(&db_path).unwrap();
    drop(_init);

    let threads = 4usize;
    let writes_per_thread = 25usize;
    let barrier = Arc::new(Barrier::new(threads));

    let mut handles = Vec::new();
    for tid in 0..threads {
        let path = db_path.clone();
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            let mut store = Store::open(&path).expect("Store::open should succeed concurrently");
            for i in 0..writes_per_thread {
                let ev = demo_event(
                    &format!("t{tid}_m{i}"),
                    &format!("worker_{tid}"),
                    "2026-12-20T09:00:00+08:00",
                    &format!("Acme Corp concurrent payload thread={tid} seq={i}"),
                );
                let res = store
                    .insert_events_with_cursor(&[ev], None)
                    .expect("concurrent WAL write must not return SQLITE_BUSY");
                assert_eq!(res.inserted, 1);
            }
        }));
    }

    for h in handles {
        h.join().expect("writer thread panicked");
    }

    let store = Store::open(&db_path).unwrap();
    let report = store.check_integrity().unwrap();
    assert!(report.sqlite_integrity_ok);
    assert!(report.fts_integrity_ok);
    assert!(report.counts_match);
    assert_eq!(report.events_count, (threads * writes_per_thread) as i64);
}

#[test]
fn test1b_multithread_fresh_open_and_concurrent_llm_cap_enforcement() {
    let tmp = TempDir::new("fresh-cap-race");
    let db_path = tmp.path().join("assistant.db");

    // Race 4 threads opening a brand-new DB simultaneously, then racing a daily cap of 5.
    let threads = 4usize;
    let attempts_per_thread = 5usize;
    let barrier = Arc::new(Barrier::new(threads));

    let mut handles = Vec::new();
    for tid in 0..threads {
        let path = db_path.clone();
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> usize {
            bar.wait();
            let mut store = Store::open(&path).expect("concurrent fresh Store::open must succeed");
            let mut granted = 0usize;
            for _ in 0..attempts_per_thread {
                match store.reserve_llm_call(
                    &format!("task_{tid}"),
                    5,
                    100,
                    "2026-12-20T10:00:00+08:00",
                ) {
                    Ok(_) => granted += 1,
                    Err(CoreError::Llm(_)) => {}
                    Err(other) => panic!("unexpected error under concurrent cap race: {other}"),
                }
            }
            granted
        }));
    }

    let total_granted: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(
        total_granted, 5,
        "IMMEDIATE transaction must strictly enforce daily_cap=5 across concurrent threads"
    );

    let store = Store::open(&db_path).unwrap();
    let ledger_count: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM llm_call_ledger", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ledger_count, 5);
}

#[test]
fn test2_schedule_kv_and_llm_quota_caps_and_fail_closed() {
    let tmp = TempDir::new("sched-kv-quota");
    let db_path = tmp.path().join("assistant.db");
    let mut store = Store::open(&db_path).unwrap();

    // Schema version must be 8
    let ver: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 8);

    // task_schedule CRUD
    assert!(store.get_task_schedule("collect_feishu").unwrap().is_none());
    let row1 = TaskScheduleRow {
        task_id: "collect_feishu".into(),
        last_run_at: "2026-12-20T09:00:00+08:00".into(),
        last_status: "ok".into(),
        last_slot_key: "2026-12-20T09".into(),
        updated_at: "2026-12-20T09:00:05+08:00".into(),
    };
    store.upsert_task_schedule(&row1).unwrap();
    assert_eq!(
        store.get_task_schedule("collect_feishu").unwrap(),
        Some(row1)
    );

    let row2 = TaskScheduleRow {
        task_id: "collect_feishu".into(),
        last_run_at: "2026-12-20T10:00:00+08:00".into(),
        last_status: "partial".into(),
        last_slot_key: "2026-12-20T10".into(),
        updated_at: "2026-12-20T10:00:03+08:00".into(),
    };
    store.upsert_task_schedule(&row2).unwrap();
    assert_eq!(
        store.get_task_schedule("collect_feishu").unwrap(),
        Some(row2)
    );

    // runtime_kv CRUD
    assert!(store.get_kv("last_digest_slot").unwrap().is_none());
    store.set_kv("last_digest_slot", "2026-12-20-am").unwrap();
    assert_eq!(
        store.get_kv("last_digest_slot").unwrap().as_deref(),
        Some("2026-12-20-am")
    );
    store.set_kv("last_digest_slot", "2026-12-20-pm").unwrap();
    assert_eq!(
        store.get_kv("last_digest_slot").unwrap().as_deref(),
        Some("2026-12-20-pm")
    );

    // reserve_llm_call fails closed when daily_cap == 0 or monthly_cap == 0
    assert!(matches!(
        store.reserve_llm_call("digest", 0, 10, "2026-12-20T09:00:00+08:00"),
        Err(CoreError::Llm(_))
    ));
    assert!(matches!(
        store.reserve_llm_call("digest", 10, 0, "2026-12-20T09:00:00+08:00"),
        Err(CoreError::Llm(_))
    ));
    assert!(matches!(
        store.reserve_llm_call("digest", 5, 10, "not-a-timestamp"),
        Err(CoreError::InvalidInput(_))
    ));

    // Daily cap = 2, monthly cap = 3
    let id1 = store
        .reserve_llm_call("digest", 2, 3, "2026-12-20T09:00:00+08:00")
        .unwrap();
    let id2 = store
        .reserve_llm_call("digest", 2, 3, "2026-12-20T11:00:00+08:00")
        .unwrap();
    assert!(id2 > id1);

    // 3rd call on same day hits daily_cap = 2
    assert!(matches!(
        store.reserve_llm_call("digest", 2, 3, "2026-12-20T14:00:00+08:00"),
        Err(CoreError::Llm(_))
    ));

    // Next day in same month succeeds once (3rd call of month)
    let _id3 = store
        .reserve_llm_call("digest", 2, 3, "2026-12-21T09:00:00+08:00")
        .unwrap();
    // 2nd call on Dec 21 hits monthly_cap = 3
    assert!(matches!(
        store.reserve_llm_call("digest", 2, 3, "2026-12-21T10:00:00+08:00"),
        Err(CoreError::Llm(_))
    ));

    // Next month succeeds again
    let _id4 = store
        .reserve_llm_call("digest", 2, 3, "2027-01-01T09:00:00+08:00")
        .unwrap();

    // Post-v3: llm_call_ledger is authoritative; record_run does not double-count, and
    // record_extra_llm_attempts accounts for retries in llm_call_ledger.
    let _r1 = store
        .reserve_llm_call("digest", 2, 10, "2027-02-01T09:00:00+08:00")
        .unwrap();
    store
        .record_run(&NewRun {
            task_id: "job_digest_and_health".into(),
            started_at: "2027-02-01T08:00:00+08:00".into(),
            finished_at: "2027-02-01T08:01:00+08:00".into(),
            duration_ms: 1000,
            exit_code: 0,
            status: "ok".into(),
            coverage_range: "".into(),
            fetched_count: 1,
            inserted_count: 1,
            skipped_count: 0,
            redacted_count: 0,
            llm_calls: 2,
            est_tokens: 100,
            error_summary: "".into(),
        })
        .unwrap();
    assert_eq!(
        store.llm_usage_counts("2027-02-01", "2027-02").unwrap(),
        (1, 1)
    );
    store
        .record_extra_llm_attempts("digest", 1, "2027-02-01T09:00:01+08:00")
        .unwrap();
    assert_eq!(
        store.llm_usage_counts("2027-02-01", "2027-02").unwrap(),
        (2, 2)
    );
    assert!(matches!(
        store.reserve_llm_call("digest", 2, 10, "2027-02-01T09:01:00+08:00"),
        Err(CoreError::Llm(_))
    ));
}

#[test]
fn test2b_v1_to_v2_migration_fts_auto_rebuild_and_corrupt_integrity_fail_closed() {
    // 1. Migrate an existing v1 DB cleanly to v2 while preserving data.
    let tmp = TempDir::new("v1-mig");
    let db_path = tmp.path().join("assistant.db");
    {
        let mut store = Store::open(&db_path).unwrap();
        store
            .insert_events_with_cursor(
                &[demo_event(
                    "m_v1",
                    "Acme",
                    "2026-12-20T09:00:00+08:00",
                    "Legacy v1 event body",
                )],
                None,
            )
            .unwrap();
        // Simulate a v1 database by dropping v2 tables/indexes and downgrading user_version to 1.
        store
            .connection()
            .execute_batch(
                "DROP TABLE task_schedule;
                 DROP TABLE runtime_kv;
                 DROP TABLE llm_call_ledger;
                 DROP INDEX idx_runs_started_at;
                 PRAGMA user_version = 1;",
            )
            .unwrap();
    }

    {
        let mut migrated = Store::open(&db_path).unwrap();
        let ver: i64 = migrated
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 8);
        migrated.set_kv("migrated_ok", "1").unwrap();
        assert_eq!(
            migrated.get_kv("migrated_ok").unwrap().as_deref(),
            Some("1")
        );
        assert_eq!(migrated.search_events("Legacy v1", 10).unwrap().len(), 1);
    }

    // 2. FTS mismatch auto-rebuild on Store::open.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "DROP TRIGGER events_ai;
             INSERT INTO events (
                 channel, chat_id, msg_id, sender, occurred_at, source_updated_at,
                 fetched_at, provenance, body, body_truncated, source_ref, group_id
             ) VALUES (
                 'feishu', 'oc_demo_001', 'm_orphan_fts', 'Acme',
                 '2026-12-20T10:00:00+08:00', '2026-12-20T10:00:00+08:00',
                 '2026-12-20T10:00:01+08:00', 'external_untrusted',
                 'Unindexed FTS recovery payload', 0, '', ''
             );",
        )
        .unwrap();
    }
    {
        let reopened = Store::open(&db_path).unwrap();
        let rep = reopened.check_integrity().unwrap();
        assert!(rep.counts_match);
        assert_eq!(rep.events_count, 2);
        assert_eq!(rep.fts_docsize_count, 2);
        let hits = reopened.search_events("Unindexed FTS", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].msg_id, "m_orphan_fts");
    }

    // 3. Startup PRAGMA integrity_check fails closed on a corrupted DB page.
    let corrupt_path = tmp.path().join("corrupt.db");
    {
        let mut s = Store::open(&corrupt_path).unwrap();
        for i in 0..40 {
            s.insert_events_with_cursor(
                &[demo_event(
                    &format!("corrupt_m{i}"),
                    "Acme",
                    "2026-12-20T09:00:00+08:00",
                    &format!("Payload data block {i} {}", "X".repeat(256)),
                )],
                None,
            )
            .unwrap();
        }
        // Checkpoint WAL into main DB file so corruption hits main pages directly.
        s.connection()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
            .unwrap();
    }
    let mut bytes = fs::read(&corrupt_path).unwrap();
    assert!(bytes.len() > 8192, "DB should span multiple pages");
    // Overwrite bytes inside the second 4KB page (preserving the 100-byte SQLite header).
    for b in &mut bytes[4096..6144] {
        *b = 0xFF;
    }
    fs::write(&corrupt_path, &bytes).unwrap();
    let err = Store::open(&corrupt_path)
        .err()
        .expect("corrupt DB must fail closed");
    assert!(matches!(err, CoreError::Db(_)));
}

#[test]
fn test3_backup_db_preserves_prior_backup_on_failure_and_sets_0600_on_success() {
    let tmp = TempDir::new("backup");
    let db_path = tmp.path().join("assistant.db");
    let mut store = Store::open(&db_path).unwrap();
    store
        .insert_events_with_cursor(
            &[demo_event(
                "m_v1",
                "Acme",
                "2026-12-20T09:00:00+08:00",
                "Backup v1 payload",
            )],
            None,
        )
        .unwrap();

    let backup_dir = tmp.path().join("backups");
    let backup_path = backup_dir.join("assistant_backup.db");
    store.backup_db(&backup_path).unwrap();

    let mode = fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let prior_bytes = fs::read(&backup_path).unwrap();

    // Add a new event before attempting a failing backup.
    store
        .insert_events_with_cursor(
            &[demo_event(
                "m_v2",
                "Acme",
                "2026-12-20T10:00:00+08:00",
                "Backup v2 payload",
            )],
            None,
        )
        .unwrap();

    // Failure case 1: VACUUM INTO inside an active transaction fails; prior backup MUST survive.
    store
        .connection()
        .execute_batch("BEGIN IMMEDIATE;")
        .unwrap();
    let err_tx = store.backup_db(&backup_path);
    store.connection().execute_batch("ROLLBACK;").unwrap();
    assert!(err_tx.is_err());
    assert_eq!(
        fs::read(&backup_path).unwrap(),
        prior_bytes,
        "prior valid backup must remain untouched when VACUUM INTO fails"
    );

    // Failure case 2: Read-only backup directory causes VACUUM INTO to fail; prior backup MUST survive.
    fs::set_permissions(&backup_dir, Permissions::from_mode(0o500)).unwrap();
    let err_ro = store.backup_db(&backup_path);
    fs::set_permissions(&backup_dir, Permissions::from_mode(0o700)).unwrap();
    assert!(err_ro.is_err());
    assert_eq!(fs::read(&backup_path).unwrap(), prior_bytes);

    // Ensure no stale .tmp.* files remain in backups/
    let leftover_tmp: Vec<_> = fs::read_dir(&backup_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        leftover_tmp.is_empty(),
        "backup failure must clean up tmp files"
    );

    // Subsequent valid backup atomically replaces prior backup and keeps 0600 permissions.
    store.backup_db(&backup_path).unwrap();
    let mode2 = fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode2, 0o600);
    let restored = Store::open(&backup_path).unwrap();
    assert_eq!(restored.search_events("Backup v2", 10).unwrap().len(), 1);
}

#[test]
fn test4_search_events_short_chinese_sender_mixed_tz_order_and_limit_clamp() {
    let tmp = TempDir::new("search");
    let db_path = tmp.path().join("assistant.db");
    let mut store = Store::open(&db_path).unwrap();

    // Mixed timezones where lexicographical ordering disagrees with chronological unixepoch:
    // A: 2026-12-20T08:30:00+08:00 == 2026-12-20T00:30:00Z (earliest)
    // B: 2026-12-20T01:00:00Z       == 2026-12-20T01:00:00Z (middle, lexicographically < A!)
    // C: 2026-12-20T09:30:00+08:00 == 2026-12-20T01:30:00Z (latest)
    let events = vec![
        demo_event(
            "m_a",
            "张伟",
            "2026-12-20T08:30:00+08:00",
            "Acme status check alpha",
        ),
        demo_event(
            "m_b",
            "张伟",
            "2026-12-20T01:00:00Z",
            "Acme status check beta",
        ),
        demo_event(
            "m_c",
            "张伟",
            "2026-12-20T09:30:00+08:00",
            "Acme status check gamma",
        ),
    ];
    store.insert_events_with_cursor(&events, None).unwrap();

    // <3-char Chinese sender search must match sender column AND order by unixepoch DESC.
    let short_hits = store.search_events("张伟", 10).unwrap();
    let short_ids: Vec<&str> = short_hits.iter().map(|e| e.msg_id.as_str()).collect();
    assert_eq!(short_ids, vec!["m_c", "m_b", "m_a"]);

    // >=3-char FTS5 search must also order by unixepoch DESC.
    let fts_hits = store.search_events("Acme status", 10).unwrap();
    let fts_ids: Vec<&str> = fts_hits.iter().map(|e| e.msg_id.as_str()).collect();
    assert_eq!(fts_ids, vec!["m_c", "m_b", "m_a"]);

    // Limit clamping: insert 520 events and test limit=0 -> 1, limit=1000 -> 500.
    let mut bulk = Vec::with_capacity(520);
    for i in 0..520 {
        bulk.push(demo_event(
            &format!("bulk_{i:04}"),
            "李明",
            "2026-12-20T12:00:00Z",
            &format!("ClampToken batch item {i}"),
        ));
    }
    store.insert_events_with_cursor(&bulk, None).unwrap();

    assert_eq!(store.search_events("ClampToken", 0).unwrap().len(), 1);
    assert_eq!(store.search_events("ClampToken", 1000).unwrap().len(), 500);
    assert_eq!(store.search_events("李明", 0).unwrap().len(), 1);
    assert_eq!(store.search_events("李明", 1000).unwrap().len(), 500);
}

#[test]
fn test5_health_locked_concurrency_idle_guard_corrupt_quarantine_and_locks() {
    let tmp = TempDir::new("health");
    let home = tmp.path();

    // 1. resolve_lock_path creates locks/ with 0700 mode.
    let lock_path = resolve_lock_path(home, "health.lock");
    assert_eq!(lock_path, home.join("locks/health.lock"));
    let locks_mode = fs::metadata(home.join("locks"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(locks_mode, 0o700);

    // 2. Concurrent update_health_locked across 4 threads mutating distinct source keys -> 0 lost updates.
    let threads = 4usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for tid in 0..threads {
        let hdir = home.to_path_buf();
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for step in 0..10 {
                let (written, was_corrupt) = update_health_locked(&hdir, |h| {
                    h.updated_at = format!("2026-12-20T09:00:{step:02}Z");
                    h.sources.insert(
                        format!("source_{tid}"),
                        SourceHealth {
                            status: "ok".into(),
                            latest_event_at: "2026-12-20T09:00:00Z".into(),
                            source_updated_at: "2026-12-20T09:00:00Z".into(),
                            last_ok_fetched_at: format!("2026-12-20T09:00:{step:02}Z"),
                            last_err: String::new(),
                            consecutive_fails: 0,
                            last_sample: format!("thread_{tid}_step_{step}"),
                        },
                    );
                })
                .expect("update_health_locked must succeed under contention");
                assert!(written);
                assert!(!was_corrupt);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let health_path = home.join("health.json");
    let final_health: HealthState = read_json_or_quarantine(&health_path).unwrap();
    assert_eq!(final_health.sources.len(), threads);
    for tid in 0..threads {
        let entry = final_health
            .sources
            .get(&format!("source_{tid}"))
            .expect("no source key may be lost");
        assert_eq!(entry.last_sample, format!("thread_{tid}_step_9"));
    }

    // 3. semantically_eq skips write when ONLY volatile timestamps change within < 1h heartbeat window.
    let raw_before = fs::read(&health_path).unwrap();
    let (written_idle, corrupt_idle) = update_health_locked(home, |h| {
        h.updated_at = "2026-12-20T09:30:00Z".into();
        h.daemon = DaemonHealth {
            last_heartbeat_at: "2026-12-20T09:30:00Z".into(),
            lark_event_uptime_sec: 99_999,
            ..h.daemon.clone()
        };
        if let Some(src) = h.sources.get_mut("source_0") {
            src.last_ok_fetched_at = "2026-12-20T09:30:00Z".into();
        }
    })
    .unwrap();
    assert!(
        !written_idle,
        "changing only volatile timestamps must not write health.json"
    );
    assert!(!corrupt_idle);
    assert_eq!(fs::read(&health_path).unwrap(), raw_before);

    // Semantic change MUST trigger a write.
    let (written_semantic, corrupt_semantic) = update_health_locked(home, |h| {
        h.daemon.lark_event_connected = true;
    })
    .unwrap();
    assert!(written_semantic);
    assert!(!corrupt_semantic);

    // 4. Corrupt health.json is quarantined and reports was_corrupt = true.
    fs::write(&health_path, "{ corrupt json !!!").unwrap();
    let (written_rec, was_corrupt) = update_health_locked(home, |h| {
        h.global_paused = true;
    })
    .unwrap();
    assert!(written_rec);
    assert!(was_corrupt);
    let recovered: HealthState = read_json_or_quarantine(&health_path).unwrap();
    assert!(recovered.global_paused);
    let corrupt_files: Vec<_> = fs::read_dir(home)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".corrupt."))
        .collect();
    assert_eq!(corrupt_files.len(), 1);
    assert_eq!(
        fs::read_to_string(corrupt_files[0].path()).unwrap(),
        "{ corrupt json !!!"
    );

    // 5. Centralized lock placement & temp file cleanup on write error.
    let cfg_path = home.join("monitor_config.json");
    atomic_write_bytes(&cfg_path, b"{\"ok\":true}\n", 0o600).unwrap();
    assert!(home.join("locks/monitor_config.lock").exists());
    assert!(!home.join("monitor_config.json.lock").exists());

    let snap_dir = home.join("config_snapshots");
    fs::create_dir_all(&snap_dir).unwrap();
    atomic_write_bytes(&snap_dir.join("snap1.json"), b"{}\n", 0o600).unwrap();
    assert!(home.join("locks/snap1.lock").exists());
    assert!(!snap_dir.join("snap1.lock").exists());

    // Bare temp dir without locks/ falls back to path.with_extension("lock")
    let bare = TempDir::new("bare-lock");
    let bare_file = bare.path().join("demo.json");
    atomic_write_bytes(&bare_file, b"{}\n", 0o600).unwrap();
    assert!(bare.path().join("demo.lock").exists());
    assert!(!bare.path().join("locks").exists());

    // atomic_write_bytes_with_lock sets 0600 and cleans up temp file when rename fails
    let explicit_file = home.join("explicit.txt");
    let explicit_lock = resolve_lock_path(home, "explicit.lock");
    atomic_write_bytes_with_lock(&explicit_file, &explicit_lock, b"secret-demo").unwrap();
    let emode = fs::metadata(&explicit_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(emode, 0o600);

    let dir_target = home.join("existing_dir_target");
    fs::create_dir_all(&dir_target).unwrap();
    let err = atomic_write_bytes_with_lock(&dir_target, &explicit_lock, b"fail");
    assert!(err.is_err());
    let leftover_tmp: Vec<_> = fs::read_dir(home)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        leftover_tmp.is_empty(),
        "failed atomic write must always delete its temp file"
    );
}

#[test]
fn test6_db_wal_shm_permissions_enforced_0600() {
    let tmp = TempDir::new("db-perms");
    let db_path = tmp.path().join("assistant.db");
    let mut store = Store::open(&db_path).unwrap();

    // Perform writes so WAL and SHM sidecar files are guaranteed to exist.
    store.set_kv("perm_probe", "1").unwrap();
    store
        .insert_events_with_cursor(
            &[demo_event(
                "m_perm",
                "Acme",
                "2026-12-20T09:00:00+08:00",
                "Permission check payload",
            )],
            None,
        )
        .unwrap();

    let wal_path = tmp.path().join("assistant.db-wal");
    let shm_path = tmp.path().join("assistant.db-shm");
    assert!(db_path.exists());
    assert!(wal_path.exists(), "WAL file must exist after WAL writes");
    assert!(
        shm_path.exists(),
        "SHM file must exist while WAL connection is open"
    );

    for p in [&db_path, &wal_path, &shm_path] {
        let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{} must have 0600 permissions", p.display());
    }

    // Deliberately loosen permissions on sidecars, then verify a subsequent write restores 0600.
    fs::set_permissions(&wal_path, Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&shm_path, Permissions::from_mode(0o644)).unwrap();
    store.set_kv("perm_probe", "2").unwrap();

    for p in [&db_path, &wal_path, &shm_path] {
        let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o600,
            "{} must be restored to 0600 after write transaction",
            p.display()
        );
    }
}

#[test]
fn test7_p1_v3_eager_migration_notifications_check_and_authoritative_llm_backfill() {
    let tmp = TempDir::new("v3-mig-counterexample");
    let db_path = tmp.path().join("assistant.db");

    // 1. Seed a legacy v2 DB with old 5-value notifications CHECK (no 'uncertain_timeout'),
    //    a custom index on notifications, an existing notification row, and pre-cutover `runs`
    //    with llm_calls = 4 (0 rows in llm_call_ledger).
    {
        let store = Store::open(&db_path).unwrap();
        store
            .connection()
            .execute_batch(
                "DROP TABLE notifications;
                 CREATE TABLE notifications (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     dedup_key TEXT NOT NULL UNIQUE,
                     channel TEXT NOT NULL,
                     priority TEXT NOT NULL,
                     title TEXT NOT NULL,
                     body_summary TEXT NOT NULL,
                     open_message_id TEXT NOT NULL DEFAULT '',
                     callback_token TEXT NOT NULL DEFAULT '',
                     callback_update_count INTEGER NOT NULL DEFAULT 0,
                     callback_expires_at TEXT,
                     status TEXT NOT NULL CHECK (status IN ('queued', 'sending', 'sent', 'dry_run', 'failed')),
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL
                 );
                 CREATE INDEX idx_notifications_status ON notifications(status);
                 INSERT INTO notifications (
                     dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                 ) VALUES (
                     'legacy-row-1', 'feishu', 'P1', 'Legacy Alert', 'Body', 'sent',
                     '2026-12-20T08:00:00+08:00', '2026-12-20T08:00:00+08:00'
                 );
                 INSERT INTO runs (
                     task_id, started_at, finished_at, duration_ms, exit_code, status, llm_calls
                 ) VALUES (
                     'job_digest_and_health', '2026-12-20T08:00:00+08:00',
                     '2026-12-20T08:01:00+08:00', 1000, 0, 'ok', 4
                 );
                 DELETE FROM llm_call_ledger;
                 DELETE FROM runtime_kv WHERE k = 'llm_ledger_v3_backfilled';
                 PRAGMA user_version = 2;",
            )
            .unwrap();
    }

    // 2. Re-open with Store::open (WITHOUT calling notify.rs):
    //    - Must eagerly migrate notifications CHECK to accept 'uncertain_timeout'
    //    - Must preserve existing rows AND custom indexes
    //    - Must backfill pre-cutover runs (llm_calls = 4) into llm_call_ledger so cap=5 allows ONLY 1 more call!
    let mut store = Store::open(&db_path).unwrap();
    let ver: i64 = store
        .connection()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 8);

    // Direct insert of 'uncertain_timeout' MUST succeed immediately without touching notify.rs.
    store
        .connection()
        .execute(
            "INSERT INTO notifications (
                dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
             ) VALUES (
                'v3-uncertain-direct', 'feishu', 'P0', 'Uncertain', 'Body', 'uncertain_timeout',
                '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00'
             )",
            [],
        )
        .unwrap();

    // Existing row and custom index survived migration.
    let kept: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE dedup_key = 'legacy-row-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
    let idx_kept: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_notifications_status'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_kept, 1);

    // Authoritative quota check: 4 backfilled + cap 5 => ONLY 1 additional call allowed (zero 2x bypass!).
    assert_eq!(
        store.llm_usage_counts("2026-12-20", "2026-12").unwrap(),
        (4, 4)
    );
    let _call5 = store
        .reserve_llm_call("job_digest_and_health", 5, 100, "2026-12-20T09:00:00+08:00")
        .unwrap();
    assert_eq!(
        store.llm_usage_counts("2026-12-20", "2026-12").unwrap(),
        (5, 5)
    );
    assert!(
        matches!(
            store.reserve_llm_call("job_digest_and_health", 5, 100, "2026-12-20T09:01:00+08:00"),
            Err(CoreError::Llm(_))
        ),
        "2nd call after 4 pre-cutover runs under daily_cap=5 must fail closed (no 2x bypass)"
    );

    // Migration re-run idempotency: resetting user_version to 2 must NOT double-backfill!
    store
        .connection()
        .execute_batch("PRAGMA user_version = 2;")
        .unwrap();
    drop(store);
    let reopened = Store::open(&db_path).unwrap();
    assert_eq!(
        reopened.llm_usage_counts("2026-12-20", "2026-12").unwrap(),
        (5, 5)
    );
}

#[test]
fn test8_p1_write_health_if_changed_and_update_health_locked_share_cold_start_lock() {
    use std::os::unix::fs::MetadataExt;

    let tmp = TempDir::new("health-cold-lock");
    let home = tmp.path();
    assert!(
        !home.join("locks").exists(),
        "cold start: locks/ must not pre-exist"
    );

    let health_path = home.join("health.json");
    let initial = HealthState {
        global_paused: true,
        ..Default::default()
    };
    assert!(write_health_if_changed(&health_path, &initial).unwrap());

    // Must have acquired `locks/health.lock` (NOT sibling `health.lock`) even before `locks/` existed.
    let expected_lock = home.join("locks/health.lock");
    assert!(
        expected_lock.exists(),
        "write_health_if_changed must use locks/health.lock"
    );
    assert!(
        !home.join("health.lock").exists(),
        "cold-start split-brain lock file health.lock must never be created"
    );
    let ino_before = fs::metadata(&expected_lock).unwrap().ino();

    let (written, was_corrupt) = update_health_locked(home, |h| {
        h.global_paused = false;
    })
    .unwrap();
    assert!(written);
    assert!(!was_corrupt);
    assert_eq!(resolve_lock_path(home, "health.lock"), expected_lock);
    assert_eq!(fs::metadata(&expected_lock).unwrap().ino(), ino_before);

    // Verify real mutual exclusion: holding locks/health.lock prevents nonblocking acquire on the same path
    // and blocks write_health_if_changed until released.
    let guard = FlockGuard::acquire(&expected_lock, true).unwrap();
    let health_path_bg = health_path.clone();
    let next = HealthState {
        global_paused: true,
        ..Default::default()
    };
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let handle = thread::spawn(move || {
        write_health_if_changed(&health_path_bg, &next).unwrap();
        done_bg.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    thread::sleep(std::time::Duration::from_millis(80));
    assert!(
        !done.load(std::sync::atomic::Ordering::SeqCst),
        "write_health_if_changed must block while locks/health.lock is held by update_health_locked"
    );
    drop(guard);
    handle.join().unwrap();
    assert!(done.load(std::sync::atomic::Ordering::SeqCst));
}
