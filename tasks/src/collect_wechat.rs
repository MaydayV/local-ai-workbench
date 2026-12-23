use std::collections::{BTreeMap, HashSet};
use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, Weekday};
use reqwest::redirect::Policy;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use workbench_core::config::is_loopback_host;
use workbench_core::redact::redact;
use workbench_core::state::{atomic_write_bytes_with_lock, resolve_lock_path};
use workbench_core::store::{max_rfc3339, CursorRow, NewEvent};
use workbench_core::CoreError;

use crate::{TaskContext, TaskId, TaskOutcome};

const SOURCE_KEY: &str = "collect_wechat";
const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const READ_ONLY_TOOLS: &[&str] = &[
    "accounts.list",
    "tags.list",
    "tags.members",
    "conversations.list",
    "messages.count",
    "messages.query",
    "messages.read_file",
];

const MAX_CONVERSATION_PAGES: usize = 100;
const CONVERSATION_PAGE_SIZE: u64 = 200;
const MAX_MESSAGE_PAGES: usize = 20;
const MESSAGE_PAGE_SIZE: u64 = 50;
const INITIAL_RECENT_COUNT: u64 = 50;
const MAX_TAG_PAGES: usize = 100;
const TAG_PAGE_SIZE: u64 = 200;
const READ_FILE_CHUNK_BYTES: usize = 786_432;
const MAX_ATTACHMENT_BYTES: usize = 30 * 1024 * 1024;
const MAX_MCP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_READ_FILE_CHUNKS: usize = 64;
const MAX_FILENAME_BYTES: usize = 120;

const DEFAULT_IMPORTANT_ATTACHMENT_KEYWORDS: &[&str] = &[
    "图纸",
    "bom",
    "报价",
    "合同",
    "规格书",
    "quote",
    "drawing",
    "contract",
    "spec",
];

fn de_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn de_null_string_or_u64<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct NullStringOrU64Visitor;
    impl<'de> serde::de::Visitor<'de> for NullStringOrU64Visitor {
        type Value = String;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("string, integer, or null")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<String, E> {
            Ok(v.to_owned())
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<String, E> {
            Ok(v)
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<String, E> {
            Ok(String::new())
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<String, E> {
            Ok(String::new())
        }
        fn visit_some<D2>(self, deserializer: D2) -> Result<String, D2::Error>
        where
            D2: Deserializer<'de>,
        {
            deserializer.deserialize_any(Self)
        }
    }
    deserializer.deserialize_any(NullStringOrU64Visitor)
}

fn de_opt_bool<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

fn de_opt_string_or_u64<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptStringOrU64Visitor;
    impl<'de> serde::de::Visitor<'de> for OptStringOrU64Visitor {
        type Value = Option<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional string or integer")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Option<String>, E> {
            Ok(Some(v.to_owned()))
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Option<String>, E> {
            Ok(Some(v))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Option<String>, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Option<String>, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Option<String>, E> {
            Ok(None)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Option<String>, E> {
            Ok(None)
        }
        fn visit_some<D2>(self, deserializer: D2) -> Result<Option<String>, D2::Error>
        where
            D2: Deserializer<'de>,
        {
            deserializer.deserialize_any(Self)
        }
    }
    deserializer.deserialize_any(OptStringOrU64Visitor)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChatSnapshot {
    #[serde(default, deserialize_with = "de_null_default")]
    last_message_at: String,
    #[serde(default, deserialize_with = "de_null_default")]
    last_message_preview: String,
    #[serde(default, deserialize_with = "de_null_default")]
    unread_count: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    message_count: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    count_calibrated: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    needs_count_recheck: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    chat_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WechatMeta {
    #[serde(default, deserialize_with = "de_null_default")]
    instance_id: String,
    #[serde(default, deserialize_with = "de_null_string_or_u64")]
    login_generation: String,
    #[serde(default)]
    chat_snapshots: BTreeMap<String, ChatSnapshot>,
    #[serde(default, deserialize_with = "de_null_default")]
    wave2_last_run_at: String,
    #[serde(default, deserialize_with = "de_null_default")]
    wave3_last_run_at: String,
    #[serde(default)]
    from_now_cutoff: Option<String>,
}

#[derive(Debug, Deserialize)]
struct McpRpcResponse {
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct AccountsResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    account_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    instance_id: String,
    #[serde(default, deserialize_with = "de_null_string_or_u64")]
    login_generation: String,
    #[serde(default, deserialize_with = "de_null_default")]
    accounts: Vec<WechatAccount>,
}

#[derive(Debug, Default, Deserialize)]
struct WechatAccount {
    #[serde(default, deserialize_with = "de_null_default")]
    account_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    instance_id: String,
    #[serde(default, deserialize_with = "de_null_string_or_u64")]
    login_generation: String,
}

#[derive(Debug, Deserialize)]
struct TagsPage {
    #[serde(default, alias = "items")]
    tags: Option<Vec<WechatTag>>,
    #[serde(default)]
    has_more: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WechatTag {
    #[serde(default, alias = "id", deserialize_with = "de_null_string_or_u64")]
    tag_id: String,
    #[serde(
        default,
        alias = "tag_name",
        alias = "label",
        deserialize_with = "de_null_default"
    )]
    name: String,
}

#[derive(Debug, Deserialize)]
struct TagMembersPage {
    #[serde(default, alias = "items")]
    members: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    has_more: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConversationsPage {
    #[serde(default, deserialize_with = "de_null_default")]
    instance_id: String,
    #[serde(default, deserialize_with = "de_null_string_or_u64")]
    login_generation: String,
    #[serde(default, deserialize_with = "de_null_default")]
    conversations: Vec<WechatConversation>,
    #[serde(default)]
    has_more: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WechatConversation {
    #[serde(alias = "chat_id", alias = "id")]
    conversation_id: String,
    #[serde(default, alias = "name", deserialize_with = "de_null_default")]
    display_name: String,
    #[serde(
        default,
        rename = "type",
        alias = "conversation_type",
        deserialize_with = "de_null_default"
    )]
    conv_type: String,
    #[serde(default, deserialize_with = "de_null_default")]
    is_dm: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    tags: Vec<String>,
    #[serde(default, deserialize_with = "de_null_string_or_u64")]
    last_message_at: String,
    #[serde(default, deserialize_with = "de_null_default")]
    last_message_preview: String,
    #[serde(default, deserialize_with = "de_null_default")]
    unread_count: u64,
    #[serde(default)]
    message_count: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct CountResponse {
    #[serde(default, alias = "message_count", alias = "total")]
    count: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct MessagesPage {
    #[serde(default, alias = "items", deserialize_with = "de_null_default")]
    messages: Vec<WechatMessage>,
    #[serde(default)]
    has_more: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    next_cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WechatAttachment {
    #[serde(default, deserialize_with = "de_null_default")]
    availability: String,
    #[serde(default, deserialize_with = "de_null_default")]
    media_ref: String,
    #[serde(
        default,
        alias = "name",
        alias = "filename",
        deserialize_with = "de_null_default"
    )]
    file_name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    read_status: String,
    #[serde(default, deserialize_with = "de_null_default")]
    read_tool: String,
    #[serde(default, rename = "type", deserialize_with = "de_null_default")]
    att_type: String,
}

#[derive(Debug, Deserialize)]
struct WechatMessage {
    #[serde(
        default,
        alias = "msg_id",
        alias = "message_id",
        alias = "id",
        deserialize_with = "de_null_string_or_u64"
    )]
    message_ref: String,
    #[serde(default, alias = "sender", deserialize_with = "de_opt_string_or_u64")]
    sender_name: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    sender_id: Option<String>,
    #[serde(
        default,
        alias = "occurred_at",
        alias = "timestamp",
        deserialize_with = "de_opt_string_or_u64"
    )]
    created_at: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    text: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    body: Option<String>,
    #[serde(default)]
    content: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "de_null_default")]
    attachments: Vec<WechatAttachment>,
    #[serde(
        default,
        alias = "file_name",
        deserialize_with = "de_opt_string_or_u64"
    )]
    attachment_name: Option<String>,
    #[serde(default, alias = "file_id", deserialize_with = "de_opt_string_or_u64")]
    attachment_id: Option<String>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    is_self: bool,
}

