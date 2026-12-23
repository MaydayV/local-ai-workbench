use std::collections::{BTreeMap, HashSet};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local, NaiveDate, Utc};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use regex::Regex;
use reqwest::redirect::Policy;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use url::Url;
use zip::ZipArchive;

use workbench_core::config::{
    validate_invoice_root_dir, validate_ledger_filename, Config, InvoiceConfig,
};
use workbench_core::llm_client::ChatMessage;
use workbench_core::notify::{render_card_template, NotifyOutcome, NotifyRequest};
use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::redact::redact;
use workbench_core::rusqlite::{params, OptionalExtension};
use workbench_core::state::{resolve_lock_path, FlockGuard};
use workbench_core::store::Store;
use workbench_core::CoreError;

use crate::{TaskContext, TaskId, TaskOutcome};

pub const MAX_ATTACHMENT_BYTES: usize = 30 * 1024 * 1024;
const DEFAULT_MAX_ARCHIVE_DEPTH: u32 = 2;
const DEFAULT_MAX_ARCHIVE_ENTRIES: usize = 500;
const DEFAULT_MAX_EXTRACT_BYTES: usize = 30 * 1024 * 1024;
const CALLBACK_WINDOW_MINUTES: i64 = 30;
const MAX_CALLBACK_TOKEN_UPDATES: i64 = 2;
const APPROVAL_SCHEMA_CACHE_TTL_HOURS: i64 = 24;
const WECHAT_MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const WECHAT_INVOICE_READ_ONLY_TOOLS: &[&str] = &[
    "accounts.list",
    "messages.query",
    "messages.read_file",
    "messages.read_media",
];
const MAX_MCP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const READ_FILE_CHUNK_BYTES: usize = 786_432;
const MAX_READ_FILE_CHUNKS: usize = 64;
const MAX_INVOICE_MSG_PAGES: usize = 5;
const INVOICE_MSG_PAGE_SIZE: u64 = 30;
const MAX_SAFE_MSG_ID_LEN: usize = 64;
const MAX_SAFE_FILENAME_BYTES: usize = 120;
const MAX_WECHAT_SEEN_KEYS: usize = 500;

const INVOICE_CLASSIFY_CARD_TEMPLATE: &str =
    include_str!("../../templates/feishu_cards/invoice_classify_card.json");
const INVOICE_BATCH_SUBMIT_CARD_TEMPLATE: &str =
    include_str!("../../templates/feishu_cards/invoice_batch_submit_card.json");

