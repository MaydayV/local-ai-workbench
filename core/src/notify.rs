use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, NaiveTime, TimeZone};
use rand::Rng as _;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{parse_notify_window, Config};
use crate::proc::{run_command, ProcRequest};
use crate::redact::redact;
use crate::state::atomic_write_bytes_unlocked;
use crate::store::{ensure_notifications_uncertain_status_tx, Store};
use crate::{CoreError, Result};

const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(20);
const STALE_SENDING_REAP_SECS: i64 = 600;
const FLOOD_HOURS_MIN_MSGS: usize = 10;
const KV_CONSECUTIVE_FAILURES: &str = "notify_consecutive_failures";

static FLOOD_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyRequest {
    pub dedup_key: String,
    pub channel: String,
    pub priority: String,
    pub title: String,
    pub body_summary: String,
    pub is_hard_p0: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyOutcome {
    Sent { open_message_id: String },
    DryRunPreview,
    Paused,
    DeferredQuietHours,
    Deduplicated,
    FloodCollapsed { collapsed_count: usize },
    FailedFallbackTriggered,
    Failed,
    UncertainTimeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushedDelivery {
    pub dedup_key: String,
    pub open_message_id: String,
    pub is_interactive: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushOutcome {
    pub flushed_count: usize,
    pub collapsed: bool,
    pub skipped_outside_window: bool,
    #[serde(default)]
    pub sent_deliveries: Vec<FlushedDelivery>,
}

pub fn is_within_notify_window(now_local: NaiveTime, window_spec: &str) -> Result<bool> {
    let (start, end) = parse_notify_window(window_spec)?;
    if start <= end {
        Ok(now_local >= start && now_local < end)
    } else {
        Ok(now_local >= start || now_local < end)
    }
}

pub fn next_window_start_local(now: DateTime<Local>, window_spec: &str) -> Result<DateTime<Local>> {
    let (start, _) = parse_notify_window(window_spec)?;
    let target_date = if now.time() < start {
        now.date_naive()
    } else {
        now.date_naive() + chrono::Duration::days(1)
    };
    let naive_dt = target_date.and_time(start);
    Local
        .from_local_datetime(&naive_dt)
        .earliest()
        .ok_or_else(|| CoreError::Internal("failed to resolve local window start".into()))
}

pub struct NotifyDispatcher {
    consecutive_failures: AtomicU32,
    send_timeout: Duration,
}

impl Default for NotifyDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

enum PrepDecision {
    Paused,
    Deduplicated,
    DryRun,
    DeferredQuietHours,
    FloodCheckNeeded,
    ReadyToSend,
}

struct RedactedPayload<'a> {
    title: &'a str,
    body: &'a str,
    card: Option<&'a serde_json::Value>,
    callback_binding: Option<(&'a str, &'a str)>,
}

enum FeishuSendResult {
    Sent(String),
    ConfirmedFailed(String),
    Uncertain(String),
}

enum LarkStatusCheck {
    Ok,
    ExplicitError(String),
    MissingStatus,
}

enum PendingRowDelivery {
    DryRunPreviewed,
    Sent(FlushedDelivery),
    NotDelivered,
}

fn is_pending_row_interactive(row: &PendingRow) -> bool {
    serde_json::from_str::<serde_json::Value>(&row.payload_json)
        .ok()
        .and_then(|v| {
            v.get("msg_type")
                .and_then(serde_json::Value::as_str)
                .map(|m| m == "interactive")
        })
        .unwrap_or(false)
}

/// Fail-closed crash reaper: transitions any `'sending'` row older than 10 minutes
/// to `'uncertain_timeout'` so crashed sends are never silently duplicated.
pub fn reap_stale_sending(store: &mut Store, now: DateTime<Local>) -> Result<usize> {
    let now_rfc = now.to_rfc3339();
    let has_stale: bool = store.connection().query_row(
        "SELECT EXISTS(
            SELECT 1 FROM notifications
            WHERE status = 'sending'
              AND unixepoch(updated_at) IS NOT NULL
              AND unixepoch(?1) IS NOT NULL
              AND unixepoch(updated_at) <= unixepoch(?1) - ?2
        )",
        params![now_rfc, STALE_SENDING_REAP_SECS],
        |r| r.get(0),
    )?;
    if !has_stale {
        return Ok(0);
    }

    let tx = store.immediate_transaction()?;
    ensure_notifications_uncertain_status_tx(&tx)?;
    let reaped = tx.execute(
        "UPDATE notifications
         SET status = 'uncertain_timeout', updated_at = ?1
         WHERE status = 'sending'
           AND unixepoch(updated_at) IS NOT NULL
           AND unixepoch(?1) IS NOT NULL
           AND unixepoch(updated_at) <= unixepoch(?1) - ?2",
        params![now_rfc, STALE_SENDING_REAP_SECS],
    )?;
    if reaped > 0 {
        tx.execute(
            "UPDATE pending_queue
             SET status = 'cancelled', updated_at = ?1
             WHERE status = 'queued'
               AND EXISTS (
                   SELECT 1 FROM notifications n
                   WHERE n.dedup_key = pending_queue.dedup_key
                     AND n.status = 'uncertain_timeout'
               )",
            params![now_rfc],
        )?;
    }
    tx.commit()?;
    Ok(reaped)
}

fn db_is_key_blocked(store: &Store, dedup_key: &str) -> Result<bool> {
    let status: Option<String> = store
        .connection()
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = ?1",
            params![dedup_key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(matches!(
        status.as_deref(),
        Some("sending" | "sent" | "uncertain_timeout")
    ))
}

fn db_count_queued_notifications(store: &Store) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE status = 'queued'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
}

/// Records a dry-run preview without ever poisoning live `dedup_key` states.
/// Returns `Ok(false)` only if the key is already terminal/in-flight (`sending`/`sent`/`uncertain_timeout`).
fn db_mark_dry_run(
    store: &mut Store,
    req: &NotifyRequest,
    red_title: &str,
    red_body: &str,
    now_str: &str,
) -> Result<bool> {
    let tx = store.immediate_transaction()?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = ?1",
            params![req.dedup_key],
            |r| r.get(0),
        )
        .optional()?;

    match existing.as_deref() {
        Some("sending" | "sent" | "uncertain_timeout") => {
            tx.commit()?;
            return Ok(false);
        }
        Some("dry_run") => {
            tx.execute(
                "UPDATE notifications
                 SET channel = ?1, priority = ?2, title = ?3, body_summary = ?4, updated_at = ?5
                 WHERE dedup_key = ?6 AND status = 'dry_run'",
                params![
                    req.channel,
                    req.priority,
                    red_title,
                    red_body,
                    now_str,
                    req.dedup_key
                ],
            )?;
        }
        Some("queued" | "failed") => {
            // Preserve live queued/failed row intact; store preview under namespaced dry_run key.
            let dry_key = format!("dry_run:{}", req.dedup_key);
            tx.execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, 'dry_run', ?6, ?6)
                ON CONFLICT(dedup_key) DO UPDATE SET
                    channel = excluded.channel,
                    priority = excluded.priority,
                    title = excluded.title,
                    body_summary = excluded.body_summary,
                    updated_at = excluded.updated_at
                WHERE notifications.status = 'dry_run'",
                params![dry_key, req.channel, req.priority, red_title, red_body, now_str],
            )?;
        }
        Some(_) => {
            tx.commit()?;
            return Ok(false);
        }
        None => {
            tx.execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, 'dry_run', ?6, ?6)",
                params![
                    req.dedup_key,
                    req.channel,
                    req.priority,
                    red_title,
                    red_body,
                    now_str
                ],
            )?;
        }
    }
    tx.commit()?;
    Ok(true)
}

fn db_defer_quiet_hours(
    store: &mut Store,
    req: &NotifyRequest,
    payload: &RedactedPayload<'_>,
    available_after: &str,
    now_str: &str,
) -> Result<bool> {
    let payload_val = if let Some(card) = payload.card {
        serde_json::json!({
            "channel": req.channel,
            "priority": req.priority,
            "title": payload.title,
            "body_summary": payload.body,
            "msg_type": "interactive",
            "card": card,
        })
    } else {
        serde_json::json!({
            "channel": req.channel,
            "priority": req.priority,
            "title": payload.title,
            "body_summary": payload.body,
        })
    };
    let payload_json = serde_json::to_string(&payload_val)?;

    let tx = store.immediate_transaction()?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = ?1",
            params![req.dedup_key],
            |r| r.get(0),
        )
        .optional()?;

    let (cb_tok, cb_exp): (&str, Option<&str>) = match payload.callback_binding {
        Some((tok, exp)) => (tok, Some(exp)),
        None => ("", None),
    };

    match existing.as_deref() {
        Some("queued" | "failed" | "dry_run") => {
            tx.execute(
                "UPDATE notifications
                 SET channel = ?1, priority = ?2, title = ?3, body_summary = ?4,
                     callback_token = ?5, callback_update_count = 0, callback_expires_at = ?6,
                     status = 'queued', updated_at = ?7
                 WHERE dedup_key = ?8 AND status IN ('queued', 'failed', 'dry_run')",
                params![
                    req.channel,
                    req.priority,
                    payload.title,
                    payload.body,
                    cb_tok,
                    cb_exp,
                    now_str,
                    req.dedup_key
                ],
            )?;
        }
        None => {
            tx.execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    callback_token, callback_update_count, callback_expires_at,
                    status, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, 'queued', ?8, ?8)",
                params![
                    req.dedup_key,
                    req.channel,
                    req.priority,
                    payload.title,
                    payload.body,
                    cb_tok,
                    cb_exp,
                    now_str
                ],
            )?;
        }
        Some(_) => {
            tx.commit()?;
            return Ok(false);
        }
    }

    tx.execute(
        "INSERT INTO pending_queue (
            dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?6)
        ON CONFLICT(dedup_key) DO UPDATE SET
            priority = excluded.priority,
            title = excluded.title,
            payload_json = excluded.payload_json,
            available_after = excluded.available_after,
            status = 'queued',
            updated_at = excluded.updated_at",
        params![
            req.dedup_key,
            req.priority,
            payload.title,
            payload_json,
            available_after,
            now_str
        ],
    )?;
    tx.commit()?;
    Ok(true)
}

