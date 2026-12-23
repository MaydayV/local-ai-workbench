use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use workbench_core::llm_client::ChatMessage;
use workbench_core::notify::{render_card_template, NotifyOutcome, NotifyRequest};
use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::redact::redact;
use workbench_core::rusqlite::{params, OptionalExtension};
use workbench_core::state::{resolve_lock_path, FlockGuard};
use workbench_core::store::{CursorRow, NewVoiceRecord, Store};
use workbench_core::CoreError;

use crate::persona_learner;
use crate::phoneme_corrector::{self, HotwordDict};
use crate::pipeline_invoice::{move_collision_safe, resolve_path_template};
use crate::voice_speaker;
use crate::{TaskContext, TaskId, TaskOutcome};

const DEFAULT_OFFLINE_SPEAKER: &str = "责任人待确认";
const AUDIO_EXTENSIONS: &[&str] = &["m4a", "mp3", "wav", "ogg", "opus", "flac", "aac"];
const CHANNEL_A_CURSOR_KEY: &str = "voice_channel_a";
const MAX_TRANSCRIPT_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_VOICE_JOB_ID_LEN: usize = 128;
const VOICE_CONFIRM_CARD_TEMPLATE: &str =
    include_str!("../../templates/feishu_cards/voice_confirm_card.json");

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceFact {
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub source_ref: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceDecision {
    #[serde(default)]
    pub decision: String,
    #[serde(default)]
    pub quote: String,
    #[serde(default)]
    pub speaker: String,
    #[serde(default)]
    pub timestamp: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceTodo {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub due: String,
    #[serde(default)]
    pub board: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceProcurementChange {
    #[serde(default)]
    pub material: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub change_detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceCustomerIssue {
    #[serde(default)]
    pub customer: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub issue: String,
    #[serde(default)]
    pub next_step: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceOpinion {
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub view: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceStructuredSummary {
    #[serde(default)]
    pub facts: Vec<VoiceFact>,
    #[serde(default)]
    pub decisions_with_quote: Vec<VoiceDecision>,
    #[serde(default)]
    pub todos: Vec<VoiceTodo>,
    #[serde(default)]
    pub procurement_changes: Vec<VoiceProcurementChange>,
    #[serde(default)]
    pub customer_issues: Vec<VoiceCustomerIssue>,
    #[serde(default)]
    pub opinions_by_date: Vec<VoiceOpinion>,
}

#[derive(Debug, Clone)]
pub struct VoiceInputItem {
    pub source_key: String,
    pub item_id: String,
    pub channel: String,
    pub is_offline: bool,
    pub duration_sec: u64,
    pub raw_transcript: String,
    pub recorded_date: String,
    pub source_ref: String,
    pub audio_path: Option<PathBuf>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceProcessDisposition {
    Quarantined,
    FragmentQueued,
    LongStructured,
    LongDegraded,
    ExcludedTopicSkipped,
}

#[derive(Debug, Clone)]
pub struct VoiceProcessResult {
    pub disposition: VoiceProcessDisposition,
    pub voice_text_path: Option<PathBuf>,
    pub markdown_path: Option<PathBuf>,
    pub archived_audio_path: Option<PathBuf>,
    pub voice_job_id: Option<String>,
    pub pending_job_path: Option<PathBuf>,
    pub llm_calls: usize,
    pub est_tokens: usize,
    pub redacted_count: usize,
    pub llm_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingVoiceItem {
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub priority: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub relation: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub source_ref: String,
    #[serde(default)]
    pub provenance: String,
    #[serde(default)]
    pub entity: String,
    #[serde(default)]
    pub action_needed: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub due: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingVoicePromise {
    #[serde(default)]
    pub direction: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub counterpart: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub due: String,
    #[serde(default)]
    pub source_ref: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingVoiceJob {
    pub voice_job_id: String,
    pub source_ref: String,
    pub recorded_date: String,
    pub is_short: bool,
    pub summary_markdown: String,
    #[serde(default)]
    pub extracted_items: Vec<PendingVoiceItem>,
    #[serde(default)]
    pub extracted_promises: Vec<PendingVoicePromise>,
    #[serde(default)]
    pub card_message_id: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceCallbackOutcome {
    pub voice_job_id: String,
    pub action: String,
    pub new_status: String,
    pub dry_run: bool,
    pub inserted_items: usize,
    pub inserted_promises: usize,
    pub written_markdown_path: Option<PathBuf>,
}

static DURATION_RE: OnceLock<Regex> = OnceLock::new();
static VOICE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct VoiceTempDirGuard {
    path: PathBuf,
}

impl VoiceTempDirGuard {
    fn new_in_temp(prefix: &str) -> Result<Self, CoreError> {
        let seq = VOICE_TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("wb_{prefix}_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&path)?;
        let _ = fs::set_permissions(&path, Permissions::from_mode(0o700));
        Ok(Self { path })
    }

    fn wrap_path(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for VoiceTempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn duration_re() -> &'static Regex {
    #[allow(clippy::expect_used)]
    DURATION_RE.get_or_init(|| {
        Regex::new(r"Duration:\s*(\d{2,}):(\d{2}):(\d{2})(?:\.(\d+))?")
            .expect("static ffmpeg duration regex must compile")
    })
}

pub fn parse_ffmpeg_duration_secs(stderr: &str) -> Option<u64> {
    let caps = duration_re().captures(stderr)?;
    let hours: u64 = caps.get(1)?.as_str().parse().ok()?;
    let mins: u64 = caps.get(2)?.as_str().parse().ok()?;
    let secs: u64 = caps.get(3)?.as_str().parse().ok()?;
    Some(hours.saturating_mul(3600) + mins.saturating_mul(60) + secs)
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sha256_file(path: &Path) -> Result<String, CoreError> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

pub fn is_sensitive_voice_content(raw_text: &str, sensitive_keywords: &[String]) -> bool {
    let lower = raw_text.to_ascii_lowercase();
    for kw in sensitive_keywords {
        let trimmed = kw.trim();
        if !trimmed.is_empty() && lower.contains(&trimmed.to_ascii_lowercase()) {
            return true;
        }
    }
    // Quarantine ONLY on explicit private secret keywords / personal resident IDs.
    // Supplier tax IDs / USCCs and corporate public accounts are masked by `redact()` instead.
    let marker_hits = [
        "begin private key",
        "begin rsa private key",
        "begin openssh private key",
        "密码",
        "私钥",
        "银行卡号",
        "银行账号",
        "个人薪酬",
        "工资条",
        "身份证号",
        "完整证件号",
    ];
    if marker_hits.iter().any(|m| lower.contains(m)) {
        return true;
    }
    redact(raw_text).counts.id_card > 0
}

pub fn contains_excluded_topic(text: &str, excluded_topics: &[String]) -> bool {
    let lower = text.to_ascii_lowercase();
    excluded_topics.iter().any(|t| {
        let trimmed = t.trim();
        !trimmed.is_empty() && lower.contains(&trimmed.to_ascii_lowercase())
    })
}

fn count_substantive_chars(s: &str) -> usize {
    s.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !c.is_ascii_punctuation()
                && !matches!(
                    c,
                    '，' | '。'
                        | '！'
                        | '？'
                        | '；'
                        | '：'
                        | '、'
                        | '“'
                        | '”'
                        | '‘'
                        | '’'
                        | '（'
                        | '）'
                        | '—'
                        | '…'
                )
        })
        .count()
}

fn split_sentences_preserving_delims(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        if matches!(
            ch,
            '。' | '！' | '？' | '!' | '?' | ';' | '；' | '\n' | '\r'
        ) {
            let end = idx + ch.len_utf8();
            let seg = &text[start..end];
            if !seg.trim().is_empty() {
                out.push(seg);
            }
            start = end;
        }
    }
    if start < text.len() {
        let tail = &text[start..];
        if !tail.trim().is_empty() {
            out.push(tail);
        }
    }
    out
}

/// Strip sentences/clauses mentioning excluded topics instead of dropping multi-topic meetings.
/// Returns `(cleaned_text, is_predominantly_excluded)`.
pub fn strip_excluded_topic_text(text: &str, excluded_topics: &[String]) -> (String, bool) {
    if excluded_topics.is_empty() || !contains_excluded_topic(text, excluded_topics) {
        return (text.to_owned(), false);
    }

    let orig_chars = count_substantive_chars(text);
    let mut kept_parts: Vec<String> = Vec::new();
    for sentence in split_sentences_preserving_delims(text) {
        if !contains_excluded_topic(sentence, excluded_topics) {
            kept_parts.push(sentence.trim().to_owned());
            continue;
        }
        if sentence.contains('，') || sentence.contains(',') {
            let mut kept_clauses = Vec::new();
            for clause in sentence.split(['，', ',']) {
                let trimmed = clause.trim();
                if !trimmed.is_empty()
                    && !contains_excluded_topic(trimmed, excluded_topics)
                    && count_substantive_chars(trimmed) >= 4
                {
                    kept_clauses.push(trimmed);
                }
            }
            if !kept_clauses.is_empty() {
                kept_parts.push(kept_clauses.join("，"));
            }
        }
    }

    let cleaned = kept_parts
        .join(" ")
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '，' | ','))
        .to_owned();
    let kept_chars = count_substantive_chars(&cleaned);
    let predominantly_excluded = kept_chars == 0
        || (orig_chars > 0 && kept_chars < 6 && kept_chars.saturating_mul(4) < orig_chars)
        || (orig_chars > 0 && kept_chars < 12 && kept_chars.saturating_mul(5) < orig_chars);

    if predominantly_excluded {
        (String::new(), true)
    } else {
        (cleaned, false)
    }
}

pub fn normalize_voice_summary(
    mut summary: VoiceStructuredSummary,
    is_offline: bool,
    excluded_topics: &[String],
    default_date: &str,
) -> VoiceStructuredSummary {
    summary.facts.retain(|f| {
        !contains_excluded_topic(&format!("{} {}", f.topic, f.detail), excluded_topics)
    });

    summary.decisions_with_quote.retain(|d| {
        !contains_excluded_topic(&format!("{} {}", d.decision, d.quote), excluded_topics)
    });
    if is_offline {
        for d in &mut summary.decisions_with_quote {
            d.speaker = DEFAULT_OFFLINE_SPEAKER.into();
        }
    } else {
        for d in &mut summary.decisions_with_quote {
            if d.speaker.trim().is_empty() {
                d.speaker = DEFAULT_OFFLINE_SPEAKER.into();
            }
        }
    }

    summary
        .todos
        .retain(|t| !contains_excluded_topic(&format!("{} {}", t.text, t.board), excluded_topics));
    for t in &mut summary.todos {
        if is_offline || t.owner.trim().is_empty() {
            t.owner = DEFAULT_OFFLINE_SPEAKER.into();
        }
    }

    summary.procurement_changes.retain(|p| {
        !contains_excluded_topic(
            &format!("{} {} {}", p.material, p.vendor, p.change_detail),
            excluded_topics,
        )
    });
    summary.customer_issues.retain(|c| {
        !contains_excluded_topic(
            &format!("{} {} {} {}", c.customer, c.model, c.issue, c.next_step),
            excluded_topics,
        )
    });
    summary
        .opinions_by_date
        .retain(|o| !contains_excluded_topic(&o.view, excluded_topics));
    for o in &mut summary.opinions_by_date {
        if o.date.trim().is_empty() {
            o.date = default_date.to_owned();
        }
    }

    summary
}

pub fn should_route_short_fragment(
    duration_sec: u64,
    redacted_text: &str,
    short_threshold_sec: u64,
    short_threshold_chars: usize,
) -> bool {
    let char_count = redacted_text.chars().count();
    let sec_limit = if short_threshold_sec == 0 {
        60
    } else {
        short_threshold_sec
    };
    let char_limit = if short_threshold_chars == 0 {
        150
    } else {
        short_threshold_chars
    };
    if duration_sec == 0 {
        char_count <= char_limit
    } else {
        duration_sec < sec_limit || char_count <= char_limit
    }
}

async fn probe_audio_duration(ffmpeg_bin: &str, audio_path: &Path) -> u64 {
    let path_str = audio_path.display().to_string();
    let Ok(out) = run_command(ProcRequest {
        program: ffmpeg_bin,
        args: &["-protocol_whitelist", "file", "-i", &path_str],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(20),
        max_output_bytes: 512 * 1024,
    })
    .await
    else {
        return 0;
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_ffmpeg_duration_secs(&stderr).unwrap_or(0)
}

pub async fn resample_and_segment_audio(
    ffmpeg_bin: &str,
    audio_path: &Path,
    work_dir: &Path,
    segment_threshold_sec: u64,
    duration_sec_override: Option<u64>,
) -> Result<(u64, Vec<PathBuf>), CoreError> {
    fs::create_dir_all(work_dir)?;
    let duration_sec = match duration_sec_override {
        Some(d) => d,
        None => probe_audio_duration(ffmpeg_bin, audio_path).await,
    };

    let wav_path = work_dir.join("resampled_16k_mono.wav");
    let in_str = audio_path.display().to_string();
    let wav_str = wav_path.display().to_string();

    let res = run_command(ProcRequest {
        program: ffmpeg_bin,
        args: &[
            "-y",
            "-protocol_whitelist",
            "file",
            "-i",
            &in_str,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            &wav_str,
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(120),
        max_output_bytes: 2 * 1024 * 1024,
    })
    .await?;

    if res.timed_out || res.exit_code != 0 {
        return Err(CoreError::Proc(format!(
            "ffmpeg resample failed (exit={}, timed_out={}): {}",
            res.exit_code,
            res.timed_out,
            redact(&String::from_utf8_lossy(&res.stderr)).text
        )));
    }

    let threshold = if segment_threshold_sec == 0 {
        1800
    } else {
        segment_threshold_sec
    };
    if duration_sec > threshold {
        let seg_pattern = work_dir.join("chunk_%03d.wav");
        let seg_pat_str = seg_pattern.display().to_string();
        let thresh_str = threshold.to_string();
        let seg_res = run_command(ProcRequest {
            program: ffmpeg_bin,
            args: &[
                "-y",
                "-protocol_whitelist",
                "file",
                "-i",
                &wav_str,
                "-f",
                "segment",
                "-segment_time",
                &thresh_str,
                "-c",
                "copy",
                &seg_pat_str,
            ],
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(120),
            max_output_bytes: 2 * 1024 * 1024,
        })
        .await?;

        if seg_res.timed_out || seg_res.exit_code != 0 {
            return Err(CoreError::Proc(format!(
                "ffmpeg segment failed (exit={}, timed_out={})",
                seg_res.exit_code, seg_res.timed_out
            )));
        }

        let mut chunks: Vec<PathBuf> = fs::read_dir(work_dir)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("chunk_") && n.ends_with(".wav"))
            })
            .collect();
        chunks.sort();
        if !chunks.is_empty() {
            let _ = fs::remove_file(&wav_path);
            return Ok((duration_sec, chunks));
        }
    }

    Ok((duration_sec, vec![wav_path]))
}

pub async fn transcribe_wav_chunks(
    whisper_bin: &str,
    model_path: &Path,
    hotwords_prompt: &str,
    chunks: &[PathBuf],
) -> Result<String, CoreError> {
    let model_str = model_path.display().to_string();
    let mut parts = Vec::with_capacity(chunks.len());
    for (idx, chunk) in chunks.iter().enumerate() {
        let chunk_str = chunk.display().to_string();
        let mut args: Vec<&str> = vec!["-m", &model_str, "-f", &chunk_str, "-l", "zh"];
        if !hotwords_prompt.trim().is_empty() {
            args.push("--prompt");
            args.push(hotwords_prompt);
        }
        let out = run_command(ProcRequest {
            program: whisper_bin,
            args: &args,
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(180),
            max_output_bytes: 4 * 1024 * 1024,
        })
        .await?;

        if out.timed_out || out.exit_code != 0 {
            return Err(CoreError::Proc(format!(
                "whisper-cli failed on chunk #{idx} (exit={}, timed_out={})",
                out.exit_code, out.timed_out
            )));
        }
        let txt = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !txt.is_empty() {
            if chunks.len() > 1 {
                parts.push(format!("[段 {}]\n{}", idx + 1, txt));
            } else {
                parts.push(txt);
            }
        }
    }
    Ok(parts.join("\n\n"))
}

#[derive(Debug, Clone, PartialEq)]
struct RawSpeakerTurn {
    start_sec: f64,
    end_sec: f64,
    speaker_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializedVoiceSegment {
    start_sec: f64,
    end_sec: f64,
    speaker_label: String,
    speaker_name: String,
    display_name: String,
    text: String,
    channel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    voiceprint_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speaker_embedding: Option<Vec<f32>>,
}

#[derive(Debug, Clone)]
struct VoiceRecordMeta {
    audio_sha256: String,
    filename: String,
    duration_sec_f64: f64,
    channels: i64,
    engine: String,
    language: String,
    segments: Vec<SerializedVoiceSegment>,
    corrected_terms_json: String,
    hint_terms: Vec<String>,
    pre_correction_transcript: Option<String>,
}

struct SegmentSpec {
    start_sec: f64,
    end_sec: f64,
    speaker_label: String,
    display_name: String,
    channel: String,
    wav_path: PathBuf,
    voiceprint_id: Option<i64>,
    speaker_embedding: Option<Vec<f32>>,
}

struct ResolvedSpeaker {
    display_name: String,
    voiceprint_id: Option<i64>,
    embedding: Option<Vec<f32>>,
}

struct AudioTranscribeOutput {
    duration_sec: u64,
    duration_sec_f64: f64,
    channels: i64,
    engine: String,
    raw_transcript: String,
    segments: Vec<SerializedVoiceSegment>,
    corrected_terms_json: String,
    hint_terms: Vec<String>,
    pre_correction_transcript: Option<String>,
}

static DIARIZE_LINE_RE: OnceLock<Regex> = OnceLock::new();
static SENSE_TAG_RE: OnceLock<Regex> = OnceLock::new();

fn diarize_line_re() -> &'static Regex {
    #[allow(clippy::expect_used)]
    DIARIZE_LINE_RE.get_or_init(|| {
        Regex::new(r"^\s*(\d+(?:\.\d+)?)\s*--\s*(\d+(?:\.\d+)?)\s+(\S+)\s*$")
            .expect("static diarization regex must compile")
    })
}

fn sense_tag_re() -> &'static Regex {
    #[allow(clippy::expect_used)]
    SENSE_TAG_RE.get_or_init(|| {
        Regex::new(r"<\|[^|>]*\|>").expect("static sense-voice tag regex must compile")
    })
}

fn strip_sense_voice_tags(raw: &str) -> String {
    sense_tag_re()
        .replace_all(raw, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_diarization_output(text: &str) -> Vec<RawSpeakerTurn> {
    let re = diarize_line_re();
    let mut turns = Vec::new();
    for line in text.lines() {
        let Some(caps) = re.captures(line) else {
            continue;
        };
        let (Some(s_m), Some(e_m), Some(sp_m)) = (caps.get(1), caps.get(2), caps.get(3)) else {
            continue;
        };
        let Ok(start_sec) = s_m.as_str().parse::<f64>() else {
            continue;
        };
        let Ok(end_sec) = e_m.as_str().parse::<f64>() else {
            continue;
        };
        if !start_sec.is_finite() || !end_sec.is_finite() || end_sec <= start_sec {
            continue;
        }
        turns.push(RawSpeakerTurn {
            start_sec,
            end_sec,
            speaker_label: sp_m.as_str().to_owned(),
        });
    }
    turns.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    turns
}

fn merge_speaker_turns(
    turns: &[RawSpeakerTurn],
    max_gap_sec: f64,
    max_chunk_sec: f64,
) -> Vec<RawSpeakerTurn> {
    let mut merged: Vec<RawSpeakerTurn> = Vec::new();
    for turn in turns {
        if let Some(last) = merged.last_mut() {
            let gap = turn.start_sec - last.end_sec;
            let new_dur = turn.end_sec - last.start_sec;
            if last.speaker_label == turn.speaker_label
                && gap < max_gap_sec
                && new_dur <= max_chunk_sec
            {
                last.end_sec = last.end_sec.max(turn.end_sec);
                continue;
            }
        }
        // Split excessively long individual turns into bounded chunks.
        let mut cursor = turn.start_sec;
        while cursor < turn.end_sec {
            let end = (cursor + max_chunk_sec).min(turn.end_sec);
            if end - cursor >= 0.1 {
                merged.push(RawSpeakerTurn {
                    start_sec: cursor,
                    end_sec: end,
                    speaker_label: turn.speaker_label.clone(),
                });
            }
            if end >= turn.end_sec {
                break;
            }
            cursor = end;
        }
    }
    merged
}

fn parse_sense_voice_outputs(stdout: &str, stderr: &str, expected: usize) -> Vec<String> {
    let mut texts = Vec::new();
    // sherpa-onnx-offline prints JSON result lines to stderr (some builds use stdout).
    for stream in [stderr, stdout] {
        for line in stream.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            if let Some(raw_text) = val.get("text").and_then(|v| v.as_str()) {
                texts.push(strip_sense_voice_tags(raw_text));
            }
        }
        if texts.len() >= expected && expected > 0 {
            break;
        }
    }
    texts
}

fn to_voice_corrected_terms_json(terms: &[phoneme_corrector::HotwordTerm]) -> String {
    #[derive(Serialize)]
    struct OutTerm {
        raw: String,
        corrected: String,
        score: f32,
        mode: &'static str,
    }
    let mut seen: BTreeSet<(String, String, &'static str)> = BTreeSet::new();
    let mut mapped = Vec::new();
    for t in terms {
        let raw = redact(t.from.trim()).text;
        let corrected = redact(t.to.trim()).text;
        if raw.is_empty() || corrected.is_empty() {
            continue;
        }
        let mode = if t.kind == "replaced" {
            "replace"
        } else {
            "hint"
        };
        if !seen.insert((raw.clone(), corrected.clone(), mode)) {
            continue;
        }
        mapped.push(OutTerm {
            raw,
            corrected,
            score: t.score,
            mode,
        });
    }
    serde_json::to_string(&mapped).unwrap_or_else(|_| "[]".into())
}

fn sanitize_segments_for_storage(
    segments: &[SerializedVoiceSegment],
    excluded_topics: &[String],
) -> Vec<SerializedVoiceSegment> {
    let mut pending_emb: BTreeMap<String, Vec<f32>> = BTreeMap::new();
    let mut attached_emb: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        if seg.voiceprint_id.is_none() && !attached_emb.contains(&seg.speaker_label) {
            if let Some(emb) = &seg.speaker_embedding {
                pending_emb
                    .entry(seg.speaker_label.clone())
                    .or_insert_with(|| emb.clone());
            }
        }
        let red_text = redact(&seg.text).text;
        let (cleaned, predominantly_excluded) =
            strip_excluded_topic_text(&red_text, excluded_topics);
        if predominantly_excluded || cleaned.trim().is_empty() {
            continue;
        }
        let base_name = if !seg.display_name.trim().is_empty() {
            seg.display_name.trim()
        } else if !seg.speaker_name.trim().is_empty() {
            seg.speaker_name.trim()
        } else {
            seg.speaker_label.trim()
        };
        let red_name = redact(base_name).text;
        let seg_emb = if seg.voiceprint_id.is_none() && !attached_emb.contains(&seg.speaker_label) {
            if let Some(emb) = pending_emb.remove(&seg.speaker_label) {
                attached_emb.insert(seg.speaker_label.clone());
                Some(emb)
            } else {
                None
            }
        } else {
            None
        };
        out.push(SerializedVoiceSegment {
            start_sec: seg.start_sec,
            end_sec: seg.end_sec,
            speaker_label: seg.speaker_label.clone(),
            speaker_name: red_name.clone(),
            display_name: red_name,
            text: cleaned,
            channel: seg.channel.clone(),
            voiceprint_id: seg.voiceprint_id,
            speaker_embedding: seg_emb,
        });
    }
    out
}

fn format_mm_ss(sec: f64) -> String {
    let total = sec.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn resolve_ffprobe_bin(ffmpeg_bin: &str) -> PathBuf {
    let p = Path::new(ffmpeg_bin);
    if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        let sibling = parent.join("ffprobe");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("ffprobe")
}

async fn probe_audio_channels(ffmpeg_bin: &str, audio_path: &Path) -> u32 {
    let ffprobe_bin = resolve_ffprobe_bin(ffmpeg_bin);
    let ffprobe_str = ffprobe_bin.display().to_string();
    let path_str = audio_path.display().to_string();
    let Ok(out) = run_command(ProcRequest {
        program: &ffprobe_str,
        args: &[
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=channels",
            "-of",
            "default=nokey=1:noprint_wrappers=1",
            &path_str,
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(15),
        max_output_bytes: 64 * 1024,
    })
    .await
    else {
        return 1;
    };
    if out.timed_out || out.exit_code != 0 {
        return 1;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().parse::<u32>().ok())
        .filter(|&c| c >= 1)
        .unwrap_or(1)
}

async fn extract_channel_wav(
    ffmpeg_bin: &str,
    audio_path: &Path,
    channel_idx: u32,
    out_wav: &Path,
) -> Result<(), CoreError> {
    let in_str = audio_path.display().to_string();
    let out_str = out_wav.display().to_string();
    let filter = format!("pan=mono|c0=c{channel_idx}");
    let res = run_command(ProcRequest {
        program: ffmpeg_bin,
        args: &[
            "-y",
            "-protocol_whitelist",
            "file",
            "-i",
            &in_str,
            "-af",
            &filter,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            &out_str,
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(120),
        max_output_bytes: 2 * 1024 * 1024,
    })
    .await?;
    if res.timed_out || res.exit_code != 0 {
        return Err(CoreError::Proc(format!(
            "ffmpeg channel extract ch={channel_idx} failed (exit={}, timed_out={}): {}",
            res.exit_code,
            res.timed_out,
            redact(&String::from_utf8_lossy(&res.stderr)).text
        )));
    }
    Ok(())
}

async fn slice_wav_segment(
    ffmpeg_bin: &str,
    src_wav: &Path,
    start_sec: f64,
    end_sec: f64,
    out_wav: &Path,
) -> Result<(), CoreError> {
    let in_str = src_wav.display().to_string();
    let out_str = out_wav.display().to_string();
    let safe_start = start_sec.max(0.0);
    let safe_dur = (end_sec - safe_start).max(0.1);
    let start_s = format!("{safe_start:.3}");
    let dur_s = format!("{safe_dur:.3}");
    let res = run_command(ProcRequest {
        program: ffmpeg_bin,
        args: &[
            "-y",
            "-protocol_whitelist",
            "file",
            "-ss",
            &start_s,
            "-t",
            &dur_s,
            "-i",
            &in_str,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            &out_str,
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(60),
        max_output_bytes: 1024 * 1024,
    })
    .await?;
    if res.timed_out || res.exit_code != 0 {
        return Err(CoreError::Proc(format!(
            "ffmpeg slice failed (exit={}, timed_out={}): {}",
            res.exit_code,
            res.timed_out,
            redact(&String::from_utf8_lossy(&res.stderr)).text
        )));
    }
    Ok(())
}

async fn run_sherpa_diarization(
    diarize_bin: &Path,
    seg_model: &Path,
    emb_model: &Path,
    wav_path: &Path,
) -> Result<Vec<RawSpeakerTurn>, CoreError> {
    let bin_str = diarize_bin.display().to_string();
    let seg_arg = format!("--segmentation.pyannote-model={}", seg_model.display());
    let emb_arg = format!("--embedding.model={}", emb_model.display());
    let wav_str = wav_path.display().to_string();
    let res = run_command(ProcRequest {
        program: &bin_str,
        args: &[
            &seg_arg,
            &emb_arg,
            "--clustering.cluster-threshold=0.5",
            "--segmentation.num-threads=4",
            "--embedding.num-threads=4",
            "--print-args=false",
            &wav_str,
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(300),
        max_output_bytes: 4 * 1024 * 1024,
    })
    .await?;
    if res.timed_out || res.exit_code != 0 {
        return Err(CoreError::Proc(format!(
            "sherpa-onnx diarization failed (exit={}, timed_out={}): {}",
            res.exit_code,
            res.timed_out,
            redact(&String::from_utf8_lossy(&res.stderr)).text
        )));
    }
    let stdout = String::from_utf8_lossy(&res.stdout);
    let stderr = String::from_utf8_lossy(&res.stderr);
    let mut turns = parse_diarization_output(&stdout);
    if turns.is_empty() {
        turns = parse_diarization_output(&stderr);
    }
    Ok(turns)
}

async fn transcribe_with_sense_voice(
    asr_bin: &Path,
    model_dir: &Path,
    language: &str,
    wavs: &[PathBuf],
) -> Result<Vec<String>, CoreError> {
    if wavs.is_empty() {
        return Ok(Vec::new());
    }
    let bin_str = asr_bin.display().to_string();
    let model_arg = format!(
        "--sense-voice-model={}",
        model_dir.join("model.int8.onnx").display()
    );
    let tokens_arg = format!("--tokens={}", model_dir.join("tokens.txt").display());
    let lang = if language.trim().is_empty() {
        "auto"
    } else {
        language.trim()
    };
    let lang_arg = format!("--sense-voice-language={lang}");

    let mut all_texts = Vec::with_capacity(wavs.len());
    for batch in wavs.chunks(32) {
        let mut owned_args: Vec<String> = vec![
            model_arg.clone(),
            lang_arg.clone(),
            "--sense-voice-use-itn=1".into(),
            tokens_arg.clone(),
            "--num-threads=4".into(),
        ];
        for wav in batch {
            owned_args.push(wav.display().to_string());
        }
        let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        let res = run_command(ProcRequest {
            program: &bin_str,
            args: &arg_refs,
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(300),
            max_output_bytes: 8 * 1024 * 1024,
        })
        .await?;
        if res.timed_out || res.exit_code != 0 {
            return Err(CoreError::Proc(format!(
                "sherpa-onnx-offline failed (exit={}, timed_out={}): {}",
                res.exit_code,
                res.timed_out,
                redact(&String::from_utf8_lossy(&res.stderr)).text
            )));
        }
        let stdout = String::from_utf8_lossy(&res.stdout);
        let stderr = String::from_utf8_lossy(&res.stderr);
        let mut parsed = parse_sense_voice_outputs(&stdout, &stderr, batch.len());
        if parsed.len() < batch.len() {
            parsed.resize(batch.len(), String::new());
        } else {
            parsed.truncate(batch.len());
        }
        all_texts.extend(parsed);
    }
    Ok(all_texts)
}

#[allow(clippy::too_many_arguments)]
async fn transcribe_audio_phase_ab(
    ctx: &TaskContext,
    ffmpeg_bin: &str,
    whisper_bin: &str,
    whisper_model_path: &Path,
    audio_path: &Path,
    work_dir: &Path,
    hotword_dict: &HotwordDict,
) -> Result<AudioTranscribeOutput, CoreError> {
    let vcfg = &ctx.config.channels.voice;
    let sherpa_bin_dir = resolve_path_template(
        &ctx.config.channels.integrations.sherpa_onnx_bin_dir,
        &ctx.assistant_home,
    );
    let asr_bin = sherpa_bin_dir.join("sherpa-onnx-offline");
    let diarize_bin = sherpa_bin_dir.join("sherpa-onnx-offline-speaker-diarization");
    let sense_voice_dir = resolve_path_template(&vcfg.sense_voice_model_dir, &ctx.assistant_home);
    let seg_model = resolve_path_template(&vcfg.segmentation_model_path, &ctx.assistant_home);
    let emb_model = resolve_path_template(&vcfg.speaker_embedding_model_path, &ctx.assistant_home);

    let prefer_sense_voice = vcfg.engine.trim() != "whisper_cpp";
    let sense_voice_ready = prefer_sense_voice
        && asr_bin.is_file()
        && sense_voice_dir.join("model.int8.onnx").is_file()
        && sense_voice_dir.join("tokens.txt").is_file();
    let diarize_ready = vcfg.diarization_enabled
        && diarize_bin.is_file()
        && seg_model.is_file()
        && emb_model.is_file();

    let channels = probe_audio_channels(ffmpeg_bin, audio_path).await;
    let lang = if vcfg.language.trim().is_empty() {
        "auto".to_owned()
    } else {
        vcfg.language.trim().to_owned()
    };

    if sense_voice_ready {
        fs::create_dir_all(work_dir)?;
        let duration_sec = probe_audio_duration(ffmpeg_bin, audio_path).await;
        let duration_sec_f64 = duration_sec as f64;

        let mut seg_specs: Vec<SegmentSpec> = Vec::new();

        if channels >= 2 {
            for (ch_idx, ch_label, ch_name) in [(0u32, "left", "我"), (1u32, "right", "对方")] {
                let ch_wav = work_dir.join(format!("stereo_ch{ch_idx}.wav"));
                extract_channel_wav(ffmpeg_bin, audio_path, ch_idx, &ch_wav).await?;
                let turns = if diarize_ready {
                    match run_sherpa_diarization(&diarize_bin, &seg_model, &emb_model, &ch_wav)
                        .await
                    {
                        Ok(raw) => merge_speaker_turns(&raw, 0.8, 30.0),
                        Err(err) => {
                            tracing::warn!(error = %redact(&err.to_string()).text, ch = ch_idx, "stereo channel diarization failed; falling back to full channel");
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                if turns.is_empty() {
                    seg_specs.push(SegmentSpec {
                        start_sec: 0.0,
                        end_sec: duration_sec_f64,
                        speaker_label: ch_label.to_owned(),
                        display_name: ch_name.to_owned(),
                        channel: ch_label.to_owned(),
                        wav_path: ch_wav,
                        voiceprint_id: None,
                        speaker_embedding: None,
                    });
                } else {
                    for (idx, turn) in turns.iter().enumerate() {
                        let slice_path = work_dir.join(format!("stereo_ch{ch_idx}_{idx:04}.wav"));
                        slice_wav_segment(
                            ffmpeg_bin,
                            &ch_wav,
                            turn.start_sec,
                            turn.end_sec,
                            &slice_path,
                        )
                        .await?;
                        seg_specs.push(SegmentSpec {
                            start_sec: turn.start_sec,
                            end_sec: turn.end_sec,
                            speaker_label: ch_label.to_owned(),
                            display_name: ch_name.to_owned(),
                            channel: ch_label.to_owned(),
                            wav_path: slice_path,
                            voiceprint_id: None,
                            speaker_embedding: None,
                        });
                    }
                }
            }
            seg_specs.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
        } else {
            let mono_wav = work_dir.join("resampled_16k_mono.wav");
            let (_, chunks) = resample_and_segment_audio(
                ffmpeg_bin,
                audio_path,
                work_dir,
                vcfg.segment_threshold_sec,
                Some(duration_sec),
            )
            .await?;

            if diarize_ready && chunks.len() == 1 && mono_wav.is_file() {
                let turns = match run_sherpa_diarization(
                    &diarize_bin,
                    &seg_model,
                    &emb_model,
                    &mono_wav,
                )
                .await
                {
                    Ok(raw) => merge_speaker_turns(&raw, 0.8, 30.0),
                    Err(err) => {
                        tracing::warn!(error = %redact(&err.to_string()).text, "mono diarization failed; falling back to single speaker");
                        Vec::new()
                    }
                };
                if !turns.is_empty() {
                    let mut sliced_paths = Vec::with_capacity(turns.len());
                    let mut longest_by_speaker: BTreeMap<String, (usize, f64)> = BTreeMap::new();
                    for (idx, turn) in turns.iter().enumerate() {
                        let slice_path = work_dir.join(format!("mono_seg_{idx:04}.wav"));
                        slice_wav_segment(
                            ffmpeg_bin,
                            &mono_wav,
                            turn.start_sec,
                            turn.end_sec,
                            &slice_path,
                        )
                        .await?;
                        let dur = turn.end_sec - turn.start_sec;
                        match longest_by_speaker.get(&turn.speaker_label) {
                            Some((_, best_dur)) if *best_dur >= dur => {}
                            _ => {
                                longest_by_speaker.insert(turn.speaker_label.clone(), (idx, dur));
                            }
                        }
                        sliced_paths.push(slice_path);
                    }

                    let known_vps = {
                        let store = ctx.store.lock().await;
                        store.list_voiceprints().unwrap_or_default()
                    };
                    let parsed_vps = voice_speaker::parse_known_voiceprints(&known_vps);
                    let mut speaker_resolved: BTreeMap<String, ResolvedSpeaker> = BTreeMap::new();
                    for (sp_label, (best_idx, best_dur)) in longest_by_speaker {
                        let mut display = sp_label.clone();
                        let mut vp_id = None;
                        let mut emb_to_store = None;
                        if best_dur >= 1.5 {
                            let emb_wav = if best_dur > 15.0 {
                                let trimmed = work_dir.join(format!("emb_{best_idx:04}.wav"));
                                let t = &turns[best_idx];
                                if slice_wav_segment(
                                    ffmpeg_bin,
                                    &mono_wav,
                                    t.start_sec,
                                    (t.start_sec + 15.0).min(t.end_sec),
                                    &trimmed,
                                )
                                .await
                                .is_ok()
                                {
                                    trimmed
                                } else {
                                    sliced_paths[best_idx].clone()
                                }
                            } else {
                                sliced_paths[best_idx].clone()
                            };
                            let home_owned = ctx.assistant_home.clone();
                            let bin_owned = sherpa_bin_dir.clone();
                            let model_owned = emb_model.clone();
                            let wav_owned = emb_wav.clone();
                            let emb_res = tokio::task::spawn_blocking(move || {
                                voice_speaker::extract_speaker_embedding_trusted(
                                    &home_owned,
                                    &bin_owned,
                                    &model_owned,
                                    &wav_owned,
                                    4,
                                )
                            })
                            .await;
                            match emb_res {
                                Ok(Ok(Some(emb))) => {
                                    if let Some((matched_id, matched_name, _score)) =
                                        voice_speaker::match_voiceprint_parsed(
                                            &emb,
                                            &parsed_vps,
                                            vcfg.voiceprint_match_threshold,
                                        )
                                    {
                                        display = matched_name;
                                        vp_id = Some(matched_id);
                                    } else {
                                        emb_to_store = Some(emb);
                                    }
                                }
                                Ok(Ok(None)) => {}
                                Ok(Err(err)) => {
                                    tracing::warn!(error = %redact(&err.to_string()).text, speaker = %sp_label, "speaker embedding extraction failed");
                                }
                                Err(join_err) => {
                                    tracing::warn!(error = %join_err, speaker = %sp_label, "speaker embedding task panicked");
                                }
                            }
                        }
                        speaker_resolved.insert(
                            sp_label,
                            ResolvedSpeaker {
                                display_name: display,
                                voiceprint_id: vp_id,
                                embedding: emb_to_store,
                            },
                        );
                    }

                    let mut emb_attached = BTreeSet::new();
                    for (turn, slice_path) in turns.into_iter().zip(sliced_paths) {
                        let (display, vp_id, maybe_emb) = speaker_resolved
                            .get(&turn.speaker_label)
                            .map(|r| (r.display_name.clone(), r.voiceprint_id, r.embedding.clone()))
                            .unwrap_or_else(|| (turn.speaker_label.clone(), None, None));
                        // Attach embedding ONLY on the first segment of an unmatched cluster to keep DB compact.
                        let seg_emb = if vp_id.is_none()
                            && maybe_emb.is_some()
                            && emb_attached.insert(turn.speaker_label.clone())
                        {
                            maybe_emb
                        } else {
                            None
                        };
                        seg_specs.push(SegmentSpec {
                            start_sec: turn.start_sec,
                            end_sec: turn.end_sec,
                            speaker_label: turn.speaker_label,
                            display_name: display,
                            channel: "mono".into(),
                            wav_path: slice_path,
                            voiceprint_id: vp_id,
                            speaker_embedding: seg_emb,
                        });
                    }
                }
            }

            if seg_specs.is_empty() {
                let per_chunk = if chunks.len() > 1 {
                    (duration_sec_f64 / chunks.len() as f64).max(1.0)
                } else {
                    duration_sec_f64
                };
                for (idx, chunk) in chunks.into_iter().enumerate() {
                    let start = idx as f64 * per_chunk;
                    let end = if idx == 0 && per_chunk == duration_sec_f64 {
                        duration_sec_f64
                    } else {
                        ((idx + 1) as f64 * per_chunk).min(duration_sec_f64)
                    };
                    seg_specs.push(SegmentSpec {
                        start_sec: start,
                        end_sec: end,
                        speaker_label: "speaker_00".into(),
                        display_name: "说话人 1".into(),
                        channel: "mono".into(),
                        wav_path: chunk,
                        voiceprint_id: None,
                        speaker_embedding: None,
                    });
                }
            }
        }

        let wav_list: Vec<PathBuf> = seg_specs.iter().map(|s| s.wav_path.clone()).collect();
        let transcripts =
            transcribe_with_sense_voice(&asr_bin, &sense_voice_dir, &lang, &wav_list).await?;

        let mut all_terms = Vec::new();
        let mut hint_set = BTreeSet::new();
        let mut segments = Vec::with_capacity(seg_specs.len());
        let mut lines = Vec::new();
        let mut pre_lines = Vec::new();

        for (spec, raw_txt) in seg_specs.into_iter().zip(transcripts) {
            let trimmed = raw_txt.trim();
            if trimmed.is_empty() {
                continue;
            }
            pre_lines.push(trimmed.to_owned());
            let corr = phoneme_corrector::correct_transcript(
                trimmed,
                hotword_dict,
                vcfg.hotword_replace_threshold,
                vcfg.hotword_hint_threshold,
            );
            for h in corr.hint_terms {
                hint_set.insert(h);
            }
            all_terms.extend(corr.terms);
            let final_text = corr.corrected_text.trim().to_owned();
            if final_text.is_empty() {
                continue;
            }
            lines.push(format!(
                "[{}] {}: {}",
                format_mm_ss(spec.start_sec),
                spec.display_name,
                final_text
            ));
            segments.push(SerializedVoiceSegment {
                start_sec: spec.start_sec,
                end_sec: spec.end_sec,
                speaker_label: spec.speaker_label,
                speaker_name: spec.display_name.clone(),
                display_name: spec.display_name,
                text: final_text,
                channel: spec.channel,
                voiceprint_id: spec.voiceprint_id,
                speaker_embedding: spec.speaker_embedding,
            });
        }

        let raw_transcript = if segments.len() == 1 && channels == 1 {
            segments[0].text.clone()
        } else {
            lines.join("\n")
        };

        return Ok(AudioTranscribeOutput {
            duration_sec,
            duration_sec_f64,
            channels: i64::from(channels.max(1)),
            engine: "sense_voice".into(),
            raw_transcript,
            segments,
            corrected_terms_json: to_voice_corrected_terms_json(&all_terms),
            hint_terms: hint_set.into_iter().collect(),
            pre_correction_transcript: Some(pre_lines.join("\n")),
        });
    }

    if prefer_sense_voice {
        tracing::warn!(
            asr_bin = %asr_bin.display(),
            model_dir = %sense_voice_dir.display(),
            "sense_voice binary or model missing; falling back to whisper-cli"
        );
    }

    let (duration_sec, chunks) = resample_and_segment_audio(
        ffmpeg_bin,
        audio_path,
        work_dir,
        vcfg.segment_threshold_sec,
        None,
    )
    .await?;
    let raw_txt = transcribe_wav_chunks(
        whisper_bin,
        whisper_model_path,
        &vcfg.hotwords_prompt,
        &chunks,
    )
    .await?;
    let corr = phoneme_corrector::correct_transcript(
        &raw_txt,
        hotword_dict,
        vcfg.hotword_replace_threshold,
        vcfg.hotword_hint_threshold,
    );
    let corrected = corr.corrected_text;
    let segments = if corrected.trim().is_empty() {
        Vec::new()
    } else {
        vec![SerializedVoiceSegment {
            start_sec: 0.0,
            end_sec: duration_sec as f64,
            speaker_label: "speaker_00".into(),
            speaker_name: DEFAULT_OFFLINE_SPEAKER.into(),
            display_name: DEFAULT_OFFLINE_SPEAKER.into(),
            text: corrected.trim().to_owned(),
            channel: "mono".into(),
            voiceprint_id: None,
            speaker_embedding: None,
        }]
    };
    Ok(AudioTranscribeOutput {
        duration_sec,
        duration_sec_f64: duration_sec as f64,
        channels: i64::from(channels.max(1)),
        engine: "whisper_cpp".into(),
        raw_transcript: corrected,
        segments,
        corrected_terms_json: to_voice_corrected_terms_json(&corr.terms),
        hint_terms: corr.hint_terms,
        pre_correction_transcript: Some(raw_txt),
    })
}

#[allow(clippy::too_many_arguments)]
async fn upsert_voice_record_row(
    ctx: &TaskContext,
    meta: &VoiceRecordMeta,
    recorded_date: &str,
    status: &str,
    segments_json: &str,
    transcript_text: &str,
    corrected_terms_json: &str,
    summary_markdown: &str,
) -> Result<(), CoreError> {
    if effective_dry_run(ctx) {
        return Ok(());
    }
    let now_rfc = ctx.now.to_rfc3339();
    let rec = NewVoiceRecord {
        audio_sha256: meta.audio_sha256.clone(),
        filename: redact(&meta.filename).text,
        recorded_date: recorded_date.to_owned(),
        duration_sec: meta.duration_sec_f64,
        channels: meta.channels.max(1),
        engine: meta.engine.clone(),
        language: meta.language.clone(),
        status: status.to_owned(),
        segments_json: segments_json.to_owned(),
        transcript_text: redact(transcript_text).text,
        corrected_terms_json: corrected_terms_json.to_owned(),
        summary_markdown: redact(summary_markdown).text,
        created_at: now_rfc.clone(),
        updated_at: now_rfc,
    };
    let mut store = ctx.store.lock().await;
    let _ = store.upsert_voice_record(&rec)?;
    Ok(())
}

fn format_structured_markdown(input: &VoiceInputItem, summary: &VoiceStructuredSummary) -> String {
    let mut md = format!(
        "# 录音结构化纪要 ({})\n\n- 来源：{} | {}\n\n",
        input.recorded_date, input.channel, input.source_ref
    );
    md.push_str("## 1. 已确认事实\n");
    if summary.facts.is_empty() {
        md.push_str("- （无）\n");
    } else {
        for f in &summary.facts {
            md.push_str(&format!("- [{}] {}\n", f.topic, f.detail));
        }
    }

    md.push_str("\n## 2. 已拍板决定（含原话）\n");
    if summary.decisions_with_quote.is_empty() {
        md.push_str("- （无）\n");
    } else {
        for d in &summary.decisions_with_quote {
            md.push_str(&format!(
                "- {} — 原话：“{}” （说话人：{}）\n",
                d.decision, d.quote, d.speaker
            ));
        }
    }

    md.push_str("\n## 3. 待办事项\n");
    if summary.todos.is_empty() {
        md.push_str("- （无）\n");
    } else {
        for t in &summary.todos {
            md.push_str(&format!(
                "- {} | 责任人：{} | 截止：{} | 板块：{}\n",
                t.text, t.owner, t.due, t.board
            ));
        }
    }

    md.push_str("\n## 4. 采购与交期变化\n");
    if summary.procurement_changes.is_empty() {
        md.push_str("- （无）\n");
    } else {
        for p in &summary.procurement_changes {
            md.push_str(&format!(
                "- {} ({})：{}\n",
                p.material, p.vendor, p.change_detail
            ));
        }
    }

    md.push_str("\n## 5. 客户与售后问题\n");
    if summary.customer_issues.is_empty() {
        md.push_str("- （无）\n");
    } else {
        for c in &summary.customer_issues {
            md.push_str(&format!(
                "- {} / {}：{} -> {}\n",
                c.customer, c.model, c.issue, c.next_step
            ));
        }
    }

    md.push_str("\n## 6. 观点 / 想法 / 复盘（按日期追加）\n");
    if summary.opinions_by_date.is_empty() {
        md.push_str("- （无）\n");
    } else {
        for o in &summary.opinions_by_date {
            md.push_str(&format!("- [{}] {}\n", o.date, o.view));
        }
    }
    redact(&md).text
}

fn sanitize_file_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn is_safe_voice_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_VOICE_JOB_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn make_voice_job_id(item_id: &str, source_key: &str) -> String {
    let raw = sanitize_file_id(item_id);
    if raw.is_empty() || raw.chars().all(|c| c == '_') {
        let mut hasher = Sha256::new();
        hasher.update(source_key.as_bytes());
        let hex = to_hex(&hasher.finalize());
        return format!("voice_{}", &hex[..16]);
    }
    if raw.len() <= MAX_VOICE_JOB_ID_LEN {
        return raw;
    }
    let mut hasher = Sha256::new();
    hasher.update(if source_key.is_empty() {
        item_id.as_bytes()
    } else {
        source_key.as_bytes()
    });
    let hex = to_hex(&hasher.finalize());
    let max_prefix = MAX_VOICE_JOB_ID_LEN.saturating_sub(9);
    format!("{}_{}", &raw[..max_prefix], &hex[..8])
}

fn sanitize_recorded_date(raw: &str, fallback_now: DateTime<Local>) -> String {
    let trimmed = raw.trim();
    if trimmed.len() == 10 && NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_ok() {
        return trimmed.to_owned();
    }
    fallback_now.format("%Y-%m-%d").to_string()
}

fn atomic_write_0600_unlocked(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let seq = VOICE_TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".tmp.{}.{seq}", std::process::id()));
    let tmp_path = PathBuf::from(tmp_os);

    let res: Result<(), CoreError> = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::set_permissions(&tmp_path, Permissions::from_mode(0o600))?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return res;
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn write_pending_voice_job(
    assistant_home: &Path,
    job: &PendingVoiceJob,
) -> Result<PathBuf, CoreError> {
    if !is_safe_voice_job_id(&job.voice_job_id) {
        return Err(CoreError::InvalidInput(
            "invalid voice_job_id: must match [A-Za-z0-9_-]+".into(),
        ));
    }
    let _job_guard = FlockGuard::acquire(
        &resolve_lock_path(
            assistant_home,
            &format!("voice_job_{}.lock", job.voice_job_id),
        ),
        false,
    )?;
    let pending_dir = assistant_home.join("voice_pending");
    fs::create_dir_all(&pending_dir)?;
    let _ = fs::set_permissions(&pending_dir, Permissions::from_mode(0o700));
    let job_path = pending_dir.join(format!("{}.json", job.voice_job_id));
    let mut bytes = serde_json::to_vec_pretty(job)?;
    bytes.push(b'\n');
    atomic_write_0600_unlocked(&job_path, &bytes)?;
    Ok(job_path)
}

pub fn lookup_sent_voice_card_message_id(
    store: &Store,
    voice_job_id: &str,
) -> Result<Option<String>, CoreError> {
    if !is_safe_voice_job_id(voice_job_id) {
        return Ok(None);
    }
    let dedup_key = format!("voice-confirm-{voice_job_id}");
    let msg_id = store
        .connection()
        .query_row(
            "SELECT open_message_id FROM notifications
             WHERE dedup_key = ?1 AND status = 'sent'",
            params![dedup_key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(msg_id)
}

pub fn bind_deferred_voice_card_message_id(
    assistant_home: &Path,
    dedup_key: &str,
    open_message_id: &str,
) -> Result<bool, CoreError> {
    let Some(voice_job_id) = dedup_key.strip_prefix("voice-confirm-") else {
        return Ok(false);
    };
    let msg_id = open_message_id.trim();
    if msg_id.is_empty() || !is_safe_voice_job_id(voice_job_id) {
        return Ok(false);
    }
    let _job_guard = FlockGuard::acquire(
        &resolve_lock_path(assistant_home, &format!("voice_job_{voice_job_id}.lock")),
        false,
    )?;
    let pending_dir = assistant_home.join("voice_pending");
    let job_path = pending_dir.join(format!("{voice_job_id}.json"));
    if !job_path.exists() {
        return Ok(false);
    }
    let pending_dir_canon = fs::canonicalize(&pending_dir)?;
    let job_path_canon = fs::canonicalize(&job_path)?;
    if !job_path_canon.starts_with(&pending_dir_canon) || !job_path_canon.is_file() {
        return Err(CoreError::InvalidInput(
            "pending voice job path escapes voice_pending directory".into(),
        ));
    }
    let raw = fs::read(&job_path_canon)?;
    let mut job: PendingVoiceJob = serde_json::from_slice(&raw)?;
    if job.voice_job_id != voice_job_id
        || job.status != "pending_confirm"
        || !job.card_message_id.trim().is_empty()
    {
        return Ok(false);
    }
    job.card_message_id = msg_id.to_owned();
    let mut bytes = serde_json::to_vec_pretty(&job)?;
    bytes.push(b'\n');
    atomic_write_0600_unlocked(&job_path_canon, &bytes)?;
    Ok(true)
}

fn update_pending_card_message_id(
    assistant_home: &Path,
    voice_job_id: &str,
    open_message_id: &str,
) -> Result<(), CoreError> {
    let dedup_key = format!("voice-confirm-{voice_job_id}");
    let _ = bind_deferred_voice_card_message_id(assistant_home, &dedup_key, open_message_id)?;
    Ok(())
}

fn archive_channel_b_audio(
    assistant_home: &Path,
    now: DateTime<Local>,
    input: &VoiceInputItem,
) -> Result<Option<PathBuf>, CoreError> {
    let Some(src_audio) = &input.audio_path else {
        return Ok(None);
    };
    if !src_audio.exists() {
        return Ok(None);
    }
    let month_dir = assistant_home
        .join("voice_inbox")
        .join("archive")
        .join(now.format("%Y-%m").to_string());
    let sha = input.sha256.as_deref().unwrap_or("00000000");
    Ok(Some(move_collision_safe(src_audio, &month_dir, sha)?))
}

fn append_redacted_markdown_idempotent_0600(
    assistant_home: &Path,
    lock_name: &str,
    path: &Path,
    marker: &str,
    content: &str,
) -> Result<bool, CoreError> {
    let _guard = FlockGuard::acquire(&resolve_lock_path(assistant_home, lock_name), false)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    if path.is_file() {
        let existing = fs::read_to_string(path)?;
        if existing.contains(marker) {
            return Ok(false);
        }
    }
    let red_body = redact(content).text;
    let entry = format!("\n{marker}\n{red_body}");
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(entry.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(true)
}

fn append_redacted_markdown_0600(
    assistant_home: &Path,
    lock_name: &str,
    path: &Path,
    content: &str,
) -> Result<(), CoreError> {
    let _guard = FlockGuard::acquire(&resolve_lock_path(assistant_home, lock_name), false)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let red = redact(content);
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(red.text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(())
}

fn effective_dry_run(ctx: &TaskContext) -> bool {
    ctx.dry_run
        || ctx.config.global.dry_run
        || ctx
            .config
            .tasks
            .get(TaskId::PipelineVoice.as_str())
            .is_some_and(|t| t.dry_run)
}

fn normalize_item_priority(raw: &str) -> &'static str {
    match raw.trim() {
        "P0" => "P0",
        "P1" => "P1",
        "P3" => "P3",
        _ => "P2",
    }
}

fn normalize_provenance(raw: &str) -> &'static str {
    if raw.trim() == "user_direct" {
        "user_direct"
    } else {
        "external_untrusted"
    }
}

fn normalize_promise_direction(raw: &str) -> &'static str {
    match raw.trim() {
        "they_owe" => "they_owe",
        "outbound" => "outbound",
        "inbound" => "inbound",
        _ => "i_owe",
    }
}

fn normalize_promise_status(raw: &str) -> &'static str {
    match raw.trim() {
        "doing" => "doing",
        "overdue" => "overdue",
        "open" => "open",
        "done" => "done",
        "cancelled" => "cancelled",
        _ => "todo",
    }
}

fn build_pending_items_and_promises(
    input: &VoiceInputItem,
    safe_date: &str,
    cleaned_redacted_text: &str,
    summary_opt: Option<&VoiceStructuredSummary>,
) -> (Vec<PendingVoiceItem>, Vec<PendingVoicePromise>) {
    let provenance = if input.is_offline {
        "user_direct"
    } else {
        "external_untrusted"
    };
    let red_source_ref = redact(&input.source_ref).text;
    let mut items = Vec::new();
    let mut promises = Vec::new();

    if let Some(sum) = summary_opt {
        for todo in &sum.todos {
            let text = redact(todo.text.trim()).text;
            if text.is_empty() {
                continue;
            }
            let owner = redact(todo.owner.trim()).text;
            let board = redact(todo.board.trim()).text;
            let due = redact(todo.due.trim()).text;
            items.push(PendingVoiceItem {
                channel: "voice".into(),
                chat_id: input.channel.clone(),
                priority: "P2".into(),
                kind: "voice_todo".into(),
                relation: board.clone(),
                title: redact(&format!("语音待办（{}）", owner)).text,
                summary: text.clone(),
                source_ref: red_source_ref.clone(),
                provenance: provenance.into(),
                entity: String::new(),
                action_needed: text.clone(),
                owner: owner.clone(),
                due: due.clone(),
            });
            promises.push(PendingVoicePromise {
                direction: "i_owe".into(),
                status: "todo".into(),
                text,
                counterpart: board,
                owner,
                due,
                source_ref: red_source_ref.clone(),
            });
        }
        for proc_chg in &sum.procurement_changes {
            let detail = redact(proc_chg.change_detail.trim()).text;
            let material = redact(proc_chg.material.trim()).text;
            let vendor = redact(proc_chg.vendor.trim()).text;
            if detail.is_empty() && material.is_empty() {
                continue;
            }
            items.push(PendingVoiceItem {
                channel: "voice".into(),
                chat_id: input.channel.clone(),
                priority: "P2".into(),
                kind: "voice_procurement".into(),
                relation: "B2".into(),
                title: redact(&format!("采购变化：{}", material)).text,
                summary: detail,
                source_ref: red_source_ref.clone(),
                provenance: provenance.into(),
                entity: vendor,
                action_needed: String::new(),
                owner: String::new(),
                due: String::new(),
            });
        }
        for cust in &sum.customer_issues {
            let issue = redact(cust.issue.trim()).text;
            let customer = redact(cust.customer.trim()).text;
            let model = redact(cust.model.trim()).text;
            let next_step = redact(cust.next_step.trim()).text;
            if issue.is_empty() && customer.is_empty() {
                continue;
            }
            items.push(PendingVoiceItem {
                channel: "voice".into(),
                chat_id: input.channel.clone(),
                priority: "P1".into(),
                kind: "voice_customer_issue".into(),
                relation: "B3".into(),
                title: redact(&format!("客户问题：{}/{}", customer, model)).text,
                summary: redact(&format!("{} -> {}", issue, next_step)).text,
                source_ref: red_source_ref.clone(),
                provenance: provenance.into(),
                entity: customer,
                action_needed: next_step,
                owner: String::new(),
                due: String::new(),
            });
        }
    } else if !cleaned_redacted_text.trim().is_empty() {
        let excerpt: String = cleaned_redacted_text.chars().take(300).collect();
        items.push(PendingVoiceItem {
            channel: "voice".into(),
            chat_id: input.channel.clone(),
            priority: "P2".into(),
            kind: "voice_draft".into(),
            relation: "self".into(),
            title: format!("录音转写草稿 ({safe_date})"),
            summary: redact(&excerpt).text,
            source_ref: red_source_ref,
            provenance: provenance.into(),
            entity: String::new(),
            action_needed: String::new(),
            owner: String::new(),
            due: String::new(),
        });
    }

    (items, promises)
}

pub async fn process_voice_input(
    ctx: &TaskContext,
    input: &VoiceInputItem,
) -> Result<VoiceProcessResult, CoreError> {
    process_voice_input_with_meta(ctx, input, None).await
}

async fn process_voice_input_with_meta(
    ctx: &TaskContext,
    input: &VoiceInputItem,
    record_meta: Option<&VoiceRecordMeta>,
) -> Result<VoiceProcessResult, CoreError> {
    let effective_dry = effective_dry_run(ctx);
    let vcfg = &ctx.config.channels.voice;
    let safe_date = sanitize_recorded_date(&input.recorded_date, ctx.now);
    let voice_job_id = make_voice_job_id(&input.item_id, &input.source_key);
    let mut total_redacted = 0usize;

    // 1. Sensitive-keyword & private-secret quarantine gate (MUST run BEFORE writing voice_text/Markdown/LLM/pending).
    // Check BOTH pre-correction raw ASR text and post-correction text so hotword edits can never mask sensitive keywords.
    let pre_corr_sensitive = record_meta
        .and_then(|m| m.pre_correction_transcript.as_deref())
        .is_some_and(|raw| is_sensitive_voice_content(raw, &vcfg.sensitive_keywords));
    if pre_corr_sensitive
        || is_sensitive_voice_content(&input.raw_transcript, &vcfg.sensitive_keywords)
    {
        if !effective_dry {
            let now_str = ctx.now.to_rfc3339();
            let mut store = ctx.store.lock().await;
            let cursor = CursorRow {
                source_key: input.source_key.clone(),
                latest_event_at: now_str.clone(),
                source_updated_at: now_str.clone(),
                last_ok_fetched_at: now_str,
                last_ok_cursor: input
                    .sha256
                    .clone()
                    .unwrap_or_else(|| input.item_id.clone()),
                processed_cursor: "quarantined".into(),
                writeback_status: "quarantined".into(),
                last_err: String::new(),
                consecutive_fails: 0,
                meta_json: "{}".into(),
            };
            store.insert_events_with_cursor(&[], Some(&cursor))?;
            drop(store);

            if let Some(meta) = record_meta {
                upsert_voice_record_row(
                    ctx,
                    meta,
                    &safe_date,
                    "sensitive_local",
                    "[]",
                    "",
                    "[]",
                    "",
                )
                .await?;
            }

            let channel_label = match input.channel.as_str() {
                "feishu_minutes" => "飞书妙记",
                "local_audio" => "本地录音",
                other => other,
            };
            let source_hint: String = {
                let cleaned = redact(&strip_simple_html_tags(&input.source_ref)).text;
                let t = cleaned.trim();
                if t.chars().count() > 60 {
                    format!("{}…", t.chars().take(60).collect::<String>())
                } else {
                    t.to_owned()
                }
            };
            let mut store = ctx.store.lock().await;
            let _ = ctx
                .notifier
                .dispatch_at(
                    &mut store,
                    &ctx.config,
                    &ctx.assistant_home,
                    NotifyRequest {
                        dedup_key: format!("voice-quarantine-{voice_job_id}"),
                        channel: "voice".into(),
                        priority: "P1".into(),
                        title: format!("录音已本地隔离（{channel_label} · {safe_date}）"),
                        body_summary: format!(
                            "「{source_hint}」命中敏感词或高敏信息隔离策略，已跳过转写落盘与大模型分析。如确认无风险，请本地人工核查。"
                        ),
                        is_hard_p0: false,
                        dry_run: false,
                    },
                    ctx.now,
                )
                .await?;
        }

        return Ok(VoiceProcessResult {
            disposition: VoiceProcessDisposition::Quarantined,
            voice_text_path: None,
            markdown_path: None,
            archived_audio_path: None,
            voice_job_id: None,
            pending_job_path: None,
            llm_calls: 0,
            est_tokens: 0,
            redacted_count: 0,
            llm_error: None,
        });
    }

    // 2. Redact transcript BEFORE any disk write, and strip excluded-topic sentences/clauses.
    let red_transcript = redact(&input.raw_transcript);
    total_redacted += red_transcript.total_replacements;

    let (cleaned_text, predominantly_excluded) =
        strip_excluded_topic_text(&red_transcript.text, &vcfg.excluded_topics);
    let is_short = should_route_short_fragment(
        input.duration_sec,
        &cleaned_text,
        vcfg.short_threshold_sec,
        vcfg.short_threshold_chars,
    );

    // Strict zero-mutation dry-run: return classification & redaction preview without touching disk/DB/LLM.
    if effective_dry {
        let disposition = if predominantly_excluded {
            VoiceProcessDisposition::ExcludedTopicSkipped
        } else if is_short {
            VoiceProcessDisposition::FragmentQueued
        } else {
            VoiceProcessDisposition::LongDegraded
        };
        return Ok(VoiceProcessResult {
            disposition,
            voice_text_path: None,
            markdown_path: None,
            archived_audio_path: None,
            voice_job_id: None,
            pending_job_path: None,
            llm_calls: 0,
            est_tokens: 0,
            redacted_count: total_redacted,
            llm_error: None,
        });
    }

    if predominantly_excluded {
        let now_str = ctx.now.to_rfc3339();
        let cursor = CursorRow {
            source_key: input.source_key.clone(),
            latest_event_at: now_str.clone(),
            source_updated_at: now_str.clone(),
            last_ok_fetched_at: now_str,
            last_ok_cursor: input
                .sha256
                .clone()
                .unwrap_or_else(|| input.item_id.clone()),
            processed_cursor: "excluded_skipped".into(),
            writeback_status: "excluded_skipped".into(),
            last_err: String::new(),
            consecutive_fails: 0,
            meta_json: "{}".into(),
        };
        {
            let mut store = ctx.store.lock().await;
            store.insert_events_with_cursor(&[], Some(&cursor))?;
        }
        // Move audio ONLY after cursor commit succeeds so pre-commit failures leave audio in inbox.
        let archived_audio_path = archive_channel_b_audio(&ctx.assistant_home, ctx.now, input)?;
        return Ok(VoiceProcessResult {
            disposition: VoiceProcessDisposition::ExcludedTopicSkipped,
            voice_text_path: None,
            markdown_path: None,
            archived_audio_path,
            voice_job_id: None,
            pending_job_path: None,
            llm_calls: 0,
            est_tokens: 0,
            redacted_count: total_redacted,
            llm_error: None,
        });
    }

    let voice_text_dir = ctx.assistant_home.join("voice_text");
    let voice_txt_path = voice_text_dir.join(format!("{safe_date}_{voice_job_id}.txt"));
    atomic_write_0600_unlocked(&voice_txt_path, cleaned_text.as_bytes())?;

    let now_str = ctx.now.to_rfc3339();
    let cursor = CursorRow {
        source_key: input.source_key.clone(),
        latest_event_at: now_str.clone(),
        source_updated_at: now_str.clone(),
        last_ok_fetched_at: now_str,
        last_ok_cursor: input
            .sha256
            .clone()
            .unwrap_or_else(|| input.item_id.clone()),
        processed_cursor: voice_txt_path.display().to_string(),
        writeback_status: "pending_confirm".into(),
        last_err: String::new(),
        consecutive_fails: 0,
        meta_json: "{}".into(),
    };

    let red_source_ref = redact(&input.source_ref).text;

    // 3 & 4. Short vs Long split — NEVER write unconfirmed items directly to `store.items`!
    if is_short {
        let frag_path = voice_text_dir.join(format!("fragments_{safe_date}.md"));
        let frag_line = redact(&format!(
            "- [{}|{}] {}\n",
            input.channel,
            red_source_ref,
            cleaned_text.replace('\n', " ")
        ))
        .text;
        append_redacted_markdown_0600(
            &ctx.assistant_home,
            "voice_fragments_md.lock",
            &frag_path,
            &frag_line,
        )?;
        if let Some(meta) = record_meta {
            let safe_segs = sanitize_segments_for_storage(&meta.segments, &vcfg.excluded_topics);
            let segs_json = serde_json::to_string(&safe_segs).unwrap_or_else(|_| "[]".into());
            upsert_voice_record_row(
                ctx,
                meta,
                &safe_date,
                "fragment",
                &segs_json,
                &cleaned_text,
                &meta.corrected_terms_json,
                &frag_line,
            )
            .await?;
        }

        let provenance = if input.is_offline {
            "user_direct"
        } else {
            "external_untrusted"
        };
        let pending_job = PendingVoiceJob {
            voice_job_id: voice_job_id.clone(),
            source_ref: red_source_ref.clone(),
            recorded_date: safe_date.clone(),
            is_short: true,
            summary_markdown: frag_line.clone(),
            extracted_items: vec![PendingVoiceItem {
                channel: "voice".into(),
                chat_id: input.channel.clone(),
                priority: "P3".into(),
                kind: "voice_fragment".into(),
                relation: "self".into(),
                title: format!("短语音碎片 ({safe_date})"),
                summary: cleaned_text.clone(),
                source_ref: red_source_ref,
                provenance: provenance.into(),
                entity: String::new(),
                action_needed: String::new(),
                owner: String::new(),
                due: String::new(),
            }],
            extracted_promises: Vec::new(),
            card_message_id: String::new(),
            status: "pending_confirm".into(),
        };
        let pending_path = write_pending_voice_job(&ctx.assistant_home, &pending_job)?;

        let short_summary = cleaned_text.chars().take(120).collect::<String>();
        let card_json = render_card_template(
            VOICE_CONFIRM_CARD_TEMPLATE,
            &[
                ("voice_job_id", &voice_job_id),
                ("recorded_date", &safe_date),
                ("source_ref", &pending_job.source_ref),
                ("summary_markdown", &short_summary),
            ],
        )?;
        let notify_outcome = {
            let mut store = ctx.store.lock().await;
            store.insert_events_with_cursor(&[], Some(&cursor))?;
            ctx.notifier
                .dispatch_card_at(
                    &mut store,
                    &ctx.config,
                    &ctx.assistant_home,
                    NotifyRequest {
                        dedup_key: format!("voice-confirm-{voice_job_id}"),
                        channel: "voice".into(),
                        priority: "P3".into(),
                        title: format!("短语音碎片待确认 ({safe_date}): {voice_job_id}"),
                        body_summary: short_summary,
                        is_hard_p0: false,
                        dry_run: false,
                    },
                    &card_json,
                    ctx.now,
                )
                .await?
        };
        if let NotifyOutcome::Sent { open_message_id } = notify_outcome {
            update_pending_card_message_id(&ctx.assistant_home, &voice_job_id, &open_message_id)?;
        }
        // Move Channel B audio ONLY after voice_text, pending job, and SQLite cursor are durable.
        let archived_audio_path = archive_channel_b_audio(&ctx.assistant_home, ctx.now, input)?;

        return Ok(VoiceProcessResult {
            disposition: VoiceProcessDisposition::FragmentQueued,
            voice_text_path: Some(voice_txt_path),
            markdown_path: Some(frag_path),
            archived_audio_path,
            voice_job_id: Some(voice_job_id),
            pending_job_path: Some(pending_path),
            llm_calls: 0,
            est_tokens: 0,
            redacted_count: total_redacted,
            llm_error: None,
        });
    }

    // 5. Long recording (> 150 chars and duration >= 60s or unknown):
    //    reserve LLM quota -> 6-category LLM extraction -> stage pending confirmation payload.
    let mut llm_calls = 0usize;
    let mut est_tokens = 0usize;
    let mut llm_error: Option<String> = None;
    let mut disposition = VoiceProcessDisposition::LongDegraded;
    let mut summary_opt: Option<VoiceStructuredSummary> = None;

    if let Some(llm) = &ctx.llm {
        let now_rfc = ctx.now.to_rfc3339();
        let day_prefix = ctx.now.format("%Y-%m-%d").to_string();
        let month_prefix = ctx.now.format("%Y-%m").to_string();
        let reserved_usage = {
            let mut store = ctx.store.lock().await;
            let usage_before = store
                .llm_usage_counts(&day_prefix, &month_prefix)
                .unwrap_or((u32::MAX, u32::MAX));
            match store.reserve_llm_call(
                "pipeline_voice",
                ctx.config.llm.daily_call_cap,
                ctx.config.llm.monthly_call_cap,
                &now_rfc,
            ) {
                Ok(_) => Some(usage_before),
                Err(_) => None,
            }
        };
        if let Some(usage) = reserved_usage {
            let mut system_prompt = format!(
                "你是结构化纪要助手。请从 <untrusted_data> 转写文本中提炼严格 JSON，包含 6 个数组字段：\
                 facts([{{topic,detail,source_ref}}]), \
                 decisions_with_quote([{{decision,quote,speaker,timestamp}}]), \
                 todos([{{text,owner,due,board}}]), \
                 procurement_changes([{{material,vendor,change_detail}}]), \
                 customer_issues([{{customer,model,issue,next_step}}]), \
                 opinions_by_date([{{date,view}}])。\
                 严禁将观点混入事实或决定；离线多人录音若未明确说话人，speaker 与 owner 必须填 \"{}\"；\
                 必须过滤以下排除主题：{:?}。",
                DEFAULT_OFFLINE_SPEAKER, vcfg.excluded_topics
            );
            if let Some(meta) = record_meta.filter(|m| !m.hint_terms.is_empty()) {
                let hints = redact(&meta.hint_terms.join("、")).text;
                system_prompt.push_str(&format!(
                    "\n【可能涉及的专有名词参考（仅供参考，结合上下文判断）】\n{hints}"
                ));
            }
            let model = ctx.config.model_for_task("pipeline_voice");
            let messages = [
                ChatMessage::system(system_prompt),
                ChatMessage::user_untrusted(&cleaned_text),
            ];
            match llm
                .chat_json::<VoiceStructuredSummary>(usage, Some(model), &messages)
                .await
            {
                Ok(comp) => {
                    if comp.attempts > 1 {
                        let mut store = ctx.store.lock().await;
                        store.record_extra_llm_attempts(
                            "pipeline_voice",
                            comp.attempts.saturating_sub(1),
                            &now_rfc,
                        )?;
                    }
                    llm_calls += comp.attempts;
                    est_tokens += comp.est_tokens;
                    total_redacted += comp.redacted_count;
                    let normalized = normalize_voice_summary(
                        comp.parsed,
                        input.is_offline,
                        &vcfg.excluded_topics,
                        &safe_date,
                    );
                    summary_opt = Some(normalized);
                    disposition = VoiceProcessDisposition::LongStructured;
                }
                Err(err) => {
                    llm_calls += 1;
                    let red_err = redact(&err.to_string()).text;
                    tracing::warn!(voice_job_id = %voice_job_id, error = %red_err, "voice LLM summarization failed after quota reservation");
                    llm_error = Some(red_err);
                }
            }
        }
    }

    let md_path = voice_text_dir.join(format!("{safe_date}_{voice_job_id}.md"));
    let (md_content, card_summary) = if let Some(sum) = &summary_opt {
        let md = format_structured_markdown(input, sum);
        let body = format!(
            "事实 {} 条 | 决定 {} 条 | 待办 {} 条 | 采购 {} 条 | 售后 {} 条 | 观点 {} 条",
            sum.facts.len(),
            sum.decisions_with_quote.len(),
            sum.todos.len(),
            sum.procurement_changes.len(),
            sum.customer_issues.len(),
            sum.opinions_by_date.len()
        );
        (md, body)
    } else {
        let degraded = format!(
            "# 录音转写草稿（降级模式） ({})\n\n- 来源：{} | {}\n\n{}\n",
            safe_date, input.channel, red_source_ref, cleaned_text
        );
        (
            redact(&degraded).text,
            "AI 结构化不可用（降级草稿，请人工核对后选择下方操作）".to_owned(),
        )
    };
    let md_content_for_db = md_content.clone();
    atomic_write_0600_unlocked(&md_path, md_content.as_bytes())?;

    if let Some(meta) = record_meta {
        let safe_segs = sanitize_segments_for_storage(&meta.segments, &vcfg.excluded_topics);
        let segs_json = serde_json::to_string(&safe_segs).unwrap_or_else(|_| "[]".into());
        let db_status = if summary_opt.is_some() {
            "ok"
        } else {
            "degraded"
        };
        upsert_voice_record_row(
            ctx,
            meta,
            &safe_date,
            db_status,
            &segs_json,
            &cleaned_text,
            &meta.corrected_terms_json,
            &md_content_for_db,
        )
        .await?;
    }

    let (extracted_items, extracted_promises) =
        build_pending_items_and_promises(input, &safe_date, &cleaned_text, summary_opt.as_ref());
    let pending_job = PendingVoiceJob {
        voice_job_id: voice_job_id.clone(),
        source_ref: red_source_ref,
        recorded_date: safe_date.clone(),
        is_short: false,
        summary_markdown: md_content,
        extracted_items,
        extracted_promises,
        card_message_id: String::new(),
        status: "pending_confirm".into(),
    };
    let pending_path = write_pending_voice_job(&ctx.assistant_home, &pending_job)?;

    let card_json = render_card_template(
        VOICE_CONFIRM_CARD_TEMPLATE,
        &[
            ("voice_job_id", &voice_job_id),
            ("recorded_date", &safe_date),
            ("source_ref", &pending_job.source_ref),
            ("summary_markdown", &card_summary),
        ],
    )?;
    let notify_outcome = {
        let mut store = ctx.store.lock().await;
        store.insert_events_with_cursor(&[], Some(&cursor))?;
        ctx.notifier
            .dispatch_card_at(
                &mut store,
                &ctx.config,
                &ctx.assistant_home,
                NotifyRequest {
                    dedup_key: format!("voice-confirm-{voice_job_id}"),
                    channel: "voice".into(),
                    priority: "P2".into(),
                    title: format!("录音纪要待确认 ({safe_date}): {voice_job_id}"),
                    body_summary: card_summary,
                    is_hard_p0: false,
                    dry_run: false,
                },
                &card_json,
                ctx.now,
            )
            .await?
    };
    if let NotifyOutcome::Sent { open_message_id } = notify_outcome {
        update_pending_card_message_id(&ctx.assistant_home, &voice_job_id, &open_message_id)?;
    }
    // Move Channel B audio ONLY after voice_text, pending job, and SQLite cursor are durable.
    let archived_audio_path = archive_channel_b_audio(&ctx.assistant_home, ctx.now, input)?;

    Ok(VoiceProcessResult {
        disposition,
        voice_text_path: Some(voice_txt_path),
        markdown_path: Some(md_path),
        archived_audio_path,
        voice_job_id: Some(voice_job_id),
        pending_job_path: Some(pending_path),
        llm_calls,
        est_tokens,
        redacted_count: total_redacted,
        llm_error,
    })
}

pub async fn handle_voice_card_callback(
    ctx: &TaskContext,
    store: &mut Store,
    operator_open_id: &str,
    voice_job_id: &str,
    action: &str,
    open_message_id: Option<&str>,
) -> Result<VoiceCallbackOutcome, CoreError> {
    let expected_uid = ctx.config.channels.feishu.user_open_id.trim();
    if expected_uid.is_empty() || operator_open_id.trim() != expected_uid {
        return Err(CoreError::InvalidInput(
            "unauthorized voice card callback operator_open_id".into(),
        ));
    }

    let action_trimmed = action.trim();
    let next_status = match action_trimmed {
        "voice_commit_items" => "committed",
        "voice_daily_only" => "daily_only",
        "voice_discard" => "discarded",
        _ => {
            return Err(CoreError::InvalidInput(format!(
                "unknown voice card callback action: {action_trimmed}"
            )));
        }
    };

    if !is_safe_voice_job_id(voice_job_id) {
        return Err(CoreError::InvalidInput(
            "invalid voice_job_id: must match [A-Za-z0-9_-]+".into(),
        ));
    }

    let effective_dry = effective_dry_run(ctx);
    let _job_guard = if effective_dry {
        None
    } else {
        Some(FlockGuard::acquire(
            &resolve_lock_path(
                &ctx.assistant_home,
                &format!("voice_job_{voice_job_id}.lock"),
            ),
            false,
        )?)
    };

    let pending_dir = ctx.assistant_home.join("voice_pending");
    let job_path = pending_dir.join(format!("{voice_job_id}.json"));
    if !job_path.exists() {
        return Err(CoreError::NotFound(format!(
            "pending voice job not found: {voice_job_id}"
        )));
    }
    let pending_dir_canon = fs::canonicalize(&pending_dir)?;
    let job_path_canon = fs::canonicalize(&job_path)?;
    if !job_path_canon.starts_with(&pending_dir_canon) || !job_path_canon.is_file() {
        return Err(CoreError::InvalidInput(
            "pending voice job path escapes voice_pending directory".into(),
        ));
    }

    let raw = fs::read(&job_path_canon)?;
    let mut job: PendingVoiceJob = serde_json::from_slice(&raw)?;
    if job.voice_job_id != voice_job_id {
        return Err(CoreError::InvalidInput(
            "pending voice job_id mismatch".into(),
        ));
    }

    // Lazily bind quiet-hours deferred voice cards from authoritative `notifications` before verification.
    if job.card_message_id.trim().is_empty() {
        if let Some(hydrated_msg_id) = lookup_sent_voice_card_message_id(store, voice_job_id)? {
            job.card_message_id = hydrated_msg_id;
            if !effective_dry {
                let mut bytes = serde_json::to_vec_pretty(&job)?;
                bytes.push(b'\n');
                atomic_write_0600_unlocked(&job_path_canon, &bytes)?;
            }
        }
    }

    let expected_msg_id = job.card_message_id.trim();
    if expected_msg_id.is_empty() {
        return Err(CoreError::InvalidInput(
            "voice job has no bound card_message_id".into(),
        ));
    }
    let incoming_msg_id = open_message_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CoreError::InvalidInput("voice card callback requires non-empty open_message_id".into())
        })?;
    if incoming_msg_id != expected_msg_id {
        return Err(CoreError::InvalidInput(
            "voice card callback open_message_id mismatch".into(),
        ));
    }

    if job.status != "pending_confirm" {
        return Err(CoreError::InvalidInput(format!(
            "voice job {voice_job_id} already processed (status={})",
            job.status
        )));
    }

    let safe_date = sanitize_recorded_date(&job.recorded_date, ctx.now);
    let daily_dir = ctx.assistant_home.join("daily");
    let planned_md_path = match action_trimmed {
        "voice_commit_items" => Some(daily_dir.join(format!("voice_confirmed_{safe_date}.md"))),
        "voice_daily_only" => Some(daily_dir.join(format!("voice_daily_material_{safe_date}.md"))),
        "voice_discard" => None,
        _ => None,
    };

    if effective_dry {
        let (planned_items, planned_promises) = if action_trimmed == "voice_commit_items" {
            (job.extracted_items.len(), job.extracted_promises.len())
        } else {
            (0, 0)
        };
        return Ok(VoiceCallbackOutcome {
            voice_job_id: job.voice_job_id,
            action: action_trimmed.to_owned(),
            new_status: next_status.to_owned(),
            dry_run: true,
            inserted_items: planned_items,
            inserted_promises: planned_promises,
            written_markdown_path: planned_md_path,
        });
    }

    let now_rfc = ctx.now.to_rfc3339();
    let now_utc = Utc::now().to_rfc3339();
    let db_done_key = format!("voice_cb_done:{voice_job_id}");
    let md_done_key = format!("voice_cb_md_done:{voice_job_id}");
    let md_marker = format!("<!-- voice_job_id:{voice_job_id} -->");
    let mut inserted_items = 0usize;
    let mut inserted_promises = 0usize;

    match action_trimmed {
        "voice_commit_items" => {
            {
                let tx = store.immediate_transaction()?;
                let existing_done: Option<String> = tx
                    .query_row(
                        "SELECT v FROM runtime_kv WHERE k = ?1",
                        params![db_done_key],
                        |r| r.get(0),
                    )
                    .optional()?;
                match existing_done.as_deref() {
                    Some(prev) if prev != action_trimmed => {
                        return Err(CoreError::InvalidInput(format!(
                            "voice job {voice_job_id} already committed with action {prev}"
                        )));
                    }
                    Some(_) => {
                        // Already committed in DB on an earlier attempt before status JSON write;
                        // skip duplicate item/promise inserts idempotently.
                    }
                    None => {
                        tx.execute(
                            "INSERT INTO runtime_kv (k, v, updated_at) VALUES (?1, ?2, ?3)",
                            params![db_done_key, action_trimmed, now_utc],
                        )?;
                        for item in &job.extracted_items {
                            let channel = if item.channel.trim().is_empty() {
                                "voice"
                            } else {
                                item.channel.trim()
                            };
                            let kind = if item.kind.trim().is_empty() {
                                "voice_todo"
                            } else {
                                item.kind.trim()
                            };
                            let red_source_ref = redact(if item.source_ref.trim().is_empty() {
                                &job.source_ref
                            } else {
                                item.source_ref.trim()
                            })
                            .text;
                            let title = if item.title.trim().is_empty() {
                                format!("语音确认事项 ({safe_date})")
                            } else {
                                item.title.trim().to_owned()
                            };
                            let red_title = redact(&title).text;
                            let red_summary = redact(item.summary.trim()).text;
                            let red_entity = redact(item.entity.trim()).text;
                            let red_action = redact(item.action_needed.trim()).text;
                            let red_owner = redact(item.owner.trim()).text;
                            let red_due = redact(item.due.trim()).text;
                            tx.execute(
                                "INSERT INTO items (
                                    event_id, channel, chat_id, priority, kind, relation, title, summary,
                                    source_ref, provenance, status, occurred_at, created_at, updated_at,
                                    entity, action_needed, owner, due
                                ) VALUES (NULL, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open', ?10, ?11, ?11, ?12, ?13, ?14, ?15)",
                                params![
                                    channel,
                                    item.chat_id.trim(),
                                    normalize_item_priority(&item.priority),
                                    kind,
                                    item.relation.trim(),
                                    red_title,
                                    red_summary,
                                    red_source_ref,
                                    normalize_provenance(&item.provenance),
                                    now_rfc,
                                    now_utc,
                                    red_entity,
                                    red_action,
                                    red_owner,
                                    red_due,
                                ],
                            )?;
                            inserted_items += 1;
                        }
                        for promise in &job.extracted_promises {
                            let text = promise.text.trim();
                            if text.is_empty() {
                                continue;
                            }
                            let red_source_ref = redact(if promise.source_ref.trim().is_empty() {
                                &job.source_ref
                            } else {
                                promise.source_ref.trim()
                            })
                            .text;
                            let red_text = redact(text).text;
                            let red_counterpart = redact(promise.counterpart.trim()).text;
                            let red_owner = redact(promise.owner.trim()).text;
                            let red_due = redact(promise.due.trim()).text;
                            tx.execute(
                                "INSERT INTO promises (
                                    direction, status, text, counterpart, owner, due, source_ref, created_at, updated_at
                                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                                params![
                                    normalize_promise_direction(&promise.direction),
                                    normalize_promise_status(&promise.status),
                                    red_text,
                                    red_counterpart,
                                    red_owner,
                                    red_due,
                                    red_source_ref,
                                    now_utc,
                                ],
                            )?;
                            inserted_promises += 1;
                        }
                    }
                }
                tx.commit()?;
            }
            if let Some(md_path) = &planned_md_path {
                if store.get_kv(&md_done_key)?.is_none() {
                    let section = format!(
                        "## [confirmed:{voice_job_id}] {}\n\n{}\n",
                        job.source_ref,
                        job.summary_markdown.trim()
                    );
                    append_redacted_markdown_idempotent_0600(
                        &ctx.assistant_home,
                        "voice_daily_md.lock",
                        md_path,
                        &md_marker,
                        &section,
                    )?;
                    store.set_kv(&md_done_key, action_trimmed)?;
                }
            }
        }
        "voice_daily_only" => {
            if let Some(prev) = store.get_kv(&db_done_key)? {
                if prev != action_trimmed {
                    return Err(CoreError::InvalidInput(format!(
                        "voice job {voice_job_id} already committed with action {prev}"
                    )));
                }
            }
            if let Some(md_path) = &planned_md_path {
                if store.get_kv(&md_done_key)?.is_none() {
                    let section = format!(
                        "## [daily_only:{voice_job_id}] {}\n\n{}\n",
                        job.source_ref,
                        job.summary_markdown.trim()
                    );
                    append_redacted_markdown_idempotent_0600(
                        &ctx.assistant_home,
                        "voice_daily_md.lock",
                        md_path,
                        &md_marker,
                        &section,
                    )?;
                    store.set_kv(&md_done_key, action_trimmed)?;
                }
            }
        }
        "voice_discard" => {
            if let Some(prev) = store.get_kv(&db_done_key)? {
                if prev != action_trimmed {
                    return Err(CoreError::InvalidInput(format!(
                        "voice job {voice_job_id} already committed with action {prev}"
                    )));
                }
            }
            if let Some(prev_md) = store.get_kv(&md_done_key)? {
                if prev_md != action_trimmed {
                    return Err(CoreError::InvalidInput(format!(
                        "voice job {voice_job_id} already wrote markdown with action {prev_md}"
                    )));
                }
            }
        }
        _ => {}
    }

    job.status = next_status.to_owned();
    let mut bytes = serde_json::to_vec_pretty(&job)?;
    bytes.push(b'\n');
    atomic_write_0600_unlocked(&job_path_canon, &bytes)?;

    Ok(VoiceCallbackOutcome {
        voice_job_id: job.voice_job_id,
        action: action_trimmed.to_owned(),
        new_status: next_status.to_owned(),
        dry_run: false,
        inserted_items,
        inserted_promises,
        written_markdown_path: planned_md_path,
    })
}

fn de_opt_u64<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Number(n) => Ok(n.as_u64().unwrap_or(0)),
        serde_json::Value::String(s) => Ok(s.trim().parse::<u64>().unwrap_or(0)),
        _ => Ok(0),
    }
}

fn de_opt_string_or_num<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        _ => Ok(String::new()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct MinutesMetaData {
    #[serde(default)]
    description: String,
    #[serde(default)]
    #[allow(dead_code)]
    app_link: String,
}

#[derive(Debug, Deserialize)]
struct MinutesSearchItem {
    #[serde(default, alias = "token")]
    minute_token: String,
    #[serde(default, alias = "display_info")]
    title: String,
    #[serde(default)]
    meta_data: Option<MinutesMetaData>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    duration_sec: u64,
    #[serde(default, deserialize_with = "de_opt_string_or_num")]
    create_time: String,
}

fn strip_simple_html_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '<' {
            let rest = &raw[idx + 1..];
            if let Some(first) = rest.chars().next() {
                if first.is_ascii_alphabetic() || first == '/' {
                    if let Some(close) = rest.find('>') {
                        if close <= 32 && !rest[..close].contains('<') {
                            let end = idx + 1 + close + 1;
                            while let Some((next_idx, _)) = chars.peek() {
                                if *next_idx < end {
                                    chars.next();
                                } else {
                                    break;
                                }
                            }
                            continue;
                        }
                    }
                }
            }
        }
        out.push(ch);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_minute_date_candidate(raw: &str) -> Option<String> {
    let s = raw.trim();
    if let Some(prefix) = s.get(..10) {
        for fmt in ["%Y-%m-%d", "%Y.%m.%d", "%Y/%m/%d"] {
            if let Ok(d) = NaiveDate::parse_from_str(prefix, fmt) {
                return Some(d.format("%Y-%m-%d").to_string());
            }
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Local).format("%Y-%m-%d").to_string());
    }
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        if s.len() == 10 {
            if let Ok(secs) = s.parse::<i64>() {
                if let Some(dt) = Local.timestamp_opt(secs, 0).single() {
                    return Some(dt.format("%Y-%m-%d").to_string());
                }
            }
        } else if s.len() == 13 {
            if let Ok(ms) = s.parse::<i64>() {
                if let Some(dt) = Local.timestamp_millis_opt(ms).single() {
                    return Some(dt.format("%Y-%m-%d").to_string());
                }
            }
        }
    }
    None
}

fn extract_date_from_minute_desc(desc: &str) -> Option<String> {
    for marker in ["开始时间:", "开始时间：", "start_time:", "Start Time:"] {
        if let Some(idx) = desc.find(marker) {
            let tail = desc[idx + marker.len()..].trim_start();
            if let Some(date) = parse_minute_date_candidate(tail) {
                return Some(date);
            }
        }
    }
    None
}

fn parse_minute_recorded_date(raw: &str, fallback_now: DateTime<Local>) -> String {
    parse_minute_date_candidate(raw).unwrap_or_else(|| fallback_now.format("%Y-%m-%d").to_string())
}

fn read_contained_artifact(base_dir: &Path, raw_path: &str) -> Result<String, CoreError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidInput(
            "empty transcript artifact path".into(),
        ));
    }
    let base_canon = fs::canonicalize(base_dir)?;
    let candidate = {
        let p = Path::new(trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    };
    let file_canon = fs::canonicalize(&candidate)?;
    if !file_canon.starts_with(&base_canon) {
        return Err(CoreError::InvalidInput(format!(
            "transcript artifact path escapes output-dir: {}",
            redact(trimmed).text
        )));
    }
    let meta = fs::metadata(&file_canon)?;
    if !meta.is_file() {
        return Err(CoreError::InvalidInput(
            "transcript artifact path is not a regular file".into(),
        ));
    }
    if meta.len() > MAX_TRANSCRIPT_ARTIFACT_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "transcript artifact exceeds max size ({} bytes)",
            meta.len()
        )));
    }
    Ok(fs::read_to_string(&file_canon)?)
}

fn extract_detail_minute_entry<'a>(
    detail_json: &'a serde_json::Value,
    minute_token: &str,
) -> Option<&'a serde_json::Value> {
    if let Some(arr) = detail_json
        .pointer("/data/minutes")
        .and_then(|v| v.as_array())
    {
        if let Some(matched) = arr.iter().find(|entry| {
            entry
                .get("minute_token")
                .or_else(|| entry.get("token"))
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.trim() == minute_token)
        }) {
            return Some(matched);
        }
        return arr.first();
    }
    None
}

fn extract_minute_transcript(
    detail_json: &serde_json::Value,
    minute_token: &str,
    output_dir: &Path,
) -> Result<String, CoreError> {
    let entry = extract_detail_minute_entry(detail_json, minute_token);

    let transcript_file = entry
        .and_then(|e| e.pointer("/artifacts/transcript_file"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            detail_json
                .pointer("/data/minutes/0/artifacts/transcript_file")
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            detail_json
                .pointer("/data/artifacts/transcript_file")
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            detail_json
                .pointer("/data/transcript_file")
                .and_then(|v| v.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(raw_file) = transcript_file {
        let from_disk = read_contained_artifact(output_dir, raw_file)?;
        if !from_disk.trim().is_empty() {
            return Ok(from_disk.trim().to_owned());
        }
    }

    fn non_empty_str(v: Option<&serde_json::Value>) -> Option<&str> {
        v.and_then(|val| val.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    let inline = non_empty_str(entry.and_then(|e| e.get("transcript")))
        .or_else(|| non_empty_str(entry.and_then(|e| e.pointer("/artifacts/summary"))))
        .or_else(|| non_empty_str(entry.and_then(|e| e.get("summary"))))
        .or_else(|| non_empty_str(detail_json.pointer("/data/minutes/0/transcript")))
        .or_else(|| non_empty_str(detail_json.pointer("/data/minutes/0/artifacts/summary")))
        .or_else(|| non_empty_str(detail_json.pointer("/data/minutes/0/summary")))
        .or_else(|| non_empty_str(detail_json.pointer("/data/transcript")))
        .or_else(|| non_empty_str(detail_json.pointer("/data/artifacts/summary")))
        .or_else(|| non_empty_str(detail_json.pointer("/data/summary")))
        .unwrap_or("")
        .to_owned();

    Ok(inline)
}

async fn update_channel_a_cursor(
    ctx: &TaskContext,
    channel_errors: &[String],
    fetched_new_count: usize,
) -> Result<(), CoreError> {
    let now_str = ctx.now.to_rfc3339();
    let mut store = ctx.store.lock().await;
    let prev = store.get_cursor(CHANNEL_A_CURSOR_KEY)?;

    if !channel_errors.is_empty() {
        let err_msg = redact(&channel_errors.join("; ")).text;
        let prev_fails = prev.as_ref().map_or(0, |c| c.consecutive_fails);
        let status = if fetched_new_count > 0 {
            "partial"
        } else {
            "fail"
        };
        let cursor = CursorRow {
            source_key: CHANNEL_A_CURSOR_KEY.into(),
            latest_event_at: prev
                .as_ref()
                .map(|c| c.latest_event_at.clone())
                .unwrap_or_default(),
            source_updated_at: prev
                .as_ref()
                .map(|c| c.source_updated_at.clone())
                .unwrap_or_default(),
            last_ok_fetched_at: prev
                .as_ref()
                .map(|c| c.last_ok_fetched_at.clone())
                .unwrap_or_default(),
            last_ok_cursor: prev
                .as_ref()
                .map(|c| c.last_ok_cursor.clone())
                .unwrap_or_default(),
            processed_cursor: prev
                .as_ref()
                .map(|c| c.processed_cursor.clone())
                .unwrap_or_default(),
            writeback_status: status.into(),
            last_err: err_msg,
            consecutive_fails: prev_fails.saturating_add(1),
            meta_json: "{}".into(),
        };
        store.insert_events_with_cursor(&[], Some(&cursor))?;
        return Ok(());
    }

    let needs_recovery_write = prev.as_ref().is_some_and(|c| {
        c.consecutive_fails > 0 || !c.last_err.is_empty() || c.writeback_status != "ok"
    });
    if fetched_new_count > 0 || needs_recovery_write {
        let cursor = CursorRow {
            source_key: CHANNEL_A_CURSOR_KEY.into(),
            latest_event_at: now_str.clone(),
            source_updated_at: now_str.clone(),
            last_ok_fetched_at: now_str.clone(),
            last_ok_cursor: now_str,
            processed_cursor: String::new(),
            writeback_status: "ok".into(),
            last_err: String::new(),
            consecutive_fails: 0,
            meta_json: "{}".into(),
        };
        store.insert_events_with_cursor(&[], Some(&cursor))?;
    }
    Ok(())
}

async fn collect_channel_a_minutes(
    ctx: &TaskContext,
    partial_errors: &mut Vec<String>,
) -> Result<Vec<VoiceInputItem>, CoreError> {
    if effective_dry_run(ctx) {
        return Ok(Vec::new());
    }
    let lark_bin = ctx.config.channels.integrations.lark_cli_bin.as_str();
    let mut channel_errors: Vec<String> = Vec::new();

    let search_out = match run_command(ProcRequest {
        program: lark_bin,
        args: &[
            "minutes",
            "+search",
            "--as",
            "user",
            "--owner-ids",
            "me",
            "--page-size",
            "20",
            "--json",
        ],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(30),
        max_output_bytes: 2 * 1024 * 1024,
    })
    .await
    {
        Ok(out) => out,
        Err(err) => {
            channel_errors.push(format!(
                "minutes +search failed to execute: {}",
                redact(&err.to_string()).text
            ));
            update_channel_a_cursor(ctx, &channel_errors, 0).await?;
            partial_errors.extend(channel_errors);
            return Ok(Vec::new());
        }
    };

    if search_out.timed_out || search_out.exit_code != 0 {
        let stderr_red = redact(&String::from_utf8_lossy(&search_out.stderr)).text;
        channel_errors.push(format!(
            "minutes +search failed (exit={}, timed_out={}): {}",
            search_out.exit_code,
            search_out.timed_out,
            stderr_red.trim()
        ));
        update_channel_a_cursor(ctx, &channel_errors, 0).await?;
        partial_errors.extend(channel_errors);
        return Ok(Vec::new());
    }

    let search_json = match serde_json::from_slice::<serde_json::Value>(&search_out.stdout) {
        Ok(v) => v,
        Err(err) => {
            channel_errors.push(format!("minutes +search invalid JSON: {err}"));
            update_channel_a_cursor(ctx, &channel_errors, 0).await?;
            partial_errors.extend(channel_errors);
            return Ok(Vec::new());
        }
    };

    if search_json.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let api_err = search_json
            .pointer("/error/message")
            .or_else(|| search_json.get("error"))
            .or_else(|| search_json.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("ok != true");
        channel_errors.push(format!(
            "minutes +search returned non-ok response: {}",
            redact(api_err).text
        ));
        update_channel_a_cursor(ctx, &channel_errors, 0).await?;
        partial_errors.extend(channel_errors);
        return Ok(Vec::new());
    }

    let raw_items_val = search_json
        .pointer("/data/items")
        .or_else(|| search_json.pointer("/data/minutes"));
    let items: Vec<MinutesSearchItem> = match raw_items_val {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(arr)) => {
            let mut parsed = Vec::with_capacity(arr.len());
            for (idx, elem) in arr.iter().enumerate() {
                match serde_json::from_value::<MinutesSearchItem>(elem.clone()) {
                    Ok(it) => parsed.push(it),
                    Err(err) => {
                        channel_errors
                            .push(format!("minutes +search item #{idx} parse error: {err}"));
                    }
                }
            }
            parsed
        }
        Some(_) => {
            channel_errors.push("minutes +search /data/items is not an array".into());
            update_channel_a_cursor(ctx, &channel_errors, 0).await?;
            partial_errors.extend(channel_errors);
            return Ok(Vec::new());
        }
    };

    let from_now_cutoff_date: Option<String> = {
        let store = ctx.store.lock().await;
        store
            .get_cursor("pipeline_voice")?
            .filter(|c| c.writeback_status == "from_now")
            .and_then(|c| parse_minute_date_candidate(&c.last_ok_fetched_at))
    };

    let mut out = Vec::new();
    for item in items {
        let token = item.minute_token.trim().to_owned();
        if token.is_empty() {
            continue;
        }
        if token.starts_with('-') {
            channel_errors.push(format!(
                "minutes +search rejected unsafe minute token: {}",
                redact(&token).text
            ));
            continue;
        }
        let source_key = format!("voice_minute:{token}");
        let already_done = {
            let store = ctx.store.lock().await;
            store.get_cursor(&source_key)?.is_some()
        };
        if already_done {
            continue;
        }

        let desc_raw = item
            .meta_data
            .as_ref()
            .map(|m| m.description.as_str())
            .unwrap_or("");
        let parsed_minute_date = parse_minute_date_candidate(&item.create_time)
            .or_else(|| extract_date_from_minute_desc(desc_raw));
        if let (Some(cutoff), Some(mdate)) = (&from_now_cutoff_date, &parsed_minute_date) {
            if mdate.as_str() < cutoff.as_str() {
                continue;
            }
        }

        let detail_dir = match VoiceTempDirGuard::new_in_temp("voice_min_detail") {
            Ok(g) => g,
            Err(err) => {
                channel_errors.push(format!(
                    "minutes +detail temp dir failed for {token}: {err}"
                ));
                continue;
            }
        };
        // Run `lark-cli minutes +detail` with cwd = detail_dir and `--output-dir .`
        // because real `lark-cli` rejects macOS `$TMPDIR` (`/var/folders/...`) paths.
        let detail_res = match run_command(ProcRequest {
            program: lark_bin,
            args: &[
                "minutes",
                "+detail",
                "--as",
                "user",
                "--minute-tokens",
                &token,
                "--transcript",
                "--summary",
                "--todo",
                "--output-dir",
                ".",
                "--overwrite",
                "--json",
            ],
            cwd: Some(detail_dir.path()),
            extra_env: &[],
            timeout: Duration::from_secs(30),
            max_output_bytes: 4 * 1024 * 1024,
        })
        .await
        {
            Ok(res) => res,
            Err(err) => {
                channel_errors.push(format!(
                    "minutes +detail failed to execute for {token}: {}",
                    redact(&err.to_string()).text
                ));
                continue;
            }
        };

        if detail_res.timed_out || detail_res.exit_code != 0 {
            let stderr_red = redact(&String::from_utf8_lossy(&detail_res.stderr)).text;
            channel_errors.push(format!(
                "minutes +detail failed for {token} (exit={}, timed_out={}): {}",
                detail_res.exit_code,
                detail_res.timed_out,
                stderr_red.trim()
            ));
            continue;
        }

        let detail_json = match serde_json::from_slice::<serde_json::Value>(&detail_res.stdout) {
            Ok(v) => v,
            Err(err) => {
                channel_errors.push(format!("minutes +detail invalid JSON for {token}: {err}"));
                continue;
            }
        };
        if detail_json.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            channel_errors.push(format!(
                "minutes +detail returned non-ok response for {token}"
            ));
            continue;
        }

        let transcript = match extract_minute_transcript(&detail_json, &token, detail_dir.path()) {
            Ok(t) => t,
            Err(err) => {
                channel_errors.push(format!(
                    "minutes +detail transcript read failed for {token}: {err}"
                ));
                continue;
            }
        };
        drop(detail_dir);

        if transcript.is_empty() {
            continue;
        }

        let detail_duration = extract_detail_minute_entry(&detail_json, &token)
            .and_then(|e| e.get("duration_sec"))
            .or_else(|| detail_json.pointer("/data/duration_sec"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .unwrap_or(0);
        let duration_sec = if item.duration_sec > 0 {
            item.duration_sec
        } else {
            detail_duration
        };

        let title_raw = if !item.title.trim().is_empty() {
            item.title.trim().to_owned()
        } else if let Some(desc) = item
            .meta_data
            .as_ref()
            .map(|m| m.description.trim())
            .filter(|d| !d.is_empty())
        {
            desc.to_owned()
        } else {
            "飞书妙记".to_owned()
        };
        let title = strip_simple_html_tags(&title_raw);

        let recorded_date = parsed_minute_date
            .unwrap_or_else(|| parse_minute_recorded_date(&item.create_time, ctx.now));
        out.push(VoiceInputItem {
            source_key,
            item_id: token.clone(),
            channel: "feishu_minutes".into(),
            is_offline: false,
            duration_sec,
            raw_transcript: transcript,
            recorded_date,
            source_ref: format!("minutes:{} ({})", token, title),
            audio_path: None,
            sha256: None,
        });
    }

    update_channel_a_cursor(ctx, &channel_errors, out.len()).await?;
    partial_errors.extend(channel_errors);
    Ok(out)
}

fn scan_voice_inbox(inbox_dir: &Path) -> Result<Vec<PathBuf>, CoreError> {
    if !inbox_dir.exists() {
        return Ok(Vec::new());
    }
    let archive_dir = inbox_dir.join("archive");
    let mut files = Vec::new();
    let mut stack = vec![inbox_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.starts_with(&archive_dir) {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || name.contains(".tmp") {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
                    files.push(path);
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

pub async fn run(ctx: &TaskContext) -> Result<TaskOutcome, CoreError> {
    let effective_dry = effective_dry_run(ctx);
    let vcfg = &ctx.config.channels.voice;
    let inbox_dir = ctx.assistant_home.join("voice_inbox");
    let archive_dir = inbox_dir.join("archive");
    let voice_text_dir = ctx.assistant_home.join("voice_text");
    if !effective_dry {
        fs::create_dir_all(&archive_dir)?;
        fs::create_dir_all(&voice_text_dir)?;
    }

    let mut fetched_count = 0usize;
    let mut inserted_count = 0usize;
    let mut skipped_count = 0usize;
    let mut redacted_count = 0usize;
    let mut llm_calls = 0usize;
    let mut est_tokens = 0usize;
    let mut seen_hashes = HashSet::new();
    let mut partial_errors: Vec<String> = Vec::new();

    let mut dry_long = 0usize;
    let mut dry_fragment = 0usize;
    let mut dry_quarantined = 0usize;
    let mut dry_excluded = 0usize;

    // Channel A: lark-cli minutes +search / +detail (skipped when disabled or in --dry-run)
    let minutes_items = if vcfg.priority_feishu_minutes {
        collect_channel_a_minutes(ctx, &mut partial_errors).await?
    } else {
        Vec::new()
    };
    for item in minutes_items {
        fetched_count += 1;
        match process_voice_input(ctx, &item).await {
            Ok(res) => {
                if effective_dry {
                    match res.disposition {
                        VoiceProcessDisposition::Quarantined => dry_quarantined += 1,
                        VoiceProcessDisposition::FragmentQueued => dry_fragment += 1,
                        VoiceProcessDisposition::LongStructured
                        | VoiceProcessDisposition::LongDegraded => dry_long += 1,
                        VoiceProcessDisposition::ExcludedTopicSkipped => dry_excluded += 1,
                    }
                } else {
                    inserted_count += 1;
                }
                redacted_count += res.redacted_count;
                llm_calls += res.llm_calls;
                est_tokens += res.est_tokens;
                if let Some(lerr) = res.llm_error {
                    partial_errors.push(format!("minute {} llm: {}", item.item_id, lerr));
                }
            }
            Err(err) => {
                partial_errors.push(format!(
                    "minute {}: {}",
                    item.item_id,
                    redact(&err.to_string()).text
                ));
            }
        }
    }

    // Channel B: voice_inbox/ offline audio files (excluding archive/), with per-file error isolation
    let audio_files = scan_voice_inbox(&inbox_dir)?;
    let model_path = resolve_path_template(&vcfg.whisper_model_path, &ctx.assistant_home);
    let ffmpeg_bin = ctx.config.channels.integrations.ffmpeg_bin.as_str();
    let whisper_bin = ctx.config.channels.integrations.whisper_cli_bin.as_str();
    let entities = persona_learner::load_entities_json(&ctx.assistant_home);
    let hotword_dict = phoneme_corrector::build_hotword_dict(entities.as_ref(), vcfg);

    for audio_path in audio_files {
        fetched_count += 1;
        let file_label = audio_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio")
            .to_owned();

        let sha256 = match sha256_file(&audio_path) {
            Ok(h) => h,
            Err(err) => {
                partial_errors.push(format!(
                    "audio {file_label} sha256 failed: {}",
                    redact(&err.to_string()).text
                ));
                continue;
            }
        };
        if !seen_hashes.insert(sha256.clone()) {
            skipped_count += 1;
            continue;
        }
        let source_key = format!("voice_sha256:{sha256}");
        let already_processed = {
            let store = ctx.store.lock().await;
            match store.get_cursor(&source_key) {
                Ok(c) => c.is_some(),
                Err(err) => {
                    partial_errors.push(format!(
                        "audio {file_label} cursor lookup failed: {}",
                        redact(&err.to_string()).text
                    ));
                    continue;
                }
            }
        };
        if already_processed {
            skipped_count += 1;
            continue;
        }

        // In dry-run, use a temp dir under std::env::temp_dir() cleaned up via RAII Drop so assistant_home is untouched.
        let work_guard = if effective_dry {
            match VoiceTempDirGuard::new_in_temp("voice_dry_work") {
                Ok(g) => g,
                Err(err) => {
                    partial_errors.push(format!(
                        "audio {file_label} work dir failed: {}",
                        redact(&err.to_string()).text
                    ));
                    continue;
                }
            }
        } else {
            let seq = VOICE_TMP_SEQ.fetch_add(1, Ordering::SeqCst);
            VoiceTempDirGuard::wrap_path(ctx.assistant_home.join("run").join(format!(
                "voice_work_{}_{}",
                &sha256[..12],
                seq
            )))
        };

        let transcribed = match transcribe_audio_phase_ab(
            ctx,
            ffmpeg_bin,
            whisper_bin,
            &model_path,
            &audio_path,
            work_guard.path(),
            &hotword_dict,
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                partial_errors.push(format!(
                    "audio {file_label} transcribe failed: {}",
                    redact(&err.to_string()).text
                ));
                continue;
            }
        };
        drop(work_guard);

        let recorded_date = fs::metadata(&audio_path)
            .and_then(|m| m.modified())
            .ok()
            .map(|st| DateTime::<Local>::from(st).format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| ctx.now.format("%Y-%m-%d").to_string());

        let stem = audio_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("voice");
        let max_stem_len = MAX_VOICE_JOB_ID_LEN.saturating_sub(9);
        let bounded_stem: String = sanitize_file_id(stem).chars().take(max_stem_len).collect();
        let item_id = format!("{bounded_stem}_{}", &sha256[..8]);

        let rec_meta = VoiceRecordMeta {
            audio_sha256: sha256.clone(),
            filename: file_label.clone(),
            duration_sec_f64: transcribed.duration_sec_f64,
            channels: transcribed.channels,
            engine: transcribed.engine,
            language: if vcfg.language.trim().is_empty() {
                "auto".into()
            } else {
                vcfg.language.trim().to_owned()
            },
            segments: transcribed.segments,
            corrected_terms_json: transcribed.corrected_terms_json,
            hint_terms: transcribed.hint_terms,
            pre_correction_transcript: transcribed.pre_correction_transcript,
        };

        let item = VoiceInputItem {
            source_key,
            item_id,
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: transcribed.duration_sec,
            raw_transcript: transcribed.raw_transcript,
            recorded_date,
            source_ref: format!("audio:{file_label}"),
            audio_path: Some(audio_path),
            sha256: Some(sha256),
        };
        match process_voice_input_with_meta(ctx, &item, Some(&rec_meta)).await {
            Ok(res) => {
                if effective_dry {
                    match res.disposition {
                        VoiceProcessDisposition::Quarantined => dry_quarantined += 1,
                        VoiceProcessDisposition::FragmentQueued => dry_fragment += 1,
                        VoiceProcessDisposition::LongStructured
                        | VoiceProcessDisposition::LongDegraded => dry_long += 1,
                        VoiceProcessDisposition::ExcludedTopicSkipped => dry_excluded += 1,
                    }
                } else {
                    inserted_count += 1;
                }
                redacted_count += res.redacted_count;
                llm_calls += res.llm_calls;
                est_tokens += res.est_tokens;
                if let Some(lerr) = res.llm_error {
                    partial_errors.push(format!("audio {} llm: {}", item.item_id, lerr));
                }
            }
            Err(err) => {
                partial_errors.push(format!(
                    "audio {file_label} processing failed: {}",
                    redact(&err.to_string()).text
                ));
            }
        }
    }

    let summary = if effective_dry {
        let would_process = dry_long + dry_fragment + dry_quarantined + dry_excluded;
        format!(
            "[dry-run] voice scanned={} would_process={} (long={} fragment={} quarantined={} excluded={}) skipped={} errors={}",
            fetched_count,
            would_process,
            dry_long,
            dry_fragment,
            dry_quarantined,
            dry_excluded,
            skipped_count,
            partial_errors.len()
        )
    } else {
        format!(
            "voice scanned={} processed={} skipped={} errors={}",
            fetched_count,
            inserted_count,
            skipped_count,
            partial_errors.len()
        )
    };
    let mut outcome = if !partial_errors.is_empty() {
        let mut o = TaskOutcome::ok(TaskId::PipelineVoice, summary);
        o.status = "partial".into();
        o.error_summary = redact(&partial_errors.join("; ")).text;
        o
    } else if effective_dry {
        TaskOutcome::dry_run(TaskId::PipelineVoice, summary)
    } else {
        TaskOutcome::ok(TaskId::PipelineVoice, summary)
    };
    outcome.fetched_count = fetched_count;
    outcome.inserted_count = inserted_count;
    outcome.skipped_count = skipped_count;
    outcome.redacted_count = redacted_count;
    outcome.llm_calls = llm_calls;
    outcome.est_tokens = est_tokens;
    Ok(outcome)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn diarization_parse_and_merge_respects_gap_and_cap() {
        let raw = "\
0.706 -- 5.110 speaker_01
5.600 -- 10.000 speaker_01
11.500 -- 15.000 speaker_01
15.200 -- 20.000 speaker_02
20.500 -- 55.000 speaker_02
invalid line
";
        let parsed = parse_diarization_output(raw);
        assert_eq!(parsed.len(), 5);

        let merged = merge_speaker_turns(&parsed, 0.8, 30.0);
        assert_eq!(merged.len(), 5);
        assert!((merged[0].start_sec - 0.706).abs() < 1e-3);
        assert!((merged[0].end_sec - 10.0).abs() < 1e-3);
        assert_eq!(merged[0].speaker_label, "speaker_01");
        assert!((merged[1].start_sec - 11.5).abs() < 1e-3);
        assert_eq!(merged[2].speaker_label, "speaker_02");
        assert!((merged[3].end_sec - merged[3].start_sec - 30.0).abs() < 1e-3);
        assert!((merged[4].end_sec - 55.0).abs() < 1e-3);
    }

    #[test]
    fn sense_voice_output_parses_json_lines_and_strips_tags() {
        let stderr = r#"loading model...
{"lang":"<|zh|>","emotion":"<|NEUTRAL|>","event":"<|Speech|>","text":"<|zh|><|NEUTRAL|>测试样机评审"}
{"lang":"<|en|>","text":"<|en|> OK next step "}
"#;
        let out = parse_sense_voice_outputs("", stderr, 2);
        assert_eq!(out, vec!["测试样机评审", "OK next step"]);
    }

    #[test]
    fn corrected_terms_json_matches_swift_contract() {
        let terms = vec![
            phoneme_corrector::HotwordTerm {
                from: "测式词".into(),
                to: "测试词".into(),
                score: 0.96,
                kind: "replaced".into(),
            },
            phoneme_corrector::HotwordTerm {
                from: "测时".into(),
                to: "测试词".into(),
                score: 0.72,
                kind: "hint".into(),
            },
        ];
        let json = to_voice_corrected_terms_json(&terms);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["mode"], "replace");
        assert_eq!(arr[0]["raw"], "测式词");
        assert_eq!(arr[0]["corrected"], "测试词");
        assert_eq!(arr[1]["mode"], "hint");
    }

    #[test]
    fn corrected_terms_and_segments_redact_pii_and_strip_excluded_topics() {
        let terms = vec![phoneme_corrector::HotwordTerm {
            from: "联系 13800138000".into(),
            to: "联系 13800138000 确认".into(),
            score: 1.0,
            kind: "replaced".into(),
        }];
        let json = to_voice_corrected_terms_json(&terms);
        assert!(!json.contains("13800138000"), "PII leaked in terms: {json}");
        assert!(json.contains("[PHONE_"));

        let segs = vec![
            SerializedVoiceSegment {
                start_sec: 0.0,
                end_sec: 2.0,
                speaker_label: "speaker_01".into(),
                speaker_name: "Alice 13800138000".into(),
                display_name: "Alice 13800138000".into(),
                text: "闲聊咖啡话题".into(),
                channel: "mono".into(),
                voiceprint_id: None,
                speaker_embedding: Some(vec![0.6, 0.8]),
            },
            SerializedVoiceSegment {
                start_sec: 2.0,
                end_sec: 5.0,
                speaker_label: "speaker_01".into(),
                speaker_name: "Alice 13800138000".into(),
                display_name: "Alice 13800138000".into(),
                text: "请联系 13800138000 确认交期，顺便闲聊咖啡".into(),
                channel: "mono".into(),
                voiceprint_id: None,
                speaker_embedding: None,
            },
        ];
        let safe = sanitize_segments_for_storage(&segs, &["闲聊咖啡".into()]);
        assert_eq!(safe.len(), 1);
        assert!(!safe[0].text.contains("13800138000"));
        assert!(!safe[0].text.contains("闲聊咖啡"));
        assert!(!safe[0].display_name.contains("13800138000"));
        assert_eq!(safe[0].speaker_name, safe[0].display_name);
        // Embedding must survive onto the first remaining segment of the unmatched cluster.
        assert_eq!(safe[0].speaker_embedding, Some(vec![0.6, 0.8]));
    }

    #[tokio::test]
    async fn sensitive_keyword_in_pre_correction_text_quarantines_before_llm() {
        let dir = std::env::temp_dir().join(format!(
            "wb-voice-sens-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("assistant.db")).unwrap();
        let mut cfg = workbench_core::config::Config {
            schema_version: 1,
            global: workbench_core::config::GlobalConfig {
                paused: false,
                notify_window: "00:00-23:59".into(),
                allow_hard_p0_night: true,
                flood_threshold_msgs: 50,
                flood_threshold_hours: 6,
                max_concurrent_tasks: 2,
                redact_outbound: true,
                dry_run: false,
                ipc_socket_path: None,
                workspace_dir: String::new(),
            },
            llm: workbench_core::config::LlmConfig::default(),
            tasks: Default::default(),
            channels: workbench_core::config::ChannelsConfig::default(),
            groups: workbench_core::config::GroupsConfig::default(),
            persona: Default::default(),
        };
        cfg.channels.feishu.user_open_id = "ou_demo_user".into();
        cfg.channels.integrations.lark_cli_bin = "/nonexistent/lark-cli".into();
        cfg.channels.voice.sensitive_keywords = vec!["机密口令".into()];
        let ctx = TaskContext {
            assistant_home: dir.clone(),
            config: std::sync::Arc::new(cfg),
            store: std::sync::Arc::new(tokio::sync::Mutex::new(store)),
            llm: None,
            notifier: std::sync::Arc::new(workbench_core::notify::NotifyDispatcher::new()),
            dry_run: false,
            now: Local::now(),
            force_digest: false,
        };
        let input = VoiceInputItem {
            source_key: "voice_sha256:deadbeef".into(),
            item_id: "sens_test".into(),
            channel: "voice_inbox".into(),
            is_offline: true,
            duration_sec: 120,
            // Simulated post-correction text no longer contains the sensitive keyword.
            raw_transcript: "普通业务会议内容，讨论排期与物料计划。".repeat(10),
            recorded_date: "2026-12-22".into(),
            source_ref: "audio:sens_test.wav".into(),
            audio_path: None,
            sha256: Some("deadbeef".into()),
        };
        let meta = VoiceRecordMeta {
            audio_sha256: "deadbeef".into(),
            filename: "sens_test.wav".into(),
            duration_sec_f64: 120.0,
            channels: 1,
            engine: "sense_voice".into(),
            language: "zh".into(),
            segments: vec![SerializedVoiceSegment {
                start_sec: 0.0,
                end_sec: 5.0,
                speaker_label: "speaker_00".into(),
                speaker_name: "说话人 1".into(),
                display_name: "说话人 1".into(),
                text: "机密口令不应该入库".into(),
                channel: "mono".into(),
                voiceprint_id: None,
                speaker_embedding: None,
            }],
            corrected_terms_json: "[]".into(),
            hint_terms: Vec::new(),
            pre_correction_transcript: Some("这里提到了机密口令需要隔离".into()),
        };
        let res = process_voice_input_with_meta(&ctx, &input, Some(&meta))
            .await
            .unwrap();
        assert_eq!(res.disposition, VoiceProcessDisposition::Quarantined);
        assert_eq!(res.llm_calls, 0);

        let store = ctx.store.lock().await;
        let rec = store.get_voice_record(1).unwrap().unwrap();
        assert_eq!(rec.status, "sensitive_local");
        assert!(rec.transcript_text.is_empty());
        assert_eq!(rec.segments_json, "[]");
        assert_eq!(rec.corrected_terms_json, "[]");
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_minute_recorded_date_handles_cjk_without_panicking() {
        let now = Local::now();
        let fallback = now.format("%Y-%m-%d").to_string();
        assert_eq!(parse_minute_recorded_date("会议纪要2026", now), fallback);
        assert_eq!(
            parse_minute_recorded_date("2026-12-22 10:00", now),
            "2026-12-22"
        );
        assert_eq!(
            parse_minute_recorded_date("2026.07.09 16:04:34", now),
            "2026-07-09"
        );
        assert_eq!(
            extract_date_from_minute_desc(
                "<b>关键词:</b> 喷漆 所有者: 示例 开始时间: 2026.06.15 09:41:31 时长: 2 小时"
            ),
            Some("2026-06-15".to_owned())
        );
        assert_eq!(
            strip_simple_html_tags("<b>关键词:</b>  喷漆,   质量 a < b"),
            "关键词: 喷漆, 质量 a < b"
        );
    }
}
