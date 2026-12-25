#![deny(clippy::unwrap_used, clippy::expect_used)]

mod daemon;
mod eval;
mod launchd;
mod scheduler;

use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone};
use clap::{Parser, Subcommand};
use serde::Serialize;
use tokio::sync::Mutex;

use workbench_core::config::{resolve_assistant_home, Config};
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::{same_url_origin, sanitize_url_for_display, LlmClient};
use workbench_core::notify::{trigger_local_fallback, NotifyDispatcher};
use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::redact::redact;
use workbench_core::state::{
    disk_free_gb, read_json_or_quarantine, resolve_lock_path, update_health_locked, FlockGuard,
    HealthState,
};
use workbench_core::store::{CursorRow, Store};
use workbench_core::CoreError;
use workbench_tasks::{dispatch_task, TaskContext, TaskId, TaskOutcome};

#[derive(Debug, Parser)]
#[command(name = "assistant-core", version, about = "Local AI Workbench CLI")]
struct Cli {
    #[arg(long, global = true, help = "Override ASSISTANT_HOME directory")]
    home: Option<PathBuf>,

    #[arg(long, global = true, help = "Run without external writes")]
    dry_run: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Init {
        #[arg(long, help = "Write sanitized demo config and entities")]
        demo: bool,
    },
    Run {
        #[arg(long)]
        task: String,
        #[arg(long, help = "Force a catch-up pass without dropping cursor position")]
        catch_up: bool,
        #[arg(long, help = "Reset task cursor before running")]
        reset_cursor: bool,
        #[arg(long, help = "Advance cursor to now without catching up old history")]
        from_now: bool,
        #[arg(
            long,
            help = "Force daily digest regeneration even if today slot already ran"
        )]
        force_digest: bool,
        #[arg(long)]
        json: bool,
    },
    Tick,
    Daemon,
    Health {
        #[arg(long)]
        json: bool,
    },
    LlmTest {
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        allow_insecure_local_test: bool,
        #[arg(long)]
        json: bool,
    },
    RedactTest {
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Invoice {
        #[command(subcommand)]
        sub: InvoiceCmd,
    },
    Watchdog {
        #[arg(long)]
        json: bool,
    },
    Eval {
        #[arg(long)]
        fixtures: PathBuf,
    },
    LaunchdTemplates {
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        bin: PathBuf,
        #[arg(long, default_value = "com.example.local-ai-workbench")]
        label_prefix: String,
    },
    Search {
        query: String,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    Backfill {
        #[arg(long)]
        chat_id: Option<String>,
        #[arg(long)]
        keyword: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        from_now: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    Promises {
        #[arg(long)]
        direction: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    Issues {
        #[arg(long)]
        bucket: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    Notifications {
        #[arg(long)]
        dedup_key: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    Runs {
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    ItemUpdate {
        #[arg(long)]
        id: i64,
        #[arg(long, allow_hyphen_values = true)]
        status: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        note: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        snooze_until: Option<String>,
        #[arg(long)]
        json: bool,
    },
    PromiseUpdate {
        #[arg(long)]
        id: i64,
        #[arg(long, allow_hyphen_values = true)]
        status: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
    IssueUpdate {
        #[arg(long)]
        id: i64,
        #[arg(long, allow_hyphen_values = true)]
        fix: String,
        #[arg(long)]
        json: bool,
    },
    IssueDelete {
        #[arg(long)]
        id: i64,
        #[arg(long)]
        json: bool,
    },
    PersonaRuleUpsert {
        #[arg(long, allow_hyphen_values = true)]
        bucket: String,
        #[arg(long, allow_hyphen_values = true)]
        category: String,
        #[arg(long, allow_hyphen_values = true)]
        text: String,
        #[arg(long, allow_hyphen_values = true)]
        status: String,
        #[arg(long, allow_hyphen_values = true, default_value = "")]
        note: String,
        #[arg(long)]
        json: bool,
    },
    PersonaRuleUpdate {
        #[arg(long)]
        id: i64,
        #[arg(long, allow_hyphen_values = true)]
        status: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        text: Option<String>,
        #[arg(long)]
        json: bool,
    },
    PersonaRuleDelete {
        #[arg(long)]
        id: i64,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum InvoiceCmd {
    Unlock {
        #[arg(long)]
        job_id: i64,
        #[arg(long)]
        resolution: String,
        #[arg(long, allow_hyphen_values = true)]
        approval_code: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct WatchdogReport {
    healthy: bool,
    daemon_running: bool,
    reasons: Vec<String>,
    fallback_notified: bool,
    assistant_home: String,
}

fn parse_since_arg(raw: &str, now: DateTime<Local>) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidInput(
            "--since value must not be empty".into(),
        ));
    }

    if let Some(unit) = trimmed.chars().last() {
        let num_part = &trimmed[..trimmed.len() - unit.len_utf8()];
        if !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(val) = num_part.parse::<i64>() {
                let delta = match unit {
                    'd' | 'D' if val <= 36_500 => Some(Duration::days(val)),
                    'w' | 'W' if val <= 5_200 => Some(Duration::weeks(val)),
                    'h' | 'H' if val <= 876_000 => Some(Duration::hours(val)),
                    'm' | 'M' if val <= 52_560_000 => Some(Duration::minutes(val)),
                    _ => None,
                };
                if let Some(d) = delta {
                    return Ok((now - d).to_rfc3339());
                }
            }
        }
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.to_rfc3339());
    }

    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(naive_dt) = date.and_hms_opt(0, 0, 0) {
            if let Some(local_dt) = Local.from_local_datetime(&naive_dt).earliest() {
                return Ok(local_dt.to_rfc3339());
            }
        }
    }

    Err(CoreError::InvalidInput(format!(
        "invalid --since '{raw}' (expected e.g. 30d, 7d, 24h, YYYY-MM-DD, or RFC3339)"
    )))
}

fn reset_task_cursor(store: &mut Store, tid: TaskId) -> Result<(), CoreError> {
    let (ok_cursor, proc_cursor) = if tid == TaskId::CollectWhatsapp {
        ("0".to_owned(), "0".to_owned())
    } else {
        (String::new(), String::new())
    };
    let meta_json = if tid == TaskId::CollectWechat {
        let mut meta_obj = store
            .get_cursor(tid.as_str())?
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c.meta_json).ok())
            .and_then(|v| match v {
                serde_json::Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default();
        meta_obj.remove("chat_snapshots");
        meta_obj.remove("wave2_last_run_at");
        meta_obj.remove("wave3_last_run_at");
        meta_obj.remove("from_now_cutoff");
        serde_json::to_string(&serde_json::Value::Object(meta_obj))?
    } else {
        "{}".into()
    };
    let cursor = CursorRow {
        source_key: tid.as_str().into(),
        latest_event_at: String::new(),
        source_updated_at: String::new(),
        last_ok_fetched_at: String::new(),
        last_ok_cursor: ok_cursor,
        processed_cursor: proc_cursor,
        writeback_status: "reset".into(),
        last_err: String::new(),
        consecutive_fails: 0,
        meta_json,
    };
    store.insert_events_with_cursor(&[], Some(&cursor))?;
    Ok(())
}

fn clear_whatsapp_stat_cache_for_catchup(store: &mut Store) -> Result<(), CoreError> {
    let Some(mut cur) = store.get_cursor(TaskId::CollectWhatsapp.as_str())? else {
        return Ok(());
    };
    let mut meta: serde_json::Value =
        serde_json::from_str(&cur.meta_json).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(obj) = meta.as_object_mut() {
        obj.remove("db_stat");
        obj.remove("wal_stat");
    }
    cur.meta_json = serde_json::to_string(&meta)?;
    store.insert_events_with_cursor(&[], Some(&cur))?;
    Ok(())
}

fn validate_promise_direction(raw: Option<&str>) -> Result<Option<String>, CoreError> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = val.to_ascii_lowercase();
    match lower.as_str() {
        "i_owe" | "they_owe" | "outbound" | "inbound" => Ok(Some(lower)),
        _ => Err(CoreError::InvalidInput(format!(
            "invalid --direction '{val}' (expected i_owe or they_owe)"
        ))),
    }
}

fn validate_promise_status(raw: Option<&str>) -> Result<Option<String>, CoreError> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = val.to_ascii_lowercase();
    match lower.as_str() {
        "todo" | "doing" | "overdue" | "open" | "done" | "cancelled" => Ok(Some(lower)),
        _ => Err(CoreError::InvalidInput(format!(
            "invalid --status '{val}' (expected todo, doing, overdue, open, done, or cancelled)"
        ))),
    }
}

fn validate_run_status(raw: Option<&str>) -> Result<Option<String>, CoreError> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = val.to_ascii_lowercase();
    match lower.as_str() {
        "ok" | "partial" | "fail" | "dry_run" | "skipped" => Ok(Some(lower)),
        _ => Err(CoreError::InvalidInput(format!(
            "invalid --status '{val}' (expected ok, partial, fail, dry_run, or skipped)"
        ))),
    }
}

async fn trigger_osascript_argv_fallback(title: &str, body: &str) -> bool {
    let red_title = redact(title).text.replace('\0', "");
    let red_body = redact(body).text.replace('\0', "");
    let args = [
        "-e",
        "on run argv",
        "-e",
        "display notification (item 1 of argv) with title (item 2 of argv)",
        "-e",
        "end run",
        "--",
        red_body.as_str(),
        red_title.as_str(),
    ];
    matches!(
        run_command(ProcRequest {
            program: "osascript",
            args: &args,
            cwd: None,
            extra_env: &[],
            timeout: std::time::Duration::from_secs(10),
            max_output_bytes: 64 * 1024,
        })
        .await,
        Ok(out) if !out.timed_out && out.exit_code == 0
    )
}

fn humanize_watchdog_reason_zh(reason: &str) -> String {
    let trimmed = reason.trim();
    if let Some(rest) = trimmed.strip_prefix("monitor_config.json load failed: ") {
        return format!("配置文件 monitor_config.json 读取失败：{rest}");
    }
    if trimmed == "assistant.db missing" {
        return "本地数据库 assistant.db 缺失".into();
    }
    if trimmed == "assistant.db SQLite/FTS5 integrity check failed" {
        return "本地数据库完整性或全文索引校验失败".into();
    }
    if let Some(rest) = trimmed.strip_prefix("assistant.db integrity query failed: ") {
        return format!("本地数据库完整性查询失败：{rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("assistant.db open/integrity failed: ") {
        return format!("本地数据库打开或校验失败：{rest}");
    }
    if trimmed == "health.json is stale (>24h)" {
        return "健康状态超过 24 小时未更新".into();
    }
    if trimmed == "health.json missing valid updated_at timestamp" {
        return "健康状态缺少有效更新时间".into();
    }
    if trimmed == "health.json reports db_integrity_ok=false" {
        return "健康状态报告本地数据库完整性异常".into();
    }
    if let Some(rest) = trimmed.strip_prefix("source ") {
        if let Some((source_key, count_part)) = rest.split_once(" has ") {
            let count = count_part.trim_end_matches(" consecutive failures");
            let label = match source_key {
                "collect_wechat" => "微信采集",
                "collect_whatsapp" => "WhatsApp 采集",
                "collect_feishu" => "飞书与邮箱",
                "collect_dev" => "研发与 Git",
                "pipeline_invoice" => "发票流水线",
                "pipeline_voice" => "录音与纪要",
                "job_digest_and_health" => "晨报与自检",
                other => other,
            };
            return format!("{label}连续失败 {count} 次");
        }
    }
    if trimmed == "daemon is not running (locks/daemon.lock not held)" {
        return "后台常驻服务未运行".into();
    }
    if trimmed == "daemon.last_heartbeat_at is stale (>24h)" {
        return "后台服务心跳超过 24 小时未更新".into();
    }
    if trimmed == "daemon.last_heartbeat_at is missing or invalid" {
        return "后台服务心跳时间缺失或无效".into();
    }
    if trimmed == "lark_event_connected is false in live non-paused mode" {
        return "飞书实时事件监听未连接（正式运行中）".into();
    }
    if trimmed == "health.json is missing" {
        return "健康状态文件缺失".into();
    }
    if let Some(rest) = trimmed.strip_prefix("health.json corrupt: ") {
        return format!("健康状态文件已损坏：{rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("health.json unreadable: ") {
        return format!("健康状态文件无法读取：{rest}");
    }
    trimmed.to_owned()
}

const WATCHDOG_ALERT_TITLE_ZH: &str = "AI助理 后台自检告警";
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Copy-truncates any regular `*.log` file under `<home>/logs/` that exceeds `max_bytes`,
/// keeping one `.1` backup (mode `0600`) while preserving the original inode so long-lived
/// `launchd` `O_APPEND` descriptors (e.g. `daemon.stderr.log`) keep writing cleanly.
fn rotate_oversized_logs(home: &Path, max_bytes: u64) -> usize {
    let logs_dir = home.join("logs");
    let Ok(dir_meta) = fs::symlink_metadata(&logs_dir) else {
        return 0;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&logs_dir) else {
        return 0;
    };
    let mut rotated = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name_str) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name_str.ends_with(".log") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() <= max_bytes {
            continue;
        }
        let backup_path = logs_dir.join(format!("{name_str}.1"));
        if let Ok(bm) = fs::symlink_metadata(&backup_path) {
            if bm.file_type().is_symlink() || !bm.file_type().is_file() {
                continue;
            }
        }
        let tmp_path = logs_dir.join(format!(".{name_str}.1.tmp.{}", std::process::id()));
        let copy_res = (|| -> io::Result<()> {
            let mut src = OpenOptions::new().read(true).write(true).open(&path)?;
            let mut dst = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)?;
            io::copy(&mut src, &mut dst)?;
            dst.sync_all()?;
            drop(dst);
            fs::rename(&tmp_path, &backup_path)?;
            src.set_len(0)?;
            Ok(())
        })();
        match copy_res {
            Ok(()) => rotated += 1,
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                tracing::warn!(
                    log_file = %name_str,
                    error = %redact(&err.to_string()).text,
                    "failed to rotate oversized log file"
                );
            }
        }
    }
    rotated
}