fn db_reserve_sending(
    store: &mut Store,
    req: &NotifyRequest,
    red_title: &str,
    red_body: &str,
    callback_binding: Option<(&str, &str)>,
    now_str: &str,
) -> Result<bool> {
    let (cb_tok, cb_exp): (&str, Option<&str>) = match callback_binding {
        Some((tok, exp)) => (tok, Some(exp)),
        None => ("", None),
    };
    let tx = store.immediate_transaction()?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT status FROM notifications WHERE dedup_key = ?1",
            params![req.dedup_key],
            |r| r.get(0),
        )
        .optional()?;

    let reserved = match existing.as_deref() {
        Some("queued" | "failed" | "dry_run") => {
            let updated = tx.execute(
                "UPDATE notifications
                 SET channel = ?1, priority = ?2, title = ?3, body_summary = ?4,
                     callback_token = ?5, callback_update_count = 0, callback_expires_at = ?6,
                     status = 'sending', updated_at = ?7
                 WHERE dedup_key = ?8 AND status IN ('queued', 'failed', 'dry_run')",
                params![
                    req.channel,
                    req.priority,
                    red_title,
                    red_body,
                    cb_tok,
                    cb_exp,
                    now_str,
                    req.dedup_key
                ],
            )?;
            updated > 0
        }
        None => {
            tx.execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    callback_token, callback_update_count, callback_expires_at,
                    status, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, 'sending', ?8, ?8)",
                params![
                    req.dedup_key,
                    req.channel,
                    req.priority,
                    red_title,
                    red_body,
                    cb_tok,
                    cb_exp,
                    now_str
                ],
            )?;
            true
        }
        Some(_) => false,
    };
    tx.commit()?;
    Ok(reserved)
}

fn db_record_sent(
    store: &mut Store,
    dedup_key: &str,
    open_msg_id: &str,
    done_at: &str,
) -> Result<bool> {
    let tx = store.immediate_transaction()?;
    let changed = tx.execute(
        "UPDATE notifications SET status = 'sent', open_message_id = ?1, updated_at = ?2
         WHERE dedup_key = ?3 AND status IN ('sending', 'uncertain_timeout')",
        params![open_msg_id, done_at, dedup_key],
    )?;
    if changed > 0 {
        tx.execute(
            "INSERT INTO runtime_kv (k, v, updated_at)
             VALUES (?1, '0', ?2)
             ON CONFLICT(k) DO UPDATE SET
                 v = excluded.v,
                 updated_at = excluded.updated_at",
            params![KV_CONSECUTIVE_FAILURES, done_at],
        )?;
    }
    tx.commit()?;
    Ok(changed > 0)
}

fn db_record_confirmed_failure(
    store: &mut Store,
    dedup_key: &str,
    done_at: &str,
) -> Result<Option<u32>> {
    let tx = store.immediate_transaction()?;
    let changed = tx.execute(
        "UPDATE notifications SET status = 'failed', updated_at = ?1
         WHERE dedup_key = ?2 AND status = 'sending'",
        params![done_at, dedup_key],
    )?;
    if changed == 0 {
        tx.commit()?;
        return Ok(None);
    }
    let prev: Option<String> = tx
        .query_row(
            "SELECT v FROM runtime_kv WHERE k = ?1",
            params![KV_CONSECUTIVE_FAILURES],
            |r| r.get(0),
        )
        .optional()?;
    let next = prev
        .as_deref()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    let next_str = next.to_string();
    tx.execute(
        "INSERT INTO runtime_kv (k, v, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(k) DO UPDATE SET
             v = excluded.v,
             updated_at = excluded.updated_at",
        params![KV_CONSECUTIVE_FAILURES, next_str, done_at],
    )?;
    tx.commit()?;
    Ok(Some(next))
}

fn db_record_uncertain_timeout(store: &mut Store, dedup_key: &str, done_at: &str) -> Result<()> {
    let tx = store.immediate_transaction()?;
    ensure_notifications_uncertain_status_tx(&tx)?;
    tx.execute(
        "UPDATE notifications SET status = 'uncertain_timeout', updated_at = ?1
         WHERE dedup_key = ?2 AND status = 'sending'",
        params![done_at, dedup_key],
    )?;
    tx.commit()?;
    Ok(())
}

struct PendingRow {
    id: i64,
    dedup_key: String,
    priority: String,
    title: String,
    payload_json: String,
    created_at: String,
}

