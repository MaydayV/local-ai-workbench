use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Local, Timelike, Weekday};
use serde::Serialize;
use tokio::sync::{Mutex, Semaphore};

use workbench_core::config::Config;
#[cfg(test)]
use workbench_core::keychain::get_llm_api_key;
#[cfg(test)]
use workbench_core::llm_client::LlmClient;
use workbench_core::net::is_network_online;
use workbench_core::notify::{FlushedDelivery, NotifyDispatcher};
use workbench_core::proc::{run_command, ProcRequest, DEFAULT_MAX_OUTPUT_BYTES};
use workbench_core::redact::redact;
use workbench_core::rusqlite::{params, OptionalExtension};
use workbench_core::state::{resolve_lock_path, update_health_locked, FlockGuard};
use workbench_core::store::{NewRun, Store, TaskScheduleRow};
use workbench_core::CoreError;
#[cfg(test)]
use workbench_tasks::{dispatch_task, TaskContext};
use workbench_tasks::{TaskId, TaskOutcome};

const SCHEDULE_JITTER_SLACK_SEC: i64 = 30;
const MAX_STDERR_SUMMARY_BYTES: usize = 512;

#[derive(Debug, Clone, Serialize)]
pub struct TickReport {
    pub paused: bool,
    #[serde(default)]
    pub offline: bool,
    pub flushed_pending: usize,
    pub flood_collapsed: bool,
    pub failed_tasks: usize,
    pub outcomes: Vec<TaskOutcome>,
}

fn daily_slot_key(now: DateTime<Local>) -> String {
    format!("daily:{}", now.format("%Y-%m-%d"))
}

fn weekly_slot_key(now: DateTime<Local>) -> String {
    let iso = now.iso_week();
    format!("weekly:{:04}-W{:02}", iso.year(), iso.week())
}

fn monthly_slot_key(now: DateTime<Local>) -> String {
    format!("monthly:{}", now.format("%Y-%m"))
}

fn is_last_two_days_of_month(now: DateTime<Local>) -> bool {
    (now + chrono::Duration::days(2)).month() != now.month()
}

fn slot_covers(last_slot_key: &str, token: &str) -> bool {
    last_slot_key.split('|').any(|part| part == token)
}

fn is_interval_due(now: DateTime<Local>, last_ts: Option<&str>, interval_sec: u64) -> bool {
    let Some(ts) = last_ts.filter(|s| !s.trim().is_empty()) else {
        return true;
    };
    let Ok(prev) = DateTime::parse_from_rfc3339(ts) else {
        return true;
    };
    let elapsed = now.signed_duration_since(prev).num_seconds();
    let interval = i64::try_from(interval_sec).unwrap_or(i64::MAX);
    elapsed.saturating_add(SCHEDULE_JITTER_SLACK_SEC) >= interval
}

pub(crate) fn is_task_due(
    tid: TaskId,
    now: DateTime<Local>,
    schedule: Option<&TaskScheduleRow>,
    cursor_last_ok: Option<&str>,
    interval_sec: u64,
) -> bool {
    let last_ts = schedule
        .map(|s| s.last_run_at.as_str())
        .filter(|s| !s.trim().is_empty())
        .or(cursor_last_ok);

    let interval_due = is_interval_due(now, last_ts, interval_sec);
    if tid != TaskId::JobDigestAndHealth {
        return interval_due;
    }

    if interval_due {
        return true;
    }

    let last_slot_key = schedule.map(|s| s.last_slot_key.as_str()).unwrap_or("");
    let daily_key = daily_slot_key(now);
    if now.hour() >= 9 && !slot_covers(last_slot_key, &daily_key) {
        return true;
    }

    let weekly_key = weekly_slot_key(now);
    if now.weekday() == Weekday::Sun && now.hour() >= 21 && !slot_covers(last_slot_key, &weekly_key)
    {
        return true;
    }

    let monthly_key = monthly_slot_key(now);
    is_last_two_days_of_month(now) && now.hour() >= 9 && !slot_covers(last_slot_key, &monthly_key)
}

