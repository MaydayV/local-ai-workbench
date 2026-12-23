use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

const HEALTH_HEARTBEAT_FLUSH_SECS: i64 = 3600;
const HEALTH_RSS_WARN_MB: f64 = 512.0;
const HEALTH_FD_WARN_COUNT: usize = 512;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub struct FlockGuard {
    file: File,
}

impl FlockGuard {
    pub fn acquire(lock_path: &Path, nonblocking: bool) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock_path)?;
        // SAFETY: file.as_raw_fd() is a valid open file descriptor owned by `file`.
        let chmod_rc = unsafe { libc::fchmod(file.as_raw_fd(), 0o600) };
        if chmod_rc != 0 {
            return Err(CoreError::Io(std::io::Error::last_os_error()));
        }

        let mut flags = libc::LOCK_EX;
        if nonblocking {
            flags |= libc::LOCK_NB;
        }

        loop {
            // SAFETY: file.as_raw_fd() is a valid open file descriptor owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), flags) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(CoreError::LockBusy(format!(
                    "lock already held: {}",
                    lock_path.display()
                )));
            }
            return Err(CoreError::Io(err));
        }
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        // SAFETY: file.as_raw_fd() is valid until `self.file` is dropped.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub fn acquire_flock(lock_path: &Path) -> Result<FlockGuard> {
    FlockGuard::acquire(lock_path, false)
}

pub fn resolve_lock_path(assistant_home: &Path, name: &str) -> PathBuf {
    let locks_dir = assistant_home.join("locks");
    let _ = fs::create_dir_all(&locks_dir);
    let _ = fs::set_permissions(&locks_dir, Permissions::from_mode(0o700));
    let sanitized = name.replace(['/', '\\'], "_");
    let file_name = if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "state.lock"
    } else {
        sanitized.as_str()
    };
    locks_dir.join(file_name)
}

fn lock_file_name_for(path: &Path) -> OsString {
    match path.file_name() {
        Some(name) => {
            let p = Path::new(name);
            if p.extension() == Some(OsStr::new("lock")) {
                let mut os = name.to_os_string();
                os.push(".lock");
                os
            } else {
                p.with_extension("lock").into_os_string()
            }
        }
        None => OsString::from("state.lock"),
    }
}

fn lock_path_for(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    if parent.file_name() == Some(OsStr::new("locks")) {
        return parent.join(lock_file_name_for(path));
    }

    let sibling_locks = parent.join("locks");
    if sibling_locks.is_dir() {
        return sibling_locks.join(lock_file_name_for(path));
    }

    if let Some(grandparent) = parent.parent().filter(|p| !p.as_os_str().is_empty()) {
        let grandparent_locks = grandparent.join("locks");
        if grandparent_locks.is_dir() {
            return grandparent_locks.join(lock_file_name_for(path));
        }
    }

    if path.extension() == Some(OsStr::new("lock")) {
        let mut os = path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    } else {
        path.with_extension("lock")
    }
}

pub fn atomic_write_bytes_unlocked(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".tmp.{}.{nanos}.{seq}", std::process::id()));
    let tmp_path = PathBuf::from(tmp_os);

    let res: Result<()> = (|| {
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp_path)?;
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return res;
    }

    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub fn atomic_write_bytes(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let _guard = acquire_flock(&lock_path_for(path))?;
    atomic_write_bytes_unlocked(path, bytes, mode)
}

pub fn atomic_write_bytes_with_lock(path: &Path, lock_path: &Path, bytes: &[u8]) -> Result<()> {
    let _guard = acquire_flock(lock_path)?;
    atomic_write_bytes_unlocked(path, bytes, 0o600)
}

pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    atomic_write_bytes(path, &bytes, 0o600)
}

