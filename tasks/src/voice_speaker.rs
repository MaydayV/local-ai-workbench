use std::ffi::{c_char, c_void, CStr, CString};
use std::fs::{self, OpenOptions};
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use workbench_core::redact::redact;
use workbench_core::store::VoiceprintRow;
use workbench_core::CoreError;

#[cfg(target_os = "macos")]
const RTLD_LAZY_LOCAL: i32 = 0x1 | 0x4;
#[cfg(not(target_os = "macos"))]
const RTLD_LAZY_LOCAL: i32 = 0x1;

#[cfg(target_os = "macos")]
const OPEN_NOFOLLOW_NONBLOCK: i32 = 0x0100 | 0x0004;
#[cfg(not(target_os = "macos"))]
const OPEN_NOFOLLOW_NONBLOCK: i32 = 0x0002_0000 | 0x0800;

const MAX_WAV_BYTES: usize = 64 * 1024 * 1024;

#[cfg(unix)]
extern "C" {
    fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;
    fn dlerror() -> *const c_char;
    fn geteuid() -> u32;
}

#[cfg(unix)]
unsafe fn last_dlerror() -> String {
    let err_ptr = dlerror();
    if err_ptr.is_null() {
        return "unknown dynamic loader error".into();
    }
    let msg = CStr::from_ptr(err_ptr).to_string_lossy();
    redact(&msg).text
}

#[repr(C)]
struct SherpaOnnxSpeakerEmbeddingExtractorConfig {
    model: *const c_char,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
}

type FnCreateExtractor =
    unsafe extern "C" fn(*const SherpaOnnxSpeakerEmbeddingExtractorConfig) -> *const c_void;
type FnDestroyExtractor = unsafe extern "C" fn(*const c_void);
type FnExtractorDim = unsafe extern "C" fn(*const c_void) -> i32;
type FnCreateStream = unsafe extern "C" fn(*const c_void) -> *const c_void;
type FnDestroyStream = unsafe extern "C" fn(*const c_void);
type FnAcceptWaveform = unsafe extern "C" fn(*const c_void, i32, *const f32, i32);
type FnInputFinished = unsafe extern "C" fn(*const c_void);
type FnIsReady = unsafe extern "C" fn(*const c_void, *const c_void) -> i32;
type FnComputeEmbedding = unsafe extern "C" fn(*const c_void, *const c_void) -> *const f32;
type FnDestroyEmbedding = unsafe extern "C" fn(*const f32);

struct DlGuard(*mut c_void);
impl Drop for DlGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[cfg(unix)]
            unsafe {
                let _ = dlclose(self.0);
            }
        }
    }
}

struct ExtractorGuard {
    ptr: *const c_void,
    destroy: FnDestroyExtractor,
}
impl Drop for ExtractorGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.destroy)(self.ptr);
            }
        }
    }
}

struct StreamGuard {
    ptr: *const c_void,
    destroy: FnDestroyStream,
}
impl Drop for StreamGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.destroy)(self.ptr);
            }
        }
    }
}

struct EmbeddingGuard {
    ptr: *const f32,
    destroy: FnDestroyEmbedding,
}
impl Drop for EmbeddingGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.destroy)(self.ptr);
            }
        }
    }
}