fn resolve_task_runner_bin() -> Result<Option<PathBuf>, CoreError> {
    if let Ok(override_bin) = std::env::var("ASSISTANT_CORE_BIN") {
        let trimmed = override_bin.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(Some(p));
            }
            return Err(CoreError::NotFound(format!(
                "ASSISTANT_CORE_BIN not found: {}",
                p.display()
            )));
        }
    }

    let exe = std::env::current_exe()?;

    #[cfg(test)]
    {
        if exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "assistant-core")
        {
            Ok(Some(exe))
        } else {
            Ok(None)
        }
    }

    #[cfg(not(test))]
    {
        Ok(Some(exe))
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

fn parse_task_outcome_stdout(stdout: &[u8]) -> Result<TaskOutcome, serde_json::Error> {
    match serde_json::from_slice::<TaskOutcome>(stdout) {
        Ok(o) => Ok(o),
        Err(first_err) => {
            let text = String::from_utf8_lossy(stdout);
            if let Some(last_line) = text.lines().rev().find(|l| !l.trim().is_empty()) {
                serde_json::from_str::<TaskOutcome>(last_line.trim())
            } else {
                Err(first_err)
            }
        }
    }
}

fn looks_like_db_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("sqlite")
        || lower.contains("database")
        || lower.contains("corrupt")
        || lower.contains("malformed")
        || lower.contains("disk i/o")
}

