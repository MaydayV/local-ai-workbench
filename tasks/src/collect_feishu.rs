use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone};
use serde::{Deserialize, Deserializer, Serialize};

use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::redact::redact;
use workbench_core::store::{max_rfc3339, CursorRow, NewEvent};
use workbench_core::CoreError;

use crate::{TaskContext, TaskId, TaskOutcome};

const SOURCE_KEY: &str = "collect_feishu";
const MAX_OUTBOUND_DRAFTS: usize = 200;
const FEISHU_CHAT_PAGE_LIMIT: &str = "5";
// 10 batches * 5 pages/batch = 50 pages (~2,500 msgs) per incremental tick before failing closed.
const FEISHU_CHAT_MAX_PAGE_BATCHES: usize = 10;
const FEISHU_BATCH_THRESHOLD: usize = 25;
const FEISHU_ACTIVE_WAVE_LIMIT: usize = 15;
const FEISHU_COLD_ROTATION_LIMIT: usize = 15;
const FEISHU_CHAT_CONCURRENCY: usize = 8;
const FEISHU_CHAT_CONCURRENCY_DEGRADED: usize = 4;
const KV_FEISHU_DIRTY_CHATS: &str = "feishu_dirty_chats";
const KV_FEISHU_LAST_FULL_SWEEP_AT: &str = "feishu_last_full_sweep_at";
const FEISHU_FULL_SWEEP_INTERVAL_SECS: i64 = 4 * 3600;
const DAEMON_HEARTBEAT_MAX_STALE_SECS: i64 = 300;
const MAIL_TRIAGE_RETRY_DELAY_MS: u64 = 500;
const CHAT_TRANSIENT_RETRY_DELAY_MS: u64 = 800;
const MAX_MAIL_THREAD_FETCHES: usize = 15;
const MAX_MAIL_THREAD_BODY_CHARS: usize = 4000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DraftFingerprint {
    sha256: String,
    len: usize,
}

fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

impl DraftFingerprint {
    fn from_text(text: &str) -> Self {
        Self {
            sha256: sha256_hex(text),
            len: text.len(),
        }
    }
}

fn de_outbound_drafts<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, DraftFingerprint>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawDraftEntry {
        Fingerprint(DraftFingerprint),
        LegacyBody(String),
    }
    let raw =
        Option::<BTreeMap<String, RawDraftEntry>>::deserialize(deserializer)?.unwrap_or_default();
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        let fp = match v {
            RawDraftEntry::Fingerprint(fp) => fp,
            RawDraftEntry::LegacyBody(body) => DraftFingerprint::from_text(&body),
        };
        out.insert(k, fp);
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FeishuCursorMeta {
    #[serde(default)]
    seen_chat_names: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "de_outbound_drafts")]
    outbound_drafts: BTreeMap<String, DraftFingerprint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    outbound_draft_order: Vec<String>,
    #[serde(default)]
    chat_cursors: BTreeMap<String, String>,
    #[serde(default)]
    cold_chat_offset: usize,
}

impl FeishuCursorMeta {
    fn record_outbound_draft(&mut self, draft_id: String, fp: DraftFingerprint) {
        self.outbound_draft_order
            .retain(|k| k != &draft_id && self.outbound_drafts.contains_key(k));
        if self.outbound_draft_order.len() < self.outbound_drafts.len() {
            let tracked: HashSet<&str> = self
                .outbound_draft_order
                .iter()
                .map(String::as_str)
                .collect();
            let missing: Vec<String> = self
                .outbound_drafts
                .keys()
                .filter(|k| k.as_str() != draft_id && !tracked.contains(k.as_str()))
                .cloned()
                .collect();
            let mut merged = missing;
            merged.append(&mut self.outbound_draft_order);
            self.outbound_draft_order = merged;
        }

        self.outbound_drafts.insert(draft_id.clone(), fp);
        self.outbound_draft_order.push(draft_id);

        while self.outbound_drafts.len() > MAX_OUTBOUND_DRAFTS {
            if !self.outbound_draft_order.is_empty() {
                let oldest = self.outbound_draft_order.remove(0);
                self.outbound_drafts.remove(&oldest);
            } else if let Some(first_key) = self.outbound_drafts.keys().next().cloned() {
                self.outbound_drafts.remove(&first_key);
            } else {
                break;
            }
        }
    }
}

fn parse_feishu_datetime(raw: &str) -> Option<DateTime<FixedOffset>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt);
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return Some(dt);
    }

    let local_offset = *Local::now().offset();

    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(dt) = local_offset.from_local_datetime(&naive).single() {
                return Some(dt);
            }
        }
    }

    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        if let Some(naive) = date.and_hms_opt(0, 0, 0) {
            if let Some(dt) = local_offset.from_local_datetime(&naive).single() {
                return Some(dt);
            }
        }
    }

    if s.chars().all(|c| c.is_ascii_digit()) {
        match s.len() {
            10 => {
                if let Ok(secs) = s.parse::<i64>() {
                    if secs > 0 {
                        if let Some(utc) = DateTime::from_timestamp(secs, 0) {
                            return Some(utc.with_timezone(&local_offset));
                        }
                    }
                }
            }
            13 => {
                if let Ok(millis) = s.parse::<i64>() {
                    if millis > 0 {
                        if let Some(utc) = DateTime::from_timestamp_millis(millis) {
                            return Some(utc.with_timezone(&local_offset));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    None
}

pub fn normalize_feishu_timestamp(raw: &str, fallback_rfc3339: &str) -> String {
    match parse_feishu_datetime(raw) {
        Some(dt) => dt.to_rfc3339(),
        None => fallback_rfc3339.to_owned(),
    }
}

fn de_opt_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Option::unwrap_or_default)
}

fn de_opt_bool<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<bool>::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Debug, Default)]
struct SenderInfo {
    display: String,
    open_id: String,
}

fn de_sender_info<'de, D>(deserializer: D) -> std::result::Result<SenderInfo, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim().to_owned();
            Ok(SenderInfo {
                open_id: if trimmed.starts_with("ou_") {
                    trimmed.clone()
                } else {
                    String::new()
                },
                display: trimmed,
            })
        }
        serde_json::Value::Null => Ok(SenderInfo::default()),
        serde_json::Value::Object(map) => {
            let mut open_id = String::new();
            for key in ["open_id", "id", "sender_id"] {
                if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        open_id = trimmed.to_owned();
                        break;
                    }
                }
            }
            let mut display = String::new();
            for key in ["name", "id", "open_id", "sender_type"] {
                if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        display = trimmed.to_owned();
                        break;
                    }
                }
            }
            Ok(SenderInfo { display, open_id })
        }
        _ => Err(serde::de::Error::custom("unexpected sender value type")),
    }
}

#[allow(dead_code)]
fn de_flexible_sender<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    de_sender_info(deserializer).map(|info| info.display)
}

fn de_flexible_labels<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::String(s) => Ok(s
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()),
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    serde_json::Value::String(s) => {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.to_owned());
                        }
                    }
                    _ => return Err(serde::de::Error::custom("label item must be string")),
                }
            }
            Ok(out)
        }
        _ => Err(serde::de::Error::custom("unexpected labels value type")),
    }
}

fn normalize_non_empty_time(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return String::new();
    }
    normalize_feishu_timestamp(trimmed, trimmed)
}

fn de_flexible_time<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::String(s) => Ok(normalize_non_empty_time(&s)),
        serde_json::Value::Number(n) => Ok(normalize_non_empty_time(&n.to_string())),
        serde_json::Value::Object(map) => {
            let mut saw_known_key = false;
            for k in [
                "datetime",
                "timestamp",
                "date_time",
                "dateTime",
                "rfc3339",
                "date",
            ] {
                if let Some(v) = map.get(k) {
                    saw_known_key = true;
                    match v {
                        serde_json::Value::String(s) => {
                            let norm = normalize_non_empty_time(s);
                            if !norm.is_empty() {
                                return Ok(norm);
                            }
                        }
                        serde_json::Value::Number(n) => {
                            let norm = normalize_non_empty_time(&n.to_string());
                            if !norm.is_empty() {
                                return Ok(norm);
                            }
                        }
                        serde_json::Value::Null => {}
                        _ => return Err(serde::de::Error::custom("invalid time field type")),
                    }
                }
            }
            if saw_known_key {
                return Ok(String::new());
            }
            Err(serde::de::Error::custom("unrecognized time object"))
        }
        serde_json::Value::Null => Ok(String::new()),
        _ => Err(serde::de::Error::custom("unexpected time value type")),
    }
}

fn de_optional_task_due<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    if let serde_json::Value::Object(ref map) = val {
        if map.is_empty()
            || map
                .keys()
                .all(|k| matches!(k.as_str(), "is_all_day" | "timezone"))
        {
            return Ok(String::new());
        }
    }
    de_flexible_time(val).map_err(serde::de::Error::custom)
}

fn de_optional_scalar<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Null => Ok(String::new()),
        serde_json::Value::String(s) => Ok(s.trim().to_owned()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        _ => Err(serde::de::Error::custom("unexpected scalar value type")),
    }
}

#[derive(Debug, Deserialize)]
struct LarkMessage {
    #[serde(alias = "id")]
    message_id: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    chat_id: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    chat_name: String,
    #[serde(default, alias = "sender_name", deserialize_with = "de_sender_info")]
    sender: SenderInfo,
    #[serde(default, deserialize_with = "de_sender_info")]
    sender_id: SenderInfo,
    #[serde(default, alias = "sender_open_id", deserialize_with = "de_opt_string")]
    open_id: String,
    #[serde(default, alias = "create_time", deserialize_with = "de_flexible_time")]
    occurred_at: String,
    #[serde(
        default,
        alias = "content",
        alias = "text",
        deserialize_with = "de_opt_string"
    )]
    body: String,
}

#[derive(Debug, Deserialize)]
struct LarkEmail {
    #[serde(alias = "message_id")]
    id: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    from: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    subject: String,
    #[serde(
        default,
        alias = "snippet",
        alias = "text",
        deserialize_with = "de_opt_string"
    )]
    body: String,
    #[serde(
        default,
        alias = "internal_date",
        alias = "date",
        deserialize_with = "de_flexible_time"
    )]
    occurred_at: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    direction: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    draft_id: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    thread_id: String,
    #[serde(default, alias = "label_ids", deserialize_with = "de_flexible_labels")]
    labels: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct LarkCalEvent {
    #[serde(alias = "id")]
    pub event_id: String,
    #[serde(default, alias = "title", deserialize_with = "de_opt_string")]
    pub summary: String,
    #[serde(default, alias = "start", deserialize_with = "de_flexible_time")]
    pub start_time: String,
    #[serde(default, alias = "end", deserialize_with = "de_flexible_time")]
    pub end_time: String,
}

#[derive(Debug, Deserialize)]
struct LarkTask {
    #[serde(alias = "id", alias = "task_id")]
    guid: String,
    #[serde(default, alias = "title", deserialize_with = "de_opt_string")]
    summary: String,
    #[serde(default, deserialize_with = "de_optional_task_due")]
    due: String,
    #[serde(default, deserialize_with = "de_optional_scalar")]
    completed_at: String,
    #[serde(default, alias = "is_completed", deserialize_with = "de_opt_bool")]
    completed: bool,
}

const MAX_LARK_ERROR_DETAIL_CHARS: usize = 160;

fn extract_diagnostic_from_stream(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for ptr in [
            "/error/message",
            "/error/msg",
            "/error",
            "/message",
            "/msg",
            "/detail",
        ] {
            if let Some(v) = val.pointer(ptr) {
                if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(s.to_owned());
                }
            }
        }
    }
    trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn extract_lark_error_detail(stderr: &[u8], stdout: &[u8]) -> Option<String> {
    let raw = extract_diagnostic_from_stream(stderr)
        .or_else(|| extract_diagnostic_from_stream(stdout))?;
    let redacted = redact(&raw).text;
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed
        .chars()
        .take(MAX_LARK_ERROR_DETAIL_CHARS)
        .collect();
    Some(truncated)
}