/// Safe bounds-checked reader for 16-bit PCM mono 16kHz WAV files.
/// Handles extra RIFF chunks (LIST, JUNK, INFO, etc.) before `data`.
pub fn read_wav_mono_16k_f32(path: &Path) -> Result<Vec<f32>, CoreError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(OPEN_NOFOLLOW_NONBLOCK);
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(CoreError::InvalidInput(
            "WAV path is not a regular file".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take((MAX_WAV_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_WAV_BYTES {
        return Err(CoreError::InvalidInput(
            "WAV file exceeds 64 MiB limit".into(),
        ));
    }
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(CoreError::InvalidInput("not a RIFF/WAVE file".into()));
    }

    let mut pos = 12usize;
    let mut fmt_ok = false;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start
            .checked_add(chunk_size)
            .ok_or_else(|| CoreError::InvalidInput("WAV chunk size overflow".into()))?;
        if payload_end > bytes.len() {
            return Err(CoreError::InvalidInput("truncated WAV chunk".into()));
        }
        let payload = &bytes[payload_start..payload_end];
        if chunk_id == b"fmt " {
            if payload.len() < 16 {
                return Err(CoreError::InvalidInput("truncated WAV fmt chunk".into()));
            }
            let audio_format = u16::from_le_bytes([payload[0], payload[1]]);
            let channels = u16::from_le_bytes([payload[2], payload[3]]);
            let sample_rate = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bits_per_sample = u16::from_le_bytes([payload[14], payload[15]]);
            if audio_format != 1 || channels != 1 || sample_rate != 16_000 || bits_per_sample != 16
            {
                return Err(CoreError::InvalidInput(format!(
                    "expected 16-bit PCM mono 16kHz WAV, got format={audio_format} ch={channels} sr={sample_rate} bps={bits_per_sample}"
                )));
            }
            fmt_ok = true;
        } else if chunk_id == b"data" {
            data_slice = Some(payload);
            if fmt_ok {
                break;
            }
        }
        let pad = chunk_size & 1;
        pos = payload_end
            .checked_add(pad)
            .ok_or_else(|| CoreError::InvalidInput("WAV offset overflow".into()))?;
    }

    if !fmt_ok {
        return Err(CoreError::InvalidInput("WAV missing fmt chunk".into()));
    }
    let Some(data) = data_slice else {
        return Err(CoreError::InvalidInput("WAV missing data chunk".into()));
    };
    let sample_count = data.len() / 2;
    let mut samples = Vec::with_capacity(sample_count);
    let (pairs, rem) = data.as_chunks::<2>();
    if !rem.is_empty() {
        return Err(CoreError::InvalidInput(
            "odd trailing byte in 16-bit PCM WAV data chunk".into(),
        ));
    }
    for pair in pairs {
        let s = i16::from_le_bytes([pair[0], pair[1]]);
        samples.push(f32::from(s) / 32_768.0);
    }
    Ok(samples)
}

pub fn l2_normalize(v: &mut [f32]) {
    let norm_sq: f32 = v.iter().map(|x| x * x).sum();
    let norm = norm_sq.sqrt();
    if norm > f32::EPSILON && norm.is_finite() {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        if !x.is_finite() || !y.is_finite() {
            return 0.0;
        }
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= f32::EPSILON || !denom.is_finite() {
        return 0.0;
    }
    (dot / denom).clamp(-1.0, 1.0)
}

pub fn parse_known_voiceprints(known: &[VoiceprintRow]) -> Vec<(i64, String, Vec<f32>)> {
    let mut out = Vec::with_capacity(known.len());
    for vp in known {
        if let Ok(vec) = serde_json::from_str::<Vec<f32>>(&vp.embedding_json) {
            if !vec.is_empty() {
                out.push((vp.id, vp.display_name.clone(), vec));
            }
        }
    }
    out
}

pub fn match_voiceprint_parsed(
    embedding: &[f32],
    known: &[(i64, String, Vec<f32>)],
    threshold: f32,
) -> Option<(i64, String, f32)> {
    if embedding.is_empty() || known.is_empty() {
        return None;
    }
    let mut best: Option<(i64, String, f32)> = None;
    for (id, name, vec) in known {
        if vec.len() != embedding.len() {
            continue;
        }
        let score = cosine_similarity(embedding, vec);
        if score >= threshold {
            match &best {
                Some((_, _, best_score)) if *best_score >= score => {}
                _ => best = Some((*id, name.clone(), score)),
            }
        }
    }
    best
}

pub fn match_voiceprint(
    embedding: &[f32],
    known: &[VoiceprintRow],
    threshold: f32,
) -> Option<(i64, String, f32)> {
    let parsed = parse_known_voiceprints(known);
    match_voiceprint_parsed(embedding, &parsed, threshold)
}

fn resolve_sherpa_dylib_path(sherpa_bin_dir: &Path) -> Option<PathBuf> {
    let parent = match sherpa_bin_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    #[cfg(target_os = "macos")]
    let name = "libsherpa-onnx-c-api.dylib";
    #[cfg(not(target_os = "macos"))]
    let name = "libsherpa-onnx-c-api.so";
    let candidate = parent.join("lib").join(name);
    fs::symlink_metadata(&candidate).ok()?;
    Some(candidate)
}

#[cfg(unix)]
fn verify_dylib_provenance(
    dylib_path: &Path,
    sherpa_bin_dir: &Path,
    trusted_root: Option<&Path>,
) -> Result<PathBuf, CoreError> {
    let sym_meta = fs::symlink_metadata(dylib_path)?;
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return Err(CoreError::InvalidInput(
            "sherpa-onnx dylib must be a regular non-symlink file".into(),
        ));
    }
    let canon = fs::canonicalize(dylib_path)?;
    let system_prefixes = ["/opt/homebrew", "/usr/local"];
    let in_system_prefix = system_prefixes.iter().any(|p| canon.starts_with(p));
    let in_trusted_root = match trusted_root {
        Some(root) => fs::canonicalize(root)
            .ok()
            .is_some_and(|rc| canon.starts_with(&rc)),
        None => sherpa_bin_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|pc| canon.starts_with(&pc)),
    };
    if !in_trusted_root && !in_system_prefix {
        return Err(CoreError::InvalidInput(
            "sherpa-onnx dylib resides outside trusted root".into(),
        ));
    }
    let meta = fs::metadata(&canon)?;
    if !meta.file_type().is_file() {
        return Err(CoreError::InvalidInput(
            "canonical sherpa-onnx dylib is not a regular file".into(),
        ));
    }
    if (meta.mode() & 0o022) != 0 {
        return Err(CoreError::InvalidInput(
            "sherpa-onnx dylib must not be group- or world-writable".into(),
        ));
    }
    // SAFETY: `geteuid` takes no arguments and always succeeds.
    let euid = unsafe { geteuid() };
    let uid = meta.uid();
    if uid != euid && !(in_system_prefix && uid == 0) {
        return Err(CoreError::InvalidInput(
            "sherpa-onnx dylib owner is not current user or root system prefix".into(),
        ));
    }
    if let Some(parent_dir) = canon.parent() {
        let parent_meta = fs::metadata(parent_dir)?;
        if (parent_meta.mode() & 0o022) != 0 {
            return Err(CoreError::InvalidInput(
                "sherpa-onnx dylib parent directory must not be group- or world-writable".into(),
            ));
        }
        let parent_uid = parent_meta.uid();
        if parent_uid != euid && !(in_system_prefix && parent_uid == 0) {
            return Err(CoreError::InvalidInput(
                "sherpa-onnx dylib parent directory owner is not current user or root system prefix"
                    .into(),
            ));
        }
    }
    Ok(canon)
}

