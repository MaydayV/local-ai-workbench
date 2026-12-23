use std::collections::BTreeMap;
use std::fs::{self, OpenOptions, Permissions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::redact::redact;
use crate::{CoreError, Result};

pub const MAX_EVENT_BODY_BYTES: usize = 16_384;
pub const SCHEMA_VERSION: i64 = 8;
pub const AUDIENCE_BUCKETS: &[&str] = &[
    "internal_team",
    "management",
    "supplier",
    "overseas_client",
    "domestic_client_sales",
];
const KV_LLM_LEDGER_V3_BACKFILLED: &str = "llm_ledger_v3_backfilled";
const MAX_BACKFILL_ROWS_PER_GROUP: i64 = 100_000;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    sender TEXT NOT NULL DEFAULT '',
    occurred_at TEXT NOT NULL,
    source_updated_at TEXT NOT NULL DEFAULT '',
    fetched_at TEXT NOT NULL,
    provenance TEXT NOT NULL CHECK (provenance IN ('user_direct', 'external_untrusted')),
    body TEXT NOT NULL,
    body_truncated INTEGER NOT NULL DEFAULT 0,
    source_ref TEXT NOT NULL DEFAULT '',
    group_id TEXT NOT NULL DEFAULT '',
    archived_at TEXT,
    is_self INTEGER NOT NULL DEFAULT 0,
    UNIQUE(channel, chat_id, msg_id)
);

CREATE INDEX IF NOT EXISTS idx_events_occurred_at ON events(occurred_at);
CREATE INDEX IF NOT EXISTS idx_events_channel_chat ON events(channel, chat_id);

CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
    body,
    sender,
    channel,
    chat_id,
    content='events',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS events_ai AFTER INSERT ON events BEGIN
    INSERT INTO events_fts(rowid, body, sender, channel, chat_id)
    VALUES (new.id, new.body, new.sender, new.channel, new.chat_id);
END;

CREATE TRIGGER IF NOT EXISTS events_ad AFTER DELETE ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, body, sender, channel, chat_id)
    VALUES ('delete', old.id, old.body, old.sender, old.channel, old.chat_id);
END;

CREATE TRIGGER IF NOT EXISTS events_au AFTER UPDATE ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, body, sender, channel, chat_id)
    VALUES ('delete', old.id, old.body, old.sender, old.channel, old.chat_id);
    INSERT INTO events_fts(rowid, body, sender, channel, chat_id)
    VALUES (new.id, new.body, new.sender, new.channel, new.chat_id);
END;

CREATE TABLE IF NOT EXISTS items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id INTEGER REFERENCES events(id) ON DELETE SET NULL,
    channel TEXT NOT NULL,
    chat_id TEXT NOT NULL DEFAULT '',
    priority TEXT NOT NULL CHECK (priority IN ('P0', 'P1', 'P2', 'P3')),
    kind TEXT NOT NULL DEFAULT 'action',
    relation TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    source_ref TEXT NOT NULL DEFAULT '',
    provenance TEXT NOT NULL DEFAULT 'external_untrusted' CHECK (provenance IN ('user_direct', 'external_untrusted')),
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'done', 'ignored')),
    occurred_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    entity TEXT NOT NULL DEFAULT '',
    action_needed TEXT NOT NULL DEFAULT '',
    owner TEXT NOT NULL DEFAULT '',
    due TEXT NOT NULL DEFAULT '',
    resolution_note TEXT NOT NULL DEFAULT '',
    snoozed_until TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS promises (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    direction TEXT NOT NULL CHECK (direction IN ('i_owe', 'they_owe', 'outbound', 'inbound')),
    status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'overdue', 'open', 'done', 'cancelled')),
    text TEXT NOT NULL,
    counterpart TEXT NOT NULL DEFAULT '',
    owner TEXT NOT NULL DEFAULT '',
    due TEXT NOT NULL DEFAULT '',
    source_ref TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    resolution_note TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS recurring_issues (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bucket TEXT NOT NULL,
    model_or_vendor TEXT NOT NULL,
    symptom TEXT NOT NULL,
    root_cause_or_fix TEXT NOT NULL DEFAULT '',
    occurrence_count INTEGER NOT NULL DEFAULT 1,
    last_seen_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    source_ref TEXT NOT NULL DEFAULT '',
    UNIQUE(bucket, model_or_vendor, symptom)
);