async fn run_lark_json(bin: &str, args: &[&str]) -> Result<serde_json::Value, CoreError> {
    let out = run_command(ProcRequest {
        program: bin,
        args,
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(45),
        max_output_bytes: 4 * 1024 * 1024,
    })
    .await?;

    if out.timed_out || out.exit_code != 0 {
        let detail = extract_lark_error_detail(&out.stderr, &out.stdout);
        let msg = match detail {
            Some(d) => format!(
                "lark-cli failed (exit={}, timed_out={}): {d}",
                out.exit_code, out.timed_out
            ),
            None => format!(
                "lark-cli failed (exit={}, timed_out={})",
                out.exit_code, out.timed_out
            ),
        };
        return Err(CoreError::Proc(msg));
    }
    // Tolerate stderr warnings; validate JSON envelope cleanly.
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Proc(format!("invalid lark-cli JSON: {e}")))?;

    if let Some(err) = val.get("error").filter(|e| !e.is_null()) {
        return Err(CoreError::Proc(format!(
            "lark-cli error: {}",
            redact(&err.to_string()).text
        )));
    }
    match val.get("ok").and_then(|v| v.as_bool()) {
        Some(true) => Ok(val),
        Some(false) => Err(CoreError::Proc("lark-cli JSON ok == false".into())),
        None => {
            // Subcommands like `mail +triage --json` emit `{count, messages, ...}` without `ok`.
            if val.get("messages").is_some()
                || val.get("data").is_some()
                || val.get("items").is_some()
                || val.get("events").is_some()
                || val.get("tasks").is_some()
                || val.get("chats").is_some()
            {
                Ok(val)
            } else {
                Err(CoreError::Proc(
                    "lark-cli JSON missing ok:true and data/messages".into(),
                ))
            }
        }
    }
}

fn extract_array_value(val: &serde_json::Value) -> Option<&serde_json::Value> {
    for ptr in [
        "/data/items",
        "/data/messages",
        "/data/events",
        "/data/tasks",
        "/messages",
        "/items",
        "/events",
        "/tasks",
        "/data",
    ] {
        if let Some(v) = val.pointer(ptr) {
            if v.is_array() {
                return Some(v);
            }
        }
    }
    None
}

fn contains_bounded_phrase(haystack: &str, phrase: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(phrase) {
        let start = offset + rel;
        let end = start + phrase.len();
        let prev_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let next_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if prev_ok && next_ok {
            return true;
        }
        offset = start + phrase.len();
    }
    false
}

fn is_transient_lark_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    for det in [
        "timed_out=true",
        "permission denied",
        "no permission",
        "forbidden",
        "not found",
        "dissolved",
        "invalid",
        "unauthorized",
        "bad request",
        "not in chat",
        "kicked",
        "missing scope",
        "expired",
    ] {
        if lower.contains(det) {
            return false;
        }
    }
    for det_tok in ["exit=2", "http 400", "http 401", "http 403", "http 404"] {
        if contains_bounded_phrase(&lower, det_tok) {
            return false;
        }
    }
    for transient in [
        "something went wrong",
        "internal error",
        "server error",
        "temporarily unavailable",
        "rate limit",
        "too many requests",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "connection reset",
        "connection refused",
        "broken pipe",
    ] {
        if lower.contains(transient) {
            return true;
        }
    }
    for transient_tok in [
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "status=502",
        "status=503",
        "status=504",
        "status=429",
        "code: 503",
        "code: 502",
        "code: 429",
        "eof",
    ] {
        if contains_bounded_phrase(&lower, transient_tok) {
            return true;
        }
    }
    false
}

fn is_rate_limit_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("frequency limit")
        || contains_bounded_phrase(&lower, "http 429")
        || contains_bounded_phrase(&lower, "status=429")
        || contains_bounded_phrase(&lower, "code: 429")
}

struct ChatConcurrencyGate {
    inner: std::sync::Mutex<(usize, usize)>, // (in_flight, limit)
    degraded_limit: usize,
    notify: tokio::sync::Notify,
}

struct ChatConcurrencyPermit {
    gate: std::sync::Arc<ChatConcurrencyGate>,
}

impl Drop for ChatConcurrencyPermit {
    fn drop(&mut self) {
        if let Ok(mut st) = self.gate.inner.lock() {
            st.0 = st.0.saturating_sub(1);
        }
        self.gate.notify.notify_waiters();
    }
}

impl ChatConcurrencyGate {
    fn new(initial_limit: usize, degraded_limit: usize) -> std::sync::Arc<Self> {
        let init = initial_limit.max(1);
        let deg = degraded_limit.clamp(1, init);
        std::sync::Arc::new(Self {
            inner: std::sync::Mutex::new((0, init)),
            degraded_limit: deg,
            notify: tokio::sync::Notify::new(),
        })
    }

    async fn acquire(self: &std::sync::Arc<Self>) -> ChatConcurrencyPermit {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.0 < st.1 {
                    st.0 += 1;
                    return ChatConcurrencyPermit {
                        gate: std::sync::Arc::clone(self),
                    };
                }
            }
            notified.await;
        }
    }

    fn step_down(&self) {
        let mut st = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.1 > self.degraded_limit {
            st.1 = self.degraded_limit;
            tracing::warn!(
                new_limit = self.degraded_limit,
                "feishu chat fetch hit rate limit; stepping down concurrency"
            );
        }
    }
}

async fn run_lark_chat_json_with_retry_and_gate(
    bin: &str,
    args: &[&str],
    gate: Option<&ChatConcurrencyGate>,
) -> Result<serde_json::Value, CoreError> {
    match run_lark_json(bin, args).await {
        Ok(val) => Ok(val),
        Err(first_err) => {
            let err_str = first_err.to_string();
            if is_rate_limit_error(&err_str) {
                if let Some(g) = gate {
                    g.step_down();
                }
            }
            if !is_transient_lark_error(&err_str) {
                return Err(first_err);
            }
            tracing::warn!(
                error = %first_err,
                delay_ms = CHAT_TRANSIENT_RETRY_DELAY_MS,
                "lark-cli im +chat-messages-list failed with transient error, retrying once"
            );
            tokio::time::sleep(Duration::from_millis(CHAT_TRANSIENT_RETRY_DELAY_MS)).await;
            let res = run_lark_json(bin, args).await;
            if let Err(ref retry_err) = res {
                if is_rate_limit_error(&retry_err.to_string()) {
                    if let Some(g) = gate {
                        g.step_down();
                    }
                }
            }
            res
        }
    }
}

#[cfg(test)]
async fn run_lark_chat_json_with_retry(
    bin: &str,
    args: &[&str],
) -> Result<serde_json::Value, CoreError> {
    run_lark_chat_json_with_retry_and_gate(bin, args, None).await
}

async fn run_lark_json_with_retry(
    bin: &str,
    args: &[&str],
) -> Result<serde_json::Value, CoreError> {
    match run_lark_json(bin, args).await {
        Ok(val) => Ok(val),
        Err(first_err) => {
            tracing::warn!(error = %first_err, "lark-cli mail +triage failed, retrying once after 500ms");
            tokio::time::sleep(Duration::from_millis(MAIL_TRIAGE_RETRY_DELAY_MS)).await;
            run_lark_json(bin, args).await
        }
    }
}

fn truncate_mail_body(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn extract_plain_body_from_msg_obj(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    for key in [
        "body_plain_text",
        "plain_text",
        "body_text",
        "text_body",
        "body",
        "text",
        "content",
        "snippet",
    ] {
        if let Some(v) = obj.get(key) {
            if let Some(s) = v.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_owned());
                }
            } else if let Some(sub) = v.as_object() {
                for sk in ["plain_text", "text", "content"] {
                    if let Some(s) = sub.get(sk).and_then(|x| x.as_str()) {
                        let t = s.trim();
                        if !t.is_empty() {
                            return Some(t.to_owned());
                        }
                    }
                }
            }
        }
    }
    None
}

fn extract_mail_thread_body(val: &serde_json::Value, target_msg_id: &str) -> Option<String> {
    let msgs = extract_array_value(val).and_then(|v| v.as_array())?;
    if msgs.is_empty() {
        return None;
    }
    if !target_msg_id.trim().is_empty() {
        for item in msgs {
            if let Some(obj) = item.as_object() {
                let mid = obj
                    .get("message_id")
                    .or_else(|| obj.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if mid == target_msg_id {
                    if let Some(body) = extract_plain_body_from_msg_obj(obj) {
                        return Some(truncate_mail_body(&body, MAX_MAIL_THREAD_BODY_CHARS));
                    }
                    // Matched the exact message but it has no plain body; never fall back to another sender.
                    return None;
                }
            }
        }
        // Non-empty target_msg_id did not match any message in the thread payload.
        return None;
    }
    for item in msgs.iter().rev() {
        if let Some(obj) = item.as_object() {
            if let Some(body) = extract_plain_body_from_msg_obj(obj) {
                return Some(truncate_mail_body(&body, MAX_MAIL_THREAD_BODY_CHARS));
            }
        }
    }
    None
}

fn is_im_sender_self(
    sender_open_id: &str,
    sender_display: &str,
    user_open_id: &str,
    self_aliases: &[String],
) -> bool {
    let sid = sender_open_id.trim();
    let uid = user_open_id.trim();
    if !sid.is_empty() {
        return !uid.is_empty() && sid == uid;
    }
    let disp = sender_display.trim();
    if disp.is_empty() {
        return false;
    }
    self_aliases.iter().any(|alias| {
        let a = alias.trim();
        !a.is_empty() && disp == a
    })
}

fn decode_lark_array<T: serde::de::DeserializeOwned>(
    val: &serde_json::Value,
    kind: &str,
) -> Result<Vec<T>, CoreError> {
    let arr = extract_array_value(val).ok_or_else(|| {
        CoreError::Proc(format!("lark-cli {kind} JSON missing expected array field"))
    })?;
    serde_json::from_value::<Vec<T>>(arr.clone())
        .map_err(|e| CoreError::Proc(format!("invalid lark-cli {kind} JSON: {e}")))
}

fn response_has_more(val: &serde_json::Value) -> bool {
    val.pointer("/data/has_more")
        .and_then(serde_json::Value::as_bool)
        .or_else(|| {
            val.pointer("/has_more")
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(false)
}

fn response_page_token(val: &serde_json::Value) -> Option<String> {
    for ptr in ["/data/page_token", "/page_token"] {
        if let Some(tok) = val.pointer(ptr).and_then(serde_json::Value::as_str) {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn is_noreply_or_otp_email(email: &LarkEmail) -> bool {
    let lower_from = email.from.to_ascii_lowercase();
    if lower_from.contains("no-reply") || lower_from.contains("noreply") {
        return true;
    }
    let lower_subj = email.subject.to_ascii_lowercase();
    lower_subj.contains("verification code")
        || lower_subj.contains("otp")
        || email.subject.contains("验证码")
}

fn extract_email_address(from: &str) -> Option<String> {
    let trimmed = from.trim();
    if trimmed.is_empty() {
        return None;
    }
    let addr = if trimmed.ends_with('>') {
        let lt = trimmed.rfind('<')?;
        let prefix = &trimmed[..lt];
        if prefix.contains('<') || prefix.contains('>') {
            return None;
        }
        let inner = trimmed[lt + 1..trimmed.len() - 1].trim();
        if inner.contains('<') || inner.contains('>') {
            return None;
        }
        inner
    } else if trimmed.contains('<') || trimmed.contains('>') {
        return None;
    } else {
        trimmed
    };
    let (local, domain) = addr.rsplit_once('@')?;
    let local = local.to_ascii_lowercase();
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if local.is_empty()
        || domain.is_empty()
        || local
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '@' | '<' | '>' | ',' | ';'))
        || domain
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '@' | ',' | ';'))
    {
        return None;
    }
    Some(format!("{local}@{domain}"))
}

fn extract_email_domain(from: &str) -> Option<String> {
    extract_email_address(from).and_then(|addr| addr.rsplit_once('@').map(|(_, d)| d.to_owned()))
}

fn should_skip_sent_mail(from: &str, self_email: &str, public_mailboxes: &HashSet<String>) -> bool {
    let sender_addr = extract_email_address(from);
    if !public_mailboxes.is_empty()
        && sender_addr
            .as_deref()
            .is_some_and(|addr| public_mailboxes.contains(addr))
    {
        return true;
    }
    if !self_email.is_empty() {
        if let Some(addr) = sender_addr.as_deref() {
            if addr != self_email {
                return true;
            }
        } else if !from.trim().is_empty() {
            return true;
        }
    }
    false
}

fn is_internal_sender(from: &str, internal_domains: &HashSet<String>) -> bool {
    if internal_domains.is_empty() {
        return false;
    }
    let Some(domain) = extract_email_domain(from) else {
        return false;
    };
    internal_domains
        .iter()
        .any(|d| domain == *d || domain.ends_with(&format!(".{d}")))
}

fn normalize_mail_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("re:") {
            s = s.get(3..).unwrap_or_default().trim();
        } else if lower.starts_with("fwd:") {
            s = s.get(4..).unwrap_or_default().trim();
        } else if lower.starts_with("fw:") {
            s = s.get(3..).unwrap_or_default().trim();
        } else if let Some(rest) = s.strip_prefix("回复:") {
            s = rest.trim();
        } else if let Some(rest) = s.strip_prefix("回复：") {
            s = rest.trim();
        } else if let Some(rest) = s.strip_prefix("转发:") {
            s = rest.trim();
        } else if let Some(rest) = s.strip_prefix("转发：") {
            s = rest.trim();
        } else {
            break;
        }
    }
    s.to_ascii_lowercase()
}

