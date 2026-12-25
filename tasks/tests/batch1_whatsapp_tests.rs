#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::rusqlite::Connection;
use workbench_core::store::{CursorRow, Store};
use workbench_core::CoreError;
use workbench_tasks::{collect_whatsapp, TaskContext};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        let path = std::env::temp_dir().join(format!("wb-b1-wa-{prefix}-{nanos}-{seq}"));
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

fn make_config_json(
    helper_bin: &Path,
    db_path: &str,
    whitelist_jids: &[&str],
    max_batch_rows: u32,
    global_dry: bool,
    task_dry: bool,
) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "allow_hard_p0_night": false,
            "flood_threshold_msgs": 50,
            "flood_threshold_hours": 6,
            "max_concurrent_tasks": 2,
            "redact_outbound": true,
            "dry_run": global_dry
        },
        "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini",
            "task_models": {},
            "daily_call_cap": 100,
            "monthly_call_cap": 2000,
            "max_response_bytes": 1048576,
            "timeout_sec": 10,
            "allow_insecure_local_test": false
        },
        "tasks": {
            "collect_whatsapp": {
                "enabled": true,
                "interval_sec": 900,
                "timeout_sec": 60,
                "dry_run": task_dry
            }
        },
        "channels": {
            "whatsapp": {
                "db_path": db_path,
                "whitelist_jids": whitelist_jids,
                "max_batch_rows": max_batch_rows
            },
            "integrations": {
                "swift_helper_bin": helper_bin.to_str().unwrap()
            }
        },
        "groups": {}
    })
}

fn save_and_load_config(home: &Path, val: &serde_json::Value) -> Arc<Config> {
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

fn make_ctx(
    home: &Path,
    config: Arc<Config>,
    store: Arc<Mutex<Store>>,
    dry_run: bool,
) -> TaskContext {
    TaskContext {
        assistant_home: home.to_path_buf(),
        config,
        store,
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run,
        force_digest: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap(),
    }
}

/// Strict CLI argument parser snippet shared by mock `workbench-helper` scripts.
/// Validates subcommand `whatsapp-read`, required flags (`--db`, `--after-pk`, `--limit`, `--jids`),
/// enforces `--limit` in 1..=2000, and exits 2 on any unknown/fabricated flag.
const STRICT_CLI_PARSER_SH: &str = r#"
if [ "${1:-}" != "whatsapp-read" ]; then
  echo "unexpected subcommand: ${1:-}" >&2
  exit 2
fi
shift
DB=""
AFTER_PK=""
LIMIT=""
JIDS=""
EXP_DB_MTIME=""
EXP_DB_SIZE=""
EXP_WAL_MTIME=""
EXP_WAL_SIZE=""
HAS_STAT_FLAGS=0
while [ $# -gt 0 ]; do
  case "$1" in
    --db)
      shift; [ $# -gt 0 ] || exit 2; DB="$1" ;;
    --after-pk)
      shift; [ $# -gt 0 ] || exit 2; AFTER_PK="$1" ;;
    --limit)
      shift; [ $# -gt 0 ] || exit 2; LIMIT="$1" ;;
    --jids)
      shift; [ $# -gt 0 ] || exit 2; JIDS="$1" ;;
    --db-mtime-ns)
      shift; [ $# -gt 0 ] || exit 2; EXP_DB_MTIME="$1"; HAS_STAT_FLAGS=1 ;;
    --db-size)
      shift; [ $# -gt 0 ] || exit 2; EXP_DB_SIZE="$1"; HAS_STAT_FLAGS=1 ;;
    --wal-mtime-ns)
      shift; [ $# -gt 0 ] || exit 2; EXP_WAL_MTIME="$1"; HAS_STAT_FLAGS=1 ;;
    --wal-size)
      shift; [ $# -gt 0 ] || exit 2; EXP_WAL_SIZE="$1"; HAS_STAT_FLAGS=1 ;;
    *)
      echo "unexpected flag: $1" >&2
      exit 2 ;;
  esac
  shift
done
if [ -z "$DB" ] || [ -z "$AFTER_PK" ] || [ -z "$LIMIT" ] || [ -z "$JIDS" ]; then
  echo "missing required flag (db=$DB after_pk=$AFTER_PK limit=$LIMIT jids=$JIDS)" >&2
  exit 2
fi
if [ "$LIMIT" -lt 1 ] || [ "$LIMIT" -gt 2000 ]; then
  echo "limit out of range: $LIMIT" >&2
  exit 2
fi
"#;

#[tokio::test]
async fn whatsapp_empty_whitelist_fails_closed_without_invoking_helper() {
    let tmp = TempDir::new("failclosed");
    let invoked_marker = tmp.path().join("helper_invoked");
    let helper = write_exec_script(
        tmp.path(),
        "workbench-helper",
        &format!(
            "#!/bin/sh\ntouch \"{}\"\nexit 2\n",
            invoked_marker.display()
        ),
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // Empty list
    let cfg_empty = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper,
            "/tmp/demo/ChatStorage.sqlite",
            &[],
            500,
            false,
            false,
        ),
    );
    let out_empty =
        collect_whatsapp::run(&make_ctx(tmp.path(), cfg_empty, Arc::clone(&store), false))
            .await
            .unwrap();
    assert_eq!(out_empty.status, "skipped");
    assert!(out_empty.summary.contains("whitelist_jids empty"));
    assert!(
        !invoked_marker.exists(),
        "helper must never be invoked when whitelist is empty"
    );

    // Whitespace-only entries must also fail closed
    let cfg_blank = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper,
            "/tmp/demo/ChatStorage.sqlite",
            &["  ", ""],
            500,
            false,
            false,
        ),
    );
    let out_blank =
        collect_whatsapp::run(&make_ctx(tmp.path(), cfg_blank, Arc::clone(&store), false))
            .await
            .unwrap();
    assert_eq!(out_blank.status, "skipped");
    assert!(
        !invoked_marker.exists(),
        "helper must never be invoked for blank whitelist entries"
    );
}