async fn run_watchdog(home: &Path, cli_dry_run: bool, now: DateTime<Local>) -> WatchdogReport {
    let _ = rotate_oversized_logs(home, MAX_LOG_FILE_BYTES);
    let daemon_lock = resolve_lock_path(home, "daemon.lock");
    let daemon_running = matches!(
        FlockGuard::acquire(&daemon_lock, true),
        Err(CoreError::LockBusy(_))
    );

    let mut reasons = Vec::new();
    let config = match Config::load_snapshot(home) {
        Ok(cfg) => Some(cfg),
        Err(err) => {
            reasons.push(format!("monitor_config.json load failed: {err}"));
            None
        }
    };

    let db_path = home.join("assistant.db");
    if !db_path.is_file() {
        reasons.push("assistant.db missing".into());
    } else {
        match Store::open(&db_path) {
            Ok(store) => match store.check_integrity() {
                Ok(integrity) => {
                    if !(integrity.sqlite_integrity_ok
                        && integrity.fts_integrity_ok
                        && integrity.counts_match)
                    {
                        reasons.push("assistant.db SQLite/FTS5 integrity check failed".into());
                    }
                }
                Err(err) => {
                    reasons.push(format!("assistant.db integrity query failed: {err}"));
                }
            },
            Err(err) => {
                reasons.push(format!("assistant.db open/integrity failed: {err}"));
            }
        }
    }

    let live_non_paused = config
        .as_ref()
        .is_some_and(|c| !c.global.paused && !c.global.dry_run);

    let health_path = home.join("health.json");
    match read_json_or_quarantine::<HealthState>(&health_path) {
        Ok(health) => {
            match DateTime::parse_from_rfc3339(health.updated_at.trim()) {
                Ok(ts) => {
                    if now.signed_duration_since(ts) > Duration::hours(24) {
                        reasons.push("health.json is stale (>24h)".into());
                    }
                }
                Err(_) => {
                    reasons.push("health.json missing valid updated_at timestamp".into());
                }
            }

            if !health.checks.db_integrity_ok {
                reasons.push("health.json reports db_integrity_ok=false".into());
            }

            for (source_key, src) in &health.sources {
                let enabled = config
                    .as_ref()
                    .and_then(|c| c.tasks.get(source_key))
                    .is_none_or(|t| t.enabled);
                if enabled && src.consecutive_fails >= 2 {
                    reasons.push(format!(
                        "source {source_key} has {} consecutive failures",
                        src.consecutive_fails
                    ));
                }
            }

            let daemon_expected = live_non_paused || daemon_running || health.daemon.pid > 0;
            if daemon_expected {
                if !daemon_running {
                    reasons.push("daemon is not running (locks/daemon.lock not held)".into());
                }
                match DateTime::parse_from_rfc3339(health.daemon.last_heartbeat_at.trim()) {
                    Ok(hb) => {
                        if now.signed_duration_since(hb) > Duration::hours(24) {
                            reasons.push("daemon.last_heartbeat_at is stale (>24h)".into());
                        }
                    }
                    Err(_) => {
                        reasons.push("daemon.last_heartbeat_at is missing or invalid".into());
                    }
                }
            }

            if live_non_paused && health.network_online && !health.daemon.lark_event_connected {
                reasons.push("lark_event_connected is false in live non-paused mode".into());
            }
        }
        Err(CoreError::NotFound(_)) => {
            reasons.push("health.json is missing".into());
            if live_non_paused && !daemon_running {
                reasons.push("daemon is not running (locks/daemon.lock not held)".into());
            }
        }
        Err(CoreError::CorruptState(msg)) => {
            reasons.push(format!("health.json corrupt: {msg}"));
        }
        Err(err) => {
            reasons.push(format!("health.json unreadable: {err}"));
        }
    }

    let reasons: Vec<String> = reasons.into_iter().map(|r| redact(&r).text).collect();
    let healthy = reasons.is_empty();
    let effective_dry = cli_dry_run || config.as_ref().is_some_and(|c| c.global.dry_run);
    let mut fallback_notified = false;
    if !healthy && !effective_dry {
        let summary_zh = reasons
            .iter()
            .map(|r| humanize_watchdog_reason_zh(r))
            .collect::<Vec<_>>()
            .join("；");
        if let Some(ref cfg) = config {
            if trigger_local_fallback(home, cfg, WATCHDOG_ALERT_TITLE_ZH, &summary_zh)
                .await
                .is_ok()
            {
                fallback_notified = true;
            }
        } else if trigger_osascript_argv_fallback(WATCHDOG_ALERT_TITLE_ZH, &summary_zh).await {
            fallback_notified = true;
        }
    }

    WatchdogReport {
        healthy,
        daemon_running,
        reasons,
        fallback_notified,
        assistant_home: home.display().to_string(),
    }
}