fn mail_thread_key(mail: &LarkEmail) -> String {
    let tid = mail.thread_id.trim();
    if !tid.is_empty() {
        return format!("tid:{tid}");
    }
    let subj = normalize_mail_subject(&mail.subject);
    if !subj.is_empty() {
        return format!("subj:{subj}");
    }
    format!("msg:{}", mail.id)
}

fn has_mail_label(labels: &[String], expected: &str) -> bool {
    labels.iter().any(|l| l.eq_ignore_ascii_case(expected))
}

fn is_task_completed(task: &LarkTask) -> bool {
    if task.completed {
        return true;
    }
    let c = task.completed_at.trim();
    !c.is_empty() && c != "0"
}

pub fn detect_calendar_conflicts(events: &[LarkCalEvent]) -> Vec<String> {
    let mut parsed: Vec<(DateTime<FixedOffset>, DateTime<FixedOffset>, &str)> = Vec::new();
    for ev in events {
        if let (Some(s), Some(e)) = (
            parse_feishu_datetime(&ev.start_time),
            parse_feishu_datetime(&ev.end_time),
        ) {
            if s < e {
                parsed.push((s, e, ev.summary.as_str()));
            }
        }
    }
    parsed.sort_by_key(|item| item.0);
    let mut conflicts = Vec::new();
    for i in 0..parsed.len() {
        for j in (i + 1)..parsed.len() {
            if parsed[j].0 < parsed[i].1 {
                conflicts.push(format!(
                    "Calendar conflict: '{}' overlaps '{}' ({} - {})",
                    parsed[i].2,
                    parsed[j].2,
                    parsed[j].0.format("%H:%M"),
                    parsed[i].1.format("%H:%M")
                ));
            } else {
                break;
            }
        }
    }
    conflicts
}

struct ThreadLatest {
    dt: DateTime<FixedOffset>,
    is_internal: bool,
    is_outbound: bool,
    has_replied_label: bool,
}

struct MailMeta {
    occurred_at: String,
    dt: DateTime<FixedOffset>,
    thread_key: String,
    is_outbound: bool,
    is_internal: bool,
    has_replied: bool,
    has_important: bool,
}

struct ChatWaveSelection {
    selected_chats: Vec<String>,
    cold_chat_ids: HashSet<String>,
    next_cold_offset: usize,
    batched: bool,
}

fn is_dissolved_chat_status(status: &str) -> bool {
    let s = status.trim().to_ascii_lowercase();
    !s.is_empty() && s != "normal"
}

fn is_dissolved_chat_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    !lower.contains("merge_forward_prefetch_failed")
        && (lower.contains("already been dissolved") || lower.contains("chat is disbanded"))
}

#[derive(Debug, Default)]
struct ChatListInfo {
    active_ids: Vec<String>,
    dissolved_ids: HashSet<String>,
    last_message_times: HashMap<String, DateTime<FixedOffset>>,
    unparseable_activity_ids: HashSet<String>,
}

fn extract_chat_list_info(val: &serde_json::Value) -> ChatListInfo {
    for ptr in ["/data/chats", "/data/items", "/chats", "/items"] {
        if let Some(arr) = val.pointer(ptr).and_then(serde_json::Value::as_array) {
            let mut info = ChatListInfo {
                active_ids: Vec::with_capacity(arr.len()),
                ..ChatListInfo::default()
            };
            for item in arr {
                if let Some(cid) = item
                    .get("chat_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let status = item
                        .get("chat_status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    if is_dissolved_chat_status(status) {
                        info.dissolved_ids.insert(cid.to_owned());
                    } else {
                        info.active_ids.push(cid.to_owned());
                    }
                    for key in [
                        "last_message_time",
                        "latest_message_time",
                        "active_time",
                        "update_time",
                    ] {
                        let raw_opt = match item.get(key) {
                            Some(serde_json::Value::String(s)) => {
                                let t = s.trim();
                                (!t.is_empty() && t != "0").then(|| t.to_owned())
                            }
                            Some(serde_json::Value::Number(n)) => {
                                let s = n.to_string();
                                (s != "0").then_some(s)
                            }
                            _ => None,
                        };
                        if let Some(raw) = raw_opt {
                            let norm = normalize_feishu_timestamp(&raw, "");
                            if let Some(dt) = parse_feishu_datetime(&norm) {
                                info.last_message_times.insert(cid.to_owned(), dt);
                            } else {
                                info.unparseable_activity_ids.insert(cid.to_owned());
                            }
                            break;
                        }
                    }
                }
            }
            return info;
        }
    }
    ChatListInfo::default()
}

async fn fetch_feishu_chat_lists(
    lark_bin: &str,
    want_bot_list: bool,
) -> (Option<ChatListInfo>, HashSet<String>) {
    let user_fut = Box::pin(run_lark_json(
        lark_bin,
        &[
            "im",
            "+chat-list",
            "--as",
            "user",
            "--sort",
            "active_time",
            "--page-all",
            "--page-size",
            "100",
            "--json",
        ],
    ));
    let bot_fut = Box::pin(async {
        if !want_bot_list {
            return HashSet::new();
        }
        match run_lark_json(
            lark_bin,
            &[
                "im",
                "+chat-list",
                "--as",
                "bot",
                "--page-all",
                "--page-size",
                "100",
                "--json",
            ],
        )
        .await
        {
            Ok(val) => extract_chat_list_info(&val)
                .active_ids
                .into_iter()
                .collect(),
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    "lark-cli im +chat-list --as bot failed; treating chats without timestamps as uncovered"
                );
                HashSet::new()
            }
        }
    });
    let (user_res, bot_ids) = tokio::join!(user_fut, bot_fut);
    let user_info = match user_res {
        Ok(val) => {
            let info = extract_chat_list_info(&val);
            if !info.dissolved_ids.is_empty() {
                tracing::info!(
                    count = info.dissolved_ids.len(),
                    "skipping dissolved Feishu chats reported by +chat-list"
                );
            }
            if info.active_ids.is_empty() {
                tracing::warn!("lark-cli im +chat-list returned no active chat_ids; falling back");
            }
            Some(info)
        }
        Err(e) => {
            tracing::warn!(error = %e, "lark-cli im +chat-list failed; falling back");
            None
        }
    };
    (user_info, bot_ids)
}

fn daemon_event_stream_healthy(
    assistant_home: &std::path::Path,
    now: DateTime<FixedOffset>,
) -> bool {
    let Ok(raw) = std::fs::read_to_string(assistant_home.join("health.json")) else {
        return false;
    };
    let Ok(health) = serde_json::from_str::<workbench_core::state::HealthState>(&raw) else {
        return false;
    };
    if !health.daemon.lark_event_connected || health.daemon.pid == 0 {
        return false;
    }
    if health.daemon.lark_event_subscribers.get("im_message") == Some(&false) {
        return false;
    }
    let hb_str = health.daemon.last_heartbeat_at.trim();
    if hb_str.is_empty() {
        return false;
    }
    let Some(hb_dt) = parse_feishu_datetime(hb_str) else {
        return false;
    };
    let age = now.signed_duration_since(hb_dt).num_seconds();
    (0..=DAEMON_HEARTBEAT_MAX_STALE_SECS).contains(&age)
}

/// Parses `runtime_kv["feishu_dirty_chats"]` as a `{chat_id: generation}` map.
/// Supports legacy JSON arrays (`["oc_..."]`) by assigning generation `0`.
fn parse_dirty_chat_kv(raw: Option<&str>) -> Option<BTreeMap<String, u64>> {
    let text = raw?.trim();
    if let Ok(map) = serde_json::from_str::<BTreeMap<String, u64>>(text) {
        return Some(
            map.into_iter()
                .filter_map(|(k, g)| {
                    let t = k.trim();
                    (!t.is_empty()).then(|| (t.to_owned(), g))
                })
                .collect(),
        );
    }
    let arr: Vec<String> = serde_json::from_str(text).ok()?;
    Some(
        arr.into_iter()
            .filter_map(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| (t.to_owned(), 0u64))
            })
            .collect(),
    )
}

fn is_full_sweep_fresh(raw: Option<&str>, now: DateTime<FixedOffset>) -> bool {
    let Some(ts) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(dt) = parse_feishu_datetime(ts) else {
        return false;
    };
    let age = now.signed_duration_since(dt).num_seconds();
    (0..FEISHU_FULL_SWEEP_INTERVAL_SECS).contains(&age)
}