impl WechatMessage {
    fn resolved_text(&self) -> String {
        if let Some(t) = self.text.as_deref().filter(|s| !s.is_empty()) {
            return t.to_owned();
        }
        if let Some(b) = self.body.as_deref().filter(|s| !s.is_empty()) {
            return b.to_owned();
        }
        match &self.content {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Object(map)) => {
                let mut parts = Vec::new();
                for k in ["text", "body", "title", "description", "url"] {
                    if let Some(s) = map
                        .get(k)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(s);
                    }
                }
                parts.join(" ")
            }
            _ => String::new(),
        }
    }
}

pub fn validate_loopback_mcp_url(raw: &str) -> Result<Url, CoreError> {
    let url = Url::parse(raw)
        .map_err(|e| CoreError::SsrfBlocked(format!("invalid wechat mcp_url '{raw}': {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CoreError::SsrfBlocked(format!(
            "wechat mcp_url scheme '{}' rejected",
            url.scheme()
        )));
    }
    let host = url
        .host_str()
        .ok_or_else(|| CoreError::SsrfBlocked("wechat mcp_url missing host".into()))?;
    if !is_loopback_host(host) {
        return Err(CoreError::SsrfBlocked(format!(
            "wechat mcp_url host '{host}' must be loopback (127.0.0.1/::1/localhost)"
        )));
    }
    Ok(url)
}

fn is_dm_conversation(conv: &WechatConversation) -> bool {
    conv.is_dm
        || !conv.conversation_id.ends_with("@chatroom")
        || matches!(
            conv.conv_type.trim().to_ascii_lowercase().as_str(),
            "dm" | "private" | "direct" | "single" | "contact"
        )
}

fn is_wave2_due(now: DateTime<Local>, last_run_at: &str) -> bool {
    let trimmed = last_run_at.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Ok(last) = DateTime::parse_from_rfc3339(trimmed) else {
        return true;
    };
    now.signed_duration_since(last.with_timezone(&Local)) >= chrono::Duration::seconds(3600)
}

fn is_wave3_due(now: DateTime<Local>, last_run_at: &str) -> bool {
    let trimmed = last_run_at.trim();
    let parsed = (!trimmed.is_empty())
        .then(|| DateTime::parse_from_rfc3339(trimmed).ok())
        .flatten()
        .map(|dt| dt.with_timezone(&Local));
    match parsed {
        None => now.weekday() == Weekday::Sun,
        Some(last) => {
            if now.weekday() == Weekday::Sun && last.date_naive() != now.date_naive() {
                return true;
            }
            now.signed_duration_since(last) >= chrono::Duration::days(7)
        }
    }
}

fn parse_timestamp_secs(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp());
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        if n > 10_000_000_000 {
            return Some(n / 1000);
        }
        return Some(n);
    }
    None
}

fn is_near_now(ts_raw: &str, now: DateTime<Local>) -> bool {
    let Some(msg_secs) = parse_timestamp_secs(ts_raw) else {
        return false;
    };
    (now.timestamp() - msg_secs).abs() <= 2
}

fn is_important_attachment(
    configured_keywords: &[String],
    file_name: &str,
    att_type: &str,
    media_ref: &str,
    body: &str,
) -> bool {
    let haystack = format!("{file_name} {att_type} {media_ref} {body}").to_ascii_lowercase();
    if DEFAULT_IMPORTANT_ATTACHMENT_KEYWORDS
        .iter()
        .any(|kw| haystack.contains(kw))
    {
        return true;
    }
    configured_keywords
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .any(|kw| haystack.contains(&kw.to_ascii_lowercase()))
}

fn sha256_hex_16(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sanitize_msg_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect();
    if cleaned.is_empty() {
        sha256_hex_16(raw)
    } else {
        cleaned
    }
}

fn sanitize_attachment_filename(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let base = Path::new(&normalized)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            cleaned.push(ch);
        } else {
            cleaned.push('_');
        }
    }
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }
    let trimmed = cleaned.trim_start_matches('.').trim_matches('_');
    if trimmed.is_empty() {
        return "attachment.bin".to_owned();
    }
    if trimmed.len() <= MAX_FILENAME_BYTES {
        return trimmed.to_owned();
    }
    // Preserve extension if short while truncating stem on UTF-8 boundary.
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        if !ext.is_empty() && ext.len() <= 16 && MAX_FILENAME_BYTES > ext.len() + 2 {
            let max_stem = MAX_FILENAME_BYTES - ext.len() - 1;
            let mut cut = max_stem.min(stem.len());
            while cut > 0 && !stem.is_char_boundary(cut) {
                cut -= 1;
            }
            let prefix = stem[..cut].trim_end_matches(['.', '_']);
            if !prefix.is_empty() {
                return format!("{prefix}.{ext}");
            }
        }
    }
    let mut cut = MAX_FILENAME_BYTES.min(trimmed.len());
    while cut > 0 && !trimmed.is_char_boundary(cut) {
        cut -= 1;
    }
    let truncated = trimmed[..cut].trim_end_matches(['.', '_']);
    if truncated.is_empty() {
        "attachment.bin".to_owned()
    } else {
        truncated.to_owned()
    }
}

fn base64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

fn decode_base64(input: &str) -> Result<Vec<u8>, CoreError> {
    let filtered: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.is_empty() {
        return Ok(Vec::new());
    }
    if filtered.len() % 4 == 1 {
        return Err(CoreError::Proc(
            "invalid base64 length in wechat messages.read_file".into(),
        ));
    }

    let mut pad = 0usize;
    if filtered.ends_with(b"==") {
        pad = 2;
    } else if filtered.ends_with(b"=") {
        pad = 1;
    }
    let data_len = filtered.len() - pad;
    if filtered[..data_len].contains(&b'=') {
        return Err(CoreError::Proc(
            "invalid interior padding in wechat messages.read_file base64".into(),
        ));
    }
    if pad > 0 && !filtered.len().is_multiple_of(4) {
        return Err(CoreError::Proc(
            "misaligned base64 padding in wechat messages.read_file".into(),
        ));
    }

    let mut out = Vec::with_capacity((filtered.len() / 4) * 3 + 3);
    let mut i = 0usize;
    while i < data_len {
        let rem = data_len - i;
        match rem {
            1 => {
                return Err(CoreError::Proc(
                    "invalid base64 trailing quantum in wechat messages.read_file".into(),
                ));
            }
            2 => {
                let a = base64_val(filtered[i])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                let b = base64_val(filtered[i + 1])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                out.push((a << 2) | (b >> 4));
                break;
            }
            3 => {
                let a = base64_val(filtered[i])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                let b = base64_val(filtered[i + 1])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                let c = base64_val(filtered[i + 2])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                break;
            }
            _ => {
                let a = base64_val(filtered[i])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                let b = base64_val(filtered[i + 1])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                let c = base64_val(filtered[i + 2])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                let d = base64_val(filtered[i + 3])
                    .ok_or_else(|| CoreError::Proc("invalid base64 byte".into()))?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
                i += 4;
            }
        }
    }
    Ok(out)
}