#[tokio::test]
async fn whatsapp_expands_home_and_assistant_home_before_invoking_helper() {
    let _env_guard = ENV_LOCK.lock().await;
    let tmp = TempDir::new("expand");
    let fake_home = tmp.path().join("fake_home");
    fs::create_dir_all(&fake_home).unwrap();
    let seen_db_log = tmp.path().join("seen_db.log");

    let helper = write_exec_script(
        tmp.path(),
        "workbench-helper",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
echo "$DB" >> "{}"
cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":true,"whatsapp_running":false,"db_stat":{{"mtime_ns":100,"size":4096}},"wal_stat":{{"mtime_ns":0,"size":0}},"max_pk":0,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
"#,
            seen_db_log.display()
        ),
    );

    let prev_home = std::env::var("HOME").ok();
    std::env::set_var("HOME", &fake_home);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    for template in [
        "$HOME/wa/ChatStorage.sqlite",
        "${HOME}/wa/ChatStorage.sqlite",
        "~/wa/ChatStorage.sqlite",
        "${ASSISTANT_HOME}/local/ChatStorage.sqlite",
    ] {
        let cfg = save_and_load_config(
            tmp.path(),
            &make_config_json(
                &helper,
                template,
                &["120363000000000001@g.us"],
                500,
                false,
                false,
            ),
        );
        let res =
            collect_whatsapp::run(&make_ctx(tmp.path(), cfg, Arc::clone(&store), false)).await;
        assert!(res.is_ok(), "failed for template {template}: {res:?}");
    }

    if let Some(h) = prev_home {
        std::env::set_var("HOME", h);
    } else {
        std::env::remove_var("HOME");
    }

    let logged: Vec<String> = fs::read_to_string(&seen_db_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let expected_home_db = fake_home
        .join("wa/ChatStorage.sqlite")
        .display()
        .to_string();
    let expected_assistant_db = tmp
        .path()
        .join("local/ChatStorage.sqlite")
        .display()
        .to_string();
    assert_eq!(
        logged,
        vec![
            expected_home_db.clone(),
            expected_home_db.clone(),
            expected_home_db,
            expected_assistant_db,
        ]
    );
}

#[tokio::test]
async fn whatsapp_multipage_catchup_omits_stat_on_subsequent_pages_and_formats_media_missing() {
    let tmp = TempDir::new("multipage");
    let call_log = tmp.path().join("calls.log");

    let helper = write_exec_script(
        tmp.path(),
        "workbench-helper",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
echo "after_pk=$AFTER_PK limit=$LIMIT stat=$HAS_STAT_FLAGS jids=$JIDS" >> "{}"
if [ "$HAS_STAT_FLAGS" -eq 1 ] && [ "$EXP_DB_MTIME" = "500" ] && [ "$EXP_DB_SIZE" = "8192" ] && [ "$EXP_WAL_MTIME" = "501" ] && [ "$EXP_WAL_SIZE" = "1024" ]; then
  cat <<JSON
{{"ok":true,"error_code":null,"unchanged":true,"whatsapp_running":true,"db_stat":{{"mtime_ns":500,"size":8192}},"wal_stat":{{"mtime_ns":501,"size":1024}},"max_pk":$AFTER_PK,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
  exit 0
fi

case "$AFTER_PK" in
  0)
    cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":500,"size":8192}},"wal_stat":{{"mtime_ns":501,"size":1024}},"max_pk":2,"has_more":true,"scanned_count":2,"sessions":[],"messages":[
  {{"pk":1,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062320,"sender":"Acme Contact","text":"Page 1 msg 1","media_path":null,"media_missing":false}},
  {{"pk":2,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062321,"sender":"Acme Contact","text":"Missing photo","media_path":null,"media_missing":true}}
]}}
JSON
    ;;
  2)
    if [ "$HAS_STAT_FLAGS" -ne 0 ]; then
      echo "Page >=1 must omit stat flags to avoid Gate 3 deadlock" >&2
      exit 2
    fi
    cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":500,"size":8192}},"wal_stat":{{"mtime_ns":501,"size":1024}},"max_pk":4,"has_more":true,"scanned_count":2,"sessions":[],"messages":[
  {{"pk":3,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062322,"sender":"Acme Contact","text":"","media_path":"/tmp/demo/Media/ok.jpg","media_missing":false}},
  {{"pk":4,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062323,"sender":"Acme Contact","text":"","media_path":null,"media_missing":true}}
]}}
JSON
    ;;
  4)
    if [ "$HAS_STAT_FLAGS" -ne 0 ]; then
      echo "Page >=1 must omit stat flags to avoid Gate 3 deadlock" >&2
      exit 2
    fi
    cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":500,"size":8192}},"wal_stat":{{"mtime_ns":501,"size":1024}},"max_pk":5,"has_more":false,"scanned_count":1,"sessions":[],"messages":[
  {{"pk":5,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":true,"message_date_unix":1766062324,"sender":"me","text":"Final page msg","media_path":null,"media_missing":false}}
]}}
JSON
    ;;
  *)
    echo "unexpected after_pk=$AFTER_PK" >&2
    exit 2
    ;;