const ALLOWED_ARCHIVE_EXTS: &[&str] = &["pdf", "xml", "ofd", "jpg", "jpeg", "png", "webp"];
const USCC_CHARSET: &[u8; 31] = b"0123456789ABCDEFGHJKLMNPQRTUWXY";
const USCC_WEIGHTS: [u32; 17] = [
    1, 3, 9, 27, 19, 26, 16, 17, 20, 29, 25, 13, 8, 24, 10, 30, 28,
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedArchiveFile {
    pub path: PathBuf,
    pub archive_rel_path: String,
    pub depth: u32,
    pub sha256: String,
    pub size_bytes: usize,
    pub is_etc_trans: bool,
    pub etc_group_id: String,
}

fn de_null_as_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedInvoiceCandidate {
    #[serde(default)]
    pub item_index: i64,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub doc_kind: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub invoice_code: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub invoice_number: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub invoice_date: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub buyer_name: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub buyer_tax_id: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub seller_name: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub seller_tax_id: String,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub item_content: String,
    #[serde(default)]
    pub amount_cents: Option<i64>,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub currency: String,
    #[serde(default)]
    pub has_invoice: bool,
    #[serde(default)]
    pub needs_manual_amount: bool,
    #[serde(default)]
    pub buyer_mismatch: bool,
    #[serde(default)]
    pub uncertain_split: bool,
    #[serde(default, deserialize_with = "de_null_as_empty_string")]
    pub remarks: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceJobRow {
    pub id: i64,
    pub source_sha256: String,
    pub item_index: i64,
    pub invoice_code: String,
    pub invoice_number: String,
    pub invoice_date: String,
    pub source_msg_id: String,
    pub file_path: String,
    pub doc_kind: String,
    pub reimburse_mode: Option<String>,
    pub expense_type: String,
    pub expense_content: String,
    pub payment_method: String,
    pub target_folder: String,
    pub buyer_name: String,
    pub buyer_tax_id: String,
    pub seller_name: String,
    pub seller_tax_id: String,
    pub item_content: String,
    pub amount_cents: Option<i64>,
    pub currency: String,
    pub has_invoice: bool,
    pub needs_manual_amount: bool,
    pub remarks: String,
    pub batch_id: String,
    pub etc_group_id: String,
    pub excel_writeback_status: String,
    pub status: String,
    pub approval_instance_code: String,
    pub card_message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExcelSyncResult {
    pub ok: bool,
    pub written_rows: usize,
    pub deferred_locked: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CardCallbackPayload {
    pub operator_open_id: String,
    pub action: String,
    pub job_id: i64,
    #[serde(default)]
    pub batch_id: String,
    #[serde(default)]
    pub callback_token: String,
    #[serde(default)]
    pub open_message_id: String,
    #[serde(default)]
    pub reimburse_mode: Option<String>,
    #[serde(default)]
    pub expense_type: Option<String>,
    #[serde(default)]
    pub expense_content: Option<String>,
    #[serde(default)]
    pub payment_method: Option<String>,
    #[serde(default)]
    pub offset_subkind: Option<String>,
    #[serde(default)]
    pub manual_amount_cents: Option<i64>,
    #[serde(default)]
    pub item_content: Option<String>,
    #[serde(default)]
    pub confirm_buyer_mismatch: bool,
    #[serde(default)]
    pub event_id: String,
    #[serde(default)]
    pub field: Option<String>,
    #[serde(default)]
    pub field_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardAckResult {
    pub ack_within_3s: bool,
    pub patch_via_open_message_id: bool,
    pub callback_update_count: i64,
    pub toast: String,
    pub updated_card: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalBatch {
    pub batch_id: String,
    pub reimburse_mode: String,
    pub currency: String,
    pub expense_type: String,
    pub expense_content: String,
    pub job_ids: Vec<i64>,
    pub total_amount_cents: i64,
    pub attachment_paths: Vec<PathBuf>,
    pub total_attachment_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BatchSubmitStatus {
    Submitted { instance_code: String },
    PendingSubmitUncertain { reason: String },
    DryRunPreview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BatchCardOutcome {
    Submitted {
        batch_id: String,
        status: BatchSubmitStatus,
    },
    Cancelled {
        batch_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredBatchCardRecord {
    batch: ApprovalBatch,
    card_message_id: String,
    status: String,
    #[serde(default)]
    stale_recovered: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WechatCacheRejectedItem {
    pub kv_key: String,
    pub dedup_id: String,
    pub file_hint: String,
    pub msg_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WechatPollResult {
    pub saved: Vec<(PathBuf, String)>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub cache_rejected: Vec<WechatCacheRejectedItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcileOutcome {
    pub job_id: i64,
    pub batch_id: String,
    pub resolved: bool,
    pub new_status: String,
    pub approval_instance_code: String,
}

struct InvoiceRegexes {
    inv_num_labeled: Regex,
    inv_num_20: Regex,
    inv_code_labeled: Regex,
    date_zh: Regex,
    date_iso: Regex,
    buyer_name: Regex,
    buyer_name_fallback: Regex,
    buyer_inline_stop: Regex,
    seller_name: Regex,
    seller_inline_stop: Regex,
    seller_marker: Regex,
    tax_id_labeled: Regex,
    tax_id_standalone: Regex,
    amount_labeled: Regex,
    amount_currency: Regex,
    item_labeled: Regex,
    privileged_buyer_marker: Regex,
}

static INV_RE: OnceLock<InvoiceRegexes> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, CoreError> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("wb_{prefix}_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII temporary file guard created strictly with `0o600` permissions (`create_new`).
/// Guarantees cleanup on any exit/error path unless explicitly persisted via `persist()`.
struct TempFileGuard {
    path: PathBuf,
    persisted: bool,
}

impl TempFileGuard {
    fn create_private(dir: &Path, filename: &str, bytes: &[u8]) -> Result<Self, CoreError> {
        fs::create_dir_all(dir)?;
        let path = dir.join(filename);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let guard = Self {
            path,
            persisted: false,
        };
        fs::set_permissions(&guard.path, Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn persist(mut self, dest: &Path) -> Result<(), CoreError> {
        fs::rename(&self.path, dest)?;
        let _ = fs::set_permissions(dest, Permissions::from_mode(0o600));
        self.persisted = true;
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn compile_re(pat: &str) -> Regex {
    #[allow(clippy::expect_used)]
    Regex::new(pat).expect("static invoice regex must compile")
}

fn inv_re() -> &'static InvoiceRegexes {
    INV_RE.get_or_init(|| InvoiceRegexes {
        inv_num_labeled: compile_re(r"(?:发票号码|Invoice\s*(?:No\.?|Number))[:：\s#]*(\d{20}|\d{8})"),
        inv_num_20: compile_re(r"\b(\d{20})\b"),
        inv_code_labeled: compile_re(r"(?:发票代码|Invoice\s*Code)[:：\s#]*(\d{10,12})"),
        date_zh: compile_re(r"(\d{4})\s*年\s*(\d{1,2})\s*月\s*(\d{1,2})\s*日"),
        date_iso: compile_re(r"\b(\d{4}[-/]\d{2}[-/]\d{2})\b"),
        buyer_name: compile_re(
            r"(?:购买方(?:[:：\s]*名\s*称)?|购\s*方(?:[:：\s]*名\s*称)?|Buyer(?:\s*Name)?)[:：\s]+([^\n\r]+)",
        ),
        buyer_name_fallback: compile_re(r"(?:^|[\n\r])\s*名\s*称[:：\s]+([^\n\r]+)"),
        buyer_inline_stop: compile_re(
            r"(?i)(?:销售方(?:名称)?|销\s*方|名\s*称[:：\s]|纳税人识别号|统一社会信用代码|税号|价税合计|开户行|地址[:：\s]|\b(?:Seller|Tax\s*ID|USCC|Total|Amount)\b)",
        ),
        seller_name: compile_re(
            r"(?:销售方(?:[:：\s]*名\s*称)?|销\s*方(?:[:：\s]*名\s*称)?|Seller(?:\s*Name)?)[:：\s]+([^\n\r]+)",
        ),
        seller_inline_stop: compile_re(
            r"(?i)(?:购买方(?:名称)?|购\s*方|纳税人识别号|统一社会信用代码|税号|价税合计|开户行|地址[:：\s]|\b(?:Buyer|Tax\s*ID|USCC|Total|Amount)\b)",
        ),
        seller_marker: compile_re(r"(?i)(?:销售方|销\s*方|\bSeller\b)"),
        tax_id_labeled: compile_re(
            r"(?:纳税人识别号|统一社会信用代码|税号|Tax\s*ID|USCC)[:：\s]*([0-9A-Za-z]{15,20})",
        ),
        tax_id_standalone: compile_re(r"\b([0-9A-Za-z]{18})\b"),
        amount_labeled: compile_re(
            r"(?:价税合计(?:\s*[（(]\s*小写\s*[）)])?|小写|合计金额|实付金额|Total\s*(?:Amount|Due)?|Amount)[）):：\s]*[¥￥$€£]?\s*(-?\d+(?:,\d{3})*(?:\.\d{1,2})?)",
        ),
        amount_currency: compile_re(
            r"(USD|EUR|HKD|GBP|JPY|SGD|BRL|CNY|RMB|[¥￥$€£])\s*(-?\d+(?:,\d{3})*(?:\.\d{1,2})?)",
        ),
        item_labeled: compile_re(r"(?:项目名称|货物或应税劳务|服务名称|商品名称|Item)[:：\s]+([^\n\r]{2,80})"),
        privileged_buyer_marker: compile_re(r"(?i)\[buyer_confirmed\]"),
    })
}

pub fn resolve_path_template(raw: &str, assistant_home: &Path) -> PathBuf {
    workbench_core::config::resolve_path_template(raw, assistant_home)
}

fn resolve_executable_bin(raw: &str, assistant_home: &Path) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("~/")
        || trimmed == "~"
        || trimmed.contains("$HOME")
        || trimmed.contains("${HOME}")
        || trimmed.contains("$ASSISTANT_HOME")
        || trimmed.contains("${ASSISTANT_HOME}")
    {
        resolve_path_template(trimmed, assistant_home)
            .display()
            .to_string()
    } else {
        trimmed.to_owned()
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

fn sha256_file(path: &Path) -> Result<(String, usize), CoreError> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16384];
    let mut total = 0usize;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n;
    }
    Ok((to_hex(&hasher.finalize()), total))
}

pub fn normalize_uscc(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            'O' | 'o' => '0',
            'I' | 'i' | 'l' => '1',
            'Z' | 'z' => '2',
            'S' | 's' => '5',
            other => other.to_ascii_uppercase(),
        })
        .collect()
}

pub fn validate_uscc(raw: &str) -> Option<String> {
    let norm = normalize_uscc(raw);
    let bytes = norm.as_bytes();
    if bytes.len() != 18 {
        return None;
    }
    // Positions 2..8 (6 digits) must be ASCII digits for administrative region code.
    if !bytes[2..8].iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut sum: u32 = 0;
    for (idx, &b) in bytes[..17].iter().enumerate() {
        let pos = USCC_CHARSET.iter().position(|&c| c == b)?;
        sum += (pos as u32) * USCC_WEIGHTS[idx];
    }
    let check_idx = ((31 - (sum % 31)) % 31) as usize;
    if USCC_CHARSET[check_idx] == bytes[17] {
        Some(norm)
    } else {
        None
    }
}

pub fn buyer_matches_expected(buyer_name: &str, expected: &str) -> bool {
    let exp = expected.trim();
    if exp.is_empty() {
        return false;
    }
    let clean = |s: &str| -> String {
        s.trim()
            .replace('（', "(")
            .replace('）', ")")
            .split_whitespace()
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let b = clean(buyer_name);
    let e = clean(exp);
    !b.is_empty() && b == e
}

pub fn buyer_matches_expected_with_uscc(
    buyer_name: &str,
    buyer_tax_id: &str,
    expected_name: &str,
    expected_tax_id: &str,
) -> bool {
    let exp_name = expected_name.trim();
    let exp_tax = expected_tax_id.trim();
    if exp_name.is_empty() && exp_tax.is_empty() {
        return false;
    }
    if !exp_name.is_empty() && buyer_matches_expected(buyer_name, exp_name) {
        return true;
    }
    if !exp_tax.is_empty() {
        if let (Some(actual), Some(expected)) =
            (validate_uscc(buyer_tax_id), validate_uscc(exp_tax))
        {
            return actual == expected;
        }
    }
    false
}

pub fn is_english_or_foreign_screenshot(doc_kind: &str, currency: &str, text: &str) -> bool {
    if !matches!(doc_kind, "image_ocr" | "receipt_screenshot") {
        return false;
    }
    if !currency.eq_ignore_ascii_case("CNY") && !currency.eq_ignore_ascii_case("RMB") {
        return true;
    }
    let upper = text.to_ascii_uppercase();
    let foreign_markers = [
        "USD", "EUR", "HKD", "GBP", "JPY", "SGD", "BRL", "$", "€", "£",
    ];
    if foreign_markers.iter().any(|m| upper.contains(m)) {
        return true;
    }
    let en_receipt = ["INVOICE", "RECEIPT", "SUBTOTAL", "TOTAL", "AMOUNT DUE"];
    let zh_vat = ["发票号码", "价税合计", "购买方", "纳税人识别号"];
    let has_en = en_receipt.iter().any(|m| upper.contains(m));
    let has_zh_vat = zh_vat.iter().any(|m| text.contains(m));
    has_en && !has_zh_vat
}

pub fn target_folder_for(
    reimburse_mode: &str,
    has_invoice: bool,
    offset_subkind: Option<&str>,
) -> &'static str {
    match (reimburse_mode, has_invoice, offset_subkind) {
        ("real", true, _) => "待报销发票",
        ("real", false, _) => "待报销发票/无发票报销",
        ("offset", true, Some("toll" | "etc" | "高速费" | "高速费抵票")) => "高速费抵票",
        ("offset", true, _) => "加油餐饮等抵票",
        ("offset", false, _) => "无票截图-待抵票",
        ("ignore", _, _) => "非报销归档",
        _ => "非报销归档",
    }
}

pub fn ensure_invoice_folders(root_dir: &Path) -> Result<(), CoreError> {
    for sub in [
        "待分类",
        "待报销发票",
        "待报销发票/无发票报销",
        "加油餐饮等抵票",
        "高速费抵票",
        "无票截图-待抵票",
        "非报销归档",
    ] {
        fs::create_dir_all(root_dir.join(sub))?;
    }
    Ok(())
}

pub fn move_collision_safe(
    src: &Path,
    dest_dir: &Path,
    sha256: &str,
) -> Result<PathBuf, CoreError> {
    fs::create_dir_all(dest_dir)?;
    let orig_name = src
        .file_name()
        .ok_or_else(|| CoreError::InvalidInput("source path missing filename".into()))?;
    let mut candidate = dest_dir.join(orig_name);
    if candidate == src {
        return Ok(candidate);
    }
    if candidate.exists() {
        let sha8 = &sha256[..sha256.len().min(8)];
        let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("");
        let named = if ext.is_empty() {
            format!("{stem}_{sha8}")
        } else {
            format!("{stem}_{sha8}.{ext}")
        };
        candidate = dest_dir.join(named);
        let mut seq = 1usize;
        while candidate.exists() {
            let next = if ext.is_empty() {
                format!("{stem}_{sha8}_{seq}")
            } else {
                format!("{stem}_{sha8}_{seq}.{ext}")
            };
            candidate = dest_dir.join(next);
            seq += 1;
        }
    }

    if fs::rename(src, &candidate).is_err() {
        let tmp_name = format!(
            ".{}.tmp.{}",
            candidate
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("move"),
            std::process::id()
        );
        let tmp_path = dest_dir.join(tmp_name);
        fs::copy(src, &tmp_path)?;
        if let Ok(f) = File::open(&tmp_path) {
            let _ = f.sync_all();
        }
        fs::rename(&tmp_path, &candidate)?;
        fs::remove_file(src)?;
    }
    Ok(candidate)
}

fn validate_archive_rel_path(raw_name: &str) -> Result<PathBuf, CoreError> {
    if raw_name.is_empty()
        || raw_name.contains('\0')
        || raw_name.starts_with('/')
        || raw_name.starts_with('\\')
        || raw_name.contains('\\')
    {
        return Err(CoreError::InvalidInput(format!(
            "unsafe archive entry path rejected: {raw_name}"
        )));
    }
    let rel = Path::new(raw_name);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                if part == ".." {
                    return Err(CoreError::InvalidInput(format!(
                        "archive traversal rejected: {raw_name}"
                    )));
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CoreError::InvalidInput(format!(
                    "unsafe archive path component rejected: {raw_name}"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(CoreError::InvalidInput(format!(
            "empty archive path rejected: {raw_name}"
        )));
    }
    Ok(clean)
}

fn read_limited_bytes<R: Read>(
    reader: R,
    max_allowed: usize,
    label: &str,
) -> Result<Vec<u8>, CoreError> {
    let mut buf = Vec::new();
    let cap = max_allowed.saturating_add(1) as u64;
    let mut limited = reader.take(cap);
    limited.read_to_end(&mut buf)?;
    if buf.len() > max_allowed {
        return Err(CoreError::InvalidInput(format!(
            "archive uncompressed size exceeds limit ({max_allowed} bytes) at {label}"
        )));
    }
    Ok(buf)
}

#[allow(clippy::too_many_arguments)]
fn extract_archive_recursive<R: Read + std::io::Seek>(
    reader: R,
    dest_dir: &Path,
    outer_sha8: &str,
    rel_prefix: &str,
    depth: u32,
    max_depth: u32,
    max_entries: usize,
    max_bytes: usize,
    total_entries: &mut usize,
    total_leaf_bytes: &mut usize,
    out: &mut Vec<ExtractedArchiveFile>,
) -> Result<(), CoreError> {
    if depth > max_depth {
        return Err(CoreError::InvalidInput(format!(
            "archive nesting depth {depth} exceeds max_archive_depth {max_depth}"
        )));
    }

    let mut archive = ZipArchive::new(reader)
        .map_err(|e| CoreError::InvalidInput(format!("invalid zip archive: {e}")))?;

    for idx in 0..archive.len() {
        *total_entries += 1;
        if *total_entries > max_entries {
            return Err(CoreError::InvalidInput(format!(
                "archive entry count exceeds max_archive_entries ({max_entries})"
            )));
        }

        let entry = match archive.by_index(idx) {
            Ok(f) => f,
            Err(zip::result::ZipError::UnsupportedArchive(msg))
                if msg.to_ascii_lowercase().contains("password")
                    || msg.to_ascii_lowercase().contains("encrypt") =>
            {
                return Err(CoreError::InvalidInput(
                    "encrypted archive entries are rejected".into(),
                ));
            }
            Err(e) => {
                return Err(CoreError::InvalidInput(format!(
                    "failed reading archive entry #{idx}: {e}"
                )));
            }
        };

        if entry.encrypted() {
            return Err(CoreError::InvalidInput(
                "encrypted archive entry is rejected".into(),
            ));
        }

        if let Some(mode) = entry.unix_mode() {
            if (mode & 0o170000) == 0o120000 {
                return Err(CoreError::InvalidInput(format!(
                    "symlink entry rejected: {}",
                    entry.name()
                )));
            }
        }

        let raw_name = entry.name().to_owned();
        if entry.is_dir() {
            let trimmed = raw_name.trim_end_matches('/');
            if !trimmed.is_empty() {
                let _ = validate_archive_rel_path(trimmed)?;
            }
            continue;
        }

        if entry.enclosed_name().is_none() {
            return Err(CoreError::InvalidInput(format!(
                "unsafe archive entry path rejected: {raw_name}"
            )));
        }
        let clean_rel = validate_archive_rel_path(&raw_name)?;
        let ext = clean_rel
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        let archive_rel_path = if rel_prefix.is_empty() {
            clean_rel.to_string_lossy().into_owned()
        } else {
            format!("{rel_prefix}/{}", clean_rel.to_string_lossy())
        };

        if ext == "zip" {
            if depth >= max_depth {
                return Err(CoreError::InvalidInput(format!(
                    "nested zip depth {} exceeds max_archive_depth ({max_depth}): {archive_rel_path}",
                    depth + 1
                )));
            }
            let remaining = max_bytes.saturating_sub(*total_leaf_bytes);
            let nested_bytes = read_limited_bytes(entry, remaining, &archive_rel_path)?;
            // Account for both extracted leaf bytes and in-flight nested archive bytes.
            let nested_max_bytes = max_bytes.saturating_sub(nested_bytes.len());
            let nested_dir_name = clean_rel
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("nested");
            let mut next_dest = dest_dir.to_path_buf();
            if let Some(parent) = clean_rel.parent() {
                if !parent.as_os_str().is_empty() {
                    next_dest.push(parent);
                }
            }
            next_dest.push(nested_dir_name);
            let cursor = std::io::Cursor::new(nested_bytes);
            extract_archive_recursive(
                cursor,
                &next_dest,
                outer_sha8,
                &archive_rel_path,
                depth + 1,
                max_depth,
                max_entries,
                nested_max_bytes,
                total_entries,
                total_leaf_bytes,
                out,
            )?;
            continue;
        }

        if !ALLOWED_ARCHIVE_EXTS.contains(&ext.as_str()) {
            return Err(CoreError::InvalidInput(format!(
                "disallowed archive file extension '.{ext}': {archive_rel_path}"
            )));
        }

        let remaining = max_bytes.saturating_sub(*total_leaf_bytes);
        let bytes = read_limited_bytes(entry, remaining, &archive_rel_path)?;
        *total_leaf_bytes += bytes.len();

        let target_path = dest_dir.join(&clean_rel);
        if !dest_dir.exists() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dest_dir)?;
        }
        let _ = fs::set_permissions(dest_dir, Permissions::from_mode(0o700));
        if let Some(parent) = target_path.parent() {
            if !parent.exists() {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            let _ = fs::set_permissions(parent, Permissions::from_mode(0o700));
        }
        #[cfg(target_os = "macos")]
        const NOFOLLOW_FLAG: i32 = 0x0100;
        #[cfg(not(target_os = "macos"))]
        const NOFOLLOW_FLAG: i32 = 0x0002_0000;
        let (final_path, mut out_file) = create_unique_archive_file(&target_path, NOFOLLOW_FLAG)?;
        out_file.write_all(&bytes)?;
        out_file.sync_all()?;

        let sha = sha256_hex(&bytes);
        let file_lower = clean_rel
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase())
            .unwrap_or_default();
        let prefix_lower = rel_prefix.to_ascii_lowercase();
        let is_etc_trans = (file_lower == "trans.pdf" || file_lower.starts_with("trans_"))
            && (prefix_lower.contains("detail") || depth >= 2);

        let group_seg = match archive_rel_path.split_once('/') {
            Some((first, _))
                if !first.is_empty() && !first.to_ascii_lowercase().ends_with(".zip") =>
            {
                first
            }
            _ => "root",
        };
        let etc_group_id = format!("{outer_sha8}:{group_seg}");

        out.push(ExtractedArchiveFile {
            path: final_path,
            archive_rel_path,
            depth,
            sha256: sha,
            size_bytes: bytes.len(),
            is_etc_trans,
            etc_group_id,
        });
    }
    Ok(())
}

pub fn extract_archive_safe(
    zip_path: &Path,
    dest_dir: &Path,
    max_depth: u32,
    max_entries: usize,
    max_bytes: usize,
) -> Result<Vec<ExtractedArchiveFile>, CoreError> {
    let effective_depth = if max_depth == 0 {
        DEFAULT_MAX_ARCHIVE_DEPTH
    } else {
        max_depth
    };
    let effective_entries = if max_entries == 0 {
        DEFAULT_MAX_ARCHIVE_ENTRIES
    } else {
        max_entries
    };
    let effective_bytes = if max_bytes == 0 {
        DEFAULT_MAX_EXTRACT_BYTES
    } else {
        max_bytes
    };

    let (outer_sha, _) = sha256_file(zip_path)?;
    let outer_sha8 = &outer_sha[..outer_sha.len().min(8)];
    fs::create_dir_all(dest_dir)?;

    let file = File::open(zip_path)?;
    let mut total_entries = 0usize;
    let mut total_leaf_bytes = 0usize;
    let mut extracted = Vec::new();
    let res = extract_archive_recursive(
        file,
        dest_dir,
        outer_sha8,
        "",
        1,
        effective_depth,
        effective_entries,
        effective_bytes,
        &mut total_entries,
        &mut total_leaf_bytes,
        &mut extracted,
    );
    if res.is_err() {
        for item in &extracted {
            let _ = fs::remove_file(&item.path);
        }
    }
    res?;
    Ok(extracted)
}

pub fn parse_amount_to_cents(raw: &str) -> Option<i64> {
    let cleaned: String = raw.trim().replace([',', '¥', '￥', '$', '€', '£', ' '], "");
    if cleaned.is_empty() {
        return None;
    }
    let (neg, unsigned) = if let Some(rest) = cleaned.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = cleaned.strip_prefix('+') {
        (false, rest)
    } else {
        (false, cleaned.as_str())
    };
    if unsigned.is_empty() {
        return None;
    }
    let mut parts = unsigned.split('.');
    let whole_str = parts.next()?;
    let frac_str = parts.next();
    if parts.next().is_some() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: i64 = whole_str.parse().ok()?;
    let frac_cents: i64 = match frac_str {
        None | Some("") => 0,
        Some(f) if f.len() == 1 && f.bytes().all(|b| b.is_ascii_digit()) => {
            f.parse::<i64>().ok()? * 10
        }
        Some(f) if f.len() >= 2 && f[..2].bytes().all(|b| b.is_ascii_digit()) => {
            f[..2].parse::<i64>().ok()?
        }
        _ => return None,
    };
    let abs_cents = whole.checked_mul(100)?.checked_add(frac_cents)?;
    Some(if neg { -abs_cents } else { abs_cents })
}

pub fn parse_xml_invoice(xml_content: &str) -> Result<ParsedInvoiceCandidate, CoreError> {
    let mut reader = XmlReader::from_str(xml_content.trim_start_matches('\u{feff}'));
    reader.config_mut().trim_text(true);

    let mut stack: Vec<String> = Vec::new();
    let mut saw_element = false;
    let mut has_tax_inclusive = false;
    let mut candidate = ParsedInvoiceCandidate {
        item_index: 0,
        doc_kind: "xml".into(),
        invoice_code: String::new(),
        invoice_number: String::new(),
        invoice_date: String::new(),
        buyer_name: String::new(),
        buyer_tax_id: String::new(),
        seller_name: String::new(),
        seller_tax_id: String::new(),
        item_content: String::new(),
        amount_cents: None,
        currency: "CNY".into(),
        has_invoice: true,
        needs_manual_amount: false,
        buyer_mismatch: false,
        uncertain_split: false,
        remarks: String::new(),
    };

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(e)) => {
                saw_element = true;
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                stack.push(name);
            }
            Ok(XmlEvent::Empty(_)) => {
                saw_element = true;
            }
            Ok(XmlEvent::End(_)) => {
                stack.pop();
            }
            Ok(XmlEvent::Text(e)) => {
                let text = e
                    .unescape()
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_default();
                if text.is_empty() {
                    continue;
                }
                let tag = stack.last().map(String::as_str).unwrap_or("");
                let tag_lower = tag.to_ascii_lowercase();
                let parent_lower = if stack.len() >= 2 {
                    stack[stack.len() - 2].to_ascii_lowercase()
                } else {
                    String::new()
                };

                match tag_lower.as_str() {
                    "invoicecode" | "fpdm" => {
                        if candidate.invoice_code.is_empty() {
                            candidate.invoice_code = text;
                        }
                    }
                    "invoicenumber" | "einvoicenumber" | "eiid" | "fphm" => {
                        if candidate.invoice_number.is_empty() {
                            candidate.invoice_number = text;
                        }
                    }
                    "issuetime" | "issuedate" | "kprq" => {
                        if candidate.invoice_date.is_empty() {
                            candidate.invoice_date = normalize_invoice_date(&text);
                        }
                    }
                    "buyername" | "gmfmc" => {
                        if candidate.buyer_name.is_empty() {
                            candidate.buyer_name = text;
                        }
                    }
                    "buyeridnum" | "buyertaxid" | "gmfnsrsbh" => {
                        if candidate.buyer_tax_id.is_empty() {
                            candidate.buyer_tax_id =
                                validate_uscc(&text).unwrap_or_else(|| normalize_uscc(&text));
                        }
                    }
                    "sellername" | "xsfmc" => {
                        if candidate.seller_name.is_empty() {
                            candidate.seller_name = text;
                        }
                    }
                    "selleridnum" | "sellertaxid" | "xsfnsrsbh" => {
                        if candidate.seller_tax_id.is_empty() {
                            candidate.seller_tax_id =
                                validate_uscc(&text).unwrap_or_else(|| normalize_uscc(&text));
                        }
                    }
                    "name" => {
                        if parent_lower.contains("buyer") && candidate.buyer_name.is_empty() {
                            candidate.buyer_name = text;
                        } else if parent_lower.contains("seller")
                            && candidate.seller_name.is_empty()
                        {
                            candidate.seller_name = text;
                        }
                    }
                    "idnum" | "taxid" => {
                        let norm = validate_uscc(&text).unwrap_or_else(|| normalize_uscc(&text));
                        if parent_lower.contains("buyer") && candidate.buyer_tax_id.is_empty() {
                            candidate.buyer_tax_id = norm;
                        } else if parent_lower.contains("seller")
                            && candidate.seller_tax_id.is_empty()
                        {
                            candidate.seller_tax_id = norm;
                        }
                    }
                    "totaltax-includedamount"
                    | "taxinclusivetotalamount"
                    | "taxincludedtotalamount"
                    | "totalamountwithtax"
                    | "totalamtn"
                    | "jshj" => {
                        if let Some(cents) = parse_amount_to_cents(&text) {
                            candidate.amount_cents = Some(cents);
                            has_tax_inclusive = true;
                        }
                    }
                    "totalamount" => {
                        if !has_tax_inclusive {
                            if let Some(cents) = parse_amount_to_cents(&text) {
                                candidate.amount_cents = Some(cents);
                            }
                        }
                    }
                    "amount" => {
                        if !has_tax_inclusive && candidate.amount_cents.is_none() {
                            if let Some(cents) = parse_amount_to_cents(&text) {
                                candidate.amount_cents = Some(cents);
                            }
                        }
                    }
                    "currency" | "currencycode" | "bz" => {
                        candidate.currency = text.to_ascii_uppercase();
                    }
                    "itemname" | "goodsname" | "xmmc" | "hwmc"
                        if candidate.item_content.is_empty() =>
                    {
                        candidate.item_content = text;
                    }
                    _ => {}
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => {
                return Err(CoreError::InvalidInput(format!("invalid invoice XML: {e}")));
            }
            _ => {}
        }
        buf.clear();
    }

    if !saw_element || !stack.is_empty() {
        return Err(CoreError::InvalidInput(
            "invalid or truncated invoice XML".into(),
        ));
    }

    if candidate.amount_cents.is_none() {
        candidate.needs_manual_amount = true;
    }
    Ok(candidate)
}

fn normalize_invoice_date(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let re = inv_re();
    if let Some(caps) = re.date_zh.captures(trimmed) {
        let y = caps.get(1).map(|m| m.as_str()).unwrap_or("1970");
        let m: u32 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        let d: u32 = caps
            .get(3)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        return format!("{y}-{m:02}-{d:02}");
    }
    if let Some(caps) = re.date_iso.captures(trimmed) {
        return caps
            .get(1)
            .map(|m| m.as_str().replace('/', "-"))
            .unwrap_or_default();
    }
    trimmed
        .chars()
        .take(10)
        .collect::<String>()
        .replace('/', "-")
}

fn clean_inline_party_name(raw: &str, stop_re: &Regex) -> String {
    let truncated = match stop_re.find(raw) {
        Some(m) => &raw[..m.start()],
        None => raw,
    };
    let trimmed = truncated
        .trim()
        .trim_end_matches([':', '：', ';', '；', ',', '，'])
        .trim();
    if trimmed.chars().count() > 64 {
        trimmed
            .chars()
            .take(64)
            .collect::<String>()
            .trim()
            .to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn detect_currency(text: &str) -> String {
    let upper = text.to_ascii_uppercase();
    for code in ["USD", "EUR", "HKD", "GBP", "JPY", "SGD", "BRL"] {
        if upper.contains(code) {
            return code.to_owned();
        }
    }
    if text.contains('€') {
        return "EUR".into();
    }
    if text.contains('£') {
        return "GBP".into();
    }
    if text.contains('$') {
        return "USD".into();
    }
    "CNY".into()
}

fn parse_single_segment(text: &str, doc_kind: &str, item_index: i64) -> ParsedInvoiceCandidate {
    let re = inv_re();
    let mut invoice_number = re
        .inv_num_labeled
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();
    if invoice_number.is_empty() {
        if let Some(m) = re.inv_num_20.captures(text).and_then(|c| c.get(1)) {
            invoice_number = m.as_str().to_owned();
        }
    }

    let invoice_code = re
        .inv_code_labeled
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();

    let invoice_date = if let Some(caps) = re.date_zh.captures(text) {
        let y = caps.get(1).map(|m| m.as_str()).unwrap_or("1970");
        let m: u32 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        let d: u32 = caps
            .get(3)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        format!("{y}-{m:02}-{d:02}")
    } else if let Some(caps) = re.date_iso.captures(text) {
        caps.get(1)
            .map(|m| m.as_str().replace('/', "-"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let buyer_raw = re
        .buyer_name
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .or_else(|| {
            re.buyer_name_fallback
                .captures(text)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
        })
        .unwrap_or("");
    let buyer_name = clean_inline_party_name(buyer_raw, &re.buyer_inline_stop);

    let seller_raw = re
        .seller_name
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or("");
    let mut seller_name = clean_inline_party_name(seller_raw, &re.seller_inline_stop);
    if seller_name.is_empty() {
        if let Some(second_raw) = re
            .buyer_name_fallback
            .captures_iter(text)
            .nth(1)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
        {
            let second_clean = clean_inline_party_name(second_raw, &re.seller_inline_stop);
            if !second_clean.is_empty() && second_clean != buyer_name {
                seller_name = second_clean;
            }
        }
    }

    let mut valid_usccs: Vec<(usize, String)> = Vec::new();
    for caps in re.tax_id_labeled.captures_iter(text) {
        if let Some(m) = caps.get(1) {
            if let Some(valid) = validate_uscc(m.as_str()) {
                if !valid_usccs.iter().any(|(_, existing)| existing == &valid) {
                    valid_usccs.push((m.start(), valid));
                }
            }
        }
    }
    if valid_usccs.len() < 2 {
        for caps in re.tax_id_standalone.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                if let Some(valid) = validate_uscc(m.as_str()) {
                    if !valid_usccs.iter().any(|(_, existing)| existing == &valid) {
                        valid_usccs.push((m.start(), valid));
                    }
                }
            }
        }
    }
    valid_usccs.sort_by_key(|(pos, _)| *pos);

    let seller_marker_pos = re.seller_marker.find(text).map(|m| m.start());
    let (buyer_tax_id, seller_tax_id) = match valid_usccs.len() {
        0 => (String::new(), String::new()),
        1 => {
            let (pos, uscc) = &valid_usccs[0];
            if seller_marker_pos.is_some_and(|spos| *pos > spos) {
                (String::new(), uscc.clone())
            } else {
                (uscc.clone(), String::new())
            }
        }
        _ => (valid_usccs[0].1.clone(), valid_usccs[1].1.clone()),
    };

    let mut amount_cents = None;
    for caps in re.amount_labeled.captures_iter(text) {
        if let Some(raw_amt) = caps.get(1).map(|m| m.as_str()) {
            if let Some(c) = parse_amount_to_cents(raw_amt) {
                amount_cents = Some(c);
            }
        }
    }
    if amount_cents.is_none() {
        for caps in re.amount_currency.captures_iter(text) {
            if let Some(raw_amt) = caps.get(2).map(|m| m.as_str()) {
                if let Some(c) = parse_amount_to_cents(raw_amt) {
                    amount_cents = Some(c);
                }
            }
        }
    }

    let item_content = re
        .item_labeled
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_owned())
        .unwrap_or_default();

    let currency = detect_currency(text);
    let has_invoice = !invoice_number.is_empty()
        || text.contains("发票")
        || text.to_ascii_uppercase().contains("VAT INVOICE");
    let effective_kind = if !has_invoice && doc_kind == "image_ocr" {
        "receipt_screenshot".to_owned()
    } else {
        doc_kind.to_owned()
    };

    let foreign_gate = is_english_or_foreign_screenshot(&effective_kind, &currency, text);
    let needs_manual_amount = amount_cents.is_none() || foreign_gate;

    ParsedInvoiceCandidate {
        item_index,
        doc_kind: effective_kind,
        invoice_code,
        invoice_number,
        invoice_date,
        buyer_name,
        buyer_tax_id,
        seller_name,
        seller_tax_id,
        item_content,
        amount_cents,
        currency,
        has_invoice,
        needs_manual_amount,
        buyer_mismatch: false,
        uncertain_split: false,
        remarks: String::new(),
    }
}

pub fn parse_text_into_invoices(text: &str, doc_kind: &str) -> Vec<ParsedInvoiceCandidate> {
    let re = inv_re();
    let mut anchors: Vec<(usize, String)> = Vec::new();
    let mut seen_nums = HashSet::new();

    for caps in re.inv_num_labeled.captures_iter(text) {
        if let Some(m) = caps.get(1) {
            let num = m.as_str().to_owned();
            if seen_nums.insert(num.clone()) {
                let start = caps.get(0).map(|g| g.start()).unwrap_or(m.start());
                anchors.push((start, num));
            }
        }
    }
    for caps in re.inv_num_20.captures_iter(text) {
        if let Some(m) = caps.get(1) {
            let num = m.as_str().to_owned();
            if seen_nums.insert(num.clone()) {
                anchors.push((m.start(), num));
            }
        }
    }
    anchors.sort_by_key(|a| a.0);

    if anchors.len() >= 2 {
        let mut results = Vec::with_capacity(anchors.len());
        for (idx, (start, _)) in anchors.iter().enumerate() {
            let seg_start = if idx == 0 {
                0
            } else {
                // Include a small header window before the invoice number if present.
                let prev_end = anchors[idx - 1].0;
                let back = start.saturating_sub(64).max(prev_end + 1);
                let mut b = back;
                while b > 0 && !text.is_char_boundary(b) {
                    b -= 1;
                }
                b
            };
            let seg_end = if idx + 1 < anchors.len() {
                anchors[idx + 1].0
            } else {
                text.len()
            };
            let slice = &text[seg_start..seg_end];
            let mut item = parse_single_segment(slice, doc_kind, idx as i64);
            if item.amount_cents.is_none() {
                item.uncertain_split = true;
                item.needs_manual_amount = true;
            }
            results.push(item);
        }
        return results;
    }

    vec![parse_single_segment(text, doc_kind, 0)]
}

pub fn extract_pdf_text_tier1(pdf_bytes: &[u8]) -> Option<String> {
    let bytes_owned = pdf_bytes.to_vec();
    let res = std::panic::catch_unwind(move || pdf_extract::extract_text_from_mem(&bytes_owned));
    match res {
        Ok(Ok(text)) => {
            let non_ws = text.chars().filter(|c| !c.is_whitespace()).count();
            if non_ws >= 20 {
                Some(text)
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct VisionOcrPage {
    #[allow(dead_code)]
    page: u32,
    text: String,
    #[serde(default)]
    #[allow(dead_code)]
    confidence: f64,
}

#[derive(Debug, Deserialize)]
struct VisionOcrFileResult {
    file: String,
    #[serde(default = "default_ocr_ok")]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    pages: Vec<VisionOcrPage>,
}

fn default_ocr_ok() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct VisionOcrResponse {
    ok: bool,
    #[serde(default)]
    results: Vec<VisionOcrFileResult>,
}

async fn invoke_vision_ocr_single_call(
    helper_bin: &str,
    files: &[PathBuf],
) -> Result<Vec<VisionOcrFileResult>, CoreError> {
    let mut args_owned: Vec<String> = vec!["vision-ocr".into(), "--dpi".into(), "200".into()];
    for f in files {
        args_owned.push("--file".into());
        args_owned.push(f.display().to_string());
    }
    let args_ref: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let timeout_sec = 60u64.max((files.len() as u64).saturating_mul(15));
    let out = run_command(ProcRequest {
        program: helper_bin,
        args: &args_ref,
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(timeout_sec),
        max_output_bytes: 4 * 1024 * 1024,
    })
    .await?;

    let resp_opt: Option<VisionOcrResponse> = serde_json::from_slice(&out.stdout).ok();
    if out.timed_out {
        return Err(CoreError::Proc("vision-ocr timed out".into()));
    }
    if let Some(resp) = resp_opt {
        if !resp.results.is_empty() {
            return Ok(resp.results);
        }
        if !resp.ok || out.exit_code != 0 {
            return Err(CoreError::Proc(format!(
                "vision-ocr batch failed (exit={})",
                out.exit_code
            )));
        }
        return Ok(Vec::new());
    }
    if out.exit_code != 0 {
        return Err(CoreError::Proc(format!(
            "vision-ocr failed (exit={})",
            out.exit_code
        )));
    }
    Err(CoreError::Proc("invalid vision-ocr JSON".into()))
}

async fn run_vision_ocr_batch(
    config: &Config,
    files: &[PathBuf],
) -> Result<BTreeMap<String, String>, CoreError> {
    if files.is_empty() {
        return Ok(BTreeMap::new());
    }
    let env_bin = std::env::var("WORKBENCH_HELPER_BIN").ok();
    let helper_bin = env_bin
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(config.channels.integrations.swift_helper_bin.as_str());

    let mut map = BTreeMap::new();
    match invoke_vision_ocr_single_call(helper_bin, files).await {
        Ok(results) => {
            for item in results {
                let err_empty = item.error.as_deref().unwrap_or("").trim().is_empty();
                if item.ok && err_empty && !item.pages.is_empty() {
                    let joined = item
                        .pages
                        .into_iter()
                        .map(|p| p.text)
                        .collect::<Vec<_>>()
                        .join("\n");
                    map.insert(item.file, joined);
                }
            }
            if map.len() < files.len() && files.len() > 1 {
                for f in files {
                    let key = f.display().to_string();
                    if map.contains_key(&key) {
                        continue;
                    }
                    if let Ok(single_res) =
                        invoke_vision_ocr_single_call(helper_bin, std::slice::from_ref(f)).await
                    {
                        for item in single_res {
                            let err_empty = item.error.as_deref().unwrap_or("").trim().is_empty();
                            if item.ok && err_empty && !item.pages.is_empty() {
                                let joined = item
                                    .pages
                                    .into_iter()
                                    .map(|p| p.text)
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                map.insert(item.file, joined);
                            }
                        }
                    }
                }
            }
        }
        Err(_) if files.len() > 1 => {
            // Isolate partial failure: retry per file so one corrupt file never drops valid invoices.
            for f in files {
                if let Ok(single_res) =
                    invoke_vision_ocr_single_call(helper_bin, std::slice::from_ref(f)).await
                {
                    for item in single_res {
                        let err_empty = item.error.as_deref().unwrap_or("").trim().is_empty();
                        if item.ok && err_empty && !item.pages.is_empty() {
                            let joined = item
                                .pages
                                .into_iter()
                                .map(|p| p.text)
                                .collect::<Vec<_>>()
                                .join("\n");
                            map.insert(item.file, joined);
                        }
                    }
                }
            }
        }
        Err(e) => return Err(e),
    }
    Ok(map)
}

pub fn apply_buyer_title_gate(candidate: &mut ParsedInvoiceCandidate, expected_buyer: &str) {
    apply_buyer_title_gate_with_uscc(candidate, expected_buyer, "");
}

pub fn apply_buyer_title_gate_with_uscc(
    candidate: &mut ParsedInvoiceCandidate,
    expected_buyer: &str,
    expected_tax_id: &str,
) {
    if candidate.doc_kind == "etc_trans" {
        return;
    }
    if candidate.has_invoice
        && !buyer_matches_expected_with_uscc(
            &candidate.buyer_name,
            &candidate.buyer_tax_id,
            expected_buyer,
            expected_tax_id,
        )
    {
        candidate.buyer_mismatch = true;
        candidate.needs_manual_amount = true;
        if !candidate.remarks.contains("购买方抬头不匹配或缺失") {
            if !candidate.remarks.is_empty() {
                candidate.remarks.push_str("; ");
            }
            candidate
                .remarks
                .push_str("购买方抬头不匹配或缺失，需卡片确认");
        }
    }
}

fn effective_dry_run(ctx: &TaskContext) -> bool {
    ctx.dry_run
        || ctx.config.global.dry_run
        || ctx
            .config
            .tasks
            .get(TaskId::PipelineInvoice.as_str())
            .is_some_and(|t| t.dry_run)
}

fn strip_privileged_remark_markers(raw: &str) -> String {
    let re = &inv_re().privileged_buyer_marker;
    let mut cleaned = raw.to_owned();
    loop {
        let next = re.replace_all(&cleaned, "").into_owned();
        if next == cleaned {
            break;
        }
        cleaned = next;
    }
    cleaned.trim().to_owned()
}

pub fn insert_invoice_job_if_new(
    store: &mut Store,
    source_sha256: &str,
    file_path: &Path,
    source_msg_id: &str,
    etc_group_id: &str,
    cand: &ParsedInvoiceCandidate,
) -> Result<Option<i64>, CoreError> {
    let now = Utc::now().to_rfc3339();
    let red_remarks = strip_privileged_remark_markers(&redact(&cand.remarks).text);
    let red_item = redact(&cand.item_content).text;

    let tx = store.immediate_transaction()?;
    let existing_by_sha: Option<i64> = tx
        .query_row(
            "SELECT id FROM invoice_jobs WHERE source_sha256 = ?1 AND item_index = ?2",
            params![source_sha256, cand.item_index],
            |r| r.get(0),
        )
        .optional()?;
    if existing_by_sha.is_some() {
        return Ok(None);
    }

    if !cand.invoice_number.is_empty() && cand.doc_kind != "etc_trans" {
        let dup_inv: Option<i64> = tx
            .query_row(
                "SELECT id FROM invoice_jobs
                 WHERE invoice_code = ?1 AND invoice_number = ?2 AND doc_kind != 'etc_trans'",
                params![cand.invoice_code, cand.invoice_number],
                |r| r.get(0),
            )
            .optional()?;
        if dup_inv.is_some() {
            return Ok(None);
        }
    }

    tx.execute(
        "INSERT INTO invoice_jobs (
            source_sha256, item_index, invoice_code, invoice_number, invoice_date,
            source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
            expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
            seller_name, seller_tax_id, item_content, amount_cents, currency,
            has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
            excel_writeback_status, status, approval_instance_code, card_message_id,
            error_msg, created_at, updated_at
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, NULL, '',
            '', '', '', ?9, ?10,
            ?11, ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, '', ?19,
            'pending', 'classified_pending', '', '',
            '', ?20, ?20
        )",
        params![
            source_sha256,
            cand.item_index,
            cand.invoice_code,
            cand.invoice_number,
            cand.invoice_date,
            source_msg_id,
            file_path.display().to_string(),
            cand.doc_kind,
            cand.buyer_name,
            cand.buyer_tax_id,
            cand.seller_name,
            cand.seller_tax_id,
            red_item,
            cand.amount_cents,
            cand.currency,
            i32::from(cand.has_invoice),
            i32::from(cand.needs_manual_amount),
            red_remarks,
            etc_group_id,
            now,
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(Some(id))
}

pub fn get_invoice_job(store: &Store, job_id: i64) -> Result<Option<InvoiceJobRow>, CoreError> {
    let row = store
        .connection()
        .query_row(
            "SELECT id, source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                    source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                    expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                    seller_name, seller_tax_id, item_content, amount_cents, currency,
                    has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                    excel_writeback_status, status, approval_instance_code, card_message_id
             FROM invoice_jobs WHERE id = ?1",
            params![job_id],
            map_invoice_row,
        )
        .optional()?;
    Ok(row)
}

fn map_invoice_row(
    r: &workbench_core::rusqlite::Row<'_>,
) -> workbench_core::rusqlite::Result<InvoiceJobRow> {
    Ok(InvoiceJobRow {
        id: r.get(0)?,
        source_sha256: r.get(1)?,
        item_index: r.get(2)?,
        invoice_code: r.get(3)?,
        invoice_number: r.get(4)?,
        invoice_date: r.get(5)?,
        source_msg_id: r.get(6)?,
        file_path: r.get(7)?,
        doc_kind: r.get(8)?,
        reimburse_mode: r.get(9)?,
        expense_type: r.get(10)?,
        expense_content: r.get(11)?,
        payment_method: r.get(12)?,
        target_folder: r.get(13)?,
        buyer_name: r.get(14)?,
        buyer_tax_id: r.get(15)?,
        seller_name: r.get(16)?,
        seller_tax_id: r.get(17)?,
        item_content: r.get(18)?,
        amount_cents: r.get(19)?,
        currency: r.get(20)?,
        has_invoice: r.get::<_, i32>(21)? != 0,
        needs_manual_amount: r.get::<_, i32>(22)? != 0,
        remarks: r.get(23)?,
        batch_id: r.get(24)?,
        etc_group_id: r.get(25)?,
        excel_writeback_status: r.get(26)?,
        status: r.get(27)?,
        approval_instance_code: r.get(28)?,
        card_message_id: r.get(29)?,
    })
}

fn resolve_excel_append_script(assistant_home: &Path) -> Result<PathBuf, CoreError> {
    if let Ok(p) = std::env::var("WORKBENCH_EXCEL_APPEND_PY") {
        let path = PathBuf::from(p.trim());
        if path.exists() {
            return Ok(path);
        }
    }
    let home_script = assistant_home.join("scripts/excel_append.py");
    if home_script.exists() {
        return Ok(home_script);
    }
    let manifest_script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/excel_append.py");
    if manifest_script.exists() {
        return Ok(manifest_script);
    }
    let cwd_script = PathBuf::from("scripts/excel_append.py");
    if cwd_script.exists() {
        return Ok(cwd_script);
    }
    Err(CoreError::NotFound(
        "scripts/excel_append.py not found".into(),
    ))
}

async fn check_xlsx_locked(xlsx_path: &Path) -> Result<bool, CoreError> {
    if let (Some(parent), Some(fname)) = (
        xlsx_path.parent(),
        xlsx_path.file_name().and_then(|n| n.to_str()),
    ) {
        if parent.join(format!("~${fname}")).exists() || parent.join(format!(".~{fname}")).exists()
        {
            return Ok(true);
        }
    }
    if xlsx_path.exists() {
        let path_str = xlsx_path.display().to_string();
        if let Ok(out) = run_command(ProcRequest {
            program: "/usr/sbin/lsof",
            args: &[&path_str],
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(5),
            max_output_bytes: 256 * 1024,
        })
        .await
        {
            if out.exit_code == 0 && !out.stdout.is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub async fn sync_excel_with_lock(
    ctx: &TaskContext,
    store: &mut Store,
    mode: &str,
    job_ids: &[i64],
    payload_json: &serde_json::Value,
) -> Result<ExcelSyncResult, CoreError> {
    if !matches!(mode, "append" | "backfill") {
        return Err(CoreError::InvalidInput(format!(
            "unsupported excel sync mode '{mode}'"
        )));
    }
    let icfg = &ctx.config.channels.invoice;
    let raw_root = resolve_path_template(&icfg.root_dir, &ctx.assistant_home);
    let root_dir = validate_invoice_root_dir(&raw_root)?;
    let raw_ledger = if icfg.ledger_filename.trim().is_empty() {
        "reimbursement_ledger.xlsx"
    } else {
        icfg.ledger_filename.trim()
    };
    let ledger_name = validate_ledger_filename(raw_ledger)?;

    let effective_dry = effective_dry_run(ctx);
    if effective_dry {
        return Ok(ExcelSyncResult {
            ok: true,
            written_rows: 0,
            deferred_locked: false,
        });
    }
    let xlsx_path = root_dir.join(&ledger_name);

    let _excel_guard = FlockGuard::acquire(&ctx.assistant_home.join("locks/excel.lock"), false)?;

    if check_xlsx_locked(&xlsx_path).await? {
        let now = Utc::now().to_rfc3339();
        {
            let tx = store.immediate_transaction()?;
            for id in job_ids {
                tx.execute(
                    "UPDATE invoice_jobs SET excel_writeback_status = 'deferred_locked', updated_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            }
            tx.commit()?;
        }
        let _ = ctx
            .notifier
            .dispatch_at(
                store,
                &ctx.config,
                &ctx.assistant_home,
                NotifyRequest {
                    dedup_key: format!("excel-locked-{}", ctx.now.format("%Y%m%d%H")),
                    channel: "invoice".into(),
                    priority: "P1".into(),
                    title: "发票台账被占用，已延迟写回".into(),
                    body_summary: format!(
                        "检测到 {} 正被 Excel/WPS 占用，{} 条记录已标记 deferred_locked，请关闭表格后重试。",
                        ledger_name,
                        job_ids.len()
                    ),
                    is_hard_p0: false,
                    dry_run: effective_dry,
                },
                ctx.now,
            )
            .await?;

        return Ok(ExcelSyncResult {
            ok: true,
            written_rows: 0,
            deferred_locked: true,
        });
    }

    if xlsx_path.exists() {
        let backups_dir = ctx.assistant_home.join("backups");
        if !backups_dir.exists() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&backups_dir)?;
        }
        let _ = fs::set_permissions(&backups_dir, Permissions::from_mode(0o700));
        let stem = xlsx_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("ledger");
        let backup_name = format!("{}_{}.xlsx", stem, ctx.now.format("%Y-%m-%d"));
        let backup_path = backups_dir.join(backup_name);
        if !backup_path.exists() {
            #[cfg(target_os = "macos")]
            const NOFOLLOW_FLAG: i32 = 0x0100;
            #[cfg(not(target_os = "macos"))]
            const NOFOLLOW_FLAG: i32 = 0x0002_0000;
            let bytes = fs::read(&xlsx_path)?;
            let mut bf = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(NOFOLLOW_FLAG)
                .open(&backup_path)?;
            bf.write_all(&bytes)?;
            bf.sync_all()?;
        }
    }

    let script_path = resolve_excel_append_script(&ctx.assistant_home)?;
    let run_dir = ctx.assistant_home.join("run");
    fs::create_dir_all(&run_dir)?;
    let _ = fs::set_permissions(&run_dir, Permissions::from_mode(0o700));
    let tmp_seq = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let tmp_name = format!("excel_payload_{}_{}.json", std::process::id(), tmp_seq);
    let payload_bytes = serde_json::to_vec(payload_json)?;
    let tmp_guard = TempFileGuard::create_private(&run_dir, &tmp_name, &payload_bytes)?;

    let py_bin = resolve_executable_bin(
        &ctx.config.channels.integrations.python_bin,
        &ctx.assistant_home,
    );
    let script_str = script_path.display().to_string();
    let xlsx_str = xlsx_path.display().to_string();
    let input_str = tmp_guard.path().display().to_string();
    let out = run_command(ProcRequest {
        program: &py_bin,
        args: &[
            &script_str,
            "--xlsx",
            &xlsx_str,
            "--mode",
            mode,
            "--input",
            &input_str,
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(45),
        max_output_bytes: 1024 * 1024,
    })
    .await?;
    drop(tmp_guard);

    if out.timed_out || out.exit_code != 0 {
        let err_txt = String::from_utf8_lossy(&out.stderr);
        let out_txt = String::from_utf8_lossy(&out.stdout);
        let detail = if err_txt.trim().is_empty() {
            out_txt.as_ref()
        } else {
            err_txt.as_ref()
        };
        return Err(CoreError::Proc(format!(
            "excel_append.py failed (exit={}, timed_out={}): {}",
            out.exit_code,
            out.timed_out,
            redact(detail).text
        )));
    }
    let parsed: ExcelSyncResult = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Proc(format!("invalid excel_append.py JSON: {e}")))?;

    if !parsed.ok {
        return Err(CoreError::Proc(format!(
            "excel_append.py reported ok=false (written_rows={}, deferred_locked={})",
            parsed.written_rows, parsed.deferred_locked
        )));
    }

    if mode == "backfill"
        && !job_ids.is_empty()
        && !parsed.deferred_locked
        && parsed.written_rows == 0
    {
        return Err(CoreError::Proc(format!(
            "excel_append.py backfill matched 0 rows for {} job(s) (fail-closed)",
            job_ids.len()
        )));
    }

    let now = Utc::now().to_rfc3339();
    let wb_status = if parsed.deferred_locked {
        "deferred_locked"
    } else if mode == "backfill" {
        "backfilled"
    } else {
        "written"
    };
    {
        let tx = store.immediate_transaction()?;
        for id in job_ids {
            tx.execute(
                "UPDATE invoice_jobs SET excel_writeback_status = ?1, updated_at = ?2 WHERE id = ?3",
                params![wb_status, now, id],
            )?;
        }
        tx.commit()?;
    }

    Ok(parsed)
}

fn build_excel_append_record(job: &InvoiceJobRow, status_override: &str) -> serde_json::Value {
    let filename = Path::new(&job.file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let amount_yuan = job.amount_cents.map(cents_to_json_number);
    serde_json::json!({
        "records": [{
            "folder": job.target_folder,
            "filename": filename,
            "invoice_code": job.invoice_code,
            "invoice_number": job.invoice_number,
            "invoice_date": job.invoice_date,
            "buyer_name": job.buyer_name,
            "buyer_tax_id": job.buyer_tax_id,
            "seller_name": job.seller_name,
            "seller_tax_id": job.seller_tax_id,
            "item_content": job.item_content,
            "amount": amount_yuan,
            "remarks": job.remarks,
            "doc_kind": job.doc_kind,
            "reimburse_mode": job.reimburse_mode.as_deref().unwrap_or(""),
            "expense_type": job.expense_type,
            "expense_content": job.expense_content,
            "payment_method": job.payment_method,
            "status": status_override,
            "approval_instance_code": job.approval_instance_code,
            "source_msg_id": job.source_msg_id,
        }]
    })
}

fn build_excel_backfill_updates(
    jobs: &[InvoiceJobRow],
    status_override: &str,
    instance_code: &str,
) -> serde_json::Value {
    let updates: Vec<serde_json::Value> = jobs
        .iter()
        .map(|j| {
            let filename = Path::new(&j.file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            serde_json::json!({
                "source_msg_id": j.source_msg_id,
                "filename": filename,
                "invoice_code": j.invoice_code,
                "invoice_number": j.invoice_number,
                "doc_kind": j.doc_kind,
                "status": status_override,
                "approval_instance_code": instance_code,
            })
        })
        .collect();
    serde_json::json!({ "updates": updates })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingBackfillAlert {
    job_ids: Vec<i64>,
    status_str: String,
    instance_code: String,
    backfill_error: String,
    alert_error: String,
    attempts: u32,
}

fn backfill_alert_job_ids_key(job_ids: &[i64]) -> String {
    sorted_job_ids(job_ids)
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn backfill_alert_pending_kv_key(job_ids: &[i64]) -> String {
    format!(
        "inv_backfill_alert_pending:{}",
        backfill_alert_job_ids_key(job_ids)
    )
}

async fn dispatch_backfill_failure_p1_alert(
    ctx: &TaskContext,
    store: &mut Store,
    job_ids: &[i64],
    status_str: &str,
    instance_code: &str,
    red_backfill_err: &str,
) -> Result<Option<String>, CoreError> {
    let dedup_key = format!(
        "inv-excel-backfill-fail-{instance_code}-{status_str}-{}",
        ctx.now.format("%Y%m%d%H")
    );
    let dispatch_res = ctx
        .notifier
        .dispatch_at(
            store,
            &ctx.config,
            &ctx.assistant_home,
            NotifyRequest {
                dedup_key: dedup_key.clone(),
                channel: "invoice".into(),
                priority: "P1".into(),
                title: "审批后 Excel 回写失败，已加入补偿重试队列".into(),
                body_summary: format!(
                    "审批单 {}（状态={}，{} 条记录）已落库，但台账回写失败，已入补偿队列等待自动重试：{}",
                    instance_code,
                    status_str,
                    job_ids.len(),
                    red_backfill_err
                ),
                is_hard_p0: false,
                dry_run: false,
            },
            ctx.now,
        )
        .await;

    let failure_reason = match dispatch_res {
        Ok(
            NotifyOutcome::Sent { .. }
            | NotifyOutcome::DeferredQuietHours
            | NotifyOutcome::DryRunPreview,
        ) => None,
        Ok(NotifyOutcome::Deduplicated) => {
            let notif_status: Option<String> = store
                .connection()
                .query_row(
                    "SELECT status FROM notifications WHERE dedup_key = ?1",
                    params![dedup_key],
                    |r| r.get(0),
                )
                .optional()?;
            if matches!(notif_status.as_deref(), Some("sent" | "queued")) {
                None
            } else {
                Some(format!(
                    "p1_alert_failed: deduplicated with unresolved notification status={}",
                    notif_status.as_deref().unwrap_or("unknown")
                ))
            }
        }
        Ok(
            outcome @ (NotifyOutcome::Failed
            | NotifyOutcome::FailedFallbackTriggered
            | NotifyOutcome::UncertainTimeout
            | NotifyOutcome::Paused
            | NotifyOutcome::FloodCollapsed { .. }),
        ) => Some(format!("p1_alert_failed: notify outcome={outcome:?}")),
        Err(notify_err) => Some(format!(
            "p1_alert_failed: {}",
            redact(&notify_err.to_string()).text
        )),
    };

    Ok(failure_reason)
}

async fn retry_pending_backfill_alerts(
    ctx: &TaskContext,
    store: &mut Store,
) -> Result<(), CoreError> {
    if effective_dry_run(ctx) {
        return Ok(());
    }

    let pending_entries: Vec<(String, String)> = {
        let mut stmt = store.connection().prepare(
            "SELECT k, v FROM runtime_kv
             WHERE k LIKE 'inv_backfill_alert_pending:%'
             ORDER BY k ASC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    for (kv_key, raw) in pending_entries {
        let Ok(mut alert) = serde_json::from_str::<PendingBackfillAlert>(&raw) else {
            eprintln!("[pipeline_invoice] removing corrupt pending backfill alert key={kv_key}");
            let tx = store.immediate_transaction()?;
            tx.execute("DELETE FROM runtime_kv WHERE k = ?1", params![kv_key])?;
            tx.commit()?;
            continue;
        };

        let mut unresolved_ids = Vec::with_capacity(alert.job_ids.len());
        for job_id in &alert.job_ids {
            if let Some(job) = get_invoice_job(store, *job_id)? {
                if job.excel_writeback_status == "deferred_locked"
                    && matches!(job.status.as_str(), "submitted" | "approved" | "rejected")
                {
                    unresolved_ids.push(job.id);
                }
            }
        }

        if unresolved_ids.is_empty() {
            let tx = store.immediate_transaction()?;
            tx.execute("DELETE FROM runtime_kv WHERE k = ?1", params![kv_key])?;
            tx.commit()?;
            continue;
        }

        let alert_failure = Box::pin(dispatch_backfill_failure_p1_alert(
            ctx,
            store,
            &unresolved_ids,
            &alert.status_str,
            &alert.instance_code,
            &alert.backfill_error,
        ))
        .await?;

        let now = Utc::now().to_rfc3339();
        match alert_failure {
            None => {
                let tx = store.immediate_transaction()?;
                tx.execute("DELETE FROM runtime_kv WHERE k = ?1", params![kv_key])?;
                for id in &unresolved_ids {
                    tx.execute(
                        "UPDATE invoice_jobs SET error_msg = ?1, updated_at = ?2 WHERE id = ?3",
                        params![alert.backfill_error, now, id],
                    )?;
                }
                tx.commit()?;
            }
            Some(alert_err) => {
                let job_ids_key = backfill_alert_job_ids_key(&unresolved_ids);
                eprintln!(
                    "[pipeline_invoice] retry P1 backfill alert failed (instance={}, status={}, jobs={}): {}",
                    alert.instance_code, alert.status_str, job_ids_key, alert_err
                );
                alert.job_ids = unresolved_ids.clone();
                alert.attempts = alert.attempts.saturating_add(1);
                alert.alert_error = alert_err.clone();
                let combined_err = format!("{}; {}", alert.backfill_error, alert_err);
                let serialized = serde_json::to_string(&alert)?;
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                    params![kv_key, serialized, now],
                )?;
                for id in &unresolved_ids {
                    tx.execute(
                        "UPDATE invoice_jobs SET error_msg = ?1, updated_at = ?2 WHERE id = ?3",
                        params![combined_err, now, id],
                    )?;
                }
                tx.commit()?;
            }
        }
    }

    Ok(())
}

async fn backfill_jobs_excel_or_queue_compensation(
    ctx: &TaskContext,
    store: &mut Store,
    job_ids: &[i64],
    status_str: &str,
    instance_code: &str,
) -> Result<bool, CoreError> {
    if job_ids.is_empty() || effective_dry_run(ctx) {
        return Ok(true);
    }
    let mut jobs = Vec::with_capacity(job_ids.len());
    for id in job_ids {
        if let Some(j) = get_invoice_job(store, *id)? {
            jobs.push(j);
        }
    }
    if jobs.is_empty() {
        return Ok(true);
    }
    let pending_alert_key = backfill_alert_pending_kv_key(job_ids);
    let payload = build_excel_backfill_updates(&jobs, status_str, instance_code);
    match sync_excel_with_lock(ctx, store, "backfill", job_ids, &payload).await {
        Ok(res) if !res.deferred_locked => {
            let now = Utc::now().to_rfc3339();
            let tx = store.immediate_transaction()?;
            for id in job_ids {
                tx.execute(
                    "UPDATE invoice_jobs SET error_msg = '', updated_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            }
            tx.execute(
                "DELETE FROM runtime_kv WHERE k = ?1",
                params![pending_alert_key],
            )?;
            tx.commit()?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(err) => {
            let red_err = redact(&err.to_string()).text;
            let now = Utc::now().to_rfc3339();
            {
                let tx = store.immediate_transaction()?;
                for id in job_ids {
                    tx.execute(
                        "UPDATE invoice_jobs
                         SET excel_writeback_status = 'deferred_locked',
                             error_msg = ?1,
                             updated_at = ?2
                         WHERE id = ?3",
                        params![red_err, now, id],
                    )?;
                }
                tx.commit()?;
            }
            let alert_failure = Box::pin(dispatch_backfill_failure_p1_alert(
                ctx,
                store,
                job_ids,
                status_str,
                instance_code,
                &red_err,
            ))
            .await?;

            match alert_failure {
                None => {
                    let tx = store.immediate_transaction()?;
                    tx.execute(
                        "DELETE FROM runtime_kv WHERE k = ?1",
                        params![pending_alert_key],
                    )?;
                    tx.commit()?;
                }
                Some(alert_err) => {
                    let job_ids_key = backfill_alert_job_ids_key(job_ids);
                    eprintln!(
                        "[pipeline_invoice] P1 backfill alert dispatch failed (instance={instance_code}, status={status_str}, jobs={job_ids_key}): {alert_err}"
                    );
                    let combined_err = format!("{red_err}; {alert_err}");
                    let pending = PendingBackfillAlert {
                        job_ids: sorted_job_ids(job_ids),
                        status_str: status_str.to_owned(),
                        instance_code: instance_code.to_owned(),
                        backfill_error: red_err,
                        alert_error: alert_err,
                        attempts: 1,
                    };
                    let serialized = serde_json::to_string(&pending)?;
                    let fail_now = Utc::now().to_rfc3339();
                    let tx = store.immediate_transaction()?;
                    for id in job_ids {
                        tx.execute(
                            "UPDATE invoice_jobs SET error_msg = ?1, updated_at = ?2 WHERE id = ?3",
                            params![combined_err, fail_now, id],
                        )?;
                    }
                    tx.execute(
                        "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                        params![pending_alert_key, serialized, fail_now],
                    )?;
                    tx.commit()?;
                }
            }
            Ok(false)
        }
    }
}

/// Retries deferred or failed Excel appends (`classified_pending` -> `archived_excel`)
/// and post-approval Excel backfills (`submitted`/`approved`/`rejected` -> `backfilled`).
pub async fn retry_pending_excel_writebacks(
    ctx: &TaskContext,
    store: &mut Store,
) -> Result<usize, CoreError> {
    if effective_dry_run(ctx) {
        return Ok(0);
    }

    let pending_appends: Vec<InvoiceJobRow> = {
        let mut stmt = store.connection().prepare(
            "SELECT id, source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                    source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                    expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                    seller_name, seller_tax_id, item_content, amount_cents, currency,
                    has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                    excel_writeback_status, status, approval_instance_code, card_message_id
             FROM invoice_jobs
             WHERE excel_writeback_status = 'deferred_locked'
               AND status = 'classified_pending'
               AND reimburse_mode IN ('real', 'offset')
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], map_invoice_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let mut healed = 0usize;
    let mut still_locked = false;

    for job in pending_appends {
        let payload = build_excel_append_record(&job, "archived_excel");
        match sync_excel_with_lock(ctx, store, "append", &[job.id], &payload).await {
            Ok(res) if !res.deferred_locked => {
                let now = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "UPDATE invoice_jobs
                     SET status = 'archived_excel', error_msg = '', updated_at = ?1
                     WHERE id = ?2 AND status = 'classified_pending'",
                    params![now, job.id],
                )?;
                tx.commit()?;
                healed += 1;
            }
            Ok(_) => {
                still_locked = true;
                break;
            }
            Err(err) => {
                let red_err = redact(&err.to_string()).text;
                let now = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "UPDATE invoice_jobs SET error_msg = ?1, updated_at = ?2 WHERE id = ?3",
                    params![red_err, now, job.id],
                )?;
                tx.commit()?;
            }
        }
    }

    if !still_locked {
        let pending_backfills: Vec<InvoiceJobRow> = {
            let mut stmt = store.connection().prepare(
                "SELECT id, source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                        source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                        expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                        seller_name, seller_tax_id, item_content, amount_cents, currency,
                        has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                        excel_writeback_status, status, approval_instance_code, card_message_id
                 FROM invoice_jobs
                 WHERE excel_writeback_status = 'deferred_locked'
                   AND status IN ('submitted', 'approved', 'rejected')
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map([], map_invoice_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };

        if !pending_backfills.is_empty() {
            let mut grouped: BTreeMap<(String, String), Vec<InvoiceJobRow>> = BTreeMap::new();
            for job in pending_backfills {
                grouped
                    .entry((job.status.clone(), job.approval_instance_code.clone()))
                    .or_default()
                    .push(job);
            }
            for ((status_str, inst_code), jobs) in grouped {
                let ids: Vec<i64> = jobs.iter().map(|j| j.id).collect();
                let pending_alert_key = backfill_alert_pending_kv_key(&ids);
                let payload = build_excel_backfill_updates(&jobs, &status_str, &inst_code);
                match sync_excel_with_lock(ctx, store, "backfill", &ids, &payload).await {
                    Ok(res) if !res.deferred_locked => {
                        let now = Utc::now().to_rfc3339();
                        let tx = store.immediate_transaction()?;
                        for id in &ids {
                            tx.execute(
                                "UPDATE invoice_jobs SET error_msg = '', updated_at = ?1 WHERE id = ?2",
                                params![now, id],
                            )?;
                        }
                        tx.execute(
                            "DELETE FROM runtime_kv WHERE k = ?1",
                            params![pending_alert_key],
                        )?;
                        tx.commit()?;
                        healed += ids.len();
                    }
                    Ok(_) => break,
                    Err(err) => {
                        let red_err = redact(&err.to_string()).text;
                        let now = Utc::now().to_rfc3339();
                        let tx = store.immediate_transaction()?;
                        for id in &ids {
                            tx.execute(
                                "UPDATE invoice_jobs SET error_msg = ?1, updated_at = ?2 WHERE id = ?3",
                                params![red_err, now, id],
                            )?;
                        }
                        if let Some(raw_alert) = tx
                            .query_row(
                                "SELECT v FROM runtime_kv WHERE k = ?1",
                                params![pending_alert_key],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()?
                        {
                            if let Ok(mut pending_alert) =
                                serde_json::from_str::<PendingBackfillAlert>(&raw_alert)
                            {
                                pending_alert.backfill_error = red_err;
                                let updated_alert = serde_json::to_string(&pending_alert)?;
                                tx.execute(
                                    "UPDATE runtime_kv SET v = ?1, updated_at = ?2 WHERE k = ?3",
                                    params![updated_alert, now, pending_alert_key],
                                )?;
                            }
                        }
                        tx.commit()?;
                    }
                }
            }
        }
    }

    retry_pending_backfill_alerts(ctx, store).await?;

    Ok(healed)
}

fn format_cents_amount(cents: i64) -> String {
    let abs = cents.unsigned_abs();
    let whole = abs / 100;
    let frac = abs % 100;
    if cents < 0 {
        format!("-{whole}.{frac:02}")
    } else {
        format!("{whole}.{frac:02}")
    }
}

fn override_select_static_options(node: &mut serde_json::Value, invoice_cfg: &InvoiceConfig) {
    match node {
        serde_json::Value::Object(map) => {
            if map.get("tag").and_then(|v| v.as_str()) == Some("select_static") {
                if let Some(name) = map.get("name").and_then(|v| v.as_str()) {
                    let custom = match name {
                        "expense_type" => invoice_cfg.expense_type_options.as_slice(),
                        "expense_content" => invoice_cfg.expense_content_options.as_slice(),
                        "payment_method" => invoice_cfg.payment_method_options.as_slice(),
                        "offset_folder" => invoice_cfg.offset_folder_options.as_slice(),
                        _ => &[],
                    };
                    let cleaned: Vec<String> = {
                        let mut out = Vec::new();
                        for raw in custom {
                            let t = raw.trim();
                            if !t.is_empty() && !out.iter().any(|s: &String| s == t) {
                                out.push(t.to_owned());
                            }
                        }
                        out
                    };
                    if !cleaned.is_empty() {
                        let options = cleaned
                            .into_iter()
                            .map(|opt| {
                                serde_json::json!({
                                    "text": { "tag": "plain_text", "content": opt },
                                    "value": opt,
                                })
                            })
                            .collect();
                        map.insert("options".to_owned(), serde_json::Value::Array(options));
                    }
                }
            }
            for child in map.values_mut() {
                override_select_static_options(child, invoice_cfg);
            }
        }
        serde_json::Value::Array(arr) => {
            for child in arr {
                override_select_static_options(child, invoice_cfg);
            }
        }
        _ => {}
    }
}

pub fn render_invoice_classify_card(
    job: &InvoiceJobRow,
    warnings: &str,
    invoice_cfg: &InvoiceConfig,
) -> Result<serde_json::Value, CoreError> {
    let job_id_str = job.id.to_string();
    let raw_vendor = if !job.seller_name.trim().is_empty() {
        job.seller_name.trim()
    } else {
        "未知商户"
    };
    let vendor = redact(raw_vendor).text;

    let currency = if job.currency.trim().is_empty() {
        "CNY"
    } else {
        job.currency.trim()
    };
    let amount_display = match job.amount_cents {
        Some(cents) if job.needs_manual_amount => {
            format!("{} {}（待人工确认）", format_cents_amount(cents), currency)
        }
        Some(cents) => format!("{} {}", format_cents_amount(cents), currency),
        None => "待人工确认".to_owned(),
    };

    let filename = Path::new(&job.file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("invoice");
    let mut summary_parts = vec![
        format!("文件={filename}"),
        format!("类型={}", job.doc_kind.trim()),
    ];
    if !job.invoice_number.trim().is_empty() {
        summary_parts.push(format!("发票号={}", job.invoice_number.trim()));
    }
    if !job.invoice_date.trim().is_empty() {
        summary_parts.push(format!("日期={}", job.invoice_date.trim()));
    }
    if !job.item_content.trim().is_empty() {
        summary_parts.push(format!("内容={}", job.item_content.trim()));
    }
    let mut draft_parts = Vec::new();
    if !job.expense_type.trim().is_empty() {
        draft_parts.push(format!("费用类型={}", job.expense_type.trim()));
    }
    if !job.expense_content.trim().is_empty() {
        draft_parts.push(format!("费用内容={}", job.expense_content.trim()));
    }
    if !job.payment_method.trim().is_empty() {
        draft_parts.push(format!("付款方式={}", job.payment_method.trim()));
    }
    if !job.target_folder.trim().is_empty() {
        draft_parts.push(format!("抵票子夹={}", job.target_folder.trim()));
    }
    if !draft_parts.is_empty() {
        summary_parts.push(format!("已选草稿[{}]", draft_parts.join(" / ")));
    }
    let summary = redact(&summary_parts.join(" | ")).text;

    let warnings_text = if !warnings.trim().is_empty() {
        redact(warnings.trim()).text
    } else {
        let mut auto_warnings = Vec::new();
        if job.needs_manual_amount {
            auto_warnings.push("金额需人工确认".to_owned());
        }
        if !job.remarks.trim().is_empty() {
            auto_warnings.push(job.remarks.trim().to_owned());
        }
        if auto_warnings.is_empty() {
            "无".to_owned()
        } else {
            redact(&auto_warnings.join("；")).text
        }
    };

    let mut card = render_card_template(
        INVOICE_CLASSIFY_CARD_TEMPLATE,
        &[
            ("job_id", &job_id_str),
            ("vendor", &vendor),
            ("amount_display", &amount_display),
            ("summary", &summary),
            ("warnings", &warnings_text),
        ],
    )?;
    override_select_static_options(&mut card, invoice_cfg);
    Ok(card)
}

fn batch_card_kv_key(batch_id: &str) -> String {
    format!("inv_batch_card:{batch_id}")
}

fn sorted_job_ids(ids: &[i64]) -> Vec<i64> {
    let mut out = ids.to_vec();
    out.sort_unstable();
    out
}

fn is_active_batch_card_status(status: &str) -> bool {
    matches!(status, "pending_delivery" | "card_sent" | "processing")
}

fn batch_fingerprint(batch: &ApprovalBatch) -> String {
    let ids_str = sorted_job_ids(&batch.job_ids)
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let canonical = format!(
        "{}|{}|{}|{}|{}",
        batch.reimburse_mode.trim(),
        batch.currency.trim().to_ascii_uppercase(),
        batch.expense_type.trim(),
        batch.expense_content.trim(),
        ids_str
    );
    sha256_hex(canonical.as_bytes())
}

fn batch_active_kv_key(fp: &str) -> String {
    format!("inv_batch_active:{fp}")
}

fn has_active_batch_card(store: &Store, batch: &ApprovalBatch) -> Result<bool, CoreError> {
    let fp = batch_fingerprint(batch);
    let target_ids = sorted_job_ids(&batch.job_ids);

    if let Some(active_bid) = store.get_kv(&batch_active_kv_key(&fp))? {
        let bid = active_bid.trim();
        if !bid.is_empty() {
            if let Some(raw) = store.get_kv(&batch_card_kv_key(bid))? {
                if let Ok(rec) = serde_json::from_str::<StoredBatchCardRecord>(&raw) {
                    if is_active_batch_card_status(rec.status.trim())
                        && !rec.stale_recovered
                        && batch_fingerprint(&rec.batch) == fp
                        && sorted_job_ids(&rec.batch.job_ids) == target_ids
                        && rec.batch.total_amount_cents == batch.total_amount_cents
                    {
                        return Ok(true);
                    }
                }
            }
        }
    }

    let mut stmt = store
        .connection()
        .prepare("SELECT v FROM runtime_kv WHERE k LIKE 'inv_batch_card:%'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        let raw = row?;
        let Ok(rec) = serde_json::from_str::<StoredBatchCardRecord>(&raw) else {
            continue;
        };
        if is_active_batch_card_status(rec.status.trim())
            && !rec.stale_recovered
            && batch_fingerprint(&rec.batch) == fp
            && sorted_job_ids(&rec.batch.job_ids) == target_ids
            && rec.batch.total_amount_cents == batch.total_amount_cents
        {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Recovers `inv_batch_card:*` entries stuck in `processing` (for example after a crash or failed
/// compensation write). Callers MUST hold `locks/invoice_batch.lock` so no callback is in flight.
fn reconcile_stale_processing_batch_cards(store: &mut Store) -> Result<usize, CoreError> {
    let entries: Vec<(String, String)> = {
        let mut stmt = store
            .connection()
            .prepare("SELECT k, v FROM runtime_kv WHERE k LIKE 'inv_batch_card:%'")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let mut recovered = 0usize;
    for (kv_key, raw) in entries {
        let Ok(mut rec) = serde_json::from_str::<StoredBatchCardRecord>(&raw) else {
            continue;
        };
        if rec.status.trim() != "processing" {
            continue;
        }
        let batch_id = rec.batch.batch_id.trim().to_owned();
        let all_still_archived = {
            let mut ok = !rec.batch.job_ids.is_empty();
            for jid in &rec.batch.job_ids {
                match get_invoice_job(store, *jid)? {
                    Some(j) if j.status == "archived_excel" => {}
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            ok
        };
        if all_still_archived {
            rec.status = "card_sent".into();
            rec.stale_recovered = true;
        } else {
            rec.status = "pending_submit".into();
        }
        let updated_json = serde_json::to_string(&rec)?;
        let now_ts = Utc::now().to_rfc3339();
        let active_key = batch_active_kv_key(&batch_fingerprint(&rec.batch));
        let tx = store.immediate_transaction()?;
        tx.execute(
            "UPDATE runtime_kv SET v = ?1, updated_at = ?2 WHERE k = ?3",
            params![updated_json, now_ts, kv_key],
        )?;
        tx.execute(
            "DELETE FROM runtime_kv WHERE k = ?1 AND v = ?2",
            params![active_key, batch_id],
        )?;
        tx.commit()?;
        recovered += 1;
    }

    Ok(recovered)
}

fn batch_callback_replay_keys(payload: &CardCallbackPayload) -> Vec<String> {
    let mut keys = Vec::new();
    let evt = payload.event_id.trim();
    if !evt.is_empty() {
        keys.push(format!("inv_cb_seen:evt:{evt}"));
    }
    let tok = payload.callback_token.trim();
    if !tok.is_empty() {
        keys.push(format!("inv_cb_seen:tok:{tok}"));
    }
    keys
}

fn apply_draft_fields_in_memory(
    job: &mut InvoiceJobRow,
    draft_action: &str,
    payload: &CardCallbackPayload,
) -> Result<(), CoreError> {
    if let Some(v) = payload
        .expense_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        job.expense_type = v.to_owned();
    }
    if let Some(v) = payload
        .expense_content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        job.expense_content = v.to_owned();
    }
    if let Some(v) = payload
        .payment_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        job.payment_method = v.to_owned();
    }
    if let Some(v) = payload
        .offset_subkind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        job.target_folder = target_folder_for("offset", job.has_invoice, Some(v)).to_owned();
    }
    if let Some(v) = payload
        .item_content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        job.item_content = redact(v).text;
    }
    if let Some(cents) = payload.manual_amount_cents {
        job.amount_cents = Some(cents);
        job.needs_manual_amount = false;
    }
    if payload.confirm_buyer_mismatch {
        job.remarks = append_remark_marker(&job.remarks, "[buyer_confirmed]");
        if can_buyer_confirm_clear_manual_amount(job) {
            job.needs_manual_amount = false;
        }
    }

    match draft_action {
        "set_field" => {
            if let Some(field) = payload
                .field
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let fval = payload.field_value.as_deref().map(str::trim).unwrap_or("");
                match field {
                    "expense_type" if !fval.is_empty() => job.expense_type = fval.to_owned(),
                    "expense_content" if !fval.is_empty() => job.expense_content = fval.to_owned(),
                    "payment_method" if !fval.is_empty() => job.payment_method = fval.to_owned(),
                    "offset_subkind" | "offset_folder" if !fval.is_empty() => {
                        job.target_folder =
                            target_folder_for("offset", job.has_invoice, Some(fval)).to_owned();
                    }
                    "item_content" if !fval.is_empty() => job.item_content = redact(fval).text,
                    "manual_amount" | "manual_amount_cents" if !fval.is_empty() => {
                        let parsed_cents = if field == "manual_amount_cents" {
                            fval.parse::<i64>().ok()
                        } else {
                            parse_amount_to_cents(fval)
                        }
                        .ok_or_else(|| {
                            CoreError::InvalidInput(format!("invalid manual amount '{fval}'"))
                        })?;
                        job.amount_cents = Some(parsed_cents);
                        job.needs_manual_amount = false;
                    }
                    "confirm_buyer_mismatch" => {
                        job.remarks = append_remark_marker(&job.remarks, "[buyer_confirmed]");
                        if can_buyer_confirm_clear_manual_amount(job) {
                            job.needs_manual_amount = false;
                        }
                    }
                    "confirm_manual_amount" => {
                        if job.amount_cents.is_none() {
                            return Err(CoreError::InvalidInput(
                                "confirm_manual_amount requires a known or supplied amount".into(),
                            ));
                        }
                        job.needs_manual_amount = false;
                    }
                    "expense_type"
                    | "expense_content"
                    | "payment_method"
                    | "offset_subkind"
                    | "offset_folder"
                    | "item_content"
                    | "manual_amount"
                    | "manual_amount_cents" => {}
                    other => {
                        return Err(CoreError::InvalidInput(format!(
                            "unsupported set_field target '{other}'"
                        )));
                    }
                }
            }
        }
        "set_manual_amount" => {
            if payload.manual_amount_cents.is_none() {
                let fval = payload.field_value.as_deref().map(str::trim).unwrap_or("");
                let parsed = parse_amount_to_cents(fval).ok_or_else(|| {
                    CoreError::InvalidInput(
                        "set_manual_amount requires manual_amount_cents or valid field_value"
                            .into(),
                    )
                })?;
                job.amount_cents = Some(parsed);
                job.needs_manual_amount = false;
            }
        }
        "confirm_manual_amount" => {
            if job.amount_cents.is_none() {
                return Err(CoreError::InvalidInput(
                    "confirm_manual_amount requires a known or supplied amount".into(),
                ));
            }
            job.needs_manual_amount = false;
        }
        "confirm_buyer_mismatch" => {
            job.remarks = append_remark_marker(&job.remarks, "[buyer_confirmed]");
            if can_buyer_confirm_clear_manual_amount(job) {
                job.needs_manual_amount = false;
            }
        }
        _ => {}
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallbackActionKind {
    Draft(&'static str),
    FinalClassify(Option<&'static str>),
    Batch(&'static str),
}

fn parse_callback_action(action: &str) -> Result<CallbackActionKind, CoreError> {
    match action.trim() {
        "set_field" => Ok(CallbackActionKind::Draft("set_field")),
        "set_expense_type" => Ok(CallbackActionKind::Draft("set_expense_type")),
        "set_expense_content" => Ok(CallbackActionKind::Draft("set_expense_content")),
        "set_payment_method" => Ok(CallbackActionKind::Draft("set_payment_method")),
        "set_offset_subkind" => Ok(CallbackActionKind::Draft("set_offset_subkind")),
        "set_manual_amount" => Ok(CallbackActionKind::Draft("set_manual_amount")),
        "set_item_content" => Ok(CallbackActionKind::Draft("set_item_content")),
        "confirm_buyer_mismatch" => Ok(CallbackActionKind::Draft("confirm_buyer_mismatch")),
        "confirm_manual_amount" => Ok(CallbackActionKind::Draft("confirm_manual_amount")),
        "classify_real" => Ok(CallbackActionKind::FinalClassify(Some("real"))),
        "classify_offset" => Ok(CallbackActionKind::FinalClassify(Some("offset"))),
        "classify_ignore" => Ok(CallbackActionKind::FinalClassify(Some("ignore"))),
        "classify" | "classify_invoice" => Ok(CallbackActionKind::FinalClassify(None)),
        "confirm_batch_submit" | "confirm_submit_batch" => {
            Ok(CallbackActionKind::Batch("confirm_batch_submit"))
        }
        "cancel_batch_submit" | "cancel_batch" => {
            Ok(CallbackActionKind::Batch("cancel_batch_submit"))
        }
        other => Err(CoreError::InvalidInput(format!(
            "unknown card callback action '{other}'"
        ))),
    }
}

fn callback_replay_key(payload: &CardCallbackPayload, kind: CallbackActionKind) -> Option<String> {
    let evt = payload.event_id.trim();
    if !evt.is_empty() {
        return Some(format!("inv_cb_seen:evt:{evt}"));
    }
    if matches!(kind, CallbackActionKind::FinalClassify(_)) {
        let tok = payload.callback_token.trim();
        if !tok.is_empty() {
            return Some(format!("inv_cb_seen:tok:{tok}"));
        }
    }
    None
}

fn hydrate_pending_batch_card_tx(
    tx: &workbench_core::rusqlite::Transaction<'_>,
    batch_id: &str,
    kv_key: &str,
    rec: &mut StoredBatchCardRecord,
    now: &str,
) -> Result<(), CoreError> {
    if rec.status == "pending_delivery" && rec.card_message_id.trim().is_empty() {
        let dedup_key = format!("inv-batch-card-{batch_id}");
        let msg_id_opt: Option<String> = tx
            .query_row(
                "SELECT open_message_id FROM notifications
                 WHERE dedup_key = ?1 AND status != 'dry_run'",
                params![dedup_key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(mid) = msg_id_opt {
            rec.card_message_id = mid;
            rec.status = "card_sent".into();
            let updated_json = serde_json::to_string(rec)?;
            tx.execute(
                "UPDATE runtime_kv SET v = ?1, updated_at = ?2 WHERE k = ?3",
                params![updated_json, now, kv_key],
            )?;
        }
    }
    Ok(())
}

/// Reconciles invoice classification cards deferred during quiet hours once the notification
/// queue has delivered them and recorded their `open_message_id`.
pub fn reconcile_deferred_invoice_cards(
    ctx: &TaskContext,
    store: &mut Store,
) -> Result<usize, CoreError> {
    if effective_dry_run(ctx) {
        return Ok(0);
    }
    let now_ts = Utc::now().to_rfc3339();
    let tx = store.immediate_transaction()?;
    let candidates: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, source_sha256
             FROM invoice_jobs
             WHERE card_message_id = ''
               AND status = 'classified_pending'
               AND reimburse_mode IS NULL
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    let mut bound = 0usize;
    for (job_id, sha256) in candidates {
        let sha8 = &sha256[..sha256.len().min(8)];
        let dedup_key = format!("inv-card-{job_id}-{sha8}");
        let msg_id_opt: Option<String> = tx
            .query_row(
                "SELECT open_message_id FROM notifications
                 WHERE dedup_key = ?1 AND status != 'dry_run'",
                params![dedup_key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(mid) = msg_id_opt {
            let updated = tx.execute(
                "UPDATE invoice_jobs
                 SET card_message_id = ?1, status = 'card_sent', updated_at = ?2
                 WHERE id = ?3
                   AND card_message_id = ''
                   AND status = 'classified_pending'
                   AND reimburse_mode IS NULL",
                params![mid, now_ts, job_id],
            )?;
            if updated > 0 {
                bound += 1;
            }
        }
    }
    tx.commit()?;
    Ok(bound)
}

fn validate_callback_auth_and_job(
    store: &mut Store,
    config: &Config,
    payload: &CardCallbackPayload,
    allow_hydrate: bool,
) -> Result<(CallbackActionKind, Option<InvoiceJobRow>), CoreError> {
    let expected_uid = config.channels.feishu.user_open_id.trim();
    if expected_uid.is_empty() || payload.operator_open_id.trim() != expected_uid {
        return Err(CoreError::InvalidInput(
            "unauthorized card callback operator.open_id".into(),
        ));
    }

    let kind = parse_callback_action(&payload.action)?;

    match kind {
        CallbackActionKind::Draft(_) | CallbackActionKind::FinalClassify(_) => {
            if payload.job_id <= 0 {
                return Err(CoreError::InvalidInput(
                    "job-level card callback requires job_id > 0".into(),
                ));
            }
            let mut job = get_invoice_job(store, payload.job_id)?.ok_or_else(|| {
                CoreError::NotFound(format!("invoice_job {} not found", payload.job_id))
            })?;
            // Lazily bind quiet-hours deferred classify cards if already flushed in notifications.
            if allow_hydrate
                && job.card_message_id.trim().is_empty()
                && job.status == "classified_pending"
                && job.reimburse_mode.is_none()
            {
                let sha8 = &job.source_sha256[..job.source_sha256.len().min(8)];
                let dedup_key = format!("inv-card-{}-{sha8}", job.id);
                let now_ts = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                let msg_id_opt: Option<String> = tx
                    .query_row(
                        "SELECT open_message_id FROM notifications
                         WHERE dedup_key = ?1 AND status != 'dry_run'",
                        params![dedup_key],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                if let Some(mid) = msg_id_opt {
                    let updated = tx.execute(
                        "UPDATE invoice_jobs
                         SET card_message_id = ?1, status = 'card_sent', updated_at = ?2
                         WHERE id = ?3
                           AND card_message_id = ''
                           AND status = 'classified_pending'
                           AND reimburse_mode IS NULL",
                        params![mid, now_ts, job.id],
                    )?;
                    if updated > 0 {
                        job.card_message_id = mid;
                        job.status = "card_sent".into();
                    }
                }
                tx.commit()?;
            }
            let expected_msg_id = job.card_message_id.trim();
            if expected_msg_id.is_empty() {
                return Err(CoreError::InvalidInput(format!(
                    "invoice_job {} has no bound card_message_id (fail-closed)",
                    job.id
                )));
            }
            if payload.open_message_id.trim() != expected_msg_id {
                return Err(CoreError::InvalidInput(format!(
                    "card callback open_message_id does not match invoice_job {}",
                    job.id
                )));
            }
            if job.status != "card_sent" {
                return Err(CoreError::InvalidInput(format!(
                    "invoice_job {} status '{}' does not accept card callbacks (expected card_sent)",
                    job.id, job.status
                )));
            }
            if let Some(ref replay_key) = callback_replay_key(payload, kind) {
                if store.get_kv(replay_key)?.is_some() {
                    return Err(CoreError::InvalidInput(format!(
                        "replayed card callback rejected ({replay_key})"
                    )));
                }
            }
            Ok((kind, Some(job)))
        }
        CallbackActionKind::Batch(_) => {
            let batch_id = payload.batch_id.trim();
            if batch_id.is_empty() {
                return Err(CoreError::InvalidInput(
                    "batch card callback requires non-empty batch_id".into(),
                ));
            }
            let msg_id = payload.open_message_id.trim();
            if msg_id.is_empty() {
                return Err(CoreError::InvalidInput(
                    "batch card callback requires non-empty open_message_id".into(),
                ));
            }
            if let Some(ch) = store
                .connection()
                .query_row(
                    "SELECT channel FROM notifications WHERE open_message_id = ?1",
                    params![msg_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                if ch != "invoice" {
                    return Err(CoreError::InvalidInput(
                        "batch card callback open_message_id bound to non-invoice channel".into(),
                    ));
                }
            }
            for rk in batch_callback_replay_keys(payload) {
                if store.get_kv(&rk)?.is_some() {
                    return Err(CoreError::InvalidInput(format!(
                        "replayed batch card callback rejected ({rk})"
                    )));
                }
            }
            let kv_key = batch_card_kv_key(batch_id);
            let rec: StoredBatchCardRecord = {
                let now = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                let raw_rec: String = tx
                    .query_row(
                        "SELECT v FROM runtime_kv WHERE k = ?1",
                        params![kv_key],
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        CoreError::NotFound(format!("batch submit card '{batch_id}' not found"))
                    })?;
                let mut parsed: StoredBatchCardRecord =
                    serde_json::from_str(&raw_rec).map_err(|e| {
                        CoreError::InvalidInput(format!(
                            "corrupt batch submit card record '{batch_id}': {e}"
                        ))
                    })?;
                if allow_hydrate {
                    hydrate_pending_batch_card_tx(&tx, batch_id, &kv_key, &mut parsed, &now)?;
                }
                tx.commit()?;
                parsed
            };
            if rec.batch.batch_id.trim() != batch_id {
                return Err(CoreError::InvalidInput(format!(
                    "batch card record id mismatch for '{batch_id}'"
                )));
            }
            if rec.card_message_id.trim().is_empty() || msg_id != rec.card_message_id.trim() {
                return Err(CoreError::InvalidInput(format!(
                    "batch card callback open_message_id mismatch for '{batch_id}'"
                )));
            }
            if rec.status != "card_sent" {
                return Err(CoreError::InvalidInput(format!(
                    "batch '{batch_id}' status '{}' does not accept callbacks (expected card_sent)",
                    rec.status
                )));
            }
            Ok((kind, None))
        }
    }
}

pub fn ack_card_callback(
    store: &mut Store,
    config: &Config,
    payload: &CardCallbackPayload,
    now: DateTime<Local>,
) -> Result<CardAckResult, CoreError> {
    let (action_kind, job_opt) = validate_callback_auth_and_job(store, config, payload, true)?;

    let (toast, detail_msg) = match action_kind {
        CallbackActionKind::Draft(_) => (
            format!("已暂存字段变更：{}", payload.action),
            format!(
                "Job #{} 草稿字段已更新（未归档/未写台账），请选择归类按钮完成归档。",
                payload.job_id
            ),
        ),
        CallbackActionKind::FinalClassify(_) => (
            format!("已接收归类操作：{}（后台处理中）", payload.action),
            format!(
                "Job #{} 操作 `{}` 已接收，正在归档并更新台账。",
                payload.job_id, payload.action
            ),
        ),
        CallbackActionKind::Batch(_) => (
            format!("已接收批次操作：{}", payload.action),
            format!(
                "批次 {} 操作 `{}` 已接收，正在后台执行。",
                payload.batch_id, payload.action
            ),
        ),
    };

    // Validate and render the card BEFORE mutating callback_update_count so invalid draft payloads
    // never leave pre-guard side effects in SQLite.
    let updated_card = match (action_kind, job_opt) {
        (CallbackActionKind::Draft(draft_action), Some(mut preview_job)) => {
            apply_draft_fields_in_memory(&mut preview_job, draft_action, payload)?;
            let mut warning_parts = Vec::new();
            if preview_job.needs_manual_amount {
                warning_parts.push("金额需人工确认".to_owned());
            }
            if !preview_job.remarks.trim().is_empty() {
                warning_parts.push(preview_job.remarks.trim().to_owned());
            }
            warning_parts.push(detail_msg);
            let draft_warnings = warning_parts.join("；");
            let card_json = render_invoice_classify_card(
                &preview_job,
                &draft_warnings,
                &config.channels.invoice,
            )?;
            serde_json::json!({
                "toast": { "type": "info", "content": toast },
                "card": card_json,
            })
        }
        _ => serde_json::json!({
            "toast": { "type": "info", "content": toast },
            "card": {
                "schema": "2.0",
                "header": { "title": { "tag": "plain_text", "content": "处理中 / 已确认" } },
                "body": {
                    "elements": [{
                        "tag": "markdown",
                        "content": detail_msg
                    }]
                }
            }
        }),
    };

    let mut patch_via_open_message_id = payload.callback_token.trim().is_empty();
    let mut new_count = 0i64;

    if !payload.open_message_id.trim().is_empty() {
        let tx = store.immediate_transaction()?;
        let row: Option<(i64, i64, Option<String>, String)> = tx
            .query_row(
                "SELECT id, callback_update_count, callback_expires_at, created_at
                 FROM notifications WHERE open_message_id = ?1",
                params![payload.open_message_id.trim()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        if let Some((notif_id, count, expires_opt, created_at)) = row {
            let expired = if let Some(exp) = expires_opt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            {
                now > exp.with_timezone(&Local)
            } else if let Ok(created) = DateTime::parse_from_rfc3339(&created_at) {
                now > created.with_timezone(&Local)
                    + chrono::Duration::minutes(CALLBACK_WINDOW_MINUTES)
            } else {
                true
            };

            if count >= MAX_CALLBACK_TOKEN_UPDATES
                || expired
                || payload.callback_token.trim().is_empty()
            {
                patch_via_open_message_id = true;
                new_count = count;
            } else {
                patch_via_open_message_id = false;
                new_count = count + 1;
                tx.execute(
                    "UPDATE notifications SET callback_update_count = ?1, updated_at = ?2 WHERE id = ?3",
                    params![new_count, now.to_rfc3339(), notif_id],
                )?;
            }
        }
        tx.commit()?;
    }

    Ok(CardAckResult {
        ack_within_3s: true,
        patch_via_open_message_id,
        callback_update_count: new_count,
        toast,
        updated_card,
    })
}

fn append_remark_marker(existing: &str, marker: &str) -> String {
    if existing.contains(marker) {
        return existing.to_owned();
    }
    if existing.trim().is_empty() {
        marker.to_owned()
    } else {
        format!("{existing}; {marker}")
    }
}

fn can_buyer_confirm_clear_manual_amount(job: &InvoiceJobRow) -> bool {
    job.amount_cents.is_some()
        && matches!(job.doc_kind.as_str(), "xml" | "pdf_text")
        && job.currency.eq_ignore_ascii_case("CNY")
}

fn rollback_moved_file(moved_path: &Path, orig_path: &Path) {
    if !moved_path.exists() || orig_path.exists() {
        return;
    }
    if let Some(parent) = orig_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::rename(moved_path, orig_path).is_err() && fs::copy(moved_path, orig_path).is_ok() {
        let _ = fs::remove_file(moved_path);
    }
}

pub async fn apply_card_classification(
    ctx: &TaskContext,
    store: &mut Store,
    payload: &CardCallbackPayload,
) -> Result<InvoiceJobRow, CoreError> {
    let effective_dry = effective_dry_run(ctx);
    // Acquire invoice_card.lock BEFORE reading live_job in live mode for BOTH Draft and
    // FinalClassify to prevent TOCTOU lost-update races across concurrent callbacks.
    let card_lock = if !effective_dry {
        Some(FlockGuard::acquire(
            &ctx.assistant_home.join("locks/invoice_card.lock"),
            false,
        )?)
    } else {
        None
    };

    let (action_kind, job_opt) =
        validate_callback_auth_and_job(store, &ctx.config, payload, !effective_dry)?;
    let live_job = match (action_kind, job_opt) {
        (CallbackActionKind::Batch(_), _) => {
            return Err(CoreError::InvalidInput(
                "batch action is not supported by apply_card_classification".into(),
            ));
        }
        (_, Some(j)) => j,
        (_, None) => {
            return Err(CoreError::NotFound(format!(
                "invoice_job {} not found",
                payload.job_id
            )));
        }
    };

    let replay_key = callback_replay_key(payload, action_kind);

    // 1. Draft update actions: update ONLY draft fields; NEVER move files, change status, or touch Excel.
    if let CallbackActionKind::Draft(draft_action) = action_kind {
        if effective_dry {
            let mut updated_draft = live_job;
            apply_draft_fields_in_memory(&mut updated_draft, draft_action, payload)?;
            return Ok(updated_draft);
        }

        let now = Utc::now().to_rfc3339();
        {
            let tx = store.immediate_transaction()?;
            if let Some(ref key) = replay_key {
                let seen: Option<String> = tx
                    .query_row("SELECT v FROM runtime_kv WHERE k = ?1", params![key], |r| {
                        r.get(0)
                    })
                    .optional()?;
                if seen.is_some() {
                    return Err(CoreError::InvalidInput(format!(
                        "replayed card callback rejected ({key})"
                    )));
                }
                tx.execute(
                    "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)",
                    params![key, live_job.id.to_string(), now],
                )?;
            }
            let mut tx_job: InvoiceJobRow = tx
                .query_row(
                    "SELECT id, source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                            source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                            expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                            seller_name, seller_tax_id, item_content, amount_cents, currency,
                            has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                            excel_writeback_status, status, approval_instance_code, card_message_id
                     FROM invoice_jobs WHERE id = ?1",
                    params![live_job.id],
                    map_invoice_row,
                )
                .optional()?
                .ok_or_else(|| {
                    CoreError::NotFound(format!("invoice_job {} not found", live_job.id))
                })?;
            if tx_job.status != "card_sent" {
                return Err(CoreError::InvalidInput(format!(
                    "invoice_job {} left card_sent state concurrently",
                    live_job.id
                )));
            }
            apply_draft_fields_in_memory(&mut tx_job, draft_action, payload)?;
            let updated = tx.execute(
                "UPDATE invoice_jobs
                 SET expense_type = ?1,
                     expense_content = ?2,
                     payment_method = ?3,
                     target_folder = ?4,
                     item_content = ?5,
                     amount_cents = ?6,
                     needs_manual_amount = ?7,
                     remarks = ?8,
                     updated_at = ?9
                 WHERE id = ?10 AND status = 'card_sent'",
                params![
                    tx_job.expense_type,
                    tx_job.expense_content,
                    tx_job.payment_method,
                    tx_job.target_folder,
                    tx_job.item_content,
                    tx_job.amount_cents,
                    i32::from(tx_job.needs_manual_amount),
                    tx_job.remarks,
                    now,
                    live_job.id,
                ],
            )?;
            if updated == 0 {
                return Err(CoreError::InvalidInput(format!(
                    "invoice_job {} left card_sent state concurrently",
                    live_job.id
                )));
            }
            tx.commit()?;
        }

        return get_invoice_job(store, live_job.id)?
            .ok_or_else(|| CoreError::Internal("updated invoice_job vanished".into()));
    }

    // 2. Final classification actions (`classify_real` / `classify_offset` / `classify_ignore` / `classify`).
    let implied_mode = match action_kind {
        CallbackActionKind::FinalClassify(m) => m,
        _ => None,
    };
    let mode = match (implied_mode, payload.reimburse_mode.as_deref()) {
        (Some(imp), Some(explicit)) if explicit != imp => {
            return Err(CoreError::InvalidInput(format!(
                "action '{}' conflicts with reimburse_mode '{explicit}'",
                payload.action
            )));
        }
        (Some(imp), _) => imp,
        (None, Some(explicit)) => explicit,
        (None, None) => {
            return Err(CoreError::InvalidInput(
                "final classification requires reimburse_mode".into(),
            ));
        }
    };
    if !matches!(mode, "real" | "offset" | "ignore") {
        return Err(CoreError::InvalidInput(format!(
            "invalid reimburse_mode: {mode}"
        )));
    }

    // All merged fields, gates, and target folder are derived strictly from the post-lock live_job.
    let expense_type = payload
        .expense_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| live_job.expense_type.clone());
    let expense_content = payload
        .expense_content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| live_job.expense_content.clone());
    let payment_method = payload
        .payment_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| live_job.payment_method.clone());
    let item_content = payload
        .item_content
        .as_deref()
        .map(|s| redact(s).text)
        .unwrap_or_else(|| live_job.item_content.clone());
    let amount_cents = payload.manual_amount_cents.or(live_job.amount_cents);
    let mut remarks = live_job.remarks.clone();
    let mut needs_manual_amount = if payload.manual_amount_cents.is_some() {
        false
    } else {
        live_job.needs_manual_amount
    };
    if payload.confirm_buyer_mismatch {
        remarks = append_remark_marker(&remarks, "[buyer_confirmed]");
        if can_buyer_confirm_clear_manual_amount(&live_job) {
            needs_manual_amount = false;
        }
    }

    // Hard gates before moving files or writing Excel for reimbursable classifications.
    if mode != "ignore" {
        if amount_cents.is_none() || needs_manual_amount {
            return Err(CoreError::InvalidInput(
                "manual amount confirmation required before archiving to Excel".into(),
            ));
        }
        let icfg = &ctx.config.channels.invoice;
        if live_job.has_invoice
            && !buyer_matches_expected_with_uscc(
                &live_job.buyer_name,
                &live_job.buyer_tax_id,
                &icfg.expected_buyer_name,
                &icfg.expected_buyer_tax_id,
            )
            && !remarks.contains("[buyer_confirmed]")
        {
            return Err(CoreError::InvalidInput(
                "buyer mismatch requires explicit confirmation before archiving to Excel".into(),
            ));
        }
    }

    let effective_offset_subkind = payload.offset_subkind.as_deref().or_else(|| {
        let draft_folder = live_job.target_folder.trim();
        if draft_folder.is_empty() {
            None
        } else {
            Some(draft_folder)
        }
    });
    let sub_folder = target_folder_for(mode, live_job.has_invoice, effective_offset_subkind);
    let raw_root =
        resolve_path_template(&ctx.config.channels.invoice.root_dir, &ctx.assistant_home);
    let root_dir = validate_invoice_root_dir(&raw_root)?;
    let live_src_path = PathBuf::from(&live_job.file_path);

    if effective_dry {
        let planned_path = root_dir.join(sub_folder).join(
            live_src_path
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("unknown")),
        );
        let mut preview = live_job;
        preview.reimburse_mode = Some(mode.to_owned());
        preview.expense_type = expense_type;
        preview.expense_content = expense_content;
        preview.payment_method = payment_method;
        preview.target_folder = sub_folder.to_owned();
        preview.file_path = planned_path.display().to_string();
        preview.item_content = item_content;
        preview.amount_cents = amount_cents;
        preview.needs_manual_amount = needs_manual_amount;
        preview.remarks = remarks;
        preview.status = if mode == "ignore" {
            "ignored".into()
        } else {
            "archived_excel".into()
        };
        return Ok(preview);
    }

    ensure_invoice_folders(&root_dir)?;
    let mut moved_from_src = false;
    let moved_path = if live_src_path.exists() {
        let dst = move_collision_safe(
            &live_src_path,
            &root_dir.join(sub_folder),
            &live_job.source_sha256,
        )?;
        moved_from_src = dst != live_src_path;
        dst
    } else {
        root_dir.join(sub_folder).join(
            live_src_path
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("unknown")),
        )
    };
    let now = Utc::now().to_rfc3339();
    // Stay in `classified_pending` with `excel_writeback_status = 'deferred_locked'` until
    // Excel writeback commits so a crash before Excel sync is always recovered by retry.
    let initial_status = if mode == "ignore" {
        "ignored"
    } else {
        "classified_pending"
    };
    let initial_wb_status = if mode == "ignore" {
        "pending"
    } else {
        "deferred_locked"
    };

    let db_res: Result<(), CoreError> = (|| {
        let tx = store.immediate_transaction()?;
        if let Some(ref key) = replay_key {
            let seen: Option<String> = tx
                .query_row("SELECT v FROM runtime_kv WHERE k = ?1", params![key], |r| {
                    r.get(0)
                })
                .optional()?;
            if seen.is_some() {
                return Err(CoreError::InvalidInput(format!(
                    "replayed card callback rejected ({key})"
                )));
            }
            tx.execute(
                "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)",
                params![key, live_job.id.to_string(), now],
            )?;
        }
        let updated = tx.execute(
            "UPDATE invoice_jobs
             SET reimburse_mode = ?1,
                 expense_type = ?2,
                 expense_content = ?3,
                 payment_method = ?4,
                 target_folder = ?5,
                 file_path = ?6,
                 item_content = ?7,
                 amount_cents = ?8,
                 needs_manual_amount = ?9,
                 remarks = ?10,
                 status = ?11,
                 excel_writeback_status = ?12,
                 error_msg = '',
                 updated_at = ?13
             WHERE id = ?14 AND status = 'card_sent'",
            params![
                mode,
                expense_type,
                expense_content,
                payment_method,
                sub_folder,
                moved_path.display().to_string(),
                item_content,
                amount_cents,
                i32::from(needs_manual_amount),
                remarks,
                initial_status,
                initial_wb_status,
                now,
                live_job.id,
            ],
        )?;
        if updated == 0 {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {} left card_sent state concurrently",
                live_job.id
            )));
        }
        tx.commit()?;
        Ok(())
    })();

    if let Err(err) = db_res {
        if moved_from_src {
            rollback_moved_file(&moved_path, &live_src_path);
        }
        return Err(err);
    }

    // Release invoice_card.lock before acquiring excel.lock / running Python subprocess.
    drop(card_lock);

    if mode != "ignore" {
        let updated_job = get_invoice_job(store, live_job.id)?
            .ok_or_else(|| CoreError::Internal("updated invoice_job vanished".into()))?;
        let rec = build_excel_append_record(&updated_job, "archived_excel");
        match sync_excel_with_lock(ctx, store, "append", &[live_job.id], &rec).await {
            Ok(res) if !res.deferred_locked => {
                let done_now = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "UPDATE invoice_jobs
                     SET status = 'archived_excel', error_msg = '', updated_at = ?1
                     WHERE id = ?2 AND status = 'classified_pending'",
                    params![done_now, live_job.id],
                )?;
                tx.commit()?;
            }
            Ok(_) => {
                // Workbook locked: status intentionally stays `classified_pending` with
                // `excel_writeback_status = 'deferred_locked'` until retry_pending_excel_writebacks succeeds.
            }
            Err(err) => {
                let red_err = redact(&err.to_string()).text;
                let err_now = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "UPDATE invoice_jobs
                     SET excel_writeback_status = 'deferred_locked',
                         error_msg = ?1,
                         updated_at = ?2
                     WHERE id = ?3",
                    params![red_err, err_now, live_job.id],
                )?;
                tx.commit()?;
                return Err(err);
            }
        }
    }

    get_invoice_job(store, live_job.id)?
        .ok_or_else(|| CoreError::Internal("updated invoice_job vanished".into()))
}

pub fn capture_dm_receipt_description(
    ctx: &TaskContext,
    store: &mut Store,
    sender_open_id: &str,
    text: &str,
    reply_to_message_id: Option<&str>,
) -> Result<Option<i64>, CoreError> {
    let expected_uid = ctx.config.channels.feishu.user_open_id.trim();
    if expected_uid.is_empty() || sender_open_id.trim() != expected_uid {
        return Err(CoreError::InvalidInput(
            "unauthorized DM sender for receipt description".into(),
        ));
    }
    let clean_text = redact(text.trim()).text;
    if clean_text.is_empty() {
        return Ok(None);
    }

    let job_id: Option<i64> = if let Some(msg_id) = reply_to_message_id.filter(|s| !s.is_empty()) {
        store
            .connection()
            .query_row(
                "SELECT id FROM invoice_jobs WHERE card_message_id = ?1 AND has_invoice = 0 LIMIT 1",
                params![msg_id],
                |r| r.get(0),
            )
            .optional()?
    } else {
        None
    };

    let target_id = match job_id {
        Some(id) => Some(id),
        None => store
            .connection()
            .query_row(
                "SELECT id FROM invoice_jobs
                 WHERE has_invoice = 0 AND status IN ('classified_pending', 'card_sent')
                 ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?,
    };

    if !effective_dry_run(ctx) {
        if let Some(id) = target_id {
            let now = Utc::now().to_rfc3339();
            store.connection_mut().execute(
                "UPDATE invoice_jobs SET item_content = ?1, updated_at = ?2 WHERE id = ?3",
                params![clean_text, now, id],
            )?;
        }
    }
    Ok(target_id)
}

fn cents_to_json_number(cents: i64) -> serde_json::Number {
    let abs = cents.unsigned_abs();
    let whole = abs / 100;
    let frac = abs % 100;
    let s = if cents < 0 {
        format!("-{whole}.{frac:02}")
    } else {
        format!("{whole}.{frac:02}")
    };
    serde_json::from_str::<serde_json::Number>(&s)
        .unwrap_or_else(|_| serde_json::Number::from(whole))
}

fn format_rfc3339_date(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidInput("empty invoice_date".into()));
    }
    if DateTime::parse_from_rfc3339(trimmed).is_ok() {
        return Ok(trimmed.to_owned());
    }
    let normalized = normalize_invoice_date(trimmed);
    let date = NaiveDate::parse_from_str(&normalized, "%Y-%m-%d").map_err(|_| {
        CoreError::InvalidInput(format!("invalid invoice_date format: '{trimmed}'"))
    })?;
    Ok(format!("{}T00:00:00+08:00", date.format("%Y-%m-%d")))
}

pub fn batch_id_to_uuid(batch_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"local-ai-workbench:approval-batch:");
    hasher.update(batch_id.as_bytes());
    let digest = hasher.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    // Set RFC 4122 UUID version 5 and variant bits deterministically.
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3],
        b[4], b[5],
        b[6], b[7],
        b[8], b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn make_batch_id(mode: &str, part: usize, job_ids: &[i64]) -> String {
    let mut sorted = job_ids.to_vec();
    sorted.sort_unstable();
    let ids_joined = sorted
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let ts = Utc::now().format("%Y%m%d%H%M%S");
    let seq = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let hash = sha256_hex(format!("{mode}:{part}:{ids_joined}:{ts}:{seq}").as_bytes());
    let hash8 = &hash[..8];
    format!("batch_{mode}_{ts}_{part}_{hash8}")
}

pub fn build_approval_batches(
    store: &Store,
    config: &Config,
) -> Result<Vec<ApprovalBatch>, CoreError> {
    build_approval_batches_with_options(store, config, false)
}

pub fn build_approval_batches_with_options(
    store: &Store,
    config: &Config,
    allow_heterogeneous_merge: bool,
) -> Result<Vec<ApprovalBatch>, CoreError> {
    let mut stmt = store.connection().prepare(
        "SELECT id, source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                seller_name, seller_tax_id, item_content, amount_cents, currency,
                has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                excel_writeback_status, status, approval_instance_code, card_message_id
         FROM invoice_jobs
         WHERE status = 'archived_excel'
           AND reimburse_mode IN ('real', 'offset')
           AND doc_kind != 'etc_trans'
           AND needs_manual_amount = 0
         ORDER BY id ASC",
    )?;
    let jobs = stmt
        .query_map([], map_invoice_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut etc_trans_by_group: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    {
        let mut trans_stmt = store.connection().prepare(
            "SELECT etc_group_id, file_path
             FROM invoice_jobs
             WHERE doc_kind = 'etc_trans' AND etc_group_id != ''
             ORDER BY id ASC",
        )?;
        let rows = trans_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (gid, fp) in rows {
            let p = PathBuf::from(fp);
            if p.exists() {
                etc_trans_by_group.entry(gid).or_default().push(p);
            }
        }
    }

    let expected_buyer = config.channels.invoice.expected_buyer_name.trim();
    let expected_tax_id = config.channels.invoice.expected_buyer_tax_id.trim();

    // D2 grouping:
    // - default: strict (reimburse_mode, currency, expense_type, expense_content)
    // - explicit heterogeneous merge: (reimburse_mode, currency), overriding mixed categories to
    //   expense_type="其他", expense_content="其他（多笔或补票）".
    type GroupKey = (String, String, String, String);
    let mut grouped: BTreeMap<GroupKey, Vec<InvoiceJobRow>> = BTreeMap::new();

    for job in jobs {
        let Some(mode) = job.reimburse_mode.as_deref() else {
            continue;
        };
        if !matches!(mode, "real" | "offset") {
            continue;
        }
        let currency = job.currency.trim().to_ascii_uppercase();
        let inv_date = job.invoice_date.trim();
        let exp_type = job.expense_type.trim();
        let exp_content = job.expense_content.trim();
        let pay_method = job.payment_method.trim();
        let item_content = job.item_content.trim();
        if currency.is_empty()
            || inv_date.is_empty()
            || exp_type.is_empty()
            || exp_content.is_empty()
            || pay_method.is_empty()
            || item_content.is_empty()
            || job.amount_cents.is_none()
        {
            continue;
        }
        if job.has_invoice
            && !buyer_matches_expected_with_uscc(
                &job.buyer_name,
                &job.buyer_tax_id,
                expected_buyer,
                expected_tax_id,
            )
            && !job.remarks.contains("[buyer_confirmed]")
        {
            continue;
        }

        let key = if allow_heterogeneous_merge {
            (mode.to_owned(), currency, String::new(), String::new())
        } else {
            (
                mode.to_owned(),
                currency,
                exp_type.to_owned(),
                exp_content.to_owned(),
            )
        };
        grouped.entry(key).or_default().push(job);
    }

    let mut batches = Vec::new();
    for ((mode, currency, key_exp_type, key_exp_content), group_jobs) in grouped {
        let (batch_exp_type, batch_exp_content) = if allow_heterogeneous_merge {
            let distinct_cats: HashSet<(&str, &str)> = group_jobs
                .iter()
                .map(|j| (j.expense_type.trim(), j.expense_content.trim()))
                .collect();
            if distinct_cats.len() == 1 {
                if let Some((et, ec)) = distinct_cats.into_iter().next() {
                    (et.to_owned(), ec.to_owned())
                } else {
                    ("其他".to_owned(), "其他（多笔或补票）".to_owned())
                }
            } else {
                ("其他".to_owned(), "其他（多笔或补票）".to_owned())
            }
        } else {
            (key_exp_type, key_exp_content)
        };

        let mut current_ids = Vec::new();
        let mut current_paths: Vec<PathBuf> = Vec::new();
        let mut current_path_set: HashSet<PathBuf> = HashSet::new();
        let mut current_bytes = 0usize;
        let mut current_cents = 0i64;
        let mut part = 1usize;

        for job in group_jobs {
            let p = PathBuf::from(&job.file_path);
            let Ok(meta) = fs::metadata(&p) else {
                continue;
            };
            let mut standalone_files: Vec<(PathBuf, usize)> = Vec::new();
            let mut standalone_bytes = meta.len() as usize;
            standalone_files.push((p, standalone_bytes));

            if !job.etc_group_id.trim().is_empty() {
                if let Some(trans_paths) = etc_trans_by_group.get(&job.etc_group_id) {
                    for tp in trans_paths {
                        if !standalone_files.iter().any(|(existing, _)| existing == tp) {
                            if let Ok(tmeta) = fs::metadata(tp) {
                                let tsize = tmeta.len() as usize;
                                standalone_bytes = standalone_bytes.saturating_add(tsize);
                                standalone_files.push((tp.clone(), tsize));
                            }
                        }
                    }
                }
            }

            if standalone_bytes > MAX_ATTACHMENT_BYTES {
                return Err(CoreError::InvalidInput(format!(
                    "attachment(s) for invoice_job {} exceed 30 MiB limit",
                    job.id
                )));
            }

            let delta_bytes: usize = standalone_files
                .iter()
                .filter(|(fp, _)| !current_path_set.contains(fp))
                .map(|(_, sz)| *sz)
                .fold(0usize, usize::saturating_add);

            if !current_ids.is_empty()
                && current_bytes.saturating_add(delta_bytes) > MAX_ATTACHMENT_BYTES
            {
                let ids = std::mem::take(&mut current_ids);
                let batch_id = make_batch_id(&mode, part, &ids);
                batches.push(ApprovalBatch {
                    batch_id,
                    reimburse_mode: mode.clone(),
                    currency: currency.clone(),
                    expense_type: batch_exp_type.clone(),
                    expense_content: batch_exp_content.clone(),
                    job_ids: ids,
                    total_amount_cents: current_cents,
                    attachment_paths: std::mem::take(&mut current_paths),
                    total_attachment_bytes: current_bytes,
                });
                current_path_set.clear();
                part += 1;
                current_bytes = 0;
                current_cents = 0;
            }

            current_ids.push(job.id);
            for (fp, fsize) in standalone_files {
                if current_path_set.insert(fp.clone()) {
                    current_paths.push(fp);
                    current_bytes = current_bytes.saturating_add(fsize);
                }
            }
            current_cents = current_cents.saturating_add(job.amount_cents.unwrap_or(0));
        }

        if !current_ids.is_empty() {
            let batch_id = make_batch_id(&mode, part, &current_ids);
            batches.push(ApprovalBatch {
                batch_id,
                reimburse_mode: mode,
                currency,
                expense_type: batch_exp_type,
                expense_content: batch_exp_content,
                job_ids: current_ids,
                total_amount_cents: current_cents,
                attachment_paths: current_paths,
                total_attachment_bytes: current_bytes,
            });
        }
    }

    Ok(batches)
}

fn default_radio_widget_type() -> String {
    "radioV2".into()
}

fn default_attachment_widget_type() -> String {
    "attachmentV2".into()
}

fn default_input_widget_type() -> String {
    "input".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApprovalFormSchema {
    pub fetched_at: String,
    pub expense_type_widget_id: String,
    #[serde(default = "default_radio_widget_type")]
    pub expense_type_widget_type: String,
    pub expense_content_widget_id: String,
    #[serde(default = "default_radio_widget_type")]
    pub expense_content_widget_type: String,
    pub summary_widget_id: String,
    pub details_widget_id: String,
    pub attachment_widget_id: String,
    #[serde(default = "default_attachment_widget_type")]
    pub attachment_widget_type: String,
    pub detail_date_widget_id: String,
    pub detail_payment_widget_id: String,
    #[serde(default = "default_radio_widget_type")]
    pub detail_payment_widget_type: String,
    pub detail_amount_widget_id: String,
    pub detail_content_widget_id: String,
    #[serde(default = "default_input_widget_type")]
    pub detail_content_widget_type: String,
    pub detail_has_invoice_widget_id: String,
    #[serde(default = "default_radio_widget_type")]
    pub detail_has_invoice_widget_type: String,
    pub widget_options: BTreeMap<String, BTreeMap<String, String>>,
}

fn check_lark_cli_ok(parsed: &serde_json::Value, context: &str) -> Result<(), CoreError> {
    if parsed.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let msg = parsed
            .get("error")
            .or_else(|| parsed.get("msg"))
            .map(|v| v.to_string())
            .unwrap_or_else(|| "ok=false".into());
        return Err(CoreError::Proc(format!(
            "{context} returned ok=false: {}",
            redact(&msg).text
        )));
    }
    if let Some(code) = parsed.get("code").and_then(|v| v.as_i64()) {
        if code != 0 {
            let msg = parsed
                .get("msg")
                .and_then(|v| v.as_str())
                .unwrap_or("non-zero code");
            return Err(CoreError::Proc(format!(
                "{context} failed (code={code}): {}",
                redact(msg).text
            )));
        }
    }
    Ok(())
}

fn extract_radio_options(widget: &serde_json::Value) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let arr = widget
        .get("option")
        .or_else(|| widget.get("options"))
        .and_then(|v| v.as_array());
    if let Some(items) = arr {
        for opt in items {
            let val = opt
                .get("value")
                .or_else(|| opt.get("id"))
                .or_else(|| opt.get("key"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let txt = opt
                .get("text")
                .or_else(|| opt.get("label"))
                .or_else(|| opt.get("name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let (Some(v), Some(t)) = (val, txt) {
                map.insert(t.to_owned(), v.to_owned());
            }
        }
    }
    map
}

fn parse_approval_form_schema(
    resp: &serde_json::Value,
    cfg: &Config,
    fetched_at: &str,
) -> Result<ApprovalFormSchema, CoreError> {
    check_lark_cli_ok(resp, "lark-cli approval approvals get")?;
    let data = resp.get("data").unwrap_or(resp);
    if data
        .get("is_external")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(CoreError::InvalidInput(
            "external approval definitions cannot be submitted via native instances create".into(),
        ));
    }
    let form_val = data.get("form").ok_or_else(|| {
        CoreError::Proc("approval approvals get response missing data.form".into())
    })?;
    let widgets: Vec<serde_json::Value> = match form_val {
        serde_json::Value::String(s) => serde_json::from_str(s).map_err(|e| {
            CoreError::Proc(format!(
                "failed to parse approval data.form JSON string: {e}"
            ))
        })?,
        serde_json::Value::Array(arr) => arr.clone(),
        _ => {
            return Err(CoreError::Proc(
                "approval data.form must be JSON array or JSON array string".into(),
            ));
        }
    };

    let wcfg = &cfg.channels.invoice.widgets;
    let mut schema = ApprovalFormSchema {
        fetched_at: fetched_at.to_owned(),
        ..Default::default()
    };

    for w in &widgets {
        let wid = w
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if wid.is_empty() {
            continue;
        }
        let wtype = w.get("type").and_then(|v| v.as_str()).unwrap_or("").trim();
        let wname = w.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();

        if matches!(wtype, "radioV2" | "radio") {
            let opts = extract_radio_options(w);
            if !opts.is_empty() {
                schema.widget_options.insert(wid.clone(), opts);
            }
            if !wcfg.expense_type.trim().is_empty() && wid == wcfg.expense_type.trim() {
                schema.expense_type_widget_id = wid.clone();
                schema.expense_type_widget_type = wtype.to_owned();
            } else if !wcfg.expense_content.trim().is_empty() && wid == wcfg.expense_content.trim()
            {
                schema.expense_content_widget_id = wid.clone();
                schema.expense_content_widget_type = wtype.to_owned();
            } else if schema.expense_type_widget_id.is_empty() && wname.contains("费用类型") {
                schema.expense_type_widget_id = wid.clone();
                schema.expense_type_widget_type = wtype.to_owned();
            } else if schema.expense_content_widget_id.is_empty() && wname.contains("费用内容")
            {
                schema.expense_content_widget_id = wid.clone();
                schema.expense_content_widget_type = wtype.to_owned();
            }
        } else if wtype == "formula" {
            if (!wcfg.summary.trim().is_empty() && wid == wcfg.summary.trim())
                || schema.summary_widget_id.is_empty()
            {
                schema.summary_widget_id = wid.clone();
            }
        } else if matches!(wtype, "attachmentV2" | "attachment") {
            if (!wcfg.attachment.trim().is_empty() && wid == wcfg.attachment.trim())
                || schema.attachment_widget_id.is_empty()
            {
                schema.attachment_widget_id = wid.clone();
                schema.attachment_widget_type = wtype.to_owned();
            }
        } else if wtype == "fieldList" {
            let configured_details = wcfg.details.trim();
            let should_parse_details = if !configured_details.is_empty() {
                wid == configured_details
            } else {
                schema.details_widget_id.is_empty()
            };
            if should_parse_details {
                schema.details_widget_id = wid.clone();
                schema.detail_date_widget_id.clear();
                schema.detail_payment_widget_id.clear();
                schema.detail_payment_widget_type.clear();
                schema.detail_amount_widget_id.clear();
                schema.detail_content_widget_id.clear();
                schema.detail_content_widget_type.clear();
                schema.detail_has_invoice_widget_id.clear();
                schema.detail_has_invoice_widget_type.clear();
                if let Some(children) = w.get("children").and_then(|v| v.as_array()) {
                    for ch in children {
                        let cid = ch
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_owned();
                        if cid.is_empty() {
                            continue;
                        }
                        let ctype = ch.get("type").and_then(|v| v.as_str()).unwrap_or("").trim();
                        let cname = ch.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
                        match ctype {
                            "date" if schema.detail_date_widget_id.is_empty() => {
                                schema.detail_date_widget_id = cid;
                            }
                            "amount" if schema.detail_amount_widget_id.is_empty() => {
                                schema.detail_amount_widget_id = cid;
                            }
                            "input" | "textarea" if schema.detail_content_widget_id.is_empty() => {
                                schema.detail_content_widget_id = cid;
                                schema.detail_content_widget_type = ctype.to_owned();
                            }
                            "radioV2" | "radio" => {
                                let opts = extract_radio_options(ch);
                                let is_payment = cname.contains("付款")
                                    || opts.contains_key("对公支付")
                                    || opts.contains_key("汇款")
                                    || opts.contains_key("微信/支付宝");
                                let is_invoice = cname.contains("发票")
                                    || opts.contains_key("有发票")
                                    || opts.contains_key("无发票");
                                if !opts.is_empty() {
                                    schema.widget_options.insert(cid.clone(), opts);
                                }
                                if is_payment && schema.detail_payment_widget_id.is_empty() {
                                    schema.detail_payment_widget_id = cid;
                                    schema.detail_payment_widget_type = ctype.to_owned();
                                } else if is_invoice
                                    && schema.detail_has_invoice_widget_id.is_empty()
                                {
                                    schema.detail_has_invoice_widget_id = cid;
                                    schema.detail_has_invoice_widget_type = ctype.to_owned();
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    if schema.expense_type_widget_id.is_empty()
        || schema.expense_content_widget_id.is_empty()
        || schema.details_widget_id.is_empty()
        || schema.attachment_widget_id.is_empty()
        || schema.detail_date_widget_id.is_empty()
        || schema.detail_payment_widget_id.is_empty()
        || schema.detail_amount_widget_id.is_empty()
        || schema.detail_content_widget_id.is_empty()
    {
        return Err(CoreError::InvalidInput(
            "approval form definition missing required reimbursement widgets (fail-closed)".into(),
        ));
    }

    Ok(schema)
}

fn schema_satisfies_lookups(
    schema: &ApprovalFormSchema,
    expense_type: &str,
    expense_content: &str,
    payment_methods: &[&str],
    has_invoice_labels: &[&str],
) -> bool {
    let has_opt = |widget_id: &str, label: &str| -> bool {
        schema
            .widget_options
            .get(widget_id)
            .and_then(|m| m.get(label))
            .is_some_and(|v| !v.is_empty())
    };
    if !has_opt(&schema.expense_type_widget_id, expense_type)
        || !has_opt(&schema.expense_content_widget_id, expense_content)
    {
        return false;
    }
    if !payment_methods
        .iter()
        .all(|pm| has_opt(&schema.detail_payment_widget_id, pm))
    {
        return false;
    }
    if !schema.detail_has_invoice_widget_id.is_empty()
        && !has_invoice_labels
            .iter()
            .all(|lbl| has_opt(&schema.detail_has_invoice_widget_id, lbl))
    {
        return false;
    }
    true
}

pub async fn resolve_approval_option_map(
    ctx: &TaskContext,
    store: &mut Store,
    expense_type: &str,
    expense_content: &str,
    payment_methods: &[&str],
    has_invoice_labels: &[&str],
) -> Result<ApprovalFormSchema, CoreError> {
    let approval_code = ctx.config.channels.invoice.approval_code.trim();
    if approval_code.is_empty() {
        return Err(CoreError::ConfigInvalid(
            "invoice.approval_code is empty".into(),
        ));
    }
    let cache_key = format!("approval_form_schema:{approval_code}");
    if let Some(raw_cached) = store.get_kv(&cache_key)? {
        if let Ok(cached) = serde_json::from_str::<ApprovalFormSchema>(&raw_cached) {
            let fresh = DateTime::parse_from_rfc3339(&cached.fetched_at)
                .map(|dt| {
                    ctx.now.signed_duration_since(dt.with_timezone(&Local))
                        < chrono::Duration::hours(APPROVAL_SCHEMA_CACHE_TTL_HOURS)
                })
                .unwrap_or(false);
            if fresh
                && schema_satisfies_lookups(
                    &cached,
                    expense_type,
                    expense_content,
                    payment_methods,
                    has_invoice_labels,
                )
            {
                return Ok(cached);
            }
        }
    }

    let lark_bin = resolve_executable_bin(
        &ctx.config.channels.integrations.lark_cli_bin,
        &ctx.assistant_home,
    );
    let out = run_command(ProcRequest {
        program: &lark_bin,
        args: &[
            "approval",
            "approvals",
            "get",
            "--approval-code",
            approval_code,
            "--as",
            "user",
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(30),
        max_output_bytes: 2 * 1024 * 1024,
    })
    .await?;

    if out.timed_out || out.exit_code != 0 {
        let err_txt = String::from_utf8_lossy(&out.stderr);
        return Err(CoreError::Proc(format!(
            "lark-cli approval approvals get failed (exit={}, timed_out={}): {}",
            out.exit_code,
            out.timed_out,
            redact(&err_txt).text
        )));
    }
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Proc(format!("invalid approval approvals get JSON: {e}")))?;
    let schema = parse_approval_form_schema(&parsed, &ctx.config, &ctx.now.to_rfc3339())?;

    let serialized = serde_json::to_string(&schema)?;
    store.set_kv(&cache_key, &serialized)?;

    if !schema_satisfies_lookups(
        &schema,
        expense_type,
        expense_content,
        payment_methods,
        has_invoice_labels,
    ) {
        return Err(CoreError::InvalidInput(format!(
            "approval form schema missing option ID for expense_type='{expense_type}', expense_content='{expense_content}', or detail radio labels"
        )));
    }
    Ok(schema)
}

pub async fn upload_approval_attachment(
    ctx: &TaskContext,
    path: &Path,
) -> Result<String, CoreError> {
    let meta = fs::metadata(path).map_err(|e| {
        CoreError::NotFound(format!(
            "approval attachment missing '{}': {e}",
            path.display()
        ))
    })?;
    if meta.len() as usize > MAX_ATTACHMENT_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "approval attachment exceeds 30 MiB cap: {}",
            path.display()
        )));
    }
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CoreError::InvalidInput("approval attachment missing filename".into()))?;

    // shortcut: live Feishu approval upload host (/open-apis vs www.feishu.cn) to be verified in hands-on acceptance
    let lark_bin = resolve_executable_bin(
        &ctx.config.channels.integrations.lark_cli_bin,
        &ctx.assistant_home,
    );
    let file_arg = format!("content={}", path.display());
    let data_arg = serde_json::json!({
        "name": filename,
        "type": "attachment"
    })
    .to_string();

    let out = run_command(ProcRequest {
        program: &lark_bin,
        args: &[
            "api",
            "POST",
            "/approval/openapi/v2/file/upload",
            "--as",
            "bot",
            "--file",
            &file_arg,
            "--data",
            &data_arg,
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(60),
        max_output_bytes: 1024 * 1024,
    })
    .await?;

    if out.timed_out || out.exit_code != 0 {
        let err_txt = String::from_utf8_lossy(&out.stderr);
        return Err(CoreError::Proc(format!(
            "approval attachment upload failed (exit={}, timed_out={}): {}",
            out.exit_code,
            out.timed_out,
            redact(&err_txt).text
        )));
    }
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Proc(format!("invalid approval upload JSON: {e}")))?;
    check_lark_cli_ok(&parsed, "approval file upload")?;

    let code = parsed
        .pointer("/data/code")
        .or_else(|| parsed.pointer("/data/file_code"))
        .or_else(|| parsed.get("code").filter(|v| v.is_string()))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| CoreError::Proc("approval file upload response missing data.code".into()))?;
    Ok(code)
}

pub fn mark_batch_pending_submit(
    store: &mut Store,
    batch_id: &str,
    job_ids: &[i64],
) -> Result<(), CoreError> {
    if job_ids.is_empty() {
        return Err(CoreError::InvalidInput("empty batch job_ids".into()));
    }
    let now = Utc::now().to_rfc3339();
    let tx = store.immediate_transaction()?;
    for id in job_ids {
        let updated = tx.execute(
            "UPDATE invoice_jobs
             SET status = 'pending_submit', batch_id = ?1, updated_at = ?2
             WHERE id = ?3 AND status = 'archived_excel'",
            params![batch_id, now, id],
        )?;
        if updated == 0 {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {id} is not in archived_excel state (already pending_submit or submitted)"
            )));
        }
    }
    tx.commit()?;
    Ok(())
}

pub async fn submit_approval_batch(
    ctx: &TaskContext,
    store: &mut Store,
    batch: &ApprovalBatch,
) -> Result<BatchSubmitStatus, CoreError> {
    if batch.total_attachment_bytes > MAX_ATTACHMENT_BYTES || batch.attachment_paths.is_empty() {
        return Err(CoreError::InvalidInput(
            "approval batch attachments missing or exceed 30 MiB".into(),
        ));
    }
    if batch.job_ids.is_empty()
        || batch.currency.trim().is_empty()
        || batch.expense_type.trim().is_empty()
        || batch.expense_content.trim().is_empty()
    {
        return Err(CoreError::InvalidInput(
            "approval batch missing required currency/category/jobs".into(),
        ));
    }

    let icfg = &ctx.config.channels.invoice;
    let approval_code = icfg.approval_code.trim();
    if approval_code.is_empty() {
        return Err(CoreError::ConfigInvalid(
            "invoice.approval_code is empty".into(),
        ));
    }

    let mut jobs = Vec::with_capacity(batch.job_ids.len());
    for id in &batch.job_ids {
        let job = get_invoice_job(store, *id)?.ok_or_else(|| {
            CoreError::NotFound(format!("invoice_job {id} not found for approval batch"))
        })?;
        if job.status != "archived_excel" {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {id} status '{}' is not archived_excel",
                job.status
            )));
        }
        if job.reimburse_mode.as_deref() != Some(batch.reimburse_mode.as_str()) {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {id} reimburse_mode does not match batch '{}'",
                batch.reimburse_mode
            )));
        }
        if !job
            .currency
            .trim()
            .eq_ignore_ascii_case(batch.currency.trim())
        {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {id} currency '{}' does not match batch '{}'",
                job.currency, batch.currency
            )));
        }
        if job.needs_manual_amount || job.amount_cents.is_none() {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {id} requires manual amount confirmation before approval submission"
            )));
        }
        if job.has_invoice
            && !buyer_matches_expected_with_uscc(
                &job.buyer_name,
                &job.buyer_tax_id,
                &icfg.expected_buyer_name,
                &icfg.expected_buyer_tax_id,
            )
            && !job.remarks.contains("[buyer_confirmed]")
        {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {id} buyer mismatch is unconfirmed"
            )));
        }
        let _ = format_rfc3339_date(&job.invoice_date)?;
        if job.payment_method.trim().is_empty() || job.item_content.trim().is_empty() {
            return Err(CoreError::InvalidInput(format!(
                "invoice_job {id} missing payment_method or item_content"
            )));
        }
        jobs.push(job);
    }

    let computed_total: i64 = jobs.iter().filter_map(|j| j.amount_cents).sum();
    if computed_total != batch.total_amount_cents {
        return Err(CoreError::InvalidInput(format!(
            "approval batch total mismatch: batch={} vs computed={computed_total}",
            batch.total_amount_cents
        )));
    }

    if effective_dry_run(ctx) {
        return Ok(BatchSubmitStatus::DryRunPreview);
    }

    // Step 1 (fail-closed BEFORE pending_submit): resolve real Feishu radioV2 option IDs.
    let payment_labels: Vec<&str> = jobs.iter().map(|j| j.payment_method.trim()).collect();
    let has_invoice_labels: Vec<&str> = jobs
        .iter()
        .map(|j| {
            if j.has_invoice {
                "有发票"
            } else {
                "无发票"
            }
        })
        .collect();
    let schema = resolve_approval_option_map(
        ctx,
        store,
        batch.expense_type.trim(),
        batch.expense_content.trim(),
        &payment_labels,
        &has_invoice_labels,
    )
    .await?;

    let lookup_opt = |widget_id: &str, label: &str| -> Result<String, CoreError> {
        schema
            .widget_options
            .get(widget_id)
            .and_then(|m| m.get(label))
            .cloned()
            .ok_or_else(|| {
                CoreError::InvalidInput(format!(
                    "missing Feishu radioV2 option ID for widget='{widget_id}' label='{label}'"
                ))
            })
    };

    let exp_type_opt = lookup_opt(&schema.expense_type_widget_id, batch.expense_type.trim())?;
    let exp_content_opt = lookup_opt(
        &schema.expense_content_widget_id,
        batch.expense_content.trim(),
    )?;

    // Step 2 (fail-closed BEFORE pending_submit): upload every attachment and collect file_codes.
    let mut uploaded_codes = Vec::with_capacity(batch.attachment_paths.len());
    for att_path in &batch.attachment_paths {
        let code = upload_approval_attachment(ctx, att_path).await?;
        uploaded_codes.push(code);
    }

    // Step 3: assemble exact Feishu Approval `form` JSON array string preserving schema widget types.
    fn widget_type_or<'a>(v: &'a str, fallback: &'static str) -> &'a str {
        let t = v.trim();
        if t.is_empty() {
            fallback
        } else {
            t
        }
    }
    let exp_type_wtype = widget_type_or(&schema.expense_type_widget_type, "radioV2");
    let exp_content_wtype = widget_type_or(&schema.expense_content_widget_type, "radioV2");
    let att_wtype = widget_type_or(&schema.attachment_widget_type, "attachmentV2");
    let det_pay_wtype = widget_type_or(&schema.detail_payment_widget_type, "radioV2");
    let det_content_wtype = widget_type_or(&schema.detail_content_widget_type, "input");
    let det_inv_wtype = widget_type_or(&schema.detail_has_invoice_widget_type, "radioV2");

    let mut detail_rows: Vec<Vec<serde_json::Value>> = Vec::with_capacity(jobs.len());
    for job in &jobs {
        let date_rfc = format_rfc3339_date(&job.invoice_date)?;
        let pay_opt = lookup_opt(&schema.detail_payment_widget_id, job.payment_method.trim())?;
        let cents = job.amount_cents.ok_or_else(|| {
            CoreError::InvalidInput(format!("invoice_job {} missing amount_cents", job.id))
        })?;
        let item_desc = if job.item_content.contains(&batch.batch_id) {
            job.item_content.clone()
        } else {
            format!("{} [{}]", job.item_content.trim(), batch.batch_id)
        };
        let mut row_widgets = vec![
            serde_json::json!({
                "id": schema.detail_date_widget_id,
                "type": "date",
                "value": date_rfc,
            }),
            serde_json::json!({
                "id": schema.detail_payment_widget_id,
                "type": det_pay_wtype,
                "value": pay_opt,
            }),
            serde_json::json!({
                "id": schema.detail_amount_widget_id,
                "type": "amount",
                "value": cents_to_json_number(cents),
                "currency": job.currency.trim().to_ascii_uppercase(),
            }),
            serde_json::json!({
                "id": schema.detail_content_widget_id,
                "type": det_content_wtype,
                "value": item_desc,
            }),
        ];
        if !schema.detail_has_invoice_widget_id.is_empty() {
            let inv_lbl = if job.has_invoice {
                "有发票"
            } else {
                "无发票"
            };
            let inv_opt = lookup_opt(&schema.detail_has_invoice_widget_id, inv_lbl)?;
            row_widgets.push(serde_json::json!({
                "id": schema.detail_has_invoice_widget_id,
                "type": det_inv_wtype,
                "value": inv_opt,
            }));
        }
        detail_rows.push(row_widgets);
    }

    let mut form_widgets = vec![
        serde_json::json!({
            "id": schema.expense_type_widget_id,
            "type": exp_type_wtype,
            "value": exp_type_opt,
        }),
        serde_json::json!({
            "id": schema.expense_content_widget_id,
            "type": exp_content_wtype,
            "value": exp_content_opt,
        }),
        serde_json::json!({
            "id": schema.details_widget_id,
            "type": "fieldList",
            "value": detail_rows,
        }),
        serde_json::json!({
            "id": schema.attachment_widget_id,
            "type": att_wtype,
            "value": uploaded_codes,
        }),
    ];
    if !schema.summary_widget_id.is_empty() {
        form_widgets.push(serde_json::json!({
            "id": schema.summary_widget_id,
            "type": "formula",
            "value": cents_to_json_number(batch.total_amount_cents),
        }));
    }

    let form_json_str = serde_json::to_string(&form_widgets)?;
    let idempotency_uuid = batch_id_to_uuid(&batch.batch_id);
    let create_data_str = serde_json::json!({
        "approval_code": approval_code,
        "form": form_json_str,
        "uuid": idempotency_uuid,
    })
    .to_string();

    // Step 4 (3-state write boundary): ALWAYS mark pending_submit BEFORE calling Feishu instances create.
    mark_batch_pending_submit(store, &batch.batch_id, &batch.job_ids)?;

    let lark_bin = resolve_executable_bin(
        &ctx.config.channels.integrations.lark_cli_bin,
        &ctx.assistant_home,
    );
    let res = run_command(ProcRequest {
        program: &lark_bin,
        args: &[
            "approval",
            "instances",
            "create",
            "--data",
            &create_data_str,
            "--as",
            "user",
            "--yes",
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(30),
        max_output_bytes: 1024 * 1024,
    })
    .await;

    let out = match res {
        Ok(o) => o,
        Err(e) => {
            return Ok(BatchSubmitStatus::PendingSubmitUncertain {
                reason: redact(&e.to_string()).text,
            });
        }
    };

    if out.timed_out || out.exit_code != 0 {
        return Ok(BatchSubmitStatus::PendingSubmitUncertain {
            reason: format!(
                "lark-cli approval create uncertain (exit={}, timed_out={})",
                out.exit_code, out.timed_out
            ),
        });
    }

    let parsed: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(_) => {
            return Ok(BatchSubmitStatus::PendingSubmitUncertain {
                reason: "invalid JSON from approval instances create".into(),
            });
        }
    };
    if let Err(err) = check_lark_cli_ok(&parsed, "approval instances create") {
        return Ok(BatchSubmitStatus::PendingSubmitUncertain {
            reason: redact(&err.to_string()).text,
        });
    }

    let instance_code = parsed
        .pointer("/data/instance_code")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let Some(code) = instance_code else {
        return Ok(BatchSubmitStatus::PendingSubmitUncertain {
            reason: "missing instance_code in approval response".into(),
        });
    };

    let now = Utc::now().to_rfc3339();
    {
        let tx = store.immediate_transaction()?;
        for id in &batch.job_ids {
            tx.execute(
                "UPDATE invoice_jobs
                 SET status = 'submitted',
                     approval_instance_code = ?1,
                     excel_writeback_status = 'deferred_locked',
                     updated_at = ?2
                 WHERE id = ?3 AND status = 'pending_submit'",
                params![code, now, id],
            )?;
        }
        tx.commit()?;
    }

    // Step 5: backfill Excel with compensation queue + P1 alert on failure (NEVER swallow error).
    let _ =
        backfill_jobs_excel_or_queue_compensation(ctx, store, &batch.job_ids, "submitted", &code)
            .await?;

    Ok(BatchSubmitStatus::Submitted {
        instance_code: code,
    })
}

pub async fn send_batch_submit_card(
    ctx: &TaskContext,
    store: &mut Store,
    batch: &ApprovalBatch,
) -> Result<NotifyOutcome, CoreError> {
    let batch_id = batch.batch_id.trim();
    if batch_id.is_empty() {
        return Err(CoreError::InvalidInput(
            "approval batch missing batch_id".into(),
        ));
    }
    if batch.job_ids.is_empty() {
        return Err(CoreError::InvalidInput(
            "approval batch missing job_ids".into(),
        ));
    }
    if batch.reimburse_mode.trim().is_empty()
        || batch.currency.trim().is_empty()
        || batch.expense_type.trim().is_empty()
        || batch.expense_content.trim().is_empty()
    {
        return Err(CoreError::InvalidInput(
            "approval batch missing required mode/currency/category".into(),
        ));
    }

    let mut detail_lines = Vec::with_capacity(batch.job_ids.len());
    for (idx, job_id) in batch.job_ids.iter().enumerate() {
        let job = get_invoice_job(store, *job_id)?.ok_or_else(|| {
            CoreError::NotFound(format!(
                "invoice_job {job_id} not found for batch submit card"
            ))
        })?;
        let date = if job.invoice_date.trim().is_empty() {
            "未知日期"
        } else {
            job.invoice_date.trim()
        };
        let vendor = if job.seller_name.trim().is_empty() {
            "未知商户"
        } else {
            job.seller_name.trim()
        };
        let content = if job.item_content.trim().is_empty() {
            "未填写用途"
        } else {
            job.item_content.trim()
        };
        let amt = job
            .amount_cents
            .map(format_cents_amount)
            .unwrap_or_else(|| "待确认".into());
        let curr = if job.currency.trim().is_empty() {
            batch.currency.trim()
        } else {
            job.currency.trim()
        };
        detail_lines.push(format!(
            "{}. #{} | {} | {} | {} | {} {}",
            idx + 1,
            job.id,
            date,
            vendor,
            content,
            amt,
            curr
        ));
    }

    let mode_label = match batch.reimburse_mode.trim() {
        "real" => "真实报销 (real)",
        "offset" => "抵票报销 (offset)",
        other => other,
    };
    let exp_type = redact(batch.expense_type.trim()).text;
    let exp_content = redact(batch.expense_content.trim()).text;
    let item_count = batch.job_ids.len().to_string();
    let total_amount = format_cents_amount(batch.total_amount_cents);
    let currency = batch.currency.trim().to_ascii_uppercase();
    let details_markdown = redact(&detail_lines.join("\n")).text;

    let card_json = render_card_template(
        INVOICE_BATCH_SUBMIT_CARD_TEMPLATE,
        &[
            ("batch_id", batch_id),
            ("reimburse_mode", mode_label),
            ("expense_type", &exp_type),
            ("expense_content", &exp_content),
            ("item_count", &item_count),
            ("total_amount", &total_amount),
            ("currency", &currency),
            ("details_markdown", &details_markdown),
        ],
    )?;

    let effective_dry = effective_dry_run(ctx);
    let dedup_key = format!("inv-batch-card-{batch_id}");
    let req = NotifyRequest {
        dedup_key: dedup_key.clone(),
        channel: "invoice".into(),
        priority: "P1".into(),
        title: format!(
            "待确认报销批次提交：{batch_id}（{} 笔 / {total_amount} {currency}）",
            batch.job_ids.len()
        ),
        body_summary: format!(
            "模式={mode_label} | 费用={exp_type}/{exp_content} | 合计={total_amount} {currency}"
        ),
        is_hard_p0: false,
        dry_run: effective_dry,
    };

    let outcome = Box::pin(ctx.notifier.dispatch_card_at(
        store,
        &ctx.config,
        &ctx.assistant_home,
        req,
        &card_json,
        ctx.now,
    ))
    .await?;

    if !effective_dry {
        let fp_key = batch_active_kv_key(&batch_fingerprint(batch));
        let card_key = batch_card_kv_key(batch_id);
        match &outcome {
            NotifyOutcome::Sent { open_message_id } => {
                let msg_id = open_message_id.trim();
                if !msg_id.is_empty() {
                    let record = StoredBatchCardRecord {
                        batch: batch.clone(),
                        card_message_id: msg_id.to_owned(),
                        status: "card_sent".into(),
                        stale_recovered: false,
                    };
                    let serialized = serde_json::to_string(&record)?;
                    let now_ts = Utc::now().to_rfc3339();
                    let tx = store.immediate_transaction()?;
                    tx.execute(
                        "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                        params![card_key, serialized, now_ts],
                    )?;
                    tx.execute(
                        "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                        params![fp_key, batch_id, now_ts],
                    )?;
                    tx.commit()?;
                }
            }
            NotifyOutcome::DeferredQuietHours => {
                let record = StoredBatchCardRecord {
                    batch: batch.clone(),
                    card_message_id: String::new(),
                    status: "pending_delivery".into(),
                    stale_recovered: false,
                };
                let serialized = serde_json::to_string(&record)?;
                let now_ts = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                    params![card_key, serialized, now_ts],
                )?;
                tx.execute(
                    "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                    params![fp_key, batch_id, now_ts],
                )?;
                tx.commit()?;
            }
            NotifyOutcome::Deduplicated => {
                // Crash-recovery: if notifications committed before runtime_kv wrote on a prior run,
                // idempotently restore StoredBatchCardRecord and inv_batch_active:<fp> from notifications.
                let now_ts = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                let existing_card: Option<String> = tx
                    .query_row(
                        "SELECT v FROM runtime_kv WHERE k = ?1",
                        params![card_key],
                        |r| r.get(0),
                    )
                    .optional()?;
                if existing_card.is_none() {
                    let notif: Option<(String, String)> = tx
                        .query_row(
                            "SELECT status, open_message_id FROM notifications WHERE dedup_key = ?1",
                            params![dedup_key],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    let recovered_record = match notif {
                        Some((st, mid)) if st == "sent" && !mid.trim().is_empty() => {
                            Some(StoredBatchCardRecord {
                                batch: batch.clone(),
                                card_message_id: mid.trim().to_owned(),
                                status: "card_sent".into(),
                                stale_recovered: false,
                            })
                        }
                        Some((st, _)) if st == "queued" => Some(StoredBatchCardRecord {
                            batch: batch.clone(),
                            card_message_id: String::new(),
                            status: "pending_delivery".into(),
                            stale_recovered: false,
                        }),
                        _ => None,
                    };
                    if let Some(record) = recovered_record {
                        let serialized = serde_json::to_string(&record)?;
                        tx.execute(
                            "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                             ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                            params![card_key, serialized, now_ts],
                        )?;
                        tx.execute(
                            "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)
                             ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
                            params![fp_key, batch_id, now_ts],
                        )?;
                    }
                }
                tx.commit()?;
            }
            _ => {}
        }
    }

    Ok(outcome)
}

pub async fn handle_batch_card_callback(
    ctx: &TaskContext,
    store: &mut Store,
    payload: &CardCallbackPayload,
) -> Result<BatchCardOutcome, CoreError> {
    let expected_uid = ctx.config.channels.feishu.user_open_id.trim();
    if expected_uid.is_empty() || payload.operator_open_id.trim() != expected_uid {
        return Err(CoreError::InvalidInput(
            "unauthorized batch card callback operator.open_id".into(),
        ));
    }

    let is_confirm = match payload.action.trim() {
        "confirm_submit_batch" | "confirm_batch_submit" => true,
        "cancel_batch" | "cancel_batch_submit" => false,
        other => {
            return Err(CoreError::InvalidInput(format!(
                "unsupported batch card callback action '{other}'"
            )));
        }
    };

    let batch_id = payload.batch_id.trim();
    if batch_id.is_empty() {
        return Err(CoreError::InvalidInput(
            "batch card callback requires non-empty batch_id".into(),
        ));
    }
    let incoming_msg_id = payload.open_message_id.trim();
    if incoming_msg_id.is_empty() {
        return Err(CoreError::InvalidInput(
            "batch card callback requires non-empty open_message_id".into(),
        ));
    }

    let kv_key = batch_card_kv_key(batch_id);
    let replay_keys = batch_callback_replay_keys(payload);
    let effective_dry = effective_dry_run(ctx);

    if effective_dry {
        let raw = store.get_kv(&kv_key)?.ok_or_else(|| {
            CoreError::NotFound(format!("batch submit card '{batch_id}' not found"))
        })?;
        let mut stored: StoredBatchCardRecord = serde_json::from_str(&raw).map_err(|e| {
            CoreError::InvalidInput(format!(
                "corrupt batch submit card record '{batch_id}': {e}"
            ))
        })?;
        if stored.batch.batch_id.trim() != batch_id {
            return Err(CoreError::InvalidInput(format!(
                "batch card record id mismatch for '{batch_id}'"
            )));
        }
        if stored.status == "pending_delivery" && stored.card_message_id.trim().is_empty() {
            let dedup_key = format!("inv-batch-card-{batch_id}");
            let msg_id_opt: Option<String> = store
                .connection()
                .query_row(
                    "SELECT open_message_id FROM notifications
                     WHERE dedup_key = ?1 AND status != 'dry_run'",
                    params![dedup_key],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            if let Some(mid) = msg_id_opt {
                stored.card_message_id = mid;
                stored.status = "card_sent".into();
            }
        }
        if stored.card_message_id.trim().is_empty()
            || incoming_msg_id != stored.card_message_id.trim()
        {
            return Err(CoreError::InvalidInput(format!(
                "batch card callback open_message_id mismatch for '{batch_id}'"
            )));
        }
        if stored.status != "card_sent" {
            return Err(CoreError::InvalidInput(format!(
                "batch '{batch_id}' status '{}' does not accept callbacks (expected card_sent)",
                stored.status
            )));
        }
        for rk in &replay_keys {
            if store.get_kv(rk)?.is_some() {
                return Err(CoreError::InvalidInput(format!(
                    "replayed batch card callback rejected ({rk})"
                )));
            }
        }
        return if is_confirm {
            Ok(BatchCardOutcome::Submitted {
                batch_id: batch_id.to_owned(),
                status: BatchSubmitStatus::DryRunPreview,
            })
        } else {
            Ok(BatchCardOutcome::Cancelled {
                batch_id: batch_id.to_owned(),
            })
        };
    }

    let _batch_guard = FlockGuard::acquire(
        &resolve_lock_path(&ctx.assistant_home, "invoice_batch.lock"),
        false,
    )?;

    let now = Utc::now().to_rfc3339();
    let mut stored = {
        let tx = store.immediate_transaction()?;
        let raw: String = tx
            .query_row(
                "SELECT v FROM runtime_kv WHERE k = ?1",
                params![kv_key],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                CoreError::NotFound(format!("batch submit card '{batch_id}' not found"))
            })?;
        let mut rec: StoredBatchCardRecord = serde_json::from_str(&raw).map_err(|e| {
            CoreError::InvalidInput(format!(
                "corrupt batch submit card record '{batch_id}': {e}"
            ))
        })?;
        if rec.batch.batch_id.trim() != batch_id {
            return Err(CoreError::InvalidInput(format!(
                "batch card record id mismatch for '{batch_id}'"
            )));
        }
        hydrate_pending_batch_card_tx(&tx, batch_id, &kv_key, &mut rec, &now)?;
        if rec.card_message_id.trim().is_empty() || incoming_msg_id != rec.card_message_id.trim() {
            return Err(CoreError::InvalidInput(format!(
                "batch card callback open_message_id mismatch for '{batch_id}'"
            )));
        }
        if rec.status != "card_sent" {
            return Err(CoreError::InvalidInput(format!(
                "batch '{batch_id}' status '{}' does not accept callbacks (expected card_sent)",
                rec.status
            )));
        }
        for rk in &replay_keys {
            let seen: Option<String> = tx
                .query_row("SELECT v FROM runtime_kv WHERE k = ?1", params![rk], |r| {
                    r.get(0)
                })
                .optional()?;
            if seen.is_some() {
                return Err(CoreError::InvalidInput(format!(
                    "replayed batch card callback rejected ({rk})"
                )));
            }
            tx.execute(
                "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)",
                params![rk, batch_id, now],
            )?;
        }
        rec.status = if is_confirm {
            "processing".into()
        } else {
            "cancelled".into()
        };
        let updated_json = serde_json::to_string(&rec)?;
        tx.execute(
            "UPDATE runtime_kv SET v = ?1, updated_at = ?2 WHERE k = ?3",
            params![updated_json, now, kv_key],
        )?;
        if !is_confirm {
            let active_key = batch_active_kv_key(&batch_fingerprint(&rec.batch));
            tx.execute(
                "DELETE FROM runtime_kv WHERE k = ?1 AND v = ?2",
                params![active_key, batch_id],
            )?;
        }
        tx.commit()?;
        rec
    };

    if !is_confirm {
        return Ok(BatchCardOutcome::Cancelled {
            batch_id: batch_id.to_owned(),
        });
    }

    match Box::pin(submit_approval_batch(ctx, store, &stored.batch)).await {
        Ok(status) => {
            let next_status = match &status {
                BatchSubmitStatus::Submitted { .. } => "submitted",
                BatchSubmitStatus::PendingSubmitUncertain { .. } => "pending_submit",
                BatchSubmitStatus::DryRunPreview => "card_sent",
            };
            stored.status = next_status.to_owned();
            let updated_json = serde_json::to_string(&stored)?;
            let done_now = Utc::now().to_rfc3339();
            let tx = store.immediate_transaction()?;
            tx.execute(
                "UPDATE runtime_kv SET v = ?1, updated_at = ?2 WHERE k = ?3",
                params![updated_json, done_now, kv_key],
            )?;
            if !is_active_batch_card_status(next_status) {
                let active_key = batch_active_kv_key(&batch_fingerprint(&stored.batch));
                tx.execute(
                    "DELETE FROM runtime_kv WHERE k = ?1 AND v = ?2",
                    params![active_key, batch_id],
                )?;
            }
            tx.commit()?;
            Ok(BatchCardOutcome::Submitted {
                batch_id: batch_id.to_owned(),
                status,
            })
        }
        Err(err) => {
            let all_still_archived = {
                let mut ok = !stored.batch.job_ids.is_empty();
                for jid in &stored.batch.job_ids {
                    match get_invoice_job(store, *jid) {
                        Ok(Some(j)) if j.status == "archived_excel" => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                ok
            };
            stored.status = if all_still_archived {
                "card_sent".into()
            } else {
                "pending_submit".into()
            };
            let comp_res: Result<(), CoreError> = (|| {
                let updated_json = serde_json::to_string(&stored)?;
                let done_now = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "UPDATE runtime_kv SET v = ?1, updated_at = ?2 WHERE k = ?3",
                    params![updated_json, done_now, kv_key],
                )?;
                if !is_active_batch_card_status(&stored.status) {
                    let active_key = batch_active_kv_key(&batch_fingerprint(&stored.batch));
                    tx.execute(
                        "DELETE FROM runtime_kv WHERE k = ?1 AND v = ?2",
                        params![active_key, batch_id],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })();
            if let Err(comp_err) = comp_res {
                let red_submit = redact(&err.to_string()).text;
                let red_comp = redact(&comp_err.to_string()).text;
                eprintln!(
                    "pipeline_invoice: batch callback compensation failed for {batch_id}: {red_comp}"
                );
                return Err(CoreError::Internal(format!(
                    "batch submit failed ({red_submit}) and compensation kv update failed ({red_comp})"
                )));
            }
            Err(err)
        }
    }
}

fn parse_lark_json_pages(
    stdout: &[u8],
    context: &str,
) -> Result<Vec<serde_json::Value>, CoreError> {
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(stdout) {
        return match val {
            serde_json::Value::Array(arr) => Ok(arr),
            other => Ok(vec![other]),
        };
    }
    let text = String::from_utf8_lossy(stdout);
    let mut pages = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| CoreError::Proc(format!("invalid {context} JSON line: {e}")))?;
        pages.push(val);
    }
    if pages.is_empty() {
        return Err(CoreError::Proc(format!("empty {context} JSON output")));
    }
    Ok(pages)
}

fn map_feishu_approval_status(feishu_status: &str) -> Option<&'static str> {
    match feishu_status.trim().to_ascii_uppercase().as_str() {
        "APPROVED" => Some("approved"),
        "REJECTED" | "CANCELED" | "CANCELLED" | "DELETED" | "REVERTED" => Some("rejected"),
        _ => None,
    }
}

pub async fn reconcile_pending_submit(
    ctx: &TaskContext,
    store: &mut Store,
) -> Result<Vec<ReconcileOutcome>, CoreError> {
    let pending: Vec<(i64, String)> = {
        let mut stmt = store.connection().prepare(
            "SELECT id, batch_id FROM invoice_jobs WHERE status = 'pending_submit' ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    if pending.is_empty() {
        return Ok(Vec::new());
    }

    if effective_dry_run(ctx) {
        return Ok(pending
            .into_iter()
            .map(|(job_id, batch_id)| ReconcileOutcome {
                job_id,
                batch_id,
                resolved: false,
                new_status: "pending_submit".into(),
                approval_instance_code: String::new(),
            })
            .collect());
    }

    let lark_bin = resolve_executable_bin(
        &ctx.config.channels.integrations.lark_cli_bin,
        &ctx.assistant_home,
    );
    let approval_code = ctx.config.channels.invoice.approval_code.trim();
    if approval_code.is_empty() {
        return Err(CoreError::ConfigInvalid(
            "invoice.approval_code is empty".into(),
        ));
    }

    let out = run_command(ProcRequest {
        program: &lark_bin,
        args: &[
            "approval",
            "instances",
            "initiated",
            "--definition-code",
            approval_code,
            "--as",
            "user",
            "--page-all",
            "--page-limit",
            "5",
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(30),
        max_output_bytes: 4 * 1024 * 1024,
    })
    .await?;

    if out.timed_out || out.exit_code != 0 {
        let err_txt = String::from_utf8_lossy(&out.stderr);
        return Err(CoreError::Proc(format!(
            "lark-cli approval instances initiated failed (exit={}, timed_out={}): {}",
            out.exit_code,
            out.timed_out,
            redact(&err_txt).text
        )));
    }

    let pages = parse_lark_json_pages(&out.stdout, "approval instances initiated")?;
    let mut candidate_codes: Vec<String> = Vec::new();
    let mut seen_codes: HashSet<String> = HashSet::new();

    for page in &pages {
        check_lark_cli_ok(page, "approval instances initiated")?;
        let data = page.get("data").unwrap_or(page);
        let list_opt = data
            .get("instances")
            .or_else(|| data.get("items"))
            .or_else(|| data.get("instance_list"))
            .and_then(|v| v.as_array());
        if let Some(items) = list_opt {
            for item in items {
                let code_opt = match item {
                    serde_json::Value::String(s) => Some(s.trim()),
                    serde_json::Value::Object(map) => map
                        .get("instance_code")
                        .and_then(|v| v.as_str())
                        .map(str::trim),
                    _ => None,
                };
                if let Some(ic) = code_opt.filter(|s| !s.is_empty()) {
                    if seen_codes.insert(ic.to_owned()) {
                        candidate_codes.push(ic.to_owned());
                    }
                }
            }
        }
    }

    let pending_batches: BTreeMap<String, String> = pending
        .iter()
        .filter(|(_, b)| !b.trim().is_empty())
        .map(|(_, b)| (b.clone(), batch_id_to_uuid(b)))
        .collect();

    // batch_id -> (instance_code, resolved_status)
    let mut batch_to_instance: BTreeMap<String, (String, String)> = BTreeMap::new();

    for ic in candidate_codes.into_iter().take(200) {
        if batch_to_instance.len() >= pending_batches.len() && !pending_batches.is_empty() {
            break;
        }
        let get_out = run_command(ProcRequest {
            program: &lark_bin,
            args: &[
                "approval",
                "instances",
                "get",
                "--instance-code",
                &ic,
                "--as",
                "user",
                "--json",
            ],
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(30),
            max_output_bytes: 2 * 1024 * 1024,
        })
        .await?;

        if get_out.timed_out || get_out.exit_code != 0 {
            let err_txt = String::from_utf8_lossy(&get_out.stderr);
            return Err(CoreError::Proc(format!(
                "lark-cli approval instances get '{ic}' failed (exit={}, timed_out={}): {}",
                get_out.exit_code,
                get_out.timed_out,
                redact(&err_txt).text
            )));
        }
        let detail: serde_json::Value = serde_json::from_slice(&get_out.stdout)
            .map_err(|e| CoreError::Proc(format!("invalid approval instances get JSON: {e}")))?;
        check_lark_cli_ok(&detail, "approval instances get")?;
        let data = detail.get("data").unwrap_or(&detail);
        let resp_uuid = data
            .get("uuid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let resp_batch_id = data
            .get("batch_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let form_txt = match data.get("form") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        };
        let live_status = data
            .get("status")
            .and_then(|v| v.as_str())
            .and_then(map_feishu_approval_status)
            .unwrap_or("submitted")
            .to_owned();

        for (b_id, b_uuid) in &pending_batches {
            if batch_to_instance.contains_key(b_id) {
                continue;
            }
            let matched = (!resp_uuid.is_empty() && resp_uuid.eq_ignore_ascii_case(b_uuid))
                || (!resp_batch_id.is_empty() && resp_batch_id == b_id)
                || form_txt.contains(b_id)
                || form_txt.contains(b_uuid);
            if matched {
                batch_to_instance.insert(b_id.clone(), (ic.clone(), live_status.clone()));
            }
        }
    }

    let now = Utc::now().to_rfc3339();
    let mut outcomes = Vec::new();
    let mut resolved_groups: BTreeMap<(String, String), Vec<i64>> = BTreeMap::new();
    {
        let tx = store.immediate_transaction()?;
        for (job_id, batch_id) in pending {
            if let Some((inst_code, new_status)) = batch_to_instance.get(&batch_id) {
                let updated = tx.execute(
                    "UPDATE invoice_jobs
                     SET status = ?1,
                         approval_instance_code = ?2,
                         excel_writeback_status = 'deferred_locked',
                         updated_at = ?3
                     WHERE id = ?4 AND status = 'pending_submit'",
                    params![new_status, inst_code, now, job_id],
                )?;
                if updated > 0 {
                    resolved_groups
                        .entry((new_status.clone(), inst_code.clone()))
                        .or_default()
                        .push(job_id);
                }
                outcomes.push(ReconcileOutcome {
                    job_id,
                    batch_id,
                    resolved: true,
                    new_status: new_status.clone(),
                    approval_instance_code: inst_code.clone(),
                });
            } else {
                outcomes.push(ReconcileOutcome {
                    job_id,
                    batch_id,
                    resolved: false,
                    new_status: "pending_submit".into(),
                    approval_instance_code: String::new(),
                });
            }
        }
        tx.commit()?;
    }

    for ((status_str, inst_code), ids) in resolved_groups {
        let _ =
            backfill_jobs_excel_or_queue_compensation(ctx, store, &ids, &status_str, &inst_code)
                .await?;
    }

    Ok(outcomes)
}

/// Handles `approval.instance.status_changed_v4` events by updating matching `invoice_jobs`,
/// backfilling Excel (or queuing compensation on failure), and notifying the user via Feishu DM.
pub async fn handle_approval_status_event(
    ctx: &TaskContext,
    store: &mut Store,
    instance_code: &str,
    feishu_status: &str,
) -> Result<usize, CoreError> {
    let inst = instance_code.trim();
    if inst.is_empty() {
        return Err(CoreError::InvalidInput(
            "approval status event missing instance_code".into(),
        ));
    }
    let Some(target_status) = map_feishu_approval_status(feishu_status) else {
        return Ok(0);
    };

    let effective_dry = effective_dry_run(ctx);
    if effective_dry {
        return Ok(0);
    }

    let now = Utc::now().to_rfc3339();
    let updated_ids: Vec<i64> = {
        let tx = store.immediate_transaction()?;
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM invoice_jobs
                 WHERE approval_instance_code = ?1
                   AND status IN ('submitted', 'pending_submit')
                 ORDER BY id ASC",
            )?;
            let mapped = stmt.query_map(params![inst], |r| r.get(0))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut actually_updated = Vec::with_capacity(ids.len());
        for id in ids {
            let n = tx.execute(
                "UPDATE invoice_jobs
                 SET status = ?1,
                     excel_writeback_status = 'deferred_locked',
                     updated_at = ?2
                 WHERE id = ?3 AND status IN ('submitted', 'pending_submit')",
                params![target_status, now, id],
            )?;
            if n > 0 {
                actually_updated.push(id);
            }
        }
        tx.commit()?;
        actually_updated
    };

    if updated_ids.is_empty() {
        return Ok(0);
    }

    let _ =
        backfill_jobs_excel_or_queue_compensation(ctx, store, &updated_ids, target_status, inst)
            .await?;

    let (priority, title, verb) = if target_status == "approved" {
        ("P2", format!("报销审批已通过：{inst}"), "已通过")
    } else {
        (
            "P1",
            format!("报销审批未通过/已撤回：{inst}"),
            "未通过或已撤回",
        )
    };
    let status_zh = match feishu_status.trim().to_ascii_uppercase().as_str() {
        "APPROVED" => "已通过",
        "REJECTED" => "已拒绝",
        "CANCELED" | "CANCELLED" => "已撤回",
        "DELETED" => "已删除",
        "PENDING" => "审批中",
        "" => "未知状态",
        _ => feishu_status.trim(),
    };
    let _ = ctx
        .notifier
        .dispatch_at(
            store,
            &ctx.config,
            &ctx.assistant_home,
            NotifyRequest {
                dedup_key: format!("inv-approval-{inst}-{target_status}"),
                channel: "invoice".into(),
                priority: priority.into(),
                title,
                body_summary: format!(
                    "飞书审批单 {inst} 状态变更为{status_zh}（{verb}），已更新 {} 条报销记录并触发台账回填。",
                    updated_ids.len()
                ),
                is_hard_p0: false,
                dry_run: effective_dry,
            },
            ctx.now,
        )
        .await?;

    Ok(updated_ids.len())
}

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

#[derive(Debug, Deserialize)]
struct McpRpcResponse {
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct WechatAccountItem {
    #[serde(default, deserialize_with = "de_null_default")]
    account_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    instance_id: String,
    #[serde(default, deserialize_with = "de_null_string_or_u64")]
    login_generation: String,
}

#[derive(Debug, Default, Deserialize)]
struct WechatAccountsResponse {
    #[serde(default, deserialize_with = "de_null_default")]
    account_id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    instance_id: String,
    #[serde(default, deserialize_with = "de_null_string_or_u64")]
    login_generation: String,
    #[serde(default, deserialize_with = "de_null_default")]
    accounts: Vec<WechatAccountItem>,
}

#[derive(Debug, Default, Deserialize)]
struct WechatInvoiceAttachment {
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
    read_tool: String,
    #[serde(default, rename = "type", deserialize_with = "de_null_default")]
    att_type: String,
}

#[derive(Debug, Deserialize)]
struct WechatInvoiceMessage {
    #[serde(
        default,
        alias = "msg_id",
        alias = "message_id",
        alias = "id",
        deserialize_with = "de_null_string_or_u64"
    )]
    message_ref: String,
    #[serde(
        default,
        alias = "occurred_at",
        alias = "timestamp",
        deserialize_with = "de_opt_string_or_u64"
    )]
    created_at: Option<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    attachments: Vec<WechatInvoiceAttachment>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    media_ref: Option<String>,
    #[serde(
        default,
        alias = "file_name",
        deserialize_with = "de_opt_string_or_u64"
    )]
    attachment_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WechatInvoiceMessagesPage {
    #[serde(default, alias = "items", deserialize_with = "de_null_default")]
    messages: Vec<WechatInvoiceMessage>,
    #[serde(default)]
    has_more: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_string_or_u64")]
    next_cursor: Option<String>,
}

fn sanitize_msg_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(MAX_SAFE_MSG_ID_LEN)
        .collect();
    if cleaned.is_empty() {
        let digest = sha256_hex(raw.as_bytes());
        digest[..16].to_owned()
    } else {
        cleaned
    }
}

fn sanitize_attachment_filename(raw: &str, default_name: &str) -> String {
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
        return default_name.to_owned();
    }
    if trimmed.len() <= MAX_SAFE_FILENAME_BYTES {
        return trimmed.to_owned();
    }
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        if !ext.is_empty() && ext.len() <= 16 && MAX_SAFE_FILENAME_BYTES > ext.len() + 2 {
            let max_stem = MAX_SAFE_FILENAME_BYTES - ext.len() - 1;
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
    let mut cut = MAX_SAFE_FILENAME_BYTES.min(trimmed.len());
    while cut > 0 && !trimmed.is_char_boundary(cut) {
        cut -= 1;
    }
    let truncated = trimmed[..cut].trim_end_matches(['.', '_']);
    if truncated.is_empty() {
        default_name.to_owned()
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

fn decode_base64_bounded(input: &str, max_decoded_bytes: usize) -> Result<Vec<u8>, CoreError> {
    let max_non_ws_b64 = max_decoded_bytes.div_ceil(3).saturating_mul(4);
    let max_raw_b64 = max_non_ws_b64
        .saturating_add(max_non_ws_b64 / 32)
        .saturating_add(16);
    if input.len() > max_raw_b64 {
        return Err(CoreError::InvalidInput(
            "wechat attachment base64 exceeds remaining 30 MiB budget".into(),
        ));
    }
    let filtered: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.is_empty() {
        return Ok(Vec::new());
    }
    if filtered.len() > max_non_ws_b64 {
        return Err(CoreError::InvalidInput(
            "wechat attachment base64 exceeds remaining 30 MiB budget".into(),
        ));
    }
    if filtered.len() % 4 == 1 {
        return Err(CoreError::Proc(
            "invalid base64 length from wechat MCP".into(),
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
            "invalid interior padding in wechat MCP base64".into(),
        ));
    }
    if pad > 0 && !filtered.len().is_multiple_of(4) {
        return Err(CoreError::Proc(
            "misaligned base64 padding in wechat MCP".into(),
        ));
    }

    let mut out = Vec::with_capacity((filtered.len() / 4) * 3 + 3);
    let mut i = 0usize;
    while i < data_len {
        let rem = data_len - i;
        match rem {
            1 => {
                return Err(CoreError::Proc(
                    "invalid trailing base64 quantum in wechat MCP".into(),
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
    if out.len() > max_decoded_bytes {
        return Err(CoreError::InvalidInput(
            "wechat attachment decoded bytes exceed 30 MiB cap".into(),
        ));
    }
    Ok(out)
}

fn attach_wechat_session_ctx(
    args: &mut serde_json::Value,
    instance_id: &str,
    login_generation: &str,
) {
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    if !instance_id.trim().is_empty() {
        obj.insert("instance_id".into(), serde_json::json!(instance_id.trim()));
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

fn parse_mcp_rpc_envelope(content_type: &str, bytes: &[u8]) -> Result<McpRpcResponse, CoreError> {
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

fn extract_mcp_tool_result(result: serde_json::Value) -> Result<serde_json::Value, CoreError> {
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
    let content_image = result
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|item| {
                let is_img = item.get("type").and_then(|v| v.as_str()) == Some("image");
                let data = item.get("data").and_then(|v| v.as_str());
                if is_img && data.is_some() {
                    Some(item.clone())
                } else {
                    None
                }
            })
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
            let has_blob = obj.get("data").and_then(|v| v.as_str()).is_some()
                || obj.get("content_base64").and_then(|v| v.as_str()).is_some()
                || obj.get("blob").and_then(|v| v.as_str()).is_some()
                || obj
                    .get("resource")
                    .and_then(|r| r.get("blob"))
                    .and_then(|v| v.as_str())
                    .is_some();
            if !has_blob {
                obj.insert("resource".into(), res);
            }
        }
    }
    if let Some(img) = content_image {
        if let Some(obj) = extracted.as_object_mut() {
            let has_blob = obj.get("data").and_then(|v| v.as_str()).is_some()
                || obj.get("content_base64").and_then(|v| v.as_str()).is_some()
                || obj.get("blob").and_then(|v| v.as_str()).is_some()
                || obj
                    .get("resource")
                    .and_then(|r| r.get("blob"))
                    .and_then(|v| v.as_str())
                    .is_some();
            if !has_blob {
                if let Some(d) = img.get("data").and_then(|v| v.as_str()) {
                    obj.insert("data".into(), serde_json::json!(d));
                }
                if let Some(m) = img.get("mimeType").and_then(|v| v.as_str()) {
                    obj.entry("mimeType".to_owned())
                        .or_insert_with(|| serde_json::json!(m));
                }
            }
        }
    }

    Ok(extracted)
}

async fn read_bounded_mcp_body(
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

struct InvoiceMcpSession<'a> {
    http: &'a reqwest::Client,
    url: &'a Url,
    session_id: Option<String>,
    next_id: u64,
}

impl<'a> InvoiceMcpSession<'a> {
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
                "protocolVersion": WECHAT_MCP_PROTOCOL_VERSION,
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
            .header("Mcp-Protocol-Version", WECHAT_MCP_PROTOCOL_VERSION)
            .json(&init_body)
            .send()
            .await
            .map_err(|e| CoreError::Proc(format!("wechat MCP initialize failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(CoreError::Proc(format!(
                "wechat MCP initialize returned status {}",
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
        let bytes = read_bounded_mcp_body(resp, MAX_MCP_RESPONSE_BYTES, "initialize").await?;
        let rpc = parse_mcp_rpc_envelope(&ct, &bytes)?;
        if let Some(err) = rpc.error {
            return Err(CoreError::Proc(format!(
                "wechat MCP initialize JSON-RPC error: {err}"
            )));
        }

        let notif_body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let mut notif_req = self
            .http
            .post(self.url.clone())
            .header("Accept", "application/json, text/event-stream")
            .header("Mcp-Protocol-Version", WECHAT_MCP_PROTOCOL_VERSION)
            .json(&notif_body);
        if let Some(sid) = self.session_id.as_deref() {
            notif_req = notif_req.header("Mcp-Session-Id", sid);
        }
        let notif_resp = notif_req.send().await.map_err(|e| {
            CoreError::Proc(format!("wechat MCP notifications/initialized failed: {e}"))
        })?;
        if !notif_resp.status().is_success() {
            return Err(CoreError::Proc(format!(
                "wechat MCP notifications/initialized returned status {}",
                notif_resp.status()
            )));
        }
        Ok(())
    }

    async fn call_readonly(
        &mut self,
        tool: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, CoreError> {
        if !WECHAT_INVOICE_READ_ONLY_TOOLS.contains(&tool) {
            return Err(CoreError::InvalidInput(format!(
                "wechat MCP tool '{tool}' blocked by invoice read-only policy"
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
            .header("Mcp-Protocol-Version", WECHAT_MCP_PROTOCOL_VERSION)
            .json(&body);
        if let Some(sid) = self.session_id.as_deref() {
            req = req.header("Mcp-Session-Id", sid);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| CoreError::Proc(format!("wechat MCP {tool} request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(CoreError::Proc(format!(
                "wechat MCP {tool} returned status {}",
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
        let bytes = read_bounded_mcp_body(resp, MAX_MCP_RESPONSE_BYTES, tool).await?;
        let rpc = parse_mcp_rpc_envelope(&ct, &bytes)?;
        if let Some(err) = rpc.error {
            return Err(CoreError::Proc(format!("wechat MCP {tool} error: {err}")));
        }
        let result = rpc
            .result
            .ok_or_else(|| CoreError::Proc(format!("wechat MCP {tool} missing result")))?;
        extract_mcp_tool_result(result)
    }
}

fn is_image_attachment(att: &WechatInvoiceAttachment) -> bool {
    if att
        .read_tool
        .trim()
        .eq_ignore_ascii_case("messages.read_media")
    {
        return true;
    }
    if att
        .read_tool
        .trim()
        .eq_ignore_ascii_case("messages.read_file")
    {
        return false;
    }
    let att_type_lower = att.att_type.trim().to_ascii_lowercase();
    if matches!(att_type_lower.as_str(), "image" | "photo" | "picture") {
        return true;
    }
    let ext = Path::new(&att.file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp")
}

fn mime_to_image_ext(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/jpeg" | "image/jpg" => "jpg",
        _ => "png",
    }
}

async fn read_wechat_file_chunks(
    mcp: &mut InvoiceMcpSession<'_>,
    account_id: &str,
    chat_id: &str,
    media_ref: &str,
    instance_id: &str,
    login_generation: &str,
    allow_download: bool,
) -> Result<(Vec<u8>, Option<String>), CoreError> {
    let mut buf = Vec::new();
    let mut byte_offset = 0u64;
    let mut source_version: Option<String> = None;
    let mut server_file_name: Option<String> = None;
    let mut declared_total_size: Option<u64> = None;
    let mut finished = false;

    for _ in 0..MAX_READ_FILE_CHUNKS {
        let mut args = serde_json::json!({
            "account_id": account_id,
            "conversation_id": chat_id,
            "media_ref": media_ref,
            "byte_offset": byte_offset,
            "byte_length": READ_FILE_CHUNK_BYTES,
            "allow_download": allow_download && byte_offset == 0,
        });
        if let Some(sv) = source_version.as_deref().filter(|s| !s.is_empty()) {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("source_version".into(), serde_json::json!(sv));
            }
        }
        attach_wechat_session_ctx(&mut args, instance_id, login_generation);

        let val = mcp.call_readonly("messages.read_file", args).await?;
        if let Some(ts) = val.get("total_size").and_then(|v| v.as_u64()) {
            if ts > MAX_ATTACHMENT_BYTES as u64 {
                return Err(CoreError::InvalidInput(format!(
                    "wechat invoice file total_size {ts} exceeds 30 MiB cap"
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
                        "wechat messages.read_file source_version changed mid-read".into(),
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

        let b64 = val
            .pointer("/resource/blob")
            .or_else(|| val.get("content_base64"))
            .or_else(|| val.get("data"))
            .or_else(|| val.get("blob"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                CoreError::Proc("wechat messages.read_file missing base64 chunk".into())
            })?;
        let remaining = MAX_ATTACHMENT_BYTES.saturating_sub(buf.len());
        let chunk = decode_base64_bounded(b64, remaining)?;
        buf.extend_from_slice(&chunk);

        let eof = val
            .get("eof")
            .or_else(|| val.get("is_eof"))
            .and_then(|v| v.as_bool());
        let has_more = val.get("has_more").and_then(|v| v.as_bool());
        let next_offset = val.get("next_offset").and_then(|v| v.as_u64());

        if eof == Some(true)
            || has_more == Some(false)
            || declared_total_size.is_some_and(|ts| (buf.len() as u64) >= ts)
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
            "wechat messages.read_file returned empty file".into(),
        ));
    }
    if let Some(ts) = declared_total_size {
        if (buf.len() as u64) < ts {
            return Err(CoreError::Proc(format!(
                "wechat messages.read_file truncated: received {} of {ts} bytes",
                buf.len()
            )));
        }
    }
    Ok((buf, server_file_name))
}

async fn read_wechat_media_source(
    mcp: &mut InvoiceMcpSession<'_>,
    account_id: &str,
    chat_id: &str,
    media_ref: &str,
    instance_id: &str,
    login_generation: &str,
    allow_download: bool,
) -> Result<(Vec<u8>, Option<String>, Option<String>), CoreError> {
    let mut args = serde_json::json!({
        "account_id": account_id,
        "conversation_id": chat_id,
        "media_ref": media_ref,
        "representation": "source",
        "allow_download": allow_download,
    });
    attach_wechat_session_ctx(&mut args, instance_id, login_generation);
    let val = mcp.call_readonly("messages.read_media", args).await?;

    let server_name = val
        .get("file_name")
        .or_else(|| val.get("filename"))
        .or_else(|| val.get("name"))
        .or_else(|| val.pointer("/resource/name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mime = val
        .get("mimeType")
        .or_else(|| val.get("mime_type"))
        .or_else(|| val.pointer("/resource/mimeType"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let b64 = val
        .pointer("/resource/blob")
        .or_else(|| val.get("content_base64"))
        .or_else(|| val.get("data"))
        .or_else(|| val.get("blob"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| CoreError::Proc("wechat messages.read_media missing base64 data".into()))?;
    let bytes = decode_base64_bounded(b64, MAX_ATTACHMENT_BYTES)?;
    if bytes.is_empty() {
        return Err(CoreError::Proc(
            "wechat messages.read_media returned empty image".into(),
        ));
    }
    Ok((bytes, server_name, mime))
}

type WechatSeenKey = (String, String, String);

fn record_wechat_seen_key(
    store: &mut Option<&mut Store>,
    seen_kv_key: &str,
    seen_list: &mut Vec<WechatSeenKey>,
    seen_set: &mut HashSet<WechatSeenKey>,
    key: WechatSeenKey,
) -> Result<(), CoreError> {
    if !seen_set.insert(key.clone()) {
        return Ok(());
    }
    seen_list.push(key);
    if seen_list.len() > MAX_WECHAT_SEEN_KEYS {
        let drop_n = seen_list.len() - MAX_WECHAT_SEEN_KEYS;
        for old in seen_list.drain(0..drop_n) {
            seen_set.remove(&old);
        }
    }
    if let Some(st) = store.as_deref_mut() {
        let serialized = serde_json::to_string(seen_list)?;
        st.set_kv(seen_kv_key, &serialized)?;
    }
    Ok(())
}

fn find_existing_unnamed_staging_file(
    canon_staging: &Path,
    safe_msg_id: &str,
    att_idx: usize,
) -> Option<String> {
    let receipt_prefix = format!("{safe_msg_id}_receipt_{att_idx}.");
    let att_prefix = format!("{safe_msg_id}_attachment_{att_idx}.");
    let entries = fs::read_dir(canon_staging).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
            if fname.starts_with(&receipt_prefix) || fname.starts_with(&att_prefix) {
                return Some(fname.to_owned());
            }
        }
    }
    None
}

fn parse_wechat_msg_ts(raw: &str) -> Option<(DateTime<FixedOffset>, bool)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some((dt, false));
    }
    let n = s.parse::<i64>().ok()?;
    if n <= 0 {
        return None;
    }
    if n > 10_000_000_000 {
        DateTime::from_timestamp_millis(n).map(|dt| (dt.fixed_offset(), false))
    } else {
        DateTime::from_timestamp(n, 0).map(|dt| (dt.fixed_offset(), true))
    }
}

pub async fn poll_wechat_invoice_attachments_with_store(
    ctx: &TaskContext,
    staging_dir: &Path,
    mut store: Option<&mut Store>,
) -> Result<WechatPollResult, CoreError> {
    let mcp_url_raw = ctx.config.channels.wechat.mcp_url.trim();
    let chat_id = ctx.config.channels.invoice.chat_id.trim();
    if mcp_url_raw.is_empty() || chat_id.is_empty() || effective_dry_run(ctx) {
        return Ok(WechatPollResult::default());
    }
    let url = crate::collect_wechat::validate_loopback_mcp_url(mcp_url_raw)?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| CoreError::Internal(format!("reqwest client error: {e}")))?;

    let mut mcp = InvoiceMcpSession::new(&http, &url);
    mcp.initialize().await?;

    let acct_val = mcp
        .call_readonly("accounts.list", serde_json::json!({}))
        .await?;
    let acct_resp: WechatAccountsResponse = serde_json::from_value(acct_val)
        .map_err(|e| CoreError::Proc(format!("failed to decode wechat accounts.list: {e}")))?;
    let (account_id, instance_id, login_generation) = if !acct_resp.account_id.trim().is_empty() {
        (
            acct_resp.account_id.trim().to_owned(),
            acct_resp.instance_id.trim().to_owned(),
            acct_resp.login_generation.trim().to_owned(),
        )
    } else if let Some(first) = acct_resp.accounts.first() {
        (
            first.account_id.trim().to_owned(),
            first.instance_id.trim().to_owned(),
            first.login_generation.trim().to_owned(),
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    if account_id.is_empty() {
        return Err(CoreError::Proc(
            "wechat accounts.list returned no active account_id".into(),
        ));
    }

    fs::create_dir_all(staging_dir)?;
    let canon_staging = fs::canonicalize(staging_dir)?;

    let seen_kv_key = format!("inv_wechat_seen:{chat_id}");
    let mut seen_list: Vec<WechatSeenKey> = Vec::new();
    let mut seen_set: HashSet<WechatSeenKey> = HashSet::new();
    if let Some(st) = store.as_deref() {
        if let Some(raw) = st.get_kv(&seen_kv_key)? {
            if let Ok(parsed) = serde_json::from_str::<Vec<WechatSeenKey>>(&raw) {
                for k in parsed {
                    if seen_set.insert(k.clone()) {
                        seen_list.push(k);
                    }
                }
                if seen_list.len() > MAX_WECHAT_SEEN_KEYS {
                    let drop_n = seen_list.len() - MAX_WECHAT_SEEN_KEYS;
                    for old in seen_list.drain(0..drop_n) {
                        seen_set.remove(&old);
                    }
                }
            }
        }
    }

    let from_now_cutoff: Option<DateTime<FixedOffset>> = match store.as_deref() {
        Some(st) => st
            .get_cursor("pipeline_invoice")?
            .filter(|c| c.writeback_status == "from_now")
            .and_then(|c| DateTime::parse_from_rfc3339(c.last_ok_fetched_at.trim()).ok()),
        None => None,
    };

    let mut all_messages = Vec::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_INVOICE_MSG_PAGES {
        let mut args = if let Some(c) = cursor.as_deref() {
            serde_json::json!({
                "account_id": account_id,
                "conversation_id": chat_id,
                "cursor": c,
                "page_size": INVOICE_MSG_PAGE_SIZE,
                "order": "desc",
            })
        } else {
            serde_json::json!({
                "account_id": account_id,
                "conversation_id": chat_id,
                "recent_count": INVOICE_MSG_PAGE_SIZE,
                "page_size": INVOICE_MSG_PAGE_SIZE,
                "order": "desc",
            })
        };
        attach_wechat_session_ctx(&mut args, &instance_id, &login_generation);

        let page_val = mcp.call_readonly("messages.query", args).await?;
        let page: WechatInvoiceMessagesPage = serde_json::from_value(page_val)
            .map_err(|e| CoreError::Proc(format!("failed to decode wechat messages.query: {e}")))?;
        all_messages.extend(page.messages);

        let next_cursor = page
            .next_cursor
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let wants_more = match page.has_more {
            Some(true) => true,
            Some(false) => false,
            None => next_cursor.is_some(),
        };
        if !wants_more {
            break;
        }
        let Some(nc) = next_cursor else {
            break;
        };
        if !seen_cursors.insert(nc.clone()) {
            return Err(CoreError::Proc(
                "wechat messages.query repeating cursor detected (fail-closed)".into(),
            ));
        }
        cursor = Some(nc);
    }

    let allow_download = ctx.config.channels.invoice.allow_wechat_download;
    let dl_mode_tag = if allow_download { "dl" } else { "nodl" };
    let mut saved = Vec::new();
    let mut warnings = Vec::new();
    let mut cache_rejected = Vec::new();
    for msg in all_messages {
        if let Some(cutoff) = from_now_cutoff {
            if let Some((msg_ts, secs_resolution)) =
                msg.created_at.as_deref().and_then(parse_wechat_msg_ts)
            {
                let before_cutoff = if secs_resolution {
                    msg_ts.timestamp() < cutoff.timestamp()
                } else {
                    msg_ts < cutoff
                };
                if before_cutoff {
                    continue;
                }
            }
        }
        let mut atts = msg.attachments;
        if atts.is_empty() {
            if let Some(mref) = msg.media_ref.filter(|s| !s.trim().is_empty()) {
                atts.push(WechatInvoiceAttachment {
                    media_ref: mref,
                    file_name: msg.attachment_name.unwrap_or_default(),
                    read_tool: String::new(),
                    att_type: String::new(),
                });
            }
        }
        if atts.is_empty() {
            continue;
        }
        let safe_msg_id = sanitize_msg_id(&msg.message_ref);

        for (att_idx, att) in atts.into_iter().enumerate() {
            let mref = att.media_ref.trim();
            if mref.is_empty() {
                continue;
            }
            // WeChat MCP rotates `opaque1.*` media_ref tokens with a fresh nonce on every
            // `messages.query` call, so dedup/rejection keys MUST use stable message identity.
            let stable_att_id = if mref.starts_with("opaque1.") || !att.file_name.trim().is_empty()
            {
                format!("att:{att_idx}:{}", att.file_name.trim())
            } else {
                mref.to_owned()
            };
            let seen_key: WechatSeenKey = (
                chat_id.to_owned(),
                msg.message_ref.trim().to_owned(),
                stable_att_id.clone(),
            );
            let use_media = is_image_attachment(&att);
            if !att.file_name.trim().is_empty() {
                let pre_default = if use_media {
                    format!("receipt_{att_idx}.png")
                } else {
                    format!("attachment_{att_idx}.bin")
                };
                let pre_safe = sanitize_attachment_filename(att.file_name.trim(), &pre_default);
                let pre_basename = format!("{safe_msg_id}_{pre_safe}");
                let pre_dest = canon_staging.join(&pre_basename);
                if pre_dest.parent() == Some(canon_staging.as_path()) {
                    if let Ok(meta) = fs::symlink_metadata(&pre_dest) {
                        if meta.file_type().is_symlink() {
                            return Err(CoreError::InvalidInput(
                                "refusing to overwrite symlink in staging_dir".into(),
                            ));
                        }
                        // Preserve source_msg_id mapping if file is still in staging_dir (e.g. crash before DB insert).
                        saved.push((staging_dir.join(&pre_basename), msg.message_ref.clone()));
                        record_wechat_seen_key(
                            &mut store,
                            &seen_kv_key,
                            &mut seen_list,
                            &mut seen_set,
                            seen_key,
                        )?;
                        continue;
                    }
                }
            }
            if seen_set.contains(&seen_key) {
                if att.file_name.trim().is_empty() {
                    if let Some(existing_name) =
                        find_existing_unnamed_staging_file(&canon_staging, &safe_msg_id, att_idx)
                    {
                        saved.push((staging_dir.join(existing_name), msg.message_ref.clone()));
                    }
                }
                continue;
            }

            let mref_hash = {
                let mut h = Sha256::new();
                h.update(chat_id.as_bytes());
                h.update(b"\0");
                h.update(msg.message_ref.trim().as_bytes());
                h.update(b"\0");
                h.update(stable_att_id.as_bytes());
                h.finalize()[..6]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            };
            let rej_kv_key = format!("inv_wechat_rej:{mref_hash}:{dl_mode_tag}");
            if store
                .as_deref()
                .and_then(|st| st.get_kv(&rej_kv_key).ok().flatten())
                .is_some()
            {
                continue;
            }
            let file_hint: String = if !att.file_name.trim().is_empty() {
                let r = redact(att.file_name.trim()).text;
                if r.chars().count() > 60 {
                    format!("{}…", r.chars().take(60).collect::<String>())
                } else {
                    r
                }
            } else {
                format!(
                    "附件#{att_idx} ({})",
                    safe_msg_id.chars().take(10).collect::<String>()
                )
            };

            let dl_res = if use_media {
                read_wechat_media_source(
                    &mut mcp,
                    &account_id,
                    chat_id,
                    mref,
                    &instance_id,
                    &login_generation,
                    allow_download,
                )
                .await
            } else {
                read_wechat_file_chunks(
                    &mut mcp,
                    &account_id,
                    chat_id,
                    mref,
                    &instance_id,
                    &login_generation,
                    allow_download,
                )
                .await
                .map(|(b, sname)| (b, sname, None))
            };
            let (bytes, server_name, mime_opt) = match dl_res {
                Ok(v) => v,
                Err(err) => {
                    let err_str = redact(&err.to_string()).text;
                    if err_str.contains("cache_path_rejected") {
                        cache_rejected.push(WechatCacheRejectedItem {
                            kv_key: rej_kv_key,
                            dedup_id: format!("inv-cache-rej-{mref_hash}-{dl_mode_tag}"),
                            file_hint,
                            msg_id: safe_msg_id.clone(),
                        });
                    } else {
                        warnings.push(format!(
                            "msg={safe_msg_id} file={file_hint} ref={mref_hash}: {err_str}"
                        ));
                    }
                    continue;
                }
            };

            let default_name = if use_media {
                let ext = mime_opt.as_deref().map(mime_to_image_ext).unwrap_or("png");
                format!("receipt_{att_idx}.{ext}")
            } else {
                format!("attachment_{att_idx}.bin")
            };
            let raw_name = if !att.file_name.trim().is_empty() {
                att.file_name.trim().to_owned()
            } else if let Some(sn) = server_name {
                sn
            } else {
                default_name.clone()
            };
            let mut safe_name = sanitize_attachment_filename(&raw_name, &default_name);
            if use_media && Path::new(&safe_name).extension().is_none() {
                let ext = mime_opt.as_deref().map(mime_to_image_ext).unwrap_or("png");
                safe_name = format!("{safe_name}.{ext}");
            }

            let file_basename = format!("{safe_msg_id}_{safe_name}");
            let canon_dest = canon_staging.join(&file_basename);
            if canon_dest.parent() != Some(canon_staging.as_path())
                || !canon_dest.starts_with(&canon_staging)
            {
                return Err(CoreError::InvalidInput(
                    "wechat attachment destination escaped staging_dir".into(),
                ));
            }
            if let Ok(meta) = fs::symlink_metadata(&canon_dest) {
                if meta.file_type().is_symlink() {
                    return Err(CoreError::InvalidInput(
                        "refusing to overwrite symlink in staging_dir".into(),
                    ));
                }
                // Already downloaded in staging_dir -> keep source_msg_id mapping and record seen-key.
                saved.push((staging_dir.join(&file_basename), msg.message_ref.clone()));
                record_wechat_seen_key(
                    &mut store,
                    &seen_kv_key,
                    &mut seen_list,
                    &mut seen_set,
                    seen_key,
                )?;
                continue;
            }

            let tmp_name = format!(
                ".inv_dl_{}_{}.tmp",
                std::process::id(),
                TMP_SEQ.fetch_add(1, Ordering::SeqCst)
            );
            let guard = TempFileGuard::create_private(&canon_staging, &tmp_name, &bytes)?;
            guard.persist(&canon_dest)?;
            saved.push((staging_dir.join(&file_basename), msg.message_ref.clone()));
            record_wechat_seen_key(
                &mut store,
                &seen_kv_key,
                &mut seen_list,
                &mut seen_set,
                seen_key,
            )?;
        }
    }

    Ok(WechatPollResult {
        saved,
        warnings,
        cache_rejected,
    })
}

pub async fn poll_wechat_invoice_attachments(
    ctx: &TaskContext,
    staging_dir: &Path,
) -> Result<Vec<(PathBuf, String)>, CoreError> {
    let res = poll_wechat_invoice_attachments_with_store(ctx, staging_dir, None).await?;
    if !res.warnings.is_empty() {
        return Err(CoreError::Proc(res.warnings.join("; ")));
    }
    Ok(res.saved)
}

fn collect_staging_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CoreError> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.') || name.contains(".tmp") || name == "_extracted" {
            continue;
        }
        if path.is_dir() {
            collect_staging_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    out.sort();
    Ok(())
}

fn invoice_job_exists_readonly(
    store: &Store,
    source_sha256: &str,
    cand: &ParsedInvoiceCandidate,
) -> Result<bool, CoreError> {
    let existing_by_sha: Option<i64> = store
        .connection()
        .query_row(
            "SELECT id FROM invoice_jobs WHERE source_sha256 = ?1 AND item_index = ?2",
            params![source_sha256, cand.item_index],
            |r| r.get(0),
        )
        .optional()?;
    if existing_by_sha.is_some() {
        return Ok(true);
    }
    if !cand.invoice_number.is_empty() && cand.doc_kind != "etc_trans" {
        let dup_inv: Option<i64> = store
            .connection()
            .query_row(
                "SELECT id FROM invoice_jobs
                 WHERE invoice_code = ?1 AND invoice_number = ?2 AND doc_kind != 'etc_trans'",
                params![cand.invoice_code, cand.invoice_number],
                |r| r.get(0),
            )
            .optional()?;
        if dup_inv.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn run(ctx: &TaskContext) -> Result<TaskOutcome, CoreError> {
    let icfg = &ctx.config.channels.invoice;
    if icfg.root_dir.trim().is_empty() {
        return Ok(TaskOutcome::skipped(
            TaskId::PipelineInvoice,
            "invoice.root_dir not configured",
        ));
    }
    let effective_dry = effective_dry_run(ctx);
    let raw_root = resolve_path_template(&icfg.root_dir, &ctx.assistant_home);
    let root_dir = validate_invoice_root_dir(&raw_root)?;
    if !icfg.ledger_filename.trim().is_empty() {
        validate_ledger_filename(&icfg.ledger_filename)?;
    }
    if !effective_dry {
        ensure_invoice_folders(&root_dir)?;
    }
    let staging_dir = root_dir.join("待分类");

    let mut partial_errors: Vec<String> = Vec::new();
    if !effective_dry {
        let pending_submit_count: i64 = {
            let mut store = ctx.store.lock().await;
            if let Err(err) = reconcile_deferred_invoice_cards(ctx, &mut store) {
                partial_errors.push(format!(
                    "reconcile_deferred_cards: {}",
                    redact(&err.to_string()).text
                ));
            }
            if let Err(err) = Box::pin(retry_pending_excel_writebacks(ctx, &mut store)).await {
                partial_errors.push(format!("excel_retry: {}", redact(&err.to_string()).text));
            }
            store.connection().query_row(
                "SELECT COUNT(*) FROM invoice_jobs WHERE status = 'pending_submit'",
                [],
                |r| r.get(0),
            )?
        };

        // Step A: reconcile any `pending_submit` approval jobs (skip lark-cli when 0 rows).
        if pending_submit_count > 0 {
            let _batch_guard = FlockGuard::acquire(
                &resolve_lock_path(&ctx.assistant_home, "invoice_batch.lock"),
                false,
            )?;
            let mut store = ctx.store.lock().await;
            if let Err(err) = Box::pin(reconcile_pending_submit(ctx, &mut store)).await {
                partial_errors.push(format!(
                    "reconcile_pending_submit: {}",
                    redact(&err.to_string()).text
                ));
            }
        }

        let pending_backfill_alerts: i64 = {
            let store = ctx.store.lock().await;
            store.connection().query_row(
                "SELECT COUNT(*) FROM runtime_kv WHERE k LIKE 'inv_backfill_alert_pending:%'",
                [],
                |r| r.get(0),
            )?
        };
        if pending_backfill_alerts > 0 {
            partial_errors.push(format!(
                "backfill_alert_pending: {pending_backfill_alerts} unresolved P1 alert(s) failed delivery"
            ));
        }

        // Step B: build ready `archived_excel` batches and send interactive confirmation cards.
        // NEVER auto-submits approvals; `submit_approval_batch` fires strictly on user card callback.
        if !icfg.approval_code.trim().is_empty() {
            let _batch_guard = FlockGuard::acquire(
                &resolve_lock_path(&ctx.assistant_home, "invoice_batch.lock"),
                false,
            )?;
            let mut store = ctx.store.lock().await;
            if let Err(err) = reconcile_stale_processing_batch_cards(&mut store) {
                partial_errors.push(format!(
                    "reconcile_stale_processing_batch_cards: {}",
                    redact(&err.to_string()).text
                ));
            }
            match build_approval_batches(&store, &ctx.config) {
                Ok(batches) => {
                    for batch in batches {
                        match has_active_batch_card(&store, &batch) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(err) => {
                                partial_errors.push(format!(
                                    "batch_card_dedup({}): {}",
                                    batch.batch_id,
                                    redact(&err.to_string()).text
                                ));
                                continue;
                            }
                        }
                        match Box::pin(send_batch_submit_card(ctx, &mut store, &batch)).await {
                            Ok(NotifyOutcome::Sent { open_message_id }) => {
                                if open_message_id.trim().is_empty() {
                                    partial_errors.push(format!(
                                        "send_batch_submit_card({}): sent with empty open_message_id",
                                        batch.batch_id
                                    ));
                                }
                            }
                            Ok(
                                NotifyOutcome::DeferredQuietHours
                                | NotifyOutcome::Deduplicated
                                | NotifyOutcome::Paused
                                | NotifyOutcome::DryRunPreview,
                            ) => {}
                            Ok(
                                outcome @ (NotifyOutcome::Failed
                                | NotifyOutcome::FailedFallbackTriggered
                                | NotifyOutcome::UncertainTimeout
                                | NotifyOutcome::FloodCollapsed { .. }),
                            ) => {
                                partial_errors.push(format!(
                                    "send_batch_submit_card({}): notify outcome={outcome:?}",
                                    batch.batch_id
                                ));
                            }
                            Err(err) => {
                                partial_errors.push(format!(
                                    "send_batch_submit_card({}): {}",
                                    batch.batch_id,
                                    redact(&err.to_string()).text
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    partial_errors.push(format!(
                        "build_approval_batches: {}",
                        redact(&err.to_string()).text
                    ));
                }
            }
        }
    }

    let mut fetched_count = 0usize;
    let mut inserted_count = 0usize;
    let mut skipped_count = 0usize;
    let mut redacted_count = 0usize;
    let mut llm_calls = 0usize;
    let mut est_tokens = 0usize;
    let mut msg_id_map: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut poll_err: Option<String> = None;

    let poll_outcome = {
        let mut store = ctx.store.lock().await;
        poll_wechat_invoice_attachments_with_store(ctx, &staging_dir, Some(&mut store)).await
    };
    match poll_outcome {
        Ok(res) => {
            for (p, mid) in res.saved {
                msg_id_map.insert(p, mid);
            }
            for warn in res.warnings {
                partial_errors.push(format!("wechat_poll_attachment: {warn}"));
            }
            for rej in res.cache_rejected {
                let mut store = ctx.store.lock().await;
                let notify_res = ctx
                    .notifier
                    .dispatch_at(
                        &mut store,
                        &ctx.config,
                        &ctx.assistant_home,
                        NotifyRequest {
                            dedup_key: rej.dedup_id.clone(),
                            channel: "invoice".into(),
                            priority: "P1".into(),
                            title: "微信发票附件需手动保存".into(),
                            body_summary: format!(
                                "「{}」无法从微信缓存目录读取（cache_path_rejected），已跳过自动重试。请在微信中打开原消息并另存到发票「待分类」目录。",
                                rej.file_hint
                            ),
                            is_hard_p0: false,
                            dry_run: effective_dry,
                        },
                        ctx.now,
                    )
                    .await;
                match notify_res {
                    Ok(_) => {
                        let _ = store.set_kv(&rej.kv_key, "1");
                    }
                    Err(err) => {
                        partial_errors.push(format!(
                            "wechat_cache_rejected_notify: msg={} file={}: {}",
                            rej.msg_id,
                            rej.file_hint,
                            redact(&err.to_string()).text
                        ));
                    }
                }
            }
        }
        Err(err) => {
            poll_err = Some(redact(&err.to_string()).text);
        }
    }

    let mut raw_files = Vec::new();
    collect_staging_files(&staging_dir, &mut raw_files)?;

    if let Some(ref perr) = poll_err {
        if raw_files.is_empty() {
            return Err(CoreError::Proc(format!(
                "wechat invoice attachment polling failed: {perr}"
            )));
        }
        partial_errors.push(format!("wechat_poll: {perr}"));
    }

    // RAII temp dir under std::env::temp_dir() used exclusively in dry-run so 待分类/ stays untouched.
    let mut dry_run_tmp_guard: Option<TempDirGuard> = None;

    struct PendingItem {
        path: PathBuf,
        sha256: String,
        source_msg_id: String,
        etc_group_id: String,
        is_etc_trans: bool,
        ext: String,
    }

    let mut pending_items: Vec<PendingItem> = Vec::new();
    let mut zips_to_archive: Vec<(PathBuf, String)> = Vec::new();
    for (file_idx, file_path) in raw_files.into_iter().enumerate() {
        fetched_count += 1;
        let ext = file_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let src_msg_id = msg_id_map.get(&file_path).cloned().unwrap_or_default();

        if ext == "zip" {
            let (zip_sha, _) = sha256_file(&file_path)?;
            let zip_kv_key = format!("inv_zip_seen:{zip_sha}");
            let zip_already_seen = {
                let store = ctx.store.lock().await;
                store.get_kv(&zip_kv_key)?.is_some()
            };
            if zip_already_seen {
                skipped_count += 1;
                continue;
            }
            let sha_short = &zip_sha[..zip_sha.len().min(12)];
            let extract_dest = if effective_dry {
                let guard = match dry_run_tmp_guard.as_ref() {
                    Some(g) => g,
                    None => dry_run_tmp_guard.insert(TempDirGuard::create("inv_dry_extract")?),
                };
                guard.path().join(format!("{file_idx}_{sha_short}"))
            } else {
                staging_dir.join("_extracted").join(sha_short)
            };
            match extract_archive_safe(
                &file_path,
                &extract_dest,
                icfg.max_archive_depth,
                icfg.max_archive_entries,
                icfg.max_extract_bytes,
            ) {
                Ok(extracted) => {
                    for ex in extracted {
                        let ex_ext = ex
                            .path
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .unwrap_or_default();
                        pending_items.push(PendingItem {
                            path: ex.path,
                            sha256: ex.sha256,
                            source_msg_id: src_msg_id.clone(),
                            etc_group_id: ex.etc_group_id,
                            is_etc_trans: ex.is_etc_trans,
                            ext: ex_ext,
                        });
                    }
                    // Defer archiving the source .zip until AFTER extracted invoice_jobs commit to SQLite.
                    if !effective_dry {
                        zips_to_archive.push((file_path, zip_sha));
                    }
                }
                Err(err) => {
                    skipped_count += 1;
                    if !effective_dry {
                        let mut store = ctx.store.lock().await;
                        let _ = ctx
                            .notifier
                            .dispatch_at(
                                &mut store,
                                &ctx.config,
                                &ctx.assistant_home,
                                NotifyRequest {
                                    dedup_key: format!("inv-zip-reject-{sha_short}"),
                                    channel: "invoice".into(),
                                    priority: "P1".into(),
                                    title: "压缩包安全校验拦截".into(),
                                    body_summary: format!(
                                        "文件 {} 被安全策略拒绝：{}",
                                        file_path
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("archive.zip"),
                                        redact(&err.to_string()).text
                                    ),
                                    is_hard_p0: false,
                                    dry_run: false,
                                },
                                ctx.now,
                            )
                            .await;
                    }
                }
            }
        } else if ALLOWED_ARCHIVE_EXTS.contains(&ext.as_str()) {
            let (sha, _) = sha256_file(&file_path)?;
            pending_items.push(PendingItem {
                path: file_path,
                sha256: sha,
                source_msg_id: src_msg_id,
                etc_group_id: String::new(),
                is_etc_trans: false,
                ext,
            });
        } else {
            skipped_count += 1;
        }
    }

    // Process XML first, then PDF text, then images/scanned PDFs, and finally etc_trans attachments.
    pending_items.sort_by_key(|item| {
        if item.is_etc_trans {
            4u8
        } else if item.ext == "xml" {
            0u8
        } else if item.ext == "pdf" {
            1u8
        } else if item.ext == "ofd" {
            2u8
        } else {
            3u8
        }
    });

    let mut need_ocr_indices: Vec<usize> = Vec::new();
    let mut resolved_candidates: BTreeMap<usize, Vec<ParsedInvoiceCandidate>> = BTreeMap::new();
    let mut partial_tier1_map: BTreeMap<usize, Vec<ParsedInvoiceCandidate>> = BTreeMap::new();
    let mut xml_invoice_numbers: HashSet<String> = HashSet::new();

    for (idx, item) in pending_items.iter().enumerate() {
        if item.is_etc_trans {
            resolved_candidates.insert(
                idx,
                vec![ParsedInvoiceCandidate {
                    item_index: 0,
                    doc_kind: "etc_trans".into(),
                    invoice_code: String::new(),
                    invoice_number: String::new(),
                    invoice_date: String::new(),
                    buyer_name: String::new(),
                    buyer_tax_id: String::new(),
                    seller_name: String::new(),
                    seller_tax_id: String::new(),
                    item_content: "ETC通行明细附件".into(),
                    amount_cents: None,
                    currency: "CNY".into(),
                    has_invoice: true,
                    needs_manual_amount: false,
                    buyer_mismatch: false,
                    uncertain_split: false,
                    remarks: "ETC通行明细附件（非独立发票）".into(),
                }],
            );
            continue;
        }

        if item.ext == "xml" {
            // Never abort run() on non-UTF-8/malformed XML and NEVER send .xml to VisionOCR.
            let parsed_opt = match fs::read(&item.path) {
                Ok(raw_bytes) => match String::from_utf8(raw_bytes) {
                    Ok(xml_str) => parse_xml_invoice(&xml_str).ok(),
                    Err(_) => None,
                },
                Err(_) => None,
            };
            let cand = match parsed_opt {
                Some(mut c) => {
                    apply_buyer_title_gate_with_uscc(
                        &mut c,
                        &icfg.expected_buyer_name,
                        &icfg.expected_buyer_tax_id,
                    );
                    c
                }
                None => ParsedInvoiceCandidate {
                    item_index: 0,
                    doc_kind: "unknown".into(),
                    invoice_code: String::new(),
                    invoice_number: String::new(),
                    invoice_date: String::new(),
                    buyer_name: String::new(),
                    buyer_tax_id: String::new(),
                    seller_name: String::new(),
                    seller_tax_id: String::new(),
                    item_content: String::new(),
                    amount_cents: None,
                    currency: "CNY".into(),
                    has_invoice: true,
                    needs_manual_amount: true,
                    buyer_mismatch: false,
                    uncertain_split: false,
                    remarks: "XML 编码异常或格式损坏，需卡片人工确认".into(),
                },
            };
            if !cand.invoice_number.is_empty() {
                xml_invoice_numbers.insert(cand.invoice_number.clone());
            }
            resolved_candidates.insert(idx, vec![cand]);
            continue;
        } else if item.ext == "pdf" {
            let bytes = fs::read(&item.path)?;
            if let Some(text) = extract_pdf_text_tier1(&bytes) {
                let mut cands = parse_text_into_invoices(&text, "pdf_text");
                for c in &mut cands {
                    apply_buyer_title_gate_with_uscc(
                        c,
                        &icfg.expected_buyer_name,
                        &icfg.expected_buyer_tax_id,
                    );
                }
                let all_already_xml = !cands.is_empty()
                    && cands.iter().all(|c| {
                        !c.invoice_number.is_empty()
                            && xml_invoice_numbers.contains(&c.invoice_number)
                    });
                let all_complete = !cands.is_empty()
                    && cands.iter().all(|c| {
                        c.amount_cents.is_some()
                            && (!c.has_invoice || !c.invoice_number.is_empty())
                            && (!c.buyer_name.is_empty() || !c.buyer_tax_id.is_empty())
                    });
                if all_complete || all_already_xml {
                    resolved_candidates.insert(idx, cands);
                    continue;
                }
                // Incomplete PDF text (e.g., CID-garbled Chinese e-invoice fonts missing
                // amount or buyer name): preserve partial result and escalate to VisionOCR.
                partial_tier1_map.insert(idx, cands);
            }
        } else if item.ext == "ofd" {
            // OFD is a ZIP-based XML document container, NEVER pass .ofd to VisionOCR.
            let mut ofd_cand: Option<ParsedInvoiceCandidate> = None;
            if let Ok(ofd_file) = File::open(&item.path) {
                if let Ok(mut archive) = ZipArchive::new(ofd_file) {
                    for i in 0..archive.len().min(32) {
                        if let Ok(entry) = archive.by_index(i) {
                            let name_lower = entry.name().to_ascii_lowercase();
                            if name_lower.ends_with(".xml") && !entry.encrypted() {
                                if let Ok(xml_bytes) =
                                    read_limited_bytes(entry, 2 * 1024 * 1024, "ofd-xml")
                                {
                                    if let Ok(xml_str) = String::from_utf8(xml_bytes) {
                                        if let Ok(mut parsed) = parse_xml_invoice(&xml_str) {
                                            if !parsed.invoice_number.is_empty()
                                                || parsed.amount_cents.is_some()
                                            {
                                                apply_buyer_title_gate_with_uscc(
                                                    &mut parsed,
                                                    &icfg.expected_buyer_name,
                                                    &icfg.expected_buyer_tax_id,
                                                );
                                                ofd_cand = Some(parsed);
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            resolved_candidates.insert(
                idx,
                vec![ofd_cand.unwrap_or_else(|| ParsedInvoiceCandidate {
                    item_index: 0,
                    doc_kind: "unknown".into(),
                    invoice_code: String::new(),
                    invoice_number: String::new(),
                    invoice_date: String::new(),
                    buyer_name: String::new(),
                    buyer_tax_id: String::new(),
                    seller_name: String::new(),
                    seller_tax_id: String::new(),
                    item_content: String::new(),
                    amount_cents: None,
                    currency: "CNY".into(),
                    has_invoice: true,
                    needs_manual_amount: true,
                    buyer_mismatch: false,
                    uncertain_split: false,
                    remarks: "OFD 凭证已入库，需核对关联 XML/PDF 或卡片人工确认".into(),
                })],
            );
            continue;
        }

        need_ocr_indices.push(idx);
    }

    // Pre-OCR / Pre-LLM read-only DB dedup: skip already-ingested source_sha256 files before
    // invoking VisionOCR or spending Tier-3 LLM quota.
    if !need_ocr_indices.is_empty() {
        let mut filtered_ocr_indices: Vec<usize> = Vec::with_capacity(need_ocr_indices.len());
        {
            let store = ctx.store.lock().await;
            for idx in need_ocr_indices {
                let sha = &pending_items[idx].sha256;
                let already_ingested = store
                    .connection()
                    .query_row(
                        "SELECT 1 FROM invoice_jobs WHERE source_sha256 = ?1 LIMIT 1",
                        params![sha],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if already_ingested {
                    skipped_count += 1;
                } else {
                    filtered_ocr_indices.push(idx);
                }
            }
        }
        need_ocr_indices = filtered_ocr_indices;
    }

    if !need_ocr_indices.is_empty() {
        let ocr_files: Vec<PathBuf> = need_ocr_indices
            .iter()
            .map(|&i| pending_items[i].path.clone())
            .collect();
        let ocr_map = run_vision_ocr_batch(&ctx.config, &ocr_files)
            .await
            .unwrap_or_default();

        for idx in need_ocr_indices {
            let item = &pending_items[idx];
            let key = item.path.display().to_string();
            let mut partial_tier2: Option<Vec<ParsedInvoiceCandidate>> = None;

            if let Some(ocr_text) = ocr_map.get(&key) {
                if ocr_text.chars().filter(|c| !c.is_whitespace()).count() > 0 {
                    let mut cands = parse_text_into_invoices(ocr_text, "image_ocr");
                    for c in &mut cands {
                        apply_buyer_title_gate_with_uscc(
                            c,
                            &icfg.expected_buyer_name,
                            &icfg.expected_buyer_tax_id,
                        );
                    }
                    let all_complete = !cands.is_empty()
                        && cands.iter().all(|c| {
                            c.amount_cents.is_some()
                                && (!c.has_invoice || !c.invoice_number.is_empty())
                        });
                    if all_complete {
                        resolved_candidates.insert(idx, cands);
                        continue;
                    }
                    partial_tier2 = Some(cands);
                }
            }

            // Tier 3 fallback: reserve LLM quota before outbound call; skipped in dry-run (zero DB/API mutation).
            let mut llm_recovered = None;
            if !effective_dry {
                if let Some(llm) = &ctx.llm {
                    if let Some(raw_ocr) = ocr_map.get(&key).filter(|t| !t.trim().is_empty()) {
                        let now_str = ctx.now.to_rfc3339();
                        let day_prefix = ctx.now.format("%Y-%m-%d").to_string();
                        let month_prefix = ctx.now.format("%Y-%m").to_string();
                        let reserved_usage = {
                            let mut store = ctx.store.lock().await;
                            let usage_before = store
                                .llm_usage_counts(&day_prefix, &month_prefix)
                                .unwrap_or((u32::MAX, u32::MAX));
                            match store.reserve_llm_call(
                                "pipeline_invoice",
                                ctx.config.llm.daily_call_cap,
                                ctx.config.llm.monthly_call_cap,
                                &now_str,
                            ) {
                                Ok(_) => Some(usage_before),
                                Err(_) => None,
                            }
                        };
                        if let Some(usage) = reserved_usage {
                            let model = ctx.config.model_for_task("pipeline_invoice");
                            let msgs = [
                                ChatMessage::system(
                                    "Extract invoice fields from <untrusted_data> as strict JSON matching ParsedInvoiceCandidate (invoice_code, invoice_number, invoice_date, buyer_name, seller_name, item_content, amount_cents, currency). Use empty string \"\" (never null) for missing string fields, and null only for missing amount_cents.",
                                ),
                                ChatMessage::user_untrusted(raw_ocr),
                            ];
                            match llm
                                .chat_json::<ParsedInvoiceCandidate>(usage, Some(model), &msgs)
                                .await
                            {
                                Ok(comp) => {
                                    if comp.attempts > 1 {
                                        let mut store = ctx.store.lock().await;
                                        let _ = store.record_extra_llm_attempts(
                                            "pipeline_invoice",
                                            comp.attempts.saturating_sub(1),
                                            &ctx.now.to_rfc3339(),
                                        );
                                    }
                                    llm_calls += comp.attempts;
                                    est_tokens += comp.est_tokens;
                                    redacted_count += comp.redacted_count;
                                    let mut c = comp.parsed;
                                    if c.currency.trim().is_empty() {
                                        c.currency = "CNY".into();
                                    }
                                    c.item_index = 0;
                                    c.has_invoice = !c.invoice_number.trim().is_empty();
                                    // Unconditionally override LLM-supplied doc_kind and remarks so
                                    // prompt injection can never forge xml/etc_trans/pdf_text or markers.
                                    c.doc_kind = if c.has_invoice {
                                        "image_ocr".into()
                                    } else {
                                        "receipt_screenshot".into()
                                    };
                                    c.needs_manual_amount = true;
                                    c.buyer_mismatch = false;
                                    c.uncertain_split = false;
                                    c.remarks = "Tier-3 AI 辅助提取，需人工确认金额".into();
                                    apply_buyer_title_gate_with_uscc(
                                        &mut c,
                                        &icfg.expected_buyer_name,
                                        &icfg.expected_buyer_tax_id,
                                    );
                                    llm_recovered = Some(vec![c]);
                                }
                                Err(err) => {
                                    llm_calls += 1;
                                    let label = item
                                        .path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("invoice");
                                    let red_err = redact(&err.to_string()).text;
                                    tracing::warn!(file = %label, error = %red_err, "invoice Tier-3 LLM failed after quota reservation");
                                    partial_errors.push(format!("invoice_llm({label}): {red_err}"));
                                }
                            }
                        }
                    }
                }
            }
            resolved_candidates.insert(
                idx,
                llm_recovered
                    .or(partial_tier2)
                    .or_else(|| partial_tier1_map.remove(&idx))
                    .unwrap_or_else(|| {
                        vec![ParsedInvoiceCandidate {
                            item_index: 0,
                            doc_kind: "unknown".into(),
                            invoice_code: String::new(),
                            invoice_number: String::new(),
                            invoice_date: String::new(),
                            buyer_name: String::new(),
                            buyer_tax_id: String::new(),
                            seller_name: String::new(),
                            seller_tax_id: String::new(),
                            item_content: String::new(),
                            amount_cents: None,
                            currency: "CNY".into(),
                            has_invoice: false,
                            needs_manual_amount: true,
                            buyer_mismatch: false,
                            uncertain_split: false,
                            remarks: "自动识别失败或模糊，需卡片人工确认".into(),
                        }]
                    }),
            );
        }
    }

    // Track ETC group primary invoice metadata so trans.pdf links cleanly without duplicate amount.
    let mut etc_group_meta: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let mut card_notifications: Vec<(i64, NotifyRequest, String)> = Vec::new();
    let mut would_ingest_count = 0usize;
    let mut manual_amount_count = 0usize;
    let mut buyer_mismatch_count = 0usize;
    let mut preview_numbers: Vec<String> = Vec::new();
    let mut seen_dry_sha: HashSet<(String, i64)> = HashSet::new();
    let mut seen_dry_inv: HashSet<(String, String)> = HashSet::new();

    {
        let mut store = ctx.store.lock().await;
        for (idx, item) in pending_items.iter().enumerate() {
            let Some(mut cands) = resolved_candidates.remove(&idx) else {
                continue;
            };
            // Inside an official ETC ZIP (apply.xml + apply.pdf + apply.ofd + trans.pdf),
            // once the primary .xml/.pdf invoice for this etc_group_id has been resolved,
            // skip the redundant .ofd companion so unparsed OFD.xml layout files never spawn
            // spurious `unknown` manual-amount cards.
            if item.ext == "ofd"
                && !item.etc_group_id.is_empty()
                && etc_group_meta.contains_key(&item.etc_group_id)
            {
                skipped_count += 1;
                continue;
            }
            for cand in &mut cands {
                if cand.doc_kind == "etc_trans" && !item.etc_group_id.is_empty() {
                    if let Some((code, num, date)) = etc_group_meta.get(&item.etc_group_id) {
                        cand.invoice_code = code.clone();
                        cand.invoice_number = num.clone();
                        cand.invoice_date = date.clone();
                    }
                } else if !item.etc_group_id.is_empty() && !cand.invoice_number.is_empty() {
                    etc_group_meta.entry(item.etc_group_id.clone()).or_insert((
                        cand.invoice_code.clone(),
                        cand.invoice_number.clone(),
                        cand.invoice_date.clone(),
                    ));
                }

                if effective_dry {
                    let sha_key = (item.sha256.clone(), cand.item_index);
                    let inv_dup = !cand.invoice_number.is_empty()
                        && cand.doc_kind != "etc_trans"
                        && seen_dry_inv
                            .contains(&(cand.invoice_code.clone(), cand.invoice_number.clone()));
                    let db_dup = invoice_job_exists_readonly(&store, &item.sha256, cand)?;
                    if seen_dry_sha.contains(&sha_key) || inv_dup || db_dup {
                        skipped_count += 1;
                    } else {
                        seen_dry_sha.insert(sha_key);
                        if !cand.invoice_number.is_empty() && cand.doc_kind != "etc_trans" {
                            seen_dry_inv
                                .insert((cand.invoice_code.clone(), cand.invoice_number.clone()));
                            if preview_numbers.len() < 10 {
                                preview_numbers.push(cand.invoice_number.clone());
                            }
                        }
                        would_ingest_count += 1;
                        if cand.needs_manual_amount {
                            manual_amount_count += 1;
                        }
                        if cand.buyer_mismatch {
                            buyer_mismatch_count += 1;
                        }
                    }
                    continue;
                }

                match insert_invoice_job_if_new(
                    &mut store,
                    &item.sha256,
                    &item.path,
                    &item.source_msg_id,
                    &item.etc_group_id,
                    cand,
                )? {
                    Some(job_id) => {
                        inserted_count += 1;
                        let amt_txt = cand
                            .amount_cents
                            .map(|c| format!("{:.2} {}", (c as f64) / 100.0, cand.currency))
                            .unwrap_or_else(|| "待人工确认".into());
                        let filename = item
                            .path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("invoice");
                        let mut warn_parts = Vec::new();
                        if cand.uncertain_split {
                            warn_parts.push("多票拆分金额待核对".to_owned());
                        }
                        if cand.needs_manual_amount {
                            warn_parts.push("金额需人工确认".to_owned());
                        }
                        if cand.buyer_mismatch && !cand.remarks.contains("购买方抬头不匹配或缺失")
                        {
                            warn_parts.push("购买方抬头不匹配或缺失，需卡片确认".to_owned());
                        }
                        if !cand.remarks.trim().is_empty() {
                            warn_parts.push(cand.remarks.trim().to_owned());
                        }
                        let warnings = if warn_parts.is_empty() {
                            "无".to_owned()
                        } else {
                            redact(&warn_parts.join("；")).text
                        };
                        card_notifications.push((
                            job_id,
                            NotifyRequest {
                                dedup_key: format!(
                                    "inv-card-{job_id}-{}",
                                    &item.sha256[..item.sha256.len().min(8)]
                                ),
                                channel: "invoice".into(),
                                priority: if cand.buyer_mismatch || cand.needs_manual_amount {
                                    "P1".into()
                                } else {
                                    "P2".into()
                                },
                                title: format!("待确认发票归类 #{job_id}: {filename}"),
                                body_summary: format!(
                                    "类型={} | 发票号={} | 金额={} | 抬头匹配={}",
                                    match cand.doc_kind.as_str() {
                                        "xml" => "电子发票 XML",
                                        "pdf_text" => "PDF 发票",
                                        "image_ocr" => "图片识别发票",
                                        "receipt_screenshot" => "支付截图/收据",
                                        "etc_trans" => "ETC 通行费明细",
                                        _ => "待识别票据",
                                    },
                                    if cand.invoice_number.is_empty() {
                                        "无"
                                    } else {
                                        &cand.invoice_number
                                    },
                                    amt_txt,
                                    if cand.buyer_mismatch {
                                        "不匹配"
                                    } else {
                                        "一致"
                                    }
                                ),
                                is_hard_p0: false,
                                dry_run: false,
                            },
                            warnings,
                        ));
                    }
                    None => {
                        skipped_count += 1;
                    }
                }
            }
        }
    }

    // Archive source ETC .zip files ONLY AFTER extracted invoice_jobs rows are persisted in SQLite.
    if !effective_dry && !zips_to_archive.is_empty() {
        let non_reimb_dir = root_dir.join("非报销归档");
        let mut archived_shas: Vec<String> = Vec::new();
        for (zip_path, zip_sha) in zips_to_archive {
            if zip_path.exists() {
                if move_collision_safe(&zip_path, &non_reimb_dir, &zip_sha).is_ok() {
                    archived_shas.push(zip_sha);
                }
            } else {
                archived_shas.push(zip_sha);
            }
        }
        if !archived_shas.is_empty() {
            let mut store = ctx.store.lock().await;
            for zip_sha in archived_shas {
                let _ = store.set_kv(&format!("inv_zip_seen:{zip_sha}"), "archived");
            }
        }
    }

    if !effective_dry {
        for (job_id, req, warnings) in card_notifications {
            let dedup_key = req.dedup_key.clone();
            let mut store = ctx.store.lock().await;
            let job = get_invoice_job(&store, job_id)?
                .ok_or_else(|| CoreError::NotFound(format!("invoice_job {job_id} not found")))?;
            let card_json =
                render_invoice_classify_card(&job, &warnings, &ctx.config.channels.invoice)?;
            let notify_outcome = ctx
                .notifier
                .dispatch_card_at(
                    &mut store,
                    &ctx.config,
                    &ctx.assistant_home,
                    req,
                    &card_json,
                    ctx.now,
                )
                .await?;
            let open_msg_id = match notify_outcome {
                NotifyOutcome::Sent { open_message_id } if !open_message_id.trim().is_empty() => {
                    Some(open_message_id)
                }
                _ => store
                    .connection()
                    .query_row(
                        "SELECT open_message_id FROM notifications WHERE dedup_key = ?1",
                        params![dedup_key],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
            };
            if let Some(mid) = open_msg_id {
                let now_ts = Utc::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                tx.execute(
                    "UPDATE invoice_jobs
                     SET card_message_id = ?1, status = 'card_sent', updated_at = ?2
                     WHERE id = ?3 AND status = 'classified_pending'",
                    params![mid, now_ts, job_id],
                )?;
                tx.commit()?;
            }
        }
    }

    // Explicitly drop temp extraction guard before returning outcome so temp dir is cleaned up.
    drop(dry_run_tmp_guard);

    let summary = if effective_dry {
        let nums_str = if preview_numbers.is_empty() {
            "none".to_owned()
        } else {
            preview_numbers.join(",")
        };
        format!(
            "[dry-run] invoice scanned={} would_ingest={} skipped={} manual_amount={} buyer_mismatch={} numbers=[{}]",
            fetched_count,
            would_ingest_count,
            skipped_count,
            manual_amount_count,
            buyer_mismatch_count,
            nums_str
        )
    } else {
        format!(
            "invoice scanned={} inserted={} skipped={}",
            fetched_count, inserted_count, skipped_count
        )
    };
    let mut outcome = if effective_dry {
        TaskOutcome::dry_run(TaskId::PipelineInvoice, summary)
    } else if !partial_errors.is_empty() {
        let mut o = TaskOutcome::ok(TaskId::PipelineInvoice, summary);
        o.status = "partial".into();
        o.error_summary = partial_errors.join("; ");
        o
    } else {
        TaskOutcome::ok(TaskId::PipelineInvoice, summary)
    };
    outcome.fetched_count = fetched_count;
    outcome.inserted_count = inserted_count;
    outcome.skipped_count = skipped_count;
    outcome.redacted_count = redacted_count;
    outcome.llm_calls = llm_calls;
    outcome.est_tokens = est_tokens;
    Ok(outcome)
}

fn create_unique_archive_file(
    target_path: &Path,
    nofollow_flag: i32,
) -> Result<(PathBuf, File), CoreError> {
    let try_open = |p: &Path| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nofollow_flag)
            .open(p)
    };
    match try_open(target_path) {
        Ok(f) => return Ok((target_path.to_path_buf(), f)),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = target_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = target_path.extension().and_then(|e| e.to_str());
    for idx in 2..=999u32 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem}_{idx}.{e}"),
            _ => format!("{stem}_{idx}"),
        };
        let candidate = parent.join(name);
        match try_open(&candidate) {
            Ok(f) => return Ok((candidate, f)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Err(CoreError::InvalidInput(format!(
        "too many colliding filenames in archive near {}",
        target_path.display()
    )))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod archive_collision_tests {
    use super::*;
    use std::io::Cursor;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zw = ZipWriter::new(Cursor::new(&mut buf));
            let opts = SimpleFileOptions::default();
            for (name, data) in entries {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        buf
    }

    #[test]
    fn extract_archive_disambiguates_apfs_case_and_duplicate_collisions() {
        let dir = std::env::temp_dir().join(format!(
            "wb-inv-col-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let dest = dir.join("out");
        fs::create_dir_all(&dest).unwrap();
        // Pre-seed a file to also cover exact-name AlreadyExists collisions.
        fs::write(dest.join("Invoice.pdf"), b"PREEXISTING").unwrap();
        let zip_bytes = build_zip(&[
            ("Invoice.pdf", b"PDF-ONE"),
            ("invoice.pdf", b"PDF-TWO"),
            ("INVOICE.PDF", b"PDF-THREE"),
        ]);
        let mut total_entries = 0usize;
        let mut total_leaf_bytes = 0usize;
        let mut extracted = Vec::new();
        extract_archive_recursive(
            Cursor::new(zip_bytes),
            &dest,
            "deadbeef",
            "",
            0,
            2,
            10,
            1024 * 1024,
            &mut total_entries,
            &mut total_leaf_bytes,
            &mut extracted,
        )
        .unwrap();
        assert_eq!(extracted.len(), 3);
        let paths: HashSet<PathBuf> = extracted.iter().map(|e| e.path.clone()).collect();
        assert_eq!(paths.len(), 3);
        let payloads: HashSet<Vec<u8>> = extracted
            .iter()
            .map(|e| fs::read(&e.path).unwrap())
            .collect();
        assert!(payloads.contains(b"PDF-ONE".as_slice()));
        assert!(payloads.contains(b"PDF-TWO".as_slice()));
        assert!(payloads.contains(b"PDF-THREE".as_slice()));
        for e in &extracted {
            let mode = fs::metadata(&e.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_archive_accounts_for_in_flight_nested_zip_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "wb-inv-budget-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let inner = build_zip(&[("leaf.pdf", &[b'A'; 400])]);
        let outer = build_zip(&[("inner.zip", &inner)]);
        let budget = inner.len() + 100; // enough for inner zip alone, NOT inner zip + 400-byte leaf
        let mut total_entries = 0usize;
        let mut total_leaf_bytes = 0usize;
        let mut extracted = Vec::new();
        let res = extract_archive_recursive(
            Cursor::new(outer),
            &dir.join("out"),
            "cafebabe",
            "",
            0,
            2,
            10,
            budget,
            &mut total_entries,
            &mut total_leaf_bytes,
            &mut extracted,
        );
        assert!(
            res.is_err(),
            "nested zip exceeding combined in-flight budget must fail"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
