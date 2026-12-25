use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::NaiveTime;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::llm_client::validate_endpoint_url;
use crate::state::{atomic_write_bytes_unlocked, resolve_lock_path, FlockGuard};
use crate::{CoreError, Result};

const MAX_CONFIG_SNAPSHOTS: usize = 10;

pub fn resolve_assistant_home() -> PathBuf {
    if let Ok(val) = std::env::var("ASSISTANT_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local-ai-workbench")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub schema_version: u32,
    pub global: GlobalConfig,
    pub llm: LlmConfig,
    #[serde(default)]
    pub tasks: BTreeMap<String, TaskConfig>,
    pub channels: ChannelsConfig,
    #[serde(default)]
    pub groups: GroupsConfig,
    #[serde(default)]
    pub persona: PersonaConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonaConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_persona_evidence_threshold")]
    pub evidence_threshold: u32,
    #[serde(default)]
    pub audience_overrides: BTreeMap<String, String>,
    #[serde(default)]
    pub self_aliases: Vec<String>,
}

impl Default for PersonaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            evidence_threshold: default_persona_evidence_threshold(),
            audience_overrides: BTreeMap::new(),
            self_aliases: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalConfig {
    #[serde(default)]
    pub paused: bool,
    #[serde(default = "default_notify_window")]
    pub notify_window: String,
    #[serde(default = "default_true")]
    pub allow_hard_p0_night: bool,
    #[serde(default = "default_flood_msgs")]
    pub flood_threshold_msgs: u32,
    #[serde(default = "default_flood_hours")]
    pub flood_threshold_hours: u32,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_tasks: u32,
    #[serde(default = "default_true")]
    pub redact_outbound: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub ipc_socket_path: Option<String>,
    #[serde(default)]
    pub workspace_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    pub base_url: String,
    pub default_model: String,
    #[serde(default)]
    pub task_models: BTreeMap<String, String>,
    #[serde(default = "default_daily_cap")]
    pub daily_call_cap: u32,
    #[serde(default = "default_monthly_cap")]
    pub monthly_call_cap: u32,
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: usize,
    #[serde(default = "default_llm_max_output_tokens")]
    pub max_output_tokens: u32,
    #[serde(default = "default_triage_prompt_max_bytes")]
    pub triage_prompt_max_bytes: usize,
    #[serde(default = "default_triage_hist_limit_per_chat")]
    pub triage_hist_limit_per_chat: usize,
    #[serde(default = "default_triage_new_events_per_group")]
    pub triage_new_events_per_group: usize,
    #[serde(default = "default_llm_timeout")]
    pub timeout_sec: u64,
    #[serde(default)]
    pub allow_insecure_local_test: bool,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.example.com/v1".into(),
            default_model: "gpt-4o-mini".into(),
            task_models: BTreeMap::new(),
            daily_call_cap: default_daily_cap(),
            monthly_call_cap: default_monthly_cap(),
            max_response_bytes: default_max_response_bytes(),
            max_output_tokens: default_llm_max_output_tokens(),
            triage_prompt_max_bytes: default_triage_prompt_max_bytes(),
            triage_hist_limit_per_chat: default_triage_hist_limit_per_chat(),
            triage_new_events_per_group: default_triage_new_events_per_group(),
            timeout_sec: default_llm_timeout(),
            allow_insecure_local_test: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_interval_sec")]
    pub interval_sec: u64,
    #[serde(default = "default_task_timeout_sec")]
    pub timeout_sec: u64,
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub wechat: WechatConfig,
    #[serde(default)]
    pub whatsapp: WhatsappConfig,
    #[serde(default)]
    pub feishu: FeishuConfig,
    #[serde(default)]
    pub dev: DevConfig,
    #[serde(default)]
    pub invoice: InvoiceConfig,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub integrations: IntegrationsConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WechatConfig {
    #[serde(default)]
    pub mcp_url: String,
    #[serde(default)]
    pub wave1_chat_ids: Vec<String>,
    #[serde(default)]
    pub wave2_chat_ids: Vec<String>,
    #[serde(default)]
    pub wave3_chat_ids: Vec<String>,
    #[serde(default)]
    pub excluded_chat_ids: Vec<String>,
    #[serde(default)]
    pub excluded_names: Vec<String>,
    #[serde(default)]
    pub whitelist_dm_ids: Vec<String>,
    #[serde(default)]
    pub excluded_tags: Vec<String>,
    #[serde(default)]
    pub p0_keywords: Vec<String>,
    #[serde(default)]
    pub p1_keywords: Vec<String>,
    #[serde(default)]
    pub attachment_keywords: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WhatsappConfig {
    #[serde(default)]
    pub db_path: String,
    #[serde(default)]
    pub whitelist_jids: Vec<String>,
    #[serde(default = "default_whatsapp_batch")]
    pub max_batch_rows: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FeishuConfig {
    #[serde(default)]
    pub bot_app_id: String,
    #[serde(default)]
    pub user_open_id: String,
    #[serde(default)]
    pub self_email: String,
    #[serde(default)]
    pub public_mailboxes: Vec<String>,
    #[serde(default)]
    pub internal_mail_domains: Vec<String>,
    #[serde(default)]
    pub external_chat_ids: Vec<String>,
    #[serde(default)]
    pub monitored_chat_ids: Vec<String>,
    #[serde(default)]
    pub mdm_chat_id: String,
    #[serde(default)]
    pub p0_keywords: Vec<String>,
    #[serde(default)]
    pub p1_keywords: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevConfig {
    #[serde(default)]
    pub github_orgs: Vec<String>,
    #[serde(default)]
    pub github_users: Vec<String>,
    #[serde(default)]
    pub github_repos: Vec<String>,
    #[serde(default)]
    pub include_participating: bool,
    #[serde(default)]
    pub local_git_roots: Vec<String>,
    #[serde(default = "default_local_git_max_depth")]
    pub local_git_max_depth: u32,
    #[serde(default)]
    pub local_git_exclude_dirs: Vec<String>,
    #[serde(default)]
    pub projects_doc_path: String,
    #[serde(default)]
    pub ignore_ci_activity: bool,
}

impl Default for DevConfig {
    fn default() -> Self {
        Self {
            github_orgs: Vec::new(),
            github_users: Vec::new(),
            github_repos: Vec::new(),
            include_participating: false,
            local_git_roots: Vec::new(),
            local_git_max_depth: default_local_git_max_depth(),
            local_git_exclude_dirs: Vec::new(),
            projects_doc_path: String::new(),
            ignore_ci_activity: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InvoiceWidgetsConfig {
    #[serde(default)]
    pub expense_type: String,
    #[serde(default)]
    pub expense_content: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub attachment: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InvoiceConfig {
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub root_dir: String,
    #[serde(default)]
    pub ledger_filename: String,
    #[serde(default)]
    pub expected_buyer_name: String,
    #[serde(default)]
    pub expected_buyer_tax_id: String,
    #[serde(default)]
    pub approval_code: String,
    #[serde(default)]
    pub widgets: InvoiceWidgetsConfig,
    #[serde(default = "default_archive_depth")]
    pub max_archive_depth: u32,
    #[serde(default = "default_extract_bytes")]
    pub max_extract_bytes: usize,
    #[serde(default = "default_archive_entries")]
    pub max_archive_entries: usize,
    #[serde(default)]
    pub expense_type_options: Vec<String>,
    #[serde(default)]
    pub expense_content_options: Vec<String>,
    #[serde(default)]
    pub payment_method_options: Vec<String>,
    #[serde(default)]
    pub offset_folder_options: Vec<String>,
    #[serde(default)]
    pub allow_wechat_download: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceConfig {
    #[serde(default = "default_voice_engine")]
    pub engine: String,
    #[serde(default = "default_voice_language")]
    pub language: String,
    #[serde(default = "default_true")]
    pub priority_feishu_minutes: bool,
    #[serde(default = "default_sense_voice_model_dir")]
    pub sense_voice_model_dir: String,
    #[serde(default = "default_true")]
    pub diarization_enabled: bool,
    #[serde(default = "default_segmentation_model_path")]
    pub segmentation_model_path: String,
    #[serde(default = "default_speaker_embedding_model_path")]
    pub speaker_embedding_model_path: String,
    #[serde(default = "default_voiceprint_match_threshold")]
    pub voiceprint_match_threshold: f32,
    #[serde(default = "default_hotword_replace_threshold")]
    pub hotword_replace_threshold: f32,
    #[serde(default = "default_hotword_hint_threshold")]
    pub hotword_hint_threshold: f32,
    #[serde(default)]
    pub hotword_blacklist: Vec<String>,
    #[serde(default)]
    pub hotword_aliases: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub whisper_model_path: String,
    #[serde(default)]
    pub hotwords_prompt: String,
    #[serde(default = "default_segment_threshold_sec")]
    pub segment_threshold_sec: u64,
    #[serde(default = "default_short_threshold_sec")]
    pub short_threshold_sec: u64,
    #[serde(default = "default_short_threshold_chars")]
    pub short_threshold_chars: usize,
    #[serde(default)]
    pub sensitive_keywords: Vec<String>,
    #[serde(default)]
    pub excluded_topics: Vec<String>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            engine: default_voice_engine(),
            language: default_voice_language(),
            priority_feishu_minutes: true,
            sense_voice_model_dir: default_sense_voice_model_dir(),
            diarization_enabled: true,
            segmentation_model_path: default_segmentation_model_path(),
            speaker_embedding_model_path: default_speaker_embedding_model_path(),
            voiceprint_match_threshold: default_voiceprint_match_threshold(),
            hotword_replace_threshold: default_hotword_replace_threshold(),
            hotword_hint_threshold: default_hotword_hint_threshold(),
            hotword_blacklist: Vec::new(),
            hotword_aliases: BTreeMap::new(),
            whisper_model_path: String::new(),
            hotwords_prompt: String::new(),
            segment_threshold_sec: default_segment_threshold_sec(),
            short_threshold_sec: default_short_threshold_sec(),
            short_threshold_chars: default_short_threshold_chars(),
            sensitive_keywords: Vec::new(),
            excluded_topics: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationsConfig {
    #[serde(default = "default_swift_helper")]
    pub swift_helper_bin: String,
    #[serde(default = "default_python_bin")]
    pub python_bin: String,
    #[serde(default = "default_lark_cli_bin")]
    pub lark_cli_bin: String,
    #[serde(default = "default_gh_bin")]
    pub gh_bin: String,
    #[serde(default = "default_ffmpeg_bin")]
    pub ffmpeg_bin: String,
    #[serde(default = "default_whisper_cli_bin")]
    pub whisper_cli_bin: String,
    #[serde(default = "default_sherpa_onnx_bin_dir")]
    pub sherpa_onnx_bin_dir: String,
}

impl Default for IntegrationsConfig {
    fn default() -> Self {
        Self {
            swift_helper_bin: default_swift_helper(),
            python_bin: default_python_bin(),
            lark_cli_bin: default_lark_cli_bin(),
            gh_bin: default_gh_bin(),
            ffmpeg_bin: default_ffmpeg_bin(),
            whisper_cli_bin: default_whisper_cli_bin(),
            sherpa_onnx_bin_dir: default_sherpa_onnx_bin_dir(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupsConfig {
    #[serde(default)]
    pub g1_products: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub g2_supply: Vec<String>,
    #[serde(default)]
    pub g3_customers: Vec<String>,
    #[serde(default)]
    pub g4_mgmt: Vec<String>,
    #[serde(default)]
    pub g5_invoice: Vec<String>,
}

fn default_notify_window() -> String {
    "09:00-23:00".into()
}
fn default_flood_msgs() -> u32 {
    50
}
fn default_flood_hours() -> u32 {
    6
}
fn default_max_concurrent() -> u32 {
    2
}
fn default_true() -> bool {
    true
}
fn default_persona_evidence_threshold() -> u32 {
    3
}
fn default_daily_cap() -> u32 {
    120
}
fn default_monthly_cap() -> u32 {
    2500
}
pub const DEFAULT_LLM_MAX_RESPONSE_BYTES: usize = 8_388_608;
pub const DEFAULT_LLM_MAX_OUTPUT_TOKENS: u32 = 65_536;
pub const DEFAULT_TRIAGE_PROMPT_MAX_BYTES: usize = 400_000;
pub const DEFAULT_TRIAGE_HIST_LIMIT_PER_CHAT: usize = 50;
pub const DEFAULT_TRIAGE_NEW_EVENTS_PER_GROUP: usize = 100;
pub const DEFAULT_LLM_TIMEOUT_SEC: u64 = 180;

fn default_max_response_bytes() -> usize {
    DEFAULT_LLM_MAX_RESPONSE_BYTES
}
fn default_llm_max_output_tokens() -> u32 {
    DEFAULT_LLM_MAX_OUTPUT_TOKENS
}
fn default_triage_prompt_max_bytes() -> usize {
    DEFAULT_TRIAGE_PROMPT_MAX_BYTES
}
fn default_triage_hist_limit_per_chat() -> usize {
    DEFAULT_TRIAGE_HIST_LIMIT_PER_CHAT
}
fn default_triage_new_events_per_group() -> usize {
    DEFAULT_TRIAGE_NEW_EVENTS_PER_GROUP
}
fn default_llm_timeout() -> u64 {
    DEFAULT_LLM_TIMEOUT_SEC
}
fn default_interval_sec() -> u64 {
    900
}
fn default_task_timeout_sec() -> u64 {
    120
}
fn default_whatsapp_batch() -> u32 {
    500
}
fn default_local_git_max_depth() -> u32 {
    4
}
fn default_archive_depth() -> u32 {
    2
}
fn default_extract_bytes() -> usize {
    30 * 1024 * 1024
}
fn default_archive_entries() -> usize {
    500
}
fn default_segment_threshold_sec() -> u64 {
    1800
}
fn default_short_threshold_sec() -> u64 {
    60
}
fn default_short_threshold_chars() -> usize {
    150
}
fn default_swift_helper() -> String {
    "workbench-helper".into()
}
fn default_python_bin() -> String {
    "python3".into()
}
fn default_lark_cli_bin() -> String {
    "lark-cli".into()
}
fn default_gh_bin() -> String {
    "gh".into()
}
fn default_ffmpeg_bin() -> String {
    "ffmpeg".into()
}
fn default_whisper_cli_bin() -> String {
    "whisper-cli".into()
}
fn default_sherpa_onnx_bin_dir() -> String {
    "$ASSISTANT_HOME/sherpa-onnx/bin".into()
}
fn default_voice_engine() -> String {
    "sense_voice".into()
}
fn default_voice_language() -> String {
    "auto".into()
}
fn default_sense_voice_model_dir() -> String {
    "$ASSISTANT_HOME/models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09".into()
}
fn default_segmentation_model_path() -> String {
    "$ASSISTANT_HOME/models/sherpa-onnx-pyannote-segmentation-3-0/model.int8.onnx".into()
}
fn default_speaker_embedding_model_path() -> String {
    "$ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx".into()
}
fn default_voiceprint_match_threshold() -> f32 {
    0.62
}
fn default_hotword_replace_threshold() -> f32 {
    0.85
}
fn default_hotword_hint_threshold() -> f32 {
    0.60
}

fn replace_env_var_token(input: &str, var_name: &str, value: &str) -> String {
    let braced = format!("${{{var_name}}}");
    let step1 = input.replace(&braced, value);

    let bare = format!("${var_name}");
    if !step1.contains(&bare) {
        return step1;
    }

    let bytes = step1.as_bytes();
    let needle = bare.as_bytes();
    let mut out = String::with_capacity(step1.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(needle) {
            let after = i + needle.len();
            let boundary_ok = bytes
                .get(after)
                .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'));
            if boundary_ok {
                out.push_str(value);
                i = after;
                continue;
            }
        }
        if let Some(ch) = step1[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

pub fn resolve_path_template(raw: &str, assistant_home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let home_clean = if home.len() > 1 {
        home.trim_end_matches('/')
    } else {
        home.as_str()
    };
    let assistant_raw = assistant_home.to_string_lossy();
    let assistant_clean = if assistant_raw.len() > 1 {
        assistant_raw.trim_end_matches('/')
    } else {
        assistant_raw.as_ref()
    };

    let tilde_expanded = if trimmed == "~" {
        home_clean.to_owned()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        format!("{home_clean}/{rest}")
    } else {
        trimmed.to_owned()
    };

    let with_assistant = replace_env_var_token(&tilde_expanded, "ASSISTANT_HOME", assistant_clean);
    let with_home = replace_env_var_token(&with_assistant, "HOME", home_clean);
    PathBuf::from(with_home)
}

pub fn normalize_and_resolve_path(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let abs = if path.is_relative() {
        std::env::current_dir().ok()?.join(path)
    } else {
        path.to_path_buf()
    };

    let mut lexical = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => lexical.push(p.as_os_str()),
            Component::RootDir => lexical.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !lexical.pop() {
                    return None;
                }
            }
            Component::Normal(seg) => lexical.push(seg),
        }
    }
    if lexical.as_os_str().is_empty() {
        return None;
    }

    // Walk up until we find an existing ancestor to canonicalize (resolving symlinks
    // and macOS /var -> /private/var, /tmp -> /private/tmp), then re-append tail segments.
    let mut probe = lexical.clone();
    let mut tail = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(&probe) {
            let mut resolved = canon;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return Some(resolved);
        }
        let Some(name) = probe.file_name().map(std::ffi::OsStr::to_os_string) else {
            return Some(lexical);
        };
        tail.push(name);
        if !probe.pop() {
            return Some(lexical);
        }
    }
}

fn is_forbidden_system_dir(path: &Path) -> bool {
    const FORBIDDEN: &[&str] = &[
        "/",
        "/tmp",
        "/private/tmp",
        "/var",
        "/private/var",
        "/var/tmp",
        "/private/var/tmp",
        "/etc",
        "/private/etc",
        "/usr",
        "/System",
        "/Library",
    ];
    if FORBIDDEN.iter().any(|f| path == Path::new(f)) {
        return true;
    }
    if let Ok(home) = std::env::var("HOME") {
        if let Some(canon_home) = normalize_and_resolve_path(Path::new(&home)) {
            if path == canon_home {
                return true;
            }
        }
    }
    false
}

const FORBIDDEN_SYSTEM_PREFIXES: &[&str] = &[
    "/etc",
    "/private/etc",
    "/usr",
    "/System",
    "/Library",
    "/bin",
    "/sbin",
    "/dev",
    "/private/var/db",
    "/private/var/root",
];

/// Returns `true` if `path` cannot be normalized or resolves to a forbidden system
/// directory/prefix, `$HOME`, `$HOME/Library`, or `assistant_home` itself
/// (allowing normal user subdirectories and nested test temp dirs).
pub fn is_forbidden_scan_root(path: &Path, assistant_home: Option<&Path>) -> bool {
    let Some(resolved) = normalize_and_resolve_path(path) else {
        return true;
    };
    if is_forbidden_system_dir(&resolved)
        || resolved == Path::new("/Volumes")
        || resolved == Path::new("/Users")
    {
        return true;
    }
    if FORBIDDEN_SYSTEM_PREFIXES
        .iter()
        .any(|prefix| resolved.starts_with(prefix))
    {
        return true;
    }
    if let Ok(home) = std::env::var("HOME") {
        if let Some(canon_home) = normalize_and_resolve_path(Path::new(&home)) {
            if resolved.starts_with(canon_home.join("Library")) {
                return true;
            }
        }
    }
    if let Some(ah) = assistant_home {
        if let Some(canon_ah) = normalize_and_resolve_path(ah) {
            if resolved == canon_ah {
                return true;
            }
        }
    }
    false
}

/// Returns `true` ONLY when `dir` resolves inside `assistant_home` or
/// `~/Library/Application Support/LocalAIWorkbench`, preventing accidental `chmod 0700 /tmp`.
pub fn validate_managed_dir_for_chmod(dir: &Path, assistant_home: &Path) -> bool {
    let Some(resolved_dir) = normalize_and_resolve_path(dir) else {
        return false;
    };
    if is_forbidden_system_dir(&resolved_dir) {
        return false;
    }

    if let Some(resolved_home) = normalize_and_resolve_path(assistant_home) {
        if !is_forbidden_system_dir(&resolved_home) && resolved_dir.starts_with(&resolved_home) {
            return true;
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            let app_support = PathBuf::from(trimmed)
                .join("Library")
                .join("Application Support")
                .join("LocalAIWorkbench");
            if let Some(resolved_app_support) = normalize_and_resolve_path(&app_support) {
                if resolved_dir.starts_with(&resolved_app_support) {
                    return true;
                }
            }
        }
    }

    false
}

/// Validates that `root_dir` is a safe user or nested temp directory (rejecting `/`,
/// `/tmp`, `/private/tmp`, `/etc`, `/usr`, `/System`, `/Library`, `$HOME` itself,
/// and subtrees inside system directories) while permitting normal user subdirs and
/// nested test temp dirs such as `/var/folders/.../wb_...` or `/tmp/wb_...`.
pub fn validate_invoice_root_dir(root_dir: &Path) -> Result<PathBuf> {
    if root_dir.as_os_str().is_empty() {
        return Err(CoreError::ConfigInvalid(
            "invoice.root_dir must not be empty".into(),
        ));
    }
    let resolved = normalize_and_resolve_path(root_dir).ok_or_else(|| {
        CoreError::ConfigInvalid(format!(
            "invoice.root_dir could not be resolved: {}",
            root_dir.display()
        ))
    })?;
    if is_forbidden_system_dir(&resolved) || resolved == Path::new("/Volumes") {
        return Err(CoreError::ConfigInvalid(format!(
            "invoice.root_dir '{}' resolves to forbidden system/home root '{}'",
            root_dir.display(),
            resolved.display()
        )));
    }
    if FORBIDDEN_SYSTEM_PREFIXES
        .iter()
        .any(|prefix| resolved.starts_with(prefix))
    {
        return Err(CoreError::ConfigInvalid(format!(
            "invoice.root_dir '{}' resolves inside forbidden system directory '{}'",
            root_dir.display(),
            resolved.display()
        )));
    }
    if let Ok(home) = std::env::var("HOME") {
        if let Some(canon_home) = normalize_and_resolve_path(Path::new(&home)) {
            if resolved.starts_with(canon_home.join("Library")) {
                return Err(CoreError::ConfigInvalid(format!(
                    "invoice.root_dir '{}' resolves inside forbidden $HOME/Library directory '{}'",
                    root_dir.display(),
                    resolved.display()
                )));
            }
        }
    }
    Ok(resolved)
}

/// Validates optional Feishu Card 2.0 `select_static` option lists.
pub fn validate_card_select_options(field: &str, opts: &[String]) -> Result<()> {
    if opts.len() > 50 {
        return Err(CoreError::ConfigInvalid(format!(
            "{field} must contain at most 50 options, got {}",
            opts.len()
        )));
    }
    let mut seen: Vec<&str> = Vec::with_capacity(opts.len());
    for raw in opts {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > 64
            || trimmed.chars().any(char::is_control)
        {
            return Err(CoreError::ConfigInvalid(format!(
                "{field} contains invalid option '{raw}' (must be 1..=64 non-control chars)"
            )));
        }
        if seen.contains(&trimmed) {
            return Err(CoreError::ConfigInvalid(format!(
                "{field} contains duplicate option '{trimmed}'"
            )));
        }
        seen.push(trimmed);
    }
    Ok(())
}

/// Validates that `name` is a single safe `.xlsx` filename without path separators,
/// traversal segments, control characters, or hidden/lock-file prefixes.
pub fn validate_ledger_filename(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
        || trimmed.starts_with('.')
        || trimmed.starts_with("~$")
        || trimmed.chars().any(char::is_control)
    {
        return Err(CoreError::ConfigInvalid(format!(
            "invalid invoice.ledger_filename '{name}'"
        )));
    }
    if trimmed.len() <= 5 || !trimmed.to_ascii_lowercase().ends_with(".xlsx") {
        return Err(CoreError::ConfigInvalid(format!(
            "invoice.ledger_filename must end with .xlsx, got '{name}'"
        )));
    }
    let valid_single = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|base| base == trimmed);
    if !valid_single {
        return Err(CoreError::ConfigInvalid(format!(
            "invoice.ledger_filename must be a single filename: '{name}'"
        )));
    }
    Ok(trimmed.to_owned())
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.eq_ignore_ascii_case("localhost") || trimmed == "127.0.0.1" || trimmed == "::1"
}

pub fn parse_notify_window(spec: &str) -> Result<(NaiveTime, NaiveTime)> {
    let parts: Vec<&str> = spec.trim().split('-').collect();
    if parts.len() != 2 {
        return Err(CoreError::ConfigInvalid(format!(
            "notify_window must be HH:MM-HH:MM, got: {spec}"
        )));
    }
    let start = NaiveTime::parse_from_str(parts[0].trim(), "%H:%M").map_err(|_| {
        CoreError::ConfigInvalid(format!("invalid notify_window start: {}", parts[0]))
    })?;
    let end = NaiveTime::parse_from_str(parts[1].trim(), "%H:%M").map_err(|_| {
        CoreError::ConfigInvalid(format!("invalid notify_window end: {}", parts[1]))
    })?;
    if start == end {
        return Err(CoreError::ConfigInvalid(format!(
            "notify_window start and end must differ, got: {spec}"
        )));
    }
    Ok((start, end))
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1 {
            return Err(CoreError::ConfigInvalid(format!(
                "unsupported schema_version: {} (expected 1)",
                self.schema_version
            )));
        }
        if !self.global.redact_outbound {
            return Err(CoreError::ConfigInvalid(
                "global.redact_outbound must be true (fail-closed)".into(),
            ));
        }
        parse_notify_window(&self.global.notify_window)?;
        if self.global.flood_threshold_msgs == 0 {
            return Err(CoreError::ConfigInvalid(
                "global.flood_threshold_msgs must be > 0".into(),
            ));
        }
        if self.global.flood_threshold_hours == 0 {
            return Err(CoreError::ConfigInvalid(
                "global.flood_threshold_hours must be > 0".into(),
            ));
        }
        if !(1..=4).contains(&self.global.max_concurrent_tasks) {
            return Err(CoreError::ConfigInvalid(format!(
                "global.max_concurrent_tasks must be in 1..=4, got {}",
                self.global.max_concurrent_tasks
            )));
        }

        validate_endpoint_url(&self.llm.base_url, self.llm.allow_insecure_local_test)
            .map_err(|e| CoreError::ConfigInvalid(e.to_string()))?;
        if self.llm.default_model.trim().is_empty() {
            return Err(CoreError::ConfigInvalid(
                "llm.default_model must not be empty".into(),
            ));
        }
        if self.llm.timeout_sec == 0 {
            return Err(CoreError::ConfigInvalid(
                "llm.timeout_sec must be > 0".into(),
            ));
        }
        if self.llm.monthly_call_cap > 0 && self.llm.daily_call_cap > self.llm.monthly_call_cap {
            return Err(CoreError::ConfigInvalid(format!(
                "llm.daily_call_cap ({}) must be <= llm.monthly_call_cap ({})",
                self.llm.daily_call_cap, self.llm.monthly_call_cap
            )));
        }
        if self.llm.max_response_bytes != 0
            && !(1_024..=67_108_864).contains(&self.llm.max_response_bytes)
        {
            return Err(CoreError::ConfigInvalid(format!(
                "llm.max_response_bytes must be 0 or in 1024..=67108864, got {}",
                self.llm.max_response_bytes
            )));
        }
        if self.llm.max_output_tokens != 0 && !(256..=131_072).contains(&self.llm.max_output_tokens)
        {
            return Err(CoreError::ConfigInvalid(format!(
                "llm.max_output_tokens must be 0 or in 256..=131072, got {}",
                self.llm.max_output_tokens
            )));
        }
        if !(2_048..=4_000_000).contains(&self.llm.triage_prompt_max_bytes) {
            return Err(CoreError::ConfigInvalid(format!(
                "llm.triage_prompt_max_bytes must be in 2048..=4000000, got {}",
                self.llm.triage_prompt_max_bytes
            )));
        }
        if !(1..=500).contains(&self.llm.triage_hist_limit_per_chat) {
            return Err(CoreError::ConfigInvalid(format!(
                "llm.triage_hist_limit_per_chat must be in 1..=500, got {}",
                self.llm.triage_hist_limit_per_chat
            )));
        }
        if !(1..=500).contains(&self.llm.triage_new_events_per_group) {
            return Err(CoreError::ConfigInvalid(format!(
                "llm.triage_new_events_per_group must be in 1..=500, got {}",
                self.llm.triage_new_events_per_group
            )));
        }

        for (task_id, task_cfg) in &self.tasks {
            if task_cfg.interval_sec == 0 {
                return Err(CoreError::ConfigInvalid(format!(
                    "tasks.{task_id}.interval_sec must be > 0"
                )));
            }
            if task_cfg.timeout_sec == 0 {
                return Err(CoreError::ConfigInvalid(format!(
                    "tasks.{task_id}.timeout_sec must be > 0"
                )));
            }
        }

        let mcp_raw = self.channels.wechat.mcp_url.trim();
        if !mcp_raw.is_empty() {
            let mcp_url = Url::parse(mcp_raw).map_err(|e| {
                CoreError::ConfigInvalid(format!(
                    "invalid channels.wechat.mcp_url '{mcp_raw}': {e}"
                ))
            })?;
            match mcp_url.scheme() {
                "http" | "https" => {}
                other => {
                    return Err(CoreError::ConfigInvalid(format!(
                        "channels.wechat.mcp_url scheme '{other}' rejected (only http/https allowed)"
                    )));
                }
            }
            let mcp_host = mcp_url.host_str().ok_or_else(|| {
                CoreError::ConfigInvalid("channels.wechat.mcp_url missing host".into())
            })?;
            if !is_loopback_host(mcp_host) {
                return Err(CoreError::ConfigInvalid(format!(
                    "channels.wechat.mcp_url host '{mcp_host}' must be loopback (127.0.0.1/::1/localhost)"
                )));
            }
        }

        if !self.channels.invoice.ledger_filename.trim().is_empty() {
            validate_ledger_filename(&self.channels.invoice.ledger_filename)?;
        }
        validate_card_select_options(
            "channels.invoice.expense_type_options",
            &self.channels.invoice.expense_type_options,
        )?;
        validate_card_select_options(
            "channels.invoice.expense_content_options",
            &self.channels.invoice.expense_content_options,
        )?;
        validate_card_select_options(
            "channels.invoice.payment_method_options",
            &self.channels.invoice.payment_method_options,
        )?;
        validate_card_select_options(
            "channels.invoice.offset_folder_options",
            &self.channels.invoice.offset_folder_options,
        )?;
        if !(1..=8).contains(&self.channels.dev.local_git_max_depth) {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.dev.local_git_max_depth must be in 1..=8, got {}",
                self.channels.dev.local_git_max_depth
            )));
        }
        if self.channels.dev.github_repos.len() > 50 {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.dev.github_repos must contain at most 50 entries, got {}",
                self.channels.dev.github_repos.len()
            )));
        }
        for repo in &self.channels.dev.github_repos {
            if !is_valid_github_repo_slug(repo) {
                return Err(CoreError::ConfigInvalid(format!(
                    "channels.dev.github_repos entry must be a valid 'owner/repo' ASCII slug without whitespace or traversal: '{repo}'"
                )));
            }
        }
        let inv_root_raw = self.channels.invoice.root_dir.trim();
        if !inv_root_raw.is_empty() {
            let uses_assistant_home = inv_root_raw.contains("$ASSISTANT_HOME")
                || inv_root_raw.contains("${ASSISTANT_HOME}");
            if uses_assistant_home {
                let norm = inv_root_raw.replace('\\', "/");
                if Path::new(&norm)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
                {
                    return Err(CoreError::ConfigInvalid(format!(
                        "invoice.root_dir must not contain '..' traversal: '{inv_root_raw}'"
                    )));
                }
                let expanded =
                    resolve_path_template(inv_root_raw, Path::new("/__assistant_home__"));
                validate_invoice_root_dir(&expanded)?;
            } else {
                let expanded = resolve_path_template(inv_root_raw, Path::new(""));
                validate_invoice_root_dir(&expanded)?;
            }
        }

        if !(1..=20).contains(&self.persona.evidence_threshold) {
            return Err(CoreError::ConfigInvalid(format!(
                "persona.evidence_threshold must be in 1..=20, got {}",
                self.persona.evidence_threshold
            )));
        }
        for (chat_key, bucket) in &self.persona.audience_overrides {
            if chat_key.trim().is_empty() {
                return Err(CoreError::ConfigInvalid(
                    "persona.audience_overrides keys must not be empty".into(),
                ));
            }
            if !crate::store::AUDIENCE_BUCKETS.contains(&bucket.as_str()) {
                return Err(CoreError::ConfigInvalid(format!(
                    "persona.audience_overrides['{chat_key}'] has invalid bucket '{bucket}'"
                )));
            }
        }

        let voice = &self.channels.voice;
        if !matches!(voice.engine.as_str(), "sense_voice" | "whisper_cpp") {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.engine must be 'sense_voice' or 'whisper_cpp', got '{}'",
                voice.engine
            )));
        }
        if !matches!(
            voice.language.as_str(),
            "auto" | "zh" | "en" | "yue" | "ja" | "ko"
        ) {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.language must be one of auto|zh|en|yue|ja|ko, got '{}'",
                voice.language
            )));
        }
        if !voice.voiceprint_match_threshold.is_finite()
            || !(0.3..=0.95).contains(&voice.voiceprint_match_threshold)
        {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.voiceprint_match_threshold must be in 0.3..=0.95, got {}",
                voice.voiceprint_match_threshold
            )));
        }
        if !voice.hotword_replace_threshold.is_finite()
            || !(0.6..=0.99).contains(&voice.hotword_replace_threshold)
        {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.hotword_replace_threshold must be in 0.6..=0.99, got {}",
                voice.hotword_replace_threshold
            )));
        }
        if !voice.hotword_hint_threshold.is_finite()
            || !(0.4..=0.95).contains(&voice.hotword_hint_threshold)
        {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.hotword_hint_threshold must be in 0.4..=0.95, got {}",
                voice.hotword_hint_threshold
            )));
        }
        if voice.hotword_hint_threshold > voice.hotword_replace_threshold {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.hotword_hint_threshold ({}) must be <= hotword_replace_threshold ({})",
                voice.hotword_hint_threshold, voice.hotword_replace_threshold
            )));
        }
        if !(60..=14_400).contains(&voice.segment_threshold_sec) {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.segment_threshold_sec must be in 60..=14400, got {}",
                voice.segment_threshold_sec
            )));
        }
        if !(5..=3_600).contains(&voice.short_threshold_sec) {
            return Err(CoreError::ConfigInvalid(format!(
                "channels.voice.short_threshold_sec must be in 5..=3600, got {}",
                voice.short_threshold_sec
            )));
        }
        if voice.short_threshold_chars == 0 {
            return Err(CoreError::ConfigInvalid(
                "channels.voice.short_threshold_chars must be >= 1".into(),
            ));
        }
        validate_integration_path(
            &self.channels.integrations.lark_cli_bin,
            "channels.integrations.lark_cli_bin",
            true,
        )?;
        validate_integration_path(
            &self.channels.integrations.sherpa_onnx_bin_dir,
            "channels.integrations.sherpa_onnx_bin_dir",
            false,
        )?;

        Ok(())
    }

    pub fn parse_notify_window(&self) -> Result<(NaiveTime, NaiveTime)> {
        parse_notify_window(&self.global.notify_window)
    }

    pub fn ipc_socket_path(&self, assistant_home: &Path) -> PathBuf {
        self.global
            .ipc_socket_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|raw| resolve_path_template(raw, assistant_home))
            .unwrap_or_else(|| assistant_home.join("run/ipc.sock"))
    }

    pub fn resolve_ipc_socket_path(&self, assistant_home: &Path) -> PathBuf {
        self.ipc_socket_path(assistant_home)
    }

    pub fn model_for_task(&self, task_id: &str) -> &str {
        self.llm
            .task_models
            .get(task_id)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(self.llm.default_model.as_str())
    }

    pub fn load_snapshot(assistant_home: &Path) -> Result<Self> {
        let _cfg_lock = FlockGuard::acquire(
            &resolve_lock_path(assistant_home, "monitor_config.lock"),
            false,
        )?;
        let cfg_path = assistant_home.join("monitor_config.json");
        let (cfg, raw) = read_config_bytes_or_quarantine(&cfg_path)?;
        cfg.validate()?;
        record_config_snapshot(assistant_home, &raw)?;
        Ok(cfg)
    }

    pub fn save_atomic(&self, assistant_home: &Path) -> Result<()> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');

        let _cfg_lock = FlockGuard::acquire(
            &resolve_lock_path(assistant_home, "monitor_config.lock"),
            false,
        )?;
        let _snap_lock = FlockGuard::acquire(
            &resolve_lock_path(assistant_home, "config_snapshots.lock"),
            false,
        )?;
        let cfg_path = assistant_home.join("monitor_config.json");
        if let Ok(existing_raw) = fs::read(&cfg_path) {
            if !existing_raw.is_empty()
                && serde_json::from_slice::<Config>(&existing_raw)
                    .ok()
                    .is_some_and(|c| c.validate().is_ok())
            {
                record_config_snapshot_unlocked(assistant_home, &existing_raw)?;
            }
        }
        atomic_write_bytes_unlocked(&cfg_path, &bytes, 0o600)?;
        record_config_snapshot_unlocked(assistant_home, &bytes)?;
        Ok(())
    }

    pub fn rollback_snapshot(assistant_home: &Path, snapshot_name: &str) -> Result<Self> {
        if snapshot_name.is_empty()
            || snapshot_name.contains('/')
            || snapshot_name.contains('\\')
            || snapshot_name.contains("..")
            || !snapshot_name.ends_with(".json")
        {
            return Err(CoreError::InvalidInput("invalid snapshot filename".into()));
        }
        // Global lock order: ALWAYS locks/monitor_config.lock BEFORE locks/config_snapshots.lock.
        let _cfg_lock = FlockGuard::acquire(
            &resolve_lock_path(assistant_home, "monitor_config.lock"),
            false,
        )?;
        let _snap_lock = FlockGuard::acquire(
            &resolve_lock_path(assistant_home, "config_snapshots.lock"),
            false,
        )?;
        let snap_path = assistant_home.join("config_snapshots").join(snapshot_name);
        if !snap_path.exists() {
            return Err(CoreError::NotFound(format!(
                "snapshot not found: {}",
                snap_path.display()
            )));
        }
        let (cfg, raw) = read_config_bytes_or_quarantine(&snap_path)?;
        cfg.validate()?;
        let cfg_path = assistant_home.join("monitor_config.json");
        if let Ok(current_raw) = fs::read(&cfg_path) {
            if !current_raw.is_empty()
                && serde_json::from_slice::<Config>(&current_raw)
                    .ok()
                    .is_some_and(|c| c.validate().is_ok())
            {
                record_config_snapshot_unlocked(assistant_home, &current_raw)?;
            }
        }
        atomic_write_bytes_unlocked(&cfg_path, &raw, 0o600)?;
        Ok(cfg)
    }
}