esac
"#,
            call_log.display()
        ),
    );

    let cfg = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper,
            tmp.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &["120363000000000001@g.us"],
            2,
            false,
            false,
        ),
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), false);

    // Tick 1: catches up across 3 pages (5 messages) in one tick
    let out1 = collect_whatsapp::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "ok");
    assert_eq!(out1.fetched_count, 5);
    assert_eq!(out1.inserted_count, 5);

    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.last_ok_cursor, "5");
        assert_eq!(cur.processed_cursor, "5");
        assert_eq!(cur.writeback_status, "ok");
        assert_eq!(cur.consecutive_fails, 0);
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(meta["db_stat"]["mtime_ns"], 500);
        assert_eq!(meta["db_stat"]["size"], 8192);
        assert_eq!(meta["wal_stat"]["mtime_ns"], 501);
        assert_eq!(meta["wal_stat"]["size"], 1024);

        let ev_missing_text = s.search_events("Missing photo", 5).unwrap();
        assert_eq!(ev_missing_text.len(), 1);
        assert_eq!(ev_missing_text[0].body, "Missing photo [media_missing]");

        let ev_media_ok = s.search_events("Media/ok.jpg", 5).unwrap();
        assert_eq!(ev_media_ok.len(), 1);
        assert_eq!(ev_media_ok[0].body, "[media: /tmp/demo/Media/ok.jpg]");

        let ev_bare_missing: String = s
            .connection()
            .query_row("SELECT body FROM events WHERE msg_id = '4'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(ev_bare_missing, "[media_missing]");
    }

    // Tick 2: stat matches -> Gate 3 unchanged in 1 call
    let out2 = collect_whatsapp::run(&ctx).await.unwrap();
    assert_eq!(out2.status, "ok");
    assert_eq!(out2.inserted_count, 0);

    let calls: Vec<String> = fs::read_to_string(&call_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        calls,
        vec![
            "after_pk=0 limit=2 stat=0 jids=120363000000000001@g.us",
            "after_pk=2 limit=2 stat=0 jids=120363000000000001@g.us",
            "after_pk=4 limit=2 stat=0 jids=120363000000000001@g.us",
            "after_pk=5 limit=2 stat=1 jids=120363000000000001@g.us",
        ]
    );
}

#[tokio::test]
async fn whatsapp_two_tick_resume_after_mid_page_error_and_max_pages_avoids_gate3_deadlock() {
    // Part A: Mid-page error persists max_pk with cleared stat -> Tick 2 resumes immediately
    let tmp_err = TempDir::new("miderr");
    let fail_once_flag = tmp_err.path().join("fail_once");
    fs::write(&fail_once_flag, "1").unwrap();
    let call_log_a = tmp_err.path().join("calls.log");

    let helper_a = write_exec_script(
        tmp_err.path(),
        "workbench-helper",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
echo "after_pk=$AFTER_PK stat=$HAS_STAT_FLAGS" >> "{}"
if [ "$HAS_STAT_FLAGS" -eq 1 ] && [ "$EXP_DB_MTIME" = "700" ] && [ "$EXP_DB_SIZE" = "4096" ] && [ "$EXP_WAL_MTIME" = "701" ] && [ "$EXP_WAL_SIZE" = "512" ]; then
  cat <<JSON
{{"ok":true,"error_code":null,"unchanged":true,"whatsapp_running":true,"db_stat":{{"mtime_ns":700,"size":4096}},"wal_stat":{{"mtime_ns":701,"size":512}},"max_pk":$AFTER_PK,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
  exit 0
fi

if [ "$AFTER_PK" = "0" ]; then
  cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":700,"size":4096}},"wal_stat":{{"mtime_ns":701,"size":512}},"max_pk":2,"has_more":true,"scanned_count":2,"sessions":[],"messages":[
  {{"pk":1,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062320,"sender":"Acme","text":"row 1","media_path":null,"media_missing":false}},
  {{"pk":2,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062321,"sender":"Acme","text":"row 2","media_path":null,"media_missing":false}}
]}}
JSON
elif [ "$AFTER_PK" = "2" ]; then
  if [ -f "{}" ]; then
    rm -f "{}"
    cat <<'JSON'
{{"ok":false,"error_code":"sqlite_busy","unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":700,"size":4096}},"wal_stat":{{"mtime_ns":701,"size":512}},"max_pk":2,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
    exit 0
  fi
  cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":700,"size":4096}},"wal_stat":{{"mtime_ns":701,"size":512}},"max_pk":4,"has_more":false,"scanned_count":2,"sessions":[],"messages":[
  {{"pk":3,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062322,"sender":"Acme","text":"row 3","media_path":null,"media_missing":false}},
  {{"pk":4,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062323,"sender":"Acme","text":"row 4","media_path":null,"media_missing":false}}
]}}
JSON
else
  exit 2