fn attach_session_ctx(args: &mut serde_json::Value, instance_id: &str, login_generation: &str) {
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    if !instance_id.trim().is_empty() {
        obj.insert("instance_id".into(), serde_json::json!(instance_id));
    }
    let gen_trimmed = login_generation.trim();
    if !gen_trimmed.is_empty() {
        if let Ok(n) = gen_trimmed.parse::<u64>() {
            obj.insert("login_generation".into(), serde_json::json!(n));
        } else {
            obj.insert("login_generation".into(), serde_json::json!(gen_trimmed));
        }
    }
}

fn next_page_cursor(has_more: Option<bool>, next_cursor: Option<&str>) -> (bool, Option<String>) {
    let clean_cursor = next_cursor
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let wants_more = match has_more {
        Some(true) => true,
        Some(false) => false,
        None => clean_cursor.is_some(),
    };
    (wants_more, clean_cursor)
}

fn parse_rpc_envelope(content_type: &str, bytes: &[u8]) -> Result<McpRpcResponse, CoreError> {
    let text = String::from_utf8_lossy(bytes);
    if content_type.contains("text/event-stream")
        || text.trim_start().starts_with("event:")
        || text.trim_start().starts_with("data:")
    {
        let mut last_rpc: Option<McpRpcResponse> = None;
        for line in text.lines() {
            let trimmed = line.trim();
            let Some(data) = trimmed.strip_prefix("data:") else {
                continue;
            };
            let payload = data.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            if let Ok(rpc) = serde_json::from_str::<McpRpcResponse>(payload) {
                if rpc.result.is_some() || rpc.error.is_some() {
                    last_rpc = Some(rpc);
                }
            }
        }
        return last_rpc.ok_or_else(|| {
            CoreError::Proc("wechat MCP SSE stream contained no JSON-RPC response".into())
        });
    }

    serde_json::from_slice(bytes)
        .map_err(|e| CoreError::Proc(format!("invalid wechat MCP JSON: {e}")))
}

fn extract_tool_result(result: serde_json::Value) -> Result<serde_json::Value, CoreError> {
    if result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let msg = result
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find_map(|item| item.get("text").and_then(|t| t.as_str()))
            })
            .unwrap_or("wechat MCP tool returned isError=true");
        return Err(CoreError::Proc(format!("wechat MCP tool error: {msg}")));
    }

    let content_resource = result
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| {
            arr.iter()
                .find_map(|item| item.get("resource").filter(|r| !r.is_null()).cloned())
        });

    let mut extracted = if let Some(sc) = result.get("structuredContent").filter(|v| !v.is_null()) {
        sc.clone()
    } else if let Some(parsed) = result
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|item| {
                item.get("text")
                    .and_then(|t| t.as_str())
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            })
        })
    {
        parsed
    } else {
        result
    };

    if let Some(res) = content_resource {
        if let Some(obj) = extracted.as_object_mut() {
            let has_inline_blob = obj.get("data").and_then(|v| v.as_str()).is_some()
                || obj.get("content_base64").and_then(|v| v.as_str()).is_some()
                || obj.get("blob").and_then(|v| v.as_str()).is_some()
                || obj
                    .get("resource")
                    .and_then(|r| r.get("blob"))
                    .and_then(|v| v.as_str())
                    .is_some();
            if !has_inline_blob {
                obj.insert("resource".into(), res);
            }
        }
    }

    Ok(extracted)
}

async fn read_bounded_response_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, CoreError> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(CoreError::Proc(format!(
                "wechat MCP {label} Content-Length {cl} exceeds {max_bytes}-byte cap"
            )));
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CoreError::Proc(format!("wechat MCP {label} read failed: {e}")))?
    {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CoreError::Proc(format!(
                "wechat MCP {label} exceeded {max_bytes}-byte cap"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

struct McpSession<'a> {
    http: &'a reqwest::Client,
    url: &'a Url,
    session_id: Option<String>,
    next_id: u64,
}

impl<'a> McpSession<'a> {
    fn new(http: &'a reqwest::Client, url: &'a Url) -> Self {
        Self {
            http,
            url,
            session_id: None,
            next_id: 1,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn initialize(&mut self) -> Result<(), CoreError> {
        let id = self.alloc_id();
        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "local-ai-workbench",
                    "version": "0.1.0"
                }
            }
        });

        let resp = self
            .http
            .post(self.url.clone())
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Protocol-Version", MCP_PROTOCOL_VERSION)
            .json(&init_body)
            .send()
            .await
            .map_err(|e| CoreError::Proc(format!("wechat MCP initialize failed: {e}")))?;

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.session_id = Some(sid.to_owned());
        }

        if !resp.status().is_success() {
            return Ok(());
        }

        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let bytes =
            read_bounded_response_body(resp, MAX_MCP_RESPONSE_BYTES, "init response").await?;
        if let Ok(rpc) = parse_rpc_envelope(&ct, &bytes) {
            if rpc.error.is_some() {
                return Ok(());
            }
        }

        let notif_body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let mut notif_req = self
            .http
            .post(self.url.clone())
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Protocol-Version", MCP_PROTOCOL_VERSION)
            .json(&notif_body);
        if let Some(sid) = self.session_id.as_deref() {
            notif_req = notif_req.header("Mcp-Session-Id", sid);
        }
        let _ = notif_req.send().await;
        Ok(())
    }

    async fn call_readonly(
        &mut self,
        tool: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, CoreError> {
        if !READ_ONLY_TOOLS.contains(&tool) {
            return Err(CoreError::InvalidInput(format!(
                "wechat MCP write/unknown tool '{tool}' blocked by read-only policy"
            )));
        }

        let id = self.alloc_id();
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments
            }
        });

        let mut req = self
            .http
            .post(self.url.clone())
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Protocol-Version", MCP_PROTOCOL_VERSION)
            .json(&body);
        if let Some(sid) = self.session_id.as_deref() {
            req = req.header("Mcp-Session-Id", sid);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| CoreError::Proc(format!("wechat MCP request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(CoreError::Proc(format!(
                "wechat MCP returned status {}",
                resp.status()
            )));
        }

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.session_id = Some(sid.to_owned());
        }

        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let bytes = read_bounded_response_body(resp, MAX_MCP_RESPONSE_BYTES, "body").await?;

        let rpc = parse_rpc_envelope(&ct, &bytes)?;
        if let Some(err) = rpc.error {
            return Err(CoreError::Proc(format!("wechat MCP error: {err}")));
        }
        let result = rpc
            .result
            .ok_or_else(|| CoreError::Proc("wechat MCP response missing result".into()))?;
        extract_tool_result(result)
    }
}

async fn fetch_all_conversations(
    mcp: &mut McpSession<'_>,
    account_id: &str,
    acct_instance: &str,
    acct_gen: &str,
    effective_dry: bool,
) -> Result<(Vec<WechatConversation>, String, String), CoreError> {
    let mut conversations = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut live_instance = String::new();
    let mut live_gen = String::new();
    let mut completed = false;

    for page_idx in 0..MAX_CONVERSATION_PAGES {
        if page_idx > 0 && !effective_dry {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut args = serde_json::json!({
            "account_id": account_id,
            "page_size": CONVERSATION_PAGE_SIZE,
        });
        if let Some(c) = cursor.as_deref() {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("cursor".into(), serde_json::json!(c));
            }
        }
        attach_session_ctx(&mut args, acct_instance, acct_gen);

        let conv_val = mcp.call_readonly("conversations.list", args).await?;
        let page: ConversationsPage = serde_json::from_value(conv_val).map_err(|e| {
            CoreError::Proc(format!(
                "failed to decode wechat conversations.list response: {e}"
            ))
        })?;

        if live_instance.is_empty() && !page.instance_id.is_empty() {
            live_instance = page.instance_id;
        }
        if live_gen.is_empty() && !page.login_generation.is_empty() {
            live_gen = page.login_generation;
        }

        for conv in page.conversations {
            if seen_ids.insert(conv.conversation_id.clone()) {
                conversations.push(conv);
            }
        }

        let (wants_more, next) = next_page_cursor(page.has_more, page.next_cursor.as_deref());
        if !wants_more {
            completed = true;
            break;
        }
        let Some(next_c) = next else {
            return Err(CoreError::Proc(
                "wechat conversations.list reported has_more=true without next_cursor (fail-closed)"
                    .into(),
            ));
        };
        if !seen_cursors.insert(next_c.clone()) {
            return Err(CoreError::Proc(
                "wechat conversations.list repeating cursor detected (fail-closed)".into(),
            ));
        }
        cursor = Some(next_c);
    }

    if !completed {
        return Err(CoreError::Proc(
            "wechat conversations.list truncated at page limit (fail-closed)".into(),
        ));
    }

    if live_instance.is_empty() {
        live_instance = acct_instance.to_owned();
    }
    if live_gen.is_empty() {
        live_gen = acct_gen.to_owned();
    }

    Ok((conversations, live_instance, live_gen))
}