fn read_config_bytes_or_quarantine(path: &Path) -> Result<(Config, Vec<u8>)> {
    let raw = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(CoreError::NotFound(format!(
                "missing state file: {}",
                path.display()
            )));
        }
        Err(err) => return Err(CoreError::Io(err)),
    };

    match serde_json::from_slice::<Config>(&raw) {
        Ok(cfg) => Ok((cfg, raw)),
        Err(err) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let mut quarantine =
                PathBuf::from(format!("{}.corrupt.{}", path.display(), now.as_secs()));
            if quarantine.exists() {
                quarantine = PathBuf::from(format!(
                    "{}.corrupt.{}.{}",
                    path.display(),
                    now.as_secs(),
                    now.subsec_nanos()
                ));
            }
            let _ = fs::rename(path, &quarantine);
            Err(CoreError::CorruptState(format!(
                "quarantined {} to {}: {err}",
                path.display(),
                quarantine.display()
            )))
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn is_valid_github_repo_slug(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return false;
    }
    let Some((owner, repo)) = trimmed.split_once('/') else {
        return false;
    };
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return false;
    }
    if owner == "." || owner == ".." || repo == "." || repo == ".." || trimmed.contains("..") {
        return false;
    }
    owner
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn validate_integration_path(raw: &str, field: &str, reject_whitespace: bool) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(CoreError::ConfigInvalid(format!(
            "{field} must not start with '-' or contain control characters"
        )));
    }
    if reject_whitespace && trimmed.chars().any(char::is_whitespace) {
        return Err(CoreError::ConfigInvalid(format!(
            "{field} must not contain whitespace"
        )));
    }
    let norm = trimmed.replace('\\', "/");
    if Path::new(&norm)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(CoreError::ConfigInvalid(format!(
            "{field} must not contain '..' traversal"
        )));
    }
    Ok(())
}

