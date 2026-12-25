use std::collections::BTreeSet;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use workbench_core::config::{resolve_path_template, Config};
use workbench_core::llm_client::wrap_untrusted_data;
use workbench_core::redact::redact;
use workbench_core::store::{EventRow, ItemRow, NewEvent, PromiseRow, RecurringIssueRow, Store};

const MIN_CONTEXT_EXCERPT_CHARS: usize = 2_000;
const MAX_CONTEXT_EXCERPT_CHARS: usize = 32_000;
const MIN_MATTERS_READ_BYTES: usize = 256 * 1024;

/// Derives per-section character budget (`[ENTITIES]`, `[ROLE_BOUNDARIES]`, `[KNOWN_ISSUES]`,
/// `[WORKSPACE_CONTEXT]`) proportionally from `llm.triage_prompt_max_bytes`:
/// - 400 KB default -> 16,000 chars/section (8x larger than legacy 2,000 cap; 4 full CJK sections
///   stay under half of total UTF-8 byte budget, preserving >200 KB for `[HIST]` + `[NEW]`).
/// - 800 KB+ -> scales up to 32,000 chars/section.
/// - <= 50 KB -> floors at 2,000 chars/section.
pub fn context_section_char_limit(config: &Config) -> usize {
    (config.llm.triage_prompt_max_bytes / 25)
        .clamp(MIN_CONTEXT_EXCERPT_CHARS, MAX_CONTEXT_EXCERPT_CHARS)
}

pub fn collect_g5_chat_ids(config: &Config) -> BTreeSet<&str> {
    let mut g5: BTreeSet<&str> = config
        .groups
        .g5_invoice
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let inv_chat = config.channels.invoice.chat_id.trim();
    if !inv_chat.is_empty() {
        g5.insert(inv_chat);
    }
    g5
}

pub fn is_g5_source_ref(source_ref: &str, g5_chats: &BTreeSet<&str>) -> bool {
    let trimmed = source_ref.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("invoice:") || lower == "invoice" || lower.contains("g5_invoice") {
        return true;
    }
    if lower
        .split([':', '/', '|', ',', ' ', '\t'])
        .any(|tok| tok == "invoice")
    {
        return true;
    }
    trimmed
        .split([':', '/', '|', ',', ' ', '\t'])
        .any(|tok| !tok.is_empty() && g5_chats.contains(tok))
}

pub fn is_g5_invoice_event(ev: &EventRow, g5_chats: &BTreeSet<&str>) -> bool {
    ev.channel.trim().eq_ignore_ascii_case("invoice")
        || ev.group_id.trim().eq_ignore_ascii_case("g5_invoice")
        || ev.chat_id.trim().eq_ignore_ascii_case("g5_invoice")
        || g5_chats.contains(ev.chat_id.trim())
        || is_g5_source_ref(&ev.source_ref, g5_chats)
}

pub fn is_g5_invoice_item(item: &ItemRow, g5_chats: &BTreeSet<&str>) -> bool {
    item.channel.trim().eq_ignore_ascii_case("invoice")
        || item.chat_id.trim().eq_ignore_ascii_case("g5_invoice")
        || g5_chats.contains(item.chat_id.trim())
        || item.relation.to_ascii_lowercase().contains("g5_invoice")
        || item.entity.to_ascii_lowercase().contains("g5_invoice")
        || is_g5_source_ref(&item.source_ref, g5_chats)
}

pub fn is_g5_invoice_promise(promise: &PromiseRow, g5_chats: &BTreeSet<&str>) -> bool {
    is_g5_source_ref(&promise.source_ref, g5_chats)
        || promise
            .counterpart
            .to_ascii_lowercase()
            .contains("g5_invoice")
        || promise.owner.to_ascii_lowercase().contains("g5_invoice")
}

pub fn is_g5_invoice_issue(issue: &RecurringIssueRow, g5_chats: &BTreeSet<&str>) -> bool {
    let bucket_trimmed = issue.bucket.trim();
    let bucket_lower = bucket_trimmed.to_ascii_lowercase();
    bucket_lower == "invoice"
        || bucket_lower.contains("g5_invoice")
        || g5_chats.contains(bucket_trimmed)
        || is_g5_source_ref(&issue.source_ref, g5_chats)
}