fn db_fetch_pending(
    store: &Store,
    now_rfc: &str,
    force: bool,
    item_id: Option<i64>,
) -> Result<Vec<PendingRow>> {
    let map_row = |r: &rusqlite::Row<'_>| {
        Ok(PendingRow {
            id: r.get(0)?,
            dedup_key: r.get(1)?,
            priority: r.get(2)?,
            title: r.get(3)?,
            payload_json: r.get(4)?,
            created_at: r.get(5)?,
        })
    };
    let rows = if force {
        let mut stmt = store.connection().prepare(
            "SELECT id, dedup_key, priority, title, payload_json, created_at
             FROM pending_queue
             WHERE status = 'queued' AND (?1 IS NULL OR id = ?1)
             ORDER BY COALESCE(unixepoch(created_at), 0) ASC, id ASC",
        )?;
        let collected = stmt
            .query_map(params![item_id], map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    } else {
        let mut stmt = store.connection().prepare(
            "SELECT id, dedup_key, priority, title, payload_json, created_at
             FROM pending_queue
             WHERE status = 'queued'
               AND COALESCE(unixepoch(available_after), 0) <= unixepoch(?1)
               AND (?2 IS NULL OR id = ?2)
             ORDER BY COALESCE(unixepoch(created_at), 0) ASC, id ASC",
        )?;
        let collected = stmt
            .query_map(params![now_rfc, item_id], map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    Ok(rows)
}

fn db_mark_flood_flushed(store: &mut Store, rows: &[PendingRow], now_rfc: &str) -> Result<()> {
    let tx = store.immediate_transaction()?;
    for row in rows {
        tx.execute(
            "UPDATE pending_queue SET status = 'flushed', updated_at = ?1
             WHERE id = ?2 AND status = 'queued'",
            params![now_rfc, row.id],
        )?;
        tx.execute(
            "UPDATE notifications SET status = 'sent', updated_at = ?1
             WHERE dedup_key = ?2 AND status IN ('queued', 'failed')",
            params![now_rfc, row.dedup_key],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn db_reserve_pending_item(
    store: &mut Store,
    id: i64,
    dedup_key: &str,
    is_interactive: bool,
    refreshed_expires_at: &str,
    now_rfc: &str,
) -> Result<bool> {
    let tx = store.immediate_transaction()?;
    let reserved = tx.execute(
        "UPDATE notifications
         SET status = 'sending',
             callback_expires_at = CASE
                 WHEN ?3 != 0 AND callback_token != '' THEN ?4
                 ELSE callback_expires_at
             END,
             updated_at = ?1
         WHERE dedup_key = ?2 AND status IN ('queued', 'failed')",
        params![
            now_rfc,
            dedup_key,
            i32::from(is_interactive),
            refreshed_expires_at
        ],
    )?;
    if reserved == 0 {
        tx.execute(
            "UPDATE pending_queue SET status = 'cancelled', updated_at = ?1 WHERE id = ?2",
            params![now_rfc, id],
        )?;
        tx.commit()?;
        return Ok(false);
    }
    tx.commit()?;
    Ok(true)
}

fn db_mark_pending_flushed(store: &mut Store, id: i64, now_rfc: &str) -> Result<()> {
    let tx = store.immediate_transaction()?;
    tx.execute(
        "UPDATE pending_queue SET status = 'flushed', updated_at = ?1 WHERE id = ?2",
        params![now_rfc, id],
    )?;
    tx.commit()?;
    Ok(())
}

fn db_mark_pending_cancelled(store: &mut Store, id: i64, now_rfc: &str) -> Result<()> {
    let tx = store.immediate_transaction()?;
    tx.execute(
        "UPDATE pending_queue SET status = 'cancelled', updated_at = ?1 WHERE id = ?2",
        params![now_rfc, id],
    )?;
    tx.commit()?;
    Ok(())
}

fn db_cancel_malformed_pending_item(
    store: &mut Store,
    id: i64,
    dedup_key: &str,
    now_rfc: &str,
) -> Result<()> {
    let tx = store.immediate_transaction()?;
    tx.execute(
        "UPDATE pending_queue SET status = 'cancelled', updated_at = ?1 WHERE id = ?2",
        params![now_rfc, id],
    )?;
    tx.execute(
        "UPDATE notifications SET status = 'failed', updated_at = ?1
         WHERE dedup_key = ?2 AND status = 'queued'",
        params![now_rfc, dedup_key],
    )?;
    tx.commit()?;
    Ok(())
}

/// Atomically writes flood details to a non-clobbering `<prefix>_YYYY-MM-DD_HHMMSS[_N].md` file with `0o600`.
fn write_non_clobbering_flood_file(
    daily_dir: &Path,
    now: &DateTime<Local>,
    prefix: &str,
    content: &str,
) -> Result<String> {
    fs::create_dir_all(daily_dir)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = FLOOD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = daily_dir.join(format!(".flood.tmp.{}.{nanos}.{seq}", std::process::id()));

    let write_res: Result<()> = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::set_permissions(&tmp_path, Permissions::from_mode(0o600))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    let base_stamp = now.format("%Y-%m-%d_%H%M%S").to_string();
    for suffix in 0..10_000u32 {
        let filename = if suffix == 0 {
            format!("{prefix}_{base_stamp}.md")
        } else {
            format!("{prefix}_{base_stamp}_{suffix}.md")
        };
        let dest: PathBuf = daily_dir.join(&filename);
        match fs::hard_link(&tmp_path, &dest) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp_path);
                if let Ok(dir) = File::open(daily_dir) {
                    let _ = dir.sync_all();
                }
                return Ok(filename);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(CoreError::Io(e));
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(CoreError::Notify(
        "unable to allocate non-clobbering flood archive filename".into(),
    ))
}

impl NotifyDispatcher {
    pub fn new() -> Self {
        Self::with_send_timeout(DEFAULT_SEND_TIMEOUT)
    }

    pub fn with_send_timeout(timeout: Duration) -> Self {
        Self {
            consecutive_failures: AtomicU32::new(0),
            send_timeout: timeout,
        }
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures.load(Ordering::SeqCst)
    }

    fn prepare_dispatch(
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        req: &NotifyRequest,
        payload: &RedactedPayload<'_>,
        now: DateTime<Local>,
    ) -> Result<PrepDecision> {
        let now_str = now.to_rfc3339();

        if config.global.paused {
            return Ok(PrepDecision::Paused);
        }

        reap_stale_sending(store, now)?;

        if config.global.dry_run || req.dry_run {
            if !db_mark_dry_run(store, req, payload.title, payload.body, &now_str)? {
                return Ok(PrepDecision::Deduplicated);
            }
            append_daily_preview(assistant_home, &now, payload.title, payload.body)?;
            return Ok(PrepDecision::DryRun);
        }

        let in_window = is_within_notify_window(now.time(), &config.global.notify_window)?;
        if !in_window && !(req.is_hard_p0 && config.global.allow_hard_p0_night) {
            let available_after =
                next_window_start_local(now, &config.global.notify_window)?.to_rfc3339();
            if !db_defer_quiet_hours(store, req, payload, &available_after, &now_str)? {
                return Ok(PrepDecision::Deduplicated);
            }
            return Ok(PrepDecision::DeferredQuietHours);
        }

        let queued_count = db_count_queued_notifications(store);
        if queued_count > 0 && queued_count >= i64::from(config.global.flood_threshold_msgs) {
            return Ok(PrepDecision::FloodCheckNeeded);
        }

        if db_reserve_sending(
            store,
            req,
            payload.title,
            payload.body,
            payload.callback_binding,
            &now_str,
        )? {
            Ok(PrepDecision::ReadyToSend)
        } else {
            Ok(PrepDecision::Deduplicated)
        }
    }

    pub async fn dispatch_at(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        req: NotifyRequest,
        now: DateTime<Local>,
    ) -> Result<NotifyOutcome> {
        let red_title = redact(&req.title).text;
        let red_body = redact(&req.body_summary).text;
        let payload = RedactedPayload {
            title: &red_title,
            body: &red_body,
            card: None,
            callback_binding: None,
        };

        match Self::prepare_dispatch(store, config, assistant_home, &req, &payload, now)? {
            PrepDecision::Paused => return Ok(NotifyOutcome::Paused),
            PrepDecision::Deduplicated => return Ok(NotifyOutcome::Deduplicated),
            PrepDecision::DryRun => return Ok(NotifyOutcome::DryRunPreview),
            PrepDecision::DeferredQuietHours => return Ok(NotifyOutcome::DeferredQuietHours),
            PrepDecision::FloodCheckNeeded => {
                let _flush = Box::pin(self.flush_pending_queue_at(
                    store,
                    config,
                    assistant_home,
                    now,
                    false,
                ))
                .await?;
                if !db_reserve_sending(store, &req, &red_title, &red_body, None, &now.to_rfc3339())?
                {
                    return Ok(NotifyOutcome::Deduplicated);
                }
            }
            PrepDecision::ReadyToSend => {}
        }

        self.deliver_live(
            store,
            config,
            assistant_home,
            &req.dedup_key,
            &red_title,
            &red_body,
        )
        .await
    }

    pub async fn dispatch_card_at(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        req: NotifyRequest,
        card_json: &serde_json::Value,
        now: DateTime<Local>,
    ) -> Result<NotifyOutcome> {
        Box::pin(self.dispatch_card_with_token_at(
            store,
            config,
            assistant_home,
            req,
            card_json,
            None,
            now,
        ))
        .await
    }

    /// Dispatches a Feishu Card 2.0 while atomically persisting optional `(callback_token, expires_at)`
    /// inside `db_reserve_sending` / `db_defer_quiet_hours` BEFORE invoking `lark-cli`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_card_with_token_at(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        req: NotifyRequest,
        card_json: &serde_json::Value,
        callback_binding: Option<(&str, &str)>,
        now: DateTime<Local>,
    ) -> Result<NotifyOutcome> {
        if !card_json.is_object() {
            return Err(CoreError::Notify("card_json must be a JSON object".into()));
        }
        let validated_binding = match callback_binding {
            Some((tok, exp)) => {
                let tok_clean = tok.trim();
                let exp_clean = exp.trim();
                if tok_clean.is_empty() {
                    return Err(CoreError::InvalidInput(
                        "callback_token must not be empty".into(),
                    ));
                }
                chrono::DateTime::parse_from_rfc3339(exp_clean).map_err(|e| {
                    CoreError::InvalidInput(format!(
                        "invalid RFC3339 callback_expires_at '{exp}': {e}"
                    ))
                })?;
                Some((tok_clean, exp_clean))
            }
            None => None,
        };
        let red_title = redact(&req.title).text;
        let red_body = redact(&req.body_summary).text;
        let red_card = redact_card_json(card_json);
        let payload = RedactedPayload {
            title: &red_title,
            body: &red_body,
            card: Some(&red_card),
            callback_binding: validated_binding,
        };

        match Self::prepare_dispatch(store, config, assistant_home, &req, &payload, now)? {
            PrepDecision::Paused => return Ok(NotifyOutcome::Paused),
            PrepDecision::Deduplicated => return Ok(NotifyOutcome::Deduplicated),
            PrepDecision::DryRun => return Ok(NotifyOutcome::DryRunPreview),
            PrepDecision::DeferredQuietHours => return Ok(NotifyOutcome::DeferredQuietHours),
            PrepDecision::FloodCheckNeeded => {
                let _flush = Box::pin(self.flush_pending_queue_at(
                    store,
                    config,
                    assistant_home,
                    now,
                    false,
                ))
                .await?;
                if !db_reserve_sending(
                    store,
                    &req,
                    &red_title,
                    &red_body,
                    validated_binding,
                    &now.to_rfc3339(),
                )? {
                    return Ok(NotifyOutcome::Deduplicated);
                }
            }
            PrepDecision::ReadyToSend => {}
        }

        Box::pin(self.deliver_live_card(
            store,
            config,
            assistant_home,
            &req.dedup_key,
            &red_title,
            &red_body,
            &red_card,
        ))
        .await
    }

    pub async fn dispatch(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        req: NotifyRequest,
    ) -> Result<NotifyOutcome> {
        self.dispatch_at(store, config, assistant_home, req, Local::now())
            .await
    }

    async fn deliver_live(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        dedup_key: &str,
        red_title: &str,
        red_body: &str,
    ) -> Result<NotifyOutcome> {
        let send_res =
            send_feishu_dm(config, dedup_key, red_title, red_body, self.send_timeout).await;
        self.finalize_delivery(
            store,
            config,
            assistant_home,
            dedup_key,
            red_title,
            red_body,
            send_res,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_live_card(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        dedup_key: &str,
        red_title: &str,
        red_body: &str,
        red_card: &serde_json::Value,
    ) -> Result<NotifyOutcome> {
        let send_res =
            send_feishu_card_3state(config, dedup_key, red_card, self.send_timeout).await;
        self.finalize_delivery(
            store,
            config,
            assistant_home,
            dedup_key,
            red_title,
            red_body,
            send_res,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_delivery(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        dedup_key: &str,
        red_title: &str,
        red_body: &str,
        send_res: FeishuSendResult,
    ) -> Result<NotifyOutcome> {
        let done_at = Local::now().to_rfc3339();
        match send_res {
            FeishuSendResult::Sent(open_msg_id) => {
                if db_record_sent(store, dedup_key, &open_msg_id, &done_at)? {
                    self.consecutive_failures.store(0, Ordering::SeqCst);
                }
                Ok(NotifyOutcome::Sent {
                    open_message_id: open_msg_id,
                })
            }
            FeishuSendResult::Uncertain(reason) => {
                tracing::warn!(
                    dedup_key = %dedup_key,
                    reason = %reason,
                    "feishu notification delivery outcome uncertain; keeping dedup lock"
                );
                db_record_uncertain_timeout(store, dedup_key, &done_at)?;
                Ok(NotifyOutcome::UncertainTimeout)
            }
            FeishuSendResult::ConfirmedFailed(reason) => {
                tracing::warn!(
                    dedup_key = %dedup_key,
                    reason = %reason,
                    "feishu notification send confirmed failed"
                );
                let Some(fails) = db_record_confirmed_failure(store, dedup_key, &done_at)? else {
                    tracing::warn!(
                        dedup_key = %dedup_key,
                        "notification row already left 'sending' (e.g. reaped to uncertain_timeout); preserving lock"
                    );
                    return Ok(NotifyOutcome::UncertainTimeout);
                };
                self.consecutive_failures.store(fails, Ordering::SeqCst);
                if fails >= 2 {
                    let _ =
                        trigger_local_fallback(assistant_home, config, red_title, red_body).await;
                    return Ok(NotifyOutcome::FailedFallbackTriggered);
                }
                Ok(NotifyOutcome::Failed)
            }
        }
    }

    async fn deliver_pending_row(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        now: DateTime<Local>,
        is_dry: bool,
        row: PendingRow,
    ) -> Result<PendingRowDelivery> {
        let now_rfc = now.to_rfc3339();
        let parsed_payload = serde_json::from_str::<serde_json::Value>(&row.payload_json).ok();
        let body_summary = parsed_payload
            .as_ref()
            .and_then(|v| {
                v.get("body_summary")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| row.title.clone());
        let is_interactive = parsed_payload
            .as_ref()
            .and_then(|v| v.get("msg_type").and_then(serde_json::Value::as_str))
            == Some("interactive");
        let queued_card = parsed_payload
            .as_ref()
            .and_then(|v| v.get("card"))
            .filter(|c| c.is_object())
            .map(redact_card_json);
        let red_title = redact(&row.title).text;
        let red_body = redact(&body_summary).text;

        if is_dry {
            // Dry-run preview only: never mutate live pending_queue or notifications rows.
            append_daily_preview(assistant_home, &now, &red_title, &red_body)?;
            return Ok(PendingRowDelivery::DryRunPreviewed);
        }

        if is_interactive && queued_card.is_none() {
            tracing::warn!(
                dedup_key = %row.dedup_key,
                "queued interactive card missing valid card object; cancelling malformed pending_queue item"
            );
            db_cancel_malformed_pending_item(
                store,
                row.id,
                &row.dedup_key,
                &Local::now().to_rfc3339(),
            )?;
            return Ok(PendingRowDelivery::NotDelivered);
        }

        let refreshed_expires_at = (now + chrono::Duration::hours(72)).to_rfc3339();
        if !db_reserve_pending_item(
            store,
            row.id,
            &row.dedup_key,
            is_interactive,
            &refreshed_expires_at,
            &now_rfc,
        )? {
            return Ok(PendingRowDelivery::NotDelivered);
        }

        let outcome = if let Some(ref red_card) = queued_card {
            self.deliver_live_card(
                store,
                config,
                assistant_home,
                &row.dedup_key,
                &red_title,
                &red_body,
                red_card,
            )
            .await?
        } else {
            self.deliver_live(
                store,
                config,
                assistant_home,
                &row.dedup_key,
                &red_title,
                &red_body,
            )
            .await?
        };
        match outcome {
            NotifyOutcome::Sent { open_message_id } => {
                db_mark_pending_flushed(store, row.id, &Local::now().to_rfc3339())?;
                Ok(PendingRowDelivery::Sent(FlushedDelivery {
                    dedup_key: row.dedup_key,
                    open_message_id,
                    is_interactive,
                }))
            }
            NotifyOutcome::UncertainTimeout => {
                db_mark_pending_cancelled(store, row.id, &Local::now().to_rfc3339())?;
                Ok(PendingRowDelivery::NotDelivered)
            }
            _ => Ok(PendingRowDelivery::NotDelivered),
        }
    }

    pub async fn flush_pending_queue_at(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        now: DateTime<Local>,
        dry_run_override: bool,
    ) -> Result<FlushOutcome> {
        self.flush_pending_queue_with_options_at(
            store,
            config,
            assistant_home,
            now,
            dry_run_override,
            false,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn flush_pending_queue_with_options_at(
        &self,
        store: &mut Store,
        config: &Config,
        assistant_home: &Path,
        now: DateTime<Local>,
        dry_run_override: bool,
        force: bool,
        item_id: Option<i64>,
    ) -> Result<FlushOutcome> {
        if let Some(id) = item_id {
            if id <= 0 {
                return Err(CoreError::InvalidInput(format!(
                    "pending_queue item_id must be positive, got {id}"
                )));
            }
        }
        if config.global.paused {
            return Ok(FlushOutcome::default());
        }
        if !force && !is_within_notify_window(now.time(), &config.global.notify_window)? {
            return Ok(FlushOutcome {
                flushed_count: 0,
                collapsed: false,
                skipped_outside_window: true,
                sent_deliveries: Vec::new(),
            });
        }

        let is_dry = config.global.dry_run || dry_run_override;
        if !is_dry {
            reap_stale_sending(store, now)?;
        }

        let now_rfc = now.to_rfc3339();
        let rows = db_fetch_pending(store, &now_rfc, force, item_id)?;
        if rows.is_empty() {
            return Ok(FlushOutcome::default());
        }

        // Interactive cards carry actionable confirmation callbacks and must NEVER be
        // flood-collapsed into a plain-text summary.
        let (interactive_rows, text_rows): (Vec<PendingRow>, Vec<PendingRow>) =
            rows.into_iter().partition(is_pending_row_interactive);

        let mut flushed_count = 0usize;
        let mut collapsed = false;
        let mut sent_deliveries: Vec<FlushedDelivery> = Vec::new();

        for row in interactive_rows {
            match self
                .deliver_pending_row(store, config, assistant_home, now, is_dry, row)
                .await?
            {
                PendingRowDelivery::DryRunPreviewed => flushed_count += 1,
                PendingRowDelivery::Sent(delivery) => {
                    flushed_count += 1;
                    sent_deliveries.push(delivery);
                }
                PendingRowDelivery::NotDelivered => {}
            }
        }

        if !text_rows.is_empty() {
            let exceeds_count = text_rows.len() >= config.global.flood_threshold_msgs as usize;
            let exceeds_hours =
                if let (Some(first), Some(last)) = (text_rows.first(), text_rows.last()) {
                    match (
                        DateTime::parse_from_rfc3339(&first.created_at),
                        DateTime::parse_from_rfc3339(&last.created_at),
                    ) {
                        (Ok(a), Ok(b)) => {
                            (b - a).num_hours() >= i64::from(config.global.flood_threshold_hours)
                        }
                        _ => false,
                    }
                } else {
                    false
                };

            let should_collapse =
                exceeds_count || (exceeds_hours && text_rows.len() >= FLOOD_HOURS_MIN_MSGS);

            if should_collapse {
                let first_id = text_rows.first().map_or(0, |r| r.id);
                let last_id = text_rows.last().map_or(0, |r| r.id);
                let summary_key = format!("flood-summary-{first_id}-{last_id}-{}", text_rows.len());

                // Avoid writing duplicate flood archive files if this batch summary is already
                // in-flight, sent, or locked in `uncertain_timeout`.
                if is_dry || !db_is_key_blocked(store, &summary_key)? {
                    let mut md = format!(
                        "# 静默/离线积压提醒汇总（{}）\n\n共积压：{} 条\n\n",
                        now.format("%Y-%m-%d %H:%M"),
                        text_rows.len()
                    );
                    for row in &text_rows {
                        let red_t = redact(&row.title).text;
                        let red_p = redact(&row.payload_json).text;
                        md.push_str(&format!(
                            "- [{}] {} ({}): {}\n  {}\n",
                            row.priority, row.created_at, row.dedup_key, red_t, red_p
                        ));
                    }
                    let daily_dir = assistant_home.join("daily");
                    let flood_prefix = if is_dry { "flood_dry_run" } else { "flood" };
                    let flood_filename = write_non_clobbering_flood_file(
                        &daily_dir,
                        &now,
                        flood_prefix,
                        &redact(&md).text,
                    )?;

                    let summary_title = format!("积压汇总提醒（{} 条）", text_rows.len());
                    let summary_body = format!(
                        "静默/离线期间累计 {} 条提醒已合并归档至 daily/{}",
                        text_rows.len(),
                        flood_filename
                    );

                    if is_dry {
                        // Dry-run preview only: never mutate live pending_queue or notifications rows.
                        append_daily_preview(assistant_home, &now, &summary_title, &summary_body)?;
                        flushed_count += text_rows.len();
                        collapsed = true;
                    } else {
                        let summary_req = NotifyRequest {
                            dedup_key: summary_key,
                            channel: "system".into(),
                            priority: "P1".into(),
                            title: summary_title.clone(),
                            body_summary: summary_body.clone(),
                            is_hard_p0: false,
                            dry_run: false,
                        };

                        if db_reserve_sending(
                            store,
                            &summary_req,
                            &summary_title,
                            &summary_body,
                            None,
                            &now_rfc,
                        )? {
                            let outcome = self
                                .deliver_live(
                                    store,
                                    config,
                                    assistant_home,
                                    &summary_req.dedup_key,
                                    &summary_title,
                                    &summary_body,
                                )
                                .await?;
                            if let NotifyOutcome::Sent { open_message_id } = outcome {
                                let flushed_at = Local::now().to_rfc3339();
                                db_mark_flood_flushed(store, &text_rows, &flushed_at)?;
                                sent_deliveries.push(FlushedDelivery {
                                    dedup_key: summary_req.dedup_key,
                                    open_message_id,
                                    is_interactive: false,
                                });
                                flushed_count += text_rows.len();
                                collapsed = true;
                            }
                        }
                    }
                }
            } else {
                for row in text_rows {
                    match self
                        .deliver_pending_row(store, config, assistant_home, now, is_dry, row)
                        .await?
                    {
                        PendingRowDelivery::DryRunPreviewed => flushed_count += 1,
                        PendingRowDelivery::Sent(delivery) => {
                            flushed_count += 1;
                            sent_deliveries.push(delivery);
                        }
                        PendingRowDelivery::NotDelivered => {}
                    }
                }
            }
        }

        Ok(FlushOutcome {
            flushed_count,
            collapsed,
            skipped_outside_window: false,
            sent_deliveries,
        })
    }
}

fn append_daily_preview(
    assistant_home: &Path,
    now: &DateTime<Local>,
    title: &str,
    body: &str,
) -> Result<()> {
    let daily_dir = assistant_home.join("daily");
    fs::create_dir_all(&daily_dir)?;
    let log_path = daily_dir.join("dry_run_notify.log");
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)?;
    let line = redact(&format!(
        "[{}] {} — {}\n",
        now.to_rfc3339(),
        title,
        body.replace('\n', " ")
    ))
    .text;
    f.write_all(line.as_bytes())?;
    Ok(())
}

/// Normalizes an arbitrary `dedup_key` into a deterministic <=50 ASCII character `--idempotency-key`.
fn normalize_idempotency_key(dedup_key: &str) -> String {
    let trimmed = dedup_key.trim();
    let is_safe_direct = !trimmed.is_empty()
        && trimmed.len() <= 50
        && !trimmed.starts_with('-')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if is_safe_direct {
        return trimmed.to_owned();
    }

    let mut hasher = Sha256::new();
    hasher.update(dedup_key.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let hash32 = &digest[..32];

    let prefix: String = trimmed
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        .take(16)
        .map(char::from)
        .collect();
    let clean_prefix = prefix.trim_start_matches('-');
    if clean_prefix.is_empty() {
        format!("wb-{hash32}")
    } else {
        format!("{clean_prefix}-{hash32}")
    }
}

fn replace_placeholders_single_pass(input: &str, vars: &HashMap<&str, &str>) -> String {
    if !input.contains("{{") || vars.is_empty() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i..].starts_with(b"{{") {
            if let Some(rel_end) = input[i + 2..].find("}}") {
                let key = &input[i + 2..i + 2 + rel_end];
                if !key.contains("{{") {
                    if let Some(val) = vars.get(key) {
                        out.push_str(val);
                        i = i + 2 + rel_end + 2;
                        continue;
                    }
                }
            }
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn substitute_card_value(value: &mut serde_json::Value, vars: &HashMap<&str, &str>) {
    match value {
        serde_json::Value::String(s) => {
            if s.contains("{{") {
                *s = replace_placeholders_single_pass(s, vars);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                substitute_card_value(item, vars);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                substitute_card_value(v, vars);
            }
        }
        _ => {}
    }
}

/// Renders a JSON card template by safely substituting `{{key}}` placeholders inside
/// parsed JSON string values so quotes, newlines, backslashes, or nested `{{...}}`
/// tokens in substituted values never break JSON or cause double-substitution.
pub fn render_card_template(
    template_json: &str,
    vars: &[(&str, &str)],
) -> Result<serde_json::Value> {
    let mut parsed: serde_json::Value = serde_json::from_str(template_json)?;
    if !parsed.is_object() {
        return Err(CoreError::Notify(
            "card template root must be a JSON object".into(),
        ));
    }
    let mut var_map: HashMap<&str, &str> = HashMap::with_capacity(vars.len());
    for &(k, v) in vars {
        let normalized = k
            .strip_prefix("{{")
            .and_then(|s| s.strip_suffix("}}"))
            .unwrap_or(k);
        var_map.insert(normalized, v);
    }
    substitute_card_value(&mut parsed, &var_map);
    Ok(parsed)
}

fn sanitize_card_url(raw: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw.trim()) else {
        return redact(raw).text;
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    if parsed.query().is_some() {
        const SENSITIVE_KEYS: &[&str] = &[
            "api_key",
            "apikey",
            "token",
            "access_token",
            "secret",
            "key",
            "password",
            "authorization",
            "sig",
            "signature",
        ];
        let kept: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !SENSITIVE_KEYS.contains(&k.to_ascii_lowercase().as_str()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in kept {
                qp.append_pair(&k, &v);
            }
        }
    }
    parsed.to_string()
}

fn sanitize_card_url_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(sanitize_card_url(s)),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), sanitize_card_url_value(v));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sanitize_card_url_value).collect())
        }
        _ => value.clone(),
    }
}

fn redact_card_node(value: &serde_json::Value, parent_key: Option<&str>) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| redact_card_node(item, parent_key))
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            let tag = map.get("tag").and_then(serde_json::Value::as_str);
            let is_text_node = matches!(tag, Some("markdown" | "plain_text" | "lark_md"));
            let is_summary_node = parent_key == Some("summary");
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                // Preserve callback values and style definitions intact.
                if matches!(k.as_str(), "behaviors" | "style") {
                    out.insert(k.clone(), v.clone());
                    continue;
                }
                if matches!(k.as_str(), "card_link" | "multi_url" | "open_url") {
                    out.insert(k.clone(), sanitize_card_url_value(v));
                    continue;
                }
                if matches!(k.as_str(), "text" | "placeholder") {
                    if let Some(s) = v.as_str() {
                        out.insert(k.clone(), serde_json::Value::String(redact(s).text));
                        continue;
                    }
                }
                if k == "content" && (is_text_node || is_summary_node) {
                    if let Some(s) = v.as_str() {
                        out.insert(k.clone(), serde_json::Value::String(redact(s).text));
                        continue;
                    }
                }
                if k == "i18n_content" && (is_text_node || is_summary_node) {
                    if let Some(i18n_map) = v.as_object() {
                        let mut red_i18n = serde_json::Map::with_capacity(i18n_map.len());
                        for (lang, text_val) in i18n_map {
                            if let Some(s) = text_val.as_str() {
                                red_i18n.insert(
                                    lang.clone(),
                                    serde_json::Value::String(redact(s).text),
                                );
                            } else {
                                red_i18n.insert(lang.clone(), text_val.clone());
                            }
                        }
                        out.insert(k.clone(), serde_json::Value::Object(red_i18n));
                        continue;
                    }
                }
                out.insert(k.clone(), redact_card_node(v, Some(k.as_str())));
            }
            serde_json::Value::Object(out)
        }
        _ => value.clone(),
    }
}