fn record_config_snapshot_unlocked(assistant_home: &Path, raw: &[u8]) -> Result<()> {
    let snap_dir = assistant_home.join("config_snapshots");
    fs::create_dir_all(&snap_dir)?;
    if validate_managed_dir_for_chmod(&snap_dir, assistant_home) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&snap_dir, fs::Permissions::from_mode(0o700))?;
    }

    let current_sha = sha256_hex(raw);
    let mut snapshots: Vec<PathBuf> = fs::read_dir(&snap_dir)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| {
            p.is_file()
                && p.extension().is_some_and(|ext| ext == "json")
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|s| s.contains(".tmp.") || s.ends_with(".lock"))
        })
        .collect();
    snapshots.sort();

    if let Some(latest) = snapshots.last() {
        if let Ok(latest_bytes) = fs::read(latest) {
            if sha256_hex(&latest_bytes) == current_sha {
                return Ok(());
            }
        }
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut ts_ms = now.as_millis();
    if let Some(latest_ms) = snapshots
        .last()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .and_then(|s| s.split('_').next())
        .and_then(|prefix| prefix.parse::<u128>().ok())
    {
        if ts_ms <= latest_ms {
            ts_ms = latest_ms.saturating_add(1);
        }
    }
    let sha8 = &current_sha[..8];
    let snap_name = format!("{:013}_{}.json", ts_ms, sha8);
    let snap_path = snap_dir.join(snap_name);
    // Caller holds locks/config_snapshots.lock; write unlocked so no per-snapshot .lock files leak.
    atomic_write_bytes_unlocked(&snap_path, raw, 0o600)?;

    snapshots.push(snap_path);
    snapshots.sort();
    while snapshots.len() > MAX_CONFIG_SNAPSHOTS {
        let oldest = snapshots.remove(0);
        let _ = fs::remove_file(oldest);
    }
    Ok(())
}