fi
"#,
            call_log_a.display(),
            fail_once_flag.display(),
            fail_once_flag.display()
        ),
    );

    let cfg_a = save_and_load_config(
        tmp_err.path(),
        &make_config_json(
            &helper_a,
            tmp_err.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &["120363000000000001@g.us"],
            2,
            false,
            false,
        ),
    );
    let store_a = Arc::new(Mutex::new(
        Store::open(&tmp_err.path().join("assistant.db")).unwrap(),
    ));
    let ctx_a = make_ctx(tmp_err.path(), cfg_a, Arc::clone(&store_a), false);

    // Tick 1: Page 0 succeeds (pk 1..2), Page 1 returns sqlite_busy -> partial with cleared stat
    let out_a1 = collect_whatsapp::run(&ctx_a).await.unwrap();
    assert_eq!(out_a1.status, "partial");
    assert_eq!(out_a1.inserted_count, 2);
    assert!(out_a1.error_summary.contains("sqlite_busy"));
    {
        let s = store_a.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.last_ok_cursor, "2");
        assert_eq!(cur.writeback_status, "partial");
        assert_eq!(cur.consecutive_fails, 1);
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(
            meta["db_stat"]["size"], 0,
            "mid-page failure must NOT persist new db_stat"
        );
    }

    // Tick 2: Resumes from after_pk=2 with NO stat flags (no Gate 3 deadlock!) -> catches up to pk 4
    let out_a2 = collect_whatsapp::run(&ctx_a).await.unwrap();
    assert_eq!(out_a2.status, "ok");
    assert_eq!(out_a2.inserted_count, 2);
    {
        let s = store_a.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.last_ok_cursor, "4");
        assert_eq!(cur.writeback_status, "ok");
        assert_eq!(cur.consecutive_fails, 0);
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(meta["db_stat"]["size"], 4096);
    }

    // Part B: MAX_PAGES (50 pages) with 101 rows (limit=2) -> Tick 1 reads 100 rows & clears stat,
    // Tick 2 reads row 101 with zero Gate 3 deadlock even though DB stat never changed, Tick 3 hits Gate 3!
    let tmp_cap = TempDir::new("maxpages");
    let helper_b = write_exec_script(
        tmp_cap.path(),
        "workbench-helper",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
if [ "$HAS_STAT_FLAGS" -eq 1 ] && [ "$EXP_DB_MTIME" = "900" ] && [ "$EXP_DB_SIZE" = "16384" ] && [ "$EXP_WAL_MTIME" = "901" ] && [ "$EXP_WAL_SIZE" = "2048" ]; then
  cat <<JSON
{{"ok":true,"error_code":null,"unchanged":true,"whatsapp_running":true,"db_stat":{{"mtime_ns":900,"size":16384}},"wal_stat":{{"mtime_ns":901,"size":2048}},"max_pk":$AFTER_PK,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
  exit 0
fi

TOTAL=101
START=$((AFTER_PK + 1))
END=$((AFTER_PK + LIMIT))
HAS_MORE="true"
if [ "$END" -ge "$TOTAL" ]; then
  END=$TOTAL
  HAS_MORE="false"
fi
if [ "$START" -gt "$TOTAL" ]; then
  cat <<JSON
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":900,"size":16384}},"wal_stat":{{"mtime_ns":901,"size":2048}},"max_pk":$AFTER_PK,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
  exit 0
fi
SCANNED=$((END - START + 1))
MSGS=""
PK=$START
while [ "$PK" -le "$END" ]; do
  if [ -n "$MSGS" ]; then MSGS="$MSGS,"; fi
  MSGS="$MSGS{{\"pk\":$PK,\"chat_session\":1,\"jid\":\"120363000000000001@g.us\",\"is_from_me\":false,\"message_date_unix\":1766062320,\"sender\":\"Acme\",\"text\":\"bulk row $PK\",\"media_path\":null,\"media_missing\":false}}"
  PK=$((PK + 1))
done
printf '{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":900,"size":16384}},"wal_stat":{{"mtime_ns":901,"size":2048}},"max_pk":%d,"has_more":%s,"scanned_count":%d,"sessions":[],"messages":[%s]}}\n' "$END" "$HAS_MORE" "$SCANNED" "$MSGS"
"#
        ),
    );

    let cfg_b = save_and_load_config(
        tmp_cap.path(),
        &make_config_json(
            &helper_b,
            tmp_cap.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &["120363000000000001@g.us"],
            2,
            false,
            false,
        ),
    );
    let store_b = Arc::new(Mutex::new(
        Store::open(&tmp_cap.path().join("assistant.db")).unwrap(),
    ));
    let ctx_b = make_ctx(tmp_cap.path(), cfg_b, Arc::clone(&store_b), false);

    // Tick 1: hits MAX_PAGES=50 -> inserts 100 rows, clears db_stat so next tick does NOT deadlock
    let out_b1 = collect_whatsapp::run(&ctx_b).await.unwrap();
    assert_eq!(out_b1.status, "ok");
    assert_eq!(out_b1.inserted_count, 100);
    {
        let s = store_b.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.last_ok_cursor, "100");
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(
            meta["db_stat"]["size"], 0,
            "MAX_PAGES reached with has_more=true must NOT persist db_stat"
        );
    }

    // Tick 2: immediately resumes row 101 without Gate 3 deadlock and persists final db_stat
    let out_b2 = collect_whatsapp::run(&ctx_b).await.unwrap();
    assert_eq!(out_b2.status, "ok");
    assert_eq!(out_b2.inserted_count, 1);
    {
        let s = store_b.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.last_ok_cursor, "101");
        let meta: serde_json::Value = serde_json::from_str(&cur.meta_json).unwrap();
        assert_eq!(meta["db_stat"]["size"], 16384);
        assert_eq!(meta["wal_stat"]["size"], 2048);
    }

    // Tick 3: Gate 3 unchanged
    let out_b3 = collect_whatsapp::run(&ctx_b).await.unwrap();
    assert_eq!(out_b3.status, "ok");
    assert_eq!(out_b3.inserted_count, 0);
}