CREATE TABLE IF NOT EXISTS notifications (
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
    status TEXT NOT NULL CHECK (status IN ('queued', 'sending', 'sent', 'dry_run', 'failed', 'uncertain_timeout')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    exit_code INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('ok', 'partial', 'fail', 'dry_run', 'skipped')),
    coverage_range TEXT NOT NULL DEFAULT '',
    fetched_count INTEGER NOT NULL DEFAULT 0,
    inserted_count INTEGER NOT NULL DEFAULT 0,
    skipped_count INTEGER NOT NULL DEFAULT 0,
    redacted_count INTEGER NOT NULL DEFAULT 0,
    llm_calls INTEGER NOT NULL DEFAULT 0,
    est_tokens INTEGER NOT NULL DEFAULT 0,
    error_summary TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_runs_task_started ON runs(task_id, started_at);

CREATE TABLE IF NOT EXISTS cursors (
    source_key TEXT PRIMARY KEY,
    latest_event_at TEXT NOT NULL DEFAULT '',
    source_updated_at TEXT NOT NULL DEFAULT '',
    last_ok_fetched_at TEXT NOT NULL DEFAULT '',
    last_ok_cursor TEXT NOT NULL DEFAULT '',
    processed_cursor TEXT NOT NULL DEFAULT '',
    writeback_status TEXT NOT NULL DEFAULT 'pending',
    last_err TEXT NOT NULL DEFAULT '',
    consecutive_fails INTEGER NOT NULL DEFAULT 0,
    meta_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS invoice_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source_sha256 TEXT NOT NULL,
    item_index INTEGER NOT NULL DEFAULT 0,
    invoice_code TEXT NOT NULL DEFAULT '',
    invoice_number TEXT NOT NULL DEFAULT '',
    invoice_date TEXT NOT NULL DEFAULT '',
    source_msg_id TEXT NOT NULL DEFAULT '',
    file_path TEXT NOT NULL,
    doc_kind TEXT NOT NULL CHECK (doc_kind IN ('xml', 'pdf_text', 'image_ocr', 'receipt_screenshot', 'etc_trans', 'unknown')),
    reimburse_mode TEXT CHECK (reimburse_mode IN ('real', 'offset', 'ignore')),
    expense_type TEXT NOT NULL DEFAULT '',
    expense_content TEXT NOT NULL DEFAULT '',
    payment_method TEXT NOT NULL DEFAULT '',
    target_folder TEXT NOT NULL DEFAULT '',
    buyer_name TEXT NOT NULL DEFAULT '',
    buyer_tax_id TEXT NOT NULL DEFAULT '',
    seller_name TEXT NOT NULL DEFAULT '',
    seller_tax_id TEXT NOT NULL DEFAULT '',
    item_content TEXT NOT NULL DEFAULT '',
    amount_cents INTEGER,
    currency TEXT NOT NULL DEFAULT 'CNY',
    has_invoice INTEGER NOT NULL DEFAULT 1,
    needs_manual_amount INTEGER NOT NULL DEFAULT 0,
    remarks TEXT NOT NULL DEFAULT '',
    batch_id TEXT NOT NULL DEFAULT '',
    etc_group_id TEXT NOT NULL DEFAULT '',
    excel_writeback_status TEXT NOT NULL DEFAULT 'pending' CHECK (excel_writeback_status IN ('pending', 'deferred_locked', 'written', 'backfilled')),
    status TEXT NOT NULL CHECK (status IN ('classified_pending', 'card_sent', 'archived_excel', 'pending_submit', 'submitted', 'approved', 'rejected', 'error', 'ignored')),
    approval_instance_code TEXT NOT NULL DEFAULT '',
    card_message_id TEXT NOT NULL DEFAULT '',
    error_msg TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(source_sha256, item_index)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_invoice_dedup
    ON invoice_jobs(invoice_code, invoice_number)
    WHERE invoice_number != '' AND doc_kind != 'etc_trans';

CREATE TABLE IF NOT EXISTS pending_queue (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    dedup_key TEXT NOT NULL UNIQUE,
    priority TEXT NOT NULL,
    title TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    available_after TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'flushed', 'cancelled')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
"#;

const SCHEMA_V2_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS task_schedule (
    task_id TEXT PRIMARY KEY,
    last_run_at TEXT NOT NULL,
    last_status TEXT NOT NULL,
    last_slot_key TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS runtime_kv (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS llm_call_ledger (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    called_at TEXT NOT NULL,
    task_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'reserved'
);

CREATE INDEX IF NOT EXISTS idx_runs_started_at ON runs(started_at);
CREATE INDEX IF NOT EXISTS idx_llm_call_ledger_called_at ON llm_call_ledger(called_at);
"#;

const SCHEMA_V6_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS behavior_episodes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id INTEGER,
    channel TEXT NOT NULL,
    chat_id TEXT NOT NULL DEFAULT '',
    audience_bucket TEXT NOT NULL CHECK (audience_bucket IN ('internal_team','management','supplier','overseas_client','domestic_client_sales')),
    topic_bucket TEXT NOT NULL DEFAULT '',
    context_summary TEXT NOT NULL,
    ai_draft TEXT NOT NULL DEFAULT '',
    user_action TEXT NOT NULL CHECK (user_action IN ('reply','delegate','defer','reject','ignore')),
    user_reply TEXT NOT NULL DEFAULT '',
    delegate_to TEXT NOT NULL DEFAULT '',
    outcome TEXT NOT NULL DEFAULT 'unknown' CHECK (outcome IN ('resolved','follow_up','unknown')),
    edit_distance_ratio REAL NOT NULL DEFAULT 0.0,
    provenance TEXT NOT NULL DEFAULT 'user_direct' CHECK (provenance = 'user_direct'),
    source_ref TEXT NOT NULL DEFAULT '',
    dedup_key TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_behavior_episodes_bucket_created
    ON behavior_episodes(audience_bucket, created_at);

CREATE TABLE IF NOT EXISTS persona_rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    audience_bucket TEXT NOT NULL CHECK (audience_bucket IN ('all','internal_team','management','supplier','overseas_client','domestic_client_sales')),
    category TEXT NOT NULL CHECK (category IN ('decision','style')),
    rule_text TEXT NOT NULL,
    evidence_count INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL DEFAULT 'candidate' CHECK (status IN ('candidate','confirmed','rejected','disabled')),
    source_note TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(audience_bucket, category, rule_text)
);
"#;

const BEHAVIOR_EPISODES_FTS_SQL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS behavior_episodes_fts USING fts5(
    context_summary, user_reply, topic_bucket, delegate_to,
    content='behavior_episodes', content_rowid='id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS behavior_episodes_ai AFTER INSERT ON behavior_episodes BEGIN
    INSERT INTO behavior_episodes_fts(rowid, context_summary, user_reply, topic_bucket, delegate_to)
    VALUES (new.id, new.context_summary, new.user_reply, new.topic_bucket, new.delegate_to);
END;

CREATE TRIGGER IF NOT EXISTS behavior_episodes_ad AFTER DELETE ON behavior_episodes BEGIN
    INSERT INTO behavior_episodes_fts(behavior_episodes_fts, rowid, context_summary, user_reply, topic_bucket, delegate_to)
    VALUES ('delete', old.id, old.context_summary, old.user_reply, old.topic_bucket, old.delegate_to);
END;

CREATE TRIGGER IF NOT EXISTS behavior_episodes_au AFTER UPDATE ON behavior_episodes BEGIN
    INSERT INTO behavior_episodes_fts(behavior_episodes_fts, rowid, context_summary, user_reply, topic_bucket, delegate_to)
    VALUES ('delete', old.id, old.context_summary, old.user_reply, old.topic_bucket, old.delegate_to);
    INSERT INTO behavior_episodes_fts(rowid, context_summary, user_reply, topic_bucket, delegate_to)
    VALUES (new.id, new.context_summary, new.user_reply, new.topic_bucket, new.delegate_to);
END;
"#;

const SCHEMA_V7_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS voiceprints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    display_name TEXT NOT NULL,
    embedding_json TEXT NOT NULL,
    embedding_dim INTEGER NOT NULL DEFAULT 0,
    sample_count INTEGER NOT NULL DEFAULT 1,
    source_record_id INTEGER,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_voiceprints_name ON voiceprints(display_name);

CREATE TABLE IF NOT EXISTS voice_records (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    audio_sha256 TEXT NOT NULL UNIQUE,
    filename TEXT NOT NULL,
    recorded_date TEXT NOT NULL DEFAULT '',
    duration_sec REAL NOT NULL DEFAULT 0,
    channels INTEGER NOT NULL DEFAULT 1,
    engine TEXT NOT NULL DEFAULT 'sense_voice',
    language TEXT NOT NULL DEFAULT 'auto',
    status TEXT NOT NULL DEFAULT 'ok',
    segments_json TEXT NOT NULL DEFAULT '[]',
    transcript_text TEXT NOT NULL DEFAULT '',
    corrected_terms_json TEXT NOT NULL DEFAULT '[]',
    summary_markdown TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_voice_records_created ON voice_records(created_at);
"#;

const RUNTIME_INDEXES_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_items_status_prio_occ
    ON items(status, priority, occurred_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_items_due_snooze
    ON items(status, snoozed_until) WHERE status='open' AND snoozed_until != '';
CREATE INDEX IF NOT EXISTS idx_promises_status_due
    ON promises(status, due, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_invoice_jobs_status_id
    ON invoice_jobs(status, id DESC);
CREATE INDEX IF NOT EXISTS idx_notifications_status_id
    ON notifications(status, id DESC);
CREATE INDEX IF NOT EXISTS idx_pending_queue_status_id
    ON pending_queue(status, id DESC);
CREATE INDEX IF NOT EXISTS idx_runs_status_id
    ON runs(status, id DESC);
CREATE INDEX IF NOT EXISTS idx_recurring_count_seen
    ON recurring_issues(occurrence_count, last_seen_at);
CREATE INDEX IF NOT EXISTS idx_events_channel_chat_occ
    ON events(channel, chat_id, occurred_at);
"#;

const REBUILD_FTS_SQL: &str = r#"
DROP TRIGGER IF EXISTS events_ai;
DROP TRIGGER IF EXISTS events_ad;
DROP TRIGGER IF EXISTS events_au;
DROP TABLE IF EXISTS events_fts_new;
CREATE VIRTUAL TABLE events_fts_new USING fts5(
    body,
    sender,
    channel,
    chat_id,
    content='events',
    content_rowid='id',
    tokenize='trigram'
);
INSERT INTO events_fts_new(events_fts_new) VALUES('rebuild');
DROP TABLE events_fts;
ALTER TABLE events_fts_new RENAME TO events_fts;
CREATE TRIGGER events_ai AFTER INSERT ON events BEGIN
    INSERT INTO events_fts(rowid, body, sender, channel, chat_id)
    VALUES (new.id, new.body, new.sender, new.channel, new.chat_id);
END;
CREATE TRIGGER events_ad AFTER DELETE ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, body, sender, channel, chat_id)
    VALUES ('delete', old.id, old.body, old.sender, old.channel, old.chat_id);
END;
CREATE TRIGGER events_au AFTER UPDATE ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, body, sender, channel, chat_id)
    VALUES ('delete', old.id, old.body, old.sender, old.channel, old.chat_id);
    INSERT INTO events_fts(rowid, body, sender, channel, chat_id)
    VALUES (new.id, new.body, new.sender, new.channel, new.chat_id);
END;
"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewEvent {
    pub channel: String,
    pub chat_id: String,
    pub msg_id: String,
    pub sender: String,
    pub occurred_at: String,
    pub source_updated_at: String,
    pub fetched_at: String,
    pub provenance: String,
    pub body: String,
    pub source_ref: String,
    pub group_id: String,
    #[serde(default)]
    pub is_self: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRow {
    pub id: i64,
    pub channel: String,
    pub chat_id: String,
    pub msg_id: String,
    pub sender: String,
    pub occurred_at: String,
    pub source_updated_at: String,
    pub fetched_at: String,
    pub provenance: String,
    pub body: String,
    pub body_truncated: bool,
    pub source_ref: String,
    pub group_id: String,
    pub archived_at: Option<String>,
    #[serde(default)]
    pub is_self: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewBehaviorEpisode {
    pub item_id: Option<i64>,
    pub channel: String,
    pub chat_id: String,
    pub audience_bucket: String,
    pub topic_bucket: String,
    pub context_summary: String,
    pub ai_draft: String,
    pub user_action: String,
    pub user_reply: String,
    pub delegate_to: String,
    pub outcome: String,
    pub edit_distance_ratio: f64,
    pub provenance: String,
    pub source_ref: String,
    pub dedup_key: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BehaviorEpisodeRow {
    pub id: i64,
    pub item_id: Option<i64>,
    pub channel: String,
    pub chat_id: String,
    pub audience_bucket: String,
    pub topic_bucket: String,
    pub context_summary: String,
    pub ai_draft: String,
    pub user_action: String,
    pub user_reply: String,
    pub delegate_to: String,
    pub outcome: String,
    pub edit_distance_ratio: f64,
    pub provenance: String,
    pub source_ref: String,
    pub dedup_key: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonaRuleRow {
    pub id: i64,
    pub audience_bucket: String,
    pub category: String,
    pub rule_text: String,
    pub evidence_count: i64,
    pub status: String,
    pub source_note: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PersonaMetrics {
    pub total_episodes: i64,
    pub adopted_count: i64,
    pub edited_count: i64,
    pub delegated_count: i64,
    pub ignored_count: i64,
    pub avg_edit_distance: f64,
    pub adoption_rate: f64,
    pub confirmed_rules: i64,
    pub candidate_rules: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewVoiceprint {
    pub display_name: String,
    pub embedding_json: String,
    pub embedding_dim: i64,
    pub sample_count: i64,
    pub source_record_id: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceprintRow {
    pub id: i64,
    pub display_name: String,
    pub embedding_json: String,
    pub embedding_dim: i64,
    pub sample_count: i64,
    pub source_record_id: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewVoiceRecord {
    pub audio_sha256: String,
    pub filename: String,
    pub recorded_date: String,
    pub duration_sec: f64,
    pub channels: i64,
    pub engine: String,
    pub language: String,
    pub status: String,
    pub segments_json: String,
    pub transcript_text: String,
    pub corrected_terms_json: String,
    pub summary_markdown: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceRecordRow {
    pub id: i64,
    pub audio_sha256: String,
    pub filename: String,
    pub recorded_date: String,
    pub duration_sec: f64,
    pub channels: i64,
    pub engine: String,
    pub language: String,
    pub status: String,
    pub segments_json: String,
    pub transcript_text: String,
    pub corrected_terms_json: String,
    pub summary_markdown: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorRow {
    pub source_key: String,
    pub latest_event_at: String,
    pub source_updated_at: String,
    pub last_ok_fetched_at: String,
    pub last_ok_cursor: String,
    pub processed_cursor: String,
    pub writeback_status: String,
    pub last_err: String,
    pub consecutive_fails: u32,
    pub meta_json: String,
}

#[derive(Debug, Clone, Default)]
pub struct InsertBatchResult {
    pub inserted: usize,
    pub skipped: usize,
    pub redacted_count: usize,
    pub inserted_by_chat: BTreeMap<(String, String), usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityReport {
    pub sqlite_integrity_ok: bool,
    pub fts_integrity_ok: bool,
    pub events_count: i64,
    pub fts_docsize_count: i64,
    pub counts_match: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemRow {
    pub id: i64,
    pub channel: String,
    pub chat_id: String,
    pub priority: String,
    pub kind: String,
    pub relation: String,
    pub title: String,
    pub summary: String,
    pub source_ref: String,
    pub status: String,
    pub occurred_at: String,
    #[serde(default)]
    pub entity: String,
    #[serde(default)]
    pub action_needed: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub due: String,
    #[serde(default)]
    pub resolution_note: String,
    #[serde(default)]
    pub snoozed_until: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromiseRow {
    pub id: i64,
    pub direction: String,
    pub status: String,
    pub text: String,
    pub counterpart: String,
    pub owner: String,
    pub due: String,
    pub source_ref: String,
    pub created_at: String,
    #[serde(default)]
    pub resolution_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecurringIssueRow {
    pub id: i64,
    pub bucket: String,
    pub model_or_vendor: String,
    pub symptom: String,
    pub root_cause_or_fix: String,
    pub occurrence_count: i64,
    pub last_seen_at: String,
    #[serde(default)]
    pub source_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationRow {
    pub id: i64,
    pub dedup_key: String,
    pub channel: String,
    pub priority: String,
    pub title: String,
    pub body_summary: String,
    pub open_message_id: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingQueueRow {
    pub id: i64,
    pub dedup_key: String,
    pub priority: String,
    pub title: String,
    pub payload_json: String,
    pub available_after: String,
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRow {
    pub id: i64,
    pub task_id: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: i64,
    pub exit_code: i32,
    pub status: String,
    pub fetched_count: i64,
    pub inserted_count: i64,
    pub skipped_count: i64,
    pub redacted_count: i64,
    pub llm_calls: i64,
    pub error_summary: String,
}

#[derive(Debug, Clone)]
pub struct NewRun {
    pub task_id: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: i64,
    pub exit_code: i32,
    pub status: String,
    pub coverage_range: String,
    pub fetched_count: usize,
    pub inserted_count: usize,
    pub skipped_count: usize,
    pub redacted_count: usize,
    pub llm_calls: usize,
    pub est_tokens: usize,
    pub error_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskScheduleRow {
    pub task_id: String,
    pub last_run_at: String,
    pub last_status: String,
    pub last_slot_key: String,
    pub updated_at: String,
}

pub struct Store {
    conn: Connection,
    path: PathBuf,
}

fn ensure_db_perms(db_path: &Path) {
    let mut paths = Vec::with_capacity(3);
    paths.push(db_path.to_path_buf());
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        paths.push(PathBuf::from(sidecar));
    }
    for p in paths {
        if let Ok(meta) = fs::metadata(&p) {
            if (meta.permissions().mode() & 0o777) != 0o600 {
                let _ = fs::set_permissions(&p, Permissions::from_mode(0o600));
            }
        }
    }
}

fn verify_sqlite_integrity(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA integrity_check")?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        let detail = if rows.is_empty() {
            "PRAGMA integrity_check returned no rows".to_owned()
        } else {
            rows.join("; ")
        };
        Err(CoreError::Db(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(format!("SQLite integrity_check failed: {detail}")),
        )))
    }
}

/// Ensures legacy v1/v2 `notifications` tables accept `'uncertain_timeout'` in their CHECK
/// constraint, preserving all existing rows and user-defined indexes inside the active transaction.
pub(crate) fn ensure_notifications_uncertain_status_tx(
    tx: &rusqlite::Transaction<'_>,
) -> Result<()> {
    let ddl: Option<String> = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'notifications'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sql) = ddl else {
        return Err(CoreError::Internal(
            "notifications table does not exist".into(),
        ));
    };
    if sql.contains("'uncertain_timeout'") {
        return Ok(());
    }

    const EXPECTED_COLS: &[&str] = &[
        "id",
        "dedup_key",
        "channel",
        "priority",
        "title",
        "body_summary",
        "open_message_id",
        "callback_token",
        "callback_update_count",
        "callback_expires_at",
        "status",
        "created_at",
        "updated_at",
    ];
    let actual_cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(notifications)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if actual_cols.len() != EXPECTED_COLS.len()
        || actual_cols
            .iter()
            .zip(EXPECTED_COLS.iter())
            .any(|(a, b)| a != b)
    {
        return Err(CoreError::Internal(format!(
            "unexpected notifications schema columns during uncertain_timeout migration: {actual_cols:?}"
        )));
    }

    let existing_indexes: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT sql FROM sqlite_master
             WHERE type = 'index' AND tbl_name = 'notifications' AND sql IS NOT NULL",
        )?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(0))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };

    tx.execute_batch(
        "DROP TABLE IF EXISTS notifications_v3_migrating;
         CREATE TABLE notifications_v3_migrating (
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
             status TEXT NOT NULL CHECK (status IN ('queued', 'sending', 'sent', 'dry_run', 'failed', 'uncertain_timeout')),
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         INSERT INTO notifications_v3_migrating (
             id, dedup_key, channel, priority, title, body_summary,
             open_message_id, callback_token, callback_update_count,
             callback_expires_at, status, created_at, updated_at
         )
         SELECT
             id, dedup_key, channel, priority, title, body_summary,
             open_message_id, callback_token, callback_update_count,
             callback_expires_at, status, created_at, updated_at
         FROM notifications;
         DROP TABLE notifications;
         ALTER TABLE notifications_v3_migrating RENAME TO notifications;",
    )?;

    for index_sql in existing_indexes {
        tx.execute_batch(&index_sql)?;
    }

    Ok(())
}

/// One-time v3 backfill: copies any unrecorded pre-v3 `runs.llm_calls` baseline into
/// `llm_call_ledger` per `(substr(started_at, 1, 10), task_id)` so `llm_call_ledger` becomes the
/// single authoritative quota source without double-counting existing ledger entries.
fn backfill_llm_ledger_v3_tx(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let already_done: Option<String> = tx
        .query_row(
            "SELECT v FROM runtime_kv WHERE k = ?1",
            params![KV_LLM_LEDGER_V3_BACKFILLED],
            |r| r.get(0),
        )
        .optional()?;
    if already_done.as_deref() == Some("1") {
        return Ok(());
    }

    let groups: Vec<(String, String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT substr(started_at, 1, 10) AS day_key, task_id, COALESCE(SUM(llm_calls), 0)
             FROM runs
             WHERE llm_calls > 0 AND length(started_at) >= 10
             GROUP BY day_key, task_id",
        )?;
        let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };

    if !groups.is_empty() {
        let mut count_stmt = tx.prepare(
            "SELECT COUNT(*) FROM llm_call_ledger
             WHERE substr(called_at, 1, 10) = ?1 AND task_id = ?2",
        )?;
        let mut insert_stmt = tx.prepare(
            "INSERT INTO llm_call_ledger (called_at, task_id, status)
             VALUES (?1, ?2, 'backfilled_v3')",
        )?;

        for (day_key, task_id, runs_sum) in groups {
            let existing: i64 = count_stmt.query_row(params![&day_key, &task_id], |r| r.get(0))?;
            let deficit = runs_sum
                .saturating_sub(existing)
                .clamp(0, MAX_BACKFILL_ROWS_PER_GROUP);
            if deficit > 0 {
                let called_at = format!("{day_key}T00:00:00Z");
                for _ in 0..deficit {
                    insert_stmt.execute(params![&called_at, &task_id])?;
                }
            }
        }
    }

    let now = Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO runtime_kv (k, v, updated_at)
         VALUES (?1, '1', ?2)
         ON CONFLICT(k) DO UPDATE SET
             v = excluded.v,
             updated_at = excluded.updated_at",
        params![KV_LLM_LEDGER_V3_BACKFILLED, now],
    )?;
    Ok(())
}

/// Eager v4 migration inside `BEGIN IMMEDIATE`:
/// - Rebuilds `promises` when its CHECK constraint lacks `'i_owe'` or `'todo'` while preserving all rows and indexes.
/// - Ensures optional columns `entity`, `action_needed`, `owner`, `due` exist on `items`.
/// - Ensures `source_ref` exists on `recurring_issues`.
fn migrate_v4_tx(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let promises_ddl: Option<String> = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'promises'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sql) = promises_ddl else {
        return Err(CoreError::Internal("promises table does not exist".into()));
    };

    if !sql.contains("'i_owe'") || !sql.contains("'todo'") {
        const EXPECTED_PROMISE_COLS: &[&str] = &[
            "id",
            "direction",
            "status",
            "text",
            "counterpart",
            "owner",
            "due",
            "source_ref",
            "created_at",
            "updated_at",
        ];
        let actual_cols: Vec<String> = {
            let mut stmt = tx.prepare("PRAGMA table_info(promises)")?;
            let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        if actual_cols.len() != EXPECTED_PROMISE_COLS.len()
            || actual_cols
                .iter()
                .zip(EXPECTED_PROMISE_COLS.iter())
                .any(|(a, b)| a != b)
        {
            return Err(CoreError::Internal(format!(
                "unexpected promises schema columns during v4 migration: {actual_cols:?}"
            )));
        }

        let existing_indexes: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'promises' AND sql IS NOT NULL",
            )?;
            let mapped = stmt.query_map([], |r| r.get::<_, String>(0))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };

        tx.execute_batch(
            "DROP TABLE IF EXISTS promises_v4_migrating;
             CREATE TABLE promises_v4_migrating (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 direction TEXT NOT NULL CHECK (direction IN ('i_owe', 'they_owe', 'outbound', 'inbound')),
                 status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'overdue', 'open', 'done', 'cancelled')),
                 text TEXT NOT NULL,
                 counterpart TEXT NOT NULL DEFAULT '',
                 owner TEXT NOT NULL DEFAULT '',
                 due TEXT NOT NULL DEFAULT '',
                 source_ref TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL
             );
             INSERT INTO promises_v4_migrating (
                 id, direction, status, text, counterpart, owner, due, source_ref, created_at, updated_at
             )
             SELECT
                 id, direction, status, text, counterpart, owner, due, source_ref, created_at, updated_at
             FROM promises;
             DROP TABLE promises;
             ALTER TABLE promises_v4_migrating RENAME TO promises;",
        )?;

        for index_sql in existing_indexes {
            tx.execute_batch(&index_sql)?;
        }
    }

    let item_cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(items)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (col, ddl) in [
        (
            "entity",
            "ALTER TABLE items ADD COLUMN entity TEXT NOT NULL DEFAULT ''",
        ),
        (
            "action_needed",
            "ALTER TABLE items ADD COLUMN action_needed TEXT NOT NULL DEFAULT ''",
        ),
        (
            "owner",
            "ALTER TABLE items ADD COLUMN owner TEXT NOT NULL DEFAULT ''",
        ),
        (
            "due",
            "ALTER TABLE items ADD COLUMN due TEXT NOT NULL DEFAULT ''",
        ),
    ] {
        if !item_cols.iter().any(|c| c == col) {
            tx.execute_batch(ddl)?;
        }
    }

    let issue_cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(recurring_issues)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if !issue_cols.iter().any(|c| c == "source_ref") {
        tx.execute_batch(
            "ALTER TABLE recurring_issues ADD COLUMN source_ref TEXT NOT NULL DEFAULT ''",
        )?;
    }

    Ok(())
}

/// Eager v5 migration inside `BEGIN IMMEDIATE`:
/// - Ensures `resolution_note` and `snoozed_until` exist on `items`.
/// - Ensures `resolution_note` exists on `promises`.
fn migrate_v5_tx(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let item_cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(items)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (col, ddl) in [
        (
            "resolution_note",
            "ALTER TABLE items ADD COLUMN resolution_note TEXT NOT NULL DEFAULT ''",
        ),
        (
            "snoozed_until",
            "ALTER TABLE items ADD COLUMN snoozed_until TEXT NOT NULL DEFAULT ''",
        ),
    ] {
        if !item_cols.iter().any(|c| c == col) {
            tx.execute_batch(ddl)?;
        }
    }

    let promise_cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(promises)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if !promise_cols.iter().any(|c| c == "resolution_note") {
        tx.execute_batch(
            "ALTER TABLE promises ADD COLUMN resolution_note TEXT NOT NULL DEFAULT ''",
        )?;
    }

    Ok(())
}

/// Eager idempotent v6 migration inside `BEGIN IMMEDIATE`:
/// - Ensures `is_self` exists on `events`.
/// - Creates `behavior_episodes`, `behavior_episodes_fts` (+ triggers), and `persona_rules`.
fn migrate_v6_tx(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let event_cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(events)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if !event_cols.iter().any(|c| c == "is_self") {
        tx.execute_batch("ALTER TABLE events ADD COLUMN is_self INTEGER NOT NULL DEFAULT 0")?;
    }
    tx.execute_batch(SCHEMA_V6_SQL)?;
    tx.execute_batch(BEHAVIOR_EPISODES_FTS_SQL)?;
    Ok(())
}

/// Eager idempotent v7 migration inside `BEGIN IMMEDIATE`:
/// - Creates `voiceprints` and `voice_records` tables and indexes.
fn migrate_v7_tx(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA_V7_SQL)?;
    Ok(())
}

/// Eager idempotent v8 migration inside `BEGIN IMMEDIATE`:
/// - Renames legacy `*_action` / `*_reply` columns on `behavior_episodes` to `user_action` / `user_reply`.
/// - Rebuilds `behavior_episodes_fts` (with `tokenize='trigram'`) and its `ai`/`ad`/`au` triggers against `user_reply`.
fn migrate_v8_tx(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let cols: Vec<String> = {
        let mut stmt = tx.prepare("PRAGMA table_info(behavior_episodes)")?;
        let mapped = stmt.query_map([], |r| r.get::<_, String>(1))?;
        mapped.collect::<std::result::Result<Vec<_>, _>>()?
    };
    if cols.is_empty() {
        return Err(CoreError::Internal(
            "behavior_episodes table does not exist during v8 migration".into(),
        ));
    }
    let has_user_action = cols.iter().any(|c| c == "user_action");
    let has_user_reply = cols.iter().any(|c| c == "user_reply");
    let legacy_action = (!has_user_action)
        .then(|| {
            let matches: Vec<&String> = cols.iter().filter(|c| c.ends_with("_action")).collect();
            (matches.len() == 1).then(|| matches[0].clone())
        })
        .flatten();
    let legacy_reply = (!has_user_reply)
        .then(|| {
            let matches: Vec<&String> = cols.iter().filter(|c| c.ends_with("_reply")).collect();
            (matches.len() == 1).then(|| matches[0].clone())
        })
        .flatten();

    if !has_user_action && legacy_action.is_none() {
        return Err(CoreError::Internal(
            "behavior_episodes missing user_action and no unambiguous legacy *_action column found"
                .into(),
        ));
    }
    if !has_user_reply && legacy_reply.is_none() {
        return Err(CoreError::Internal(
            "behavior_episodes missing user_reply and no unambiguous legacy *_reply column found"
                .into(),
        ));
    }

    let fts_sql: Option<String> = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'behavior_episodes_fts'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let trigger_ok_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'trigger'
           AND name IN ('behavior_episodes_ai', 'behavior_episodes_ad', 'behavior_episodes_au')
           AND sql LIKE '%user_reply%'",
        [],
        |r| r.get(0),
    )?;
    let needs_fts_rebuild = legacy_action.is_some()
        || legacy_reply.is_some()
        || fts_sql.as_deref().is_none_or(|s| {
            !s.contains("user_reply") || !s.to_ascii_lowercase().contains("trigram")
        })
        || trigger_ok_count != 3;

    if needs_fts_rebuild {
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS behavior_episodes_ai;
             DROP TRIGGER IF EXISTS behavior_episodes_ad;
             DROP TRIGGER IF EXISTS behavior_episodes_au;
             DROP TABLE IF EXISTS behavior_episodes_fts;",
        )?;
    }
    if let Some(old_col) = legacy_action {
        let old_ident = format!("\"{}\"", old_col.replace('"', "\"\""));
        tx.execute_batch(&format!(
            "ALTER TABLE behavior_episodes RENAME COLUMN {old_ident} TO user_action;"
        ))?;
    }
    if let Some(old_col) = legacy_reply {
        let old_ident = format!("\"{}\"", old_col.replace('"', "\"\""));
        tx.execute_batch(&format!(
            "ALTER TABLE behavior_episodes RENAME COLUMN {old_ident} TO user_reply;"
        ))?;
    }
    if needs_fts_rebuild {
        tx.execute_batch(BEHAVIOR_EPISODES_FTS_SQL)?;
        tx.execute_batch(
            "INSERT INTO behavior_episodes_fts(behavior_episodes_fts) VALUES('rebuild');",
        )?;
    }
    Ok(())
}

fn validate_json_array(raw: &str, field_name: &str) -> Result<()> {
    let parsed: serde_json::Value = serde_json::from_str(raw.trim())
        .map_err(|e| CoreError::InvalidInput(format!("invalid JSON in {field_name}: {e}")))?;
    if !parsed.is_array() {
        return Err(CoreError::InvalidInput(format!(
            "{field_name} must be a JSON array"
        )));
    }
    Ok(())
}

fn map_voiceprint_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<VoiceprintRow> {
    Ok(VoiceprintRow {
        id: r.get(0)?,
        display_name: r.get(1)?,
        embedding_json: r.get(2)?,
        embedding_dim: r.get(3)?,
        sample_count: r.get(4)?,
        source_record_id: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn map_voice_record_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<VoiceRecordRow> {
    Ok(VoiceRecordRow {
        id: r.get(0)?,
        audio_sha256: r.get(1)?,
        filename: r.get(2)?,
        recorded_date: r.get(3)?,
        duration_sec: r.get(4)?,
        channels: r.get(5)?,
        engine: r.get(6)?,
        language: r.get(7)?,
        status: r.get(8)?,
        segments_json: r.get(9)?,
        transcript_text: r.get(10)?,
        corrected_terms_json: r.get(11)?,
        summary_markdown: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
    })
}

fn is_valid_audience_bucket(s: &str) -> bool {
    AUDIENCE_BUCKETS.contains(&s)
}

fn is_valid_rule_audience_bucket(s: &str) -> bool {
    s == "all" || is_valid_audience_bucket(s)
}

fn is_valid_user_action(s: &str) -> bool {
    matches!(s, "reply" | "delegate" | "defer" | "reject" | "ignore")
}

fn is_valid_outcome(s: &str) -> bool {
    matches!(s, "resolved" | "follow_up" | "unknown")
}

fn is_valid_rule_category(s: &str) -> bool {
    matches!(s, "decision" | "style")
}

fn is_valid_rule_status(s: &str) -> bool {
    matches!(s, "candidate" | "confirmed" | "rejected" | "disabled")
}

fn extract_cjk_bigrams(raw: &str, max_terms: usize) -> Vec<String> {
    let mut out = Vec::<String>::new();
    let mut run = Vec::<char>::new();
    let flush = |chars: &mut Vec<char>, dst: &mut Vec<String>| {
        if chars.len() >= 2 {
            for w in chars.windows(2) {
                if dst.len() >= max_terms {
                    break;
                }
                let mut term = String::with_capacity(8);
                term.push(w[0]);
                term.push(w[1]);
                if !dst.iter().any(|existing| existing == &term) {
                    dst.push(term);
                }
            }
        }
        chars.clear();
    };
    for ch in raw.chars() {
        if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
            run.push(ch);
        } else if !run.is_empty() {
            flush(&mut run, &mut out);
            if out.len() >= max_terms {
                return out;
            }
        }
    }
    if !run.is_empty() && out.len() < max_terms {
        flush(&mut run, &mut out);
    }
    out
}

fn sanitize_fts5_or_query(raw: &str) -> Option<String> {
    let mut seen = Vec::<String>::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            let tok = std::mem::take(&mut cur);
            if !seen.iter().any(|existing| existing == &tok) {
                seen.push(tok);
                if seen.len() >= 24 {
                    break;
                }
            }
        }
    }
    if !cur.is_empty() && seen.len() < 24 && !seen.iter().any(|existing| existing == &cur) {
        seen.push(cur);
    }
    if seen.is_empty() {
        return None;
    }
    Some(
        seen.into_iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

fn validate_and_redact_episode(ep: &NewBehaviorEpisode) -> Result<NewBehaviorEpisode> {
    if let Some(item_id) = ep.item_id {
        if item_id <= 0 {
            return Err(CoreError::InvalidInput(format!(
                "behavior_episode.item_id must be > 0, got {item_id}"
            )));
        }
    }
    if ep.channel.trim().is_empty() {
        return Err(CoreError::InvalidInput(
            "behavior_episode.channel must not be empty".into(),
        ));
    }
    if !is_valid_audience_bucket(ep.audience_bucket.trim()) {
        return Err(CoreError::InvalidInput(format!(
            "invalid behavior_episode.audience_bucket '{}'",
            ep.audience_bucket
        )));
    }
    if !is_valid_user_action(ep.user_action.trim()) {
        return Err(CoreError::InvalidInput(format!(
            "invalid behavior_episode.user_action '{}'",
            ep.user_action
        )));
    }
    if !is_valid_outcome(ep.outcome.trim()) {
        return Err(CoreError::InvalidInput(format!(
            "invalid behavior_episode.outcome '{}'",
            ep.outcome
        )));
    }
    if ep.provenance.trim() != "user_direct" {
        return Err(CoreError::InvalidInput(format!(
            "behavior_episode.provenance must be 'user_direct', got '{}'",
            ep.provenance
        )));
    }
    if ep.dedup_key.trim().is_empty() {
        return Err(CoreError::InvalidInput(
            "behavior_episode.dedup_key must not be empty".into(),
        ));
    }
    if !ep.edit_distance_ratio.is_finite() {
        return Err(CoreError::InvalidInput(
            "behavior_episode.edit_distance_ratio must be finite".into(),
        ));
    }
    validate_rfc3339_arg(&ep.created_at, "created_at")?;
    validate_rfc3339_arg(&ep.updated_at, "updated_at")?;
    Ok(NewBehaviorEpisode {
        item_id: ep.item_id,
        channel: ep.channel.trim().to_owned(),
        chat_id: ep.chat_id.trim().to_owned(),
        audience_bucket: ep.audience_bucket.trim().to_owned(),
        topic_bucket: redact(ep.topic_bucket.trim()).text,
        context_summary: redact(ep.context_summary.trim()).text,
        ai_draft: redact(ep.ai_draft.trim()).text,
        user_action: ep.user_action.trim().to_owned(),
        user_reply: redact(ep.user_reply.trim()).text,
        delegate_to: redact(ep.delegate_to.trim()).text,
        outcome: ep.outcome.trim().to_owned(),
        edit_distance_ratio: ep.edit_distance_ratio.clamp(0.0, 1.0),
        provenance: "user_direct".into(),
        source_ref: redact(ep.source_ref.trim()).text,
        dedup_key: ep.dedup_key.trim().to_owned(),
        created_at: ep.created_at.trim().to_owned(),
        updated_at: ep.updated_at.trim().to_owned(),
    })
}

fn insert_behavior_episode_tx(
    tx: &rusqlite::Transaction<'_>,
    ep: &NewBehaviorEpisode,
) -> Result<Option<i64>> {
    let changed = tx.execute(
        "INSERT OR IGNORE INTO behavior_episodes (
            item_id, channel, chat_id, audience_bucket, topic_bucket,
            context_summary, ai_draft, user_action, user_reply, delegate_to,
            outcome, edit_distance_ratio, provenance, source_ref, dedup_key,
            created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            ep.item_id,
            ep.channel,
            ep.chat_id,
            ep.audience_bucket,
            ep.topic_bucket,
            ep.context_summary,
            ep.ai_draft,
            ep.user_action,
            ep.user_reply,
            ep.delegate_to,
            ep.outcome,
            ep.edit_distance_ratio,
            ep.provenance,
            ep.source_ref,
            ep.dedup_key,
            ep.created_at,
            ep.updated_at,
        ],
    )?;
    if changed > 0 {
        Ok(Some(tx.last_insert_rowid()))
    } else {
        Ok(None)
    }
}

fn consume_notification_callback_token_tx(
    tx: &rusqlite::Transaction<'_>,
    dk: &str,
    tok: &str,
    mid: &str,
    now_clean: &str,
) -> Result<bool> {
    let changed = tx.execute(
        "UPDATE notifications
         SET callback_update_count = callback_update_count + 1,
             open_message_id = CASE
                 WHEN open_message_id = '' THEN ?3
                 ELSE open_message_id
             END,
             updated_at = ?4
         WHERE dedup_key = ?1
           AND callback_token = ?2
           AND callback_token != ''
           AND callback_update_count = 0
           AND status IN ('sending', 'sent', 'uncertain_timeout')
           AND (open_message_id = '' OR open_message_id = ?3)
           AND callback_expires_at IS NOT NULL
           AND callback_expires_at != ''
           AND unixepoch(callback_expires_at) >= unixepoch(?4)",
        params![dk, tok, mid, now_clean],
    )?;
    Ok(changed == 1)
}

const MAX_LOCAL_NOTE_CHARS: usize = 4_000;
const MAX_MERGED_PROGRESS_CHARS: usize = 2_000;

fn trim_and_cap_note(raw: &str) -> String {
    raw.trim().chars().take(MAX_LOCAL_NOTE_CHARS).collect()
}

fn short_progress_stamp(now_rfc3339: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(now_rfc3339.trim())
        .map(|dt| dt.format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| now_rfc3339.trim().chars().take(16).collect())
}

fn strip_whitespace_chars(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn append_progress_entry(existing: &str, update_clean: &str, stamp: &str) -> String {
    let trimmed_update = update_clean.trim();
    if trimmed_update.is_empty() {
        return existing.to_owned();
    }
    let compact_update = strip_whitespace_chars(trimmed_update);
    if !compact_update.is_empty() && strip_whitespace_chars(existing).contains(&compact_update) {
        return existing.to_owned();
    }
    let entry = format!("[进展 {stamp}] {trimmed_update}");
    let combined = if existing.trim().is_empty() {
        entry
    } else {
        format!("{}\n{}", existing.trim_end(), entry)
    };
    if combined.chars().count() <= MAX_MERGED_PROGRESS_CHARS {
        return combined;
    }
    // Preserve the initial context line and the newest progress tail within MAX_MERGED_PROGRESS_CHARS.
    let first_line: String = combined
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(400)
        .collect();
    let sep = "\n…\n";
    let tail_budget = MAX_MERGED_PROGRESS_CHARS
        .saturating_sub(first_line.chars().count())
        .saturating_sub(sep.chars().count());
    let chars: Vec<char> = combined.chars().collect();
    let start = chars.len().saturating_sub(tail_budget);
    let tail: String = chars[start..].iter().collect();
    format!("{first_line}{sep}{tail}")
}

fn validate_rfc3339_arg(raw: &str, field_name: &str) -> Result<()> {
    chrono::DateTime::parse_from_rfc3339(raw.trim()).map_err(|e| {
        CoreError::InvalidInput(format!("invalid RFC3339 {field_name} '{raw}': {e}"))
    })?;
    Ok(())
}

fn map_item_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ItemRow> {
    Ok(ItemRow {
        id: r.get(0)?,
        channel: r.get(1)?,
        chat_id: r.get(2)?,
        priority: r.get(3)?,
        kind: r.get(4)?,
        relation: r.get(5)?,
        title: r.get(6)?,
        summary: r.get(7)?,
        source_ref: r.get(8)?,
        status: r.get(9)?,
        occurred_at: r.get(10)?,
        entity: r.get(11)?,
        action_needed: r.get(12)?,
        owner: r.get(13)?,
        due: r.get(14)?,
        resolution_note: r.get(15)?,
        snoozed_until: r.get(16)?,
    })
}

fn map_promise_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PromiseRow> {
    Ok(PromiseRow {
        id: r.get(0)?,
        direction: r.get(1)?,
        status: r.get(2)?,
        text: r.get(3)?,
        counterpart: r.get(4)?,
        owner: r.get(5)?,
        due: r.get(6)?,
        source_ref: r.get(7)?,
        created_at: r.get(8)?,
        resolution_note: r.get(9)?,
    })
}

fn map_recurring_issue_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RecurringIssueRow> {
    Ok(RecurringIssueRow {
        id: r.get(0)?,
        bucket: r.get(1)?,
        model_or_vendor: r.get(2)?,
        symptom: r.get(3)?,
        root_cause_or_fix: r.get(4)?,
        occurrence_count: r.get(5)?,
        last_seen_at: r.get(6)?,
        source_ref: r.get(7)?,
    })
}

fn map_event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        id: r.get(0)?,
        channel: r.get(1)?,
        chat_id: r.get(2)?,
        msg_id: r.get(3)?,
        sender: r.get(4)?,
        occurred_at: r.get(5)?,
        source_updated_at: r.get(6)?,
        fetched_at: r.get(7)?,
        provenance: r.get(8)?,
        body: r.get(9)?,
        body_truncated: r.get::<_, i32>(10)? != 0,
        source_ref: r.get(11)?,
        group_id: r.get(12)?,
        archived_at: r.get(13)?,
        is_self: r.get::<_, i32>(14)? != 0,
    })
}

fn map_behavior_episode_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BehaviorEpisodeRow> {
    Ok(BehaviorEpisodeRow {
        id: r.get(0)?,
        item_id: r.get(1)?,
        channel: r.get(2)?,
        chat_id: r.get(3)?,
        audience_bucket: r.get(4)?,
        topic_bucket: r.get(5)?,
        context_summary: r.get(6)?,
        ai_draft: r.get(7)?,
        user_action: r.get(8)?,
        user_reply: r.get(9)?,
        delegate_to: r.get(10)?,
        outcome: r.get(11)?,
        edit_distance_ratio: r.get(12)?,
        provenance: r.get(13)?,
        source_ref: r.get(14)?,
        dedup_key: r.get(15)?,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

fn map_persona_rule_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PersonaRuleRow> {
    Ok(PersonaRuleRow {
        id: r.get(0)?,
        audience_bucket: r.get(1)?,
        category: r.get(2)?,
        rule_text: r.get(3)?,
        evidence_count: r.get(4)?,
        status: r.get(5)?,
        source_note: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

fn map_notification_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<NotificationRow> {
    Ok(NotificationRow {
        id: r.get(0)?,
        dedup_key: r.get(1)?,
        channel: r.get(2)?,
        priority: r.get(3)?,
        title: r.get(4)?,
        body_summary: r.get(5)?,
        open_message_id: r.get(6)?,
        status: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

fn escape_like_pattern(q: &str) -> String {
    let escaped = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

fn query_llm_ledger_counts(
    conn: &Connection,
    day_prefix: &str,
    month_prefix: &str,
) -> Result<(u64, u64)> {
    let day_count: i64 = if day_prefix.is_empty() {
        0
    } else {
        conn.query_row(
            "SELECT COUNT(*) FROM llm_call_ledger WHERE substr(called_at, 1, length(?1)) = ?1",
            params![day_prefix],
            |r| r.get(0),
        )?
    };
    let month_count: i64 = if month_prefix.is_empty() {
        0
    } else {
        conn.query_row(
            "SELECT COUNT(*) FROM llm_call_ledger WHERE substr(called_at, 1, length(?1)) = ?1",
            params![month_prefix],
            |r| r.get(0),
        )?
    };
    Ok((
        u64::try_from(day_count.max(0)).unwrap_or(u64::MAX),
        u64::try_from(month_count.max(0)).unwrap_or(u64::MAX),
    ))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    (&s[..idx], true)
}

impl Store {
    pub fn open(db_path: &Path) -> Result<Self> {
        Self::open_inner(db_path, true)
    }

    /// Opens the DB for routine daemon/IPC operations, skipping full `PRAGMA integrity_check`
    /// and FTS row-count parity scans (run `Store::open` at startup and health checks).
    pub fn open_runtime(db_path: &Path) -> Result<Self> {
        Self::open_inner(db_path, false)
    }

    fn open_inner(db_path: &Path, full_checks: bool) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // Pre-create with 0600 atomically to avoid a world-readable umask window.
        if let Err(err) = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(db_path)
        {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err.into());
            }
        }
        let mut conn = Connection::open(db_path)?;
        fs::set_permissions(db_path, Permissions::from_mode(0o600))?;

        // Set busy_timeout BEFORE WAL transition so concurrent openers wait cleanly.
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        for attempt in 0..10 {
            match conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA journal_size_limit = 67108864;",
            ) {
                Ok(()) => break,
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if attempt < 9
                        && matches!(
                            err.code,
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        ) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                }
                Err(e) => return Err(e.into()),
            }
        }

        if full_checks {
            verify_sqlite_integrity(&conn)?;
        }

        let initial_user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let migrated = initial_user_ver < SCHEMA_VERSION;

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < 1 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < 1 {
                tx.execute_batch(SCHEMA_SQL)?;
                tx.execute_batch("PRAGMA user_version = 1;")?;
            }
            tx.commit()?;
        }

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < 2 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < 2 {
                tx.execute_batch(SCHEMA_V2_SQL)?;
                tx.execute_batch("PRAGMA user_version = 2;")?;
            }
            tx.commit()?;
        }

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < 3 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < 3 {
                ensure_notifications_uncertain_status_tx(&tx)?;
                backfill_llm_ledger_v3_tx(&tx)?;
                tx.execute_batch("PRAGMA user_version = 3;")?;
            }
            tx.commit()?;
        }

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < 4 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < 4 {
                migrate_v4_tx(&tx)?;
                tx.execute_batch("PRAGMA user_version = 4;")?;
            }
            tx.commit()?;
        }

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < 5 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < 5 {
                migrate_v5_tx(&tx)?;
                tx.execute_batch("PRAGMA user_version = 5;")?;
            }
            tx.commit()?;
        }

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < 6 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < 6 {
                migrate_v6_tx(&tx)?;
                tx.execute_batch("PRAGMA user_version = 6;")?;
            }
            tx.commit()?;
        }

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < 7 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < 7 {
                migrate_v7_tx(&tx)?;
                tx.execute_batch("PRAGMA user_version = 7;")?;
            }
            tx.commit()?;
        }

        let user_ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_ver < SCHEMA_VERSION {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if current_ver < SCHEMA_VERSION {
                migrate_v8_tx(&tx)?;
                tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
            }
            tx.commit()?;
        }

        if full_checks || migrated {
            conn.execute_batch(RUNTIME_INDEXES_SQL)?;
        }

        let mut store = Self {
            conn,
            path: db_path.to_path_buf(),
        };

        if full_checks {
            // Check events <-> events_fts parity in a single snapshot to avoid concurrent-write false positives.
            let (events_count, fts_count): (i64, i64) = store.conn.query_row(
                "SELECT (SELECT COUNT(*) FROM events), (SELECT COUNT(*) FROM events_fts_docsize)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if events_count != fts_count {
                store.rebuild_fts_if_mismatched()?;
            }
        }

        store.ensure_db_perms();
        Ok(store)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn immediate_transaction(&mut self) -> rusqlite::Result<rusqlite::Transaction<'_>> {
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }

    fn ensure_db_perms(&self) {
        ensure_db_perms(&self.path);
    }

    pub fn insert_events_with_cursor(
        &mut self,
        events: &[NewEvent],
        cursor: Option<&CursorRow>,
    ) -> Result<InsertBatchResult> {
        if events.is_empty() {
            match cursor {
                None => return Ok(InsertBatchResult::default()),
                Some(c) => {
                    if let Some(existing) = self.get_cursor(&c.source_key)? {
                        if existing.latest_event_at == c.latest_event_at
                            && existing.source_updated_at == c.source_updated_at
                            && existing.last_ok_cursor == c.last_ok_cursor
                            && existing.processed_cursor == c.processed_cursor
                            && existing.writeback_status == c.writeback_status
                            && existing.last_err == c.last_err
                            && existing.consecutive_fails == c.consecutive_fails
                            && existing.meta_json == c.meta_json
                        {
                            return Ok(InsertBatchResult::default());
                        }
                    }
                }
            }
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut res = InsertBatchResult::default();

        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO events (
                    channel, chat_id, msg_id, sender, occurred_at, source_updated_at,
                    fetched_at, provenance, body, body_truncated, source_ref, group_id, is_self
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;

            for ev in events {
                let red_body = redact(&ev.body);
                let red_sender = redact(&ev.sender);
                res.redacted_count += red_body.total_replacements + red_sender.total_replacements;
                let (trunc_body, was_trunc) =
                    truncate_utf8_bytes(&red_body.text, MAX_EVENT_BODY_BYTES);
                let changed = stmt.execute(params![
                    ev.channel,
                    ev.chat_id,
                    ev.msg_id,
                    red_sender.text,
                    ev.occurred_at,
                    ev.source_updated_at,
                    ev.fetched_at,
                    ev.provenance,
                    trunc_body,
                    i32::from(was_trunc),
                    ev.source_ref,
                    ev.group_id,
                    i32::from(ev.is_self),
                ])?;
                if changed > 0 {
                    res.inserted += 1;
                    *res.inserted_by_chat
                        .entry((ev.channel.clone(), ev.chat_id.clone()))
                        .or_insert(0) += 1;
                } else {
                    res.skipped += 1;
                }
            }
        }

        if let Some(c) = cursor {
            let red_err = redact(&c.last_err);
            res.redacted_count += red_err.total_replacements;
            tx.execute(
                "INSERT INTO cursors (
                    source_key, latest_event_at, source_updated_at, last_ok_fetched_at,
                    last_ok_cursor, processed_cursor, writeback_status, last_err,
                    consecutive_fails, meta_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                ON CONFLICT(source_key) DO UPDATE SET
                    latest_event_at = excluded.latest_event_at,
                    source_updated_at = excluded.source_updated_at,
                    last_ok_fetched_at = excluded.last_ok_fetched_at,
                    last_ok_cursor = excluded.last_ok_cursor,
                    processed_cursor = excluded.processed_cursor,
                    writeback_status = excluded.writeback_status,
                    last_err = excluded.last_err,
                    consecutive_fails = excluded.consecutive_fails,
                    meta_json = excluded.meta_json",
                params![
                    c.source_key,
                    c.latest_event_at,
                    c.source_updated_at,
                    c.last_ok_fetched_at,
                    c.last_ok_cursor,
                    c.processed_cursor,
                    c.writeback_status,
                    red_err.text,
                    c.consecutive_fails,
                    c.meta_json,
                ],
            )?;
        }

        tx.commit()?;
        self.ensure_db_perms();
        Ok(res)
    }

    pub fn get_cursor(&self, source_key: &str) -> Result<Option<CursorRow>> {
        let row = self
            .conn
            .query_row(
                "SELECT source_key, latest_event_at, source_updated_at, last_ok_fetched_at,
                        last_ok_cursor, processed_cursor, writeback_status, last_err,
                        consecutive_fails, meta_json
                 FROM cursors WHERE source_key = ?1",
                params![source_key],
                |r| {
                    Ok(CursorRow {
                        source_key: r.get(0)?,
                        latest_event_at: r.get(1)?,
                        source_updated_at: r.get(2)?,
                        last_ok_fetched_at: r.get(3)?,
                        last_ok_cursor: r.get(4)?,
                        processed_cursor: r.get(5)?,
                        writeback_status: r.get(6)?,
                        last_err: r.get(7)?,
                        consecutive_fails: r.get(8)?,
                        meta_json: r.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_cursors(&self) -> Result<Vec<CursorRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_key, latest_event_at, source_updated_at, last_ok_fetched_at,
                    last_ok_cursor, processed_cursor, writeback_status, last_err,
                    consecutive_fails, meta_json
             FROM cursors ORDER BY source_key ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(CursorRow {
                    source_key: r.get(0)?,
                    latest_event_at: r.get(1)?,
                    source_updated_at: r.get(2)?,
                    last_ok_fetched_at: r.get(3)?,
                    last_ok_cursor: r.get(4)?,
                    processed_cursor: r.get(5)?,
                    writeback_status: r.get(6)?,
                    last_err: r.get(7)?,
                    consecutive_fails: r.get(8)?,
                    meta_json: r.get(9)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn search_events(&self, query: &str, limit: usize) -> Result<Vec<EventRow>> {
        self.search_events_filtered(query, None, None, limit)
    }

    pub fn search_events_filtered(
        &self,
        query: &str,
        channel: Option<&str>,
        since_rfc3339: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EventRow>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let chan = channel.map(str::trim).filter(|s| !s.is_empty());
        let since = since_rfc3339.map(str::trim).filter(|s| !s.is_empty());

        if q.chars().count() >= 3 {
            let fts_q = format!("\"{}\"", q.replace('"', "\"\""));
            let mut stmt = self.conn.prepare(
                "SELECT e.id, e.channel, e.chat_id, e.msg_id, e.sender, e.occurred_at,
                        e.source_updated_at, e.fetched_at, e.provenance, e.body,
                        e.body_truncated, e.source_ref, e.group_id, e.archived_at, e.is_self
                 FROM events_fts f
                 JOIN events e ON e.id = f.rowid
                 WHERE events_fts MATCH ?1
                   AND (?2 IS NULL OR e.channel = ?2)
                   AND (
                       ?3 IS NULL
                       OR (unixepoch(e.occurred_at) IS NOT NULL AND unixepoch(?3) IS NOT NULL AND unixepoch(e.occurred_at) >= unixepoch(?3))
                       OR ((unixepoch(e.occurred_at) IS NULL OR unixepoch(?3) IS NULL) AND e.occurred_at >= ?3)
                   )
                 ORDER BY COALESCE(unixepoch(e.occurred_at), 0) DESC, e.id DESC
                 LIMIT ?4",
            )?;
            let rows = stmt
                .query_map(params![fts_q, chan, since, lim], map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let pattern = escape_like_pattern(q);
            let mut stmt = self.conn.prepare(
                "SELECT id, channel, chat_id, msg_id, sender, occurred_at,
                        source_updated_at, fetched_at, provenance, body,
                        body_truncated, source_ref, group_id, archived_at, is_self
                 FROM events
                 WHERE (body LIKE ?1 ESCAPE '\\' OR sender LIKE ?1 ESCAPE '\\')
                   AND (?2 IS NULL OR channel = ?2)
                   AND (
                       ?3 IS NULL
                       OR (unixepoch(occurred_at) IS NOT NULL AND unixepoch(?3) IS NOT NULL AND unixepoch(occurred_at) >= unixepoch(?3))
                       OR ((unixepoch(occurred_at) IS NULL OR unixepoch(?3) IS NULL) AND occurred_at >= ?3)
                   )
                 ORDER BY COALESCE(unixepoch(occurred_at), 0) DESC, id DESC
                 LIMIT ?4",
            )?;
            let rows = stmt
                .query_map(params![pattern, chan, since, lim], map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn backfill_chat_events(
        &self,
        chat_id: &str,
        keyword: &str,
        since_rfc3339: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EventRow>> {
        let cid = chat_id.trim();
        if cid.is_empty() {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let kw = keyword.trim();
        let since = since_rfc3339.map(str::trim).filter(|s| !s.is_empty());

        if kw.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT id, channel, chat_id, msg_id, sender, occurred_at,
                        source_updated_at, fetched_at, provenance, body,
                        body_truncated, source_ref, group_id, archived_at, is_self
                 FROM events
                 WHERE chat_id = ?1
                   AND (
                       ?2 IS NULL
                       OR (unixepoch(occurred_at) IS NOT NULL AND unixepoch(?2) IS NOT NULL AND unixepoch(occurred_at) >= unixepoch(?2))
                       OR ((unixepoch(occurred_at) IS NULL OR unixepoch(?2) IS NULL) AND occurred_at >= ?2)
                   )
                 ORDER BY COALESCE(unixepoch(occurred_at), 0) DESC, id DESC
                 LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![cid, since, lim], map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let pattern = escape_like_pattern(kw);
            let mut stmt = self.conn.prepare(
                "SELECT id, channel, chat_id, msg_id, sender, occurred_at,
                        source_updated_at, fetched_at, provenance, body,
                        body_truncated, source_ref, group_id, archived_at, is_self
                 FROM events
                 WHERE chat_id = ?1
                   AND (body LIKE ?2 ESCAPE '\\' OR sender LIKE ?2 ESCAPE '\\')
                   AND (
                       ?3 IS NULL
                       OR (unixepoch(occurred_at) IS NOT NULL AND unixepoch(?3) IS NOT NULL AND unixepoch(occurred_at) >= unixepoch(?3))
                       OR ((unixepoch(occurred_at) IS NULL OR unixepoch(?3) IS NULL) AND occurred_at >= ?3)
                   )
                 ORDER BY COALESCE(unixepoch(occurred_at), 0) DESC, id DESC
                 LIMIT ?4",
            )?;
            let rows = stmt
                .query_map(params![cid, pattern, since, lim], map_event_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn list_recent_events_for_chat(
        &self,
        channel: &str,
        chat_id: &str,
        since_rfc3339: &str,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<EventRow>> {
        let chan = channel.trim();
        let cid = chat_id.trim();
        if chan.is_empty() || cid.is_empty() {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, channel, chat_id, msg_id, sender, occurred_at,
                    source_updated_at, fetched_at, provenance, body,
                    body_truncated, source_ref, group_id, archived_at, is_self
             FROM (
                 SELECT id, channel, chat_id, msg_id, sender, occurred_at,
                        source_updated_at, fetched_at, provenance, body,
                        body_truncated, source_ref, group_id, archived_at, is_self
                 FROM events
                 WHERE channel = ?1
                   AND chat_id = ?2
                   AND (
                       (unixepoch(occurred_at) IS NOT NULL AND unixepoch(?3) IS NOT NULL AND unixepoch(occurred_at) >= unixepoch(?3))
                       OR ((unixepoch(occurred_at) IS NULL OR unixepoch(?3) IS NULL) AND occurred_at >= ?3)
                   )
                   AND (?4 IS NULL OR id < ?4)
                 ORDER BY COALESCE(unixepoch(occurred_at), 0) DESC, id DESC
                 LIMIT ?5
             )
             ORDER BY COALESCE(unixepoch(occurred_at), 0) ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(
                params![chan, cid, since_rfc3339, before_id, lim],
                map_event_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_events_since(&self, since_rfc3339: &str, limit: usize) -> Result<Vec<EventRow>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, channel, chat_id, msg_id, sender, occurred_at,
                    source_updated_at, fetched_at, provenance, body,
                    body_truncated, source_ref, group_id, archived_at, is_self
             FROM events
             WHERE (unixepoch(occurred_at) IS NOT NULL AND unixepoch(?1) IS NOT NULL AND unixepoch(occurred_at) >= unixepoch(?1))
                OR ((unixepoch(occurred_at) IS NULL OR unixepoch(?1) IS NULL) AND occurred_at >= ?1)
             ORDER BY COALESCE(unixepoch(occurred_at), 0) DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![since_rfc3339, lim], map_event_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn check_integrity(&self) -> Result<IntegrityReport> {
        let sqlite_integrity_ok = verify_sqlite_integrity(&self.conn).is_ok();

        let fts_integrity_ok = self
            .conn
            .execute(
                "INSERT INTO events_fts(events_fts) VALUES('integrity-check')",
                [],
            )
            .is_ok();

        let (events_count, fts_docsize_count): (i64, i64) = self.conn.query_row(
            "SELECT (SELECT COUNT(*) FROM events), (SELECT COUNT(*) FROM events_fts_docsize)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        Ok(IntegrityReport {
            sqlite_integrity_ok,
            fts_integrity_ok,
            events_count,
            fts_docsize_count,
            counts_match: events_count == fts_docsize_count,
        })
    }

    pub fn rebuild_fts(&mut self) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(REBUILD_FTS_SQL)?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    fn rebuild_fts_if_mismatched(&mut self) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (events_count, fts_count): (i64, i64) = tx.query_row(
            "SELECT (SELECT COUNT(*) FROM events), (SELECT COUNT(*) FROM events_fts_docsize)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if events_count != fts_count {
            tx.execute_batch(REBUILD_FTS_SQL)?;
        }
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    pub fn prune_events(&mut self, older_than_days: i64) -> Result<usize> {
        let cutoff = (Utc::now() - Duration::days(older_than_days.max(0))).to_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let latest_ok_digest: Option<String> = tx
            .query_row(
                "SELECT finished_at FROM runs
                 WHERE task_id = 'job_digest_and_health' AND status = 'ok'
                 ORDER BY COALESCE(unixepoch(finished_at), 0) DESC, finished_at DESC
                 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let deleted = tx.execute(
            "DELETE FROM events
             WHERE (
                 (unixepoch(occurred_at) IS NOT NULL AND unixepoch(?1) IS NOT NULL AND unixepoch(occurred_at) < unixepoch(?1))
                 OR ((unixepoch(occurred_at) IS NULL OR unixepoch(?1) IS NULL) AND occurred_at < ?1)
             )
               AND (
                   (archived_at IS NOT NULL AND archived_at != '')
                   OR (
                       ?2 IS NOT NULL
                       AND (
                           (unixepoch(?2) IS NOT NULL AND unixepoch(occurred_at) IS NOT NULL AND unixepoch(?2) >= unixepoch(occurred_at))
                           OR ((unixepoch(?2) IS NULL OR unixepoch(occurred_at) IS NULL) AND ?2 >= occurred_at)
                       )
                   )
               )",
            params![cutoff, latest_ok_digest],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(deleted)
    }

    pub fn backup_db(&self, dest_path: &Path) -> Result<()> {
        if let Some(parent) = dest_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut tmp_os = dest_path.as_os_str().to_os_string();
        tmp_os.push(format!(".tmp.{}", std::process::id()));
        let tmp_path = PathBuf::from(tmp_os);

        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| CoreError::InvalidInput("backup path is not valid UTF-8".into()))?;
        if tmp_path.exists() {
            fs::remove_file(&tmp_path)?;
        }

        let res: Result<()> = (|| {
            self.conn.execute("VACUUM INTO ?1", params![tmp_str])?;
            fs::set_permissions(&tmp_path, Permissions::from_mode(0o600))?;
            fs::rename(&tmp_path, dest_path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp_path);
            return res;
        }
        if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_item(
        &mut self,
        event_id: Option<i64>,
        channel: &str,
        chat_id: &str,
        priority: &str,
        kind: &str,
        relation: &str,
        title: &str,
        summary: &str,
        source_ref: &str,
        provenance: &str,
        occurred_at: &str,
    ) -> Result<i64> {
        self.insert_item_full(
            event_id,
            channel,
            chat_id,
            priority,
            kind,
            relation,
            title,
            summary,
            source_ref,
            provenance,
            occurred_at,
            "",
            "",
            "",
            "",
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_item_full(
        &mut self,
        event_id: Option<i64>,
        channel: &str,
        chat_id: &str,
        priority: &str,
        kind: &str,
        relation: &str,
        title: &str,
        summary: &str,
        source_ref: &str,
        provenance: &str,
        occurred_at: &str,
        entity: &str,
        action_needed: &str,
        owner: &str,
        due: &str,
    ) -> Result<i64> {
        let red_title = redact(title);
        let red_summary = redact(summary);
        let red_entity = redact(entity);
        let red_action = redact(action_needed);
        let red_owner = redact(owner);
        let red_due = redact(due);
        let now = Utc::now().to_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO items (
                event_id, channel, chat_id, priority, kind, relation, title, summary,
                source_ref, provenance, status, occurred_at, created_at, updated_at,
                entity, action_needed, owner, due
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'open', ?11, ?12, ?12, ?13, ?14, ?15, ?16)",
            params![
                event_id,
                channel,
                chat_id,
                priority,
                kind,
                relation,
                red_title.text,
                red_summary.text,
                source_ref,
                provenance,
                occurred_at,
                now,
                red_entity.text,
                red_action.text,
                red_owner.text,
                red_due.text,
            ],
        )?;
        let rowid = tx.last_insert_rowid();
        tx.commit()?;
        self.ensure_db_perms();
        Ok(rowid)
    }

    pub fn insert_promise(
        &mut self,
        direction: &str,
        text: &str,
        counterpart: &str,
        owner: &str,
        due: &str,
        source_ref: &str,
    ) -> Result<i64> {
        self.insert_promise_with_status(
            direction,
            "todo",
            text,
            counterpart,
            owner,
            due,
            source_ref,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_promise_with_status(
        &mut self,
        direction: &str,
        status: &str,
        text: &str,
        counterpart: &str,
        owner: &str,
        due: &str,
        source_ref: &str,
    ) -> Result<i64> {
        let red_text = redact(text);
        let red_counterpart = redact(counterpart);
        let red_owner = redact(owner);
        let red_due = redact(due);
        let now = Utc::now().to_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO promises (
                direction, status, text, counterpart, owner, due, source_ref, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                direction,
                status,
                red_text.text,
                red_counterpart.text,
                red_owner.text,
                red_due.text,
                source_ref,
                now,
            ],
        )?;
        let rowid = tx.last_insert_rowid();
        tx.commit()?;
        self.ensure_db_perms();
        Ok(rowid)
    }

    pub fn upsert_recurring_issue(
        &mut self,
        bucket: &str,
        model_or_vendor: &str,
        symptom: &str,
        root_cause_or_fix: &str,
        seen_at: &str,
    ) -> Result<()> {
        self.upsert_recurring_issue_with_ref(
            bucket,
            model_or_vendor,
            symptom,
            root_cause_or_fix,
            "",
            seen_at,
        )
    }

    pub fn upsert_recurring_issue_with_ref(
        &mut self,
        bucket: &str,
        model_or_vendor: &str,
        symptom: &str,
        root_cause_or_fix: &str,
        source_ref: &str,
        seen_at: &str,
    ) -> Result<()> {
        let red_vendor = redact(model_or_vendor);
        let red_symptom = redact(symptom);
        let red_fix = redact(root_cause_or_fix);
        let now = Utc::now().to_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO recurring_issues (
                bucket, model_or_vendor, symptom, root_cause_or_fix, occurrence_count,
                last_seen_at, created_at, updated_at, source_ref
            ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?6, ?7)
            ON CONFLICT(bucket, model_or_vendor, symptom) DO UPDATE SET
                occurrence_count = recurring_issues.occurrence_count + 1,
                root_cause_or_fix = CASE
                    WHEN excluded.root_cause_or_fix != '' THEN excluded.root_cause_or_fix
                    ELSE recurring_issues.root_cause_or_fix
                END,
                source_ref = CASE
                    WHEN excluded.source_ref != '' THEN excluded.source_ref
                    ELSE recurring_issues.source_ref
                END,
                last_seen_at = excluded.last_seen_at,
                updated_at = excluded.updated_at",
            params![
                bucket,
                red_vendor.text,
                red_symptom.text,
                red_fix.text,
                seen_at,
                now,
                source_ref,
            ],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    pub fn record_run(&mut self, run: &NewRun) -> Result<i64> {
        let red_err = redact(&run.error_summary);
        let red_cov = redact(&run.coverage_range);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO runs (
                task_id, started_at, finished_at, duration_ms, exit_code, status,
                coverage_range, fetched_count, inserted_count, skipped_count,
                redacted_count, llm_calls, est_tokens, error_summary
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                run.task_id,
                run.started_at,
                run.finished_at,
                run.duration_ms,
                run.exit_code,
                run.status,
                red_cov.text,
                i64::try_from(run.fetched_count).unwrap_or(i64::MAX),
                i64::try_from(run.inserted_count).unwrap_or(i64::MAX),
                i64::try_from(run.skipped_count).unwrap_or(i64::MAX),
                i64::try_from(
                    run.redacted_count
                        .saturating_add(red_err.total_replacements)
                        .saturating_add(red_cov.total_replacements),
                )
                .unwrap_or(i64::MAX),
                i64::try_from(run.llm_calls).unwrap_or(i64::MAX),
                i64::try_from(run.est_tokens).unwrap_or(i64::MAX),
                red_err.text,
            ],
        )?;
        let rowid = tx.last_insert_rowid();
        tx.commit()?;
        self.ensure_db_perms();
        Ok(rowid)
    }

    pub fn llm_usage_counts(&self, day_prefix: &str, month_prefix: &str) -> Result<(u32, u32)> {
        let (daily, monthly) = query_llm_ledger_counts(&self.conn, day_prefix, month_prefix)?;
        Ok((
            u32::try_from(daily).unwrap_or(u32::MAX),
            u32::try_from(monthly).unwrap_or(u32::MAX),
        ))
    }

    pub fn get_task_schedule(&self, task_id: &str) -> Result<Option<TaskScheduleRow>> {
        let row = self
            .conn
            .query_row(
                "SELECT task_id, last_run_at, last_status, last_slot_key, updated_at
                 FROM task_schedule WHERE task_id = ?1",
                params![task_id],
                |r| {
                    Ok(TaskScheduleRow {
                        task_id: r.get(0)?,
                        last_run_at: r.get(1)?,
                        last_status: r.get(2)?,
                        last_slot_key: r.get(3)?,
                        updated_at: r.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_task_schedule(&mut self, row: &TaskScheduleRow) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO task_schedule (task_id, last_run_at, last_status, last_slot_key, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(task_id) DO UPDATE SET
                 last_run_at = excluded.last_run_at,
                 last_status = excluded.last_status,
                 last_slot_key = excluded.last_slot_key,
                 updated_at = excluded.updated_at",
            params![
                row.task_id,
                row.last_run_at,
                row.last_status,
                row.last_slot_key,
                row.updated_at,
            ],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    pub fn get_kv(&self, key: &str) -> Result<Option<String>> {
        let val = self
            .conn
            .query_row("SELECT v FROM runtime_kv WHERE k = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(val)
    }

    pub fn set_kv(&mut self, key: &str, value: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO runtime_kv (k, v, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(k) DO UPDATE SET
                 v = excluded.v,
                 updated_at = excluded.updated_at",
            params![key, value, now],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    pub fn reserve_llm_call(
        &mut self,
        task_id: &str,
        daily_cap: u32,
        monthly_cap: u32,
        now_rfc3339: &str,
    ) -> Result<i64> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if daily_cap == 0 || monthly_cap == 0 {
            return Err(CoreError::Llm(
                "LLM call cap is 0 (disabled/fail-closed)".into(),
            ));
        }
        let _ = chrono::DateTime::parse_from_rfc3339(now_rfc3339).map_err(|e| {
            CoreError::InvalidInput(format!("invalid RFC3339 timestamp '{now_rfc3339}': {e}"))
        })?;
        let day_prefix = &now_rfc3339[..10];
        let month_prefix = &now_rfc3339[..7];

        let (used_day, used_month) = query_llm_ledger_counts(&tx, day_prefix, month_prefix)?;

        if used_day >= u64::from(daily_cap) {
            return Err(CoreError::Llm(format!(
                "LLM daily call cap reached ({used_day}/{daily_cap})"
            )));
        }
        if used_month >= u64::from(monthly_cap) {
            return Err(CoreError::Llm(format!(
                "LLM monthly call cap reached ({used_month}/{monthly_cap})"
            )));
        }

        tx.execute(
            "INSERT INTO llm_call_ledger (called_at, task_id, status) VALUES (?1, ?2, 'reserved')",
            params![now_rfc3339, task_id],
        )?;
        let rowid = tx.last_insert_rowid();
        tx.commit()?;
        self.ensure_db_perms();
        Ok(rowid)
    }

    pub fn record_extra_llm_attempts(
        &mut self,
        task_id: &str,
        extra_attempts: usize,
        now_rfc3339: &str,
    ) -> Result<()> {
        let _ = chrono::DateTime::parse_from_rfc3339(now_rfc3339).map_err(|e| {
            CoreError::InvalidInput(format!("invalid RFC3339 timestamp '{now_rfc3339}': {e}"))
        })?;
        if extra_attempts == 0 {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO llm_call_ledger (called_at, task_id, status)
                 VALUES (?1, ?2, 'retry')",
            )?;
            for _ in 0..extra_attempts {
                stmt.execute(params![now_rfc3339, task_id])?;
            }
        }
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    pub fn current_llm_usage(&self) -> Result<(u32, u32)> {
        let now = chrono::Local::now();
        let day_prefix = now.format("%Y-%m-%d").to_string();
        let month_prefix = now.format("%Y-%m").to_string();
        self.llm_usage_counts(&day_prefix, &month_prefix)
    }

    pub fn list_promises(&self, status: Option<&str>, limit: usize) -> Result<Vec<PromiseRow>> {
        self.list_promises_filtered(None, status, limit)
    }

    pub fn list_promises_filtered(
        &self,
        direction: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PromiseRow>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let dir_clean = direction
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let (dir_a, dir_b): (Option<&str>, Option<&str>) = match dir_clean.as_deref() {
            None => (None, None),
            Some("i_owe" | "outbound") => (Some("i_owe"), Some("outbound")),
            Some("they_owe" | "inbound") => (Some("they_owe"), Some("inbound")),
            Some(other) => (Some(other), Some(other)),
        };
        let st = status.map(str::trim).filter(|s| !s.is_empty());

        let mut stmt = self.conn.prepare(
            "SELECT id, direction, status, text, counterpart, owner, due, source_ref, created_at,
                    resolution_note
             FROM promises
             WHERE (?1 IS NULL OR direction = ?1 OR direction = ?2)
               AND (?3 IS NULL OR status = ?3)
             ORDER BY COALESCE(unixepoch(created_at), 0) DESC, id DESC
             LIMIT ?4",
        )?;
        let rows = stmt
            .query_map(params![dir_a, dir_b, st, lim], map_promise_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_issues(
        &self,
        bucket: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RecurringIssueRow>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let b = bucket.map(str::trim).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT id, bucket, model_or_vendor, symptom, root_cause_or_fix, occurrence_count,
                    last_seen_at, source_ref
             FROM recurring_issues
             WHERE (?1 IS NULL OR bucket = ?1)
             ORDER BY occurrence_count DESC, COALESCE(unixepoch(last_seen_at), 0) DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![b, lim], map_recurring_issue_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_notifications(&self, limit: usize) -> Result<Vec<NotificationRow>> {
        self.list_notifications_filtered(None, limit)
    }

    pub fn list_notifications_filtered(
        &self,
        dedup_key: Option<&str>,
        limit: usize,
    ) -> Result<Vec<NotificationRow>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let key = dedup_key.map(str::trim).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT id, dedup_key, channel, priority, title, body_summary,
                    open_message_id, status, created_at, updated_at
             FROM notifications
             WHERE (?1 IS NULL OR dedup_key = ?1)
             ORDER BY COALESCE(unixepoch(created_at), 0) DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![key, lim], map_notification_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn find_notification_by_open_message_id(
        &self,
        open_message_id: &str,
    ) -> Result<Option<NotificationRow>> {
        let mid = open_message_id.trim();
        if mid.is_empty() {
            return Ok(None);
        }
        let row = self
            .conn
            .query_row(
                "SELECT id, dedup_key, channel, priority, title, body_summary,
                        open_message_id, status, created_at, updated_at
                 FROM notifications
                 WHERE open_message_id = ?1
                 ORDER BY id DESC
                 LIMIT 1",
                params![mid],
                map_notification_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_runs(&self, task_id: Option<&str>, limit: usize) -> Result<Vec<RunRow>> {
        self.list_runs_filtered(task_id, None, limit)
    }

    pub fn list_runs_filtered(
        &self,
        task_id: Option<&str>,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunRow>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let tid = task_id.map(str::trim).filter(|s| !s.is_empty());
        let st = status.map(str::trim).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT id, task_id, started_at, finished_at, duration_ms, exit_code, status,
                    fetched_count, inserted_count, skipped_count, redacted_count, llm_calls, error_summary
             FROM runs
             WHERE (?1 IS NULL OR task_id = ?1)
               AND (?2 IS NULL OR status = ?2)
             ORDER BY COALESCE(unixepoch(started_at), 0) DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![tid, st, lim], |r| {
                Ok(RunRow {
                    id: r.get(0)?,
                    task_id: r.get(1)?,
                    started_at: r.get(2)?,
                    finished_at: r.get(3)?,
                    duration_ms: r.get(4)?,
                    exit_code: r.get(5)?,
                    status: r.get(6)?,
                    fetched_count: r.get(7)?,
                    inserted_count: r.get(8)?,
                    skipped_count: r.get(9)?,
                    redacted_count: r.get(10)?,
                    llm_calls: r.get(11)?,
                    error_summary: r.get(12)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_open_items(&self, limit: usize) -> Result<Vec<ItemRow>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, channel, chat_id, priority, kind, relation, title, summary,
                    source_ref, status, occurred_at, entity, action_needed, owner, due,
                    resolution_note, snoozed_until
             FROM items
             WHERE status = 'open'
             ORDER BY CASE priority WHEN 'P0' THEN 0 WHEN 'P1' THEN 1 WHEN 'P2' THEN 2 ELSE 3 END ASC,
                      COALESCE(unixepoch(occurred_at), 0) DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![lim], map_item_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_item_by_id(&self, id: i64) -> Result<Option<ItemRow>> {
        if id <= 0 {
            return Ok(None);
        }
        let row = self
            .conn
            .query_row(
                "SELECT id, channel, chat_id, priority, kind, relation, title, summary,
                        source_ref, status, occurred_at, entity, action_needed, owner, due,
                        resolution_note, snoozed_until
                 FROM items
                 WHERE id = ?1",
                params![id],
                map_item_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn update_item_status_and_note(
        &mut self,
        id: i64,
        status: Option<&str>,
        resolution_note: Option<&str>,
        snoozed_until: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<ItemRow> {
        if id <= 0 {
            return Err(CoreError::InvalidInput(format!(
                "item id must be positive, got {id}"
            )));
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        if status.is_none() && resolution_note.is_none() && snoozed_until.is_none() {
            return Err(CoreError::InvalidInput(
                "at least one of status, resolution_note, or snoozed_until must be provided".into(),
            ));
        }

        let status_clean = match status {
            Some(s) => {
                let trimmed = s.trim();
                if !matches!(trimmed, "open" | "done" | "ignored") {
                    return Err(CoreError::InvalidInput(format!(
                        "invalid item status '{s}' (expected open|done|ignored)"
                    )));
                }
                Some(trimmed)
            }
            None => None,
        };
        let snooze_clean = match snoozed_until {
            Some(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    validate_rfc3339_arg(trimmed, "snoozed_until")?;
                }
                Some(trimmed)
            }
            None => None,
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<ItemRow> = tx
            .query_row(
                "SELECT id, channel, chat_id, priority, kind, relation, title, summary,
                        source_ref, status, occurred_at, entity, action_needed, owner, due,
                        resolution_note, snoozed_until
                 FROM items
                 WHERE id = ?1",
                params![id],
                map_item_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Err(CoreError::NotFound(format!("item #{id} not found")));
        };

        if let Some(st) = status_clean {
            row.status = st.to_owned();
        }
        if let Some(note) = resolution_note {
            row.resolution_note = trim_and_cap_note(note);
        }
        if let Some(sn) = snooze_clean {
            row.snoozed_until = sn.to_owned();
        } else if matches!(status_clean, Some("done" | "ignored")) {
            row.snoozed_until.clear();
        }

        tx.execute(
            "UPDATE items
             SET status = ?1, resolution_note = ?2, snoozed_until = ?3, updated_at = ?4
             WHERE id = ?5",
            params![
                row.status,
                row.resolution_note,
                row.snoozed_until,
                now_rfc3339.trim(),
                id
            ],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(row)
    }

    pub fn update_promise_status_and_note(
        &mut self,
        id: i64,
        status: Option<&str>,
        resolution_note: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<PromiseRow> {
        if id <= 0 {
            return Err(CoreError::InvalidInput(format!(
                "promise id must be positive, got {id}"
            )));
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        if status.is_none() && resolution_note.is_none() {
            return Err(CoreError::InvalidInput(
                "at least one of status or resolution_note must be provided".into(),
            ));
        }

        let status_clean = match status {
            Some(s) => {
                let trimmed = s.trim();
                if !matches!(
                    trimmed,
                    "todo" | "doing" | "overdue" | "open" | "done" | "cancelled"
                ) {
                    return Err(CoreError::InvalidInput(format!(
                        "invalid promise status '{s}' (expected todo|doing|overdue|open|done|cancelled)"
                    )));
                }
                Some(trimmed)
            }
            None => None,
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<PromiseRow> = tx
            .query_row(
                "SELECT id, direction, status, text, counterpart, owner, due, source_ref, created_at,
                        resolution_note
                 FROM promises
                 WHERE id = ?1",
                params![id],
                map_promise_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Err(CoreError::NotFound(format!("promise #{id} not found")));
        };

        if let Some(st) = status_clean {
            row.status = st.to_owned();
        }
        if let Some(note) = resolution_note {
            row.resolution_note = trim_and_cap_note(note);
        }

        tx.execute(
            "UPDATE promises
             SET status = ?1, resolution_note = ?2, updated_at = ?3
             WHERE id = ?4",
            params![row.status, row.resolution_note, now_rfc3339.trim(), id],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(row)
    }

    pub fn get_promise_by_id(&self, id: i64) -> Result<Option<PromiseRow>> {
        if id <= 0 {
            return Ok(None);
        }
        let row = self
            .conn
            .query_row(
                "SELECT id, direction, status, text, counterpart, owner, due, source_ref, created_at,
                        resolution_note
                 FROM promises
                 WHERE id = ?1",
                params![id],
                map_promise_row,
            )
            .optional()?;
        Ok(row)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn merge_item_progress(
        &mut self,
        id: i64,
        status: Option<&str>,
        summary_update: &str,
        action_needed: Option<&str>,
        owner: Option<&str>,
        due: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<Option<ItemRow>> {
        if id <= 0 {
            return Ok(None);
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let status_clean = match status {
            Some(s) => {
                let trimmed = s.trim();
                if !matches!(trimmed, "open" | "done" | "ignored") {
                    return Err(CoreError::InvalidInput(format!(
                        "invalid item status '{s}' (expected open|done|ignored)"
                    )));
                }
                Some(trimmed)
            }
            None => None,
        };

        let stamp = short_progress_stamp(now_rfc3339);
        let red_summary_update = redact(summary_update.trim()).text;
        let red_action = action_needed
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| redact(s).text);
        let red_owner = owner
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| redact(s).text);
        let red_due = due
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| redact(s).text);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<ItemRow> = tx
            .query_row(
                "SELECT id, channel, chat_id, priority, kind, relation, title, summary,
                        source_ref, status, occurred_at, entity, action_needed, owner, due,
                        resolution_note, snoozed_until
                 FROM items
                 WHERE id = ?1",
                params![id],
                map_item_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Ok(None);
        };

        if let Some(st) = status_clean {
            row.status = st.to_owned();
            if matches!(st, "done" | "ignored") {
                row.snoozed_until.clear();
            }
        }
        row.summary = append_progress_entry(&row.summary, &red_summary_update, &stamp);
        if let Some(a) = red_action {
            row.action_needed = a;
        }
        if let Some(o) = red_owner {
            row.owner = o;
        }
        if let Some(d) = red_due {
            row.due = d;
        }

        tx.execute(
            "UPDATE items
             SET status = ?1, summary = ?2, action_needed = ?3, owner = ?4, due = ?5,
                 snoozed_until = ?6, updated_at = ?7
             WHERE id = ?8",
            params![
                row.status,
                row.summary,
                row.action_needed,
                row.owner,
                row.due,
                row.snoozed_until,
                now_rfc3339.trim(),
                id
            ],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(Some(row))
    }

    pub fn merge_promise_progress(
        &mut self,
        id: i64,
        status: Option<&str>,
        note_update: &str,
        due: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<Option<PromiseRow>> {
        if id <= 0 {
            return Ok(None);
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let status_clean = match status {
            Some(s) => {
                let trimmed = s.trim();
                if !matches!(
                    trimmed,
                    "todo" | "doing" | "overdue" | "open" | "done" | "cancelled"
                ) {
                    return Err(CoreError::InvalidInput(format!(
                        "invalid promise status '{s}' (expected todo|doing|overdue|open|done|cancelled)"
                    )));
                }
                Some(trimmed)
            }
            None => None,
        };

        let stamp = short_progress_stamp(now_rfc3339);
        let red_note = redact(note_update.trim()).text;
        let red_due = due
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| redact(s).text);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<PromiseRow> = tx
            .query_row(
                "SELECT id, direction, status, text, counterpart, owner, due, source_ref, created_at,
                        resolution_note
                 FROM promises
                 WHERE id = ?1",
                params![id],
                map_promise_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Ok(None);
        };

        if let Some(st) = status_clean {
            row.status = st.to_owned();
        }
        row.resolution_note = append_progress_entry(&row.resolution_note, &red_note, &stamp);
        if let Some(d) = red_due {
            row.due = d;
        }

        tx.execute(
            "UPDATE promises
             SET status = ?1, resolution_note = ?2, due = ?3, updated_at = ?4
             WHERE id = ?5",
            params![
                row.status,
                row.resolution_note,
                row.due,
                now_rfc3339.trim(),
                id
            ],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(Some(row))
    }

    pub fn update_recurring_issue_fix(
        &mut self,
        id: i64,
        root_cause_or_fix: &str,
        now_rfc3339: &str,
    ) -> Result<RecurringIssueRow> {
        if id <= 0 {
            return Err(CoreError::InvalidInput(format!(
                "recurring issue id must be positive, got {id}"
            )));
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let clean_fix = trim_and_cap_note(root_cause_or_fix);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<RecurringIssueRow> = tx
            .query_row(
                "SELECT id, bucket, model_or_vendor, symptom, root_cause_or_fix, occurrence_count,
                        last_seen_at, source_ref
                 FROM recurring_issues
                 WHERE id = ?1",
                params![id],
                map_recurring_issue_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Err(CoreError::NotFound(format!(
                "recurring issue #{id} not found"
            )));
        };

        row.root_cause_or_fix = clean_fix;
        tx.execute(
            "UPDATE recurring_issues
             SET root_cause_or_fix = ?1, updated_at = ?2
             WHERE id = ?3",
            params![row.root_cause_or_fix, now_rfc3339.trim(), id],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(row)
    }

    pub fn delete_recurring_issue(&mut self, id: i64) -> Result<bool> {
        if id <= 0 {
            return Err(CoreError::InvalidInput(format!(
                "recurring issue id must be positive, got {id}"
            )));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute("DELETE FROM recurring_issues WHERE id = ?1", params![id])?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(changed > 0)
    }

    pub fn bind_notification_callback_token(
        &mut self,
        dedup_key: &str,
        token: &str,
        expires_at: &str,
        now_rfc3339: &str,
    ) -> Result<()> {
        let dk = dedup_key.trim();
        let tok = token.trim();
        if dk.is_empty() {
            return Err(CoreError::InvalidInput(
                "dedup_key must not be empty".into(),
            ));
        }
        if tok.is_empty() {
            return Err(CoreError::InvalidInput(
                "callback_token must not be empty".into(),
            ));
        }
        validate_rfc3339_arg(expires_at, "expires_at")?;
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE notifications
             SET callback_token = ?1,
                 callback_update_count = 0,
                 callback_expires_at = ?2,
                 updated_at = ?3
             WHERE dedup_key = ?4",
            params![tok, expires_at.trim(), now_rfc3339.trim(), dk],
        )?;
        if changed == 0 {
            return Err(CoreError::NotFound(format!(
                "notification '{dk}' not found"
            )));
        }
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    /// Lists open items whose `snoozed_until` is valid RFC3339 and due (`<= now_rfc3339`).
    pub fn list_due_snoozed_items(&self, now_rfc3339: &str, limit: usize) -> Result<Vec<ItemRow>> {
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, channel, chat_id, priority, kind, relation, title, summary,
                    source_ref, status, occurred_at, entity, action_needed, owner, due,
                    resolution_note, snoozed_until
             FROM items
             WHERE status = 'open'
               AND snoozed_until != ''
               AND unixepoch(snoozed_until) IS NOT NULL
               AND unixepoch(snoozed_until) <= unixepoch(?1)
             ORDER BY unixepoch(snoozed_until) ASC, id ASC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![now_rfc3339.trim(), lim], map_item_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Clears `snoozed_until` only if the item is still `open` with the exact `expected_snoozed_until`,
    /// preventing TOCTOU clobbering of a newer snooze written concurrently.
    pub fn clear_item_snooze_if_matches(
        &mut self,
        id: i64,
        expected_snoozed_until: &str,
        now_rfc3339: &str,
    ) -> Result<bool> {
        if id <= 0 || expected_snoozed_until.trim().is_empty() {
            return Ok(false);
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE items
             SET snoozed_until = '', updated_at = ?1
             WHERE id = ?2 AND status = 'open' AND snoozed_until = ?3",
            params![now_rfc3339.trim(), id, expected_snoozed_until.trim()],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(changed == 1)
    }

    /// Atomically verifies and consumes a one-shot card callback token inside `BEGIN IMMEDIATE`.
    /// Fails closed on empty/mismatched/replayed/expired/missing-expiry tokens, empty message_id,
    /// unsent rows, and cross-message spoofs.
    pub fn consume_notification_callback_token(
        &mut self,
        dedup_key: &str,
        token: &str,
        message_id: &str,
        now_rfc3339: &str,
    ) -> Result<bool> {
        let dk = dedup_key.trim();
        let tok = token.trim();
        let mid = message_id.trim();
        if dk.is_empty() || tok.is_empty() || mid.is_empty() {
            return Ok(false);
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let consumed =
            consume_notification_callback_token_tx(&tx, dk, tok, mid, now_rfc3339.trim())?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(consumed)
    }

    /// Atomically verifies `items.id` exists, verifies & consumes the notification's one-shot
    /// `callback_token`, and updates `items.status`/`snoozed_until` in ONE `BEGIN IMMEDIATE` tx.
    /// Fails closed (zero DB mutations, token NOT consumed) if `message_id` is empty, `item_id` is
    /// missing/invalid, `callback_expires_at` is NULL/empty/expired, or the token/message does not match.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_p0_item_card_action(
        &mut self,
        dedup_key: &str,
        token: &str,
        message_id: &str,
        item_id: i64,
        new_status: &str,
        snoozed_until: &str,
        now_rfc3339: &str,
    ) -> Result<Option<ItemRow>> {
        let dk = dedup_key.trim();
        let tok = token.trim();
        let mid = message_id.trim();
        if dk.is_empty() || tok.is_empty() || mid.is_empty() || item_id <= 0 {
            return Ok(None);
        }
        let status_clean = new_status.trim();
        if !matches!(status_clean, "open" | "done" | "ignored") {
            return Err(CoreError::InvalidInput(format!(
                "invalid item status '{new_status}' (expected open|done|ignored)"
            )));
        }
        let snooze_clean = snoozed_until.trim();
        if !snooze_clean.is_empty() {
            validate_rfc3339_arg(snooze_clean, "snoozed_until")?;
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let now_clean = now_rfc3339.trim();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        // Check item existence BEFORE consuming callback_token so invalid/missing item_id never burns token.
        let existing: Option<ItemRow> = tx
            .query_row(
                "SELECT id, channel, chat_id, priority, kind, relation, title, summary,
                        source_ref, status, occurred_at, entity, action_needed, owner, due,
                        resolution_note, snoozed_until
                 FROM items
                 WHERE id = ?1",
                params![item_id],
                map_item_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Ok(None);
        };

        let consumed = consume_notification_callback_token_tx(&tx, dk, tok, mid, now_clean)?;
        if !consumed {
            return Ok(None);
        }

        row.status = status_clean.to_owned();
        row.snoozed_until = if matches!(status_clean, "done" | "ignored") && snooze_clean.is_empty()
        {
            String::new()
        } else {
            snooze_clean.to_owned()
        };

        tx.execute(
            "UPDATE items
             SET status = ?1, snoozed_until = ?2, updated_at = ?3
             WHERE id = ?4",
            params![row.status, row.snoozed_until, now_clean, item_id],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(Some(row))
    }

    pub fn insert_behavior_episode(&mut self, ep: &NewBehaviorEpisode) -> Result<Option<i64>> {
        let clean = validate_and_redact_episode(ep)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = insert_behavior_episode_tx(&tx, &clean)?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(inserted)
    }

    pub fn search_similar_episodes(
        &self,
        audience_bucket: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<BehaviorEpisodeRow>> {
        let bucket = audience_bucket.trim();
        if !is_valid_audience_bucket(bucket) {
            return Err(CoreError::InvalidInput(format!(
                "invalid audience_bucket '{audience_bucket}'"
            )));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = limit.min(500);
        let lim_i64 = i64::try_from(lim).unwrap_or(500);
        let mut results = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();

        if let Some(fts_q) = sanitize_fts5_or_query(query) {
            let mut stmt = self.conn.prepare(
                "SELECT e.id, e.item_id, e.channel, e.chat_id, e.audience_bucket, e.topic_bucket,
                        e.context_summary, e.ai_draft, e.user_action, e.user_reply, e.delegate_to,
                        e.outcome, e.edit_distance_ratio, e.provenance, e.source_ref, e.dedup_key,
                        e.created_at, e.updated_at
                 FROM behavior_episodes_fts f
                 JOIN behavior_episodes e ON e.id = f.rowid
                 WHERE behavior_episodes_fts MATCH ?1
                   AND e.audience_bucket = ?2
                 ORDER BY bm25(behavior_episodes_fts) ASC, COALESCE(unixepoch(e.created_at), 0) DESC, e.id DESC
                 LIMIT ?3",
            )?;
            let matched = stmt
                .query_map(params![fts_q, bucket, lim_i64], map_behavior_episode_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for row in matched {
                seen_ids.insert(row.id);
                results.push(row);
            }
        }

        if results.is_empty() {
            let bigrams = extract_cjk_bigrams(query, 8);
            if !bigrams.is_empty() {
                let mut clauses = Vec::with_capacity(bigrams.len());
                let mut bind_vals: Vec<Box<dyn rusqlite::ToSql>> =
                    Vec::with_capacity(bigrams.len() + 2);
                bind_vals.push(Box::new(bucket.to_owned()));
                for (i, term) in bigrams.iter().enumerate() {
                    let p = i + 2;
                    clauses.push(format!(
                        "(context_summary LIKE ?{p} ESCAPE '\\' OR user_reply LIKE ?{p} ESCAPE '\\' OR topic_bucket LIKE ?{p} ESCAPE '\\')"
                    ));
                    bind_vals.push(Box::new(escape_like_pattern(term)));
                }
                let lim_param = bigrams.len() + 2;
                bind_vals.push(Box::new(lim_i64));
                let sql = format!(
                    "SELECT id, item_id, channel, chat_id, audience_bucket, topic_bucket,
                            context_summary, ai_draft, user_action, user_reply, delegate_to,
                            outcome, edit_distance_ratio, provenance, source_ref, dedup_key,
                            created_at, updated_at
                     FROM behavior_episodes
                     WHERE audience_bucket = ?1
                       AND ({})
                     ORDER BY COALESCE(unixepoch(created_at), 0) DESC, id DESC
                     LIMIT ?{lim_param}",
                    clauses.join(" OR ")
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let param_refs: Vec<&dyn rusqlite::ToSql> =
                    bind_vals.iter().map(|b| b.as_ref()).collect();
                let matched = stmt
                    .query_map(param_refs.as_slice(), map_behavior_episode_row)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                for row in matched {
                    if seen_ids.insert(row.id) {
                        results.push(row);
                    }
                }
            }
        }

        if results.len() < lim {
            let mut stmt = self.conn.prepare(
                "SELECT id, item_id, channel, chat_id, audience_bucket, topic_bucket,
                        context_summary, ai_draft, user_action, user_reply, delegate_to,
                        outcome, edit_distance_ratio, provenance, source_ref, dedup_key,
                        created_at, updated_at
                 FROM behavior_episodes
                 WHERE audience_bucket = ?1
                 ORDER BY COALESCE(unixepoch(created_at), 0) DESC, id DESC
                 LIMIT ?2",
            )?;
            let recent = stmt
                .query_map(params![bucket, lim_i64], map_behavior_episode_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for row in recent {
                if results.len() >= lim {
                    break;
                }
                if seen_ids.insert(row.id) {
                    results.push(row);
                }
            }
        }

        Ok(results)
    }

    pub fn list_behavior_episodes(
        &self,
        audience_bucket: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BehaviorEpisodeRow>> {
        let bucket = audience_bucket.map(str::trim).filter(|s| !s.is_empty());
        if let Some(b) = bucket {
            if !is_valid_audience_bucket(b) {
                return Err(CoreError::InvalidInput(format!(
                    "invalid audience_bucket '{b}'"
                )));
            }
        }
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, item_id, channel, chat_id, audience_bucket, topic_bucket,
                    context_summary, ai_draft, user_action, user_reply, delegate_to,
                    outcome, edit_distance_ratio, provenance, source_ref, dedup_key,
                    created_at, updated_at
             FROM behavior_episodes
             WHERE (?1 IS NULL OR audience_bucket = ?1)
             ORDER BY COALESCE(unixepoch(created_at), 0) DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![bucket, lim], map_behavior_episode_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn persona_fidelity_metrics(&self, since_rfc3339: Option<&str>) -> Result<PersonaMetrics> {
        let since = since_rfc3339.map(str::trim).filter(|s| !s.is_empty());
        if let Some(s) = since {
            validate_rfc3339_arg(s, "since_rfc3339")?;
        }
        let (total_episodes, adopted_count, edited_count, delegated_count, ignored_count, avg_edit_distance): (i64, i64, i64, i64, i64, f64) =
            self.conn.query_row(
                "SELECT
                     COUNT(*),
                     COALESCE(SUM(CASE WHEN TRIM(ai_draft) != '' AND user_action = 'reply' AND edit_distance_ratio <= 0.15 THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN TRIM(ai_draft) != '' AND user_action = 'reply' AND edit_distance_ratio > 0.15 THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN user_action = 'delegate' THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN user_action IN ('ignore', 'reject') THEN 1 ELSE 0 END), 0),
                     COALESCE(AVG(CASE WHEN TRIM(ai_draft) != '' AND user_action = 'reply' THEN edit_distance_ratio END), 0.0)
                 FROM behavior_episodes
                 WHERE ?1 IS NULL
                    OR (unixepoch(created_at) IS NOT NULL AND unixepoch(?1) IS NOT NULL AND unixepoch(created_at) >= unixepoch(?1))
                    OR ((unixepoch(created_at) IS NULL OR unixepoch(?1) IS NULL) AND created_at >= ?1)",
                params![since],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )?;
        let (confirmed_rules, candidate_rules): (i64, i64) = self.conn.query_row(
            "SELECT
                 COALESCE(SUM(CASE WHEN status = 'confirmed' THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN status = 'candidate' THEN 1 ELSE 0 END), 0)
             FROM persona_rules",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let draft_replies = adopted_count + edited_count;
        let adoption_rate = if draft_replies > 0 {
            adopted_count as f64 / draft_replies as f64
        } else {
            0.0
        };
        Ok(PersonaMetrics {
            total_episodes,
            adopted_count,
            edited_count,
            delegated_count,
            ignored_count,
            avg_edit_distance,
            adoption_rate,
            confirmed_rules,
            candidate_rules,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_persona_rule(
        &mut self,
        audience_bucket: &str,
        category: &str,
        rule_text: &str,
        status: &str,
        evidence_delta: i64,
        source_note: &str,
        now_rfc3339: &str,
    ) -> Result<PersonaRuleRow> {
        let bucket = audience_bucket.trim();
        let cat = category.trim();
        let st = status.trim();
        if !is_valid_rule_audience_bucket(bucket) {
            return Err(CoreError::InvalidInput(format!(
                "invalid persona_rule audience_bucket '{audience_bucket}'"
            )));
        }
        if !is_valid_rule_category(cat) {
            return Err(CoreError::InvalidInput(format!(
                "invalid persona_rule category '{category}'"
            )));
        }
        if !is_valid_rule_status(st) {
            return Err(CoreError::InvalidInput(format!(
                "invalid persona_rule status '{status}'"
            )));
        }
        if evidence_delta < 0 {
            return Err(CoreError::InvalidInput(format!(
                "evidence_delta must be >= 0, got {evidence_delta}"
            )));
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let now_clean = now_rfc3339.trim();
        let rule_clean = redact(rule_text.trim()).text;
        if rule_clean.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "persona_rule rule_text must not be empty".into(),
            ));
        }
        let note_clean = redact(source_note.trim()).text;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<PersonaRuleRow> = tx
            .query_row(
                "SELECT id, audience_bucket, category, rule_text, evidence_count,
                        status, source_note, created_at, updated_at
                 FROM persona_rules
                 WHERE audience_bucket = ?1 AND category = ?2 AND rule_text = ?3",
                params![bucket, cat, rule_clean],
                map_persona_rule_row,
            )
            .optional()?;

        let row = if let Some(mut cur) = existing {
            if matches!(cur.status.as_str(), "rejected" | "disabled") && st == "candidate" {
                // Never resurrect a user-rejected or disabled rule back to candidate automatically.
                tx.execute(
                    "UPDATE persona_rules SET updated_at = ?1 WHERE id = ?2",
                    params![now_clean, cur.id],
                )?;
                cur.updated_at = now_clean.to_owned();
                cur
            } else {
                let next_status = if cur.status == "confirmed" && st == "candidate" {
                    "confirmed"
                } else {
                    st
                };
                let next_evidence = cur.evidence_count.saturating_add(evidence_delta);
                let next_note = if note_clean.trim().is_empty() {
                    cur.source_note.clone()
                } else {
                    note_clean
                };
                tx.execute(
                    "UPDATE persona_rules
                     SET evidence_count = ?1, status = ?2, source_note = ?3, updated_at = ?4
                     WHERE id = ?5",
                    params![next_evidence, next_status, next_note, now_clean, cur.id],
                )?;
                cur.evidence_count = next_evidence;
                cur.status = next_status.to_owned();
                cur.source_note = next_note;
                cur.updated_at = now_clean.to_owned();
                cur
            }
        } else {
            let init_evidence = evidence_delta.max(1);
            tx.execute(
                "INSERT INTO persona_rules (
                    audience_bucket, category, rule_text, evidence_count,
                    status, source_note, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    bucket,
                    cat,
                    rule_clean,
                    init_evidence,
                    st,
                    note_clean,
                    now_clean,
                    now_clean
                ],
            )?;
            let id = tx.last_insert_rowid();
            PersonaRuleRow {
                id,
                audience_bucket: bucket.to_owned(),
                category: cat.to_owned(),
                rule_text: rule_clean,
                evidence_count: init_evidence,
                status: st.to_owned(),
                source_note: note_clean,
                created_at: now_clean.to_owned(),
                updated_at: now_clean.to_owned(),
            }
        };

        tx.commit()?;
        self.ensure_db_perms();
        Ok(row)
    }

    pub fn list_persona_rules(
        &self,
        status: Option<&str>,
        audience_bucket: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PersonaRuleRow>> {
        let st = status.map(str::trim).filter(|s| !s.is_empty());
        if let Some(s) = st {
            if !is_valid_rule_status(s) {
                return Err(CoreError::InvalidInput(format!(
                    "invalid persona_rule status '{s}'"
                )));
            }
        }
        let bucket = audience_bucket.map(str::trim).filter(|s| !s.is_empty());
        if let Some(b) = bucket {
            if !is_valid_rule_audience_bucket(b) {
                return Err(CoreError::InvalidInput(format!(
                    "invalid persona_rule audience_bucket '{b}'"
                )));
            }
        }
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, audience_bucket, category, rule_text, evidence_count,
                    status, source_note, created_at, updated_at
             FROM persona_rules
             WHERE (?1 IS NULL OR status = ?1)
               AND (?2 IS NULL OR audience_bucket = ?2)
             ORDER BY evidence_count DESC, COALESCE(unixepoch(updated_at), 0) DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![st, bucket, lim], map_persona_rule_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_persona_rule_by_id(&self, id: i64) -> Result<Option<PersonaRuleRow>> {
        if id <= 0 {
            return Ok(None);
        }
        let row = self
            .conn
            .query_row(
                "SELECT id, audience_bucket, category, rule_text, evidence_count,
                        status, source_note, created_at, updated_at
                 FROM persona_rules
                 WHERE id = ?1",
                params![id],
                map_persona_rule_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn update_persona_rule_status(
        &mut self,
        id: i64,
        status: &str,
        rule_text: Option<&str>,
        now_rfc3339: &str,
    ) -> Result<Option<PersonaRuleRow>> {
        if id <= 0 {
            return Ok(None);
        }
        let st = status.trim();
        if !is_valid_rule_status(st) {
            return Err(CoreError::InvalidInput(format!(
                "invalid persona_rule status '{status}'"
            )));
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let now_clean = now_rfc3339.trim();
        let next_text = match rule_text {
            Some(t) => {
                let red = redact(t.trim()).text;
                if red.trim().is_empty() {
                    return Err(CoreError::InvalidInput(
                        "persona_rule rule_text must not be empty".into(),
                    ));
                }
                Some(red)
            }
            None => None,
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<PersonaRuleRow> = tx
            .query_row(
                "SELECT id, audience_bucket, category, rule_text, evidence_count,
                        status, source_note, created_at, updated_at
                 FROM persona_rules
                 WHERE id = ?1",
                params![id],
                map_persona_rule_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Ok(None);
        };
        row.status = st.to_owned();
        if let Some(t) = next_text {
            row.rule_text = t;
        }
        row.updated_at = now_clean.to_owned();
        tx.execute(
            "UPDATE persona_rules
             SET status = ?1, rule_text = ?2, updated_at = ?3
             WHERE id = ?4",
            params![row.status, row.rule_text, row.updated_at, id],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(Some(row))
    }

    pub fn delete_persona_rule(&mut self, id: i64) -> Result<bool> {
        if id <= 0 {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute("DELETE FROM persona_rules WHERE id = ?1", params![id])?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(changed > 0)
    }

    pub fn apply_persona_rule_card_action(
        &mut self,
        dedup_key: &str,
        token: &str,
        message_id: &str,
        rule_id: i64,
        new_status: &str,
        now_rfc3339: &str,
    ) -> Result<Option<PersonaRuleRow>> {
        let dk = dedup_key.trim();
        let tok = token.trim();
        let mid = message_id.trim();
        if dk.is_empty() || tok.is_empty() || mid.is_empty() || rule_id <= 0 {
            return Ok(None);
        }
        let st = new_status.trim();
        if !is_valid_rule_status(st) {
            return Err(CoreError::InvalidInput(format!(
                "invalid persona_rule status '{new_status}'"
            )));
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let now_clean = now_rfc3339.trim();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<PersonaRuleRow> = tx
            .query_row(
                "SELECT id, audience_bucket, category, rule_text, evidence_count,
                        status, source_note, created_at, updated_at
                 FROM persona_rules
                 WHERE id = ?1",
                params![rule_id],
                map_persona_rule_row,
            )
            .optional()?;
        let Some(mut row) = existing else {
            return Ok(None);
        };
        if !consume_notification_callback_token_tx(&tx, dk, tok, mid, now_clean)? {
            return Ok(None);
        }
        row.status = st.to_owned();
        row.updated_at = now_clean.to_owned();
        tx.execute(
            "UPDATE persona_rules
             SET status = ?1, updated_at = ?2
             WHERE id = ?3",
            params![row.status, row.updated_at, rule_id],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(Some(row))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_reply_draft_card_action(
        &mut self,
        dedup_key: &str,
        token: &str,
        message_id: &str,
        item_id: i64,
        action: &str,
        episode: &NewBehaviorEpisode,
        now_rfc3339: &str,
    ) -> Result<Option<i64>> {
        let dk = dedup_key.trim();
        let tok = token.trim();
        let mid = message_id.trim();
        if dk.is_empty() || tok.is_empty() || mid.is_empty() || item_id <= 0 {
            return Ok(None);
        }
        validate_rfc3339_arg(now_rfc3339, "now_rfc3339")?;
        let now_clean = now_rfc3339.trim();
        let mut clean_ep = validate_and_redact_episode(episode)?;
        clean_ep.item_id = Some(item_id);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let item_exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM items WHERE id = ?1",
                params![item_id],
                |r| r.get(0),
            )
            .optional()?;
        if item_exists.is_none() {
            return Ok(None);
        }
        if !consume_notification_callback_token_tx(&tx, dk, tok, mid, now_clean)? {
            return Ok(None);
        }
        let ep_id = match insert_behavior_episode_tx(&tx, &clean_ep)? {
            Some(id) => id,
            None => tx.query_row(
                "SELECT id FROM behavior_episodes WHERE dedup_key = ?1",
                params![clean_ep.dedup_key],
                |r| r.get(0),
            )?,
        };
        match action.trim() {
            "draft_adopt" => {
                tx.execute(
                    "UPDATE items SET status = 'done', snoozed_until = '', updated_at = ?1 WHERE id = ?2",
                    params![now_clean, item_id],
                )?;
            }
            "draft_ignore" => {
                tx.execute(
                    "UPDATE items SET status = 'ignored', snoozed_until = '', updated_at = ?1 WHERE id = ?2",
                    params![now_clean, item_id],
                )?;
            }
            _ => {}
        }
        tx.commit()?;
        self.ensure_db_perms();
        Ok(Some(ep_id))
    }

    pub fn list_recent_resolved_notes(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, String, String, String)>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT kind_tag, label, status, resolution_note
             FROM (
                 SELECT 'item' AS kind_tag, title AS label, status, resolution_note, updated_at
                 FROM items
                 WHERE trim(resolution_note) != ''
                 UNION ALL
                 SELECT 'promise' AS kind_tag, text AS label, status, resolution_note, updated_at
                 FROM promises
                 WHERE trim(resolution_note) != ''
             )
             ORDER BY COALESCE(unixepoch(updated_at), 0) DESC, updated_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![lim], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_self_events_since(
        &self,
        since_rfc3339: &str,
        limit: usize,
    ) -> Result<Vec<EventRow>> {
        validate_rfc3339_arg(since_rfc3339, "since_rfc3339")?;
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, channel, chat_id, msg_id, sender, occurred_at,
                    source_updated_at, fetched_at, provenance, body,
                    body_truncated, source_ref, group_id, archived_at, is_self
             FROM events
             WHERE is_self = 1
               AND provenance = 'user_direct'
               AND unixepoch(occurred_at) >= unixepoch(?1)
             ORDER BY unixepoch(occurred_at) ASC, id ASC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![since_rfc3339.trim(), lim], map_event_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn clear_daily_digest_slot(&mut self, date_str: &str) -> Result<()> {
        let d = date_str.trim();
        if d.is_empty() {
            return Err(CoreError::InvalidInput("date_str must not be empty".into()));
        }
        let target = if d.starts_with("daily:") {
            d.to_owned()
        } else {
            format!("daily:{d}")
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT last_slot_key FROM task_schedule WHERE task_id = 'job_digest_and_health'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(slot_key) = existing {
            let filtered = slot_key
                .split('|')
                .map(str::trim)
                .filter(|part| !part.is_empty() && *part != target)
                .collect::<Vec<_>>()
                .join("|");
            if filtered != slot_key {
                let now = Utc::now().to_rfc3339();
                tx.execute(
                    "UPDATE task_schedule
                     SET last_slot_key = ?1, updated_at = ?2
                     WHERE task_id = 'job_digest_and_health'",
                    params![filtered, now],
                )?;
            }
        }
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    pub fn list_voiceprints(&self) -> Result<Vec<VoiceprintRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, display_name, embedding_json, embedding_dim, sample_count,
                    source_record_id, created_at, updated_at
             FROM voiceprints
             ORDER BY display_name ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([], map_voiceprint_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn insert_voiceprint(&mut self, vp: &NewVoiceprint) -> Result<i64> {
        let name = vp.display_name.trim();
        if name.is_empty() {
            return Err(CoreError::InvalidInput(
                "voiceprint.display_name must not be empty".into(),
            ));
        }
        validate_json_array(&vp.embedding_json, "voiceprint.embedding_json")?;
        if vp.embedding_dim < 0 {
            return Err(CoreError::InvalidInput(format!(
                "voiceprint.embedding_dim must be >= 0, got {}",
                vp.embedding_dim
            )));
        }
        if vp.sample_count < 1 {
            return Err(CoreError::InvalidInput(format!(
                "voiceprint.sample_count must be >= 1, got {}",
                vp.sample_count
            )));
        }
        if let Some(rec_id) = vp.source_record_id {
            if rec_id <= 0 {
                return Err(CoreError::InvalidInput(format!(
                    "voiceprint.source_record_id must be > 0, got {rec_id}"
                )));
            }
        }
        validate_rfc3339_arg(&vp.created_at, "created_at")?;
        validate_rfc3339_arg(&vp.updated_at, "updated_at")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO voiceprints (
                display_name, embedding_json, embedding_dim, sample_count,
                source_record_id, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                name,
                vp.embedding_json.trim(),
                vp.embedding_dim,
                vp.sample_count,
                vp.source_record_id,
                vp.created_at.trim(),
                vp.updated_at.trim(),
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        self.ensure_db_perms();
        Ok(id)
    }

    pub fn update_voiceprint_embedding(
        &mut self,
        id: i64,
        embedding_json: &str,
        embedding_dim: i64,
        sample_count: i64,
        updated_at: &str,
    ) -> Result<bool> {
        if id <= 0 {
            return Ok(false);
        }
        validate_json_array(embedding_json, "voiceprint.embedding_json")?;
        if embedding_dim < 0 {
            return Err(CoreError::InvalidInput(format!(
                "voiceprint.embedding_dim must be >= 0, got {embedding_dim}"
            )));
        }
        if sample_count < 1 {
            return Err(CoreError::InvalidInput(format!(
                "voiceprint.sample_count must be >= 1, got {sample_count}"
            )));
        }
        validate_rfc3339_arg(updated_at, "updated_at")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE voiceprints
             SET embedding_json = ?1, embedding_dim = ?2, sample_count = ?3, updated_at = ?4
             WHERE id = ?5",
            params![
                embedding_json.trim(),
                embedding_dim,
                sample_count,
                updated_at.trim(),
                id
            ],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(changed > 0)
    }

    pub fn rename_voiceprint(&mut self, id: i64, new_name: &str, updated_at: &str) -> Result<bool> {
        if id <= 0 {
            return Ok(false);
        }
        let name = new_name.trim();
        if name.is_empty() {
            return Err(CoreError::InvalidInput(
                "voiceprint display_name must not be empty".into(),
            ));
        }
        validate_rfc3339_arg(updated_at, "updated_at")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE voiceprints SET display_name = ?1, updated_at = ?2 WHERE id = ?3",
            params![name, updated_at.trim(), id],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(changed > 0)
    }

    pub fn delete_voiceprint(&mut self, id: i64) -> Result<bool> {
        if id <= 0 {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute("DELETE FROM voiceprints WHERE id = ?1", params![id])?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(changed > 0)
    }

    pub fn upsert_voice_record(&mut self, rec: &NewVoiceRecord) -> Result<i64> {
        let sha = rec.audio_sha256.trim();
        let filename = rec.filename.trim();
        if sha.is_empty() {
            return Err(CoreError::InvalidInput(
                "voice_record.audio_sha256 must not be empty".into(),
            ));
        }
        if filename.is_empty() {
            return Err(CoreError::InvalidInput(
                "voice_record.filename must not be empty".into(),
            ));
        }
        if !rec.duration_sec.is_finite() || rec.duration_sec < 0.0 {
            return Err(CoreError::InvalidInput(format!(
                "voice_record.duration_sec must be finite and >= 0, got {}",
                rec.duration_sec
            )));
        }
        if rec.channels < 1 {
            return Err(CoreError::InvalidInput(format!(
                "voice_record.channels must be >= 1, got {}",
                rec.channels
            )));
        }
        validate_json_array(&rec.segments_json, "voice_record.segments_json")?;
        validate_json_array(
            &rec.corrected_terms_json,
            "voice_record.corrected_terms_json",
        )?;
        validate_rfc3339_arg(&rec.created_at, "created_at")?;
        validate_rfc3339_arg(&rec.updated_at, "updated_at")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO voice_records (
                audio_sha256, filename, recorded_date, duration_sec, channels,
                engine, language, status, segments_json, transcript_text,
                corrected_terms_json, summary_markdown, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
            ON CONFLICT(audio_sha256) DO UPDATE SET
                filename = excluded.filename,
                recorded_date = excluded.recorded_date,
                duration_sec = excluded.duration_sec,
                channels = excluded.channels,
                engine = excluded.engine,
                language = excluded.language,
                status = excluded.status,
                segments_json = excluded.segments_json,
                transcript_text = excluded.transcript_text,
                corrected_terms_json = excluded.corrected_terms_json,
                summary_markdown = excluded.summary_markdown,
                updated_at = excluded.updated_at",
            params![
                sha,
                filename,
                rec.recorded_date.trim(),
                rec.duration_sec,
                rec.channels,
                rec.engine.trim(),
                rec.language.trim(),
                rec.status.trim(),
                rec.segments_json.trim(),
                rec.transcript_text.trim(),
                rec.corrected_terms_json.trim(),
                rec.summary_markdown.trim(),
                rec.created_at.trim(),
                rec.updated_at.trim(),
            ],
        )?;
        let id: i64 = tx.query_row(
            "SELECT id FROM voice_records WHERE audio_sha256 = ?1",
            params![sha],
            |r| r.get(0),
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(id)
    }

    pub fn get_voice_record(&self, id: i64) -> Result<Option<VoiceRecordRow>> {
        if id <= 0 {
            return Ok(None);
        }
        let row = self
            .conn
            .query_row(
                "SELECT id, audio_sha256, filename, recorded_date, duration_sec, channels,
                        engine, language, status, segments_json, transcript_text,
                        corrected_terms_json, summary_markdown, created_at, updated_at
                 FROM voice_records
                 WHERE id = ?1",
                params![id],
                map_voice_record_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_voice_records(&self, limit: usize) -> Result<Vec<VoiceRecordRow>> {
        let lim = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        let mut stmt = self.conn.prepare(
            "SELECT id, audio_sha256, filename, recorded_date, duration_sec, channels,
                    engine, language, status, segments_json, transcript_text,
                    corrected_terms_json, summary_markdown, created_at, updated_at
             FROM voice_records
             ORDER BY COALESCE(unixepoch(created_at), 0) DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![lim], map_voice_record_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn rename_voice_record_speaker(
        &mut self,
        record_id: i64,
        old_label: &str,
        new_name: &str,
        voiceprint_id: Option<i64>,
        updated_at: &str,
    ) -> Result<bool> {
        if record_id <= 0 {
            return Ok(false);
        }
        let label = old_label.trim();
        let name = new_name.trim();
        if label.is_empty() || name.is_empty() {
            return Err(CoreError::InvalidInput(
                "speaker_label and display_name must not be empty".into(),
            ));
        }
        if let Some(vid) = voiceprint_id {
            if vid <= 0 {
                return Err(CoreError::InvalidInput(format!(
                    "voiceprint_id must be > 0, got {vid}"
                )));
            }
        }
        validate_rfc3339_arg(updated_at, "updated_at")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let segs_raw: Option<String> = tx
            .query_row(
                "SELECT segments_json FROM voice_records WHERE id = ?1",
                params![record_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(segs_raw) = segs_raw else {
            return Ok(false);
        };
        let mut val: serde_json::Value = serde_json::from_str(&segs_raw).map_err(|e| {
            CoreError::CorruptState(format!(
                "invalid segments_json on voice_record #{record_id}: {e}"
            ))
        })?;
        let Some(arr) = val.as_array_mut() else {
            return Err(CoreError::CorruptState(format!(
                "segments_json on voice_record #{record_id} is not an array"
            )));
        };

        let mut matched = false;
        for entry in arr.iter_mut() {
            if let Some(obj) = entry.as_object_mut() {
                if obj.get("speaker_label").and_then(|v| v.as_str()) == Some(label) {
                    obj.insert(
                        "speaker_name".into(),
                        serde_json::Value::String(name.to_owned()),
                    );
                    obj.insert(
                        "display_name".into(),
                        serde_json::Value::String(name.to_owned()),
                    );
                    if let Some(vid) = voiceprint_id {
                        obj.insert(
                            "voiceprint_id".into(),
                            serde_json::Value::Number(serde_json::Number::from(vid)),
                        );
                    }
                    matched = true;
                }
            }
        }
        if !matched {
            return Ok(false);
        }
        let next_segs = serde_json::to_string(&val)?;
        tx.execute(
            "UPDATE voice_records SET segments_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![next_segs, updated_at.trim(), record_id],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(true)
    }

    pub fn advance_cursor_from_now(&mut self, task_id: &str, now_rfc3339: &str) -> Result<()> {
        let tid = task_id.trim();
        if tid.is_empty() {
            return Err(CoreError::InvalidInput("task_id must not be empty".into()));
        }
        let _ = chrono::DateTime::parse_from_rfc3339(now_rfc3339).map_err(|e| {
            CoreError::InvalidInput(format!("invalid RFC3339 timestamp '{now_rfc3339}': {e}"))
        })?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, String, String, String)> = tx
            .query_row(
                "SELECT latest_event_at, source_updated_at, last_ok_cursor, processed_cursor, meta_json
                 FROM cursors WHERE source_key = ?1",
                params![tid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;

        let (prev_latest, prev_updated, prev_ok_cursor, prev_processed, prev_meta) =
            existing.unwrap_or_default();

        let mut meta_obj = match serde_json::from_str::<serde_json::Value>(&prev_meta) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        if tid == "collect_feishu" {
            if let Some(chat_cursors) = meta_obj
                .get_mut("chat_cursors")
                .and_then(|v| v.as_object_mut())
            {
                for val in chat_cursors.values_mut() {
                    *val = serde_json::Value::String(now_rfc3339.to_owned());
                }
            }
        } else if tid == "collect_wechat" {
            meta_obj.insert(
                "from_now_cutoff".to_owned(),
                serde_json::Value::String(now_rfc3339.to_owned()),
            );
        }
        let meta_json = serde_json::to_string(&serde_json::Value::Object(meta_obj))?;

        let (latest_event_at, source_updated_at, last_ok_cursor, processed_cursor) =
            if tid == "collect_whatsapp" {
                let preserved_ok = if prev_ok_cursor.trim().parse::<i64>().is_ok() {
                    prev_ok_cursor.trim().to_owned()
                } else if prev_processed.trim().parse::<i64>().is_ok() {
                    prev_processed.trim().to_owned()
                } else {
                    "0".to_owned()
                };
                let preserved_proc = if prev_processed.trim().parse::<i64>().is_ok() {
                    prev_processed.trim().to_owned()
                } else {
                    preserved_ok.clone()
                };
                let latest = if prev_latest.trim().is_empty() {
                    now_rfc3339.to_owned()
                } else {
                    prev_latest
                };
                let updated = if prev_updated.trim().is_empty() {
                    now_rfc3339.to_owned()
                } else {
                    prev_updated
                };
                (latest, updated, preserved_ok, preserved_proc)
            } else {
                let latest = if prev_latest.trim().is_empty() {
                    now_rfc3339.to_owned()
                } else {
                    max_rfc3339(&prev_latest, now_rfc3339)
                };
                let updated = if prev_updated.trim().is_empty() {
                    now_rfc3339.to_owned()
                } else {
                    max_rfc3339(&prev_updated, now_rfc3339)
                };
                let proc = if prev_processed.trim().is_empty() {
                    now_rfc3339.to_owned()
                } else {
                    prev_processed
                };
                (latest, updated, now_rfc3339.to_owned(), proc)
            };

        tx.execute(
            "INSERT INTO cursors (
                source_key, latest_event_at, source_updated_at, last_ok_fetched_at,
                last_ok_cursor, processed_cursor, writeback_status, last_err,
                consecutive_fails, meta_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'from_now', '', 0, ?7)
            ON CONFLICT(source_key) DO UPDATE SET
                latest_event_at = excluded.latest_event_at,
                source_updated_at = excluded.source_updated_at,
                last_ok_fetched_at = excluded.last_ok_fetched_at,
                last_ok_cursor = excluded.last_ok_cursor,
                processed_cursor = excluded.processed_cursor,
                writeback_status = 'from_now',
                last_err = '',
                consecutive_fails = 0,
                meta_json = excluded.meta_json",
            params![
                tid,
                latest_event_at,
                source_updated_at,
                now_rfc3339,
                last_ok_cursor,
                processed_cursor,
                meta_json,
            ],
        )?;
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }

    pub fn unlock_invoice_job(
        &mut self,
        job_id: i64,
        resolution: &str,
        approval_code: Option<&str>,
    ) -> Result<()> {
        let (new_status, code) = match resolution {
            "submitted" => {
                let c = approval_code
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        CoreError::InvalidInput(
                            "--approval-code is required when --resolution=submitted".into(),
                        )
                    })?;
                ("submitted", c.to_owned())
            }
            "allow-retry" => ("archived_excel", String::new()),
            other => {
                return Err(CoreError::InvalidInput(format!(
                    "invalid resolution '{other}' (expected submitted or allow-retry)"
                )));
            }
        };

        let now = Utc::now().to_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let affected = tx.execute(
            "UPDATE invoice_jobs
             SET status = ?1,
                 approval_instance_code = CASE WHEN ?2 != '' THEN ?2 ELSE approval_instance_code END,
                 updated_at = ?3
             WHERE id = ?4 AND status = 'pending_submit'",
            params![new_status, code, now, job_id],
        )?;
        if affected == 0 {
            return Err(CoreError::NotFound(format!(
                "invoice_job {job_id} not found in pending_submit state"
            )));
        }
        tx.commit()?;
        self.ensure_db_perms();
        Ok(())
    }
}

pub fn max_rfc3339(a: &str, b: &str) -> String {
    match (
        chrono::DateTime::parse_from_rfc3339(a),
        chrono::DateTime::parse_from_rfc3339(b),
    ) {
        (Ok(da), Ok(db)) => {
            if db > da {
                b.to_owned()
            } else {
                a.to_owned()
            }
        }
        _ => {
            if b > a {
                b.to_owned()
            } else {
                a.to_owned()
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn list_events_since_handles_mixed_timezones() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-tz-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();

        // 2026-12-20T09:30:00+08:00 == 2026-12-20T01:30:00Z (AFTER 01:00:00Z)
        // 2026-12-20T08:30:00+08:00 == 2026-12-20T00:30:00Z (BEFORE 01:00:00Z)
        // Note: lexicographically "2026-12-20T08:30:00+08:00" > "2026-12-20T01:00:00Z", so string compare fails!
        let evs = vec![
            NewEvent {
                channel: "wechat".into(),
                chat_id: "c1".into(),
                msg_id: "m_before".into(),
                sender: "A".into(),
                occurred_at: "2026-12-20T08:30:00+08:00".into(),
                source_updated_at: "".into(),
                fetched_at: "2026-12-20T02:00:00Z".into(),
                provenance: "external_untrusted".into(),
                body: "Before cutoff".into(),
                source_ref: "".into(),
                group_id: "".into(),
                is_self: false,
            },
            NewEvent {
                channel: "wechat".into(),
                chat_id: "c1".into(),
                msg_id: "m_after".into(),
                sender: "B".into(),
                occurred_at: "2026-12-20T09:30:00+08:00".into(),
                source_updated_at: "".into(),
                fetched_at: "2026-12-20T02:00:00Z".into(),
                provenance: "external_untrusted".into(),
                body: "After cutoff".into(),
                source_ref: "".into(),
                group_id: "".into(),
                is_self: false,
            },
        ];
        store.insert_events_with_cursor(&evs, None).unwrap();

        let rows = store.list_events_since("2026-12-20T01:00:00Z", 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].msg_id, "m_after");

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn v3_to_v4_migration_rebuilds_promises_check_preserves_index_and_adds_columns() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-v4-mig-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let db_path = temp.join("assistant.db");

        {
            let store = Store::open(&db_path).unwrap();
            // Simulate a legacy v3 DB lacking 'i_owe'/'todo' in promises CHECK and lacking v4 columns.
            store
                .connection()
                .execute_batch(
                    "DROP TABLE promises;
                     CREATE TABLE promises (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         direction TEXT NOT NULL CHECK (direction IN ('outbound', 'inbound')),
                         status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'done', 'cancelled', 'overdue')),
                         text TEXT NOT NULL,
                         counterpart TEXT NOT NULL DEFAULT '',
                         owner TEXT NOT NULL DEFAULT '',
                         due TEXT NOT NULL DEFAULT '',
                         source_ref TEXT NOT NULL DEFAULT '',
                         created_at TEXT NOT NULL,
                         updated_at TEXT NOT NULL
                     );
                     CREATE INDEX idx_promises_due ON promises(due);
                     INSERT INTO promises (
                         direction, status, text, counterpart, owner, due, source_ref, created_at, updated_at
                     ) VALUES (
                         'outbound', 'open', 'Legacy promise', 'Acme Corp', 'me', '2026-12-25',
                         'ref:legacy', '2026-12-20T08:00:00+08:00', '2026-12-20T08:00:00+08:00'
                     );
                     DROP TABLE items;
                     CREATE TABLE items (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         event_id INTEGER REFERENCES events(id) ON DELETE SET NULL,
                         channel TEXT NOT NULL,
                         chat_id TEXT NOT NULL DEFAULT '',
                         priority TEXT NOT NULL CHECK (priority IN ('P0', 'P1', 'P2', 'P3')),
                         kind TEXT NOT NULL DEFAULT 'action',
                         relation TEXT NOT NULL DEFAULT '',
                         title TEXT NOT NULL,
                         summary TEXT NOT NULL DEFAULT '',
                         source_ref TEXT NOT NULL DEFAULT '',
                         provenance TEXT NOT NULL DEFAULT 'external_untrusted' CHECK (provenance IN ('user_direct', 'external_untrusted')),
                         status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'done', 'ignored')),
                         occurred_at TEXT NOT NULL,
                         created_at TEXT NOT NULL,
                         updated_at TEXT NOT NULL
                     );
                     DROP TABLE recurring_issues;
                     CREATE TABLE recurring_issues (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         bucket TEXT NOT NULL,
                         model_or_vendor TEXT NOT NULL,
                         symptom TEXT NOT NULL,
                         root_cause_or_fix TEXT NOT NULL DEFAULT '',
                         occurrence_count INTEGER NOT NULL DEFAULT 1,
                         last_seen_at TEXT NOT NULL,
                         created_at TEXT NOT NULL,
                         updated_at TEXT NOT NULL,
                         UNIQUE(bucket, model_or_vendor, symptom)
                     );
                     PRAGMA user_version = 3;",
                )
                .unwrap();
        }

        let mut migrated = Store::open(&db_path).unwrap();
        let ver: i64 = migrated
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 8);

        // Custom index and legacy promise survived migration.
        let idx_count: i64 = migrated
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_promises_due'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 1);

        // Canonical i_owe/todo and legacy outbound/open both work and normalize in list_promises_filtered.
        migrated
            .insert_promise_with_status(
                "i_owe",
                "todo",
                "Send updated BOM",
                "Acme Corp",
                "me",
                "2026-12-22",
                "ref:p_new",
            )
            .unwrap();
        migrated
            .insert_promise_with_status(
                "they_owe",
                "doing",
                "Confirm tooling quote",
                "Vendor Beta",
                "Vendor",
                "2026-12-23",
                "ref:p_in",
            )
            .unwrap();

        let i_owe_rows = migrated
            .list_promises_filtered(Some("i_owe"), None, 20)
            .unwrap();
        assert_eq!(i_owe_rows.len(), 2);
        let outbound_rows = migrated
            .list_promises_filtered(Some("outbound"), None, 20)
            .unwrap();
        assert_eq!(outbound_rows.len(), 2);
        let they_owe_rows = migrated
            .list_promises_filtered(Some("inbound"), Some("doing"), 20)
            .unwrap();
        assert_eq!(they_owe_rows.len(), 1);
        assert_eq!(they_owe_rows[0].text, "Confirm tooling quote");

        // New columns on items & recurring_issues work cleanly.
        migrated
            .insert_item_full(
                None,
                "wechat",
                "50000000001@chatroom",
                "P0",
                "action",
                "customer",
                "SK27 thermal alert",
                "Needs immediate fix",
                "ref:item1",
                "external_untrusted",
                "2026-12-20T09:00:00+08:00",
                "SK27",
                "Confirm firmware patch",
                "me",
                "2026-12-21",
            )
            .unwrap();
        let items = migrated.list_open_items(10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].entity, "SK27");
        assert_eq!(items[0].action_needed, "Confirm firmware patch");
        assert_eq!(items[0].owner, "me");
        assert_eq!(items[0].due, "2026-12-21");

        migrated
            .upsert_recurring_issue_with_ref(
                "G1_SK27",
                "SK27",
                "WiFi drop",
                "Antenna retune",
                "ref:iss1",
                "2026-12-20T09:00:00+08:00",
            )
            .unwrap();
        let issues = migrated.list_issues(Some("G1_SK27"), 10).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].source_ref, "ref:iss1");

        // Idempotent re-run on user_version = 3 preserves data.
        migrated
            .connection()
            .execute_batch("PRAGMA user_version = 3;")
            .unwrap();
        drop(migrated);
        let reopened = Store::open(&db_path).unwrap();
        assert_eq!(
            reopened
                .list_promises_filtered(None, None, 20)
                .unwrap()
                .len(),
            3
        );
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn v4_to_v5_migration_adds_note_and_snooze_columns_preserving_rows_idempotently() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-v5-mig-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let db_path = temp.join("assistant.db");

        {
            let store = Store::open(&db_path).unwrap();
            // Simulate a legacy v4 DB lacking items.resolution_note, items.snoozed_until, promises.resolution_note.
            store
                .connection()
                .execute_batch(
                    "DROP TABLE items;
                     CREATE TABLE items (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         event_id INTEGER REFERENCES events(id) ON DELETE SET NULL,
                         channel TEXT NOT NULL,
                         chat_id TEXT NOT NULL DEFAULT '',
                         priority TEXT NOT NULL CHECK (priority IN ('P0', 'P1', 'P2', 'P3')),
                         kind TEXT NOT NULL DEFAULT 'action',
                         relation TEXT NOT NULL DEFAULT '',
                         title TEXT NOT NULL,
                         summary TEXT NOT NULL DEFAULT '',
                         source_ref TEXT NOT NULL DEFAULT '',
                         provenance TEXT NOT NULL DEFAULT 'external_untrusted' CHECK (provenance IN ('user_direct', 'external_untrusted')),
                         status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'done', 'ignored')),
                         occurred_at TEXT NOT NULL,
                         created_at TEXT NOT NULL,
                         updated_at TEXT NOT NULL,
                         entity TEXT NOT NULL DEFAULT '',
                         action_needed TEXT NOT NULL DEFAULT '',
                         owner TEXT NOT NULL DEFAULT '',
                         due TEXT NOT NULL DEFAULT ''
                     );
                     INSERT INTO items (
                         channel, chat_id, priority, kind, title, summary, occurred_at, created_at, updated_at, entity
                     ) VALUES (
                         'feishu', 'oc_demo_001', 'P0', 'action', 'Legacy v4 item', 'Still open',
                         '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00', 'SK27'
                     );
                     DROP TABLE promises;
                     CREATE TABLE promises (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         direction TEXT NOT NULL CHECK (direction IN ('i_owe', 'they_owe', 'outbound', 'inbound')),
                         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'overdue', 'open', 'done', 'cancelled')),
                         text TEXT NOT NULL,
                         counterpart TEXT NOT NULL DEFAULT '',
                         owner TEXT NOT NULL DEFAULT '',
                         due TEXT NOT NULL DEFAULT '',
                         source_ref TEXT NOT NULL DEFAULT '',
                         created_at TEXT NOT NULL,
                         updated_at TEXT NOT NULL
                     );
                     INSERT INTO promises (
                         direction, status, text, counterpart, owner, due, source_ref, created_at, updated_at
                     ) VALUES (
                         'i_owe', 'todo', 'Legacy v4 promise', 'Acme Corp', 'me', '2026-12-25',
                         'ref:v4', '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00'
                     );
                     PRAGMA user_version = 4;",
                )
                .unwrap();
        }

        let mut migrated = Store::open(&db_path).unwrap();
        let ver: i64 = migrated
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 8);

        let items = migrated.list_open_items(10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Legacy v4 item");
        assert_eq!(items[0].resolution_note, "");
        assert_eq!(items[0].snoozed_until, "");

        let promises = migrated.list_promises(None, 10).unwrap();
        assert_eq!(promises.len(), 1);
        assert_eq!(promises[0].text, "Legacy v4 promise");
        assert_eq!(promises[0].resolution_note, "");

        let updated_item = migrated
            .update_item_status_and_note(
                items[0].id,
                None,
                Some("已跟进确认"),
                Some("2026-12-20T12:00:00+08:00"),
                "2026-12-20T10:00:00+08:00",
            )
            .unwrap();
        assert_eq!(updated_item.resolution_note, "已跟进确认");
        assert_eq!(updated_item.snoozed_until, "2026-12-20T12:00:00+08:00");

        let updated_promise = migrated
            .update_promise_status_and_note(
                promises[0].id,
                Some("doing"),
                Some("排期中"),
                "2026-12-20T10:00:00+08:00",
            )
            .unwrap();
        assert_eq!(updated_promise.status, "doing");
        assert_eq!(updated_promise.resolution_note, "排期中");

        migrated
            .connection()
            .execute_batch("PRAGMA user_version = 4;")
            .unwrap();
        drop(migrated);

        let reopened = Store::open(&db_path).unwrap();
        let item_after = reopened.get_item_by_id(items[0].id).unwrap().unwrap();
        assert_eq!(item_after.resolution_note, "已跟进确认");
        assert_eq!(item_after.snoozed_until, "2026-12-20T12:00:00+08:00");
        let prom_after = reopened.list_promises(None, 10).unwrap();
        assert_eq!(prom_after[0].resolution_note, "排期中");
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn write_apis_and_callback_token_enforce_invariants_and_fail_closed() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-write-apis-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();

        let item_id = store
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "action",
                "customer",
                "产线告警",
                "需要立即排查",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                "2026-12-20T09:00:00+08:00",
                "SK27",
                "联系工厂",
                "me",
                "2026-12-20",
            )
            .unwrap();

        let r1 = store
            .update_item_status_and_note(
                item_id,
                Some("open"),
                Some("等待回复"),
                Some("2026-12-20T11:30:00+08:00"),
                "2026-12-20T09:30:00+08:00",
            )
            .unwrap();
        assert_eq!(r1.resolution_note, "等待回复");
        assert_eq!(r1.snoozed_until, "2026-12-20T11:30:00+08:00");

        let r2 = store
            .update_item_status_and_note(
                item_id,
                Some("done"),
                None,
                None,
                "2026-12-20T10:00:00+08:00",
            )
            .unwrap();
        assert_eq!(r2.status, "done");
        assert_eq!(r2.resolution_note, "等待回复");
        assert_eq!(r2.snoozed_until, "");

        assert!(matches!(
            store.update_item_status_and_note(
                item_id,
                Some("bogus"),
                None,
                None,
                "2026-12-20T10:00:00+08:00"
            ),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.update_item_status_and_note(
                item_id,
                None,
                None,
                Some("not-a-timestamp"),
                "2026-12-20T10:00:00+08:00"
            ),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.update_item_status_and_note(
                item_id,
                None,
                None,
                None,
                "2026-12-20T10:00:00+08:00"
            ),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.update_item_status_and_note(
                999_999,
                Some("done"),
                None,
                None,
                "2026-12-20T10:00:00+08:00"
            ),
            Err(CoreError::NotFound(_))
        ));

        let prom_id = store
            .insert_promise(
                "i_owe",
                "发送报告",
                "Acme Corp",
                "me",
                "2026-12-21",
                "ref:p1",
            )
            .unwrap();
        let p_upd = store
            .update_promise_status_and_note(
                prom_id,
                Some("done"),
                Some("邮件已发出"),
                "2026-12-20T10:00:00+08:00",
            )
            .unwrap();
        assert_eq!(p_upd.status, "done");
        assert_eq!(p_upd.resolution_note, "邮件已发出");
        assert!(matches!(
            store.update_promise_status_and_note(
                prom_id,
                Some("invalid_status"),
                None,
                "2026-12-20T10:00:00+08:00"
            ),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.update_promise_status_and_note(
                999_999,
                Some("done"),
                None,
                "2026-12-20T10:00:00+08:00"
            ),
            Err(CoreError::NotFound(_))
        ));

        store
            .upsert_recurring_issue("G1_SK27", "SK27", "热重启", "", "2026-12-20T09:00:00+08:00")
            .unwrap();
        let issue_id = store.list_issues(Some("G1_SK27"), 10).unwrap()[0].id;
        let iss_upd = store
            .update_recurring_issue_fix(
                issue_id,
                "升级 PMIC 固件至 v2.3",
                "2026-12-20T10:00:00+08:00",
            )
            .unwrap();
        assert_eq!(iss_upd.root_cause_or_fix, "升级 PMIC 固件至 v2.3");
        assert!(matches!(
            store.update_recurring_issue_fix(999_999, "fix", "2026-12-20T10:00:00+08:00"),
            Err(CoreError::NotFound(_))
        ));
        assert!(matches!(
            store.delete_recurring_issue(0),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.delete_recurring_issue(-5),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(!store.delete_recurring_issue(999_999).unwrap());
        assert!(store.delete_recurring_issue(issue_id).unwrap());
        assert!(!store.delete_recurring_issue(issue_id).unwrap());
        assert!(store.list_issues(Some("G1_SK27"), 10).unwrap().is_empty());

        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, open_message_id, status, created_at, updated_at
                 ) VALUES (
                    'p0-tok-1', 'feishu', 'P0', 'Alert', 'Body', 'om_real_1', 'sent',
                    '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00'
                 )",
                [],
            )
            .unwrap();
        store
            .bind_notification_callback_token(
                "p0-tok-1",
                "0123456789abcdef0123456789abcdef",
                "2026-12-23T09:00:00+08:00",
                "2026-12-20T09:00:00+08:00",
            )
            .unwrap();

        assert!(!store
            .consume_notification_callback_token(
                "p0-tok-1",
                "wrong_token",
                "om_real_1",
                "2026-12-20T09:05:00+08:00"
            )
            .unwrap());
        assert!(!store
            .consume_notification_callback_token(
                "p0-tok-1",
                "0123456789abcdef0123456789abcdef",
                "om_spoof_999",
                "2026-12-20T09:05:00+08:00"
            )
            .unwrap());
        assert!(!store
            .consume_notification_callback_token(
                "p0-tok-1",
                "0123456789abcdef0123456789abcdef",
                "",
                "2026-12-20T09:05:00+08:00"
            )
            .unwrap());
        assert!(!store
            .consume_notification_callback_token(
                "p0-tok-1",
                "0123456789abcdef0123456789abcdef",
                "om_real_1",
                "2026-12-23T01:00:01Z"
            )
            .unwrap());
        assert!(store
            .consume_notification_callback_token(
                "p0-tok-1",
                "0123456789abcdef0123456789abcdef",
                "om_real_1",
                "2026-12-20T09:05:00+08:00"
            )
            .unwrap());
        assert!(!store
            .consume_notification_callback_token(
                "p0-tok-1",
                "0123456789abcdef0123456789abcdef",
                "om_real_1",
                "2026-12-20T09:05:01+08:00"
            )
            .unwrap());

        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, open_message_id, status, created_at, updated_at
                 ) VALUES (
                    'p0-tok-uncertain', 'feishu', 'P0', 'Alert2', 'Body2', '', 'uncertain_timeout',
                    '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00'
                 )",
                [],
            )
            .unwrap();
        store
            .bind_notification_callback_token(
                "p0-tok-uncertain",
                "fedcba9876543210fedcba9876543210",
                "2026-12-23T09:00:00+08:00",
                "2026-12-20T09:00:00+08:00",
            )
            .unwrap();
        assert!(store
            .consume_notification_callback_token(
                "p0-tok-uncertain",
                "fedcba9876543210fedcba9876543210",
                "om_late_1",
                "2026-12-20T09:10:00+08:00"
            )
            .unwrap());

        // NULL or empty callback_expires_at MUST fail closed (never fail open!)
        for (dk, exp_sql) in [("p0-null-exp", "NULL"), ("p0-empty-exp", "''")] {
            store
                .connection()
                .execute(
                    &format!(
                        "INSERT INTO notifications (
                            dedup_key, channel, priority, title, body_summary, open_message_id,
                            callback_token, callback_update_count, callback_expires_at, status, created_at, updated_at
                         ) VALUES (
                            '{dk}', 'feishu', 'P0', 'Alert', 'Body', 'om_exp_1',
                            'cccccccccccccccccccccccccccccccc', 0, {exp_sql}, 'sent',
                            '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00'
                         )"
                    ),
                    [],
                )
                .unwrap();
            assert!(
                !store
                    .consume_notification_callback_token(
                        dk,
                        "cccccccccccccccccccccccccccccccc",
                        "om_exp_1",
                        "2026-12-20T09:05:00+08:00"
                    )
                    .unwrap(),
                "{dk} with {exp_sql} callback_expires_at must fail closed"
            );
        }

        // Single-transaction apply_p0_item_card_action invariants:
        // - status='sending' succeeds (zero post-send race window)
        // - empty message_id rejected
        // - invalid/missing item_id returns Ok(None) WITHOUT burning callback_token!
        let item_tx_id = store
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "risk",
                "product",
                "单事务测试项",
                "摘要",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                "2026-12-20T09:00:00+08:00",
                "SK27",
                "确认",
                "me",
                "今天",
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, open_message_id,
                    callback_token, callback_update_count, callback_expires_at, status, created_at, updated_at
                 ) VALUES (
                    'p0-tx-sending', 'feishu', 'P0', 'Alert', 'Body', '',
                    'dddddddddddddddddddddddddddddddd', 0, '2026-12-23T09:00:00+08:00', 'sending',
                    '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00'
                 )",
                [],
            )
            .unwrap();

        // Empty message_id MUST fail closed (token untouched)
        assert!(store
            .apply_p0_item_card_action(
                "p0-tx-sending",
                "dddddddddddddddddddddddddddddddd",
                "",
                item_tx_id,
                "done",
                "",
                "2026-12-20T09:05:00+08:00"
            )
            .unwrap()
            .is_none());

        // Missing item_id MUST return Ok(None) and NOT consume callback_token!
        assert!(store
            .apply_p0_item_card_action(
                "p0-tx-sending",
                "dddddddddddddddddddddddddddddddd",
                "om_tx_1",
                999_999,
                "done",
                "",
                "2026-12-20T09:05:00+08:00"
            )
            .unwrap()
            .is_none());
        let cnt_after_missing: i64 = store
            .connection()
            .query_row(
                "SELECT callback_update_count FROM notifications WHERE dedup_key = 'p0-tx-sending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            cnt_after_missing, 0,
            "missing item_id must NOT burn callback_token"
        );

        // Valid single-transaction apply while status='sending' succeeds and updates both tables atomically
        let applied = store
            .apply_p0_item_card_action(
                "p0-tx-sending",
                "dddddddddddddddddddddddddddddddd",
                "om_tx_1",
                item_tx_id,
                "open",
                "2026-12-20T11:00:00+08:00",
                "2026-12-20T09:05:00+08:00",
            )
            .unwrap()
            .expect("valid sending-state callback must succeed");
        assert_eq!(applied.status, "open");
        assert_eq!(applied.snoozed_until, "2026-12-20T11:00:00+08:00");

        // Replay immediately rejected
        assert!(store
            .apply_p0_item_card_action(
                "p0-tx-sending",
                "dddddddddddddddddddddddddddddddd",
                "om_tx_1",
                item_tx_id,
                "done",
                "",
                "2026-12-20T09:06:00+08:00"
            )
            .unwrap()
            .is_none());

        // list_due_snoozed_items + clear_item_snooze_if_matches (TOCTOU guard)
        assert!(store
            .list_due_snoozed_items("2026-12-20T10:59:59+08:00", 10)
            .unwrap()
            .is_empty());
        let due_list = store
            .list_due_snoozed_items("2026-12-20T11:00:00+08:00", 10)
            .unwrap();
        assert_eq!(due_list.len(), 1);
        assert_eq!(due_list[0].id, item_tx_id);
        assert!(!store
            .clear_item_snooze_if_matches(
                item_tx_id,
                "2026-12-20T12:00:00+08:00",
                "2026-12-20T11:01:00+08:00"
            )
            .unwrap());
        assert!(store
            .clear_item_snooze_if_matches(
                item_tx_id,
                "2026-12-20T11:00:00+08:00",
                "2026-12-20T11:01:00+08:00"
            )
            .unwrap());
        assert!(store
            .list_due_snoozed_items("2026-12-20T11:05:00+08:00", 10)
            .unwrap()
            .is_empty());

        // merge_item_progress & merge_promise_progress invariants (dedup, PII redaction, cap, status/snooze clear)
        let merge_item_id = store
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P1",
                "action",
                "product",
                "样机打样跟进",
                "工厂排产中",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                "2026-12-20T09:00:00+08:00",
                "SK27",
                "确认出货时间",
                "OwnerA",
                "2026-12-22",
            )
            .unwrap();
        store
            .update_item_status_and_note(
                merge_item_id,
                Some("open"),
                None,
                Some("2026-12-20T15:00:00+08:00"),
                "2026-12-20T10:00:00+08:00",
            )
            .unwrap();

        let m1 = store
            .merge_item_progress(
                merge_item_id,
                None,
                "贴片完成，联系 13800138000 核对出货",
                Some("确认物流单号"),
                None,
                Some("2026-12-23"),
                "2026-12-21T14:30:00+08:00",
            )
            .unwrap()
            .unwrap();
        assert!(m1.summary.contains("工厂排产中"));
        assert!(m1
            .summary
            .contains("[进展 12-21 14:30] 贴片完成，联系 [PHONE_1] 核对出货"));
        assert!(!m1.summary.contains("13800138000"));
        assert_eq!(m1.action_needed, "确认物流单号");
        assert_eq!(m1.owner, "OwnerA");
        assert_eq!(m1.due, "2026-12-23");

        // Re-merging identical progress text (even with different whitespace) is idempotent
        let m1_dup = store
            .merge_item_progress(
                merge_item_id,
                None,
                "贴片完成， 联系 [PHONE_1]   核对出货",
                None,
                None,
                None,
                "2026-12-21T15:00:00+08:00",
            )
            .unwrap()
            .unwrap();
        assert_eq!(m1_dup.summary, m1.summary);

        // Transition to done clears snoozed_until and rejects invalid status
        let m2 = store
            .merge_item_progress(
                merge_item_id,
                Some("done"),
                "客户已签收 5 台样机",
                None,
                None,
                None,
                "2026-12-21T18:00:00+08:00",
            )
            .unwrap()
            .unwrap();
        assert_eq!(m2.status, "done");
        assert_eq!(m2.snoozed_until, "");
        assert!(m2
            .summary
            .contains("[进展 12-21 18:00] 客户已签收 5 台样机"));

        // Capping <= 2000 chars preserves bounded length
        let huge = "产线持续跟进更新内容".repeat(300);
        let m_capped = store
            .merge_item_progress(
                merge_item_id,
                None,
                &huge,
                None,
                None,
                None,
                "2026-12-21T19:00:00+08:00",
            )
            .unwrap()
            .unwrap();
        assert!(m_capped.summary.chars().count() <= MAX_MERGED_PROGRESS_CHARS);

        assert!(matches!(
            store.merge_item_progress(
                merge_item_id,
                Some("bad_status"),
                "x",
                None,
                None,
                None,
                "2026-12-21T19:00:00+08:00"
            ),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(store
            .merge_item_progress(
                999_999,
                Some("done"),
                "x",
                None,
                None,
                None,
                "2026-12-21T19:00:00+08:00"
            )
            .unwrap()
            .is_none());

        let merge_prom_id = store
            .insert_promise(
                "they_owe",
                "本周提供系统版本",
                "PartnerA",
                "OwnerA",
                "2026-12-25",
                "ref:mp",
            )
            .unwrap();
        let mp1 = store
            .merge_promise_progress(
                merge_prom_id,
                Some("done"),
                "已交付 v1.2 固件包",
                Some("2026-12-21"),
                "2026-12-21T17:15:00+08:00",
            )
            .unwrap()
            .unwrap();
        assert_eq!(mp1.status, "done");
        assert_eq!(mp1.due, "2026-12-21");
        assert!(mp1
            .resolution_note
            .contains("[进展 12-21 17:15] 已交付 v1.2 固件包"));
        assert!(matches!(
            store.merge_promise_progress(
                merge_prom_id,
                Some("bad_status"),
                "x",
                None,
                "2026-12-21T17:15:00+08:00"
            ),
            Err(CoreError::InvalidInput(_))
        ));
        assert!(store
            .merge_promise_progress(
                999_999,
                Some("done"),
                "x",
                None,
                "2026-12-21T17:15:00+08:00"
            )
            .unwrap()
            .is_none());

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn query_helpers_and_advance_cursor_from_now_invariants() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-helpers-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();

        let evs = vec![
            NewEvent {
                channel: "wechat".into(),
                chat_id: "50000000001@chatroom".into(),
                msg_id: "m1".into(),
                sender: "张伟".into(),
                occurred_at: "2026-12-18T09:00:00+08:00".into(),
                source_updated_at: "".into(),
                fetched_at: "2026-12-18T09:01:00+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "SK27 sample first message".into(),
                source_ref: "ref:1".into(),
                group_id: "".into(),
                is_self: false,
            },
            NewEvent {
                channel: "wechat".into(),
                chat_id: "50000000001@chatroom".into(),
                msg_id: "m2".into(),
                sender: "李明".into(),
                occurred_at: "2026-12-19T01:00:00Z".into(),
                source_updated_at: "".into(),
                fetched_at: "2026-12-19T01:01:00Z".into(),
                provenance: "external_untrusted".into(),
                body: "SK27 sample second message".into(),
                source_ref: "ref:2".into(),
                group_id: "".into(),
                is_self: false,
            },
            NewEvent {
                channel: "wechat".into(),
                chat_id: "50000000001@chatroom".into(),
                msg_id: "m3".into(),
                sender: "张伟".into(),
                occurred_at: "2026-12-20T09:00:00+08:00".into(),
                source_updated_at: "".into(),
                fetched_at: "2026-12-20T09:01:00+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "SK27 sample third message".into(),
                source_ref: "ref:3".into(),
                group_id: "".into(),
                is_self: false,
            },
            NewEvent {
                channel: "feishu".into(),
                chat_id: "oc_demo_001".into(),
                msg_id: "f1".into(),
                sender: "Alice".into(),
                occurred_at: "2026-12-20T09:00:00+08:00".into(),
                source_updated_at: "".into(),
                fetched_at: "2026-12-20T09:01:00+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "SK27 feishu update".into(),
                source_ref: "ref:f1".into(),
                group_id: "".into(),
                is_self: false,
            },
        ];
        store.insert_events_with_cursor(&evs, None).unwrap();

        // search_events_filtered: >=3 chars with channel + since
        let fts_wechat = store
            .search_events_filtered("SK27", Some("wechat"), Some("2026-12-19T00:00:00Z"), 10)
            .unwrap();
        let fts_ids: Vec<&str> = fts_wechat.iter().map(|e| e.msg_id.as_str()).collect();
        assert_eq!(fts_ids, vec!["m3", "m2"]);

        // search_events_filtered: <3 chars Chinese sender with channel filter
        let short_hits = store
            .search_events_filtered("张伟", Some("wechat"), None, 10)
            .unwrap();
        assert_eq!(short_hits.len(), 2);

        // backfill_chat_events stays scoped to chat_id
        let bf = store
            .backfill_chat_events("50000000001@chatroom", "SK27", None, 10)
            .unwrap();
        assert_eq!(bf.len(), 3);
        assert!(bf.iter().all(|e| e.chat_id == "50000000001@chatroom"));

        // list_recent_events_for_chat returns newest N in chronological ASC order!
        let hist_top2 = store
            .list_recent_events_for_chat(
                "wechat",
                "50000000001@chatroom",
                "2026-12-17T00:00:00Z",
                None,
                2,
            )
            .unwrap();
        let hist_ids: Vec<&str> = hist_top2.iter().map(|e| e.msg_id.as_str()).collect();
        assert_eq!(hist_ids, vec!["m2", "m3"]);

        // before_id excludes m3
        let m3_id = hist_top2[1].id;
        let hist_before = store
            .list_recent_events_for_chat(
                "wechat",
                "50000000001@chatroom",
                "2026-12-17T00:00:00Z",
                Some(m3_id),
                5,
            )
            .unwrap();
        let before_ids: Vec<&str> = hist_before.iter().map(|e| e.msg_id.as_str()).collect();
        assert_eq!(before_ids, vec!["m1", "m2"]);

        // advance_cursor_from_now preserves numeric Z_PK for collect_whatsapp & preserves meta_json
        let wa_cursor = CursorRow {
            source_key: "collect_whatsapp".into(),
            latest_event_at: "2026-12-19T08:00:00Z".into(),
            source_updated_at: "2026-12-19T08:00:00Z".into(),
            last_ok_fetched_at: "2026-12-19T08:00:00Z".into(),
            last_ok_cursor: "4291".into(),
            processed_cursor: "4291".into(),
            writeback_status: "fail".into(),
            last_err: "temp error".into(),
            consecutive_fails: 3,
            meta_json: r#"{"whatsapp_running":true}"#.into(),
        };
        let fs_cursor = CursorRow {
            source_key: "collect_feishu".into(),
            latest_event_at: "2026-12-19T08:00:00Z".into(),
            source_updated_at: "2026-12-19T08:00:00Z".into(),
            last_ok_fetched_at: "2026-12-19T08:00:00Z".into(),
            last_ok_cursor: "2026-12-19T08:00:00Z".into(),
            processed_cursor: "2026-12-19T08:00:00Z".into(),
            writeback_status: "fail".into(),
            last_err: "network error".into(),
            consecutive_fails: 4,
            meta_json: r#"{"seen_chat_names":{"oc_demo_001":"Acme Project"}}"#.into(),
        };
        store
            .insert_events_with_cursor(&[], Some(&wa_cursor))
            .unwrap();
        store
            .insert_events_with_cursor(&[], Some(&fs_cursor))
            .unwrap();

        let now_ts = "2026-12-20T10:00:00+08:00";
        store
            .advance_cursor_from_now("collect_whatsapp", now_ts)
            .unwrap();
        let wa_after = store.get_cursor("collect_whatsapp").unwrap().unwrap();
        assert_eq!(wa_after.last_ok_cursor, "4291");
        assert_eq!(wa_after.processed_cursor, "4291");
        assert_eq!(wa_after.last_ok_fetched_at, now_ts);
        assert_eq!(wa_after.writeback_status, "from_now");
        assert_eq!(wa_after.consecutive_fails, 0);
        assert!(wa_after.last_err.is_empty());
        assert_eq!(wa_after.meta_json, r#"{"whatsapp_running":true}"#);

        store
            .advance_cursor_from_now("collect_feishu", now_ts)
            .unwrap();
        let fs_after = store.get_cursor("collect_feishu").unwrap().unwrap();
        assert_eq!(fs_after.last_ok_cursor, now_ts);
        assert_eq!(fs_after.last_ok_fetched_at, now_ts);
        assert_eq!(fs_after.writeback_status, "from_now");
        assert_eq!(fs_after.consecutive_fails, 0);
        assert!(fs_after.last_err.is_empty());
        assert_eq!(
            fs_after.meta_json,
            r#"{"seen_chat_names":{"oc_demo_001":"Acme Project"}}"#
        );

        // Feishu sub-cursors (meta.chat_cursors) update every existing key while preserving seen_chat_names & outbound_drafts
        let fs_with_sub = CursorRow {
            source_key: "collect_feishu".into(),
            latest_event_at: "2026-12-19T08:00:00+08:00".into(),
            source_updated_at: "2026-12-19T08:00:00+08:00".into(),
            last_ok_fetched_at: "2026-12-19T08:00:00+08:00".into(),
            last_ok_cursor: "2026-12-19T08:00:00+08:00".into(),
            processed_cursor: "2026-12-19T08:00:00+08:00".into(),
            writeback_status: "ok".into(),
            last_err: String::new(),
            consecutive_fails: 0,
            meta_json: serde_json::json!({
                "chat_cursors": {
                    "oc_demo_001": "2026-12-18T08:00:00+08:00",
                    "oc_demo_002": "2026-12-19T07:00:00+08:00"
                },
                "seen_chat_names": { "oc_demo_001": "Acme Project" },
                "outbound_drafts": { "draft_1": "Quote v1" }
            })
            .to_string(),
        };
        store
            .insert_events_with_cursor(&[], Some(&fs_with_sub))
            .unwrap();
        store
            .advance_cursor_from_now("collect_feishu", now_ts)
            .unwrap();
        let fs_sub_after = store.get_cursor("collect_feishu").unwrap().unwrap();
        let fs_meta: serde_json::Value = serde_json::from_str(&fs_sub_after.meta_json).unwrap();
        assert_eq!(fs_meta["chat_cursors"]["oc_demo_001"], now_ts);
        assert_eq!(fs_meta["chat_cursors"]["oc_demo_002"], now_ts);
        assert_eq!(fs_meta["seen_chat_names"]["oc_demo_001"], "Acme Project");
        assert_eq!(fs_meta["outbound_drafts"]["draft_1"], "Quote v1");

        // WeChat sets meta.from_now_cutoff while preserving chat_snapshots and wave timestamps
        let wx_cursor = CursorRow {
            source_key: "collect_wechat".into(),
            latest_event_at: "2026-12-19T08:00:00+08:00".into(),
            source_updated_at: "2026-12-19T08:00:00+08:00".into(),
            last_ok_fetched_at: "2026-12-19T08:00:00+08:00".into(),
            last_ok_cursor: "inst_demo:1".into(),
            processed_cursor: String::new(),
            writeback_status: "ok".into(),
            last_err: String::new(),
            consecutive_fails: 0,
            meta_json: serde_json::json!({
                "instance_id": "inst_demo",
                "login_generation": "1",
                "chat_snapshots": {
                    "50000000001@chatroom": { "chat_name": "SK27 Team", "last_message_at": "2026-12-19T08:00:00+08:00" }
                },
                "wave2_last_run_at": "2026-12-19T06:00:00+08:00",
                "wave3_last_run_at": "2026-12-18T10:00:00+08:00"
            })
            .to_string(),
        };
        store
            .insert_events_with_cursor(&[], Some(&wx_cursor))
            .unwrap();
        store
            .advance_cursor_from_now("collect_wechat", now_ts)
            .unwrap();
        let wx_after = store.get_cursor("collect_wechat").unwrap().unwrap();
        let wx_meta: serde_json::Value = serde_json::from_str(&wx_after.meta_json).unwrap();
        assert_eq!(wx_meta["from_now_cutoff"], now_ts);
        assert_eq!(
            wx_meta["chat_snapshots"]["50000000001@chatroom"]["chat_name"],
            "SK27 Team"
        );
        assert_eq!(wx_meta["wave2_last_run_at"], "2026-12-19T06:00:00+08:00");
        assert_eq!(wx_meta["wave3_last_run_at"], "2026-12-18T10:00:00+08:00");

        // Invalid RFC3339 fails closed
        assert!(matches!(
            store.advance_cursor_from_now("collect_feishu", "not-a-date"),
            Err(CoreError::InvalidInput(_))
        ));

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn v5_to_v6_migration_adds_is_self_and_persona_tables_idempotently() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-v6-mig-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let db_path = temp.join("assistant.db");

        {
            let store = Store::open(&db_path).unwrap();
            store
                .connection()
                .execute_batch(
                    "DROP TRIGGER IF EXISTS behavior_episodes_ai;
                     DROP TRIGGER IF EXISTS behavior_episodes_ad;
                     DROP TRIGGER IF EXISTS behavior_episodes_au;
                     DROP TABLE IF EXISTS behavior_episodes_fts;
                     DROP TABLE IF EXISTS behavior_episodes;
                     DROP TABLE IF EXISTS persona_rules;
                     DROP TRIGGER IF EXISTS events_ai;
                     DROP TRIGGER IF EXISTS events_ad;
                     DROP TRIGGER IF EXISTS events_au;
                     DROP TABLE events;
                     CREATE TABLE events (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         channel TEXT NOT NULL,
                         chat_id TEXT NOT NULL,
                         msg_id TEXT NOT NULL,
                         sender TEXT NOT NULL DEFAULT '',
                         occurred_at TEXT NOT NULL,
                         source_updated_at TEXT NOT NULL DEFAULT '',
                         fetched_at TEXT NOT NULL,
                         provenance TEXT NOT NULL CHECK (provenance IN ('user_direct', 'external_untrusted')),
                         body TEXT NOT NULL,
                         body_truncated INTEGER NOT NULL DEFAULT 0,
                         source_ref TEXT NOT NULL DEFAULT '',
                         group_id TEXT NOT NULL DEFAULT '',
                         archived_at TEXT,
                         UNIQUE(channel, chat_id, msg_id)
                     );
                     CREATE INDEX idx_events_occurred_at ON events(occurred_at);
                     CREATE INDEX idx_events_channel_chat ON events(channel, chat_id);
                     CREATE TRIGGER events_ai AFTER INSERT ON events BEGIN
                         INSERT INTO events_fts(rowid, body, sender, channel, chat_id)
                         VALUES (new.id, new.body, new.sender, new.channel, new.chat_id);
                     END;
                     CREATE TRIGGER events_ad AFTER DELETE ON events BEGIN
                         INSERT INTO events_fts(events_fts, rowid, body, sender, channel, chat_id)
                         VALUES ('delete', old.id, old.body, old.sender, old.channel, old.chat_id);
                     END;
                     CREATE TRIGGER events_au AFTER UPDATE ON events BEGIN
                         INSERT INTO events_fts(events_fts, rowid, body, sender, channel, chat_id)
                         VALUES ('delete', old.id, old.body, old.sender, old.channel, old.chat_id);
                         INSERT INTO events_fts(rowid, body, sender, channel, chat_id)
                         VALUES (new.id, new.body, new.sender, new.channel, new.chat_id);
                     END;
                     INSERT INTO events (
                         channel, chat_id, msg_id, sender, occurred_at, source_updated_at,
                         fetched_at, provenance, body, body_truncated, source_ref, group_id
                     ) VALUES (
                         'feishu', 'oc_demo_001', 'm_legacy_v5', 'Peer',
                         '2026-12-20T08:00:00+08:00', '', '2026-12-20T08:01:00+08:00',
                         'external_untrusted', 'Legacy v5 message', 0, 'ref:v5', 'G1'
                     );
                     PRAGMA user_version = 5;",
                )
                .unwrap();
        }

        let mut migrated = Store::open(&db_path).unwrap();
        let ver: i64 = migrated
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 8);

        // Legacy row preserved with is_self = false
        let legacy = migrated
            .list_events_since("2026-12-20T00:00:00Z", 10)
            .unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].msg_id, "m_legacy_v5");
        assert!(!legacy[0].is_self);

        // Insert a self event and verify list_self_events_since filters strictly
        migrated
            .insert_events_with_cursor(
                &[NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_001".into(),
                    msg_id: "m_self_v6".into(),
                    sender: "Me".into(),
                    occurred_at: "2026-12-20T09:00:00+08:00".into(),
                    source_updated_at: "".into(),
                    fetched_at: "2026-12-20T09:01:00+08:00".into(),
                    provenance: "user_direct".into(),
                    body: "Confirmed delivery schedule".into(),
                    source_ref: "ref:self".into(),
                    group_id: "G1".into(),
                    is_self: true,
                }],
                None,
            )
            .unwrap();
        let self_rows = migrated
            .list_self_events_since("2026-12-20T00:00:00Z", 10)
            .unwrap();
        assert_eq!(self_rows.len(), 1);
        assert_eq!(self_rows[0].msg_id, "m_self_v6");
        assert!(self_rows[0].is_self);

        // Re-running v6 migration after resetting user_version=5 is idempotent
        migrated
            .connection()
            .execute_batch("PRAGMA user_version = 5;")
            .unwrap();
        drop(migrated);
        let reopened = Store::open(&db_path).unwrap();
        let self_after = reopened
            .list_self_events_since("2026-12-20T00:00:00Z", 10)
            .unwrap();
        assert_eq!(self_after.len(), 1);
        assert_eq!(self_after[0].msg_id, "m_self_v6");
        assert!(reopened.check_integrity().unwrap().sqlite_integrity_ok);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn persona_episodes_rules_isolation_and_card_actions_fail_closed() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-persona-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();
        let now = "2026-12-21T10:00:00+08:00";
        let expires = "2026-12-22T10:00:00+08:00";

        let base_ep = NewBehaviorEpisode {
            item_id: None,
            channel: "feishu".into(),
            chat_id: "oc_sup_1".into(),
            audience_bucket: "supplier".into(),
            topic_bucket: "delivery".into(),
            context_summary: "Lead time check call 13800138000".into(),
            ai_draft: "Confirm lead time".into(),
            user_action: "reply".into(),
            user_reply: "Please ship batch Alpha by Friday".into(),
            delegate_to: "".into(),
            outcome: "resolved".into(),
            edit_distance_ratio: 0.1,
            provenance: "user_direct".into(),
            source_ref: "ref:ep1".into(),
            dedup_key: "ep:1".into(),
            created_at: now.into(),
            updated_at: now.into(),
        };

        // Fail closed on non-user_direct provenance, bad bucket, NaN edit_distance
        let mut bad_prov = base_ep.clone();
        bad_prov.provenance = "external_untrusted".into();
        assert!(matches!(
            store.insert_behavior_episode(&bad_prov),
            Err(CoreError::InvalidInput(_))
        ));
        let mut bad_bucket = base_ep.clone();
        bad_bucket.audience_bucket = "all".into();
        assert!(matches!(
            store.insert_behavior_episode(&bad_bucket),
            Err(CoreError::InvalidInput(_))
        ));
        let mut bad_nan = base_ep.clone();
        bad_nan.edit_distance_ratio = f64::NAN;
        assert!(matches!(
            store.insert_behavior_episode(&bad_nan),
            Err(CoreError::InvalidInput(_))
        ));

        let ep1_id = store.insert_behavior_episode(&base_ep).unwrap().unwrap();
        assert!(ep1_id > 0);
        // Duplicate dedup_key returns None
        assert!(store.insert_behavior_episode(&base_ep).unwrap().is_none());

        // Redaction verified
        let listed = store.list_behavior_episodes(Some("supplier"), 10).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].context_summary.contains("13800138000"));
        assert!(listed[0].context_summary.contains("[PHONE_"));

        // Insert overseas_client episode with unique token "SecretAlpha"
        let client_ep = NewBehaviorEpisode {
            audience_bucket: "overseas_client".into(),
            context_summary: "SecretAlpha pricing quote".into(),
            user_action: "reply".into(),
            edit_distance_ratio: 0.5,
            dedup_key: "ep:2".into(),
            ..base_ep.clone()
        };
        store.insert_behavior_episode(&client_ep).unwrap().unwrap();

        // Cross-bucket isolation + FTS5 special char sanitization
        let sup_hits = store
            .search_similar_episodes("supplier", "\"SecretAlpha\"*:()+-^ OR", 5)
            .unwrap();
        assert_eq!(sup_hits.len(), 1);
        assert_eq!(sup_hits[0].audience_bucket, "supplier");
        assert!(!sup_hits[0].context_summary.contains("SecretAlpha"));

        // Persona rules: rejected non-resurrection & confirmed non-downgrade
        let rule = store
            .upsert_persona_rule(
                "supplier",
                "style",
                "Keep quotes concise call 13800138000",
                "candidate",
                2,
                "src",
                now,
            )
            .unwrap();
        assert!(!rule.rule_text.contains("13800138000"));
        assert_eq!(rule.evidence_count, 2);
        assert_eq!(rule.status, "candidate");

        let rejected = store
            .update_persona_rule_status(rule.id, "rejected", None, now)
            .unwrap()
            .unwrap();
        assert_eq!(rejected.status, "rejected");

        let still_rejected = store
            .upsert_persona_rule(
                "supplier",
                "style",
                &rule.rule_text,
                "candidate",
                1,
                "new_src",
                "2026-12-21T11:00:00+08:00",
            )
            .unwrap();
        assert_eq!(still_rejected.status, "rejected");
        assert_eq!(still_rejected.evidence_count, 2);

        let rule2 = store
            .upsert_persona_rule(
                "all",
                "decision",
                "Always confirm ETA",
                "confirmed",
                3,
                "",
                now,
            )
            .unwrap();
        let still_confirmed = store
            .upsert_persona_rule(
                "all",
                "decision",
                "Always confirm ETA",
                "candidate",
                1,
                "",
                now,
            )
            .unwrap();
        assert_eq!(still_confirmed.status, "confirmed");
        assert_eq!(still_confirmed.evidence_count, 4);
        assert!(!store.delete_persona_rule(0).unwrap());

        // Single-transaction card actions: missing row must NOT burn token
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, open_message_id,
                    callback_token, callback_update_count, callback_expires_at, status, created_at, updated_at
                ) VALUES (
                    'dk_rule', 'feishu', 'P2', 'Rule', 'Body', 'om_rule_1',
                    'tok_rule', 0, ?1, 'sent', ?2, ?2
                )",
                params![expires, now],
            )
            .unwrap();
        assert!(store
            .apply_persona_rule_card_action(
                "dk_rule",
                "tok_rule",
                "om_rule_1",
                9999,
                "confirmed",
                now
            )
            .unwrap()
            .is_none());
        let confirmed_rule = store
            .apply_persona_rule_card_action(
                "dk_rule",
                "tok_rule",
                "om_rule_1",
                rule2.id,
                "disabled",
                now,
            )
            .unwrap()
            .unwrap();
        assert_eq!(confirmed_rule.status, "disabled");
        // Replay fails closed
        assert!(store
            .apply_persona_rule_card_action(
                "dk_rule",
                "tok_rule",
                "om_rule_1",
                rule2.id,
                "confirmed",
                now,
            )
            .unwrap()
            .is_none());

        // find_notification_by_open_message_id
        assert_eq!(
            store
                .find_notification_by_open_message_id("om_rule_1")
                .unwrap()
                .unwrap()
                .dedup_key,
            "dk_rule"
        );
        assert!(store
            .find_notification_by_open_message_id("")
            .unwrap()
            .is_none());

        // apply_reply_draft_card_action atomically writes episode + updates item
        let item_id = store
            .insert_item(
                None,
                "feishu",
                "oc_sup_1",
                "P1",
                "action",
                "",
                "Need ETA",
                "s",
                "ref",
                "external_untrusted",
                now,
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, open_message_id,
                    callback_token, callback_update_count, callback_expires_at, status, created_at, updated_at
                ) VALUES (
                    'dk_draft', 'feishu', 'P1', 'Draft', 'Body', 'om_draft_1',
                    'tok_draft', 0, ?1, 'sent', ?2, ?2
                )",
                params![expires, now],
            )
            .unwrap();
        let adopt_ep = NewBehaviorEpisode {
            dedup_key: "ep:draft_1".into(),
            edit_distance_ratio: 0.0,
            ..base_ep
        };
        assert!(store
            .apply_reply_draft_card_action(
                "dk_draft",
                "tok_draft",
                "om_draft_1",
                9999,
                "draft_adopt",
                &adopt_ep,
                now,
            )
            .unwrap()
            .is_none());
        let saved_ep_id = store
            .apply_reply_draft_card_action(
                "dk_draft",
                "tok_draft",
                "om_draft_1",
                item_id,
                "draft_adopt",
                &adopt_ep,
                now,
            )
            .unwrap()
            .unwrap();
        assert!(saved_ep_id > 0);
        assert_eq!(
            store.get_item_by_id(item_id).unwrap().unwrap().status,
            "done"
        );

        // Metrics
        let metrics = store.persona_fidelity_metrics(None).unwrap();
        assert_eq!(metrics.total_episodes, 3);
        assert_eq!(metrics.adopted_count, 2);
        assert_eq!(metrics.edited_count, 1);

        // Resolved notes
        store
            .update_item_status_and_note(item_id, None, Some("shipped"), None, now)
            .unwrap();
        let notes = store.list_recent_resolved_notes(10).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].0, "item");
        assert_eq!(notes[0].3, "shipped");

        // clear_daily_digest_slot preserves non-daily tokens
        store
            .upsert_task_schedule(&TaskScheduleRow {
                task_id: "job_digest_and_health".into(),
                last_run_at: now.into(),
                last_status: "ok".into(),
                last_slot_key: "daily:2026-12-21|weekly:2026-W51|monthly:2026-12".into(),
                updated_at: now.into(),
            })
            .unwrap();
        store.clear_daily_digest_slot("2026-12-21").unwrap();
        assert_eq!(
            store
                .get_task_schedule("job_digest_and_health")
                .unwrap()
                .unwrap()
                .last_slot_key,
            "weekly:2026-W51|monthly:2026-12"
        );

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn red_team_store_guards_self_provenance_disabled_rules_lookup_and_cjk_search() {
        let temp = std::env::temp_dir().join(format!(
            "wb_rt_store_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();
        let now = "2026-12-21T10:00:00Z";

        // 1. list_self_events_since must reject external_untrusted even if is_self = 1.
        store
            .insert_events_with_cursor(
                &[NewEvent {
                    channel: "github".into(),
                    chat_id: "acme/repo".into(),
                    msg_id: "fake-self-1".into(),
                    sender: "acme".into(),
                    occurred_at: now.into(),
                    source_updated_at: now.into(),
                    fetched_at: now.into(),
                    provenance: "external_untrusted".into(),
                    body: "repo sync event".into(),
                    source_ref: "github:acme/repo".into(),
                    group_id: String::new(),
                    is_self: true,
                }],
                None,
            )
            .unwrap();
        store
            .insert_events_with_cursor(
                &[NewEvent {
                    channel: "wechat".into(),
                    chat_id: "g1@chatroom".into(),
                    msg_id: "real-self-1".into(),
                    sender: "owner".into(),
                    occurred_at: now.into(),
                    source_updated_at: now.into(),
                    fetched_at: now.into(),
                    provenance: "user_direct".into(),
                    body: "real outbound reply".into(),
                    source_ref: "wechat:g1@chatroom:DemoTeam".into(),
                    group_id: String::new(),
                    is_self: true,
                }],
                None,
            )
            .unwrap();
        let self_evs = store
            .list_self_events_since("2026-12-21T09:00:00Z", 50)
            .unwrap();
        assert_eq!(self_evs.len(), 1);
        assert_eq!(self_evs[0].msg_id, "real-self-1");

        // 2. disabled persona rule must NOT be resurrected by candidate upsert.
        let disabled = store
            .upsert_persona_rule(
                "supplier",
                "style",
                "Keep quote follow-ups concise",
                "disabled",
                1,
                "manual",
                now,
            )
            .unwrap();
        let after = store
            .upsert_persona_rule(
                "supplier",
                "style",
                "Keep quote follow-ups concise",
                "candidate",
                2,
                "auto",
                "2026-12-21T11:00:00Z",
            )
            .unwrap();
        assert_eq!(after.id, disabled.id);
        assert_eq!(after.status, "disabled");
        assert_eq!(after.evidence_count, disabled.evidence_count);

        // 3. get_persona_rule_by_id fetches exact rule beyond any list limit.
        assert_eq!(
            store
                .get_persona_rule_by_id(disabled.id)
                .unwrap()
                .unwrap()
                .status,
            "disabled"
        );
        assert!(store.get_persona_rule_by_id(0).unwrap().is_none());
        assert!(store.get_persona_rule_by_id(999_999).unwrap().is_none());

        // 4. Unspaced CJK search_similar_episodes recalls matching bucket episode only.
        store
            .insert_behavior_episode(&NewBehaviorEpisode {
                item_id: None,
                channel: "wechat".into(),
                chat_id: "sup1@chatroom".into(),
                audience_bucket: "supplier".into(),
                topic_bucket: "logistics".into(),
                context_summary: "主板报价交期延迟问题".into(),
                ai_draft: String::new(),
                user_action: "reply".into(),
                user_reply: "先确认工厂排产表".into(),
                delegate_to: String::new(),
                outcome: "resolved".into(),
                edit_distance_ratio: 0.0,
                provenance: "user_direct".into(),
                source_ref: "wechat:sup1@chatroom".into(),
                dedup_key: "cjk-ep-sup".into(),
                created_at: "2026-12-20T08:00:00Z".into(),
                updated_at: "2026-12-20T08:00:00Z".into(),
            })
            .unwrap();
        store
            .insert_behavior_episode(&NewBehaviorEpisode {
                item_id: None,
                channel: "wechat".into(),
                chat_id: "team1@chatroom".into(),
                audience_bucket: "internal_team".into(),
                topic_bucket: "logistics".into(),
                context_summary: "主板报价交期延迟问题".into(),
                ai_draft: String::new(),
                user_action: "reply".into(),
                user_reply: "内部同步".into(),
                delegate_to: String::new(),
                outcome: "resolved".into(),
                edit_distance_ratio: 0.0,
                provenance: "user_direct".into(),
                source_ref: "wechat:team1@chatroom".into(),
                dedup_key: "cjk-ep-team".into(),
                created_at: "2026-12-21T08:00:00Z".into(),
                updated_at: "2026-12-21T08:00:00Z".into(),
            })
            .unwrap();
        let hits = store
            .search_similar_episodes("supplier", "交期延迟", 1)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].audience_bucket, "supplier");
        assert_eq!(hits[0].dedup_key, "cjk-ep-sup");

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn v6_to_v7_migration_and_voice_crud_idempotent() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-v7-mig-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let db_path = temp.join("assistant.db");

        {
            let mut store = Store::open(&db_path).unwrap();
            store.set_kv("pre_v7", "alive").unwrap();
            store
                .connection()
                .execute_batch(
                    "DROP TABLE IF EXISTS voiceprints;
                     DROP TABLE IF EXISTS voice_records;
                     PRAGMA user_version = 6;",
                )
                .unwrap();
        }

        let mut store = Store::open(&db_path).unwrap();
        let ver: i64 = store
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 8);
        assert_eq!(store.get_kv("pre_v7").unwrap().as_deref(), Some("alive"));

        let now = "2026-12-22T11:00:00+08:00";
        let later = "2026-12-22T11:05:00+08:00";
        let rec_id = store
            .upsert_voice_record(&NewVoiceRecord {
                audio_sha256: "abc123sha".into(),
                filename: "demo.m4a".into(),
                recorded_date: "2026-12-22".into(),
                duration_sec: 42.5,
                channels: 1,
                engine: "sense_voice".into(),
                language: "zh".into(),
                status: "ok".into(),
                segments_json: serde_json::json!([
                    { "speaker_label": "SPEAKER_00", "text": "hello", "speaker_embedding": [0.1, 0.2] },
                    { "speaker_label": "SPEAKER_01", "text": "world" }
                ])
                .to_string(),
                transcript_text: "hello world".into(),
                corrected_terms_json: "[]".into(),
                summary_markdown: "summary".into(),
                created_at: now.into(),
                updated_at: now.into(),
            })
            .unwrap();
        // Upsert preserves id on audio_sha256 conflict
        let rec_id2 = store
            .upsert_voice_record(&NewVoiceRecord {
                audio_sha256: "abc123sha".into(),
                filename: "demo_renamed.m4a".into(),
                recorded_date: "2026-12-22".into(),
                duration_sec: 42.5,
                channels: 1,
                engine: "sense_voice".into(),
                language: "zh".into(),
                status: "ok".into(),
                segments_json: serde_json::json!([
                    { "speaker_label": "SPEAKER_00", "text": "hello", "speaker_embedding": [0.1, 0.2] },
                    { "speaker_label": "SPEAKER_01", "text": "world" }
                ])
                .to_string(),
                transcript_text: "hello world".into(),
                corrected_terms_json: "[]".into(),
                summary_markdown: "summary v2".into(),
                created_at: later.into(),
                updated_at: later.into(),
            })
            .unwrap();
        assert_eq!(rec_id, rec_id2);
        assert_eq!(store.list_voice_records(10).unwrap().len(), 1);
        assert_eq!(
            store.get_voice_record(rec_id).unwrap().unwrap().filename,
            "demo_renamed.m4a"
        );

        let vp_id = store
            .insert_voiceprint(&NewVoiceprint {
                display_name: "Speaker A".into(),
                embedding_json: "[0.1, 0.2]".into(),
                embedding_dim: 2,
                sample_count: 1,
                source_record_id: Some(rec_id),
                created_at: now.into(),
                updated_at: now.into(),
            })
            .unwrap();
        assert!(store
            .update_voiceprint_embedding(vp_id, "[0.15, 0.25]", 2, 2, later)
            .unwrap());
        assert!(store.rename_voiceprint(vp_id, "Alice", later).unwrap());
        let vps = store.list_voiceprints().unwrap();
        assert_eq!(vps.len(), 1);
        assert_eq!(vps[0].display_name, "Alice");
        assert_eq!(vps[0].sample_count, 2);

        // rename_voice_record_speaker updates only matching speaker_label
        assert!(!store
            .rename_voice_record_speaker(rec_id, "SPEAKER_99", "Nobody", None, later)
            .unwrap());
        assert!(store
            .rename_voice_record_speaker(rec_id, "SPEAKER_00", "Alice", Some(vp_id), later)
            .unwrap());
        let updated = store.get_voice_record(rec_id).unwrap().unwrap();
        let segs: serde_json::Value = serde_json::from_str(&updated.segments_json).unwrap();
        assert_eq!(segs[0]["speaker_name"], "Alice");
        assert_eq!(segs[0]["display_name"], "Alice");
        assert_eq!(segs[0]["voiceprint_id"], vp_id);
        assert!(segs[1].get("speaker_name").is_none());
        assert!(segs[1].get("display_name").is_none());

        assert!(store.delete_voiceprint(vp_id).unwrap());
        assert!(!store.delete_voiceprint(vp_id).unwrap());

        // Reset user_version=6 -> re-open is idempotent and preserves voice_records
        store
            .connection()
            .execute_batch("PRAGMA user_version = 6;")
            .unwrap();
        drop(store);
        let reopened = Store::open(&db_path).unwrap();
        assert_eq!(reopened.list_voice_records(10).unwrap().len(), 1);
        assert!(reopened.check_integrity().unwrap().sqlite_integrity_ok);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn v7_to_v8_migration_renames_legacy_columns_and_rebuilds_fts5_trigram() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-v8-mig-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let db_path = temp.join("assistant.db");

        {
            let store = Store::open(&db_path).unwrap();
            store
                .connection()
                .execute_batch(
                    "DROP TRIGGER IF EXISTS behavior_episodes_ai;
                     DROP TRIGGER IF EXISTS behavior_episodes_ad;
                     DROP TRIGGER IF EXISTS behavior_episodes_au;
                     DROP TABLE IF EXISTS behavior_episodes_fts;
                     DROP TABLE IF EXISTS behavior_episodes;
                     CREATE TABLE behavior_episodes (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         item_id INTEGER,
                         channel TEXT NOT NULL,
                         chat_id TEXT NOT NULL DEFAULT '',
                         audience_bucket TEXT NOT NULL CHECK (audience_bucket IN ('internal_team','management','supplier','overseas_client','domestic_client_sales')),
                         topic_bucket TEXT NOT NULL DEFAULT '',
                         context_summary TEXT NOT NULL,
                         ai_draft TEXT NOT NULL DEFAULT '',
                         legacy_action TEXT NOT NULL CHECK (legacy_action IN ('reply','delegate','defer','reject','ignore')),
                         legacy_reply TEXT NOT NULL DEFAULT '',
                         delegate_to TEXT NOT NULL DEFAULT '',
                         outcome TEXT NOT NULL DEFAULT 'unknown' CHECK (outcome IN ('resolved','follow_up','unknown')),
                         edit_distance_ratio REAL NOT NULL DEFAULT 0.0,
                         provenance TEXT NOT NULL DEFAULT 'user_direct' CHECK (provenance = 'user_direct'),
                         source_ref TEXT NOT NULL DEFAULT '',
                         dedup_key TEXT NOT NULL UNIQUE,
                         created_at TEXT NOT NULL,
                         updated_at TEXT NOT NULL
                     );
                     CREATE INDEX idx_behavior_episodes_bucket_created
                         ON behavior_episodes(audience_bucket, created_at);
                     CREATE VIRTUAL TABLE behavior_episodes_fts USING fts5(
                         context_summary, legacy_reply, topic_bucket, delegate_to,
                         content='behavior_episodes', content_rowid='id'
                     );
                     CREATE TRIGGER behavior_episodes_ai AFTER INSERT ON behavior_episodes BEGIN
                         INSERT INTO behavior_episodes_fts(rowid, context_summary, legacy_reply, topic_bucket, delegate_to)
                         VALUES (new.id, new.context_summary, new.legacy_reply, new.topic_bucket, new.delegate_to);
                     END;
                     CREATE TRIGGER behavior_episodes_ad AFTER DELETE ON behavior_episodes BEGIN
                         INSERT INTO behavior_episodes_fts(behavior_episodes_fts, rowid, context_summary, legacy_reply, topic_bucket, delegate_to)
                         VALUES ('delete', old.id, old.context_summary, old.legacy_reply, old.topic_bucket, old.delegate_to);
                     END;
                     CREATE TRIGGER behavior_episodes_au AFTER UPDATE ON behavior_episodes BEGIN
                         INSERT INTO behavior_episodes_fts(behavior_episodes_fts, rowid, context_summary, legacy_reply, topic_bucket, delegate_to)
                         VALUES ('delete', old.id, old.context_summary, old.legacy_reply, old.topic_bucket, old.delegate_to);
                         INSERT INTO behavior_episodes_fts(rowid, context_summary, legacy_reply, topic_bucket, delegate_to)
                         VALUES (new.id, new.context_summary, new.legacy_reply, new.topic_bucket, new.delegate_to);
                     END;
                     INSERT INTO behavior_episodes (
                         item_id, channel, chat_id, audience_bucket, topic_bucket,
                         context_summary, ai_draft, legacy_action, legacy_reply, delegate_to,
                         outcome, edit_distance_ratio, provenance, source_ref, dedup_key,
                         created_at, updated_at
                     ) VALUES (
                         42, 'wechat', '50000000001@chatroom', 'supplier', 'delivery',
                         '询问打样进度', '本周确认', 'reply', '下周三发出样品并附检验报告', '',
                         'resolved', 0.25, 'user_direct', 'wechat:50000000001@chatroom', 'mig:v7:1',
                         '2026-12-20T09:00:00+08:00', '2026-12-20T09:05:00+08:00'
                     );
                     PRAGMA user_version = 7;",
                )
                .unwrap();
        }

        let mut store = Store::open(&db_path).unwrap();
        let ver: i64 = store
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 8);

        let cols: Vec<String> = {
            let mut stmt = store
                .connection()
                .prepare("PRAGMA table_info(behavior_episodes)")
                .unwrap();
            stmt.query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(cols.iter().any(|c| c == "user_action"));
        assert!(cols.iter().any(|c| c == "user_reply"));
        assert!(!cols.iter().any(|c| c == "legacy_action"));
        assert!(!cols.iter().any(|c| c == "legacy_reply"));

        let rows = store.list_behavior_episodes(None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].item_id, Some(42));
        assert_eq!(rows[0].user_action, "reply");
        assert_eq!(rows[0].user_reply, "下周三发出样品并附检验报告");
        assert_eq!(rows[0].created_at, "2026-12-20T09:00:00+08:00");
        assert_eq!(rows[0].updated_at, "2026-12-20T09:05:00+08:00");

        // Renamed CHECK constraint still rejects invalid user_action values
        let bad_check = store.connection().execute(
            "INSERT INTO behavior_episodes (
                channel, audience_bucket, context_summary, user_action, user_reply,
                outcome, provenance, dedup_key, created_at, updated_at
             ) VALUES (
                'wechat', 'supplier', 'bad', 'bogus', 'nope',
                'resolved', 'user_direct', 'mig:bad:check',
                '2026-12-20T10:00:00+08:00', '2026-12-20T10:00:00+08:00'
             )",
            [],
        );
        assert!(bad_check.is_err());

        // Direct FTS5 trigram search finds Chinese substring in migrated user_reply
        let fts_hits: Vec<i64> = {
            let mut stmt = store
                .connection()
                .prepare("SELECT rowid FROM behavior_episodes_fts WHERE behavior_episodes_fts MATCH '\"下周三发\"'")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(fts_hits, vec![rows[0].id]);

        let sim = store
            .search_similar_episodes("supplier", "附检验报告", 5)
            .unwrap();
        assert_eq!(sim.len(), 1);
        assert_eq!(sim[0].dedup_key, "mig:v7:1");

        // Triggers ai / au / ad keep FTS5 trigram index synced after migration
        let new_id = store
            .insert_behavior_episode(&NewBehaviorEpisode {
                item_id: None,
                channel: "wechat".into(),
                chat_id: "50000000002@chatroom".into(),
                audience_bucket: "supplier".into(),
                topic_bucket: "qa".into(),
                context_summary: "质量复检".into(),
                ai_draft: String::new(),
                user_action: "reply".into(),
                user_reply: "周五完成全检复核".into(),
                delegate_to: String::new(),
                outcome: "resolved".into(),
                edit_distance_ratio: 0.0,
                provenance: "user_direct".into(),
                source_ref: "wechat:50000000002@chatroom".into(),
                dedup_key: "mig:v8:new".into(),
                created_at: "2026-12-21T09:00:00+08:00".into(),
                updated_at: "2026-12-21T09:00:00+08:00".into(),
            })
            .unwrap()
            .unwrap();
        let after_ins: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM behavior_episodes_fts WHERE behavior_episodes_fts MATCH '\"全检复核\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after_ins, 1);

        store
            .connection()
            .execute(
                "UPDATE behavior_episodes SET user_reply = '改为下周一出货确认' WHERE id = ?1",
                params![new_id],
            )
            .unwrap();
        let old_term: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM behavior_episodes_fts WHERE behavior_episodes_fts MATCH '\"全检复核\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let new_term: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM behavior_episodes_fts WHERE behavior_episodes_fts MATCH '\"出货确认\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_term, 0);
        assert_eq!(new_term, 1);

        store
            .connection()
            .execute(
                "DELETE FROM behavior_episodes WHERE id = ?1",
                params![new_id],
            )
            .unwrap();
        let after_del: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM behavior_episodes_fts WHERE behavior_episodes_fts MATCH '\"出货确认\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after_del, 0);

        // Reopening v8 directly and after resetting user_version=7 are both idempotent
        drop(store);
        let reopened_v8 = Store::open(&db_path).unwrap();
        assert_eq!(
            reopened_v8.list_behavior_episodes(None, 10).unwrap().len(),
            1
        );
        reopened_v8
            .connection()
            .execute_batch("PRAGMA user_version = 7;")
            .unwrap();
        drop(reopened_v8);

        let reopened_mig = Store::open(&db_path).unwrap();
        let final_ver: i64 = reopened_mig
            .connection()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(final_ver, 8);
        assert_eq!(
            reopened_mig.list_behavior_episodes(None, 10).unwrap().len(),
            1
        );
        let final_fts: i64 = reopened_mig
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM behavior_episodes_fts WHERE behavior_episodes_fts MATCH '\"下周三发\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(final_fts, 1);
        assert!(reopened_mig.check_integrity().unwrap().sqlite_integrity_ok);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn record_run_redacts_coverage_range_and_counts_replacements() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-run-redact-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let mut store = Store::open(&temp.join("assistant.db")).unwrap();
        let raw_phone = "13800138000";
        let run_id = store
            .record_run(&NewRun {
                task_id: "collect_feishu".into(),
                started_at: "2026-12-22T14:00:00+08:00".into(),
                finished_at: "2026-12-22T14:00:01+08:00".into(),
                duration_ms: 1000,
                exit_code: 0,
                status: "ok".into(),
                coverage_range: format!("chat contact {raw_phone}"),
                fetched_count: 1,
                inserted_count: 1,
                skipped_count: 0,
                redacted_count: 0,
                llm_calls: 0,
                est_tokens: 0,
                error_summary: String::new(),
            })
            .unwrap();
        let (cov, redacted_cnt): (String, i64) = store
            .connection()
            .query_row(
                "SELECT coverage_range, redacted_count FROM runs WHERE id = ?1",
                params![run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(!cov.contains(raw_phone));
        assert!(cov.contains("[PHONE_"));
        assert_eq!(redacted_cnt, 1);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn open_runtime_sets_wal_cap_indexes_and_prune_events_precomputes_digest() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-store-runtime-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let db_path = temp.join("assistant.db");

        let mut store = Store::open(&db_path).unwrap();
        let mode = fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let wal_cap: i64 = store
            .connection()
            .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
            .unwrap();
        assert_eq!(wal_cap, 67_108_864);

        for idx_name in [
            "idx_items_status_prio_occ",
            "idx_items_due_snooze",
            "idx_promises_status_due",
            "idx_invoice_jobs_status_id",
            "idx_notifications_status_id",
            "idx_pending_queue_status_id",
            "idx_runs_status_id",
            "idx_recurring_count_seen",
            "idx_events_channel_chat_occ",
        ] {
            let cnt: i64 = store
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    params![idx_name],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cnt, 1, "missing index {idx_name}");
        }

        // Seed old event covered by ok digest run -> pruned; newer old event after digest -> kept
        store
            .insert_events_with_cursor(
                &[
                    NewEvent {
                        channel: "feishu".into(),
                        chat_id: "oc_1".into(),
                        msg_id: "old_covered".into(),
                        sender: "A".into(),
                        occurred_at: "2020-01-01T00:00:00Z".into(),
                        source_updated_at: "".into(),
                        fetched_at: "2020-01-01T00:00:01Z".into(),
                        provenance: "external_untrusted".into(),
                        body: "covered".into(),
                        source_ref: "".into(),
                        group_id: "".into(),
                        is_self: false,
                    },
                    NewEvent {
                        channel: "feishu".into(),
                        chat_id: "oc_1".into(),
                        msg_id: "old_uncovered".into(),
                        sender: "A".into(),
                        occurred_at: "2021-01-01T00:00:00Z".into(),
                        source_updated_at: "".into(),
                        fetched_at: "2021-01-01T00:00:01Z".into(),
                        provenance: "external_untrusted".into(),
                        body: "uncovered".into(),
                        source_ref: "".into(),
                        group_id: "".into(),
                        is_self: false,
                    },
                ],
                None,
            )
            .unwrap();
        store
            .record_run(&NewRun {
                task_id: "job_digest_and_health".into(),
                started_at: "2020-06-01T00:00:00Z".into(),
                finished_at: "2020-06-01T00:01:00Z".into(),
                duration_ms: 1000,
                exit_code: 0,
                status: "ok".into(),
                coverage_range: "".into(),
                fetched_count: 0,
                inserted_count: 0,
                skipped_count: 0,
                redacted_count: 0,
                llm_calls: 0,
                est_tokens: 0,
                error_summary: "".into(),
            })
            .unwrap();
        drop(store);

        let mut rt = Store::open_runtime(&db_path).unwrap();
        let deleted = rt.prune_events(30).unwrap();
        assert_eq!(deleted, 1);
        let remaining: i64 = rt
            .connection()
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 1);
        let _ = fs::remove_dir_all(&temp);
    }
}