fn init_home(home: &Path, demo: bool) -> Result<(), CoreError> {
    for sub in [
        "daily",
        "weekly",
        "monthly",
        "backups",
        "config_snapshots",
        "voice_inbox/archive",
        "voice_text",
        "logs",
        "locks",
        "run",
    ] {
        fs::create_dir_all(home.join(sub))?;
    }
    fs::set_permissions(home.join("locks"), Permissions::from_mode(0o700))?;
    fs::set_permissions(home.join("run"), Permissions::from_mode(0o700))?;
    let store = Store::open(&home.join("assistant.db"))?;
    let integrity = store.check_integrity()?;
    let health_path = home.join("health.json");
    if !health_path.exists() {
        let now_rfc = Local::now().to_rfc3339();
        let db_ok =
            integrity.sqlite_integrity_ok && integrity.fts_integrity_ok && integrity.counts_match;
        let free_gb = disk_free_gb(home);
        let _ = update_health_locked(home, |h| {
            h.updated_at = now_rfc;
            h.checks.db_integrity_ok = db_ok;
            h.checks.disk_free_gb = free_gb;
        })?;
    }

    if demo {
        let cfg_path = home.join("monitor_config.json");
        if !cfg_path.exists() {
            let demo_cfg = serde_json::json!({
                "schema_version": 1,
                "global": {
                    "paused": false,
                    "notify_window": "09:00-23:00",
                    "allow_hard_p0_night": false,
                    "flood_threshold_msgs": 50,
                    "flood_threshold_hours": 6,
                    "max_concurrent_tasks": 2,
                    "redact_outbound": true,
                    "dry_run": true
                },
                "llm": {
                    "base_url": "https://api.example.com/v1",
                    "default_model": "gpt-4o-mini",
                    "task_models": {},
                    "daily_call_cap": 120,
                    "monthly_call_cap": 2500,
                    "max_response_bytes": 8388608,
                    "max_output_tokens": 65536,
                    "triage_prompt_max_bytes": 400000,
                    "triage_hist_limit_per_chat": 50,
                    "triage_new_events_per_group": 100,
                    "timeout_sec": 180,
                    "allow_insecure_local_test": false
                },
                "tasks": {
                    "collect_wechat": { "enabled": false, "interval_sec": 900, "timeout_sec": 120, "dry_run": true },
                    "collect_whatsapp": { "enabled": false, "interval_sec": 900, "timeout_sec": 60, "dry_run": true },
                    "collect_feishu": { "enabled": false, "interval_sec": 900, "timeout_sec": 180, "dry_run": true },
                    "collect_dev": { "enabled": false, "interval_sec": 1800, "timeout_sec": 90, "dry_run": true },
                    "pipeline_invoice": { "enabled": false, "interval_sec": 900, "timeout_sec": 120, "dry_run": true },
                    "pipeline_voice": { "enabled": false, "interval_sec": 900, "timeout_sec": 600, "dry_run": true },
                    "job_digest_and_health": { "enabled": true, "interval_sec": 3600, "timeout_sec": 180, "dry_run": true }
                },
                "channels": {
                    "wechat": { "mcp_url": "http://127.0.0.1:21454/mcp" },
                    "whatsapp": { "db_path": "", "whitelist_jids": [], "max_batch_rows": 500 },
                    "feishu": { "bot_app_id": "cli_demo_app", "user_open_id": "ou_demo_user" },
                    "dev": {},
                    "invoice": { "expected_buyer_name": "Acme Corp" },
                    "voice": {},
                    "integrations": {}
                },
                "groups": {}
            });
            workbench_core::state::atomic_write_json(&cfg_path, &demo_cfg)?;
        }
        let ent_path = home.join("entities.json");
        if !ent_path.exists() {
            let demo_ent = serde_json::json!({
                "company": "Acme Corp",
                "products": [
                    { "model": "CourseA", "aliases": ["Course-A", "CourseA Pro"] },
                    { "model": "DeskFlow", "aliases": ["ServiceDesk"] }
                ],
                "contacts": [
                    {
                        "name": "Demo User",
                        "role": "owner",
                        "feishu_open_id": "ou_demo_user",
                        "email": "demo@example.com"
                    },
                    {
                        "name": "Vendor Partner",
                        "role": "supplier",
                        "wechat_id": "wxid_demo_partner",
                        "whatsapp_jid": "120363000000000001@g.us"
                    }
                ]
            });
            workbench_core::state::atomic_write_json(&ent_path, &demo_ent)?;
        }
    }
    Ok(())
}