#[cfg(unix)]
unsafe fn load_symbol<T: Copy>(handle: *mut c_void, name: &str) -> Result<T, CoreError> {
    const _: () = assert!(std::mem::size_of::<*const c_void>() == std::mem::size_of::<usize>());
    let c_name = CString::new(name)
        .map_err(|_| CoreError::InvalidInput(format!("invalid symbol name: {name}")))?;
    let ptr = dlsym(handle, c_name.as_ptr());
    if ptr.is_null() {
        let err = last_dlerror();
        return Err(CoreError::Proc(format!(
            "missing sherpa-onnx symbol {name}: {err}"
        )));
    }
    Ok(std::mem::transmute_copy::<*mut c_void, T>(&ptr))
}

/// Dynamically loads `libsherpa-onnx-c-api.dylib` relative to `sherpa_bin_dir` and extracts an
/// L2-normalized speaker embedding from a 16-bit PCM mono 16kHz WAV file.
/// Verifies provenance (non-symlink, trusted root, owner, non-group/world-writable) before `dlopen`.
/// Returns `Ok(None)` gracefully when the dylib or model is absent.
pub fn extract_speaker_embedding_trusted(
    assistant_home: &Path,
    sherpa_bin_dir: &Path,
    model_path: &Path,
    wav_path: &Path,
    num_threads: i32,
) -> Result<Option<Vec<f32>>, CoreError> {
    extract_speaker_embedding_impl(
        Some(assistant_home),
        sherpa_bin_dir,
        model_path,
        wav_path,
        num_threads,
    )
}