fn redact_card_json(card_json: &serde_json::Value) -> serde_json::Value {
    redact_card_node(card_json, None)
}

fn check_lark_json_status(parsed: &serde_json::Value) -> LarkStatusCheck {
    let ok_field = parsed.get("ok");
    let code_field = parsed.get("code");

    let ok_bool = ok_field.and_then(serde_json::Value::as_bool);
    let code_int = code_field.and_then(serde_json::Value::as_i64);

    if ok_field.is_some() && ok_bool != Some(true) {
        return LarkStatusCheck::ExplicitError(format!(
            "lark-cli returned ok={}",
            ok_field.map_or_else(|| "none".into(), serde_json::Value::to_string)
        ));
    }
    if code_field.is_some() && code_int != Some(0) {
        return LarkStatusCheck::ExplicitError(format!(
            "lark-cli returned non-zero code={}",
            code_field.map_or_else(|| "none".into(), serde_json::Value::to_string)
        ));
    }
    if let Some(nested_code) = parsed.pointer("/data/code") {
        if nested_code.as_i64() != Some(0) {
            return LarkStatusCheck::ExplicitError(format!(
                "lark-cli returned non-zero data.code={nested_code}"
            ));
        }
    }
    if ok_bool == Some(true) || code_int == Some(0) {
        LarkStatusCheck::Ok
    } else {
        LarkStatusCheck::MissingStatus
    }
}