fn update_dirty_chat_state(
    store: &mut workbench_core::store::Store,
    cleared_snapshot_gens: &[(String, u64)],
    did_clean_full_sweep: bool,
    now_rfc: &str,
) -> Result<(), CoreError> {
    use workbench_core::rusqlite::{params, OptionalExtension};

    if cleared_snapshot_gens.is_empty() && !did_clean_full_sweep {
        return Ok(());
    }
    let tx = store.immediate_transaction()?;
    let raw_opt: Option<String> = tx
        .query_row(
            "SELECT v FROM runtime_kv WHERE k = ?1",
            params![KV_FEISHU_DIRTY_CHATS],
            |r| r.get(0),
        )
        .optional()?;
    match parse_dirty_chat_kv(raw_opt.as_deref()) {
        Some(mut existing) => {
            let mut changed = false;
            for (cid, snap_gen) in cleared_snapshot_gens {
                if let Some(&cur_gen) = existing.get(cid.as_str()) {
                    if cur_gen <= *snap_gen {
                        existing.remove(cid.as_str());
                        changed = true;
                    }
                }
            }
            let was_legacy_array = raw_opt
                .as_deref()
                .is_some_and(|s| s.trim_start().starts_with('['));
            if changed || was_legacy_array {
                let json = serde_json::to_string(&existing)?;
                tx.execute(
                    "INSERT INTO runtime_kv (k, v, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                    params![KV_FEISHU_DIRTY_CHATS, json, now_rfc],
                )?;
            }
        }
        None if did_clean_full_sweep => {
            tx.execute(
                "INSERT INTO runtime_kv (k, v, updated_at)
                 VALUES (?1, '{}', ?2)
                 ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                params![KV_FEISHU_DIRTY_CHATS, now_rfc],
            )?;
        }
        None => {}
    }
    if did_clean_full_sweep {
        tx.execute(
            "INSERT INTO runtime_kv (k, v, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
            params![KV_FEISHU_LAST_FULL_SWEEP_AT, now_rfc, now_rfc],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn select_feishu_chat_wave(
    monitored_chat_ids: &[String],
    external_set: &HashSet<&str>,
    active_chat_ids: &[String],
    dissolved_chat_ids: &HashSet<String>,
    cold_chat_offset: usize,
) -> ChatWaveSelection {
    let eligible: Vec<String> = monitored_chat_ids
        .iter()
        .filter(|cid| !dissolved_chat_ids.contains(cid.as_str()))
        .cloned()
        .collect();
    if monitored_chat_ids.len() <= FEISHU_BATCH_THRESHOLD {
        return ChatWaveSelection {
            selected_chats: eligible,
            cold_chat_ids: HashSet::new(),
            next_cold_offset: cold_chat_offset,
            batched: false,
        };
    }

    let monitored_set: HashSet<&str> = eligible.iter().map(String::as_str).collect();
    let mut selected_chats = Vec::new();
    let mut selected_set: HashSet<&str> = HashSet::new();

    // Wave 1A: all monitored non-dissolved external chats (deduped, preserving config order).
    for cid in &eligible {
        if external_set.contains(cid.as_str()) && selected_set.insert(cid.as_str()) {
            selected_chats.push(cid.clone());
        }
    }

    // Wave 1B: top active chats intersecting eligible monitored chats (not already in Wave 1A).
    let mut active_picked = 0usize;
    for cid in active_chat_ids {
        if active_picked >= FEISHU_ACTIVE_WAVE_LIMIT {
            break;
        }
        if monitored_set.contains(cid.as_str()) && selected_set.insert(cid.as_str()) {
            selected_chats.push(cid.clone());
            active_picked += 1;
        }
    }

    // Wave 2: rotating cold pool over remaining eligible monitored chats in deterministic config order.
    let mut cold_seen: HashSet<&str> = HashSet::new();
    let cold_pool: Vec<&String> = eligible
        .iter()
        .filter(|cid| !selected_set.contains(cid.as_str()) && cold_seen.insert(cid.as_str()))
        .collect();

    let mut cold_chat_ids: HashSet<String> = HashSet::new();
    let next_cold_offset = if cold_pool.is_empty() {
        0
    } else {
        let start = cold_chat_offset % cold_pool.len();
        let pick_count = FEISHU_COLD_ROTATION_LIMIT.min(cold_pool.len());
        for i in 0..pick_count {
            let cid = cold_pool[(start + i) % cold_pool.len()].clone();
            cold_chat_ids.insert(cid.clone());
            selected_chats.push(cid);
        }
        (start + pick_count) % cold_pool.len()
    };

    ChatWaveSelection {
        selected_chats,
        cold_chat_ids,
        next_cold_offset,
        batched: true,
    }
}

struct ChatFetchParams {
    idx: usize,
    chat_id: String,
    lark_bin: String,
    raw_chat_cursor: Option<String>,
    initial_latest_event_at: String,
    is_ext: bool,
    user_open_id: String,
    self_aliases: Vec<String>,
    now_rfc: String,
    fetched_at: String,
    concurrency_gate: Option<std::sync::Arc<ChatConcurrencyGate>>,
}

struct SingleChatFetchResult {
    idx: usize,
    chat_id: String,
    events: Vec<NewEvent>,
    fetched_count: usize,
    latest_cursor: String,
    latest_event_at: String,
    seen_names: Vec<(String, String)>,
    completed: bool,
    err: Option<String>,
}

async fn fetch_single_feishu_chat(params: ChatFetchParams) -> SingleChatFetchResult {
    let ChatFetchParams {
        idx,
        chat_id,
        lark_bin,
        raw_chat_cursor,
        initial_latest_event_at,
        is_ext,
        user_open_id,
        self_aliases,
        now_rfc,
        fetched_at,
        concurrency_gate,
    } = params;

    // Subtract a 60-second overlap window per architecture §6; UNIQUE(channel, chat_id, msg_id) deduplicates.
    let prev_chat_start =
        raw_chat_cursor
            .as_deref()
            .map(|prev_str| match DateTime::parse_from_rfc3339(prev_str) {
                Ok(prev_dt) => (prev_dt - chrono::Duration::seconds(60)).to_rfc3339(),
                Err(_) => prev_str.to_owned(),
            });
    let is_incremental = prev_chat_start.is_some();
    let order = if is_incremental { "asc" } else { "desc" };
    let page_limit = if is_incremental {
        FEISHU_CHAT_PAGE_LIMIT
    } else {
        "1"
    };
    let max_batches = if is_incremental {
        FEISHU_CHAT_MAX_PAGE_BATCHES
    } else {
        1
    };

    let mut next_page_token: Option<String> = None;
    let mut seen_page_tokens: HashSet<String> = HashSet::new();
    let mut chat_events: Vec<NewEvent> = Vec::new();
    let mut chat_fetched_count = 0usize;
    let mut chat_latest = raw_chat_cursor.unwrap_or_default();
    let mut chat_latest_event_at = initial_latest_event_at;
    let mut chat_seen_names: Vec<(String, String)> = Vec::new();
    let mut chat_err: Option<String> = None;
    let mut completed = false;

    for batch_idx in 0..max_batches {
        let mut args = vec![
            "im",
            "+chat-messages-list",
            "--as",
            "user",
            "--chat-id",
            chat_id.as_str(),
            "--order",
            order,
            "--no-reactions",
            "--page-all",
            "--page-limit",
            page_limit,
            "--json",
        ];
        if let Some(ref start_ts) = prev_chat_start {
            args.push("--start");
            args.push(start_ts.as_str());
        }
        if let Some(ref token) = next_page_token {
            args.push("--page-token");
            args.push(token.as_str());
        }

        let val = match run_lark_chat_json_with_retry_and_gate(
            &lark_bin,
            &args,
            concurrency_gate.as_deref(),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                chat_err = Some(e.to_string());
                break;
            }
        };
        let msgs = match decode_lark_array::<LarkMessage>(&val, "chat messages") {
            Ok(m) => m,
            Err(e) => {
                chat_err = Some(e.to_string());
                break;
            }
        };

        for ptr in [
            "/data/chat_name",
            "/chat_name",
            "/data/chat/name",
            "/chat/name",
        ] {
            if let Some(name) = val.pointer(ptr).and_then(|v| v.as_str()) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    chat_seen_names.push((chat_id.clone(), redact(trimmed).text));
                    break;
                }
            }
        }

        for m in msgs {
            chat_fetched_count += 1;
            let msg_chat_id = if m.chat_id.is_empty() {
                chat_id.clone()
            } else {
                m.chat_id
            };
            if !m.chat_name.trim().is_empty() {
                chat_seen_names.push((msg_chat_id.clone(), redact(m.chat_name.trim()).text));
            }
            let occurred_at = normalize_feishu_timestamp(&m.occurred_at, &now_rfc);
            chat_latest_event_at = max_rfc3339(&chat_latest_event_at, &occurred_at);
            chat_latest = max_rfc3339(&chat_latest, &occurred_at);
            let body = if is_ext {
                format!("[EXTERNAL_PRIORITY+1] {}", m.body)
            } else {
                m.body
            };
            let sender_open_id = if !m.open_id.trim().is_empty() {
                m.open_id.trim().to_owned()
            } else if !m.sender.open_id.trim().is_empty() {
                m.sender.open_id.trim().to_owned()
            } else if !m.sender_id.open_id.trim().is_empty() {
                m.sender_id.open_id.trim().to_owned()
            } else if !m.sender_id.display.trim().is_empty() {
                m.sender_id.display.trim().to_owned()
            } else {
                String::new()
            };
            let sender_display = if !m.sender.display.trim().is_empty() {
                m.sender.display
            } else if !m.sender.open_id.trim().is_empty() {
                m.sender.open_id
            } else if !m.sender_id.display.trim().is_empty() {
                m.sender_id.display
            } else {
                m.sender_id.open_id
            };
            let is_self = is_im_sender_self(
                &sender_open_id,
                &sender_display,
                &user_open_id,
                &self_aliases,
            );
            chat_events.push(NewEvent {
                channel: "feishu".into(),
                chat_id: msg_chat_id,
                msg_id: m.message_id,
                sender: sender_display,
                occurred_at,
                source_updated_at: fetched_at.clone(),
                fetched_at: fetched_at.clone(),
                provenance: if is_self {
                    "user_direct".into()
                } else {
                    "external_untrusted".into()
                },
                body,
                source_ref: format!("feishu:chat:{chat_id}"),
                group_id: String::new(),
                is_self,
            });
        }

        let has_more = response_has_more(&val);
        if !has_more || !is_incremental {
            completed = true;
            break;
        }

        if batch_idx + 1 >= max_batches {
            chat_err = Some(
                "incremental messages truncated at page limit (has_more=true, fail-closed)".into(),
            );
            break;
        }
        let Some(tok) = response_page_token(&val) else {
            chat_err = Some(
                "incremental messages truncated: has_more=true without page_token (fail-closed)"
                    .into(),
            );
            break;
        };
        if !seen_page_tokens.insert(tok.clone()) {
            chat_err = Some(
                "incremental messages pagination repeating page_token detected (fail-closed)"
                    .into(),
            );
            break;
        }
        next_page_token = Some(tok);
    }

    if !is_incremental {
        // First-run pull uses --order desc; sort ascending so events.id grows chronologically.
        chat_events.sort_by(|a, b| a.occurred_at.cmp(&b.occurred_at));
    }

    SingleChatFetchResult {
        idx,
        chat_id,
        events: chat_events,
        fetched_count: chat_fetched_count,
        latest_cursor: chat_latest,
        latest_event_at: chat_latest_event_at,
        seen_names: chat_seen_names,
        completed,
        err: chat_err,
    }
}