pub fn extract_speaker_embedding(
    sherpa_bin_dir: &Path,
    model_path: &Path,
    wav_path: &Path,
    num_threads: i32,
) -> Result<Option<Vec<f32>>, CoreError> {
    extract_speaker_embedding_impl(None, sherpa_bin_dir, model_path, wav_path, num_threads)
}

fn extract_speaker_embedding_impl(
    trusted_root: Option<&Path>,
    sherpa_bin_dir: &Path,
    model_path: &Path,
    wav_path: &Path,
    num_threads: i32,
) -> Result<Option<Vec<f32>>, CoreError> {
    #[cfg(not(unix))]
    {
        let _ = (
            trusted_root,
            sherpa_bin_dir,
            model_path,
            wav_path,
            num_threads,
        );
        return Ok(None);
    }

    #[cfg(unix)]
    {
        let Some(dylib_candidate) = resolve_sherpa_dylib_path(sherpa_bin_dir) else {
            return Ok(None);
        };
        let dylib_path = verify_dylib_provenance(&dylib_candidate, sherpa_bin_dir, trusted_root)?;
        if !model_path.is_file() || !wav_path.is_file() {
            return Ok(None);
        }
        let samples = read_wav_mono_16k_f32(wav_path)?;
        if samples.len() < 1600 {
            return Ok(None);
        }

        let dylib_c = CString::new(dylib_path.to_string_lossy().as_bytes())
            .map_err(|_| CoreError::InvalidInput("invalid dylib path".into()))?;
        let model_c = CString::new(model_path.to_string_lossy().as_bytes())
            .map_err(|_| CoreError::InvalidInput("invalid model path".into()))?;
        let provider_c = CString::new("cpu")
            .map_err(|_| CoreError::InvalidInput("invalid provider string".into()))?;

        // SAFETY: `dylib_path` points to a local verified sherpa-onnx shared library; all loaded
        // symbols are null-checked and every handle is released via RAII drop guards.
        unsafe {
            let handle = dlopen(dylib_c.as_ptr(), RTLD_LAZY_LOCAL);
            if handle.is_null() {
                let err = last_dlerror();
                tracing::warn!(path = %dylib_path.display(), error = %err, "dlopen failed for sherpa-onnx c-api");
                return Ok(None);
            }
            let _dl_guard = DlGuard(handle);

            let create_extractor: FnCreateExtractor =
                load_symbol(handle, "SherpaOnnxCreateSpeakerEmbeddingExtractor")?;
            let destroy_extractor: FnDestroyExtractor =
                load_symbol(handle, "SherpaOnnxDestroySpeakerEmbeddingExtractor")?;
            let extractor_dim: FnExtractorDim =
                load_symbol(handle, "SherpaOnnxSpeakerEmbeddingExtractorDim")?;
            let create_stream: FnCreateStream =
                load_symbol(handle, "SherpaOnnxSpeakerEmbeddingExtractorCreateStream")?;
            let destroy_stream: FnDestroyStream =
                load_symbol(handle, "SherpaOnnxDestroyOnlineStream")?;
            let accept_waveform: FnAcceptWaveform =
                load_symbol(handle, "SherpaOnnxOnlineStreamAcceptWaveform")?;
            let input_finished: FnInputFinished =
                load_symbol(handle, "SherpaOnnxOnlineStreamInputFinished")?;
            let is_ready: FnIsReady =
                load_symbol(handle, "SherpaOnnxSpeakerEmbeddingExtractorIsReady")?;
            let compute_embedding: FnComputeEmbedding = load_symbol(
                handle,
                "SherpaOnnxSpeakerEmbeddingExtractorComputeEmbedding",
            )?;
            let destroy_embedding: FnDestroyEmbedding = load_symbol(
                handle,
                "SherpaOnnxSpeakerEmbeddingExtractorDestroyEmbedding",
            )?;

            let cfg = SherpaOnnxSpeakerEmbeddingExtractorConfig {
                model: model_c.as_ptr(),
                num_threads: num_threads.max(1),
                debug: 0,
                provider: provider_c.as_ptr(),
            };
            let ex_ptr = create_extractor(&cfg);
            if ex_ptr.is_null() {
                return Ok(None);
            }
            let _ex_guard = ExtractorGuard {
                ptr: ex_ptr,
                destroy: destroy_extractor,
            };

            let dim = extractor_dim(ex_ptr);
            if dim <= 0 {
                return Ok(None);
            }
            let stream_ptr = create_stream(ex_ptr);
            if stream_ptr.is_null() {
                return Ok(None);
            }
            let _stream_guard = StreamGuard {
                ptr: stream_ptr,
                destroy: destroy_stream,
            };

            let n_samples = i32::try_from(samples.len()).unwrap_or(i32::MAX);
            accept_waveform(stream_ptr, 16_000, samples.as_ptr(), n_samples);
            input_finished(stream_ptr);
            if is_ready(ex_ptr, stream_ptr) == 0 {
                return Ok(None);
            }

            let emb_ptr = compute_embedding(ex_ptr, stream_ptr);
            if emb_ptr.is_null() {
                return Ok(None);
            }
            let _emb_guard = EmbeddingGuard {
                ptr: emb_ptr,
                destroy: destroy_embedding,
            };

            let mut emb = std::slice::from_raw_parts(emb_ptr, dim as usize).to_vec();
            l2_normalize(&mut emb);
            Ok(Some(emb))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn build_wav_bytes(samples: &[i16], extra_chunk: bool) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let extra_len = if extra_chunk { 12u32 } else { 0u32 };
        let riff_size = 4 + (8 + 16) + extra_len + (8 + data_len);
        let mut buf = Vec::with_capacity((riff_size + 8) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&1u16.to_le_bytes()); // mono
        buf.extend_from_slice(&16_000u32.to_le_bytes());
        buf.extend_from_slice(&32_000u32.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        if extra_chunk {
            buf.extend_from_slice(b"JUNK");
            buf.extend_from_slice(&4u32.to_le_bytes());
            buf.extend_from_slice(b"abcd");
        }
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        buf
    }

    #[test]
    fn wav_reader_handles_extra_chunks_and_rejects_bad_format() {
        let dir = std::env::temp_dir().join(format!(
            "wb-wav-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let wav = dir.join("ok.wav");
        std::fs::write(&wav, build_wav_bytes(&[0, 16_384, -16_384], true)).unwrap();
        let samples = read_wav_mono_16k_f32(&wav).unwrap();
        assert_eq!(samples.len(), 3);
        assert!((samples[1] - 0.5).abs() < 1e-4);
        assert!((samples[2] + 0.5).abs() < 1e-4);

        let bad = dir.join("bad.wav");
        std::fs::write(&bad, b"NOT_A_WAV").unwrap();
        assert!(read_wav_mono_16k_f32(&bad).is_err());

        // Odd trailing byte in PCM data chunk must fail cleanly.
        let mut odd = build_wav_bytes(&[0, 100], false);
        odd.push(0x42);
        let data_len_offset = odd.len() - 5 - 4;
        let odd_data_len = 5u32.to_le_bytes();
        odd[data_len_offset..data_len_offset + 4].copy_from_slice(&odd_data_len);
        let odd_wav = dir.join("odd.wav");
        std::fs::write(&odd_wav, odd).unwrap();
        assert!(read_wav_mono_16k_f32(&odd_wav).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cosine_and_match_voiceprint_work_and_missing_dylib_returns_none() {
        let mut a = vec![3.0f32, 4.0];
        l2_normalize(&mut a);
        assert!((a[0] - 0.6).abs() < 1e-5);
        assert!((a[1] - 0.8).abs() < 1e-5);
        assert!((cosine_similarity(&a, &[0.6, 0.8]) - 1.0).abs() < 1e-5);
        assert_eq!(cosine_similarity(&a, &[1.0]), 0.0);

        let known = vec![
            VoiceprintRow {
                id: 1,
                display_name: "Alice".into(),
                embedding_json: "[0.6,0.8]".into(),
                embedding_dim: 2,
                sample_count: 1,
                source_record_id: None,
                created_at: "2026-12-22T00:00:00Z".into(),
                updated_at: "2026-12-22T00:00:00Z".into(),
            },
            VoiceprintRow {
                id: 2,
                display_name: "Bob".into(),
                embedding_json: "[0.0,1.0]".into(),
                embedding_dim: 2,
                sample_count: 1,
                source_record_id: None,
                created_at: "2026-12-22T00:00:00Z".into(),
                updated_at: "2026-12-22T00:00:00Z".into(),
            },
        ];
        let hit = match_voiceprint(&a, &known, 0.90).unwrap();
        assert_eq!(hit.0, 1);
        assert_eq!(hit.1, "Alice");
        assert!(match_voiceprint(&[-0.6, -0.8], &known, 0.5).is_none());

        let missing = extract_speaker_embedding(
            Path::new("/nonexistent/bin"),
            Path::new("/nonexistent/model.onnx"),
            Path::new("/nonexistent/a.wav"),
            2,
        )
        .unwrap();
        assert!(missing.is_none());

        // Pre-parsed match helper produces identical hit.
        let parsed = parse_known_voiceprints(&known);
        let hit2 = match_voiceprint_parsed(&a, &parsed, 0.90).unwrap();
        assert_eq!(hit2, hit);
    }

    #[cfg(unix)]
    #[test]
    fn provenance_and_wav_reader_reject_symlinks_and_writable_dylib() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!(
            "wb-prov-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let lib_dir = dir.join("lib");
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&lib_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        #[cfg(target_os = "macos")]
        let dylib_name = "libsherpa-onnx-c-api.dylib";
        #[cfg(not(target_os = "macos"))]
        let dylib_name = "libsherpa-onnx-c-api.so";
        let real_file = dir.join("real.dylib");
        fs::write(&real_file, b"fake").unwrap();
        fs::set_permissions(&real_file, fs::Permissions::from_mode(0o644)).unwrap();

        // Symlink dylib must be rejected.
        let sym_dylib = lib_dir.join(dylib_name);
        symlink(&real_file, &sym_dylib).unwrap();
        assert!(verify_dylib_provenance(&sym_dylib, &bin_dir, Some(&dir)).is_err());
        fs::remove_file(&sym_dylib).unwrap();

        // Group/world-writable dylib must be rejected.
        fs::write(&sym_dylib, b"fake").unwrap();
        fs::set_permissions(&sym_dylib, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(verify_dylib_provenance(&sym_dylib, &bin_dir, Some(&dir)).is_err());

        // Group/world-writable parent directory must be rejected.
        fs::set_permissions(&sym_dylib, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&lib_dir, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(verify_dylib_provenance(&sym_dylib, &bin_dir, Some(&dir)).is_err());

        // Safe 0o644 regular file inside 0o755 parent inside trusted root passes.
        fs::set_permissions(&lib_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(verify_dylib_provenance(&sym_dylib, &bin_dir, Some(&dir)).is_ok());

        // Symlink WAV must be rejected by read_wav_mono_16k_f32.
        let real_wav = dir.join("real.wav");
        fs::write(&real_wav, build_wav_bytes(&[0, 100], false)).unwrap();
        let sym_wav = dir.join("sym.wav");
        symlink(&real_wav, &sym_wav).unwrap();
        assert!(read_wav_mono_16k_f32(&sym_wav).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