#[tokio::test]
async fn whatsapp_idle_recovery_clears_prior_consecutive_fails_and_zero_writes_when_healthy() {
    let tmp = TempDir::new("idle_recover");
    let helper = write_exec_script(
        tmp.path(),
        "workbench-helper",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
if [ "$HAS_STAT_FLAGS" -ne 1 ] || [ "$EXP_DB_MTIME" != "800" ] || [ "$EXP_DB_SIZE" != "4096" ]; then
  echo "expected preserved stat flags for Gate 3" >&2
  exit 2
fi
cat <<JSON
{{"ok":true,"error_code":null,"unchanged":true,"whatsapp_running":true,"db_stat":{{"mtime_ns":800,"size":4096}},"wal_stat":{{"mtime_ns":801,"size":256}},"max_pk":$AFTER_PK,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
"#
        ),
    );

    let cfg = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper,
            tmp.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &["120363000000000001@g.us"],
            500,
            false,
            false,
        ),
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    let original_meta = serde_json::json!({
        "db_stat": { "mtime_ns": 800, "size": 4096 },
        "wal_stat": { "mtime_ns": 801, "size": 256 },
        "whatsapp_running": true,
        "stale_alert_suppressed": false
    })
    .to_string();

    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&CursorRow {
                source_key: "collect_whatsapp".into(),
                latest_event_at: "2026-12-20T08:00:00+08:00".into(),
                source_updated_at: "2026-12-20T08:00:00+08:00".into(),
                last_ok_fetched_at: "2026-12-20T08:00:00+08:00".into(),
                last_ok_cursor: "50".into(),
                processed_cursor: "50".into(),
                writeback_status: "fail".into(),
                last_err: "whatsapp-read error: sqlite_busy".into(),
                consecutive_fails: 3,
                meta_json: original_meta.clone(),
            }),
        )
        .unwrap();
    }

    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), false);

    // Tick 1: unchanged -> recovers prior failure status while preserving cursor & meta_json
    let out1 = collect_whatsapp::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "ok");
    assert_eq!(out1.inserted_count, 0);
    let recovered_fetched_at = {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "ok");
        assert_eq!(cur.consecutive_fails, 0);
        assert!(cur.last_err.is_empty());
        assert_eq!(cur.last_ok_cursor, "50");
        assert_eq!(cur.processed_cursor, "50");
        assert_eq!(cur.meta_json, original_meta);
        cur.last_ok_fetched_at
    };

    // Wait briefly and run Tick 2 while already healthy -> zero DB write (timestamp unchanged)
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let out2 = collect_whatsapp::run(&ctx).await.unwrap();
    assert_eq!(out2.status, "ok");
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(
            cur.last_ok_fetched_at, recovered_fetched_at,
            "already-healthy unchanged tick must perform zero DB writes"
        );
    }
}