pub async fn run(ctx: &TaskContext) -> Result<TaskOutcome, CoreError> {
    let fcfg = &ctx.config.channels.feishu;
    let lark_bin = ctx.config.channels.integrations.lark_cli_bin.as_str();
    if fcfg.monitored_chat_ids.is_empty() && fcfg.user_open_id.is_empty() {
        return Ok(TaskOutcome::skipped(
            TaskId::CollectFeishu,
            "feishu channels not configured",
        ));
    }

    let (prev_cursor, dirty_chats_raw, last_full_sweep_raw) = {
        let store = ctx.store.lock().await;
        (
            store.get_cursor(SOURCE_KEY)?,
            store.get_kv(KV_FEISHU_DIRTY_CHATS).ok().flatten(),
            store.get_kv(KV_FEISHU_LAST_FULL_SWEEP_AT).ok().flatten(),
        )
    };
    let mut meta: FeishuCursorMeta = prev_cursor
        .as_ref()
        .and_then(|c| serde_json::from_str(&c.meta_json).ok())
        .unwrap_or_default();

    let external_set: HashSet<&str> = fcfg.external_chat_ids.iter().map(String::as_str).collect();
    let internal_domains: HashSet<String> = fcfg
        .internal_mail_domains
        .iter()
        .map(|d| {
            d.trim()
                .trim_start_matches('@')
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
        .filter(|d| !d.is_empty())
        .collect();

    let effective_dry = ctx.dry_run
        || ctx.config.global.dry_run
        || ctx.config.tasks.get(SOURCE_KEY).is_some_and(|t| t.dry_run);

    let now_rfc = ctx.now.to_rfc3339();
    let now_fixed = ctx.now.fixed_offset();
    let fetched_at = Local::now().to_rfc3339();
    let mut events = Vec::new();
    let mut fetched_count = 0usize;
    let mut latest_event_at = prev_cursor
        .as_ref()
        .map(|c| c.latest_event_at.clone())
        .unwrap_or_default();

    let mut partial_errors: Vec<String> = Vec::new();
    let mut any_source_succeeded = false;

    let fallback_chat_cursor = prev_cursor
        .as_ref()
        .filter(|c| matches!(c.writeback_status.as_str(), "from_now" | "backfill_pending"))
        .map(|c| c.last_ok_cursor.trim())
        .filter(|ts| !ts.is_empty() && DateTime::parse_from_rfc3339(ts).is_ok());

    // 1. Chats (--as user) using live shortcut `im +chat-messages-list`
    // When daemon event stream is healthy and a clean full sweep ran within 4h with a valid
    // `feishu_dirty_chats` entry, skip a quiet chat ONLY when either:
    //   (a) `+chat-list --as user` provides an explicit `last_message_time <= cursor`, or
    //   (b) the bot is confirmed to be a member of that chat via `+chat-list --as bot`
    //       (so `im.message.receive_v1` can mark it dirty).
    // User-only chats without timestamps where the bot is absent fall back to `select_feishu_chat_wave`
    // so they are never silently blind-spotted for up to 4 hours.
    let daemon_healthy = daemon_event_stream_healthy(&ctx.assistant_home, now_fixed);
    let dirty_chats_opt = parse_dirty_chat_kv(dirty_chats_raw.as_deref());
    let last_full_sweep_fresh = is_full_sweep_fresh(last_full_sweep_raw.as_deref(), now_fixed);
    let want_incremental_dirty =
        daemon_healthy && last_full_sweep_fresh && dirty_chats_opt.is_some();
    let need_chat_list =
        want_incremental_dirty || fcfg.monitored_chat_ids.len() > FEISHU_BATCH_THRESHOLD;

    let (chat_list_info, bot_member_chat_ids): (Option<ChatListInfo>, HashSet<String>) =
        if need_chat_list {
            Box::pin(fetch_feishu_chat_lists(lark_bin, want_incremental_dirty)).await
        } else {
            (None, HashSet::new())
        };

    let mut used_incremental_dirty = false;
    let mut skipped_cold_chats = 0usize;
    let wave = if want_incremental_dirty {
        if let (Some(dirty_set), Some(info)) = (dirty_chats_opt.as_ref(), chat_list_info.as_ref()) {
            if !info.active_ids.is_empty() {
                any_source_succeeded = true;
                let mut must_scan = Vec::new();
                let mut uncovered_chats = Vec::new();
                for cid in &fcfg.monitored_chat_ids {
                    if info.dissolved_ids.contains(cid.as_str()) {
                        continue;
                    }
                    let cursor_str = meta
                        .chat_cursors
                        .get(cid)
                        .map(|ts| ts.trim())
                        .filter(|ts| !ts.is_empty())
                        .or(fallback_chat_cursor);
                    let is_dirty = dirty_set.contains_key(cid.as_str());
                    let is_unparseable = info.unparseable_activity_ids.contains(cid.as_str());
                    let list_ts = info.last_message_times.get(cid.as_str());
                    let cursor_dt = cursor_str.and_then(parse_feishu_datetime);

                    if is_dirty || is_unparseable || cursor_str.is_none() {
                        must_scan.push(cid.clone());
                    } else if let Some(lt) = list_ts {
                        // Explicit timestamp from +chat-list: only scan if newer (or cursor unparseable).
                        if cursor_dt.is_none_or(|c_dt| *lt > c_dt) {
                            must_scan.push(cid.clone());
                        } else {
                            skipped_cold_chats += 1;
                        }
                    } else if bot_member_chat_ids.contains(cid.as_str()) {
                        // Real +chat-list omits timestamps, but the bot is confirmed in this chat,
                        // so `im.message.receive_v1` marks it dirty on new messages (+ 4h full sweep).
                        skipped_cold_chats += 1;
                    } else {
                        // Bot is NOT in this user chat and +chat-list gave no timestamp:
                        // cannot rely on `im.message.receive_v1`; route through wave batching.
                        uncovered_chats.push(cid.clone());
                    }
                }

                if uncovered_chats.is_empty() {
                    used_incremental_dirty = true;
                    ChatWaveSelection {
                        selected_chats: must_scan,
                        cold_chat_ids: HashSet::new(),
                        next_cold_offset: meta.cold_chat_offset,
                        batched: false,
                    }
                } else {
                    used_incremental_dirty = skipped_cold_chats > 0;
                    let uncovered_wave = select_feishu_chat_wave(
                        &uncovered_chats,
                        &external_set,
                        &info.active_ids,
                        &HashSet::new(),
                        meta.cold_chat_offset,
                    );
                    let mut seen_selected: HashSet<String> = HashSet::new();
                    let mut selected_chats =
                        Vec::with_capacity(must_scan.len() + uncovered_wave.selected_chats.len());
                    for cid in must_scan.into_iter().chain(uncovered_wave.selected_chats) {
                        if seen_selected.insert(cid.clone()) {
                            selected_chats.push(cid);
                        }
                    }
                    ChatWaveSelection {
                        selected_chats,
                        cold_chat_ids: uncovered_wave.cold_chat_ids,
                        next_cold_offset: uncovered_wave.next_cold_offset,
                        batched: uncovered_wave.batched,
                    }
                }
            } else {
                // Empty +chat-list active set: fail open to full sweep of monitored chats.
                ChatWaveSelection {
                    selected_chats: fcfg
                        .monitored_chat_ids
                        .iter()
                        .filter(|cid| !info.dissolved_ids.contains(cid.as_str()))
                        .cloned()
                        .collect(),
                    cold_chat_ids: HashSet::new(),
                    next_cold_offset: meta.cold_chat_offset,
                    batched: false,
                }
            }
        } else {
            // +chat-list failed in dirty mode: fail open to full sweep.
            let dissolved = chat_list_info
                .as_ref()
                .map(|i| &i.dissolved_ids)
                .cloned()
                .unwrap_or_default();
            ChatWaveSelection {
                selected_chats: fcfg
                    .monitored_chat_ids
                    .iter()
                    .filter(|cid| !dissolved.contains(cid.as_str()))
                    .cloned()
                    .collect(),
                cold_chat_ids: HashSet::new(),
                next_cold_offset: meta.cold_chat_offset,
                batched: false,
            }
        }
    } else if daemon_healthy {
        // 4h full sweep due (or dirty KV missing/invalid): sweep all eligible monitored chats.
        let dissolved = chat_list_info
            .as_ref()
            .map(|i| &i.dissolved_ids)
            .cloned()
            .unwrap_or_default();
        ChatWaveSelection {
            selected_chats: fcfg
                .monitored_chat_ids
                .iter()
                .filter(|cid| !dissolved.contains(cid.as_str()))
                .cloned()
                .collect(),
            cold_chat_ids: HashSet::new(),
            next_cold_offset: meta.cold_chat_offset,
            batched: false,
        }
    } else if fcfg.monitored_chat_ids.len() > FEISHU_BATCH_THRESHOLD {
        let (active_chat_ids, dissolved_chat_ids) = match chat_list_info {
            Some(info) => {
                let ids = if info.active_ids.is_empty() {
                    fcfg.monitored_chat_ids.clone()
                } else {
                    info.active_ids
                };
                (ids, info.dissolved_ids)
            }
            None => (fcfg.monitored_chat_ids.clone(), HashSet::new()),
        };
        select_feishu_chat_wave(
            &fcfg.monitored_chat_ids,
            &external_set,
            &active_chat_ids,
            &dissolved_chat_ids,
            meta.cold_chat_offset,
        )
    } else {
        select_feishu_chat_wave(
            &fcfg.monitored_chat_ids,
            &external_set,
            &[],
            &HashSet::new(),
            meta.cold_chat_offset,
        )
    };

    let concurrency_gate =
        ChatConcurrencyGate::new(FEISHU_CHAT_CONCURRENCY, FEISHU_CHAT_CONCURRENCY_DEGRADED);
    let mut join_set = tokio::task::JoinSet::new();

    for (idx, chat_id) in wave.selected_chats.iter().enumerate() {
        let raw_chat_cursor = meta
            .chat_cursors
            .get(chat_id)
            .map(|ts| ts.trim())
            .filter(|ts| !ts.is_empty())
            .or(fallback_chat_cursor)
            .map(str::to_owned);
        let params = ChatFetchParams {
            idx,
            chat_id: chat_id.clone(),
            lark_bin: lark_bin.to_owned(),
            raw_chat_cursor,
            initial_latest_event_at: latest_event_at.clone(),
            is_ext: external_set.contains(chat_id.as_str()),
            user_open_id: fcfg.user_open_id.clone(),
            self_aliases: ctx.config.persona.self_aliases.clone(),
            now_rfc: now_rfc.clone(),
            fetched_at: fetched_at.clone(),
            concurrency_gate: Some(std::sync::Arc::clone(&concurrency_gate)),
        };
        let gate = std::sync::Arc::clone(&concurrency_gate);
        join_set.spawn(async move {
            let _permit = gate.acquire().await;
            fetch_single_feishu_chat(params).await
        });
    }

    let mut chat_results: Vec<SingleChatFetchResult> =
        Vec::with_capacity(wave.selected_chats.len());
    let mut had_chat_join_error = false;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(res) => chat_results.push(res),
            Err(e) => {
                had_chat_join_error = true;
                partial_errors.push(format!("chat task join error: {e}"));
            }
        }
    }
    chat_results.sort_by_key(|r| r.idx);

    let mut succeeded_chats = 0usize;
    let mut succeeded_chat_ids: Vec<String> = Vec::new();
    let mut cleared_snapshot_gens: Vec<(String, u64)> = Vec::new();
    let mut failed_non_dissolved_chats = 0usize;
    let mut any_cold_chat_succeeded = false;
    for res in chat_results {
        for (cid, cname) in res.seen_names {
            meta.seen_chat_names.insert(cid, cname);
        }

        if res.completed {
            succeeded_chats += 1;
            succeeded_chat_ids.push(res.chat_id.clone());
            if let Some(&snap_gen) = dirty_chats_opt
                .as_ref()
                .and_then(|m| m.get(res.chat_id.as_str()))
            {
                cleared_snapshot_gens.push((res.chat_id.clone(), snap_gen));
            }
            if wave.cold_chat_ids.contains(&res.chat_id) {
                any_cold_chat_succeeded = true;
            }
            any_source_succeeded = true;
            fetched_count += res.fetched_count;
            latest_event_at = max_rfc3339(&latest_event_at, &res.latest_event_at);
            events.extend(res.events);
            if !res.latest_cursor.is_empty()
                && DateTime::parse_from_rfc3339(&res.latest_cursor).is_ok()
            {
                meta.chat_cursors.insert(res.chat_id, res.latest_cursor);
            }
        } else {
            let reason = res.err.unwrap_or_else(|| {
                "incremental messages truncated (has_more=true, fail-closed)".into()
            });
            if is_dissolved_chat_error(&reason) {
                if let Some(&snap_gen) = dirty_chats_opt
                    .as_ref()
                    .and_then(|m| m.get(res.chat_id.as_str()))
                {
                    cleared_snapshot_gens.push((res.chat_id.clone(), snap_gen));
                }
                tracing::info!(
                    chat_id = %res.chat_id,
                    "skipping dissolved Feishu chat without failing run"
                );
                continue;
            }
            failed_non_dissolved_chats += 1;
            if is_rate_limit_error(&reason) {
                concurrency_gate.step_down();
            }
            if let Some(fb) = fallback_chat_cursor {
                meta.chat_cursors
                    .entry(res.chat_id.clone())
                    .or_insert_with(|| fb.to_owned());
            }
            fetched_count += res.fetched_count;
            events.extend(res.events);
            partial_errors.push(format!("chat {}: {reason}", res.chat_id));
        }
    }

    if wave.batched {
        if let Some(fb) = fallback_chat_cursor {
            for cid in &fcfg.monitored_chat_ids {
                meta.chat_cursors
                    .entry(cid.clone())
                    .or_insert_with(|| fb.to_owned());
            }
        }
        if any_cold_chat_succeeded || (wave.cold_chat_ids.is_empty() && succeeded_chats > 0) {
            meta.cold_chat_offset = wave.next_cold_offset;
        }
    }

    // 2. Mail (--as user) using live shortcut `mail +triage` (with single transient retry)
    let mut seen_inbox_mail_ids: HashSet<String> = HashSet::new();
    let mut thread_fetches_used = 0usize;
    match run_lark_json_with_retry(
        lark_bin,
        &[
            "mail", "+triage", "--as", "user", "--folder", "INBOX", "--max", "50", "--json",
        ],
    )
    .await
    .and_then(|val| decode_lark_array::<LarkEmail>(&val, "mail"))
    {
        Ok(emails) => {
            any_source_succeeded = true;
            for mail in &emails {
                if !mail.id.trim().is_empty() {
                    seen_inbox_mail_ids.insert(mail.id.clone());
                }
            }
            let filtered: Vec<LarkEmail> = emails
                .into_iter()
                .filter(|mail| !is_noreply_or_otp_email(mail))
                .collect();

            // Check which inbox mail msg_ids are already stored so `+thread` runs only for new emails.
            let existing_mail_ids: HashSet<String> = {
                let store = ctx.store.lock().await;
                let mut existing = HashSet::new();
                if let Ok(mut stmt) = store.connection().prepare(
                    "SELECT 1 FROM events WHERE channel = 'feishu_mail' AND chat_id = 'inbox' AND msg_id = ?1 LIMIT 1",
                ) {
                    for mail in &filtered {
                        let found: bool = stmt
                            .query_row([mail.id.as_str()], |_| Ok(true))
                            .unwrap_or(false);
                        if found {
                            existing.insert(mail.id.clone());
                        }
                    }
                }
                existing
            };

            // Pre-compute per-thread latest message status (internal domain / outbound / REPLIED).
            let mut thread_latest: HashMap<String, ThreadLatest> = HashMap::new();
            let mut mail_meta: Vec<MailMeta> = Vec::with_capacity(filtered.len());

            for mail in &filtered {
                let occurred_at = normalize_feishu_timestamp(&mail.occurred_at, &now_rfc);
                let dt = parse_feishu_datetime(&occurred_at).unwrap_or(now_fixed);
                let is_outbound = mail.direction.eq_ignore_ascii_case("outbound");
                let is_internal = is_outbound || is_internal_sender(&mail.from, &internal_domains);
                let has_replied = has_mail_label(&mail.labels, "REPLIED");
                let has_important = has_mail_label(&mail.labels, "IMPORTANT");
                let thread_key = mail_thread_key(mail);

                match thread_latest.get_mut(&thread_key) {
                    Some(cur) => {
                        if dt > cur.dt {
                            cur.dt = dt;
                            cur.is_internal = is_internal;
                            cur.is_outbound = is_outbound;
                            cur.has_replied_label = has_replied;
                        } else if dt == cur.dt {
                            cur.is_internal |= is_internal;
                            cur.is_outbound |= is_outbound;
                            cur.has_replied_label |= has_replied;
                        }
                    }
                    None => {
                        thread_latest.insert(
                            thread_key.clone(),
                            ThreadLatest {
                                dt,
                                is_internal,
                                is_outbound,
                                has_replied_label: has_replied,
                            },
                        );
                    }
                }
                mail_meta.push(MailMeta {
                    occurred_at,
                    dt,
                    thread_key,
                    is_outbound,
                    is_internal,
                    has_replied,
                    has_important,
                });
            }

            for (mail, mm) in filtered.into_iter().zip(mail_meta) {
                let MailMeta {
                    occurred_at,
                    dt,
                    thread_key,
                    is_outbound,
                    is_internal,
                    has_replied,
                    has_important,
                } = mm;
                fetched_count += 1;
                latest_event_at = max_rfc3339(&latest_event_at, &occurred_at);
                if is_outbound && !mail.draft_id.is_empty() {
                    let redacted_body = redact(&mail.body).text;
                    let fp = DraftFingerprint::from_text(&redacted_body);
                    let mut defer_draft_update = false;
                    if let Some(prev_draft) = meta.outbound_drafts.get(&mail.draft_id) {
                        if prev_draft != &fp {
                            if effective_dry {
                                defer_draft_update = true;
                            } else {
                                let diff_summary = format!(
                                    "Outbound email style/edit diff on draft {}: len {} -> {}",
                                    mail.draft_id, prev_draft.len, fp.len
                                );
                                let mut store = ctx.store.lock().await;
                                let _ = store.insert_item(
                                    None,
                                    "feishu_mail",
                                    "outbound_pref",
                                    "P3",
                                    "preference_diff",
                                    "self",
                                    "Outbound email edit-diff preference",
                                    &diff_summary,
                                    &mail.id,
                                    "user_direct",
                                    &fetched_at,
                                );
                            }
                        }
                    }
                    if !defer_draft_update {
                        meta.record_outbound_draft(mail.draft_id.clone(), fp);
                    }
                }

                let age_secs = ctx.now.signed_duration_since(dt).num_seconds();
                let tl = thread_latest.get(&thread_key);
                let latest_is_internal = tl.is_some_and(|t| t.is_internal);
                let latest_is_outbound = tl.is_some_and(|t| t.is_outbound);
                let thread_replied_label = has_replied || tl.is_some_and(|t| t.has_replied_label);

                let mut tags: Vec<&str> = Vec::new();
                if !is_outbound {
                    if !is_internal {
                        if !thread_replied_label
                            && !latest_is_internal
                            && (has_important || age_secs > 24 * 3600)
                        {
                            tags.push("[MAIL_P0_UNREPLIED_24H]");
                        }
                    } else if !thread_replied_label && !latest_is_outbound && age_secs > 48 * 3600 {
                        tags.push("[MAIL_P1_UNREPLIED_48H]");
                    }
                }
                if has_important {
                    tags.push("[MAIL_IMPORTANT]");
                }

                let tid = mail.thread_id.trim();
                let mail_body_text = if !tid.is_empty()
                    && !existing_mail_ids.contains(&mail.id)
                    && thread_fetches_used < MAX_MAIL_THREAD_FETCHES
                {
                    thread_fetches_used += 1;
                    match run_lark_json(
                        lark_bin,
                        &[
                            "mail",
                            "+thread",
                            "--as",
                            "user",
                            "--thread-id",
                            tid,
                            "--html=false",
                            "--json",
                        ],
                    )
                    .await
                    {
                        Ok(tval) => extract_mail_thread_body(&tval, &mail.id)
                            .filter(|b| !b.is_empty())
                            .map(|full| {
                                if mail.body.trim().is_empty() || full.contains(mail.body.trim()) {
                                    full
                                } else {
                                    truncate_mail_body(
                                        &format!("{}\n{}", mail.body.trim(), full),
                                        MAX_MAIL_THREAD_BODY_CHARS,
                                    )
                                }
                            })
                            .unwrap_or_else(|| mail.body.clone()),
                        Err(err) => {
                            tracing::debug!(thread_id = tid, error = %err, "mail +thread fallback to snippet");
                            mail.body.clone()
                        }
                    }
                } else {
                    mail.body.clone()
                };

                let base_body = if mail_body_text.trim().is_empty() {
                    format!("Subject: {}", mail.subject)
                } else {
                    format!("Subject: {}\n{}", mail.subject, mail_body_text)
                };
                let body = if tags.is_empty() {
                    base_body
                } else {
                    format!("{} {}", tags.join(" "), base_body)
                };

                events.push(NewEvent {
                    channel: "feishu_mail".into(),
                    chat_id: "inbox".into(),
                    msg_id: mail.id,
                    sender: mail.from,
                    occurred_at,
                    source_updated_at: fetched_at.clone(),
                    fetched_at: fetched_at.clone(),
                    provenance: if is_outbound {
                        "user_direct".into()
                    } else {
                        "external_untrusted".into()
                    },
                    body,
                    source_ref: "feishu:mail".into(),
                    group_id: String::new(),
                    is_self: is_outbound,
                });
            }
        }
        Err(e) => partial_errors.push(format!("mail: {e}")),
    }

    // 2b. Sent Mail (--as user --folder SENT) for passive persona learning (never alerts)
    let public_mailboxes: HashSet<String> = fcfg
        .public_mailboxes
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let self_email = fcfg.self_email.trim().to_ascii_lowercase();
    if !public_mailboxes.is_empty() {
        tracing::debug!(
            count = public_mailboxes.len(),
            "public_mailboxes configured; excluding shared mailboxes from SENT persona ingestion"
        );
    }
    match run_lark_json_with_retry(
        lark_bin,
        &[
            "mail", "+triage", "--as", "user", "--folder", "SENT", "--max", "20", "--json",
        ],
    )
    .await
    .and_then(|val| decode_lark_array::<LarkEmail>(&val, "sent mail"))
    {
        Ok(sent_emails) => {
            let existing_sent_ids: HashSet<String> = {
                let store = ctx.store.lock().await;
                let mut existing = HashSet::new();
                if let Ok(mut stmt) = store.connection().prepare(
                    "SELECT 1 FROM events WHERE channel = 'feishu_mail' AND chat_id = 'sent' AND msg_id = ?1 LIMIT 1",
                ) {
                    for mail in &sent_emails {
                        let sent_msg_id = format!("mail:sent:{}", mail.id);
                        let found: bool = stmt
                            .query_row([sent_msg_id.as_str()], |_| Ok(true))
                            .unwrap_or(false);
                        if found {
                            existing.insert(mail.id.clone());
                        }
                    }
                }
                existing
            };
            for mail in sent_emails {
                if mail.id.trim().is_empty()
                    || seen_inbox_mail_ids.contains(&mail.id)
                    || mail.direction.eq_ignore_ascii_case("inbound")
                    || is_noreply_or_otp_email(&mail)
                    || should_skip_sent_mail(&mail.from, &self_email, &public_mailboxes)
                {
                    continue;
                }
                let occurred_at = normalize_feishu_timestamp(&mail.occurred_at, &now_rfc);
                latest_event_at = max_rfc3339(&latest_event_at, &occurred_at);
                let tid = mail.thread_id.trim();
                let sent_body_text = if !tid.is_empty()
                    && !existing_sent_ids.contains(&mail.id)
                    && thread_fetches_used < MAX_MAIL_THREAD_FETCHES
                {
                    thread_fetches_used += 1;
                    match run_lark_json(
                        lark_bin,
                        &[
                            "mail",
                            "+thread",
                            "--as",
                            "user",
                            "--thread-id",
                            tid,
                            "--html=false",
                            "--json",
                        ],
                    )
                    .await
                    {
                        Ok(tval) => extract_mail_thread_body(&tval, &mail.id)
                            .filter(|b| !b.is_empty())
                            .unwrap_or_else(|| mail.body.clone()),
                        Err(_) => mail.body.clone(),
                    }
                } else {
                    mail.body.clone()
                };
                let base_body = if sent_body_text.trim().is_empty() {
                    format!("Subject: {}", mail.subject)
                } else {
                    format!("Subject: {}\n{}", mail.subject, sent_body_text)
                };
                fetched_count += 1;
                events.push(NewEvent {
                    channel: "feishu_mail".into(),
                    chat_id: "sent".into(),
                    msg_id: format!("mail:sent:{}", mail.id),
                    sender: mail.from,
                    occurred_at,
                    source_updated_at: fetched_at.clone(),
                    fetched_at: fetched_at.clone(),
                    provenance: "user_direct".into(),
                    body: base_body,
                    source_ref: format!("feishu:mail:sent:{}", mail.id),
                    group_id: String::new(),
                    is_self: true,
                });
            }
        }
        Err(e) => {
            tracing::debug!(error = %e, "feishu sent mail fetch skipped gracefully");
        }
    }

    // 3. Calendar full agenda + conflict detection (--as user) using live shortcut `calendar +agenda`
    match run_lark_json(lark_bin, &["calendar", "+agenda", "--as", "user", "--json"])
        .await
        .and_then(|val| decode_lark_array::<LarkCalEvent>(&val, "calendar"))
    {
        Ok(cal_events) => {
            any_source_succeeded = true;
            for ev in &cal_events {
                fetched_count += 1;
                let start_rfc = normalize_feishu_timestamp(&ev.start_time, &now_rfc);
                let end_rfc = normalize_feishu_timestamp(&ev.end_time, &start_rfc);
                let bounded_ts = match parse_feishu_datetime(&start_rfc) {
                    Some(dt) if dt <= now_fixed => start_rfc.as_str(),
                    _ => now_rfc.as_str(),
                };
                latest_event_at = max_rfc3339(&latest_event_at, bounded_ts);
                let summary_text = if ev.summary.trim().is_empty() {
                    "(untitled event)"
                } else {
                    ev.summary.trim()
                };
                let body = if !ev.end_time.is_empty() && end_rfc != start_rfc {
                    format!("[CALENDAR_AGENDA] {summary_text} ({start_rfc} ~ {end_rfc})")
                } else {
                    format!("[CALENDAR_AGENDA] {summary_text} ({start_rfc})")
                };
                events.push(NewEvent {
                    channel: "feishu_calendar".into(),
                    chat_id: "calendar_agenda".into(),
                    msg_id: format!("cal-event-{}", ev.event_id),
                    sender: "calendar".into(),
                    occurred_at: start_rfc,
                    source_updated_at: fetched_at.clone(),
                    fetched_at: fetched_at.clone(),
                    provenance: "user_direct".into(),
                    body,
                    source_ref: format!("feishu:calendar:{}", ev.event_id),
                    group_id: String::new(),
                    is_self: false,
                });
            }

            let conflicts = detect_calendar_conflicts(&cal_events);
            for (idx, conflict) in conflicts.into_iter().enumerate() {
                fetched_count += 1;
                events.push(NewEvent {
                    channel: "feishu_calendar".into(),
                    chat_id: "calendar_conflicts".into(),
                    msg_id: format!("conflict-{}-{idx}", ctx.now.format("%Y%m%d")),
                    sender: "calendar".into(),
                    occurred_at: now_rfc.clone(),
                    source_updated_at: fetched_at.clone(),
                    fetched_at: fetched_at.clone(),
                    provenance: "user_direct".into(),
                    body: format!("[CALENDAR_CONFLICT] {conflict}"),
                    source_ref: "feishu:calendar".into(),
                    group_id: String::new(),
                    is_self: false,
                });
            }
        }
        Err(e) => partial_errors.push(format!("calendar: {e}")),
    }

    // 4. Tasks (--as user) using live shortcut `task +get-my-tasks`
    match run_lark_json(
        lark_bin,
        &["task", "+get-my-tasks", "--as", "user", "--json"],
    )
    .await
    .and_then(|val| decode_lark_array::<LarkTask>(&val, "task"))
    {
        Ok(tasks) => {
            any_source_succeeded = true;
            for task in tasks {
                if is_task_completed(&task) {
                    continue;
                }
                fetched_count += 1;
                let summary_text = if task.summary.trim().is_empty() {
                    "(untitled task)"
                } else {
                    task.summary.trim()
                };
                let (occurred_at, body) = if task.due.trim().is_empty() {
                    (now_rfc.clone(), format!("[NO_DUE] {summary_text}"))
                } else {
                    let due_rfc = normalize_feishu_timestamp(&task.due, &now_rfc);
                    let is_overdue =
                        parse_feishu_datetime(&due_rfc).is_some_and(|due_dt| due_dt < now_fixed);
                    let tag = if is_overdue {
                        "[TASK_OVERDUE]"
                    } else {
                        "[TASK_OPEN]"
                    };
                    (
                        due_rfc.clone(),
                        format!("{tag} {summary_text} (due: {due_rfc})"),
                    )
                };
                let bounded_ts = match parse_feishu_datetime(&occurred_at) {
                    Some(dt) if dt <= now_fixed => occurred_at.as_str(),
                    _ => now_rfc.as_str(),
                };
                latest_event_at = max_rfc3339(&latest_event_at, bounded_ts);
                events.push(NewEvent {
                    channel: "feishu_task".into(),
                    chat_id: "my_tasks".into(),
                    msg_id: format!("task-{}", task.guid),
                    sender: "feishu_task".into(),
                    occurred_at,
                    source_updated_at: fetched_at.clone(),
                    fetched_at: fetched_at.clone(),
                    provenance: "external_untrusted".into(),
                    body,
                    source_ref: format!("feishu:task:{}", task.guid),
                    group_id: String::new(),
                    is_self: false,
                });
            }
        }
        Err(e) => partial_errors.push(format!("task: {e}")),
    }

    if !any_source_succeeded && !partial_errors.is_empty() {
        let err_joined = partial_errors.join("; ");
        let red_err = redact(&err_joined).text;
        let prev_fails = prev_cursor.as_ref().map_or(0, |c| c.consecutive_fails);
        let fail_cursor = CursorRow {
            source_key: SOURCE_KEY.into(),
            latest_event_at: prev_cursor
                .as_ref()
                .map(|c| c.latest_event_at.clone())
                .unwrap_or_default(),
            source_updated_at: prev_cursor
                .as_ref()
                .map(|c| c.source_updated_at.clone())
                .unwrap_or_default(),
            last_ok_fetched_at: prev_cursor
                .as_ref()
                .map(|c| c.last_ok_fetched_at.clone())
                .unwrap_or_default(),
            last_ok_cursor: prev_cursor
                .as_ref()
                .map(|c| c.last_ok_cursor.clone())
                .unwrap_or_default(),
            processed_cursor: prev_cursor
                .as_ref()
                .map(|c| c.processed_cursor.clone())
                .unwrap_or_default(),
            writeback_status: "fail".into(),
            last_err: red_err,
            consecutive_fails: prev_fails.saturating_add(1),
            meta_json: prev_cursor
                .as_ref()
                .map(|c| c.meta_json.clone())
                .unwrap_or_else(|| "{}".into()),
        };
        let mut store = ctx.store.lock().await;
        let _ = store.insert_events_with_cursor(&[], Some(&fail_cursor));
        return Err(CoreError::Proc(err_joined));
    }

    let did_clean_full_sweep = !used_incremental_dirty
        && !wave.batched
        && failed_non_dissolved_chats == 0
        && !had_chat_join_error;

    if events.is_empty() && partial_errors.is_empty() {
        let meta_json = serde_json::to_string(&meta)?;
        let needs_meta_update = prev_cursor.as_ref().map_or(
            !meta.seen_chat_names.is_empty() || meta.cold_chat_offset != 0,
            |p| p.meta_json != meta_json,
        );
        let needs_recovery = prev_cursor
            .as_ref()
            .is_some_and(|p| p.consecutive_fails > 0 || p.writeback_status != "ok");
        {
            let mut store = ctx.store.lock().await;
            if needs_recovery || needs_meta_update {
                let recovered = CursorRow {
                    source_key: SOURCE_KEY.into(),
                    latest_event_at: prev_cursor
                        .as_ref()
                        .map(|p| p.latest_event_at.clone())
                        .unwrap_or_default(),
                    source_updated_at: prev_cursor
                        .as_ref()
                        .map(|p| p.source_updated_at.clone())
                        .unwrap_or_default(),
                    last_ok_fetched_at: fetched_at.clone(),
                    last_ok_cursor: fetched_at,
                    processed_cursor: prev_cursor
                        .as_ref()
                        .map(|p| p.processed_cursor.clone())
                        .unwrap_or_default(),
                    writeback_status: "ok".into(),
                    last_err: String::new(),
                    consecutive_fails: 0,
                    meta_json,
                };
                store.insert_events_with_cursor(&[], Some(&recovered))?;
            }
            if let Err(err) = update_dirty_chat_state(
                &mut store,
                &cleared_snapshot_gens,
                did_clean_full_sweep,
                &now_rfc,
            ) {
                tracing::warn!(error = %err, "failed to update feishu dirty chat state");
            }
        }
        return Ok(TaskOutcome::ok(
            TaskId::CollectFeishu,
            if used_incremental_dirty {
                format!("feishu idle (0 new events, skipped {skipped_cold_chats} cold chats)")
            } else {
                "feishu idle (0 new events)".into()
            },
        ));
    }

    let is_partial = !partial_errors.is_empty();
    let err_summary = if is_partial {
        redact(&partial_errors.join("; ")).text
    } else {
        String::new()
    };
    let (last_ok_fetched_at, last_ok_cursor, writeback_status, consecutive_fails) = if is_partial {
        let prev_fetched = prev_cursor
            .as_ref()
            .map(|c| c.last_ok_fetched_at.clone())
            .unwrap_or_default();
        let prev_ok_cursor = prev_cursor
            .as_ref()
            .map(|c| c.last_ok_cursor.clone())
            .unwrap_or_default();
        let prev_fails = prev_cursor.as_ref().map_or(0, |c| c.consecutive_fails);
        (
            prev_fetched,
            prev_ok_cursor,
            "partial".to_owned(),
            prev_fails.saturating_add(1),
        )
    } else {
        (fetched_at.clone(), fetched_at, "ok".to_owned(), 0)
    };
    let cursor = CursorRow {
        source_key: SOURCE_KEY.into(),
        latest_event_at: latest_event_at.clone(),
        source_updated_at: latest_event_at,
        last_ok_fetched_at,
        last_ok_cursor,
        processed_cursor: prev_cursor
            .as_ref()
            .map(|c| c.processed_cursor.clone())
            .unwrap_or_default(),
        writeback_status,
        last_err: err_summary.clone(),
        consecutive_fails,
        meta_json: serde_json::to_string(&meta)?,
    };

    let mut store = ctx.store.lock().await;
    let batch = store.insert_events_with_cursor(&events, Some(&cursor))?;
    if let Err(err) = update_dirty_chat_state(
        &mut store,
        &cleared_snapshot_gens,
        did_clean_full_sweep,
        &now_rfc,
    ) {
        tracing::warn!(error = %err, "failed to update feishu dirty chat state");
    }

    let status = if !err_summary.is_empty() {
        "partial"
    } else if effective_dry {
        "dry_run"
    } else {
        "ok"
    };

    let summary = if wave.batched && skipped_cold_chats > 0 {
        format!(
            "{} feishu events inserted (scanned {}/{} chats, skipped {} cold)",
            batch.inserted,
            succeeded_chats,
            fcfg.monitored_chat_ids.len(),
            skipped_cold_chats
        )
    } else if wave.batched {
        format!(
            "{} feishu events inserted (scanned {}/{} chats)",
            batch.inserted,
            succeeded_chats,
            fcfg.monitored_chat_ids.len()
        )
    } else if used_incremental_dirty {
        format!(
            "{} feishu events inserted (dirty scan {}/{}, skipped {} cold)",
            batch.inserted,
            succeeded_chats,
            fcfg.monitored_chat_ids.len(),
            skipped_cold_chats
        )
    } else {
        format!("{} feishu events inserted", batch.inserted)
    };

    let mut chat_name_map = crate::load_entity_chat_name_map(&ctx.assistant_home);
    for (cid, cname) in &meta.seen_chat_names {
        let clean = cname.trim();
        if !clean.is_empty() {
            chat_name_map
                .entry(cid.clone())
                .or_insert_with(|| clean.to_owned());
        }
    }
    let scanned_names: Vec<String> = succeeded_chat_ids
        .iter()
        .map(|cid| {
            chat_name_map
                .get(cid)
                .cloned()
                .unwrap_or_else(|| cid.clone())
        })
        .collect();
    let scope_label = if err_summary.is_empty() {
        format!(
            "已巡检 {}/{} 群",
            succeeded_chats,
            fcfg.monitored_chat_ids.len()
        )
    } else {
        format!(
            "已巡检 {}/{} 群（部分失败）",
            succeeded_chats,
            fcfg.monitored_chat_ids.len()
        )
    };
    let coverage_range = crate::format_coverage_range(
        &scope_label,
        &batch.inserted_by_chat,
        &chat_name_map,
        &scanned_names,
    );

    Ok(TaskOutcome {
        task_id: TaskId::CollectFeishu,
        status: status.into(),
        fetched_count,
        inserted_count: batch.inserted,
        skipped_count: batch.skipped,
        redacted_count: batch.redacted_count,
        llm_calls: 0,
        est_tokens: 0,
        summary,
        coverage_range,
        error_summary: err_summary,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn extract_email_domain_blocks_spoofs_and_parses_valid_headers() {
        assert_eq!(
            extract_email_domain("Alice <alice@acme.example>").as_deref(),
            Some("acme.example")
        );
        assert_eq!(
            extract_email_domain("Alice < alice@sub.acme.example >  ").as_deref(),
            Some("sub.acme.example")
        );
        assert_eq!(
            extract_email_domain("ceo@acme.example <phisher@evil.example>").as_deref(),
            Some("evil.example")
        );
        assert_eq!(
            extract_email_domain("vip@outside.example.").as_deref(),
            Some("outside.example")
        );

        // Adversarial spoof headers must fail closed (None)
        for spoof in [
            "<alice@acme.example> attacker@evil.example",
            "attacker@evil.example alice@acme.example",
            "attacker@evil.example,alice@acme.example",
            "<attacker@evil.example>, <alice@acme.example>",
            "Display <a b@acme.example>",
            "alice @acme.example",
            "alice@ acme.example",
            "<alice@acme.example",
            "alice@acme.example>",
        ] {
            assert_eq!(
                extract_email_domain(spoof),
                None,
                "spoof header '{spoof}' must be rejected"
            );
        }
    }

    #[test]
    fn outbound_draft_fingerprints_evict_oldest_beyond_200_and_upgrade_legacy_strings() {
        let legacy_json = r#"{"outbound_drafts":{"legacy_1":"Old raw body"},"chat_cursors":{"oc_demo_001":"2026-12-20T09:00:00+08:00"}}"#;
        let mut meta: FeishuCursorMeta = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(
            meta.chat_cursors.get("oc_demo_001").map(String::as_str),
            Some("2026-12-20T09:00:00+08:00")
        );
        assert_eq!(
            meta.outbound_drafts.get("legacy_1"),
            Some(&DraftFingerprint::from_text("Old raw body"))
        );

        for i in 1..=200 {
            meta.record_outbound_draft(
                format!("z_draft_{i:03}"),
                DraftFingerprint::from_text(&format!("body {i}")),
            );
        }
        // Legacy key was oldest -> evicted when 200 new drafts arrived.
        assert_eq!(meta.outbound_drafts.len(), MAX_OUTBOUND_DRAFTS);
        assert!(!meta.outbound_drafts.contains_key("legacy_1"));
        assert!(meta.outbound_drafts.contains_key("z_draft_001"));

        // Insert alphabetically smallest key -> must evict oldest (`z_draft_001`), NOT `a_newest`!
        meta.record_outbound_draft(
            "a_newest".into(),
            DraftFingerprint::from_text("newest body"),
        );
        assert_eq!(meta.outbound_drafts.len(), MAX_OUTBOUND_DRAFTS);
        assert!(!meta.outbound_drafts.contains_key("z_draft_001"));
        assert!(meta.outbound_drafts.contains_key("a_newest"));
    }

    #[test]
    fn extract_mail_thread_body_returns_none_when_target_msg_id_unmatched() {
        let payload = serde_json::json!({
            "data": {
                "messages": [
                    {
                        "message_id": "m_orig_self",
                        "body_plain_text": "My outbound quote"
                    },
                    {
                        "message_id": "m_customer_reply",
                        "body_plain_text": "Customer counter-offer"
                    }
                ]
            }
        });
        assert_eq!(
            extract_mail_thread_body(&payload, "m_missing_id"),
            None,
            "unmatched target_msg_id must never grab latest customer reply"
        );
        assert_eq!(
            extract_mail_thread_body(&payload, "m_orig_self").as_deref(),
            Some("My outbound quote")
        );
        // Matched message with empty plain body must also fail closed (None).
        let empty_match = serde_json::json!({
            "data": {
                "messages": [
                    { "message_id": "m_target", "body_plain_text": "" },
                    { "message_id": "m_other", "body_plain_text": "External reply" }
                ]
            }
        });
        assert_eq!(extract_mail_thread_body(&empty_match, "m_target"), None);
    }

    #[test]
    fn should_skip_sent_mail_blocks_public_mailboxes_and_non_self_senders() {
        let mut public_mailboxes = HashSet::new();
        public_mailboxes.insert("sales@acme.example".to_owned());

        assert!(should_skip_sent_mail(
            "Sales Desk <Sales@Acme.Example>",
            "owner@acme.example",
            &public_mailboxes
        ));
        assert!(should_skip_sent_mail(
            "Colleague <other@acme.example>",
            "owner@acme.example",
            &public_mailboxes
        ));
        assert!(should_skip_sent_mail(
            "unparseable-sender",
            "owner@acme.example",
            &public_mailboxes
        ));
        assert!(!should_skip_sent_mail(
            "Owner <OWNER@acme.example>",
            "owner@acme.example",
            &public_mailboxes
        ));
        // Empty From passes when self_email is set (matches spec).
        assert!(!should_skip_sent_mail(
            "",
            "owner@acme.example",
            &public_mailboxes
        ));
    }

    #[test]
    fn is_transient_lark_error_classifies_transient_and_deterministic_errors() {
        for err in [
            "lark-cli failed (exit=1, timed_out=false): Something went wrong. Please contact technical support",
            "lark-cli failed (exit=1, timed_out=false): HTTP 503 Service Unavailable",
            "lark-cli failed (exit=1, timed_out=false): rate limit exceeded",
            "lark-cli failed (exit=1, timed_out=false): HTTP 429 too many requests",
            "lark-cli failed (exit=1, timed_out=false): connection reset by peer",
            "lark-cli failed (exit=1, timed_out=false): connection refused",
            "lark-cli failed (exit=1, timed_out=false): broken pipe",
            "lark-cli failed (exit=1, timed_out=false): status=503",
            "lark-cli failed (exit=1, timed_out=false): code: 503",
            "lark-cli failed (exit=1, timed_out=false): unexpected EOF",
        ] {
            assert!(is_transient_lark_error(err), "expected transient: {err}");
        }

        for err in [
            "lark-cli failed (exit=-1, timed_out=true)",
            "lark-cli failed (exit=-1, timed_out=true): Something went wrong",
            "lark-cli failed (exit=1, timed_out=false): end thereof reached",
            "lark-cli failed (exit=1, timed_out=false): permission denied",
            "lark-cli failed (exit=1, timed_out=false): chat dissolved",
            "lark-cli failed (exit=2, timed_out=false): bad flag",
            "lark-cli failed (exit=1, timed_out=false): unauthorized",
            "lark-cli failed (exit=1, timed_out=false): invalid chat_id",
            "lark-cli failed (exit=1, timed_out=false): bad request",
            "lark-cli failed (exit=1, timed_out=false): bot not in chat",
            "lark-cli failed (exit=1, timed_out=false): user kicked from group",
            "lark-cli failed (exit=1, timed_out=false): missing scope",
            "lark-cli failed (exit=1, timed_out=false): token expired",
            "lark-cli failed (exit=1, timed_out=false): HTTP 400",
            "lark-cli failed (exit=1, timed_out=false): HTTP 401",
            "lark-cli failed (exit=1, timed_out=false): HTTP 403",
            "lark-cli failed (exit=1, timed_out=false): HTTP 404",
            "lark-cli failed (exit=1, timed_out=false): status=5030",
            "lark-cli failed (exit=1, timed_out=false): code: 5031",
            "lark-cli failed (exit=255, timed_out=false): unknown error",
            // Deterministic precedence over transient substrings.
            "lark-cli failed (exit=1, timed_out=false): permission denied: Something went wrong",
        ] {
            assert!(
                !is_transient_lark_error(err),
                "expected non-transient: {err}"
            );
        }
    }

    #[tokio::test]
    async fn run_lark_chat_json_with_retry_recovers_transient_and_skips_deterministic() {
        use std::os::unix::fs::PermissionsExt;

        struct CleanupDir(std::path::PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = CleanupDir(std::env::temp_dir().join(format!(
            "wb-feishu-chat-retry-{}-{nanos}",
            std::process::id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();

        let script = dir.0.join("mock_lark.sh");
        let count_transient = dir.0.join("count_transient");
        let count_det = dir.0.join("count_det");
        let script_body = r#"#!/usr/bin/env bash
set -euo pipefail
mode="$1"
counter="$2"
n=0
if [[ -f "$counter" ]]; then
  n=$(cat "$counter")
fi
n=$((n + 1))
echo "$n" > "$counter"

if [[ "$mode" == "transient" ]]; then
  if [[ "$n" -eq 1 ]]; then
    echo "Something went wrong. Please contact technical support" >&2
    exit 1
  fi
  echo '{"ok":true,"data":{"items":[]}}'
  exit 0
fi

echo "permission denied" >&2
exit 1
"#;
        std::fs::write(&script, script_body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let bin = script.to_str().unwrap();
        let ct = count_transient.to_str().unwrap();
        let cd = count_det.to_str().unwrap();

        let res_ok = run_lark_chat_json_with_retry(bin, &["transient", ct]).await;
        assert!(res_ok.is_ok(), "transient error should recover on retry");
        assert_eq!(
            std::fs::read_to_string(&count_transient).unwrap().trim(),
            "2",
            "transient error should invoke CLI exactly 2 times"
        );

        let res_err = run_lark_chat_json_with_retry(bin, &["det", cd]).await;
        assert!(res_err.is_err(), "deterministic error must fail fast");
        assert_eq!(
            std::fs::read_to_string(&count_det).unwrap().trim(),
            "1",
            "deterministic error must NOT retry"
        );
    }

    #[test]
    fn dirty_chat_generation_bump_mid_run_preserves_chat_and_supports_legacy_array() {
        let tmp = std::env::temp_dir().join(format!(
            "wb-dirty-gen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut store = workbench_core::store::Store::open(&tmp.join("assistant.db")).unwrap();
        // Legacy array format parses with generation 0.
        let legacy = parse_dirty_chat_kv(Some(r#"["oc_demo_a","oc_demo_b"]"#)).unwrap();
        assert_eq!(legacy.get("oc_demo_a"), Some(&0));
        assert_eq!(legacy.get("oc_demo_b"), Some(&0));

        // Seed object format with generations.
        store
            .set_kv(
                KV_FEISHU_DIRTY_CHATS,
                r#"{"oc_demo_a":10,"oc_demo_b":11,"oc_demo_c":12}"#,
            )
            .unwrap();
        // Snapshot at run start: a=10, b=11. Later b is bumped to 13 mid-run, and d=14 is added.
        store
            .set_kv(
                KV_FEISHU_DIRTY_CHATS,
                r#"{"oc_demo_a":10,"oc_demo_b":13,"oc_demo_c":12,"oc_demo_d":14}"#,
            )
            .unwrap();
        update_dirty_chat_state(
            &mut store,
            &[("oc_demo_a".to_owned(), 10), ("oc_demo_b".to_owned(), 11)],
            false,
            "2026-12-20T09:00:00+08:00",
        )
        .unwrap();
        let after: BTreeMap<String, u64> =
            serde_json::from_str(&store.get_kv(KV_FEISHU_DIRTY_CHATS).unwrap().unwrap()).unwrap();
        assert!(!after.contains_key("oc_demo_a"), "unchanged gen cleared");
        assert_eq!(
            after.get("oc_demo_b"),
            Some(&13),
            "mid-run bumped generation must be preserved"
        );
        assert_eq!(after.get("oc_demo_c"), Some(&12));
        assert_eq!(after.get("oc_demo_d"), Some(&14));

        // Heartbeat validation rejects empty and future timestamps.
        let now = DateTime::parse_from_rfc3339("2026-12-20T09:00:00+08:00").unwrap();
        for hb in ["", "2026-12-20T09:05:00+08:00", "2026-12-20T08:50:00+08:00"] {
            let h = serde_json::json!({
                "schema_version": 1,
                "updated_at": "2026-12-20T09:00:00+08:00",
                "global_paused": false,
                "sources": {},
                "daemon": {
                    "pid": 123,
                    "lark_event_connected": true,
                    "last_heartbeat_at": hb
                },
                "checks": {}
            });
            std::fs::write(tmp.join("health.json"), h.to_string()).unwrap();
            assert!(
                !daemon_event_stream_healthy(&tmp, now),
                "heartbeat {hb:?} must fail open"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