fn default_p2() -> String {
    "P2".to_owned()
}

fn default_action_kind() -> String {
    "action".to_owned()
}

fn default_promise_dir() -> String {
    "i_owe".to_owned()
}

fn default_promise_status() -> String {
    "todo".to_owned()
}

fn de_opt_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn de_action_needed<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Null => Ok(String::new()),
        serde_json::Value::Bool(true) => Ok("true".to_owned()),
        serde_json::Value::Bool(false) => Ok(String::new()),
        serde_json::Value::String(s) => Ok(s.trim().to_owned()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        _ => Ok(String::new()),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TriagedItem {
    #[serde(default = "default_p2", deserialize_with = "de_opt_string")]
    pub priority: String,
    #[serde(default = "default_action_kind", deserialize_with = "de_opt_string")]
    pub kind: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub relation: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub entity: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub title: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub summary: String,
    #[serde(default, deserialize_with = "de_action_needed")]
    pub action_needed: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub owner: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub due: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub source_ref: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub channel: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub chat_id: String,
}

impl TriagedItem {
    pub fn requires_action(&self) -> bool {
        let trimmed = self.action_needed.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        !matches!(lower.as_str(), "false" | "no" | "none" | "0" | "n/a")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractedPromise {
    #[serde(default = "default_promise_dir", deserialize_with = "de_opt_string")]
    pub direction: String,
    #[serde(default = "default_promise_status", deserialize_with = "de_opt_string")]
    pub status: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub text: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub counterpart: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub owner: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub due: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub source_ref: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractedIssue {
    #[serde(default, deserialize_with = "de_opt_string")]
    pub bucket: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub model_or_vendor: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub symptom: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub root_cause_or_fix: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub source_ref: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NeedBackfill {
    #[serde(default, deserialize_with = "de_opt_string")]
    pub chat_id: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub keyword: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub reason: String,
}

fn de_promises_flexible<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<ExtractedPromise>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Array(arr) = val else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr {
        match elem {
            serde_json::Value::String(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(ExtractedPromise {
                        direction: default_promise_dir(),
                        status: default_promise_status(),
                        text: trimmed.to_owned(),
                        ..Default::default()
                    });
                }
            }
            serde_json::Value::Object(_) => {
                if let Ok(mut parsed) = serde_json::from_value::<ExtractedPromise>(elem) {
                    if parsed.direction.trim().is_empty() {
                        parsed.direction = default_promise_dir();
                    }
                    if parsed.status.trim().is_empty() {
                        parsed.status = default_promise_status();
                    }
                    out.push(parsed);
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn de_flexible_i64<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Number(n) => Ok(n.as_i64().unwrap_or(0)),
        serde_json::Value::String(s) => {
            let clean = s
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .trim_start_matches('#')
                .trim();
            Ok(clean.parse::<i64>().unwrap_or(0))
        }
        _ => Ok(0),
    }
}

fn de_vec_or_null<'de, D, T>(deserializer: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ItemProgressUpdate {
    #[serde(default, deserialize_with = "de_flexible_i64")]
    pub id: i64,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub status: String,
    #[serde(default, alias = "summary", deserialize_with = "de_opt_string")]
    pub summary_update: String,
    #[serde(default, deserialize_with = "de_action_needed")]
    pub action_needed: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub owner: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub due: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromiseProgressUpdate {
    #[serde(default, deserialize_with = "de_flexible_i64")]
    pub id: i64,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub status: String,
    #[serde(
        default,
        alias = "note_update",
        alias = "resolution_note",
        deserialize_with = "de_opt_string"
    )]
    pub note: String,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub due: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TriageBatchOutput {
    #[serde(default, deserialize_with = "de_opt_string")]
    pub group: String,
    #[serde(default)]
    pub items: Vec<TriagedItem>,
    #[serde(default, deserialize_with = "de_vec_or_null")]
    pub item_updates: Vec<ItemProgressUpdate>,
    #[serde(default, deserialize_with = "de_promises_flexible")]
    pub promises: Vec<ExtractedPromise>,
    #[serde(default, deserialize_with = "de_vec_or_null")]
    pub promise_updates: Vec<PromiseProgressUpdate>,
    #[serde(default, alias = "issues")]
    pub recurring_issues: Vec<ExtractedIssue>,
    #[serde(default)]
    pub need_backfill: Vec<NeedBackfill>,
    #[serde(default)]
    pub urgent_p0: Vec<DigestEntry>,
    #[serde(default)]
    pub pending_p1: Vec<DigestEntry>,
    #[serde(default)]
    pub risks: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DigestEntry {
    pub title: String,
    pub detail: String,
    pub source_ref: String,
}

impl<'de> serde::Deserialize<'de> for DigestEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            Str(String),
            Obj {
                #[serde(default)]
                title: String,
                #[serde(default)]
                detail: String,
                #[serde(default)]
                source_ref: String,
            },
        }
        match Helper::deserialize(deserializer)? {
            Helper::Str(s) => Ok(Self {
                title: s,
                detail: String::new(),
                source_ref: String::new(),
            }),
            Helper::Obj {
                title,
                detail,
                source_ref,
            } => Ok(Self {
                title,
                detail,
                source_ref,
            }),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DigestGroupSummary {
    pub group: String,
    #[serde(default)]
    pub urgent_p0: Vec<DigestEntry>,
    #[serde(default)]
    pub pending_p1: Vec<DigestEntry>,
    #[serde(default)]
    pub promises: Vec<String>,
    #[serde(default)]
    pub risks: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DigestFinalOutput {
    #[serde(default)]
    pub headline: String,
    #[serde(default)]
    pub p0_actions: Vec<DigestEntry>,
    #[serde(default)]
    pub p1_followup: Vec<DigestEntry>,
    #[serde(default)]
    pub rd_product: Vec<DigestEntry>,
    #[serde(default)]
    pub supply_chain: Vec<DigestEntry>,
    #[serde(default)]
    pub clients_sales: Vec<DigestEntry>,
    #[serde(default)]
    pub management_ops: Vec<DigestEntry>,
    #[serde(default)]
    pub calendar_agenda: Vec<String>,
    #[serde(default)]
    pub calendar_conflicts: Vec<String>,
    #[serde(default)]
    pub health_notes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ActiveContextBundle {
    pub entities_summary: String,
    pub role_boundaries_summary: String,
    pub open_items_summary: String,
    pub open_promises_summary: String,
    pub known_issues_summary: String,
    pub current_matters_excerpt: String,
    pub user_preferences_and_notes: String,
    pub redacted_count: usize,
}

fn read_regular_file_capped(path: &Path, max_bytes: usize) -> Option<String> {
    let sym_meta = fs::symlink_metadata(path).ok()?;
    if !sym_meta.file_type().is_file() {
        return None;
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        const MACOS_O_NOFOLLOW: i32 = 0x0100;
        const MACOS_O_NONBLOCK: i32 = 0x0004;
        opts.custom_flags(MACOS_O_NOFOLLOW | MACOS_O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(u64::try_from(max_bytes).unwrap_or(u64::MAX))
        .read_to_end(&mut buf)
        .ok()?;
    match std::str::from_utf8(&buf) {
        Ok(s) => Some(s.to_owned()),
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            std::str::from_utf8(&buf[..valid_up_to])
                .ok()
                .map(str::to_owned)
        }
    }
}

fn current_matters_candidates(assistant_home: &Path, workspace_dir: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let trimmed_ws = workspace_dir.trim();
    if !trimmed_ws.is_empty() {
        let ws = resolve_path_template(trimmed_ws, assistant_home);
        candidates.push(ws.join("全局").join("当前事项.md"));
        candidates.push(ws.join("当前事项.md"));
    }
    candidates.push(assistant_home.join("当前事项.md"));
    candidates.push(assistant_home.join("全局").join("当前事项.md"));
    if let Some(parent) = assistant_home.parent() {
        candidates.push(parent.join("全局").join("当前事项.md"));
    }
    candidates
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    s.chars().take(max_chars).collect()
}

fn split_key_tokens(key: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = key.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if c.is_ascii_uppercase() {
            let prev_lower_or_digit =
                i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
            let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
            let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
            if !cur.is_empty() && (prev_lower_or_digit || (prev_upper && next_lower)) {
                tokens.push(std::mem::take(&mut cur));
            }
            cur.push(c.to_ascii_lowercase());
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn is_sensitive_entity_key(key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return false;
    }
    const ZH_SENSITIVE: &[&str] = &[
        "手机",
        "电话",
        "税号",
        "纳税人识别号",
        "统一社会信用代码",
        "银行",
        "公户",
        "账号",
        "账户",
        "卡号",
        "住址",
        "地址",
        "门牌",
        "身份证",
        "证件",
        "密码",
        "密钥",
        "令牌",
        "验证码",
    ];
    if ZH_SENSITIVE.iter().any(|kw| trimmed.contains(kw)) {
        return true;
    }

    let tokens = split_key_tokens(trimmed);
    if tokens.is_empty() {
        return false;
    }
    const SENSITIVE_TOKENS: &[&str] = &[
        "phone",
        "phones",
        "mobile",
        "mobiles",
        "cell",
        "cellphone",
        "tel",
        "telephone",
        "telephones",
        "mob",
        "uscc",
        "tin",
        "tax",
        "taxid",
        "taxno",
        "taxcode",
        "bank",
        "banks",
        "iban",
        "swift",
        "acct",
        "account",
        "accounts",
        "card",
        "cards",
        "address",
        "addresses",
        "addr",
        "street",
        "doorplate",
        "idcard",
        "ssn",
        "passport",
        "password",
        "passwords",
        "passwd",
        "pwd",
        "passcode",
        "secret",
        "secrets",
        "token",
        "tokens",
        "apikey",
        "cookie",
        "cookies",
        "otp",
        "otps",
        "credential",
        "credentials",
        "privatekey",
    ];
    if tokens
        .iter()
        .any(|t| SENSITIVE_TOKENS.contains(&t.as_str()))
    {
        return true;
    }

    let joined = tokens.join("_");
    const SENSITIVE_PHRASES: &[&str] = &[
        "tax_id",
        "tax_no",
        "tax_num",
        "tax_number",
        "tax_code",
        "bank_account",
        "bank_acct",
        "bank_no",
        "bank_card",
        "account_no",
        "account_num",
        "account_number",
        "acct_no",
        "card_no",
        "card_num",
        "card_number",
        "home_address",
        "id_card",
        "id_no",
        "id_num",
        "id_number",
        "national_id",
        "resident_id",
        "api_key",
        "access_key",
        "secret_key",
        "private_key",
        "auth_code",
        "verification_code",
        "chat_names",
        "wechat_chats",
        "chat_catalog",
        "dm_candidates",
    ];
    SENSITIVE_PHRASES.iter().any(|p| joined.contains(p))
}

fn strip_sensitive_entity_fields(val: &serde_json::Value) -> Option<serde_json::Value> {
    match val {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(serde_json::Value::Bool(*b)),
        serde_json::Value::Number(n) => Some(serde_json::Value::Number(n.clone())),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(serde_json::Value::String(trimmed.to_owned()))
            }
        }
        serde_json::Value::Array(arr) => {
            let kept: Vec<serde_json::Value> = arr
                .iter()
                .filter_map(strip_sensitive_entity_fields)
                .collect();
            if kept.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(kept))
            }
        }
        serde_json::Value::Object(map) => {
            let mut kept = serde_json::Map::new();
            for (k, v) in map {
                if is_sensitive_entity_key(k) {
                    continue;
                }
                if let Some(clean_v) = strip_sensitive_entity_fields(v) {
                    kept.insert(k.clone(), clean_v);
                }
            }
            if kept.is_empty() {
                None
            } else {
                Some(serde_json::Value::Object(kept))
            }
        }
    }
}

fn format_entity_scalar(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.replace(['\r', '\n'], " "))
            }
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn entity_key_rank(key: &str) -> u8 {
    match key.to_ascii_lowercase().as_str() {
        "company" => 0,
        "products" => 1,
        "contacts" => 2,
        "model" | "code" | "name" => 3,
        "aliases" | "alias" => 4,
        "role" => 5,
        _ => 10,
    }
}

fn ordered_object_entries(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Vec<(&str, &serde_json::Value)> {
    let mut entries: Vec<(&str, &serde_json::Value)> =
        map.iter().map(|(k, v)| (k.as_str(), v)).collect();
    entries.sort_by(|(ka, _), (kb, _)| {
        entity_key_rank(ka)
            .cmp(&entity_key_rank(kb))
            .then_with(|| ka.cmp(kb))
    });
    entries
}

fn format_entity_list_item(item: &serde_json::Value, indent: usize, out: &mut Vec<String>) {
    let pad = " ".repeat(indent);
    if let Some(scalar) = format_entity_scalar(item) {
        out.push(format!("{pad}- {scalar}"));
        return;
    }
    match item {
        serde_json::Value::Object(map) => {
            let mut first = true;
            for (k, v) in ordered_object_entries(map) {
                let prefix = if first {
                    first = false;
                    format!("{pad}- ")
                } else {
                    format!("{pad}  ")
                };
                if let Some(scalar) = format_entity_scalar(v) {
                    out.push(format!("{prefix}{k}: {scalar}"));
                } else if let serde_json::Value::Array(arr) = v {
                    let scalars: Vec<String> =
                        arr.iter().filter_map(format_entity_scalar).collect();
                    if scalars.len() == arr.len() && !scalars.is_empty() {
                        out.push(format!("{prefix}{k}: {}", scalars.join(", ")));
                    } else if !arr.is_empty() {
                        out.push(format!("{prefix}{k}:"));
                        for sub_item in arr {
                            format_entity_list_item(sub_item, indent + 4, out);
                        }
                    }
                } else if let serde_json::Value::Object(sub) = v {
                    if !sub.is_empty() {
                        out.push(format!("{prefix}{k}:"));
                        format_entity_value(v, indent + 4, out);
                    }
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for sub_item in arr {
                format_entity_list_item(sub_item, indent + 2, out);
            }
        }
        _ => {}
    }
}

fn format_entity_value(val: &serde_json::Value, indent: usize, out: &mut Vec<String>) {
    let pad = " ".repeat(indent);
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in ordered_object_entries(map) {
                if let Some(scalar) = format_entity_scalar(v) {
                    out.push(format!("{pad}{k}: {scalar}"));
                } else if let serde_json::Value::Array(arr) = v {
                    let scalars: Vec<String> =
                        arr.iter().filter_map(format_entity_scalar).collect();
                    if scalars.len() == arr.len() && !scalars.is_empty() {
                        out.push(format!("{pad}{k}: {}", scalars.join(", ")));
                    } else if !arr.is_empty() {
                        out.push(format!("{pad}{k}:"));
                        for item in arr {
                            format_entity_list_item(item, indent + 2, out);
                        }
                    }
                } else if let serde_json::Value::Object(sub) = v {
                    if !sub.is_empty() {
                        out.push(format!("{pad}{k}:"));
                        format_entity_value(v, indent + 2, out);
                    }
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                format_entity_list_item(item, indent, out);
            }
        }
        other => {
            if let Some(scalar) = format_entity_scalar(other) {
                out.push(format!("{pad}{scalar}"));
            }
        }
    }
}

fn extract_role_boundaries_text(stripped: &serde_json::Value) -> Option<String> {
    let arr = stripped
        .as_object()?
        .get("excluded_work_scopes")?
        .as_array()?;
    let mut lines = Vec::new();
    for entry in arr {
        match entry {
            serde_json::Value::Object(map) => {
                let scope = map
                    .get("scope")
                    .and_then(format_entity_scalar)
                    .unwrap_or_default();
                if scope.is_empty() {
                    continue;
                }
                let owner = map
                    .get("owner")
                    .and_then(format_entity_scalar)
                    .unwrap_or_default();
                let note = map
                    .get("note")
                    .and_then(format_entity_scalar)
                    .unwrap_or_default();
                let line = match (owner.is_empty(), note.is_empty()) {
                    (false, false) => {
                        format!("- 非本人职责：{scope}（负责人：{owner}；规则：{note}）")
                    }
                    (false, true) => format!("- 非本人职责：{scope}（负责人：{owner}）"),
                    (true, false) => format!("- 非本人职责：{scope}（规则：{note}）"),
                    (true, true) => format!("- 非本人职责：{scope}"),
                };
                lines.push(line);
            }
            other => {
                if let Some(scope) = format_entity_scalar(other) {
                    lines.push(format!("- 非本人职责：{scope}"));
                }
            }
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn project_safe_entities_and_boundaries(raw: &str) -> (Option<String>, Option<String>) {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (None, None);
    };
    let Some(mut stripped) = strip_sensitive_entity_fields(&parsed) else {
        return (None, None);
    };
    let boundaries = extract_role_boundaries_text(&stripped);
    if let serde_json::Value::Object(map) = &mut stripped {
        map.remove("excluded_work_scopes");
    }
    let mut lines = Vec::new();
    format_entity_value(&stripped, 0, &mut lines);
    let formatted = lines.join("\n");
    let entities = if formatted.trim().is_empty() {
        None
    } else {
        Some(formatted)
    };
    (entities, boundaries)
}

pub fn load_entities_and_active_context(
    assistant_home: &Path,
    config: &Config,
    store: &Store,
) -> ActiveContextBundle {
    let mut bundle = ActiveContextBundle::default();
    let section_char_cap = context_section_char_limit(config);

    // 1. $ASSISTANT_HOME/entities.json (safe alias/label + role boundary projection, redacted BEFORE truncation)
    let entities_path = assistant_home.join("entities.json");
    let mut ent_parts = Vec::new();
    if entities_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&entities_path) {
            let (entities_text, boundaries_text) = project_safe_entities_and_boundaries(&raw);
            if let Some(formatted) = entities_text {
                let red = redact(formatted.trim());
                bundle.redacted_count += red.total_replacements;
                let capped = truncate_chars(&red.text, section_char_cap);
                if !capped.is_empty() {
                    ent_parts.push(capped);
                }
            }
            if let Some(boundaries) = boundaries_text {
                let red = redact(boundaries.trim());
                bundle.redacted_count += red.total_replacements;
                bundle.role_boundaries_summary = truncate_chars(&red.text, section_char_cap);
            }
        }
    }
    if !config.groups.g1_products.is_empty() {
        let products: Vec<&str> = config
            .groups
            .g1_products
            .keys()
            .map(String::as_str)
            .collect();
        let prod_line = format!("configured_products=[{}]", products.join(", "));
        let red = redact(&prod_line);
        bundle.redacted_count += red.total_replacements;
        ent_parts.push(red.text);
    }
    if !ent_parts.is_empty() {
        bundle.entities_summary = ent_parts.join("\n");
    }

    // 2. Open items, active promises, and known issues from SQLite store (strictly excluding G5 invoice items/promises/issues)
    let g5_chats = collect_g5_chat_ids(config);
    if let Ok(open_items) = store.list_open_items(200) {
        let mut lines = Vec::new();
        for it in open_items
            .into_iter()
            .filter(|it| {
                matches!(it.priority.as_str(), "P0" | "P1" | "P2")
                    && !is_g5_invoice_item(it, &g5_chats)
            })
            .take(100)
        {
            let mut line = format!("- [#{}][{}|{}] {}", it.id, it.priority, it.kind, it.title);
            if !it.entity.is_empty() {
                line.push_str(&format!(" entity={}", it.entity));
            }
            if !it.owner.is_empty() {
                line.push_str(&format!(" owner={}", it.owner));
            }
            if !it.due.is_empty() {
                line.push_str(&format!(" due={}", it.due));
            }
            if !it.source_ref.is_empty() {
                line.push_str(&format!(" ({})", it.source_ref));
            }
            let red = redact(&line);
            bundle.redacted_count += red.total_replacements;
            lines.push(red.text);
        }
        bundle.open_items_summary = truncate_chars(&lines.join("\n"), section_char_cap);
    }

    if let Ok(promises) = store.list_promises_filtered(None, None, 200) {
        let mut lines = Vec::new();
        for p in promises
            .into_iter()
            .filter(|p| {
                matches!(p.status.as_str(), "todo" | "doing" | "overdue" | "open")
                    && !is_g5_invoice_promise(p, &g5_chats)
            })
            .take(100)
        {
            let dir = match p.direction.as_str() {
                "outbound" => "i_owe",
                "inbound" => "they_owe",
                other => other,
            };
            let mut line = format!("- [#{}][{}|{}] {}", p.id, dir, p.status, p.text);
            if !p.counterpart.is_empty() {
                line.push_str(&format!(" counterpart={}", p.counterpart));
            }
            if !p.owner.is_empty() {
                line.push_str(&format!(" owner={}", p.owner));
            }
            if !p.due.is_empty() {
                line.push_str(&format!(" due={}", p.due));
            }
            if !p.source_ref.is_empty() {
                line.push_str(&format!(" ({})", p.source_ref));
            }
            let red = redact(&line);
            bundle.redacted_count += red.total_replacements;
            lines.push(red.text);
        }
        bundle.open_promises_summary = truncate_chars(&lines.join("\n"), section_char_cap);
    }

    if let Ok(issues) = store.list_issues(None, 200) {
        let mut lines = Vec::new();
        for iss in issues
            .into_iter()
            .filter(|iss| !is_g5_invoice_issue(iss, &g5_chats))
            .take(100)
        {
            let symptom = iss.symptom.trim().replace(['\r', '\n'], " ");
            if symptom.is_empty() {
                continue;
            }
            let fix = iss.root_cause_or_fix.trim().replace(['\r', '\n'], " ");
            let fix_display = if fix.is_empty() { "待确认" } else { &fix };
            lines.push(format!(
                "- [#{}][{}|{}|出现{}次] 现象：{} | 已定对策：{}",
                iss.id, iss.bucket, iss.model_or_vendor, iss.occurrence_count, symptom, fix_display
            ));
        }
        if !lines.is_empty() {
            let joined = lines.join("\n");
            let red = redact(&joined);
            bundle.redacted_count += red.total_replacements;
            bundle.known_issues_summary = truncate_chars(&red.text, section_char_cap);
        }
    }

    // 3. Optional workspace 当前事项.md excerpt: prefer config.global.workspace_dir, then fallback chain; refuse symlinks.
    let max_read_bytes = section_char_cap
        .saturating_mul(4)
        .max(MIN_MATTERS_READ_BYTES);
    for matters_path in current_matters_candidates(assistant_home, &config.global.workspace_dir) {
        if let Some(raw) = read_regular_file_capped(&matters_path, max_read_bytes) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                // Redact BEFORE truncating so PII straddling section_char_cap cannot leak raw.
                let red = redact(trimmed);
                bundle.redacted_count += red.total_replacements;
                bundle.current_matters_excerpt = truncate_chars(&red.text, section_char_cap);
                break;
            }
        }
    }

    // 4. Confirmed persona rules + recent user handling notes for triage personalization.
    let mut pref_lines = Vec::new();
    if let Ok(rules) = store.list_persona_rules(Some("confirmed"), None, 30) {
        for r in rules {
            let text = r.rule_text.trim().replace(['\r', '\n'], " ");
            if text.is_empty() {
                continue;
            }
            pref_lines.push(format!(
                "- [规则|{}|{}] {}",
                r.audience_bucket, r.category, text
            ));
        }
    }
    if let Ok(notes) = store.list_recent_resolved_notes(20) {
        let mut note_lines = Vec::new();
        for (kind_tag, label, status, note) in notes {
            let clean_note = note.trim().replace(['\r', '\n'], " ");
            if clean_note.is_empty() {
                continue;
            }
            let clean_label = label
                .trim()
                .replace(['\r', '\n'], " ")
                .replace('<', "＜")
                .replace('>', "＞");
            let safe_note = clean_note.replace('<', "＜").replace('>', "＞");
            note_lines.push(format!(
                "- [历史备注|{}|{}] <untrusted_item_label>{}</untrusted_item_label> => {}",
                kind_tag, status, clean_label, safe_note
            ));
        }
        if !note_lines.is_empty() {
            pref_lines.push("<user_notes_reference>".to_owned());
            pref_lines.extend(note_lines);
            pref_lines.push("</user_notes_reference>".to_owned());
        }
    }
    if !pref_lines.is_empty() {
        let joined = pref_lines.join("\n");
        let red = redact(&joined);
        bundle.redacted_count += red.total_replacements;
        bundle.user_preferences_and_notes = truncate_chars(&red.text, section_char_cap);
    }

    bundle
}

pub fn build_sliding_window_prompt(
    hist_events: &[EventRow],
    new_events: &[NewEvent],
    max_chars: usize,
) -> (String, usize) {
    let mut buf = String::new();
    let mut redacted_total = 0usize;

    buf.push_str("[HIST]\n");
    for ev in hist_events {
        let line = format!(
            "- [{}|{}|{}] {}: {}\n",
            ev.occurred_at, ev.channel, ev.chat_id, ev.sender, ev.body
        );
        let red = redact(&line);
        redacted_total += red.total_replacements;
        if buf.len() + red.text.len() > max_chars / 2 {
            break;
        }
        buf.push_str(&red.text);
    }

    buf.push_str("\n[NEW]\n");
    for ev in new_events {
        let line = format!(
            "- [{}|{}|{}] {}: {}\n",
            ev.occurred_at, ev.channel, ev.chat_id, ev.sender, ev.body
        );
        let red = redact(&line);
        redacted_total += red.total_replacements;
        if buf.len() + red.text.len() > max_chars {
            break;
        }
        buf.push_str(&red.text);
    }

    let (wrapped, wrap_red) = wrap_untrusted_data(&buf);
    (wrapped, redacted_total + wrap_red)
}

pub fn build_group_triage_prompt(
    group_name: &str,
    hist_events: &[EventRow],
    new_events: &[(&EventRow, Vec<String>)],
    active_ctx: &ActiveContextBundle,
    max_chars: usize,
) -> (String, usize) {
    let mut buf = String::new();
    let mut redacted_total = 0usize;
    let budget = max_chars.max(2048);

    buf.push_str(&format!("Group: {group_name}\n"));

    if !active_ctx.entities_summary.is_empty() {
        buf.push_str("\n[ENTITIES]\n");
        buf.push_str(&active_ctx.entities_summary);
        buf.push('\n');
    }
    if !active_ctx.role_boundaries_summary.is_empty() {
        buf.push_str("\n[ROLE_BOUNDARIES]\n");
        buf.push_str(&active_ctx.role_boundaries_summary);
        buf.push('\n');
    }
    if !active_ctx.open_items_summary.is_empty() {
        buf.push_str("\n[ACTIVE_ITEMS]\n");
        buf.push_str(&active_ctx.open_items_summary);
        buf.push('\n');
    }
    if !active_ctx.open_promises_summary.is_empty() {
        buf.push_str("\n[ACTIVE_PROMISES]\n");
        buf.push_str(&active_ctx.open_promises_summary);
        buf.push('\n');
    }
    if !active_ctx.known_issues_summary.is_empty() {
        buf.push_str("\n[KNOWN_ISSUES]\n");
        buf.push_str(&active_ctx.known_issues_summary);
        buf.push('\n');
    }
    if !active_ctx.current_matters_excerpt.is_empty() {
        buf.push_str("\n[WORKSPACE_CONTEXT]\n");
        buf.push_str(&active_ctx.current_matters_excerpt);
        buf.push('\n');
    }
    if !active_ctx.user_preferences_and_notes.is_empty() {
        buf.push_str("\n[USER_PREFERENCES_AND_NOTES]\n");
        buf.push_str(&active_ctx.user_preferences_and_notes);
        buf.push('\n');
    }

    let hist_limit = buf
        .len()
        .saturating_add((budget.saturating_sub(buf.len())) / 2);
    buf.push_str("\n[HIST]\n");
    for ev in hist_events {
        let line = format!(
            "- [{}|{}|{}] {}: {}\n",
            ev.occurred_at, ev.channel, ev.chat_id, ev.sender, ev.body
        );
        let red = redact(&line);
        redacted_total += red.total_replacements;
        if buf.len() + red.text.len() > hist_limit {
            break;
        }
        buf.push_str(&red.text);
    }

    buf.push_str("\n[NEW]\n");
    for (ev, radar_tags) in new_events {
        let tag_str = if radar_tags.is_empty() {
            String::new()
        } else {
            format!(" [RADAR:{}]", radar_tags.join(","))
        };
        let line = format!(
            "- [{}|{}|{}|ref={}]{} {}: {}\n",
            ev.occurred_at, ev.channel, ev.chat_id, ev.source_ref, tag_str, ev.sender, ev.body
        );
        let red = redact(&line);
        redacted_total += red.total_replacements;
        if buf.len() + red.text.len() > budget {
            break;
        }
        buf.push_str(&red.text);
    }

    (buf, redacted_total)
}