fn collect_member_ids(member: &serde_json::Value, out: &mut HashSet<String>) {
    match member {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.insert(trimmed.to_owned());
            }
        }
        serde_json::Value::Object(map) => {
            for key in [
                "contact_id",
                "conversation_id",
                "wxid",
                "id",
                "username",
                "user_name",
            ] {
                if let Some(val) = map.get(key) {
                    match val {
                        serde_json::Value::String(s) => {
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                out.insert(trimmed.to_owned());
                            }
                        }
                        serde_json::Value::Number(n) => {
                            out.insert(n.to_string());
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
}

/// Resolves all contact IDs belonging to any tag in `excluded_tags`.
/// Strictly fail-closed: any MCP error, malformed payload, or truncated pagination
/// returns `Err(...)` so private DMs are never scanned without a complete blacklist.
async fn fetch_excluded_tag_members(
    mcp: &mut McpSession<'_>,
    account_id: &str,
    instance_id: &str,
    login_generation: &str,
    excluded_tags: &[String],
    effective_dry: bool,
) -> Result<HashSet<String>, CoreError> {
    let mut matched_tag_ids: Vec<(String, String)> = Vec::new();
    let mut seen_tag_cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut tags_completed = false;

    for page_idx in 0..MAX_TAG_PAGES {
        if page_idx > 0 && !effective_dry {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut args = serde_json::json!({
            "account_id": account_id,
            "page_size": TAG_PAGE_SIZE,
        });
        if let Some(c) = cursor.as_deref() {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("cursor".into(), serde_json::json!(c));
            }
        }
        attach_session_ctx(&mut args, instance_id, login_generation);

        let val = mcp.call_readonly("tags.list", args).await?;
        let page: TagsPage = serde_json::from_value(val)
            .map_err(|e| CoreError::Proc(format!("failed to decode wechat tags.list: {e}")))?;
        let tags = page.tags.ok_or_else(|| {
            CoreError::Proc("wechat tags.list response missing 'tags' array (fail-closed)".into())
        })?;

        for tag in tags {
            let tag_name = tag.name.trim();
            if tag_name.is_empty() {
                continue;
            }
            let is_excluded = excluded_tags
                .iter()
                .any(|ex| !ex.trim().is_empty() && tag_name.eq_ignore_ascii_case(ex.trim()));
            if is_excluded {
                if tag.tag_id.trim().is_empty() {
                    return Err(CoreError::Proc(format!(
                        "wechat excluded tag '{tag_name}' missing tag_id (fail-closed)"
                    )));
                }
                matched_tag_ids.push((tag.tag_id.trim().to_owned(), tag_name.to_owned()));
            }
        }

        let (wants_more, next) = next_page_cursor(page.has_more, page.next_cursor.as_deref());
        if !wants_more {
            tags_completed = true;
            break;
        }
        let Some(next_c) = next else {
            return Err(CoreError::Proc(
                "wechat tags.list reported has_more=true without next_cursor (fail-closed)".into(),
            ));
        };
        if !seen_tag_cursors.insert(next_c.clone()) {
            return Err(CoreError::Proc(
                "wechat tags.list cursor loop detected (fail-closed)".into(),
            ));
        }
        cursor = Some(next_c);
    }

    if !tags_completed {
        return Err(CoreError::Proc(
            "wechat tags.list exceeded pagination cap before completion (fail-closed)".into(),
        ));
    }

    let mut excluded_contact_ids = HashSet::new();
    for (tag_id, tag_name) in matched_tag_ids {
        let mut seen_member_cursors = HashSet::new();
        let mut member_cursor: Option<String> = None;
        let mut members_completed = false;

        for page_idx in 0..MAX_TAG_PAGES {
            if page_idx > 0 && !effective_dry {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut args = serde_json::json!({
                "account_id": account_id,
                "tag_id": tag_id,
                "page_size": TAG_PAGE_SIZE,
            });
            if let Some(c) = member_cursor.as_deref() {
                if let Some(obj) = args.as_object_mut() {
                    obj.insert("cursor".into(), serde_json::json!(c));
                }
            }
            attach_session_ctx(&mut args, instance_id, login_generation);

            let val = mcp.call_readonly("tags.members", args).await?;
            let page: TagMembersPage = serde_json::from_value(val).map_err(|e| {
                CoreError::Proc(format!(
                    "failed to decode wechat tags.members for '{tag_name}': {e}"
                ))
            })?;
            let members = page.members.ok_or_else(|| {
                CoreError::Proc(format!(
                    "wechat tags.members for '{tag_name}' missing 'members' array (fail-closed)"
                ))
            })?;
            for m in &members {
                collect_member_ids(m, &mut excluded_contact_ids);
            }

            let (wants_more, next) = next_page_cursor(page.has_more, page.next_cursor.as_deref());
            if !wants_more {
                members_completed = true;
                break;
            }
            let Some(next_c) = next else {
                return Err(CoreError::Proc(format!(
                    "wechat tags.members for '{tag_name}' reported has_more=true without next_cursor (fail-closed)"
                )));
            };
            if !seen_member_cursors.insert(next_c.clone()) {
                return Err(CoreError::Proc(format!(
                    "wechat tags.members for '{tag_name}' cursor loop detected (fail-closed)"
                )));
            }
            member_cursor = Some(next_c);
        }

        if !members_completed {
            return Err(CoreError::Proc(format!(
                "wechat tags.members for '{tag_name}' exceeded pagination cap (fail-closed)"
            )));
        }
    }

    Ok(excluded_contact_ids)
}

async fn fetch_message_count(
    mcp: &mut McpSession<'_>,
    account_id: &str,
    conversation_id: &str,
    instance_id: &str,
    login_generation: &str,
) -> Result<Option<u64>, CoreError> {
    let mut args = serde_json::json!({
        "account_id": account_id,
        "conversation_id": conversation_id,
    });
    attach_session_ctx(&mut args, instance_id, login_generation);
    let cnt_val = mcp.call_readonly("messages.count", args).await?;
    let parsed: CountResponse = serde_json::from_value(cnt_val).map_err(|e| {
        CoreError::Proc(format!(
            "failed to decode wechat messages.count response: {e}"
        ))
    })?;
    Ok(parsed.count)
}

async fn fetch_chat_messages(
    mcp: &mut McpSession<'_>,
    account_id: &str,
    conversation_id: &str,
    instance_id: &str,
    login_generation: &str,
    effective_dry: bool,
) -> Result<Vec<WechatMessage>, CoreError> {
    let mut all_messages = Vec::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut completed = false;

    for page_idx in 0..MAX_MESSAGE_PAGES {
        if page_idx > 0 && !effective_dry {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // `cursor` and `recent_count` are mutually exclusive in live WeChat MCP.
        let mut args = if let Some(c) = cursor.as_deref() {
            serde_json::json!({
                "account_id": account_id,
                "conversation_id": conversation_id,
                "cursor": c,
                "page_size": MESSAGE_PAGE_SIZE,
                "order": "desc",
            })
        } else {
            serde_json::json!({
                "account_id": account_id,
                "conversation_id": conversation_id,
                "recent_count": INITIAL_RECENT_COUNT,
                "page_size": MESSAGE_PAGE_SIZE,
                "order": "desc",
            })
        };
        attach_session_ctx(&mut args, instance_id, login_generation);

        let msg_val = mcp.call_readonly("messages.query", args).await?;
        let msg_page: MessagesPage = serde_json::from_value(msg_val).map_err(|e| {
            CoreError::Proc(format!(
                "failed to decode wechat messages.query response: {e}"
            ))
        })?;

        all_messages.extend(msg_page.messages);

        // Continue paginating even when an intermediate page returns `messages: []` with `has_more: true`.
        let (wants_more, next) =
            next_page_cursor(msg_page.has_more, msg_page.next_cursor.as_deref());
        if !wants_more {
            completed = true;
            break;
        }
        let Some(next_c) = next else {
            return Err(CoreError::Proc(format!(
                "wechat messages.query for '{conversation_id}' reported has_more=true without next_cursor (fail-closed)"
            )));
        };
        if !seen_cursors.insert(next_c.clone()) {
            return Err(CoreError::Proc(format!(
                "wechat messages.query for '{conversation_id}' repeating cursor detected (fail-closed)"
            )));
        }
        cursor = Some(next_c);
    }

    if !completed {
        return Err(CoreError::Proc(format!(
            "wechat messages.query for '{conversation_id}' truncated at page limit (fail-closed)"
        )));
    }

    Ok(all_messages)
}

#[allow(clippy::too_many_arguments)]
async fn download_and_save_attachment(
    mcp: &mut McpSession<'_>,
    assistant_home: &Path,
    account_id: &str,
    conversation_id: &str,
    msg_id: &str,
    att: &WechatAttachment,
    fallback_file_name: Option<&str>,
    instance_id: &str,
    login_generation: &str,
) -> Result<String, CoreError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut byte_offset: u64 = 0;
    let mut source_version: Option<String> = None;
    let mut server_file_name: Option<String> = None;
    let mut declared_total_size: Option<u64> = None;
    let mut finished = false;

    for _chunk_idx in 0..MAX_READ_FILE_CHUNKS {
        let mut args = serde_json::json!({
            "account_id": account_id,
            "conversation_id": conversation_id,
            "media_ref": att.media_ref,
            "byte_offset": byte_offset,
            "byte_length": READ_FILE_CHUNK_BYTES,
            "allow_download": false,
        });
        if let Some(sv) = source_version.as_deref().filter(|s| !s.is_empty()) {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("source_version".into(), serde_json::json!(sv));
            }
        }
        attach_session_ctx(&mut args, instance_id, login_generation);

        let val = mcp.call_readonly("messages.read_file", args).await?;

        let total_size = val.get("total_size").and_then(|v| v.as_u64());
        if let Some(ts) = total_size {
            if ts > MAX_ATTACHMENT_BYTES as u64 {
                return Err(CoreError::InvalidInput(format!(
                    "wechat attachment total_size {ts} exceeds 30 MiB cap"
                )));
            }
            declared_total_size = Some(ts);
        }

        if let Some(sv) = val
            .get("source_version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match source_version.as_deref() {
                Some(prev) if prev != sv => {
                    return Err(CoreError::Proc(
                        "wechat attachment source_version changed mid-read".into(),
                    ));
                }
                None => source_version = Some(sv.to_owned()),
                _ => {}
            }
        }

        if server_file_name.is_none() {
            server_file_name = val
                .get("file_name")
                .or_else(|| val.get("filename"))
                .or_else(|| val.get("name"))
                .or_else(|| val.pointer("/resource/name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }

        let b64_opt = val
            .pointer("/resource/blob")
            .or_else(|| val.get("content_base64"))
            .or_else(|| val.get("data"))
            .or_else(|| val.get("blob"))
            .and_then(|v| v.as_str());
        let Some(b64) = b64_opt else {
            return Err(CoreError::Proc(
                "wechat messages.read_file response missing base64 chunk".into(),
            ));
        };

        // Pre-check base64 payload against remaining 30 MiB budget before allocating/decoding.
        let remaining_bytes = MAX_ATTACHMENT_BYTES.saturating_sub(buf.len());
        let max_non_ws_b64 = remaining_bytes.div_ceil(3).saturating_mul(4);
        let max_raw_b64 = max_non_ws_b64
            .saturating_add(max_non_ws_b64 / 32)
            .saturating_add(16);
        if b64.len() > max_raw_b64 {
            return Err(CoreError::InvalidInput(
                "wechat attachment base64 chunk exceeds remaining 30 MiB budget".into(),
            ));
        }
        let non_ws_len = b64.bytes().filter(|b| !b.is_ascii_whitespace()).count();
        if non_ws_len > max_non_ws_b64 {
            return Err(CoreError::InvalidInput(
                "wechat attachment base64 chunk exceeds remaining 30 MiB budget".into(),
            ));
        }

        let chunk = decode_base64(b64)?;
        if buf.len().saturating_add(chunk.len()) > MAX_ATTACHMENT_BYTES {
            return Err(CoreError::InvalidInput(
                "wechat attachment decoded bytes exceed 30 MiB cap".into(),
            ));
        }
        buf.extend_from_slice(&chunk);

        let eof = val
            .get("eof")
            .or_else(|| val.get("is_eof"))
            .and_then(|v| v.as_bool());
        let has_more = val.get("has_more").and_then(|v| v.as_bool());
        let next_offset = val.get("next_offset").and_then(|v| v.as_u64());

        if eof == Some(true)
            || has_more == Some(false)
            || total_size.is_some_and(|ts| (buf.len() as u64) >= ts)
        {
            finished = true;
            break;
        }

        let wants_more = eof == Some(false)
            || has_more == Some(true)
            || next_offset.is_some_and(|no| no > byte_offset);
        if !wants_more {
            finished = true;
            break;
        }
        if chunk.is_empty() {
            return Err(CoreError::Proc(
                "wechat messages.read_file returned empty chunk while more data remained (fail-closed)"
                    .into(),
            ));
        }

        if let Some(no) = next_offset {
            if no <= byte_offset {
                return Err(CoreError::Proc(
                    "wechat messages.read_file next_offset did not advance".into(),
                ));
            }
            byte_offset = no;
        } else {
            byte_offset = byte_offset.saturating_add(chunk.len() as u64);
        }
    }

    if !finished {
        return Err(CoreError::Proc(
            "wechat messages.read_file exceeded max chunk count".into(),
        ));
    }
    if buf.is_empty() {
        return Err(CoreError::Proc(
            "wechat messages.read_file returned empty attachment".into(),
        ));
    }
    if let Some(ts) = declared_total_size {
        if (buf.len() as u64) < ts {
            return Err(CoreError::Proc(format!(
                "wechat messages.read_file truncated: received {} of declared {ts} bytes (fail-closed)",
                buf.len()
            )));
        }
    }

    let raw_name = if !att.file_name.trim().is_empty() {
        att.file_name.trim()
    } else if let Some(s) = server_file_name.as_deref() {
        s
    } else if let Some(s) = fallback_file_name.filter(|s| !s.trim().is_empty()) {
        s.trim()
    } else {
        att.media_ref.trim()
    };

    let chat_hash = sha256_hex_16(conversation_id);
    let safe_msg_id = sanitize_msg_id(msg_id);
    let safe_name = sanitize_attachment_filename(raw_name);
    let file_basename = format!("{safe_msg_id}_{safe_name}");

    let att_root = assistant_home.join("attachments");
    let wx_root = att_root.join("wechat");
    let chat_dir = wx_root.join(&chat_hash);
    for d in [&att_root, &wx_root, &chat_dir] {
        if !d.exists() {
            DirBuilder::new().recursive(true).mode(0o700).create(d)?;
        }
        let _ = fs::set_permissions(d, Permissions::from_mode(0o700));
    }

    let dest = chat_dir.join(&file_basename);
    if dest.parent() != Some(chat_dir.as_path()) {
        return Err(CoreError::InvalidInput(
            "attachment destination escaped target directory".into(),
        ));
    }
    let lock_path = resolve_lock_path(assistant_home, "wechat_attachments.lock");
    atomic_write_bytes_with_lock(&dest, &lock_path, &buf)?;

    Ok(format!("attachments/wechat/{chat_hash}/{file_basename}"))
}

async fn persist_fail_cursor(ctx: &TaskContext, prev_cursor: Option<&CursorRow>, err: &CoreError) {
    let red_err = redact(&err.to_string()).text;
    let prev_fails = prev_cursor.map_or(0, |c| c.consecutive_fails);
    let fail_cursor = CursorRow {
        source_key: SOURCE_KEY.into(),
        latest_event_at: prev_cursor
            .map(|c| c.latest_event_at.clone())
            .unwrap_or_default(),
        source_updated_at: prev_cursor
            .map(|c| c.source_updated_at.clone())
            .unwrap_or_default(),
        last_ok_fetched_at: prev_cursor
            .map(|c| c.last_ok_fetched_at.clone())
            .unwrap_or_default(),
        last_ok_cursor: prev_cursor
            .map(|c| c.last_ok_cursor.clone())
            .unwrap_or_default(),
        processed_cursor: prev_cursor
            .map(|c| c.processed_cursor.clone())
            .unwrap_or_default(),
        writeback_status: "fail".into(),
        last_err: red_err,
        consecutive_fails: prev_fails.saturating_add(1),
        meta_json: prev_cursor
            .map(|c| c.meta_json.clone())
            .unwrap_or_else(|| "{}".into()),
    };
    let mut store = ctx.store.lock().await;
    if let Err(db_err) = store.insert_events_with_cursor(&[], Some(&fail_cursor)) {
        tracing::warn!(error = %db_err, "failed to persist collect_wechat failure cursor");
    }
}

pub async fn run(ctx: &TaskContext) -> Result<TaskOutcome, CoreError> {
    let wcfg = &ctx.config.channels.wechat;
    if wcfg.mcp_url.trim().is_empty() {
        return Ok(TaskOutcome::skipped(
            TaskId::CollectWechat,
            "wechat mcp_url not configured",
        ));
    }

    let mcp_url = validate_loopback_mcp_url(&wcfg.mcp_url)?;

    let wave1_groups: HashSet<&str> = wcfg
        .wave1_chat_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let wave2_groups: HashSet<&str> = wcfg
        .wave2_chat_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let wave3_groups: HashSet<&str> = wcfg
        .wave3_chat_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let entities = crate::persona_learner::load_entities_json(&ctx.assistant_home);
    let (departed_ids, departed_names) =
        crate::persona_learner::collect_departed_matchers(entities.as_ref());

    let whitelist_dms: HashSet<&str> = wcfg
        .whitelist_dm_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !departed_ids.contains(&s.to_ascii_lowercase()))
        .collect();

    // Fail-closed: never scan unregistered conversations when whitelist is empty.
    if wave1_groups.is_empty()
        && wave2_groups.is_empty()
        && wave3_groups.is_empty()
        && whitelist_dms.is_empty()
    {
        return Ok(TaskOutcome::skipped(
            TaskId::CollectWechat,
            "wechat whitelist empty (fail-closed)",
        ));
    }

    let effective_dry = ctx.dry_run
        || ctx.config.global.dry_run
        || ctx.config.tasks.get(SOURCE_KEY).is_some_and(|t| t.dry_run);

    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| CoreError::Internal(format!("reqwest build failed: {e}")))?;

    let prev_cursor = {
        let store = ctx.store.lock().await;
        store.get_cursor(SOURCE_KEY)?
    };
    let mut meta: WechatMeta = prev_cursor
        .as_ref()
        .and_then(|c| serde_json::from_str(&c.meta_json).ok())
        .unwrap_or_default();

    // Sync from_now cutoff when `advance_cursor_from_now` set `writeback_status = 'from_now'`.
    if let Some(prev) = prev_cursor.as_ref() {
        if prev.writeback_status == "from_now" {
            let cursor_ts = prev.last_ok_cursor.trim();
            if let Ok(cursor_dt) = DateTime::parse_from_rfc3339(cursor_ts) {
                let should_update = match meta
                    .from_now_cutoff
                    .as_deref()
                    .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
                {
                    Some(existing_dt) => cursor_dt > existing_dt,
                    None => true,
                };
                if should_update {
                    meta.from_now_cutoff = Some(cursor_ts.to_owned());
                }
            }
        }
    }
    let from_now_cutoff_dt = meta
        .from_now_cutoff
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok());

    let wave2_due = !wave2_groups.is_empty() && is_wave2_due(ctx.now, &meta.wave2_last_run_at);
    let wave3_due = !wave3_groups.is_empty() && is_wave3_due(ctx.now, &meta.wave3_last_run_at);

    let mut eligible_groups: HashSet<&str> = wave1_groups.clone();
    if wave2_due {
        eligible_groups.extend(wave2_groups.iter().copied());
    }
    if wave3_due {
        eligible_groups.extend(wave3_groups.iter().copied());
    }

    let mut mcp = McpSession::new(&http, &mcp_url);
    if let Err(err) = mcp.initialize().await {
        persist_fail_cursor(ctx, prev_cursor.as_ref(), &err).await;
        return Err(err);
    }

    let acct_val = match mcp
        .call_readonly("accounts.list", serde_json::json!({}))
        .await
    {
        Ok(v) => v,
        Err(err) => {
            persist_fail_cursor(ctx, prev_cursor.as_ref(), &err).await;
            return Err(err);
        }
    };
    let acct_resp: AccountsResponse = match serde_json::from_value(acct_val).map_err(|e| {
        CoreError::Proc(format!(
            "failed to decode wechat accounts.list response: {e}"
        ))
    }) {
        Ok(r) => r,
        Err(err) => {
            persist_fail_cursor(ctx, prev_cursor.as_ref(), &err).await;
            return Err(err);
        }
    };
    let (account_id, acct_instance, acct_gen) = if let Some(first) = acct_resp.accounts.first() {
        (
            first.account_id.clone(),
            first.instance_id.clone(),
            first.login_generation.clone(),
        )
    } else {
        (
            acct_resp.account_id.clone(),
            acct_resp.instance_id.clone(),
            acct_resp.login_generation.clone(),
        )
    };
    if account_id.trim().is_empty() {
        let err = CoreError::Proc("wechat accounts.list returned empty account_id".into());
        persist_fail_cursor(ctx, prev_cursor.as_ref(), &err).await;
        return Err(err);
    }

    let (conversations, live_instance, live_gen) = match fetch_all_conversations(
        &mut mcp,
        &account_id,
        &acct_instance,
        &acct_gen,
        effective_dry,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            persist_fail_cursor(ctx, prev_cursor.as_ref(), &err).await;
            return Err(err);
        }
    };

    // Invalidate volatile list cache when (instance_id, login_generation) changes.
    let gen_changed = (!live_instance.is_empty() || !live_gen.is_empty())
        && (live_instance != meta.instance_id || live_gen != meta.login_generation);
    if gen_changed {
        meta.chat_snapshots.clear();
        meta.instance_id = live_instance.clone();
        meta.login_generation = live_gen.clone();
    }

    let excluded_ids: HashSet<&str> = wcfg
        .excluded_chat_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let excluded_names: HashSet<String> = wcfg
        .excluded_names
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let excluded_tags_list: Vec<String> = wcfg
        .excluded_tags
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    // First filter pass: static exclusions, inline tags (when present), and wave/DM whitelists.
    let mut candidates: Vec<&WechatConversation> = Vec::new();
    let mut has_candidate_dm = false;
    for conv in &conversations {
        let cid = conv.conversation_id.trim();
        let dname = conv.display_name.trim();
        if cid.is_empty()
            || excluded_ids.contains(cid)
            || excluded_names.contains(&dname.to_lowercase())
        {
            continue;
        }
        if conv.tags.iter().any(|t| {
            let trimmed = t.trim();
            !trimmed.is_empty()
                && excluded_tags_list
                    .iter()
                    .any(|ex| trimmed.eq_ignore_ascii_case(ex))
        }) {
            continue;
        }
        let is_dm = is_dm_conversation(conv);
        if is_dm {
            if !whitelist_dms.contains(cid)
                || departed_ids.contains(&cid.to_ascii_lowercase())
                || (!dname.is_empty() && departed_names.contains(&dname.to_ascii_lowercase()))
            {
                continue;
            }
            has_candidate_dm = true;
        } else if !eligible_groups.contains(cid) {
            continue;
        }
        candidates.push(conv);
    }

    // Resolve live contact tag blacklist via `tags.list` + `tags.members` before touching any DM.
    // Fails closed if tag enumeration fails while any candidate DM is present.
    let excluded_contact_ids = if has_candidate_dm && !excluded_tags_list.is_empty() {
        match fetch_excluded_tag_members(
            &mut mcp,
            &account_id,
            &live_instance,
            &live_gen,
            &excluded_tags_list,
            effective_dry,
        )
        .await
        {
            Ok(ids) => ids,
            Err(err) => {
                persist_fail_cursor(ctx, prev_cursor.as_ref(), &err).await;
                return Err(err);
            }
        }
    } else {
        HashSet::new()
    };

    candidates.retain(|conv| !excluded_contact_ids.contains(conv.conversation_id.trim()));

    struct ChangedChat<'a> {
        conv: &'a WechatConversation,
        redacted_preview: String,
        known_real_count: Option<u64>,
    }

    let mut changed_chats: Vec<ChangedChat<'_>> = Vec::new();
    let mut meta_dirty = false;

    for conv in candidates {
        let redacted_preview = redact(&conv.last_message_preview).text;
        let prev_snap = meta.chat_snapshots.get(&conv.conversation_id).cloned();
        let base_matches = !gen_changed
            && prev_snap.as_ref().is_some_and(|prev| {
                prev.last_message_at == conv.last_message_at
                    && prev.last_message_preview == redacted_preview
                    && prev.unread_count == conv.unread_count
            });

        if !base_matches {
            changed_chats.push(ChangedChat {
                conv,
                redacted_preview,
                known_real_count: conv.message_count,
            });
            continue;
        }

        let Some(prev) = prev_snap else {
            changed_chats.push(ChangedChat {
                conv,
                redacted_preview,
                known_real_count: conv.message_count,
            });
            continue;
        };

        let near_now = is_near_now(&conv.last_message_at, ctx.now);

        if let Some(c) = conv.message_count {
            if prev.count_calibrated && prev.message_count != c {
                changed_chats.push(ChangedChat {
                    conv,
                    redacted_preview,
                    known_real_count: Some(c),
                });
            } else if !prev.count_calibrated || prev.message_count != c || prev.needs_count_recheck
            {
                if let Some(entry) = meta.chat_snapshots.get_mut(&conv.conversation_id) {
                    entry.message_count = c;
                    entry.count_calibrated = true;
                    entry.needs_count_recheck = near_now;
                    meta_dirty = true;
                }
            }
            continue;
        }

        if !prev.count_calibrated {
            // One-time baseline calibration on the first idle run after a query:
            // captures real server count without falsely thrashing `messages.query`.
            if let Ok(Some(real_total)) = fetch_message_count(
                &mut mcp,
                &account_id,
                &conv.conversation_id,
                &live_instance,
                &live_gen,
            )
            .await
            {
                if let Some(entry) = meta.chat_snapshots.get_mut(&conv.conversation_id) {
                    entry.message_count = real_total;
                    entry.count_calibrated = true;
                    entry.needs_count_recheck = near_now;
                    meta_dirty = true;
                }
            }
            continue;
        }

        if prev.needs_count_recheck || near_now {
            if let Ok(Some(real_total)) = fetch_message_count(
                &mut mcp,
                &account_id,
                &conv.conversation_id,
                &live_instance,
                &live_gen,
            )
            .await
            {
                if real_total != prev.message_count {
                    changed_chats.push(ChangedChat {
                        conv,
                        redacted_preview,
                        known_real_count: Some(real_total),
                    });
                } else if prev.needs_count_recheck && !near_now {
                    if let Some(entry) = meta.chat_snapshots.get_mut(&conv.conversation_id) {
                        entry.needs_count_recheck = false;
                        meta_dirty = true;
                    }
                }
            }
        }
    }

    let now_rfc3339 = ctx.now.to_rfc3339();

    if changed_chats.is_empty() && !gen_changed {
        if !effective_dry && wave2_due {
            meta.wave2_last_run_at = now_rfc3339.clone();
            meta_dirty = true;
        }
        if !effective_dry && wave3_due {
            meta.wave3_last_run_at = now_rfc3339.clone();
            meta_dirty = true;
        }
        let needs_recovery = prev_cursor
            .as_ref()
            .is_some_and(|p| p.consecutive_fails > 0 || p.writeback_status != "ok");
        if needs_recovery || meta_dirty {
            let updated = CursorRow {
                source_key: SOURCE_KEY.into(),
                latest_event_at: prev_cursor
                    .as_ref()
                    .map(|p| p.latest_event_at.clone())
                    .unwrap_or_default(),
                source_updated_at: prev_cursor
                    .as_ref()
                    .map(|p| p.source_updated_at.clone())
                    .unwrap_or_default(),
                last_ok_fetched_at: if needs_recovery || prev_cursor.is_none() {
                    now_rfc3339
                } else {
                    prev_cursor
                        .as_ref()
                        .map(|p| p.last_ok_fetched_at.clone())
                        .unwrap_or_default()
                },
                last_ok_cursor: prev_cursor
                    .as_ref()
                    .map(|p| p.last_ok_cursor.clone())
                    .unwrap_or_else(|| format!("{}:{}", meta.instance_id, meta.login_generation)),
                processed_cursor: prev_cursor
                    .as_ref()
                    .map(|p| p.processed_cursor.clone())
                    .unwrap_or_default(),
                writeback_status: "ok".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: serde_json::to_string(&meta)?,
            };
            let mut store = ctx.store.lock().await;
            store.insert_events_with_cursor(&[], Some(&updated))?;
        }
        return Ok(TaskOutcome::ok(
            TaskId::CollectWechat,
            "wechat idle (0 changed chats)",
        ));
    }

    let fetched_at = now_rfc3339;
    let mut events = Vec::new();
    let mut latest_event_at = prev_cursor
        .as_ref()
        .map(|c| c.latest_event_at.clone())
        .unwrap_or_default();
    let mut fetched_count = 0usize;
    let mut partial_errors: Vec<String> = Vec::new();
    let mut scanned_ok_chats = 0usize;
    let mut scanned_chat_names: Vec<String> = Vec::new();
    let mut wechat_name_map = crate::load_entity_chat_name_map(&ctx.assistant_home);
    let mut wave2_had_error = false;
    let mut wave3_had_error = false;

    for (idx, item) in changed_chats.iter().enumerate() {
        if idx > 0 && !effective_dry {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let conv = item.conv;
        let messages = match fetch_chat_messages(
            &mut mcp,
            &account_id,
            &conv.conversation_id,
            &live_instance,
            &live_gen,
            effective_dry,
        )
        .await
        {
            Ok(msgs) => msgs,
            Err(err) => {
                partial_errors.push(format!(
                    "{}: {}",
                    conv.conversation_id,
                    redact(&err.to_string()).text
                ));
                if wave2_groups.contains(conv.conversation_id.trim()) {
                    wave2_had_error = true;
                }
                if wave3_groups.contains(conv.conversation_id.trim()) {
                    wave3_had_error = true;
                }
                continue;
            }
        };

        scanned_ok_chats += 1;
        let redacted_display_name = redact(&conv.display_name).text;
        if !redacted_display_name.trim().is_empty() {
            wechat_name_map.insert(conv.conversation_id.clone(), redacted_display_name.clone());
            scanned_chat_names.push(redacted_display_name.clone());
        } else {
            scanned_chat_names.push(conv.conversation_id.clone());
        }
        let source_ref = format!("wechat:{}:{}", conv.conversation_id, redacted_display_name);
        let mut skipped_important_attachment = false;

        for m in messages {
            if m.message_ref.trim().is_empty() {
                continue;
            }
            let occurred_at = m
                .created_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| fetched_at.clone());
            if let Some(cutoff_dt) = from_now_cutoff_dt {
                let before_cutoff = if let Ok(msg_dt) = DateTime::parse_from_rfc3339(&occurred_at) {
                    msg_dt < cutoff_dt
                } else if let Some(secs) = parse_timestamp_secs(&occurred_at) {
                    DateTime::from_timestamp(secs, 0).is_some_and(|dt| dt < cutoff_dt.to_utc())
                } else {
                    false
                };
                if before_cutoff {
                    continue;
                }
            }
            fetched_count += 1;
            let mut body = m.resolved_text();
            if !m.attachments.is_empty() {
                for att in &m.attachments {
                    let matched = is_important_attachment(
                        &wcfg.attachment_keywords,
                        &att.file_name,
                        &att.att_type,
                        &att.media_ref,
                        &body,
                    );
                    if matched && !att.media_ref.is_empty() {
                        let _ = (&att.read_status, &att.read_tool);
                        let unavailable = matches!(
                            att.availability.trim().to_ascii_lowercase().as_str(),
                            "unavailable" | "missing" | "expired"
                        );
                        if !effective_dry && !unavailable {
                            match download_and_save_attachment(
                                &mut mcp,
                                &ctx.assistant_home,
                                &account_id,
                                &conv.conversation_id,
                                &m.message_ref,
                                att,
                                m.attachment_name.as_deref(),
                                &live_instance,
                                &live_gen,
                            )
                            .await
                            {
                                Ok(rel_path) => {
                                    body.push_str(&format!(
                                        " [attachment: {}:{} saved={rel_path}]",
                                        att.att_type, att.media_ref
                                    ));
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        chat_id = %conv.conversation_id,
                                        msg_id = %m.message_ref,
                                        error = %err,
                                        "failed to archive wechat attachment"
                                    );
                                    body.push_str(&format!(
                                        " [attachment: {}:{}]",
                                        att.att_type, att.media_ref
                                    ));
                                }
                            }
                        } else {
                            if effective_dry && !unavailable {
                                skipped_important_attachment = true;
                            }
                            body.push_str(&format!(
                                " [attachment: {}:{}]",
                                att.att_type, att.media_ref
                            ));
                        }
                    }
                }
            } else if let Some(att_name) = m.attachment_name.as_deref().filter(|s| !s.is_empty()) {
                let matched =
                    is_important_attachment(&wcfg.attachment_keywords, att_name, "", "", &body);
                if matched {
                    if m.attachment_id.as_deref().is_some_and(|s| !s.is_empty()) {
                        let mut read_args = serde_json::json!({
                            "account_id": account_id,
                            "conversation_id": conv.conversation_id,
                            "message_id": m.message_ref,
                            "attachment_id": m.attachment_id,
                            "allow_download": false
                        });
                        attach_session_ctx(&mut read_args, &live_instance, &live_gen);
                        let _ = mcp.call_readonly("messages.read_file", read_args).await;
                    }
                    body.push_str(&format!(" [attachment: {att_name}]"));
                }
            }

            latest_event_at = max_rfc3339(&latest_event_at, &occurred_at);
            let sender = m
                .sender_name
                .filter(|s| !s.is_empty())
                .or(m.sender_id)
                .unwrap_or_default();

            events.push(NewEvent {
                channel: "wechat".into(),
                chat_id: conv.conversation_id.clone(),
                msg_id: m.message_ref,
                sender,
                occurred_at,
                source_updated_at: conv.last_message_at.clone(),
                fetched_at: fetched_at.clone(),
                provenance: if m.is_self {
                    "user_direct".into()
                } else {
                    "external_untrusted".into()
                },
                body,
                source_ref: source_ref.clone(),
                group_id: String::new(),
                is_self: m.is_self,
            });
        }

        // Capture real count ONLY from server (`conv.message_count` or same-second `messages.count`),
        // NEVER from `messages.len()` which causes false-positive thrash on large chats.
        let near_now = is_near_now(&conv.last_message_at, ctx.now);
        let (final_msg_count, count_calibrated, needs_count_recheck) =
            if let Some(c) = item.known_real_count {
                (c, true, near_now)
            } else if near_now {
                match fetch_message_count(
                    &mut mcp,
                    &account_id,
                    &conv.conversation_id,
                    &live_instance,
                    &live_gen,
                )
                .await
                {
                    Ok(Some(c)) => (c, true, true),
                    Ok(None) | Err(_) => (0, false, true),
                }
            } else {
                (0, false, false)
            };

        if !skipped_important_attachment {
            meta.chat_snapshots.insert(
                conv.conversation_id.clone(),
                ChatSnapshot {
                    last_message_at: conv.last_message_at.clone(),
                    last_message_preview: item.redacted_preview.clone(),
                    unread_count: conv.unread_count,
                    message_count: final_msg_count,
                    count_calibrated,
                    needs_count_recheck,
                    chat_name: redacted_display_name,
                },
            );
        }
    }

    if !effective_dry && wave2_due && !wave2_had_error {
        meta.wave2_last_run_at = fetched_at.clone();
    }
    if !effective_dry && wave3_due && !wave3_had_error {
        meta.wave3_last_run_at = fetched_at.clone();
    }

    if scanned_ok_chats == 0 && !partial_errors.is_empty() {
        let err = CoreError::Proc(partial_errors.join("; "));
        persist_fail_cursor(ctx, prev_cursor.as_ref(), &err).await;
        return Err(err);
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
        (
            fetched_at,
            format!("{}:{}", meta.instance_id, meta.login_generation),
            "ok".to_owned(),
            0,
        )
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

    let status = if is_partial {
        "partial"
    } else if effective_dry {
        "dry_run"
    } else {
        "ok"
    };

    let coverage_range = crate::format_coverage_range(
        &format!("已巡检 {scanned_ok_chats} 个群"),
        &batch.inserted_by_chat,
        &wechat_name_map,
        &scanned_chat_names,
    );

    Ok(TaskOutcome {
        task_id: TaskId::CollectWechat,
        status: status.into(),
        fetched_count,
        inserted_count: batch.inserted,
        skipped_count: batch.skipped,
        redacted_count: batch.redacted_count,
        llm_calls: 0,
        est_tokens: 0,
        summary: format!(
            "{} chats scanned, {} events inserted",
            scanned_ok_chats, batch.inserted
        ),
        coverage_range,
        error_summary: err_summary,
    })
}