fn mark_scheduler_db_unhealthy(home: &Path, paused: bool) {
    let now_rfc = Local::now().to_rfc3339();
    let _ = update_health_locked(home, |health| {
        health.updated_at = now_rfc;
        health.global_paused = paused;
        health.checks.db_integrity_ok = false;
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_scheduler_failure(
    home: &Path,
    store: &Arc<Mutex<Store>>,
    config: &Config,
    tid: TaskId,
    started_at: String,
    duration_ms: i64,
    exit_code: i32,
    raw_err: &str,
) -> TaskOutcome {
    let err_msg = redact(raw_err).text;
    let finished_at = Local::now().to_rfc3339();
    let mut db_error_seen = tid == TaskId::JobDigestAndHealth && looks_like_db_error(raw_err);
    {
        let mut s = store.lock().await;
        if let Err(CoreError::Db(_)) = s.record_run(&NewRun {
            task_id: tid.as_str().into(),
            started_at,
            finished_at: finished_at.clone(),
            duration_ms,
            exit_code,
            status: "fail".into(),
            coverage_range: String::new(),
            fetched_count: 0,
            inserted_count: 0,
            skipped_count: 0,
            redacted_count: 0,
            llm_calls: 0,
            est_tokens: 0,
            error_summary: err_msg.clone(),
        }) {
            db_error_seen = true;
        }
        let prev_slot_key = s
            .get_task_schedule(tid.as_str())
            .ok()
            .flatten()
            .map(|r| r.last_slot_key)
            .unwrap_or_default();
        if let Err(CoreError::Db(_)) = s.upsert_task_schedule(&TaskScheduleRow {
            task_id: tid.as_str().into(),
            last_run_at: finished_at.clone(),
            last_status: "fail".into(),
            last_slot_key: prev_slot_key,
            updated_at: finished_at.clone(),
        }) {
            db_error_seen = true;
        }
    }
    let paused = config.global.paused;
    let err_for_health = err_msg.clone();
    let _ = update_health_locked(home, |health| {
        health.updated_at = finished_at;
        health.global_paused = paused;
        if db_error_seen {
            health.checks.db_integrity_ok = false;
        }
        let entry = health.sources.entry(tid.as_str().to_owned()).or_default();
        entry.status = "fail".into();
        entry.consecutive_fails = entry.consecutive_fails.saturating_add(1);
        entry.last_err = err_for_health;
    });
    TaskOutcome::fail(tid, err_msg)
}

pub(crate) async fn child_recorded_run_since(
    store: &Arc<Mutex<Store>>,
    tid: TaskId,
    started_at: &str,
) -> bool {
    let s = store.lock().await;
    let Ok(rows) = s.list_runs(Some(tid.as_str()), 1) else {
        return false;
    };
    let Some(latest) = rows.first() else {
        return false;
    };
    match (
        DateTime::parse_from_rfc3339(&latest.started_at),
        DateTime::parse_from_rfc3339(started_at),
    ) {
        (Ok(lat), Ok(start)) => lat >= start,
        _ => latest.started_at.as_str() >= started_at,
    }
}

async fn run_task_subprocess(
    bin_path: &Path,
    home: &Path,
    store: &Arc<Mutex<Store>>,
    config: &Config,
    tid: TaskId,
    task_dry: bool,
    timeout_sec: u64,
) -> TaskOutcome {
    let started_at = Local::now().to_rfc3339();
    let timer = Instant::now();

    let Some(bin_str) = bin_path.to_str() else {
        return record_scheduler_failure(
            home,
            store,
            config,
            tid,
            started_at,
            0,
            -1,
            "task runner binary path is not valid UTF-8",
        )
        .await;
    };
    let Some(home_str) = home.to_str() else {
        return record_scheduler_failure(
            home,
            store,
            config,
            tid,
            started_at,
            0,
            -1,
            "assistant_home path is not valid UTF-8",
        )
        .await;
    };

    let mut args: Vec<&str> = vec!["--home", home_str];
    if task_dry {
        args.push("--dry-run");
    }
    args.extend(["run", "--task", tid.as_str(), "--json"]);

    let gh_token = if tid == TaskId::CollectDev {
        std::env::var("GH_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty())
    } else {
        None
    };
    let extra_env: Vec<(&str, &str)> = gh_token
        .as_deref()
        .map(|t| vec![("GH_TOKEN", t)])
        .unwrap_or_default();

    let timeout = Duration::from_secs(timeout_sec.max(1));
    let proc_res = run_command(ProcRequest {
        program: bin_str,
        args: &args,
        cwd: None,
        extra_env: &extra_env,
        timeout,
        max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
    })
    .await;

    let duration_ms = i64::try_from(timer.elapsed().as_millis()).unwrap_or(i64::MAX);

    let out = match proc_res {
        Ok(o) => o,
        Err(e) => {
            return record_scheduler_failure(
                home,
                store,
                config,
                tid,
                started_at,
                duration_ms,
                -1,
                &format!("subprocess spawn/exec failed: {e}"),
            )
            .await;
        }
    };

    if out.timed_out {
        return record_scheduler_failure(
            home,
            store,
            config,
            tid,
            started_at,
            duration_ms,
            -1,
            &format!("task timed out after {}s", timeout_sec.max(1)),
        )
        .await;
    }

    if out.output_truncated {
        return record_scheduler_failure(
            home,
            store,
            config,
            tid,
            started_at,
            duration_ms,
            -1,
            "task subprocess output exceeded limit",
        )
        .await;
    }

    if out.exit_code != 0 {
        let stderr_raw = String::from_utf8_lossy(&out.stderr);
        let stderr_trimmed = stderr_raw.trim();
        let err_msg = if stderr_trimmed.is_empty() {
            format!("task subprocess exited with code {}", out.exit_code)
        } else {
            format!(
                "task subprocess exited with code {}: {}",
                out.exit_code,
                truncate_utf8(stderr_trimmed, MAX_STDERR_SUMMARY_BYTES)
            )
        };
        if child_recorded_run_since(store, tid, &started_at).await {
            return TaskOutcome::fail(tid, err_msg);
        }
        return record_scheduler_failure(
            home,
            store,
            config,
            tid,
            started_at,
            duration_ms,
            out.exit_code,
            &err_msg,
        )
        .await;
    }

    match parse_task_outcome_stdout(&out.stdout) {
        Ok(outcome) => outcome,
        Err(e) => {
            record_scheduler_failure(
                home,
                store,
                config,
                tid,
                started_at,
                duration_ms,
                0,
                &format!("invalid task JSON output from subprocess: {e}"),
            )
            .await
        }
    }
}

pub(crate) fn bind_flushed_interactive_cards(
    assistant_home: &Path,
    store: &mut Store,
    deliveries: &[FlushedDelivery],
    now_rfc: &str,
) {
    for delivery in deliveries {
        if !delivery.is_interactive {
            continue;
        }
        let msg_id = delivery.open_message_id.trim();
        if msg_id.is_empty() {
            continue;
        }
        if delivery.dedup_key.starts_with("voice-confirm-") {
            if let Err(err) = workbench_tasks::pipeline_voice::bind_deferred_voice_card_message_id(
                assistant_home,
                &delivery.dedup_key,
                msg_id,
            ) {
                tracing::warn!(
                    dedup_key = %delivery.dedup_key,
                    error = %redact(&err.to_string()).text,
                    "failed to bind flushed voice card message_id"
                );
            }
        } else if let Some(rest) = delivery.dedup_key.strip_prefix("inv-card-") {
            let Some(job_id) = rest
                .split('-')
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|&id| id > 0)
            else {
                continue;
            };
            let bind_res: Result<(), CoreError> = (|| {
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "UPDATE invoice_jobs
                     SET card_message_id = ?1, status = 'card_sent', updated_at = ?2
                     WHERE id = ?3
                       AND card_message_id = ''
                       AND status = 'classified_pending'
                       AND reimburse_mode IS NULL",
                    params![msg_id, now_rfc, job_id],
                )?;
                tx.commit()?;
                Ok(())
            })();
            if let Err(err) = bind_res {
                tracing::warn!(
                    dedup_key = %delivery.dedup_key,
                    job_id = job_id,
                    error = %redact(&err.to_string()).text,
                    "failed to bind flushed invoice classify card message_id"
                );
            }
        } else if let Some(batch_id_raw) = delivery.dedup_key.strip_prefix("inv-batch-card-") {
            let batch_id = batch_id_raw.trim();
            if batch_id.is_empty() {
                continue;
            }
            let kv_key = format!("inv_batch_card:{batch_id}");
            let bind_res: Result<(), CoreError> = (|| {
                let tx = store.immediate_transaction()?;
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT v FROM runtime_kv WHERE k = ?1",
                        params![kv_key],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(raw) = existing {
                    if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&raw) {
                        let is_pending_delivery =
                            parsed.get("status").and_then(serde_json::Value::as_str)
                                == Some("pending_delivery");
                        let card_empty = parsed
                            .get("card_message_id")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .unwrap_or("")
                            .is_empty();
                        if is_pending_delivery && card_empty {
                            if let Some(obj) = parsed.as_object_mut() {
                                obj.insert(
                                    "card_message_id".into(),
                                    serde_json::Value::String(msg_id.to_owned()),
                                );
                                obj.insert(
                                    "status".into(),
                                    serde_json::Value::String("card_sent".into()),
                                );
                                let updated = serde_json::to_string(&parsed)?;
                                tx.execute(
                                    "UPDATE runtime_kv SET v = ?1, updated_at = ?2 WHERE k = ?3",
                                    params![updated, now_rfc, kv_key],
                                )?;
                            }
                        }
                    }
                }
                tx.commit()?;
                Ok(())
            })();
            if let Err(err) = bind_res {
                tracing::warn!(
                    dedup_key = %delivery.dedup_key,
                    batch_id = %batch_id,
                    error = %redact(&err.to_string()).text,
                    "failed to bind flushed invoice batch card message_id"
                );
            }
        }
    }
}

pub async fn run_tick(assistant_home: &Path, dry_run_flag: bool) -> Result<TickReport, CoreError> {
    let _tick_lock = FlockGuard::acquire(&resolve_lock_path(assistant_home, "tick.lock"), true)?;
    let config = Arc::new(Config::load_snapshot(assistant_home)?);

    if config.global.paused {
        return Ok(TickReport {
            paused: true,
            offline: false,
            flushed_pending: 0,
            flood_collapsed: false,
            failed_tasks: 0,
            outcomes: Vec::new(),
        });
    }

    let cfg_for_net = Arc::clone(&config);
    let online = tokio::task::spawn_blocking(move || is_network_online(&cfg_for_net))
        .await
        .unwrap_or(true);
    let now_rfc = Local::now().to_rfc3339();
    let daemon_running = matches!(
        FlockGuard::acquire(&resolve_lock_path(assistant_home, "daemon.lock"), true),
        Err(CoreError::LockBusy(_))
    );
    if !online {
        if !daemon_running {
            let _ = update_health_locked(assistant_home, |health| {
                if health.updated_at.trim().is_empty() {
                    return;
                }
                health.updated_at = now_rfc.clone();
                if health.network_online || health.offline_since.trim().is_empty() {
                    health.offline_since = now_rfc.clone();
                }
                health.network_online = false;
            });
        }
        tracing::info!("network offline; skipping scheduled tick");
        return Ok(TickReport {
            paused: false,
            offline: true,
            flushed_pending: 0,
            flood_collapsed: false,
            failed_tasks: 0,
            outcomes: Vec::new(),
        });
    }
    if !daemon_running {
        let _ = update_health_locked(assistant_home, |health| {
            if !health.updated_at.trim().is_empty()
                && (!health.network_online || !health.offline_since.is_empty())
            {
                health.network_online = true;
                health.offline_since.clear();
                health.updated_at = now_rfc.clone();
            }
        });
    }

    let now = Local::now();
    let db_path = assistant_home.join("assistant.db");
    let store = match Store::open(&db_path) {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(err) => {
            mark_scheduler_db_unhealthy(assistant_home, config.global.paused);
            return Err(err);
        }
    };
    let notifier = Arc::new(NotifyDispatcher::new());
    let effective_dry_run = dry_run_flag || config.global.dry_run;

    // Single-pass catch-up flush for deferred notifications when window opens.
    let flush_res = {
        let mut s = store.lock().await;
        let res = match notifier
            .flush_pending_queue_at(&mut s, &config, assistant_home, now, effective_dry_run)
            .await
        {
            Ok(r) => r,
            Err(err) => {
                if matches!(err, CoreError::Db(_)) {
                    mark_scheduler_db_unhealthy(assistant_home, config.global.paused);
                }
                return Err(err);
            }
        };
        if !effective_dry_run && !res.sent_deliveries.is_empty() {
            bind_flushed_interactive_cards(
                assistant_home,
                &mut s,
                &res.sent_deliveries,
                &Local::now().to_rfc3339(),
            );
        }
        res
    };

    // Determine due tasks from decoupled task_schedule (fallback to cursors only if no schedule row).
    let mut due_tasks = Vec::new();
    {
        let s = store.lock().await;
        for tid in TaskId::all() {
            let key = tid.as_str();
            let Some(tcfg) = config.tasks.get(key) else {
                continue;
            };
            if !tcfg.enabled {
                continue;
            }
            let schedule = match s.get_task_schedule(key) {
                Ok(row) => row,
                Err(err) => {
                    if matches!(err, CoreError::Db(_)) {
                        mark_scheduler_db_unhealthy(assistant_home, config.global.paused);
                    }
                    return Err(err);
                }
            };
            let cursor_last_ok = if schedule
                .as_ref()
                .is_none_or(|r| r.last_run_at.trim().is_empty())
            {
                match s.get_cursor(key) {
                    Ok(cur) => cur.map(|c| c.last_ok_fetched_at),
                    Err(err) => {
                        if matches!(err, CoreError::Db(_)) {
                            mark_scheduler_db_unhealthy(assistant_home, config.global.paused);
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            if is_task_due(
                *tid,
                now,
                schedule.as_ref(),
                cursor_last_ok.as_deref(),
                tcfg.interval_sec,
            ) {
                let task_dry = effective_dry_run || tcfg.dry_run;
                let timeout_sec = tcfg.timeout_sec.max(1);
                due_tasks.push((*tid, task_dry, timeout_sec));
            }
        }
    }

    let runner_bin = resolve_task_runner_bin()?;
    #[cfg(test)]
    let llm_for_inproc = if runner_bin.is_none() {
        LlmClient::from_optional_key(&config, get_llm_api_key().ok()).map(Arc::new)
    } else {
        None
    };

    let sem = Arc::new(Semaphore::new(
        usize::try_from(config.global.max_concurrent_tasks)
            .unwrap_or(2)
            .clamp(1, 4),
    ));
    let mut handles = Vec::with_capacity(due_tasks.len());

    for (tid, task_dry, timeout_sec) in due_tasks {
        let sem = Arc::clone(&sem);
        let home = assistant_home.to_path_buf();
        let cfg = Arc::clone(&config);
        let st = Arc::clone(&store);
        let bin = runner_bin.clone();
        #[cfg(test)]
        let llm_c = llm_for_inproc.clone();
        #[cfg(test)]
        let notif = Arc::clone(&notifier);

        handles.push((
            tid,
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return TaskOutcome::fail(tid, "scheduler semaphore closed");
                };

                if let Some(bin_path) = bin {
                    return run_task_subprocess(
                        &bin_path,
                        &home,
                        &st,
                        &cfg,
                        tid,
                        task_dry,
                        timeout_sec,
                    )
                    .await;
                }

                #[cfg(test)]
                {
                    let lock_path =
                        resolve_lock_path(&home, &format!("task_{}.lock", tid.as_str()));
                    let _task_guard = match FlockGuard::acquire(&lock_path, true) {
                        Ok(g) => g,
                        Err(CoreError::LockBusy(_)) => {
                            return TaskOutcome::skipped(tid, "task already running (flock busy)");
                        }
                        Err(e) => return TaskOutcome::fail(tid, e.to_string()),
                    };
                    let started_at = Local::now().to_rfc3339();
                    let timer = Instant::now();
                    let ctx = TaskContext {
                        assistant_home: home.clone(),
                        config: Arc::clone(&cfg),
                        store: Arc::clone(&st),
                        llm: llm_c,
                        notifier: notif,
                        dry_run: task_dry,
                        force_digest: false,
                        now,
                    };
                    let timeout = Duration::from_secs(timeout_sec.max(1));
                    match tokio::time::timeout(timeout, dispatch_task(tid, &ctx)).await {
                        Ok(Ok(outcome)) => outcome,
                        Ok(Err(e)) => TaskOutcome::fail(tid, e.to_string()),
                        Err(_) => {
                            let duration_ms =
                                i64::try_from(timer.elapsed().as_millis()).unwrap_or(i64::MAX);
                            record_scheduler_failure(
                                &home,
                                &st,
                                &cfg,
                                tid,
                                started_at,
                                duration_ms,
                                -1,
                                &format!("task timed out after {}s", timeout_sec.max(1)),
                            )
                            .await
                        }
                    }
                }

                #[cfg(not(test))]
                {
                    TaskOutcome::fail(tid, "missing task runner executable")
                }
            }),
        ));
    }

    let mut outcomes = Vec::with_capacity(handles.len());
    for (tid, h) in handles {
        match h.await {
            Ok(outcome) => {
                if tid == TaskId::JobDigestAndHealth
                    && outcome.status == "fail"
                    && looks_like_db_error(&outcome.error_summary)
                {
                    mark_scheduler_db_unhealthy(assistant_home, config.global.paused);
                }
                outcomes.push(outcome);
            }
            Err(join_err) => {
                outcomes.push(TaskOutcome::fail(
                    tid,
                    format!("scheduler task join error: {join_err}"),
                ));
            }
        }
    }

    let failed_tasks = outcomes.iter().filter(|o| o.status == "fail").count();

    Ok(TickReport {
        paused: false,
        offline: false,
        flushed_pending: flush_res.flushed_count,
        flood_collapsed: flush_res.collapsed,
        failed_tasks,
        outcomes,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sched_row(last_run_at: &str, last_slot_key: &str) -> TaskScheduleRow {
        TaskScheduleRow {
            task_id: "job_digest_and_health".into(),
            last_run_at: last_run_at.into(),
            last_status: "ok".into(),
            last_slot_key: last_slot_key.into(),
            updated_at: last_run_at.into(),
        }
    }

    #[test]
    fn interval_jitter_slack_prevents_900s_drift() {
        let prev = Local.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        let row = sched_row(&prev.to_rfc3339(), "");

        // 869s elapsed -> not due (869 + 30 < 900)
        let at_869 = prev + chrono::Duration::seconds(869);
        assert!(!is_task_due(
            TaskId::CollectFeishu,
            at_869,
            Some(&row),
            None,
            900
        ));

        // 870s elapsed -> due (870 + 30 >= 900)
        let at_870 = prev + chrono::Duration::seconds(870);
        assert!(is_task_due(
            TaskId::CollectFeishu,
            at_870,
            Some(&row),
            None,
            900
        ));
    }

    #[test]
    fn digest_calendar_slots_respect_hourly_0900_and_sunday_2100() {
        // 2026-12-20 is Sunday (ISO week 2026-W51)
        let at_00_00 = Local.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).unwrap();
        let row_00_00 = sched_row(&at_00_00.to_rfc3339(), "");

        // At 00:15 (15 min later) -> NOT due (must NOT run every 15 min)
        let at_00_15 = Local.with_ymd_and_hms(2026, 12, 20, 0, 15, 0).unwrap();
        assert!(!is_task_due(
            TaskId::JobDigestAndHealth,
            at_00_15,
            Some(&row_00_00),
            None,
            3600
        ));

        // At 01:00 (1 hour later) -> due for hourly health check
        let at_01_00 = Local.with_ymd_and_hms(2026, 12, 20, 1, 0, 0).unwrap();
        assert!(is_task_due(
            TaskId::JobDigestAndHealth,
            at_01_00,
            Some(&row_00_00),
            None,
            3600
        ));

        // Ran at 08:30 (no daily slot yet) -> at 09:00 due immediately for daily digest!
        let at_08_30 = Local.with_ymd_and_hms(2026, 12, 20, 8, 30, 0).unwrap();
        let row_08_30 = sched_row(&at_08_30.to_rfc3339(), "");
        let at_09_00 = Local.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        assert!(is_task_due(
            TaskId::JobDigestAndHealth,
            at_09_00,
            Some(&row_08_30),
            None,
            3600
        ));

        // Daily slot recorded -> at 09:15 NOT due
        let row_09_05 = sched_row(
            &Local
                .with_ymd_and_hms(2026, 12, 20, 9, 5, 0)
                .unwrap()
                .to_rfc3339(),
            "daily:2026-12-20",
        );
        let at_09_15 = Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap();
        assert!(!is_task_due(
            TaskId::JobDigestAndHealth,
            at_09_15,
            Some(&row_09_05),
            None,
            3600
        ));

        // Sunday 20:30 ran hourly check with daily slot -> at Sunday 21:00 due for weekly slot!
        let row_20_30 = sched_row(
            &Local
                .with_ymd_and_hms(2026, 12, 20, 20, 30, 0)
                .unwrap()
                .to_rfc3339(),
            "daily:2026-12-20",
        );
        let at_21_00 = Local.with_ymd_and_hms(2026, 12, 20, 21, 0, 0).unwrap();
        assert!(is_task_due(
            TaskId::JobDigestAndHealth,
            at_21_00,
            Some(&row_20_30),
            None,
            3600
        ));

        // Weekly slot recorded -> at Sunday 21:15 NOT due
        let row_21_05 = sched_row(
            &Local
                .with_ymd_and_hms(2026, 12, 20, 21, 5, 0)
                .unwrap()
                .to_rfc3339(),
            "daily:2026-12-20|weekly:2026-W51",
        );
        let at_21_15 = Local.with_ymd_and_hms(2026, 12, 20, 21, 15, 0).unwrap();
        assert!(!is_task_due(
            TaskId::JobDigestAndHealth,
            at_21_15,
            Some(&row_21_05),
            None,
            3600
        ));
    }

    #[test]
    fn digest_monthly_slot_triggers_on_month_end_and_dedups() {
        // 2026-12-29 is 3 days before month end (Dec 29 + 2d = Dec 31) -> NOT monthly due
        let dec29_09_05 = Local.with_ymd_and_hms(2026, 12, 29, 9, 5, 0).unwrap();
        let row_dec29 = sched_row(
            &Local
                .with_ymd_and_hms(2026, 12, 29, 9, 0, 0)
                .unwrap()
                .to_rfc3339(),
            "daily:2026-12-29",
        );
        assert!(!is_task_due(
            TaskId::JobDigestAndHealth,
            dec29_09_05,
            Some(&row_dec29),
            None,
            3600
        ));

        // 2026-12-30 08:55 (before 09:00) -> NOT monthly due yet
        let dec30_08_55 = Local.with_ymd_and_hms(2026, 12, 30, 8, 55, 0).unwrap();
        let row_dec30_early = sched_row(
            &Local
                .with_ymd_and_hms(2026, 12, 30, 8, 30, 0)
                .unwrap()
                .to_rfc3339(),
            "",
        );
        assert!(!is_task_due(
            TaskId::JobDigestAndHealth,
            dec30_08_55,
            Some(&row_dec30_early),
            None,
            3600
        ));

        // 2026-12-30 09:05 (last 2 days of month, >= 09:00): due EVEN IF daily:2026-12-30 already ran!
        let dec30_09_05 = Local.with_ymd_and_hms(2026, 12, 30, 9, 5, 0).unwrap();
        let row_dec30_daily = sched_row(
            &Local
                .with_ymd_and_hms(2026, 12, 30, 9, 1, 0)
                .unwrap()
                .to_rfc3339(),
            "daily:2026-12-30",
        );
        assert!(is_task_due(
            TaskId::JobDigestAndHealth,
            dec30_09_05,
            Some(&row_dec30_daily),
            None,
            3600
        ));

        // Once monthly:2026-12 is recorded -> NOT due again at 09:15
        let row_dec30_monthly = sched_row(
            &Local
                .with_ymd_and_hms(2026, 12, 30, 9, 6, 0)
                .unwrap()
                .to_rfc3339(),
            "daily:2026-12-30|monthly:2026-12",
        );
        let dec30_09_15 = Local.with_ymd_and_hms(2026, 12, 30, 9, 15, 0).unwrap();
        assert!(!is_task_due(
            TaskId::JobDigestAndHealth,
            dec30_09_15,
            Some(&row_dec30_monthly),
            None,
            3600
        ));
    }

    #[test]
    fn bind_flushed_interactive_cards_hydrates_voice_invoice_and_batch_cards() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("wb_sched_bind_{}_{nanos}", std::process::id()));
        fs::create_dir_all(home.join("voice_pending")).unwrap();

        let voice_path = home.join("voice_pending/vj_quiet_01.json");
        let voice_job = serde_json::json!({
            "voice_job_id": "vj_quiet_01",
            "source_ref": "audio:quiet.m4a",
            "recorded_date": "2026-12-20",
            "is_short": true,
            "summary_markdown": "- quiet voice note",
            "extracted_items": [],
            "extracted_promises": [],
            "card_message_id": "",
            "status": "pending_confirm"
        });
        fs::write(
            &voice_path,
            serde_json::to_string_pretty(&voice_job).unwrap(),
        )
        .unwrap();

        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        let now_rfc = "2026-12-21T09:05:00+08:00";

        store
            .connection()
            .execute(
                "INSERT INTO invoice_jobs (
                    source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                    source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                    expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                    seller_name, seller_tax_id, item_content, amount_cents, currency,
                    has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                    excel_writeback_status, status, approval_instance_code, card_message_id,
                    error_msg, created_at, updated_at
                ) VALUES (
                    'abcdef1234567890', 0, '011001', '123456', '2026-12-20',
                    'msg_1', '/tmp/q.pdf', 'pdf_text', NULL, '常用报销',
                    '办公用品', '个人银行卡', '', 'Acme Corp', '',
                    'Vendor Demo', '', '测试', 10000, 'CNY',
                    1, 0, '', '', '',
                    'pending', 'classified_pending', '', '',
                    '', ?1, ?1
                )",
                params![now_rfc],
            )
            .unwrap();
        let inv_job_id = store.connection().last_insert_rowid();

        let batch_rec = serde_json::json!({
            "batch": { "batch_id": "batch_quiet_01", "job_ids": [inv_job_id] },
            "card_message_id": "",
            "status": "pending_delivery"
        });
        store
            .set_kv("inv_batch_card:batch_quiet_01", &batch_rec.to_string())
            .unwrap();

        let deliveries = vec![
            FlushedDelivery {
                dedup_key: "voice-confirm-vj_quiet_01".into(),
                open_message_id: "om_voice_flushed_01".into(),
                is_interactive: true,
            },
            FlushedDelivery {
                dedup_key: format!("inv-card-{inv_job_id}-abcdef12"),
                open_message_id: "om_inv_flushed_01".into(),
                is_interactive: true,
            },
            FlushedDelivery {
                dedup_key: "inv-batch-card-batch_quiet_01".into(),
                open_message_id: "om_batch_flushed_01".into(),
                is_interactive: true,
            },
            // Non-interactive delivery must be ignored
            FlushedDelivery {
                dedup_key: "voice-confirm-vj_quiet_01".into(),
                open_message_id: "om_should_not_overwrite".into(),
                is_interactive: false,
            },
        ];

        bind_flushed_interactive_cards(&home, &mut store, &deliveries, now_rfc);

        let updated_voice: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&voice_path).unwrap()).unwrap();
        assert_eq!(updated_voice["card_message_id"], "om_voice_flushed_01");

        let (inv_status, inv_msg): (String, String) = store
            .connection()
            .query_row(
                "SELECT status, card_message_id FROM invoice_jobs WHERE id = ?1",
                params![inv_job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inv_status, "card_sent");
        assert_eq!(inv_msg, "om_inv_flushed_01");

        let batch_after: serde_json::Value = serde_json::from_str(
            &store
                .get_kv("inv_batch_card:batch_quiet_01")
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(batch_after["status"], "card_sent");
        assert_eq!(batch_after["card_message_id"], "om_batch_flushed_01");

        // Re-running with a new message_id must NOT overwrite already-bound records!
        let second_pass = vec![
            FlushedDelivery {
                dedup_key: "voice-confirm-vj_quiet_01".into(),
                open_message_id: "om_overwrite_attempt".into(),
                is_interactive: true,
            },
            FlushedDelivery {
                dedup_key: format!("inv-card-{inv_job_id}-abcdef12"),
                open_message_id: "om_overwrite_attempt".into(),
                is_interactive: true,
            },
            FlushedDelivery {
                dedup_key: "inv-batch-card-batch_quiet_01".into(),
                open_message_id: "om_overwrite_attempt".into(),
                is_interactive: true,
            },
        ];
        bind_flushed_interactive_cards(&home, &mut store, &second_pass, now_rfc);

        let updated_voice2: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&voice_path).unwrap()).unwrap();
        assert_eq!(updated_voice2["card_message_id"], "om_voice_flushed_01");
        let inv_msg2: String = store
            .connection()
            .query_row(
                "SELECT card_message_id FROM invoice_jobs WHERE id = ?1",
                params![inv_job_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inv_msg2, "om_inv_flushed_01");
        let batch_after2: serde_json::Value = serde_json::from_str(
            &store
                .get_kv("inv_batch_card:batch_quiet_01")
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(batch_after2["card_message_id"], "om_batch_flushed_01");

        let _ = fs::remove_dir_all(&home);
    }
}