fn extract_lark_message_id(parsed: &serde_json::Value) -> Option<String> {
    parsed
        .pointer("/data/message_id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            parsed
                .pointer("/message_id")
                .and_then(serde_json::Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn stderr_indicates_uncertain_transport(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "unexpected eof",
        "early eof",
        "connection reset",
        "reset by peer",
        "broken pipe",
        "connection closed",
        "connection aborted",
        "connection lost",
        "network disconnect",
        "remote disconnected",
        "socket hang up",
        "context deadline exceeded",
        "client.timeout",
        "i/o timeout",
        "timed out",
        "timeout awaiting response",
        "gateway timeout",
        "use of closed network connection",
        "server closed idle connection",
    ];
    if PATTERNS.iter().any(|p| text.contains(p)) {
        return true;
    }
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "eof" || tok == "504")
}

async fn send_feishu_message(
    config: &Config,
    dedup_key: &str,
    msg_type: &str,
    content_json: &str,
    timeout: Duration,
) -> FeishuSendResult {
    let user_open_id = config.channels.feishu.user_open_id.trim();
    if user_open_id.is_empty() {
        return FeishuSendResult::ConfirmedFailed("feishu.user_open_id is empty".into());
    }
    let idem_key = normalize_idempotency_key(dedup_key);
    let lark_bin = config.channels.integrations.lark_cli_bin.as_str();
    let out = match run_command(ProcRequest {
        program: lark_bin,
        args: &[
            "im",
            "+messages-send",
            "--as",
            "bot",
            "--user-id",
            user_open_id,
            "--msg-type",
            msg_type,
            "--content",
            content_json,
            "--idempotency-key",
            &idem_key,
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout,
        max_output_bytes: 1024 * 1024,
    })
    .await
    {
        Ok(out) => out,
        Err(e) => {
            return FeishuSendResult::ConfirmedFailed(format!("failed to execute lark-cli: {e}"))
        }
    };

    if out.timed_out || out.output_truncated {
        return FeishuSendResult::Uncertain(if out.timed_out {
            "lark-cli send timed out".into()
        } else {
            "lark-cli send output truncated".into()
        });
    }
    if out.exit_code != 0 {
        if stderr_indicates_uncertain_transport(&out.stderr) {
            return FeishuSendResult::Uncertain(format!(
                "lark-cli send exited {} after uncertain network disconnect/EOF",
                out.exit_code
            ));
        }
        return FeishuSendResult::ConfirmedFailed(format!(
            "lark-cli send failed (exit={})",
            out.exit_code
        ));
    }

    let parsed: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(e) => {
            return FeishuSendResult::Uncertain(format!(
                "lark-cli exited 0 with unparseable json: {e}"
            ));
        }
    };

    match check_lark_json_status(&parsed) {
        LarkStatusCheck::Ok => match extract_lark_message_id(&parsed) {
            Some(msg_id) => FeishuSendResult::Sent(msg_id),
            None => FeishuSendResult::Uncertain(
                "lark-cli exited 0 with success status but missing message_id".into(),
            ),
        },
        LarkStatusCheck::ExplicitError(reason) => FeishuSendResult::ConfirmedFailed(reason),
        LarkStatusCheck::MissingStatus => {
            FeishuSendResult::Uncertain("lark-cli exited 0 without ok=true or code=0".into())
        }
    }
}

async fn send_feishu_dm(
    config: &Config,
    dedup_key: &str,
    title: &str,
    body: &str,
    timeout: Duration,
) -> FeishuSendResult {
    let msg_text = format!("{title}\n{body}");
    let content_json = serde_json::json!({ "text": msg_text }).to_string();
    send_feishu_message(config, dedup_key, "text", &content_json, timeout).await
}

async fn send_feishu_card_3state(
    config: &Config,
    dedup_key: &str,
    redacted_card_json: &serde_json::Value,
    timeout: Duration,
) -> FeishuSendResult {
    if !redacted_card_json.is_object() {
        return FeishuSendResult::ConfirmedFailed("card_json must be a JSON object".into());
    }
    let card_str = match serde_json::to_string(redacted_card_json) {
        Ok(s) => s,
        Err(e) => {
            return FeishuSendResult::ConfirmedFailed(format!("failed to serialize card_json: {e}"))
        }
    };
    send_feishu_message(config, dedup_key, "interactive", &card_str, timeout).await
}

pub async fn send_feishu_card(
    config: &Config,
    card_json: &serde_json::Value,
    dedup_key: &str,
) -> Result<String> {
    if !card_json.is_object() {
        return Err(CoreError::Notify("card_json must be a JSON object".into()));
    }
    let red_card = redact_card_json(card_json);
    match send_feishu_card_3state(config, dedup_key, &red_card, DEFAULT_SEND_TIMEOUT).await {
        FeishuSendResult::Sent(msg_id) => Ok(msg_id),
        FeishuSendResult::ConfirmedFailed(reason) | FeishuSendResult::Uncertain(reason) => {
            Err(CoreError::Notify(reason))
        }
    }
}

pub async fn update_card_via_token(
    config: &Config,
    token: &str,
    card_json: &serde_json::Value,
) -> Result<()> {
    let tok = token.trim();
    if tok.is_empty() {
        return Err(CoreError::Notify("card update token is empty".into()));
    }
    if !card_json.is_object() {
        return Err(CoreError::Notify("card_json must be a JSON object".into()));
    }
    let red_card = redact_card_json(card_json);
    let data_json = serde_json::json!({
        "token": tok,
        "card": red_card,
    })
    .to_string();
    let lark_bin = config.channels.integrations.lark_cli_bin.as_str();
    let out = run_command(ProcRequest {
        program: lark_bin,
        args: &[
            "api",
            "POST",
            "/open-apis/interactive/v1/card/update",
            "--as",
            "bot",
            "--data",
            &data_json,
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: DEFAULT_SEND_TIMEOUT,
        max_output_bytes: 1024 * 1024,
    })
    .await?;

    if out.timed_out {
        return Err(CoreError::Notify(
            "lark-cli card update via token timed out".into(),
        ));
    }
    if out.output_truncated {
        return Err(CoreError::Notify(
            "lark-cli card update via token output truncated".into(),
        ));
    }
    if out.exit_code != 0 {
        return Err(CoreError::Notify(format!(
            "lark-cli card update via token failed (exit={})",
            out.exit_code
        )));
    }

    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Notify(format!("invalid lark-cli card update json: {e}")))?;
    match check_lark_json_status(&parsed) {
        LarkStatusCheck::Ok => Ok(()),
        LarkStatusCheck::ExplicitError(reason) => Err(CoreError::Notify(reason)),
        LarkStatusCheck::MissingStatus => Err(CoreError::Notify(
            "lark-cli card update response missing ok=true or code=0".into(),
        )),
    }
}

pub async fn patch_feishu_card(
    config: &Config,
    open_message_id: &str,
    card_json: &serde_json::Value,
) -> Result<()> {
    let msg_id = open_message_id.trim();
    if msg_id.is_empty() {
        return Err(CoreError::Notify("open_message_id is empty".into()));
    }
    if !card_json.is_object() {
        return Err(CoreError::Notify("card_json must be a JSON object".into()));
    }
    let red_card = redact_card_json(card_json);
    let card_str = serde_json::to_string(&red_card)?;
    let patch_data = serde_json::json!({ "content": card_str }).to_string();
    let lark_bin = config.channels.integrations.lark_cli_bin.as_str();
    let out = run_command(ProcRequest {
        program: lark_bin,
        args: &[
            "im",
            "messages",
            "patch",
            "--as",
            "bot",
            "--message-id",
            msg_id,
            "--data",
            &patch_data,
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: DEFAULT_SEND_TIMEOUT,
        max_output_bytes: 1024 * 1024,
    })
    .await?;

    if out.timed_out {
        return Err(CoreError::Notify("lark-cli card patch timed out".into()));
    }
    if out.output_truncated {
        return Err(CoreError::Notify(
            "lark-cli card patch output truncated".into(),
        ));
    }
    if out.exit_code != 0 {
        return Err(CoreError::Notify(format!(
            "lark-cli card patch failed (exit={})",
            out.exit_code
        )));
    }

    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Notify(format!("invalid lark-cli card patch json: {e}")))?;
    match check_lark_json_status(&parsed) {
        LarkStatusCheck::Ok => Ok(()),
        LarkStatusCheck::ExplicitError(reason) => Err(CoreError::Notify(reason)),
        LarkStatusCheck::MissingStatus => Err(CoreError::Notify(
            "lark-cli card patch response missing ok=true or code=0".into(),
        )),
    }
}

#[cfg(test)]
fn build_osascript_fallback_args<'a>(body: &'a str, title: &'a str) -> [&'a str; 9] {
    [
        "-e",
        "on run argv",
        "-e",
        "display notification (item 1 of argv) with title (item 2 of argv)",
        "-e",
        "end run",
        "--",
        body,
        title,
    ]
}