pub fn read_json_or_quarantine<T: DeserializeOwned>(path: &Path) -> Result<T> {
    if !path.exists() {
        return Err(CoreError::NotFound(format!(
            "missing state file: {}",
            path.display()
        )));
    }
    let bytes = fs::read(path)?;
    match serde_json::from_slice::<T>(&bytes) {
        Ok(val) => Ok(val),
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

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceHealth {
    pub status: String,
    pub latest_event_at: String,
    pub source_updated_at: String,
    pub last_ok_fetched_at: String,
    pub last_err: String,
    pub consecutive_fails: u32,
    pub last_sample: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DaemonHealth {
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub lark_event_pid: u32,
    #[serde(default)]
    pub lark_event_connected: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lark_event_subscribers: BTreeMap<String, bool>,
    #[serde(default)]
    pub lark_event_uptime_sec: u64,
    #[serde(default)]
    pub last_reconnect_at: String,
    #[serde(default)]
    pub last_heartbeat_at: String,
    #[serde(default)]
    pub rss_mb: f64,
    #[serde(default)]
    pub fd_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ResourceHealth {
    #[serde(default)]
    pub rss_mb: f64,
    #[serde(default)]
    pub open_fds: usize,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthChecks {
    #[serde(default)]
    pub tcc_whatsapp_ok: bool,
    #[serde(default)]
    pub wechat_mcp_ok: bool,
    #[serde(default)]
    pub lark_cli_ok: bool,
    #[serde(default)]
    pub gh_ok: bool,
    #[serde(default)]
    pub whisper_model_ok: bool,
    #[serde(default)]
    pub scys_last_used_at: String,
    #[serde(default)]
    pub disk_free_gb: f64,
    #[serde(default = "default_true")]
    pub db_integrity_ok: bool,
}

impl Default for HealthChecks {
    fn default() -> Self {
        Self {
            tcc_whatsapp_ok: false,
            wechat_mcp_ok: false,
            lark_cli_ok: false,
            gh_ok: false,
            whisper_model_ok: false,
            scys_last_used_at: String::new(),
            disk_free_gb: 0.0,
            db_integrity_ok: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthState {
    pub schema_version: u32,
    pub updated_at: String,
    pub global_paused: bool,
    #[serde(default = "default_true")]
    pub network_online: bool,
    #[serde(default)]
    pub offline_since: String,
    pub sources: BTreeMap<String, SourceHealth>,
    pub daemon: DaemonHealth,
    pub checks: HealthChecks,
    #[serde(default)]
    pub resources: ResourceHealth,
}

impl Default for HealthState {
    fn default() -> Self {
        Self {
            schema_version: 1,
            updated_at: String::new(),
            global_paused: false,
            network_online: true,
            offline_since: String::new(),
            sources: BTreeMap::new(),
            daemon: DaemonHealth::default(),
            checks: HealthChecks::default(),
            resources: ResourceHealth::default(),
        }
    }
}

impl SourceHealth {
    pub fn semantically_eq(&self, other: &Self) -> bool {
        let Self {
            status,
            latest_event_at,
            source_updated_at,
            last_ok_fetched_at: _,
            last_err,
            consecutive_fails,
            last_sample,
        } = self;
        *status == other.status
            && *latest_event_at == other.latest_event_at
            && *source_updated_at == other.source_updated_at
            && *last_err == other.last_err
            && *consecutive_fails == other.consecutive_fails
            && *last_sample == other.last_sample
    }
}

impl DaemonHealth {
    pub fn semantically_eq(&self, other: &Self) -> bool {
        let Self {
            pid,
            started_at,
            lark_event_pid,
            lark_event_connected,
            lark_event_subscribers,
            lark_event_uptime_sec: _,
            last_reconnect_at,
            last_heartbeat_at: _,
            rss_mb,
            fd_count,
        } = self;
        *pid == other.pid
            && *started_at == other.started_at
            && *lark_event_pid == other.lark_event_pid
            && *lark_event_connected == other.lark_event_connected
            && *lark_event_subscribers == other.lark_event_subscribers
            && *last_reconnect_at == other.last_reconnect_at
            && (*rss_mb > 0.0) == (other.rss_mb > 0.0)
            && (*rss_mb > HEALTH_RSS_WARN_MB) == (other.rss_mb > HEALTH_RSS_WARN_MB)
            && (*fd_count > 0) == (other.fd_count > 0)
            && (*fd_count > HEALTH_FD_WARN_COUNT) == (other.fd_count > HEALTH_FD_WARN_COUNT)
    }
}

impl ResourceHealth {
    pub fn semantically_eq(&self, other: &Self) -> bool {
        let Self { rss_mb, open_fds } = self;
        (*rss_mb > 0.0) == (other.rss_mb > 0.0)
            && (*rss_mb > HEALTH_RSS_WARN_MB) == (other.rss_mb > HEALTH_RSS_WARN_MB)
            && (*open_fds > 0) == (other.open_fds > 0)
            && (*open_fds > HEALTH_FD_WARN_COUNT) == (other.open_fds > HEALTH_FD_WARN_COUNT)
    }
}

impl HealthState {
    pub fn semantically_eq(&self, other: &Self) -> bool {
        let Self {
            schema_version,
            updated_at: _,
            global_paused,
            network_online,
            offline_since,
            sources,
            daemon,
            checks,
            resources,
        } = self;
        *schema_version == other.schema_version
            && *global_paused == other.global_paused
            && *network_online == other.network_online
            && *offline_since == other.offline_since
            && daemon.semantically_eq(&other.daemon)
            && resources.semantically_eq(&other.resources)
            && *checks == other.checks
            && sources.len() == other.sources.len()
            && sources
                .iter()
                .all(|(k, v)| other.sources.get(k).is_some_and(|ov| v.semantically_eq(ov)))
    }
}

fn is_rfc3339_stale_by_interval(prev_ts: &str, next_ts: &str, min_secs: i64) -> bool {
    let next_trimmed = next_ts.trim();
    if next_trimmed.is_empty() {
        return false;
    }
    let Ok(next_dt) = DateTime::parse_from_rfc3339(next_trimmed) else {
        return false;
    };
    let prev_trimmed = prev_ts.trim();
    if prev_trimmed.is_empty() {
        return true;
    }
    match DateTime::parse_from_rfc3339(prev_trimmed) {
        Ok(prev_dt) => {
            next_dt.signed_duration_since(prev_dt) >= chrono::Duration::seconds(min_secs)
        }
        Err(_) => true,
    }
}

fn needs_heartbeat_flush(prev: &HealthState, next: &HealthState) -> bool {
    if is_rfc3339_stale_by_interval(
        &prev.updated_at,
        &next.updated_at,
        HEALTH_HEARTBEAT_FLUSH_SECS,
    ) {
        return true;
    }
    // Also flush if daemon heartbeat aged >= 1h even when other writers refreshed updated_at.
    let prev_hb = prev.daemon.last_heartbeat_at.trim();
    let next_hb = next.daemon.last_heartbeat_at.trim();
    if !prev_hb.is_empty()
        && !next_hb.is_empty()
        && is_rfc3339_stale_by_interval(prev_hb, next_hb, HEALTH_HEARTBEAT_FLUSH_SECS)
    {
        return true;
    }
    if prev.daemon.pid > 0 && prev_hb.is_empty() && DateTime::parse_from_rfc3339(next_hb).is_ok() {
        return true;
    }
    false
}

pub fn write_health_if_changed(path: &Path, next: &HealthState) -> Result<bool> {
    let lock_path = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => resolve_lock_path(parent, "health.lock"),
        None => lock_path_for(path),
    };
    let _guard = acquire_flock(&lock_path)?;
    if path.exists() {
        match read_json_or_quarantine::<HealthState>(path) {
            Ok(existing)
                if existing.semantically_eq(next) && !needs_heartbeat_flush(&existing, next) =>
            {
                return Ok(false);
            }
            Ok(_) | Err(CoreError::CorruptState(_)) | Err(CoreError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let mut bytes = serde_json::to_vec_pretty(next)?;
    bytes.push(b'\n');
    atomic_write_bytes_unlocked(path, &bytes, 0o600)?;
    Ok(true)
}

pub fn update_health_locked<F>(assistant_home: &Path, mutate: F) -> Result<(bool, bool)>
where
    F: FnOnce(&mut HealthState),
{
    let _guard = acquire_flock(&resolve_lock_path(assistant_home, "health.lock"))?;
    let health_path = assistant_home.join("health.json");

    let mut was_corrupt = false;
    let mut state = match read_json_or_quarantine::<HealthState>(&health_path) {
        Ok(h) => h,
        Err(CoreError::NotFound(_)) => HealthState::default(),
        Err(CoreError::CorruptState(_)) => {
            was_corrupt = true;
            HealthState::default()
        }
        Err(e) => return Err(e),
    };

    let prev = state.clone();
    mutate(&mut state);

    if prev.semantically_eq(&state)
        && !needs_heartbeat_flush(&prev, &state)
        && !was_corrupt
        && health_path.exists()
    {
        return Ok((false, was_corrupt));
    }

    let mut bytes = serde_json::to_vec_pretty(&state)?;
    bytes.push(b'\n');
    atomic_write_bytes_unlocked(&health_path, &bytes, 0o600)?;
    Ok((true, was_corrupt))
}

pub fn disk_free_gb(path: &Path) -> f64 {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return 0.0;
    };
    // SAFETY: zeroed statvfs buffer is valid to pass to libc::statvfs.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: cpath is a valid NUL-terminated path and stat is a valid mutable pointer.
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
    if rc != 0 {
        return 0.0;
    }
    let free_bytes = (stat.f_bavail as f64) * (stat.f_frsize as f64);
    (free_bytes / (1024.0 * 1024.0 * 1024.0) * 10.0).round() / 10.0
}

pub fn rss_bytes_to_mb(rss_bytes: u64) -> f64 {
    ((rss_bytes as f64) / (1024.0 * 1024.0) * 10.0).round() / 10.0
}

pub fn current_euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

pub fn process_fd_and_rss() -> (usize, u64) {
    let fd_count = fs::read_dir("/dev/fd").map(|rd| rd.count()).unwrap_or(0);
    // SAFETY: zeroed rusage buffer is valid to pass to libc::getrusage.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: RUSAGE_SELF with valid mutable rusage pointer.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let rss_bytes = if rc == 0 {
        #[cfg(target_os = "macos")]
        {
            u64::try_from(usage.ru_maxrss.max(0)).unwrap_or(0)
        }
        #[cfg(not(target_os = "macos"))]
        {
            u64::try_from(usage.ru_maxrss.max(0)).unwrap_or(0) * 1024
        }
    } else {
        0
    };
    (fd_count, rss_bytes)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn flock_guard_rejects_symlink_and_tightens_existing_perms() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("wb-flock-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let target = dir.join("real.lock");
        fs::write(&target, b"").unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();

        let sym = dir.join("sym.lock");
        std::os::unix::fs::symlink(&target, &sym).unwrap();
        assert!(FlockGuard::acquire(&sym, true).is_err());

        let _guard = FlockGuard::acquire(&target, true).unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }
}