fn mark_cli_db_integrity_failed(home: &Path) {
    let now_rfc = Local::now().to_rfc3339();
    let _ = update_health_locked(home, |h| {
        h.updated_at = now_rfc;
        h.checks.db_integrity_ok = false;
    });
}

fn print_outcome(outcome: &TaskOutcome, compact_json: bool) -> Result<(), CoreError> {
    if compact_json {
        println!("{}", serde_json::to_string(outcome)?);
    } else {
        println!("{}", serde_json::to_string_pretty(outcome)?);
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    if let Err(err) = run_cli().await {
        eprintln!("error: {}", redact(&err.to_string()).text);
        std::process::exit(1);
    }
}

async fn run_cli() -> Result<(), CoreError> {
    let cli = Cli::parse();
    let home = cli.home.unwrap_or_else(resolve_assistant_home);

    match cli.command {
        Commands::Init { demo } => {
            init_home(&home, demo)?;
            println!("Initialized {}", home.display());
        }
        Commands::Run {
            task,
            catch_up,
            reset_cursor,
            from_now,
            force_digest,
            json,
        } => {
            if from_now && (reset_cursor || catch_up) {
                return Err(CoreError::InvalidInput(
                    "cannot combine --from-now with --reset-cursor or --catch-up".into(),
                ));
            }
            let tid: TaskId = task.parse()?;

            if from_now {
                let lock_path = resolve_lock_path(&home, &format!("task_{}.lock", tid.as_str()));
                let _task_guard = FlockGuard::acquire(&lock_path, true)?;
                let db_path = home.join("assistant.db");
                let mut store = match Store::open(&db_path) {
                    Ok(s) => s,
                    Err(err) => {
                        if db_path.exists() {
                            mark_cli_db_integrity_failed(&home);
                        }
                        return Err(err);
                    }
                };
                let now_rfc = Local::now().to_rfc3339();
                store.advance_cursor_from_now(tid.as_str(), &now_rfc)?;
                let outcome = TaskOutcome::ok(tid, "cursor advanced (from_now)");
                print_outcome(&outcome, json)?;
                return Ok(());
            }

            let config = Arc::new(Config::load_snapshot(&home)?);
            if config.global.paused {
                let outcome = TaskOutcome::skipped(tid, "globally paused");
                print_outcome(&outcome, json)?;
                return Ok(());
            }
            if tid != TaskId::PipelineVoice {
                let cfg_for_net = Arc::clone(&config);
                let online = tokio::task::spawn_blocking(move || {
                    workbench_core::net::is_network_online(&cfg_for_net)
                })
                .await
                .unwrap_or(true);
                if !online {
                    let outcome = TaskOutcome::skipped(tid, "offline: no network connectivity");
                    print_outcome(&outcome, json)?;
                    return Ok(());
                }
            }
            let effective_dry_run = cli.dry_run
                || config.global.dry_run
                || config.tasks.get(tid.as_str()).is_some_and(|t| t.dry_run);

            let lock_path = resolve_lock_path(&home, &format!("task_{}.lock", tid.as_str()));
            let _task_guard = match FlockGuard::acquire(&lock_path, true) {
                Ok(g) => g,
                Err(CoreError::LockBusy(_)) => {
                    let outcome = TaskOutcome::skipped(tid, "task already running (flock busy)");
                    print_outcome(&outcome, json)?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            };

            let db_path = home.join("assistant.db");
            let mut raw_store = match Store::open(&db_path) {
                Ok(s) => s,
                Err(err) => {
                    if db_path.exists() {
                        mark_cli_db_integrity_failed(&home);
                    }
                    return Err(err);
                }
            };
            if reset_cursor {
                reset_task_cursor(&mut raw_store, tid)?;
            } else if catch_up && tid == TaskId::CollectWhatsapp {
                clear_whatsapp_stat_cache_for_catchup(&mut raw_store)?;
            }

            let store = Arc::new(Mutex::new(raw_store));
            let llm = LlmClient::from_optional_key(&config, get_llm_api_key().ok()).map(Arc::new);
            let ctx = TaskContext {
                assistant_home: home,
                config: Arc::clone(&config),
                store,
                llm,
                notifier: Arc::new(NotifyDispatcher::new()),
                dry_run: effective_dry_run,
                force_digest,
                now: Local::now(),
            };
            let outcome = dispatch_task(tid, &ctx).await?;
            print_outcome(&outcome, json)?;
        }
        Commands::Tick => {
            let report = scheduler::run_tick(&home, cli.dry_run).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Commands::Daemon => {
            let _ = rotate_oversized_logs(&home, MAX_LOG_FILE_BYTES);
            daemon::run_daemon(&home, cli.dry_run).await?;
        }
        Commands::Health { json } => {
            let db_path = home.join("assistant.db");
            let health_path = home.join("health.json");
            let mut state = match read_json_or_quarantine::<HealthState>(&health_path) {
                Ok(h) => h,
                Err(CoreError::NotFound(_)) | Err(CoreError::CorruptState(_)) => {
                    HealthState::default()
                }
                Err(e) => return Err(e),
            };
            match Store::open(&db_path).and_then(|store| store.check_integrity()) {
                Ok(integrity) => {
                    let db_ok = integrity.sqlite_integrity_ok
                        && integrity.fts_integrity_ok
                        && integrity.counts_match;
                    state.checks.db_integrity_ok = db_ok;
                    if !db_ok {
                        mark_cli_db_integrity_failed(&home);
                    }
                    let out = serde_json::json!({
                        "integrity": integrity,
                        "health": state,
                    });
                    if json {
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                            "db_integrity={} fts_match={} paused={}",
                            integrity.sqlite_integrity_ok && integrity.fts_integrity_ok,
                            integrity.counts_match,
                            state.global_paused
                        );
                    }
                }
                Err(err) => {
                    state.checks.db_integrity_ok = false;
                    mark_cli_db_integrity_failed(&home);
                    let integrity = workbench_core::store::IntegrityReport {
                        sqlite_integrity_ok: false,
                        fts_integrity_ok: false,
                        events_count: 0,
                        fts_docsize_count: 0,
                        counts_match: false,
                    };
                    if json {
                        let out = serde_json::json!({
                            "integrity": integrity,
                            "health": state,
                            "error": redact(&err.to_string()).text,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                            "db_integrity=false fts_match=false paused={}",
                            state.global_paused
                        );
                    }
                    return Err(err);
                }
            }
        }
        Commands::LlmTest {
            base_url,
            model,
            allow_insecure_local_test,
            json,
        } => {
            let cfg_path = home.join("monitor_config.json");
            let loaded_cfg: Option<Config> = fs::read(&cfg_path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<Config>(&raw).ok());
            let saved_base_url = loaded_cfg.as_ref().map(|c| c.llm.base_url.clone());
            let mut cfg = if let Some(url) = base_url {
                let mut base = match loaded_cfg {
                    Some(c) => c,
                    None => serde_json::from_value::<Config>(serde_json::json!({
                        "schema_version": 1,
                        "global": { "redact_outbound": true, "dry_run": true },
                        "llm": {
                            "base_url": "https://api.example.com/v1",
                            "default_model": "probe",
                            "timeout_sec": 8,
                            "allow_insecure_local_test": false
                        },
                        "channels": {}
                    }))?,
                };
                base.llm.base_url = url;
                // Explicit --base-url override fails closed unless --allow-insecure-local-test is explicitly set.
                base.llm.allow_insecure_local_test = allow_insecure_local_test;
                base.validate()?;
                base
            } else {
                let raw = fs::read(&cfg_path).map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        CoreError::NotFound(format!("missing state file: {}", cfg_path.display()))
                    } else {
                        CoreError::Io(err)
                    }
                })?;
                let mut parsed: Config = serde_json::from_slice(&raw)?;
                if allow_insecure_local_test {
                    parsed.llm.allow_insecure_local_test = true;
                }
                parsed.validate()?;
                parsed
            };

            if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
                cfg.llm.default_model = m;
            }

            // Never send the Keychain API key to an overridden --base-url on a different origin.
            let api_key = if saved_base_url
                .as_deref()
                .is_some_and(|saved| same_url_origin(saved, &cfg.llm.base_url))
            {
                get_llm_api_key().ok()
            } else {
                None
            };
            let client = LlmClient::new_for_probe(&cfg, api_key)?;
            let status_code = client.probe_models().await?;
            let safe_url = sanitize_url_for_display(&cfg.llm.base_url);
            if json {
                let out = serde_json::json!({
                    "ok": (200..300).contains(&status_code),
                    "reachable": true,
                    "status_code": status_code,
                    "base_url": safe_url,
                    "model": cfg.llm.default_model,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "llm_reachable=true status_code={} base_url={}",
                    status_code, safe_url
                );
            }
        }
        Commands::RedactTest { text, file, json } => {
            let input = match (text, file) {
                (Some(t), _) => t,
                (None, Some(f)) => fs::read_to_string(f)?,
                (None, None) => {
                    return Err(CoreError::InvalidInput(
                        "provide --text <str> or --file <path>".into(),
                    ));
                }
            };
            let res = redact(&input);
            if json {
                let out = serde_json::json!({
                    "redacted": res.text,
                    "total_replacements": res.total_replacements,
                    "counts": res.counts,
                });
                println!("{}", serde_json::to_string(&out)?);
            } else {
                println!("{}", res.text);
            }
        }
        Commands::Invoice { sub } => match sub {
            InvoiceCmd::Unlock {
                job_id,
                resolution,
                approval_code,
            } => {
                let mut store = Store::open(&home.join("assistant.db"))?;
                store.unlock_invoice_job(job_id, &resolution, approval_code.as_deref())?;
                println!("Unlocked invoice job {job_id} -> {resolution}");
            }
        },
        Commands::Watchdog { json: _ } => {
            let report = run_watchdog(&home, cli.dry_run, Local::now()).await;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.healthy {
                return Err(CoreError::Internal(format!(
                    "watchdog unhealthy: {}",
                    report.reasons.join("; ")
                )));
            }
        }
        Commands::Eval { fixtures } => {
            let summary = eval::run_eval(&fixtures)?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            if summary.failed > 0 {
                return Err(CoreError::Internal(format!(
                    "{} eval fixtures failed",
                    summary.failed
                )));
            }
        }
        Commands::LaunchdTemplates {
            out,
            bin,
            label_prefix,
        } => {
            let paths = launchd::run_launchd_templates(&out, &bin, &home, &label_prefix)?;
            println!("{}", serde_json::to_string_pretty(&paths)?);
        }
        Commands::Search {
            query,
            channel,
            since,
            limit,
            json,
        } => {
            let since_rfc = match since.as_deref() {
                Some(raw) => Some(parse_since_arg(raw, Local::now())?),
                None => None,
            };
            let store = Store::open(&home.join("assistant.db"))?;
            let rows = store.search_events_filtered(
                &query,
                channel.as_deref(),
                since_rfc.as_deref(),
                limit,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in rows {
                    println!(
                        "[{}] {} ({}) {}",
                        r.occurred_at, r.channel, r.sender, r.body
                    );
                }
            }
        }
        Commands::Backfill {
            chat_id,
            keyword,
            task,
            since,
            from_now,
            limit,
            json,
        } => match (chat_id, task) {
            (Some(_), Some(_)) => {
                return Err(CoreError::InvalidInput(
                    "cannot combine --chat-id and --task in backfill".into(),
                ));
            }
            (Some(cid), None) => {
                if from_now {
                    return Err(CoreError::InvalidInput(
                        "cannot combine --chat-id with --from-now".into(),
                    ));
                }
                let since_rfc = match since.as_deref() {
                    Some(raw) => Some(parse_since_arg(raw, Local::now())?),
                    None => None,
                };
                let store = Store::open(&home.join("assistant.db"))?;
                let rows = store.backfill_chat_events(
                    &cid,
                    keyword.as_deref().unwrap_or(""),
                    since_rfc.as_deref(),
                    limit,
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&rows)?);
                } else {
                    for r in rows {
                        println!(
                            "[{}] {} ({}) {}",
                            r.occurred_at, r.channel, r.sender, r.body
                        );
                    }
                }
            }
            (None, Some(task_str)) => {
                if keyword.is_some() {
                    return Err(CoreError::InvalidInput(
                        "cannot combine --task with --keyword in backfill".into(),
                    ));
                }
                let tid: TaskId = task_str.parse()?;
                if from_now && since.is_some() {
                    return Err(CoreError::InvalidInput(
                        "cannot combine --from-now and --since".into(),
                    ));
                }
                let validated_since = if from_now {
                    None
                } else if let Some(since_raw) = since {
                    if tid == TaskId::CollectWhatsapp {
                        return Err(CoreError::InvalidInput(
                            "collect_whatsapp uses numeric Z_PK cursor; use --from-now or `run --task collect_whatsapp --reset-cursor`".into(),
                        ));
                    }
                    Some(parse_since_arg(&since_raw, Local::now())?)
                } else {
                    return Err(CoreError::InvalidInput(
                        "backfill --task requires --from-now or --since".into(),
                    ));
                };

                let lock_path = resolve_lock_path(&home, &format!("task_{}.lock", tid.as_str()));
                let _task_guard = FlockGuard::acquire(&lock_path, true)?;
                let mut store = Store::open(&home.join("assistant.db"))?;
                if from_now {
                    let now_rfc = Local::now().to_rfc3339();
                    store.advance_cursor_from_now(tid.as_str(), &now_rfc)?;
                    if json {
                        let out = serde_json::json!({
                            "advanced": tid.as_str(),
                            "mode": "from_now",
                            "timestamp": now_rfc,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Advanced cursor from now for {}", tid.as_str());
                    }
                } else if let Some(since_rfc) = validated_since {
                    let prev = store.get_cursor(tid.as_str())?;
                    let mut meta_obj = prev
                        .as_ref()
                        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c.meta_json).ok())
                        .and_then(|v| match v {
                            serde_json::Value::Object(map) => Some(map),
                            _ => None,
                        })
                        .unwrap_or_default();
                    if tid == TaskId::CollectFeishu {
                        if let Some(chat_cursors) = meta_obj
                            .get_mut("chat_cursors")
                            .and_then(|v| v.as_object_mut())
                        {
                            for val in chat_cursors.values_mut() {
                                *val = serde_json::Value::String(since_rfc.clone());
                            }
                        }
                    } else if tid == TaskId::CollectWechat {
                        meta_obj.remove("from_now_cutoff");
                    }
                    let preserved_meta =
                        serde_json::to_string(&serde_json::Value::Object(meta_obj))?;
                    let preserved_proc = prev
                        .as_ref()
                        .map(|c| c.processed_cursor.clone())
                        .unwrap_or_default();
                    let cursor = CursorRow {
                        source_key: tid.as_str().into(),
                        latest_event_at: since_rfc.clone(),
                        source_updated_at: since_rfc.clone(),
                        last_ok_fetched_at: String::new(),
                        last_ok_cursor: since_rfc.clone(),
                        processed_cursor: preserved_proc,
                        writeback_status: "backfill_pending".into(),
                        last_err: String::new(),
                        consecutive_fails: 0,
                        meta_json: preserved_meta,
                    };
                    store.insert_events_with_cursor(&[], Some(&cursor))?;
                    if json {
                        let out = serde_json::json!({
                            "task": tid.as_str(),
                            "mode": "since",
                            "since": since_rfc,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                            "Scheduled backfill cursor reset for {} since {}",
                            tid.as_str(),
                            since_rfc
                        );
                    }
                }
            }
            (None, None) => {
                return Err(CoreError::InvalidInput(
                    "provide --chat-id <id> [--keyword <kw>] or --task <tid> --from-now".into(),
                ));
            }
        },
        Commands::Promises {
            direction,
            status,
            limit,
            json,
        } => {
            let dir_clean = validate_promise_direction(direction.as_deref())?;
            let status_clean = validate_promise_status(status.as_deref())?;
            let store = Store::open(&home.join("assistant.db"))?;
            let rows = store.list_promises_filtered(
                dir_clean.as_deref(),
                status_clean.as_deref(),
                limit,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in rows {
                    println!(
                        "#{} [{}|{}] {} (due: {})",
                        r.id, r.direction, r.status, r.text, r.due
                    );
                }
            }
        }
        Commands::Issues {
            bucket,
            limit,
            json,
        } => {
            let store = Store::open(&home.join("assistant.db"))?;
            let rows = store.list_issues(bucket.as_deref(), limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in rows {
                    println!(
                        "#{} [{}|{}] x{} {}",
                        r.id, r.bucket, r.model_or_vendor, r.occurrence_count, r.symptom
                    );
                }
            }
        }
        Commands::Notifications {
            dedup_key,
            limit,
            json,
        } => {
            let store = Store::open(&home.join("assistant.db"))?;
            let rows = store.list_notifications_filtered(dedup_key.as_deref(), limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in rows {
                    println!("#{} [{}|{}] {}", r.id, r.status, r.priority, r.title);
                }
            }
        }
        Commands::Runs {
            task,
            status,
            limit,
            json,
        } => {
            let status_clean = validate_run_status(status.as_deref())?;
            let store = Store::open(&home.join("assistant.db"))?;
            let rows = store.list_runs_filtered(task.as_deref(), status_clean.as_deref(), limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in rows {
                    println!(
                        "#{} {} [{}] fetched={} inserted={} llm={}",
                        r.id, r.task_id, r.status, r.fetched_count, r.inserted_count, r.llm_calls
                    );
                }
            }
        }
        Commands::ItemUpdate {
            id,
            status,
            note,
            snooze_until,
            json,
        } => {
            let mut store = Store::open(&home.join("assistant.db"))?;
            let now_rfc = Local::now().to_rfc3339();
            let updated = store.update_item_status_and_note(
                id,
                status.as_deref(),
                note.as_deref(),
                snooze_until.as_deref(),
                &now_rfc,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&updated)?);
            } else {
                println!(
                    "Updated item #{} [{}] note={} snoozed_until={}",
                    updated.id, updated.status, updated.resolution_note, updated.snoozed_until
                );
            }
        }
        Commands::PromiseUpdate {
            id,
            status,
            note,
            json,
        } => {
            let mut store = Store::open(&home.join("assistant.db"))?;
            let now_rfc = Local::now().to_rfc3339();
            let updated = store.update_promise_status_and_note(
                id,
                status.as_deref(),
                note.as_deref(),
                &now_rfc,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&updated)?);
            } else {
                println!(
                    "Updated promise #{} [{}] note={}",
                    updated.id, updated.status, updated.resolution_note
                );
            }
        }
        Commands::IssueUpdate { id, fix, json } => {
            let mut store = Store::open(&home.join("assistant.db"))?;
            let now_rfc = Local::now().to_rfc3339();
            let updated = store.update_recurring_issue_fix(id, &fix, &now_rfc)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&updated)?);
            } else {
                println!(
                    "Updated recurring issue #{} fix={}",
                    updated.id, updated.root_cause_or_fix
                );
            }
        }
        Commands::IssueDelete { id, json } => {
            let mut store = Store::open(&home.join("assistant.db"))?;
            let deleted = store.delete_recurring_issue(id)?;
            if !deleted {
                return Err(CoreError::NotFound(format!(
                    "recurring issue #{id} not found"
                )));
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "id": id,
                        "deleted": true
                    }))?
                );
            } else {
                println!("Deleted recurring issue #{id}");
            }
        }
        Commands::PersonaRuleUpsert {
            bucket,
            category,
            text,
            status,
            note,
            json,
        } => {
            let mut store = Store::open(&home.join("assistant.db"))?;
            let now_rfc = Local::now().to_rfc3339();
            let rule = store
                .upsert_persona_rule(&bucket, &category, &text, &status, 1, &note, &now_rfc)?;
            if let Err(err) = workbench_tasks::persona_learner::export_local_persona_files(
                &home, &store, &now_rfc,
            ) {
                tracing::warn!(
                    error = %redact(&err.to_string()).text,
                    "export_local_persona_files failed after persona rule upsert"
                );
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "rule": rule
                    }))?
                );
            } else {
                println!(
                    "Upserted persona rule #{} [{}|{}|{}] {}",
                    rule.id, rule.audience_bucket, rule.category, rule.status, rule.rule_text
                );
            }
        }
        Commands::PersonaRuleUpdate {
            id,
            status,
            text,
            json,
        } => {
            if status.is_none() && text.is_none() {
                return Err(CoreError::InvalidInput(
                    "at least one of --status or --text must be provided".into(),
                ));
            }
            let mut store = Store::open(&home.join("assistant.db"))?;
            let effective_status = match status {
                Some(s) => s,
                None => store
                    .get_persona_rule_by_id(id)?
                    .map(|r| r.status)
                    .ok_or_else(|| CoreError::NotFound(format!("persona rule #{id} not found")))?,
            };
            let now_rfc = Local::now().to_rfc3339();
            let rule = store
                .update_persona_rule_status(id, &effective_status, text.as_deref(), &now_rfc)?
                .ok_or_else(|| CoreError::NotFound(format!("persona rule #{id} not found")))?;
            if let Err(err) = workbench_tasks::persona_learner::export_local_persona_files(
                &home, &store, &now_rfc,
            ) {
                tracing::warn!(
                    error = %redact(&err.to_string()).text,
                    "export_local_persona_files failed after persona rule update"
                );
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "rule": rule
                    }))?
                );
            } else {
                println!(
                    "Updated persona rule #{} [{}] {}",
                    rule.id, rule.status, rule.rule_text
                );
            }
        }
        Commands::PersonaRuleDelete { id, json } => {
            let mut store = Store::open(&home.join("assistant.db"))?;
            let deleted = store.delete_persona_rule(id)?;
            if !deleted {
                return Err(CoreError::NotFound(format!("persona rule #{id} not found")));
            }
            let now_rfc = Local::now().to_rfc3339();
            if let Err(err) = workbench_tasks::persona_learner::export_local_persona_files(
                &home, &store, &now_rfc,
            ) {
                tracing::warn!(
                    error = %redact(&err.to_string()).text,
                    "export_local_persona_files failed after persona rule delete"
                );
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "id": id,
                        "deleted": true
                    }))?
                );
            } else {
                println!("Deleted persona rule #{id}");
            }
        }
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_since_arg_supports_relative_and_rfc3339_and_rejects_garbage() {
        let now = Local.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let d7 = parse_since_arg("7d", now).unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&d7).unwrap(),
            (now - Duration::days(7)).fixed_offset()
        );
        let h24 = parse_since_arg("24h", now).unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&h24).unwrap(),
            (now - Duration::hours(24)).fixed_offset()
        );
        let exact = parse_since_arg("2026-12-15T09:00:00+08:00", now).unwrap();
        assert_eq!(exact, "2026-12-15T09:00:00+08:00");
        assert!(parse_since_arg("not-a-since", now).is_err());
        assert!(parse_since_arg("", now).is_err());
        assert!(parse_since_arg("-5d", now).is_err());
    }

    #[test]
    fn url_origin_match_and_sanitize_for_display() {
        assert!(same_url_origin(
            "https://api.example.com/v1",
            "https://API.EXAMPLE.COM:443/models"
        ));
        assert!(!same_url_origin(
            "https://api.example.com/v1",
            "https://evil.example.com/v1"
        ));
        assert!(!same_url_origin(
            "https://api.example.com/v1",
            "http://api.example.com/v1"
        ));
        let clean =
            sanitize_url_for_display("https://user:pass@api.example.com/v1?api_key=abc#frag");
        assert!(
            !clean.contains("user")
                && !clean.contains("pass")
                && !clean.contains("abc")
                && !clean.contains("frag")
        );
        assert!(clean.contains("https://api.example.com/v1"));
    }

    #[test]
    fn rotate_oversized_logs_preserves_inode_caps_backups_and_skips_symlinks() {
        use std::io::Write;
        use std::os::unix::fs::{symlink, MetadataExt};

        let tmp = std::env::temp_dir().join(format!(
            "wb_log_rotate_test_{}_{}",
            std::process::id(),
            Local::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let logs = tmp.join("logs");
        fs::create_dir_all(&logs).unwrap();

        let big_log = logs.join("scheduler.stdout.log");
        let small_log = logs.join("daemon.stderr.log");
        let outside_target = tmp.join("outside.txt");
        let link_log = logs.join("evil.log");

        fs::write(&big_log, vec![b'A'; 2048]).unwrap();
        fs::write(&small_log, b"small").unwrap();
        fs::write(&outside_target, vec![b'Z'; 4096]).unwrap();
        symlink(&outside_target, &link_log).unwrap();

        let orig_ino = fs::metadata(&big_log).unwrap().ino();
        let mut append_handle = OpenOptions::new().append(true).open(&big_log).unwrap();

        let rotated = rotate_oversized_logs(&tmp, 1024);
        assert_eq!(rotated, 1);

        // Inode preserved, active file truncated to 0, backup has full old content with 0600 mode.
        let after_meta = fs::metadata(&big_log).unwrap();
        assert_eq!(after_meta.ino(), orig_ino);
        assert_eq!(after_meta.len(), 0);
        let backup = logs.join("scheduler.stdout.log.1");
        assert_eq!(fs::read(&backup).unwrap(), vec![b'A'; 2048]);
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Existing O_APPEND writer continues writing from offset 0 into the same inode.
        append_handle.write_all(b"after_rotate\n").unwrap();
        append_handle.flush().unwrap();
        assert_eq!(fs::read(&big_log).unwrap(), b"after_rotate\n");

        // Small log and symlink target are untouched.
        assert_eq!(fs::read(&small_log).unwrap(), b"small");
        assert_eq!(fs::read(&outside_target).unwrap(), vec![b'Z'; 4096]);
        assert!(!logs.join("evil.log.1").exists());

        // Second rotation overwrites .1 cleanly rather than accumulating extra backups.
        fs::write(&big_log, vec![b'B'; 1500]).unwrap();
        assert_eq!(rotate_oversized_logs(&tmp, 1024), 1);
        assert_eq!(fs::read(&backup).unwrap(), vec![b'B'; 1500]);
        assert_eq!(fs::metadata(&big_log).unwrap().len(), 0);

        let _ = fs::remove_dir_all(&tmp);
    }
}