const MAX_LOCAL_NOTIFICATION_BODY_CHARS: usize = 160;

fn normalize_alnum_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn is_markdown_divider_line(line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3 && compact.chars().all(|c| matches!(c, '-' | '*' | '_'))
}

fn clean_markdown_line(raw: &str) -> String {
    let mut cur = raw.trim();
    loop {
        let next = cur
            .trim_start_matches('#')
            .trim_start_matches('>')
            .trim_start();
        let next = next
            .strip_prefix("- ")
            .or_else(|| next.strip_prefix("* "))
            .or_else(|| next.strip_prefix("+ "))
            .or_else(|| next.strip_prefix("• "))
            .or_else(|| next.strip_prefix("· "))
            .unwrap_or(next)
            .trim_start();
        if next.len() == cur.len() {
            break;
        }
        cur = next;
    }
    let no_html = strip_html_tags(cur);
    let cleaned = no_html.replace("**", "").replace("__", "").replace('`', "");
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Converts raw Markdown notification bodies into compact, redacted plain text (<= 160 chars)
/// suitable for native macOS notification banners.
pub fn format_plain_notification_body(title: &str, body: &str) -> String {
    let clean_title = redact(title).text.replace('\0', "");
    let title_key = normalize_alnum_key(&clean_title);
    let red_body = redact(body).text.replace('\0', "");

    let mut lines: Vec<String> = Vec::new();
    for raw_line in red_body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || is_markdown_divider_line(trimmed) {
            continue;
        }
        let cleaned = clean_markdown_line(trimmed);
        if cleaned.is_empty() {
            continue;
        }
        if lines.is_empty() && !title_key.is_empty() && normalize_alnum_key(&cleaned) == title_key {
            continue;
        }
        lines.push(cleaned);
    }

    let joined = lines.join(" · ");
    if joined.is_empty() {
        return "请打开本地工作台查看详情".to_owned();
    }
    let char_count = joined.chars().count();
    if char_count <= MAX_LOCAL_NOTIFICATION_BODY_CHARS {
        joined
    } else {
        let prefix: String = joined
            .chars()
            .take(MAX_LOCAL_NOTIFICATION_BODY_CHARS.saturating_sub(1))
            .collect();
        format!("{prefix}…")
    }
}

fn write_local_notification_spool(
    assistant_home: &Path,
    clean_title: &str,
    clean_body: &str,
) -> Result<PathBuf> {
    let spool_dir = assistant_home.join("run").join("local_notifications");
    fs::create_dir_all(&spool_dir)?;
    let _ = fs::set_permissions(&spool_dir, Permissions::from_mode(0o700));

    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut rand_bytes = [0u8; 4];
    rand::thread_rng().fill(&mut rand_bytes);
    let rand8 = hex::encode(rand_bytes);
    let id = format!("{ts_ms}_{rand8}");
    let path = spool_dir.join(format!("{id}.json"));

    let payload = serde_json::json!({
        "id": id,
        "title": clean_title,
        "body": clean_body,
        "created_at": Local::now().to_rfc3339(),
    });
    let mut bytes = serde_json::to_vec_pretty(&payload)?;
    bytes.push(b'\n');
    atomic_write_bytes_unlocked(&path, &bytes, 0o600)?;
    Ok(path)
}