pub fn record_config_snapshot(assistant_home: &Path, raw: &[u8]) -> Result<()> {
    let _lock = FlockGuard::acquire(
        &resolve_lock_path(assistant_home, "config_snapshots.lock"),
        false,
    )?;
    record_config_snapshot_unlocked(assistant_home, raw)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn task_config_serde_defaults_fail_closed() {
        let cfg: TaskConfig = serde_json::from_str("{}").expect("deserialize default task config");
        assert!(!cfg.enabled, "TaskConfig.enabled must default to false");
        assert!(cfg.dry_run, "TaskConfig.dry_run must default to true");
        assert_eq!(cfg.interval_sec, 900);
        assert_eq!(cfg.timeout_sec, 120);
    }

    #[test]
    fn save_atomic_and_rollback_leak_zero_snapshot_locks() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "wb_cfg_lock_hygiene_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&home).unwrap();

        let mut cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true, "dry_run": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini",
                "daily_call_cap": 100
            },
            "channels": {}
        }))
        .unwrap();
        cfg.save_atomic(&home).unwrap();

        cfg.llm.daily_call_cap = 150;
        cfg.save_atomic(&home).unwrap();

        let mut snaps: Vec<String> = fs::read_dir(home.join("config_snapshots"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".json"))
            .collect();
        snaps.sort();
        assert_eq!(snaps.len(), 2);

        let rolled = Config::rollback_snapshot(&home, &snaps[0]).unwrap();
        assert_eq!(rolled.llm.daily_call_cap, 100);

        let mut lock_names: Vec<String> = fs::read_dir(home.join("locks"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        lock_names.sort();
        assert_eq!(
            lock_names,
            vec!["config_snapshots.lock", "monitor_config.lock"],
            "snapshot writes must never leak per-snapshot .lock files into locks/"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn invoice_config_serde_defaults_and_tax_id() {
        let cfg: InvoiceConfig = serde_json::from_str("{}").expect("deserialize default");
        assert_eq!(cfg.max_archive_entries, 500);
        assert_eq!(cfg.max_archive_depth, 2);
        assert_eq!(cfg.max_extract_bytes, 30 * 1024 * 1024);
        assert_eq!(cfg.expected_buyer_tax_id, "");

        let cfg2: InvoiceConfig = serde_json::from_str(
            r#"{"expected_buyer_name":"Acme Corp","expected_buyer_tax_id":"91310000MA1FL8XQ30"}"#,
        )
        .expect("deserialize tax id");
        assert_eq!(cfg2.expected_buyer_tax_id, "91310000MA1FL8XQ30");
    }

    #[test]
    fn validate_invoice_root_dir_enforces_system_boundaries_and_allows_nested_temp() {
        for forbidden in [
            "",
            "/",
            "/tmp",
            "/private/tmp",
            "/var",
            "/private/var",
            "/etc",
            "/etc/hosts",
            "/usr",
            "/usr/local",
            "/System",
            "/System/Library",
            "/Library",
            "/Library/Preferences",
        ] {
            assert!(
                validate_invoice_root_dir(Path::new(forbidden)).is_err(),
                "expected '{forbidden}' to be rejected"
            );
        }

        if let Ok(home) = std::env::var("HOME") {
            assert!(
                validate_invoice_root_dir(Path::new(&home)).is_err(),
                "$HOME itself must be rejected"
            );
            assert!(
                validate_invoice_root_dir(&PathBuf::from(&home).join("demo_invoices")).is_ok(),
                "subdir inside $HOME must be allowed"
            );
        }

        let nested_tmp = std::env::temp_dir().join("wb_cfg_test_invoices");
        assert!(
            validate_invoice_root_dir(&nested_tmp).is_ok(),
            "nested test temp dir must be allowed: {}",
            nested_tmp.display()
        );
        assert!(
            validate_invoice_root_dir(Path::new("/tmp/wb_cfg_test_invoices")).is_ok(),
            "/tmp/wb_* nested dir must be allowed"
        );
    }

    #[test]
    fn validate_ledger_filename_rejects_traversal_and_non_xlsx() {
        assert_eq!(
            validate_ledger_filename("reimbursement_ledger.xlsx").expect("valid"),
            "reimbursement_ledger.xlsx"
        );
        assert_eq!(
            validate_ledger_filename("发票清单.xlsx").expect("valid zh"),
            "发票清单.xlsx"
        );
        for bad in [
            "",
            "   ",
            ".xlsx",
            "../evil.xlsx",
            "sub/ledger.xlsx",
            "sub\\ledger.xlsx",
            "ledger.xls",
            "ledger.csv",
            "ledger.xlsx.txt",
            ".hidden.xlsx",
            "~$locked.xlsx",
            "bad\0.xlsx",
        ] {
            assert!(
                validate_ledger_filename(bad).is_err(),
                "expected ledger filename '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn validate_card_select_options_enforces_bounds_and_uniqueness() {
        assert!(validate_card_select_options("f", &[]).is_ok());
        assert!(validate_card_select_options("f", &["办公用品".into(), "培训费".into()]).is_ok());
        assert!(validate_card_select_options("f", &["".into()]).is_err());
        assert!(validate_card_select_options("f", &["   ".into()]).is_err());
        assert!(validate_card_select_options("f", &["a".into(), " a ".into()]).is_err());
        assert!(validate_card_select_options("f", &["bad\nopt".into()]).is_err());
        assert!(validate_card_select_options("f", &["x".repeat(65)]).is_err());
        let too_many: Vec<String> = (0..51).map(|i| format!("opt_{i}")).collect();
        assert!(validate_card_select_options("f", &too_many).is_err());
    }

    #[test]
    fn llm_context_window_defaults_and_validation_bounds() {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "deepseek-v4.1-flash"
            },
            "channels": {}
        }))
        .expect("minimal llm config deserializes with large-window defaults");
        cfg.validate().expect("default llm bounds must pass");
        assert_eq!(cfg.llm.timeout_sec, DEFAULT_LLM_TIMEOUT_SEC);
        assert_eq!(cfg.llm.timeout_sec, 180);
        assert_eq!(cfg.llm.max_response_bytes, DEFAULT_LLM_MAX_RESPONSE_BYTES);
        assert_eq!(cfg.llm.max_response_bytes, 8_388_608);
        assert_eq!(cfg.llm.max_output_tokens, DEFAULT_LLM_MAX_OUTPUT_TOKENS);
        assert_eq!(cfg.llm.max_output_tokens, 65_536);
        assert_eq!(
            cfg.llm.triage_prompt_max_bytes,
            DEFAULT_TRIAGE_PROMPT_MAX_BYTES
        );
        assert_eq!(cfg.llm.triage_prompt_max_bytes, 400_000);
        assert_eq!(
            cfg.llm.triage_hist_limit_per_chat,
            DEFAULT_TRIAGE_HIST_LIMIT_PER_CHAT
        );
        assert_eq!(
            cfg.llm.triage_new_events_per_group,
            DEFAULT_TRIAGE_NEW_EVENTS_PER_GROUP
        );

        let mut ok_zero = cfg.clone();
        ok_zero.llm.max_output_tokens = 0;
        assert!(ok_zero.validate().is_ok(), "max_output_tokens=0 must pass");

        let mut ok_min = cfg.clone();
        ok_min.llm.max_output_tokens = 256;
        assert!(ok_min.validate().is_ok());

        let mut ok_max = cfg.clone();
        ok_max.llm.max_output_tokens = 131_072;
        assert!(ok_max.validate().is_ok());

        for bad_tokens in [1, 128, 255, 131_073, 200_000] {
            let mut bad = cfg.clone();
            bad.llm.max_output_tokens = bad_tokens;
            assert!(
                bad.validate().is_err(),
                "expected max_output_tokens={bad_tokens} to fail validation"
            );
        }

        let mut bad2 = cfg.clone();
        bad2.llm.triage_prompt_max_bytes = 512;
        assert!(bad2.validate().is_err());

        let mut bad3 = cfg.clone();
        bad3.llm.triage_hist_limit_per_chat = 0;
        assert!(bad3.validate().is_err());

        let mut bad4 = cfg;
        bad4.llm.triage_new_events_per_group = 501;
        assert!(bad4.validate().is_err());
    }

    #[test]
    fn persona_config_defaults_and_validation_fail_closed() {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini"
            },
            "channels": {}
        }))
        .expect("legacy config without persona/workspace_dir/feishu emails must deserialize");
        cfg.validate()
            .expect("default persona config must validate");
        assert_eq!(cfg.global.workspace_dir, "");
        assert_eq!(cfg.channels.feishu.self_email, "");
        assert!(cfg.channels.feishu.public_mailboxes.is_empty());
        assert!(cfg.persona.enabled);
        assert_eq!(cfg.persona.evidence_threshold, 3);
        assert!(cfg.persona.audience_overrides.is_empty());
        assert!(cfg.persona.self_aliases.is_empty());

        for bad_thresh in [0u32, 21, 999] {
            let mut c = cfg.clone();
            c.persona.evidence_threshold = bad_thresh;
            assert!(
                c.validate().is_err(),
                "evidence_threshold={bad_thresh} must fail"
            );
        }
        for valid_bucket in crate::store::AUDIENCE_BUCKETS {
            let mut c = cfg.clone();
            c.persona
                .audience_overrides
                .insert("oc_demo_001".into(), (*valid_bucket).into());
            assert!(c.validate().is_ok(), "bucket={valid_bucket} must pass");
        }
        for bad_bucket in ["", "all", "unknown_bucket", "internal_team "] {
            let mut c = cfg.clone();
            c.persona
                .audience_overrides
                .insert("oc_demo_001".into(), bad_bucket.into());
            assert!(
                c.validate().is_err(),
                "audience_overrides value='{bad_bucket}' must fail closed"
            );
        }
        let mut empty_key = cfg.clone();
        empty_key
            .persona
            .audience_overrides
            .insert("  ".into(), "internal_team".into());
        assert!(empty_key.validate().is_err());

        let example_raw = include_str!("../../examples/monitor_config.example.json");
        let example_cfg: Config =
            serde_json::from_str(example_raw).expect("example config must parse");
        example_cfg
            .validate()
            .expect("example config must pass validate()");
        assert_eq!(example_cfg.global.workspace_dir, "");
        assert!(example_cfg.persona.enabled);
        assert_eq!(example_cfg.persona.evidence_threshold, 3);
        assert_eq!(example_cfg.channels.dev.local_git_max_depth, 4);
        assert!(example_cfg.channels.dev.local_git_exclude_dirs.is_empty());
    }

    #[test]
    fn dev_config_local_git_max_depth_defaults_and_validation() {
        let default_dev = DevConfig::default();
        assert_eq!(default_dev.local_git_max_depth, 4);
        assert!(default_dev.local_git_exclude_dirs.is_empty());

        let parsed_omitted: DevConfig =
            serde_json::from_str("{}").expect("deserialize default dev");
        assert_eq!(parsed_omitted.local_git_max_depth, 4);
        assert!(parsed_omitted.local_git_exclude_dirs.is_empty());

        let parsed_explicit: DevConfig = serde_json::from_str(
            r#"{"local_git_max_depth": 6, "local_git_exclude_dirs": ["archive_dir", "tools/secret"]}"#,
        )
        .expect("deserialize explicit dev");
        assert_eq!(parsed_explicit.local_git_max_depth, 6);
        assert_eq!(
            parsed_explicit.local_git_exclude_dirs,
            vec!["archive_dir", "tools/secret"]
        );

        let base_cfg: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini"
            },
            "channels": {}
        }))
        .expect("deserialize base config");
        base_cfg.validate().expect("default max_depth=4 must pass");

        for valid in [1u32, 4, 8] {
            let mut c = base_cfg.clone();
            c.channels.dev.local_git_max_depth = valid;
            assert!(
                c.validate().is_ok(),
                "local_git_max_depth={valid} must pass"
            );
        }
        for invalid in [0u32, 9, 100] {
            let mut c = base_cfg.clone();
            c.channels.dev.local_git_max_depth = invalid;
            assert!(
                c.validate().is_err(),
                "local_git_max_depth={invalid} must fail validation"
            );
        }

        // github_repos allowlist validation: max 50, trimmed valid ASCII owner/repo, no whitespace/traversal
        let mut valid_cfg = base_cfg.clone();
        valid_cfg.channels.dev.github_repos = vec![
            "acme-demo/sk27-fw".into(),
            "org_1/.github".into(),
            "owner/repo.rs-v2".into(),
        ];
        assert!(valid_cfg.validate().is_ok());

        for bad in [
            "",
            "   ",
            "acme-demo/repo ",
            " acme-demo/repo",
            "acme-demo",
            "acme-demo/",
            "/repo",
            "a/b/c",
            "../secret",
            "acme/..",
            "acme/a..b",
            "./repo",
            "acme/.",
            "acme/repo?foo=1",
            "acme/repo with space",
            "中文/repo",
        ] {
            let mut c = base_cfg.clone();
            c.channels.dev.github_repos = vec![bad.into()];
            assert!(
                c.validate().is_err(),
                "github_repos entry '{bad}' must fail validation"
            );
        }

        let mut too_many = base_cfg;
        too_many.channels.dev.github_repos = (0..51).map(|i| format!("acme/repo-{i}")).collect();
        assert!(too_many.validate().is_err());
    }

    #[test]
    fn is_forbidden_scan_root_blocks_system_subtrees_library_and_assistant_home() {
        let fake_ah = std::env::temp_dir().join("wb_scan_root_ah_check");
        for blocked in [
            "/",
            "/tmp",
            "/etc",
            "/etc/ssh",
            "/System/Library",
            "/Library/Keychains",
            "/Volumes",
            "/Users",
            "/bin",
            "/sbin",
            "/dev",
        ] {
            assert!(
                is_forbidden_scan_root(Path::new(blocked), Some(&fake_ah)),
                "expected '{blocked}' to be forbidden"
            );
        }
        assert!(
            is_forbidden_scan_root(&fake_ah, Some(&fake_ah)),
            "$ASSISTANT_HOME itself must be forbidden"
        );
        if let Ok(home) = std::env::var("HOME") {
            let home_path = PathBuf::from(&home);
            assert!(is_forbidden_scan_root(&home_path, Some(&fake_ah)));
            assert!(
                is_forbidden_scan_root(&home_path.join("Library"), Some(&fake_ah)),
                "$HOME/Library must be forbidden"
            );
            assert!(
                is_forbidden_scan_root(&home_path.join("Library/Caches"), Some(&fake_ah)),
                "$HOME/Library subdir must be forbidden"
            );
            assert!(
                !is_forbidden_scan_root(&home_path.join("Dev"), Some(&fake_ah)),
                "$HOME/Dev must be allowed"
            );
        }
        let nested_tmp = std::env::temp_dir().join("wb_scan_root_allowed_repos");
        assert!(
            !is_forbidden_scan_root(&nested_tmp, Some(&fake_ah)),
            "nested temp dir must be allowed"
        );
    }

    #[test]
    fn voice_config_phase_ab_defaults_and_validation_fail_closed() {
        let def = VoiceConfig::default();
        assert_eq!(def.engine, "sense_voice");
        assert_eq!(def.language, "auto");
        assert!(def.priority_feishu_minutes);
        assert!(def.diarization_enabled);
        assert!((def.voiceprint_match_threshold - 0.62).abs() < 1e-6);
        assert!((def.hotword_replace_threshold - 0.85).abs() < 1e-6);
        assert!((def.hotword_hint_threshold - 0.60).abs() < 1e-6);
        assert!(def.hotword_blacklist.is_empty());
        assert!(def.hotword_aliases.is_empty());
        assert_eq!(
            IntegrationsConfig::default().sherpa_onnx_bin_dir,
            "$ASSISTANT_HOME/sherpa-onnx/bin"
        );

        let parsed: VoiceConfig = serde_json::from_str("{}").expect("deserialize default voice");
        assert_eq!(parsed.engine, "sense_voice");
        assert_eq!(parsed.language, "auto");
        assert!(parsed.priority_feishu_minutes);
        assert!(parsed.diarization_enabled);

        let base: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini"
            },
            "channels": {}
        }))
        .expect("deserialize base config");
        base.validate().expect("default voice config must validate");

        for bad_engine in ["", "openai", "SENSE_VOICE"] {
            let mut c = base.clone();
            c.channels.voice.engine = bad_engine.into();
            assert!(c.validate().is_err(), "engine='{bad_engine}' must fail");
        }
        for bad_lang in ["", "fr", "zh-CN"] {
            let mut c = base.clone();
            c.channels.voice.language = bad_lang.into();
            assert!(c.validate().is_err(), "language='{bad_lang}' must fail");
        }
        for bad_vp in [0.29_f32, 0.96, f32::NAN, f32::INFINITY] {
            let mut c = base.clone();
            c.channels.voice.voiceprint_match_threshold = bad_vp;
            assert!(c.validate().is_err(), "vp_threshold={bad_vp} must fail");
        }
        for bad_rep in [0.59_f32, 1.0, f32::NAN] {
            let mut c = base.clone();
            c.channels.voice.hotword_replace_threshold = bad_rep;
            assert!(
                c.validate().is_err(),
                "replace_threshold={bad_rep} must fail"
            );
        }
        for bad_hint in [0.39_f32, 0.96, f32::NAN] {
            let mut c = base.clone();
            c.channels.voice.hotword_hint_threshold = bad_hint;
            assert!(c.validate().is_err(), "hint_threshold={bad_hint} must fail");
        }
        let mut inverted = base.clone();
        inverted.channels.voice.hotword_replace_threshold = 0.70;
        inverted.channels.voice.hotword_hint_threshold = 0.75;
        assert!(inverted.validate().is_err(), "hint > replace must fail");

        let mut ok_alt = base.clone();
        ok_alt.channels.voice.engine = "whisper_cpp".into();
        ok_alt.channels.voice.language = "yue".into();
        ok_alt.channels.voice.hotword_replace_threshold = 0.80;
        ok_alt.channels.voice.hotword_hint_threshold = 0.80;
        assert!(ok_alt.validate().is_ok());

        // Invoice root_dir $ASSISTANT_HOME traversal bypass & $HOME/Library rejection
        for bad_root in [
            "$ASSISTANT_HOME/../../etc",
            "${ASSISTANT_HOME}/../../etc",
            "$ASSISTANT_HOME/sub/../invoices",
            "$HOME/Library/Invoices",
            "~/Library/Invoices",
        ] {
            let mut c = base.clone();
            c.channels.invoice.root_dir = bad_root.into();
            assert!(
                c.validate().is_err(),
                "invoice.root_dir='{bad_root}' must fail closed"
            );
        }
        for ok_root in ["$ASSISTANT_HOME/invoices", "${ASSISTANT_HOME}/invoices"] {
            let mut c = base.clone();
            c.channels.invoice.root_dir = ok_root.into();
            assert!(
                c.validate().is_ok(),
                "invoice.root_dir='{ok_root}' must be accepted"
            );
        }

        // LLM caps & max_response_bytes bounds
        let mut bad_caps = base.clone();
        bad_caps.llm.daily_call_cap = 200;
        bad_caps.llm.monthly_call_cap = 100;
        assert!(
            bad_caps.validate().is_err(),
            "daily_call_cap > monthly_call_cap must fail"
        );
        let mut ok_eq_caps = base.clone();
        ok_eq_caps.llm.daily_call_cap = 100;
        ok_eq_caps.llm.monthly_call_cap = 100;
        assert!(ok_eq_caps.validate().is_ok());
        for bad_bytes in [1usize, 512, 1023, 67_108_865] {
            let mut c = base.clone();
            c.llm.max_response_bytes = bad_bytes;
            assert!(
                c.validate().is_err(),
                "max_response_bytes={bad_bytes} must fail"
            );
        }
        let mut zero_bytes = base.clone();
        zero_bytes.llm.max_response_bytes = 0;
        assert!(zero_bytes.validate().is_ok());

        // Voice threshold bounds
        let mut bad_seg = base.clone();
        bad_seg.channels.voice.segment_threshold_sec = 59;
        assert!(bad_seg.validate().is_err());
        let mut bad_seg_hi = base.clone();
        bad_seg_hi.channels.voice.segment_threshold_sec = 14_401;
        assert!(bad_seg_hi.validate().is_err());
        let mut bad_short = base.clone();
        bad_short.channels.voice.short_threshold_sec = 4;
        assert!(bad_short.validate().is_err());
        let mut bad_short_hi = base.clone();
        bad_short_hi.channels.voice.short_threshold_sec = 3_601;
        assert!(bad_short_hi.validate().is_err());
        let mut bad_chars = base;
        bad_chars.channels.voice.short_threshold_chars = 0;
        assert!(bad_chars.validate().is_err());

        // Integration path/bin validation
        let mut ok_int: Config = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini"
            },
            "channels": {}
        }))
        .unwrap();
        ok_int.channels.integrations.lark_cli_bin = "--evil".into();
        assert!(ok_int.validate().is_err());
        ok_int.channels.integrations.lark_cli_bin = "lark cli".into();
        assert!(ok_int.validate().is_err());
        ok_int.channels.integrations.lark_cli_bin = "lark-cli".into();
        ok_int.channels.integrations.sherpa_onnx_bin_dir = "../bad/bin".into();
        assert!(ok_int.validate().is_err());
    }
}