#[tokio::test]
async fn whatsapp_effective_dry_and_stalled_pagination_guard() {
    let tmp = TempDir::new("dry_and_stall");
    let stall_count_file = tmp.path().join("stall_calls");
    let helper_ok = write_exec_script(
        tmp.path(),
        "workbench-helper-ok",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":10,"size":1024}},"wal_stat":{{"mtime_ns":0,"size":0}},"max_pk":1,"has_more":false,"scanned_count":1,"sessions":[],"messages":[{{"pk":1,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062320,"sender":"Acme","text":"hello","media_path":null,"media_missing":false}}]}}
JSON
"#
        ),
    );

    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // task.dry_run = true while ctx.dry_run = false and global.dry_run = false -> status "dry_run"
    let cfg_task_dry = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper_ok,
            tmp.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &["120363000000000001@g.us"],
            500,
            false,
            true,
        ),
    );
    let out_dry = collect_whatsapp::run(&make_ctx(
        tmp.path(),
        cfg_task_dry,
        Arc::clone(&store),
        false,
    ))
    .await
    .unwrap();
    assert_eq!(out_dry.status, "dry_run");

    // Stalled pagination (has_more=true with max_pk <= cur_pk) must fail closed in 1 call, never spin 50 pages
    let helper_stall = write_exec_script(
        tmp.path(),
        "workbench-helper-stall",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
echo "1" >> "{}"
cat <<JSON
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":11,"size":2048}},"wal_stat":{{"mtime_ns":0,"size":0}},"max_pk":$AFTER_PK,"has_more":true,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
"#,
            stall_count_file.display()
        ),
    );
    let store_stall = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("stall.db")).unwrap(),
    ));
    let cfg_stall = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper_stall,
            tmp.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &["120363000000000001@g.us"],
            10,
            false,
            false,
        ),
    );
    let err = collect_whatsapp::run(&make_ctx(
        tmp.path(),
        cfg_stall,
        Arc::clone(&store_stall),
        false,
    ))
    .await
    .unwrap_err();
    assert!(err.to_string().contains("pagination stalled"));
    let call_lines = fs::read_to_string(&stall_count_file).unwrap();
    assert_eq!(
        call_lines.lines().count(),
        1,
        "stalled pagination must abort after 1 call"
    );
    {
        let s = store_stall.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 1);
    }
}

#[tokio::test]
async fn whatsapp_total_helper_error_increments_consecutive_fails_without_advancing_cursor() {
    let tmp = TempDir::new("total_err");
    let mode_file = tmp.path().join("mode");
    fs::write(&mode_file, "tcc_denied").unwrap();

    let helper = write_exec_script(
        tmp.path(),
        "workbench-helper",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
mode=$(cat "{}")
if [ "$mode" = "tcc_denied" ]; then
  cat <<'JSON'
{{"ok":false,"error_code":"tcc_denied_13800138000","unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":0,"size":0}},"wal_stat":{{"mtime_ns":0,"size":0}},"max_pk":0,"has_more":false,"scanned_count":0,"sessions":[],"messages":[]}}
JSON
  exit 0
else
  echo "fatal crash" >&2
  exit 1
fi
"#,
            mode_file.display()
        ),
    );

    let cfg = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper,
            tmp.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &["120363000000000001@g.us"],
            500,
            false,
            false,
        ),
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    let seeded_meta = serde_json::json!({
        "db_stat": { "mtime_ns": 123, "size": 4096 },
        "wal_stat": { "mtime_ns": 124, "size": 512 },
        "whatsapp_running": true,
        "stale_alert_suppressed": false
    })
    .to_string();
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[],
            Some(&CursorRow {
                source_key: "collect_whatsapp".into(),
                latest_event_at: "2026-12-20T08:00:00+08:00".into(),
                source_updated_at: "2026-12-20T08:00:00+08:00".into(),
                last_ok_fetched_at: "2026-12-20T08:00:00+08:00".into(),
                last_ok_cursor: "42".into(),
                processed_cursor: "42".into(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: seeded_meta.clone(),
            }),
        )
        .unwrap();
    }

    let ctx = make_ctx(tmp.path(), cfg, Arc::clone(&store), false);

    // Failure 1: structured error_code with PII -> Err, consecutive_fails 0->1, cursor preserved, PII redacted
    let err1 = collect_whatsapp::run(&ctx).await;
    assert!(matches!(err1, Err(CoreError::Proc(_))));
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 1);
        assert_eq!(cur.last_ok_cursor, "42");
        assert_eq!(cur.processed_cursor, "42");
        assert_eq!(cur.last_ok_fetched_at, "2026-12-20T08:00:00+08:00");
        assert_eq!(cur.meta_json, seeded_meta);
        assert!(cur.last_err.contains("tcc_denied"));
        assert!(
            !cur.last_err.contains("13800138000"),
            "last_err must be redacted: {}",
            cur.last_err
        );
    }

    // Failure 2: hard non-zero exit with empty stdout -> Err, consecutive_fails 1->2, cursor still preserved
    fs::write(&mode_file, "crash").unwrap();
    let err2 = collect_whatsapp::run(&ctx).await;
    assert!(matches!(err2, Err(CoreError::Proc(_))));
    {
        let s = store.lock().await;
        let cur = s.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(cur.writeback_status, "fail");
        assert_eq!(cur.consecutive_fails, 2);
        assert_eq!(cur.last_ok_cursor, "42");
        assert_eq!(cur.last_ok_fetched_at, "2026-12-20T08:00:00+08:00");
    }
}