pub async fn trigger_local_fallback(
    assistant_home: &Path,
    config: &Config,
    title: &str,
    body: &str,
) -> Result<()> {
    let clean_title = redact(title).text.replace('\0', "").trim().to_owned();
    let clean_body = format_plain_notification_body(&clean_title, body);

    // Always write an atomic 0600 local spool file under `<assistant_home>/run/local_notifications/`
    // for the bundled macOS app (`UNUserNotificationCenter`) to display with the app icon.
    // Never invoke bare `osascript` or the unbundled `workbench-helper` CLI (which falls back to
    // `osascript` and would double-fire a Script Editor banner alongside the bundled app's spool watcher).
    write_local_notification_spool(assistant_home, &clean_title, &clean_body)?;

    let helper = config.channels.integrations.swift_helper_bin.trim();
    let helper_path = Path::new(helper);
    let is_unbundled_workbench_helper = helper_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name == "workbench-helper");
    if !helper.is_empty() && helper_path.is_absolute() && !is_unbundled_workbench_helper {
        let _ = run_command(ProcRequest {
            program: helper,
            args: &["notify", "--title", &clean_title, "--body", &clean_body],
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(10),
            max_output_bytes: 64 * 1024,
        })
        .await;
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const STRICT_LARK_TEXT_MOCK: &str = r#"#!/usr/bin/env python3
import json
import sys

args = sys.argv[1:]
if len(args) < 2 or args[:2] != ["im", "+messages-send"]:
    sys.stderr.write(f"unexpected subcommand: {args}\n")
    sys.exit(2)

vals = {}
has_json = False
i = 2
while i < len(args):
    tok = args[i]
    if tok == "--json":
        if has_json:
            sys.stderr.write("duplicate --json\n")
            sys.exit(2)
        has_json = True
        i += 1
    elif tok in ("--as", "--user-id", "--msg-type", "--content", "--idempotency-key"):
        if tok in vals or i + 1 >= len(args):
            sys.stderr.write(f"invalid flag: {tok}\n")
            sys.exit(2)
        vals[tok] = args[i + 1]
        i += 2
    else:
        sys.stderr.write(f"unexpected flag: {tok}\n")
        sys.exit(2)

if (
    vals.get("--as") != "bot"
    or not vals.get("--user-id")
    or vals.get("--msg-type") != "text"
    or "--content" not in vals
    or not vals.get("--idempotency-key")
    or not has_json
):
    sys.stderr.write(f"missing required flags: {vals}\n")
    sys.exit(2)

idem = vals["--idempotency-key"]
if len(idem) > 50 or not idem.isascii():
    sys.stderr.write("invalid idempotency-key\n")
    sys.exit(2)

content = vals["--content"]
if not content.startswith("{"):
    sys.stderr.write("--content must be JSON object\n")
    sys.exit(2)
try:
    parsed = json.loads(content)
except Exception as exc:
    sys.stderr.write(f"invalid JSON --content: {exc}\n")
    sys.exit(2)
if not isinstance(parsed, dict) or set(parsed.keys()) != {"text"} or not isinstance(parsed.get("text"), str):
    sys.stderr.write(f"invalid text content schema: {parsed}\n")
    sys.exit(2)

print('{"ok":true,"data":{"message_id":"om_live_ok"}}')
"#;

    #[test]
    fn osascript_fallback_uses_argv_not_interpolation() {
        let hostile_body = "hello\"; do shell script \"touch /tmp/pwned\"; \"\nline2 \\";
        let hostile_title = "title\" & (do shell script \"id\") & \"";
        let args = build_osascript_fallback_args(hostile_body, hostile_title);
        assert_eq!(
            args[..7],
            [
                "-e",
                "on run argv",
                "-e",
                "display notification (item 1 of argv) with title (item 2 of argv)",
                "-e",
                "end run",
                "--",
            ]
        );
        assert_eq!(args[7], hostile_body);
        assert_eq!(args[8], hostile_title);
    }

    #[test]
    fn format_plain_notification_body_strips_markdown_redacts_and_dedups_title() {
        let title = "☀️ 每日晨报 · 2026-12-20";
        let raw_body = "# 每日晨报 (2026-12-20)\n\n> **AI 服务不可用**（降级模式）\n---\n- 联系 `Demo` 13800138000\n* **SK27** 产线待确认\n";
        let plain = format_plain_notification_body(title, raw_body);
        assert!(
            !plain.contains('#')
                && !plain.contains('>')
                && !plain.contains("**")
                && !plain.contains('`')
                && !plain.contains("---"),
            "markdown markers must be stripped: {plain}"
        );
        assert!(
            !plain.contains("每日晨报 (2026-12-20)"),
            "duplicate title heading line must be skipped: {plain}"
        );
        assert!(
            !plain.contains("13800138000") && plain.contains("[PHONE_1]"),
            "phone numbers must be redacted: {plain}"
        );
        assert!(plain.contains("AI 服务不可用"));
        assert!(plain.contains("SK27 产线待确认"));
        assert!(plain.chars().count() <= MAX_LOCAL_NOTIFICATION_BODY_CHARS);

        let long_body = "产线风险待处理".repeat(50);
        let clipped = format_plain_notification_body("告警", &long_body);
        assert!(clipped.chars().count() <= MAX_LOCAL_NOTIFICATION_BODY_CHARS);
        assert!(clipped.ends_with('…'));
    }

    #[tokio::test]
    async fn trigger_local_fallback_writes_0600_spool_json_and_never_invokes_osascript() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("wb-notify-spool-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&home).unwrap();

        let poison_helper = home.join("workbench-helper");
        let poison_marker = home.join("helper_should_not_run.marker");
        fs::write(
            &poison_helper,
            format!("#!/bin/sh\necho ran > \"{}\"\n", poison_marker.display()),
        )
        .unwrap();
        fs::set_permissions(&poison_helper, Permissions::from_mode(0o755)).unwrap();

        let cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true, "dry_run": false },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini"
            },
            "channels": {
                "integrations": {
                    "swift_helper_bin": poison_helper.to_str().unwrap()
                }
            }
        }))
        .unwrap();

        trigger_local_fallback(
            &home,
            &cfg,
            "☀️ 每日晨报 · 2026-12-20",
            "# 每日晨报 (2026-12-20)\n\n> **AI 服务不可用** 联系 13800138000",
        )
        .await
        .unwrap();
        assert!(
            !poison_marker.exists(),
            "unbundled workbench-helper must NOT be invoked for notify fallback"
        );

        let spool_dir = home.join("run/local_notifications");
        let files: Vec<PathBuf> = fs::read_dir(&spool_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .collect();
        assert_eq!(files.len(), 1, "expected 1 spool JSON file");
        let mode = fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "spool notification JSON must be 0600");

        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&files[0]).unwrap()).unwrap();
        assert!(!parsed["id"].as_str().unwrap().is_empty());
        assert_eq!(parsed["title"], "☀️ 每日晨报 · 2026-12-20");
        assert!(!parsed["created_at"].as_str().unwrap().is_empty());
        let body = parsed["body"].as_str().unwrap();
        assert!(body.contains("AI 服务不可用"));
        assert!(body.contains("[PHONE_1]"));
        assert!(!body.contains("13800138000"));
        assert!(!body.contains('#') && !body.contains('>') && !body.contains("**"));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn idempotency_key_is_always_safe_ascii_and_at_most_50_chars() {
        assert_eq!(
            normalize_idempotency_key("digest-2026-12-20"),
            "digest-2026-12-20"
        );
        let long_key = format!("very-long-key-{}", "x".repeat(80));
        let norm_long = normalize_idempotency_key(&long_key);
        assert!(norm_long.len() <= 50);
        assert!(norm_long.is_ascii());
        assert!(!norm_long.starts_with('-'));

        let unicode_key = "通知-测试 key/with spaces";
        let norm_uni = normalize_idempotency_key(unicode_key);
        assert!(norm_uni.len() <= 50);
        assert!(norm_uni.is_ascii());
        assert!(!norm_uni.starts_with('-'));

        let dash_key = "--evil-flag";
        let norm_dash = normalize_idempotency_key(dash_key);
        assert!(norm_dash.len() <= 50);
        assert!(!norm_dash.starts_with('-'));
    }

    #[tokio::test]
    async fn live_notification_not_dropped_when_flood_collapse_triggers() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-notify-flood-{nanos}"));
        fs::create_dir_all(&temp).unwrap();

        let mock_lark = temp.join("mock-lark");
        fs::write(&mock_lark, STRICT_LARK_TEXT_MOCK).unwrap();
        fs::set_permissions(&mock_lark, Permissions::from_mode(0o755)).unwrap();

        let cfg_json = serde_json::json!({
            "schema_version": 1,
            "global": {
                "notify_window": "09:00-23:00",
                "flood_threshold_msgs": 2,
                "flood_threshold_hours": 6,
                "redact_outbound": true,
                "dry_run": false
            },
            "llm": { "base_url": "https://api.example.com/v1", "default_model": "gpt-4o-mini" },
            "channels": {
                "feishu": { "user_open_id": "ou_demo_001" },
                "integrations": { "lark_cli_bin": mock_lark.to_str().unwrap() }
            }
        });
        fs::write(temp.join("monitor_config.json"), cfg_json.to_string()).unwrap();
        let cfg = Config::load_snapshot(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();
        let dispatcher = NotifyDispatcher::new();

        // Defer 3 items during quiet hours so queued_count >= flood_threshold_msgs (2).
        let night = Local.with_ymd_and_hms(2026, 12, 20, 2, 0, 0).unwrap();
        for i in 0..3 {
            let out = dispatcher
                .dispatch_at(
                    &mut store,
                    &cfg,
                    &temp,
                    NotifyRequest {
                        dedup_key: format!("q-{i}"),
                        channel: "wechat".into(),
                        priority: "P1".into(),
                        title: format!("Queued {i}"),
                        body_summary: "Queued body".into(),
                        is_hard_p0: false,
                        dry_run: false,
                    },
                    night,
                )
                .await
                .unwrap();
            assert_eq!(out, NotifyOutcome::DeferredQuietHours);
        }

        // Now dispatch a live daytime notification -> must collapse backlog AND deliver live req!
        let day = Local.with_ymd_and_hms(2026, 12, 20, 9, 30, 0).unwrap();
        let live_out = dispatcher
            .dispatch_at(
                &mut store,
                &cfg,
                &temp,
                NotifyRequest {
                    dedup_key: "live-after-flood".into(),
                    channel: "feishu".into(),
                    priority: "P0".into(),
                    title: "Live P0".into(),
                    body_summary: "Must not be dropped".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                day,
            )
            .await
            .unwrap();

        assert_eq!(
            live_out,
            NotifyOutcome::Sent {
                open_message_id: "om_live_ok".into()
            }
        );
        let rows = store.list_notifications(20).unwrap();
        assert!(rows
            .iter()
            .any(|r| r.dedup_key == "live-after-flood" && r.status == "sent"));
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn stderr_transport_classifier_catches_504_and_gateway_timeout() {
        assert!(stderr_indicates_uncertain_transport(
            b"HTTP/1.1 504 Gateway Timeout"
        ));
        assert!(stderr_indicates_uncertain_transport(
            b"upstream gateway timeout while waiting for response"
        ));
        assert!(stderr_indicates_uncertain_transport(b"status code: 504"));
        assert!(!stderr_indicates_uncertain_transport(
            b"error code 230504: permission denied"
        ));
    }

    #[tokio::test]
    async fn late_confirmed_failure_cannot_downgrade_reaped_uncertain_timeout() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-notify-guard-{nanos}"));
        fs::create_dir_all(&temp).unwrap();

        let mock_lark = temp.join("mock-lark");
        fs::write(&mock_lark, STRICT_LARK_TEXT_MOCK).unwrap();
        fs::set_permissions(&mock_lark, Permissions::from_mode(0o755)).unwrap();

        let cfg_json = serde_json::json!({
            "schema_version": 1,
            "global": {
                "notify_window": "09:00-23:00",
                "flood_threshold_msgs": 50,
                "flood_threshold_hours": 6,
                "redact_outbound": true,
                "dry_run": false
            },
            "llm": { "base_url": "https://api.example.com/v1", "default_model": "gpt-4o-mini" },
            "channels": {
                "feishu": { "user_open_id": "ou_demo_001" },
                "integrations": { "lark_cli_bin": mock_lark.to_str().unwrap() }
            }
        });
        fs::write(temp.join("monitor_config.json"), cfg_json.to_string()).unwrap();
        let cfg = Config::load_snapshot(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();

        let t0 = Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();
        let req = NotifyRequest {
            dedup_key: "late-fail-guard".into(),
            channel: "feishu".into(),
            priority: "P0".into(),
            title: "In-flight alert".into(),
            body_summary: "Should stay locked".into(),
            is_hard_p0: false,
            dry_run: false,
        };
        assert!(db_reserve_sending(
            &mut store,
            &req,
            &req.title,
            &req.body_summary,
            None,
            &t0.to_rfc3339()
        )
        .unwrap());

        // Reaper runs >10 minutes later and transitions 'sending' -> 'uncertain_timeout'.
        let t1 = t0 + chrono::Duration::seconds(601);
        assert_eq!(reap_stale_sending(&mut store, t1).unwrap(), 1);

        // Late in-flight process exits non-zero and tries to record confirmed failure -> MUST be ignored!
        let fail_res =
            db_record_confirmed_failure(&mut store, &req.dedup_key, &t1.to_rfc3339()).unwrap();
        assert_eq!(fail_res, None);
        assert_eq!(store.get_kv(KV_CONSECUTIVE_FAILURES).unwrap(), None);

        let status: String = store
            .connection()
            .query_row(
                "SELECT status FROM notifications WHERE dedup_key = ?1",
                params![req.dedup_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "uncertain_timeout");

        // Next dispatch_at remains fail-closed (Deduplicated).
        let dispatcher = NotifyDispatcher::new();
        let next_out = dispatcher
            .dispatch_at(&mut store, &cfg, &temp, req.clone(), t1)
            .await
            .unwrap();
        assert_eq!(next_out, NotifyOutcome::Deduplicated);

        // Late confirmed success CAN upgrade 'uncertain_timeout' -> 'sent'.
        assert!(
            db_record_sent(&mut store, &req.dedup_key, "om_late_ok", &t1.to_rfc3339()).unwrap()
        );
        let sent_status: String = store
            .connection()
            .query_row(
                "SELECT status FROM notifications WHERE dedup_key = ?1",
                params![req.dedup_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sent_status, "sent");

        // Once 'sent', late uncertain_timeout cannot downgrade it back.
        db_record_uncertain_timeout(&mut store, &req.dedup_key, &t1.to_rfc3339()).unwrap();
        let still_sent: String = store
            .connection()
            .query_row(
                "SELECT status FROM notifications WHERE dedup_key = ?1",
                params![req.dedup_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still_sent, "sent");

        let _ = fs::remove_dir_all(&temp);
    }

    #[tokio::test]
    async fn dispatch_card_with_token_binds_presend_and_refreshes_expiry_on_quiet_hours_flush() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-notify-presend-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let db_path = temp.join("assistant.db");
        let observed_log = temp.join("observed_sending_row.json");

        // Mock lark-cli inspects SQLite DURING live send (while status == 'sending') to prove
        // callback_token & callback_expires_at are persisted BEFORE lark-cli runs!
        let mock_lark = temp.join("mock-lark-card");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sqlite3, sys

args = sys.argv[1:]
idem = args[args.index("--idempotency-key") + 1]
conn = sqlite3.connect({db_path:?})
row = conn.execute(
    "SELECT status, callback_token, COALESCE(callback_expires_at, '') FROM notifications WHERE dedup_key = ?",
    (idem,),
).fetchone()
conn.close()
with open({obs:?}, "a", encoding="utf-8") as f:
    f.write(json.dumps({{"dedup_key": idem, "row": list(row) if row else None}}) + "\n")
print(json.dumps({{"ok": True, "data": {{"message_id": f"om_card_{{idem[:10]}}"}}}}))
"#,
            db_path = db_path.to_str().unwrap(),
            obs = observed_log.to_str().unwrap()
        );
        fs::write(&mock_lark, script).unwrap();
        fs::set_permissions(&mock_lark, Permissions::from_mode(0o755)).unwrap();

        let cfg_json = serde_json::json!({
            "schema_version": 1,
            "global": {
                "notify_window": "09:00-23:00",
                "allow_hard_p0_night": false,
                "flood_threshold_msgs": 50,
                "flood_threshold_hours": 6,
                "redact_outbound": true,
                "dry_run": false
            },
            "llm": { "base_url": "https://api.example.com/v1", "default_model": "gpt-4o-mini" },
            "channels": {
                "feishu": { "user_open_id": "ou_demo_001" },
                "integrations": { "lark_cli_bin": mock_lark.to_str().unwrap() }
            }
        });
        fs::write(temp.join("monitor_config.json"), cfg_json.to_string()).unwrap();
        let cfg = Config::load_snapshot(&temp).unwrap();
        let mut store = Store::open(&db_path).unwrap();
        let dispatcher = NotifyDispatcher::new();

        // 1. Live in-window send -> callback_token & expires_at MUST already be committed while status='sending'
        let day_t0 = Local.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();
        let exp_live = (day_t0 + chrono::Duration::hours(72)).to_rfc3339();
        let tok_live = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let card = serde_json::json!({
            "schema": "2.0",
            "header": { "template": "red", "title": { "tag": "plain_text", "content": "P0" } },
            "body": { "elements": [{ "tag": "markdown", "content": "urgent" }] }
        });
        let out_live = dispatcher
            .dispatch_card_with_token_at(
                &mut store,
                &cfg,
                &temp,
                NotifyRequest {
                    dedup_key: "p0-presend-live".into(),
                    channel: "feishu".into(),
                    priority: "P0".into(),
                    title: "P0 live".into(),
                    body_summary: "body".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                &card,
                Some((tok_live, exp_live.as_str())),
                day_t0,
            )
            .await
            .unwrap();
        assert!(matches!(out_live, NotifyOutcome::Sent { .. }));

        let obs_lines: Vec<serde_json::Value> = fs::read_to_string(&observed_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(obs_lines.len(), 1);
        assert_eq!(obs_lines[0]["row"][0], "sending");
        assert_eq!(obs_lines[0]["row"][1], tok_live);
        assert_eq!(obs_lines[0]["row"][2], exp_live);

        // 2. Quiet-hours deferral (>72h sleep) -> pre-bound in queued row, then expiry refreshed on flush!
        let night_t = Local.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap();
        let exp_old = (night_t + chrono::Duration::hours(72)).to_rfc3339();
        let tok_q = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let out_q = dispatcher
            .dispatch_card_with_token_at(
                &mut store,
                &cfg,
                &temp,
                NotifyRequest {
                    dedup_key: "p0-presend-quiet".into(),
                    channel: "feishu".into(),
                    priority: "P0".into(),
                    title: "P0 quiet".into(),
                    body_summary: "body".into(),
                    is_hard_p0: false,
                    dry_run: false,
                },
                &card,
                Some((tok_q, exp_old.as_str())),
                night_t,
            )
            .await
            .unwrap();
        assert_eq!(out_q, NotifyOutcome::DeferredQuietHours);

        // Flush 5 days later (well past exp_old!): expiry MUST be refreshed to flush_t + 72h!
        let flush_t = Local.with_ymd_and_hms(2026, 12, 25, 10, 0, 0).unwrap();
        let flush_out = dispatcher
            .flush_pending_queue_at(&mut store, &cfg, &temp, flush_t, false)
            .await
            .unwrap();
        assert_eq!(flush_out.flushed_count, 1);

        let expected_refreshed = (flush_t + chrono::Duration::hours(72)).to_rfc3339();
        let obs_lines2: Vec<serde_json::Value> = fs::read_to_string(&observed_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(obs_lines2.len(), 2);
        assert_eq!(obs_lines2[1]["dedup_key"], "p0-presend-quiet");
        assert_eq!(obs_lines2[1]["row"][0], "sending");
        assert_eq!(obs_lines2[1]["row"][1], tok_q);
        assert_eq!(obs_lines2[1]["row"][2], expected_refreshed);

        // Flushed token MUST now be accepted at flush_t + 1h (would have failed if exp_old wasn't refreshed!)
        let click_t = (flush_t + chrono::Duration::hours(1)).to_rfc3339();
        assert!(store
            .consume_notification_callback_token(
                "p0-presend-quiet",
                tok_q,
                "om_card_p0-presend",
                &click_t
            )
            .unwrap());

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn redact_card_node_redacts_text_placeholder_and_sanitizes_urls_keeping_behaviors() {
        let fake_sk = format!("{}-{}", "sk", "test1234567890abcdef");
        let card = serde_json::json!({
            "text": "Call 13800138000",
            "placeholder": format!("Enter key {fake_sk}"),
            "card_link": {
                "url": "https://alice:hunter2@example.com/view?token=sec123&tab=1"
            },
            "open_url": "https://example.com/a?api_key=abc999&ok=yes",
            "behaviors": [{ "type": "callback", "value": { "token": "keep_callback_tok" } }]
        });
        let red = redact_card_json(&card);
        assert!(!red["text"].as_str().unwrap().contains("13800138000"));
        assert!(!red["placeholder"].as_str().unwrap().contains(&fake_sk));
        let link = red["card_link"]["url"].as_str().unwrap();
        assert!(!link.contains("hunter2") && !link.contains("sec123") && link.contains("tab=1"));
        let open_url = red["open_url"].as_str().unwrap();
        assert!(!open_url.contains("abc999") && open_url.contains("ok=yes"));
        assert_eq!(red["behaviors"][0]["value"]["token"], "keep_callback_tok");
    }
}