#[tokio::test]
async fn whatsapp_real_swift_helper_blocks_media_symlink_escape_outside_container() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let macos_console = repo_root.join("macos-console");
    let build_out = StdCommand::new("swift")
        .args([
            "build",
            "--package-path",
            macos_console.to_str().unwrap(),
            "--product",
            "workbench-helper",
        ])
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "swift build workbench-helper failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    let helper_bin = macos_console.join(".build/debug/workbench-helper");
    assert!(
        helper_bin.is_file(),
        "workbench-helper binary missing at {}",
        helper_bin.display()
    );

    let tmp = TempDir::new("symlink-escape");
    let outside_secret = tmp.path().join("outside_secret.txt");
    fs::write(&outside_secret, "TOP_SECRET_OUTSIDE_CONTAINER").unwrap();
    let outside_dir = tmp.path().join("outside_dir");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join("secret2.jpg"), b"SECRET_DIR_FILE").unwrap();

    let container = tmp.path().join("wa_container");
    let msg_media = container.join("Message/Media");
    fs::create_dir_all(&msg_media).unwrap();
    // 1. Symlink file inside Message/Media/ pointing outside container
    symlink(&outside_secret, msg_media.join("escape.jpg")).unwrap();
    // 2. Symlink directory inside Message/Media/ pointing outside container
    symlink(&outside_dir, msg_media.join("dir_escape")).unwrap();
    // 3. Legitimate regular media file inside Message/Media/
    fs::write(msg_media.join("legit.jpg"), [0xFFu8, 0xD8, 0xFF, 0xD9]).unwrap();

    let db_path = container.join("ChatStorage.sqlite");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZWACHATSESSION (
                Z_PK INTEGER PRIMARY KEY,
                ZCONTACTJID TEXT,
                ZPARTNERNAME TEXT,
                ZSESSIONTYPE INTEGER,
                ZLASTMESSAGEDATE REAL
            );
            CREATE TABLE ZWAMEDIAITEM (
                Z_PK INTEGER PRIMARY KEY,
                ZMEDIALOCALPATH TEXT
            );
            CREATE TABLE ZWAMESSAGE (
                Z_PK INTEGER PRIMARY KEY,
                ZCHATSESSION INTEGER,
                ZISFROMME INTEGER,
                ZMESSAGEDATE REAL,
                ZFROMJID TEXT,
                ZTEXT TEXT,
                ZMEDIAITEM INTEGER
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZWACHATSESSION VALUES (1, '120363000000000001@g.us', 'Acme Partner', 0, 787755120.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZWAMEDIAITEM VALUES (10, 'Media/escape.jpg')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZWAMEDIAITEM VALUES (11, 'Media/dir_escape/secret2.jpg')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZWAMEDIAITEM VALUES (12, ?1)",
            [outside_secret.to_str().unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZWAMEDIAITEM VALUES (13, 'Media/legit.jpg')",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755121.0, '', 'symlink file escape', 10);
             INSERT INTO ZWAMESSAGE VALUES (2, 1, 0, 787755122.0, '', 'symlink dir escape', 11);
             INSERT INTO ZWAMESSAGE VALUES (3, 1, 0, 787755123.0, '', 'abs path escape', 12);
             INSERT INTO ZWAMESSAGE VALUES (4, 1, 0, 787755124.0, '', 'legit media', 13);",
        )
        .unwrap();
    }

    // 1. Direct contract check against real `workbench-helper` JSON
    let raw_out = StdCommand::new(&helper_bin)
        .args([
            "whatsapp-read",
            "--db",
            db_path.to_str().unwrap(),
            "--after-pk",
            "0",
            "--limit",
            "50",
            "--jids",
            "120363000000000001@g.us",
        ])
        .output()
        .unwrap();
    assert!(raw_out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&raw_out.stdout).unwrap();
    assert_eq!(json["ok"], true);
    let msgs = json["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 4);

    for (idx, msg) in msgs.iter().take(3).enumerate() {
        assert_eq!(
            msg["media_missing"], true,
            "escape case idx={idx} must be media_missing=true: {msg}"
        );
        assert!(
            msg["media_path"].is_null(),
            "escape case idx={idx} must return media_path=null: {msg}"
        );
    }
    assert_eq!(msgs[3]["media_missing"], false);
    assert!(msgs[3]["media_path"]
        .as_str()
        .unwrap()
        .ends_with("Message/Media/legit.jpg"));

    // 2. End-to-end check through `collect_whatsapp::run`
    let cfg = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper_bin,
            db_path.to_str().unwrap(),
            &["120363000000000001@g.us"],
            50,
            false,
            false,
        ),
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let out = collect_whatsapp::run(&make_ctx(tmp.path(), cfg, Arc::clone(&store), false))
        .await
        .unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.inserted_count, 4);

    let s = store.lock().await;
    for msg_id in ["1", "2", "3"] {
        let body: String = s
            .connection()
            .query_row(
                "SELECT body FROM events WHERE channel = 'whatsapp' AND msg_id = ?1",
                [msg_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            body.contains("[media_missing]"),
            "msg {msg_id} must be marked [media_missing]: {body}"
        );
        assert!(
            !body.contains("[media:")
                && !body.contains("outside_secret")
                && !body.contains("secret2"),
            "msg {msg_id} must not expose escaped media path: {body}"
        );
    }
    let body4: String = s
        .connection()
        .query_row(
            "SELECT body FROM events WHERE channel = 'whatsapp' AND msg_id = '4'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(body4.contains("[media:") && body4.contains("Message/Media/legit.jpg]"));
}

#[tokio::test]
async fn whatsapp_strictly_enforces_group_only_g_us_jids_and_drops_non_group_messages() {
    let tmp = TempDir::new("group-only");
    let invoked_marker = tmp.path().join("helper_invoked");
    let jids_log = tmp.path().join("jids.log");

    let helper_fail_check = write_exec_script(
        tmp.path(),
        "workbench-helper-guard",
        &format!(
            "#!/bin/sh\ntouch \"{}\"\nexit 2\n",
            invoked_marker.display()
        ),
    );
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // 1. Whitelist containing ONLY non-group JIDs (@s.whatsapp.net, @lid, status@broadcast, @newsletter, bare @g.us)
    //    MUST fail closed (skipped) WITHOUT invoking helper!
    let cfg_non_group_only = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper_fail_check,
            "/tmp/demo/ChatStorage.sqlite",
            &[
                "10000000001@s.whatsapp.net",
                "999999999@lid",
                "status@broadcast",
                "120363000000000002@newsletter",
                "@g.us",
            ],
            500,
            false,
            false,
        ),
    );
    let out_skip = collect_whatsapp::run(&make_ctx(
        tmp.path(),
        cfg_non_group_only,
        Arc::clone(&store),
        false,
    ))
    .await
    .unwrap();
    assert_eq!(out_skip.status, "skipped");
    assert!(
        !invoked_marker.exists(),
        "helper must NEVER be invoked when whitelist has no @g.us group JIDs"
    );

    // 2. Mixed whitelist passes ONLY @g.us to helper AND defense-in-depth drops non-@g.us returned messages!
    let helper_mixed = write_exec_script(
        tmp.path(),
        "workbench-helper-mixed",
        &format!(
            r#"#!/bin/sh
{STRICT_CLI_PARSER_SH}
echo "$JIDS" > "{}"
cat <<'JSON'
{{"ok":true,"error_code":null,"unchanged":false,"whatsapp_running":true,"db_stat":{{"mtime_ns":10,"size":1024}},"wal_stat":{{"mtime_ns":0,"size":0}},"max_pk":5,"has_more":false,"scanned_count":5,"sessions":[],"messages":[
  {{"pk":1,"chat_session":1,"jid":"120363000000000001@g.us","is_from_me":false,"message_date_unix":1766062320,"sender":"GroupMember","text":"legit group update","media_path":null,"media_missing":false}},
  {{"pk":2,"chat_session":2,"jid":"10000000001@s.whatsapp.net","is_from_me":false,"message_date_unix":1766062321,"sender":"PrivateDM","text":"private dm leak","media_path":null,"media_missing":false}},
  {{"pk":3,"chat_session":3,"jid":"888888@lid","is_from_me":false,"message_date_unix":1766062322,"sender":"LidUser","text":"lid leak","media_path":null,"media_missing":false}},
  {{"pk":4,"chat_session":4,"jid":"status@broadcast","is_from_me":false,"message_date_unix":1766062323,"sender":"Status","text":"broadcast leak","media_path":null,"media_missing":false}},
  {{"pk":5,"chat_session":5,"jid":"120363000000000009@newsletter","is_from_me":false,"message_date_unix":1766062324,"sender":"Channel","text":"newsletter leak","media_path":null,"media_missing":false}}
]}}
JSON
"#,
            jids_log.display()
        ),
    );
    let cfg_mixed = save_and_load_config(
        tmp.path(),
        &make_config_json(
            &helper_mixed,
            tmp.path().join("ChatStorage.sqlite").to_str().unwrap(),
            &[
                "10000000001@s.whatsapp.net",
                "120363000000000001@G.US",
                "888888@lid",
                "status@broadcast",
                "120363000000000009@newsletter",
            ],
            500,
            false,
            false,
        ),
    );
    let out_mixed =
        collect_whatsapp::run(&make_ctx(tmp.path(), cfg_mixed, Arc::clone(&store), false))
            .await
            .unwrap();
    assert_eq!(out_mixed.status, "ok");
    assert_eq!(out_mixed.fetched_count, 1);
    assert_eq!(out_mixed.inserted_count, 1);
    assert_eq!(
        fs::read_to_string(&jids_log).unwrap().trim(),
        "120363000000000001@G.US",
        "only @g.us group JIDs must be passed to helper"
    );

    let s = store.lock().await;
    assert_eq!(s.search_events("legit group update", 10).unwrap().len(), 1);
    for forbidden in [
        "private dm leak",
        "lid leak",
        "broadcast leak",
        "newsletter leak",
    ] {
        assert!(
            s.search_events(forbidden, 10).unwrap().is_empty(),
            "non-group message '{forbidden}' must NEVER be ingested"
        );
    }
}
