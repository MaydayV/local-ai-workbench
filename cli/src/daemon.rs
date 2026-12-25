use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, Permissions};
use std::future::Future;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Local;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch, Mutex, Notify, Semaphore};
use tokio::task::JoinSet;

use workbench_core::config::{
    normalize_and_resolve_path, record_config_snapshot, resolve_path_template,
    validate_managed_dir_for_chmod, Config,
};
use workbench_core::keychain::get_llm_api_key;
use workbench_core::llm_client::LlmClient;
use workbench_core::net::{has_active_external_interface, is_network_online};
use workbench_core::notify::{
    patch_feishu_card, update_card_via_token, NotifyDispatcher, NotifyRequest,
};
use workbench_core::proc::kill_process_group;
use workbench_core::redact::redact;
use workbench_core::rusqlite::{params, OptionalExtension};
use workbench_core::state::{
    atomic_write_bytes_unlocked, process_fd_and_rss, resolve_lock_path, rss_bytes_to_mb,
    update_health_locked, DaemonHealth, FlockGuard,
};
use workbench_core::store::{NewBehaviorEpisode, Store, AUDIENCE_BUCKETS};
use workbench_core::CoreError;
use workbench_tasks::persona_learner;
use workbench_tasks::pipeline_invoice::{
    ack_card_callback, apply_card_classification, capture_dm_receipt_description,
    handle_approval_status_event, handle_batch_card_callback, BatchCardOutcome, BatchSubmitStatus,
    CardCallbackPayload,
};
use workbench_tasks::pipeline_voice::{
    bind_deferred_voice_card_message_id, handle_voice_card_callback, is_safe_voice_job_id,
    lookup_sent_voice_card_message_id, PendingVoiceJob,
};
use workbench_tasks::{dispatch_task, TaskContext, TaskId};

const CACHE_TTL_SECS: u64 = 30 * 24 * 3600;
const EVENT_DEDUP_TTL_SECS: u64 = 10 * 60;
const CACHE_MAX_ENTRIES: usize = 2048;
const MAX_IPC_LINE_BYTES: usize = 64 * 1024;
const MAX_IPC_DRAIN_BYTES: usize = 1024 * 1024;
const MAX_EVENT_LINE_BYTES: usize = 256 * 1024;
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
const IPC_READ_TIMEOUT: Duration = Duration::from_secs(10);
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const READER_DRAIN_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const EVENT_EXECUTOR_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_VOICE_DEBOUNCE_MS: u64 = 1500;
const MAX_EVENT_WORKERS: usize = 64;
const EVENT_WORKER_QUEUE_CAP: usize = 32;
const VOICE_AUDIO_EXTENSIONS: &[&str] = &["m4a", "mp3", "wav", "ogg", "opus", "flac", "aac"];

type BoxFutureUnit = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

#[derive(Debug, Deserialize)]
pub struct IpcRequest {
    pub id: String,
    pub cmd: String,
    #[serde(default)]
    pub args: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct IpcResponse {
    pub id: String,
    pub ok: bool,
    pub data: serde_json::Value,
    pub error: Option<String>,
}

impl IpcResponse {
    fn ok(id: String, data: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            data,
            error: None,
        }
    }

    fn err(id: String, msg: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            data: serde_json::Value::Null,
            error: Some(msg.into()),
        }
    }
}

pub struct BoundedTtlCache {
    ttl: Duration,
    max_entries: usize,
    entries: VecDeque<(String, Instant)>,
}

impl BoundedTtlCache {
    pub fn new() -> Self {
        Self::with_limits(Duration::from_secs(CACHE_TTL_SECS), CACHE_MAX_ENTRIES)
    }

    pub fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            entries: VecDeque::new(),
        }
    }

    pub fn insert_if_fresh(&mut self, key: String) -> bool {
        let now = Instant::now();
        while let Some((_, ts)) = self.entries.front() {
            if now.duration_since(*ts) > self.ttl {
                self.entries.pop_front();
            } else {
                break;
            }
        }
        if self.entries.iter().any(|(k, _)| k == &key) {
            return false;
        }
        while self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back((key, now));
        true
    }

    pub fn remove(&mut self, key: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|(k, _)| k != key);
        self.entries.len() != before
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

impl Default for BoundedTtlCache {
    fn default() -> Self {
        Self::new()
    }
}

struct ActiveWorkerGuard {
    active: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        if self.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.notify.notify_waiters();
        }
    }
}

/// Serializes async work per logical key (FIFO arrival order) while running
/// distinct keys concurrently without blocking the NDJSON stdout reader.
#[derive(Clone)]
struct KeyedSerialExecutor {
    workers: Arc<Mutex<HashMap<String, mpsc::Sender<BoxFutureUnit>>>>,
    active_workers: Arc<AtomicUsize>,
    idle_notify: Arc<Notify>,
}

impl Default for KeyedSerialExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyedSerialExecutor {
    fn new() -> Self {
        Self {
            workers: Arc::new(Mutex::new(HashMap::new())),
            active_workers: Arc::new(AtomicUsize::new(0)),
            idle_notify: Arc::new(Notify::new()),
        }
    }

    async fn enqueue<F>(&self, key: String, fut: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut pending: BoxFutureUnit = Box::pin(fut);
        let mut map = self.workers.lock().await;

        if let Some(tx) = map.get(&key) {
            match tx.try_send(pending) {
                Ok(()) => return true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(target_key = %key, "dropping event: per-target queue full");
                    return false;
                }
                Err(mpsc::error::TrySendError::Closed(returned)) => {
                    map.remove(&key);
                    pending = returned;
                }
            }
        }

        if map.len() >= MAX_EVENT_WORKERS {
            tracing::warn!(target_key = %key, "dropping event: max concurrent event workers reached");
            return false;
        }

        let (tx, mut rx) = mpsc::channel::<BoxFutureUnit>(EVENT_WORKER_QUEUE_CAP);
        if tx.try_send(pending).is_err() {
            return false;
        }
        map.insert(key.clone(), tx);

        // Increment before spawning while holding `self.workers` so `drain()` cannot observe 0 early.
        self.active_workers.fetch_add(1, Ordering::SeqCst);
        let active_guard = ActiveWorkerGuard {
            active: Arc::clone(&self.active_workers),
            notify: Arc::clone(&self.idle_notify),
        };
        let workers_ref = Arc::clone(&self.workers);
        tokio::spawn(async move {
            let _active_guard = active_guard;
            loop {
                match rx.try_recv() {
                    Ok(job) => job.await,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        let mut guard = workers_ref.lock().await;
                        if let Ok(job) = rx.try_recv() {
                            drop(guard);
                            job.await;
                            continue;
                        }
                        guard.remove(&key);
                        return;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => return,
                }
            }
        });
        true
    }

    async fn drain(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, async {
            loop {
                let notified = self.idle_notify.notified();
                if self.active_workers.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EventSubscriberKind {
    CardAction,
    ImMessage,
    ApprovalStatus,
}

impl EventSubscriberKind {
    const ALL: [Self; 3] = [Self::CardAction, Self::ImMessage, Self::ApprovalStatus];

    fn event_key(self) -> &'static str {
        match self {
            Self::CardAction => "card.action.trigger",
            Self::ImMessage => "im.message.receive_v1",
            Self::ApprovalStatus => "approval.instance.status_changed_v4",
        }
    }

    fn identity_as(self) -> &'static str {
        match self {
            Self::CardAction => "bot",
            Self::ImMessage => "bot",
            Self::ApprovalStatus => "user",
        }
    }
}

#[derive(Debug, Default, Clone)]
struct SubscriberStatus {
    pid: Option<u32>,
    connected: bool,
    started_at: Option<Instant>,
}

struct LarkEventSupervisor {
    stop_tx: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

struct LarkEventState {
    generation: u64,
    active_bin: String,
    card: SubscriberStatus,
    im: SubscriberStatus,
    approval: SubscriberStatus,
    connected_since: Option<Instant>,
    last_reconnect_at: String,
    supervisors: Vec<LarkEventSupervisor>,
    dedup_cache: BoundedTtlCache,
}

impl LarkEventState {
    fn new() -> Self {
        Self {
            generation: 0,
            active_bin: String::new(),
            card: SubscriberStatus::default(),
            im: SubscriberStatus::default(),
            approval: SubscriberStatus::default(),
            connected_since: None,
            last_reconnect_at: String::new(),
            supervisors: Vec::new(),
            dedup_cache: BoundedTtlCache::with_limits(
                Duration::from_secs(EVENT_DEDUP_TTL_SECS),
                CACHE_MAX_ENTRIES,
            ),
        }
    }

    fn subscriber_mut(&mut self, kind: EventSubscriberKind) -> &mut SubscriberStatus {
        match kind {
            EventSubscriberKind::CardAction => &mut self.card,
            EventSubscriberKind::ImMessage => &mut self.im,
            EventSubscriberKind::ApprovalStatus => &mut self.approval,
        }
    }

    fn clear_subscribers(&mut self) {
        self.card = SubscriberStatus::default();
        self.im = SubscriberStatus::default();
        self.approval = SubscriberStatus::default();
        self.connected_since = None;
    }

    fn refresh_aggregate_connected(&mut self, approval_required: bool) {
        if self.required_connected(approval_required) {
            if self.connected_since.is_none() {
                self.connected_since = Some(Instant::now());
            }
        } else {
            self.connected_since = None;
        }
    }

    fn subscribers_map(&self) -> BTreeMap<String, bool> {
        let mut m = BTreeMap::new();
        m.insert("card_action".to_owned(), self.card.connected);
        m.insert("im_message".to_owned(), self.im.connected);
        m.insert("approval_status".to_owned(), self.approval.connected);
        m
    }

    fn required_connected(&self, approval_required: bool) -> bool {
        self.im.connected && self.card.connected && (!approval_required || self.approval.connected)
    }

    #[cfg(test)]
    fn all_connected(&self) -> bool {
        self.required_connected(true)
    }

    fn primary_pid(&self) -> Option<u32> {
        self.card.pid.or(self.im.pid).or(self.approval.pid)
    }

    fn uptime_sec(&self) -> u64 {
        self.connected_since
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }
}

enum RunningTaskEntry {
    Starting(u64),
    Running {
        run_id: u64,
        abort: tokio::task::AbortHandle,
    },
}

impl RunningTaskEntry {
    fn run_id(&self) -> u64 {
        match self {
            Self::Starting(id) | Self::Running { run_id: id, .. } => *id,
        }
    }
}

struct DaemonHealthSnapshot {
    assistant_home: PathBuf,
    paused: bool,
    network_online: bool,
    offline_since: String,
    started_at: String,
    lark_event_pid: u32,
    lark_event_connected: bool,
    lark_event_subscribers: BTreeMap<String, bool>,
    lark_event_uptime_sec: u64,
    last_reconnect_at: String,
}

struct DaemonState {
    assistant_home: PathBuf,
    config: Config,
    paused: bool,
    network_online: bool,
    offline_since: String,
    cli_dry_run: bool,
    dry_run: bool,
    started_at: String,
    llm_client: Option<Arc<LlmClient>>,
    lark_event: LarkEventState,
    voice_cache: BoundedTtlCache,
    next_run_id: u64,
    running_tasks: BTreeMap<String, RunningTaskEntry>,
}

impl DaemonState {
    fn is_paused_or_offline(&self) -> bool {
        self.paused || !self.network_online
    }

    fn approval_required(&self) -> bool {
        // Optional best-effort subscriber: some Feishu tenants do not expose
        // `approval.instance.status_changed_v4` in the Developer Console, and
        // `pipeline_invoice::reconcile_pending_submit` polls approval status authoritatively.
        false
    }

    fn health_snapshot(&self) -> DaemonHealthSnapshot {
        DaemonHealthSnapshot {
            assistant_home: self.assistant_home.clone(),
            paused: self.paused,
            network_online: self.network_online,
            offline_since: self.offline_since.clone(),
            started_at: self.started_at.clone(),
            lark_event_pid: self.lark_event.primary_pid().unwrap_or(0),
            lark_event_connected: self.lark_event.required_connected(self.approval_required()),
            lark_event_subscribers: self.lark_event.subscribers_map(),
            lark_event_uptime_sec: self.lark_event.uptime_sec(),
            last_reconnect_at: self.lark_event.last_reconnect_at.clone(),
        }
    }
}

#[derive(Clone)]
struct DaemonContext {
    state: Arc<Mutex<DaemonState>>,
    config_io_lock: Arc<Mutex<()>>,
    supervisor_lock: Arc<Mutex<()>>,
    health_write_lock: Arc<Mutex<()>>,
    event_executor: KeyedSerialExecutor,
    voice_rescan_needed: Arc<AtomicBool>,
    store_pool: DaemonStorePool,
}

const STORE_POOL_MAX_IDLE: usize = 4;
const DAEMON_HEARTBEAT_INTERVAL_SECS: u64 = 120;
const FEISHU_DIRTY_CHATS_KV: &str = "feishu_dirty_chats";
const FEISHU_DIRTY_CHATS_CAP: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

fn file_identity(path: &Path) -> Option<FileIdentity> {
    fs::metadata(path).ok().map(|m| FileIdentity {
        dev: m.dev(),
        ino: m.ino(),
    })
}

struct PooledConn {
    db_path: PathBuf,
    id: FileIdentity,
    store: Store,
}

struct StorePoolInner {
    idle: Vec<PooledConn>,
    open_count: usize,
}

/// Bounded SQLite `Store` pool reused across daemon callbacks, IPC handlers, and tasks.
/// Tracks `(dev, ino)` so replaced/unlinked DB files invalidate stale handles automatically.
#[derive(Clone)]
struct DaemonStorePool {
    inner: Arc<std::sync::Mutex<StorePoolInner>>,
}

struct PooledStore {
    pool: DaemonStorePool,
    db_path: PathBuf,
    id: FileIdentity,
    store: Option<Store>,
    poisoned: bool,
}

impl std::ops::Deref for PooledStore {
    type Target = Store;
    #[allow(clippy::expect_used)]
    fn deref(&self) -> &Self::Target {
        self.store.as_ref().expect("PooledStore active")
    }
}

impl std::ops::DerefMut for PooledStore {
    #[allow(clippy::expect_used)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.store.as_mut().expect("PooledStore active")
    }
}

impl PooledStore {
    fn mark_poisoned(&mut self) {
        self.poisoned = true;
    }

    fn note_result<T>(&mut self, res: &Result<T, CoreError>) {
        if matches!(res, Err(CoreError::Db(_))) {
            self.poisoned = true;
        }
    }
}

impl Drop for PooledStore {
    fn drop(&mut self) {
        let Some(store) = self.store.take() else {
            return;
        };
        if self.poisoned || file_identity(&self.db_path) != Some(self.id) {
            return;
        }
        if let Ok(mut inner) = self.pool.inner.lock() {
            if inner.idle.len() < STORE_POOL_MAX_IDLE {
                inner.idle.push(PooledConn {
                    db_path: self.db_path.clone(),
                    id: self.id,
                    store,
                });
            }
        }
    }
}

/// RAII wrapper that recycles an `Arc<Mutex<Store>>` back into `DaemonStorePool` on drop
/// once all clones (such as `TaskContext`) have been released.
struct PooledArcStore {
    pool: DaemonStorePool,
    db_path: PathBuf,
    id: FileIdentity,
    store: Option<Arc<Mutex<Store>>>,
    poisoned: bool,
}

impl PooledArcStore {
    fn arc(&self) -> Arc<Mutex<Store>> {
        self.store
            .as_ref()
            .map(Arc::clone)
            .unwrap_or_else(|| panic!("PooledArcStore active"))
    }

    fn mark_poisoned(&mut self) {
        self.poisoned = true;
    }
}

impl Drop for PooledArcStore {
    fn drop(&mut self) {
        let Some(arc) = self.store.take() else {
            return;
        };
        if let Ok(mutex) = Arc::try_unwrap(arc) {
            self.pool.return_raw(
                self.db_path.clone(),
                self.id,
                mutex.into_inner(),
                self.poisoned,
            );
        }
    }
}

impl DaemonStorePool {
    fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(StorePoolInner {
                idle: Vec::new(),
                open_count: 0,
            })),
        }
    }

    fn checkout(&self, db_path: &Path) -> Result<PooledStore, CoreError> {
        if let Some(expected_id) = file_identity(db_path) {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| CoreError::Internal("store pool lock poisoned".into()))?;
            inner
                .idle
                .retain(|c| c.db_path != db_path || c.id == expected_id);
            if let Some(pos) = inner
                .idle
                .iter()
                .position(|c| c.db_path == db_path && c.id == expected_id)
            {
                let conn = inner.idle.swap_remove(pos);
                return Ok(PooledStore {
                    pool: self.clone(),
                    db_path: conn.db_path,
                    id: conn.id,
                    store: Some(conn.store),
                    poisoned: false,
                });
            }
        }
        // Release pool lock before opening SQLite on disk.
        let store = Store::open_runtime(db_path)?;
        let id = file_identity(db_path)
            .ok_or_else(|| CoreError::Internal("db file disappeared after open".into()))?;
        if let Ok(mut inner) = self.inner.lock() {
            inner.open_count = inner.open_count.saturating_add(1);
        }
        Ok(PooledStore {
            pool: self.clone(),
            db_path: db_path.to_path_buf(),
            id,
            store: Some(store),
            poisoned: false,
        })
    }

    fn checkout_for_home(&self, home: &Path) -> Result<PooledStore, CoreError> {
        match self.checkout(&home.join("assistant.db")) {
            Ok(s) => Ok(s),
            Err(err) => {
                if matches!(err, CoreError::Db(_)) {
                    mark_db_integrity_failed(home);
                }
                Err(err)
            }
        }
    }

    async fn checkout_async(&self, home: &Path) -> Result<PooledStore, CoreError> {
        let pool = self.clone();
        let home_owned = home.to_path_buf();
        tokio::task::spawn_blocking(move || pool.checkout_for_home(&home_owned))
            .await
            .map_err(|e| CoreError::Internal(format!("store checkout task failed: {e}")))?
    }

    fn take_arc_for_home(&self, home: &Path) -> Result<PooledArcStore, CoreError> {
        let db_path = home.join("assistant.db");
        let mut guard = self.checkout_for_home(home)?;
        let id = guard.id;
        let store = guard
            .store
            .take()
            .ok_or_else(|| CoreError::Internal("pooled store missing".into()))?;
        Ok(PooledArcStore {
            pool: self.clone(),
            db_path,
            id,
            store: Some(Arc::new(Mutex::new(store))),
            poisoned: false,
        })
    }

    async fn take_arc_async(&self, home: &Path) -> Result<PooledArcStore, CoreError> {
        let pool = self.clone();
        let home_owned = home.to_path_buf();
        tokio::task::spawn_blocking(move || pool.take_arc_for_home(&home_owned))
            .await
            .map_err(|e| CoreError::Internal(format!("store checkout task failed: {e}")))?
    }

    fn return_raw(&self, db_path: PathBuf, id: FileIdentity, store: Store, poisoned: bool) {
        if poisoned || file_identity(&db_path) != Some(id) {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            if inner.idle.len() < STORE_POOL_MAX_IDLE {
                inner.idle.push(PooledConn { db_path, id, store });
            }
        }
    }

    #[cfg(test)]
    fn open_count(&self) -> usize {
        self.inner.lock().map_or(0, |i| i.open_count)
    }

    #[cfg(test)]
    fn idle_count(&self) -> usize {
        self.inner.lock().map_or(0, |i| i.idle.len())
    }
}

const FEISHU_LAST_FULL_SWEEP_KV: &str = "feishu_last_full_sweep_at";

fn record_feishu_dirty_chat(
    pool: &DaemonStorePool,
    home: &Path,
    chat_id: &str,
) -> Result<bool, CoreError> {
    let cid = chat_id.trim();
    if cid.is_empty() {
        return Ok(false);
    }
    let mut store = pool.checkout_for_home(home)?;
    let res = (|| -> Result<bool, CoreError> {
        let tx = store.immediate_transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT v FROM runtime_kv WHERE k = ?1",
                params![FEISHU_DIRTY_CHATS_KV],
                |r| r.get(0),
            )
            .optional()?;
        let mut map: BTreeMap<String, u64> = match raw.as_deref() {
            Some(s) => {
                if let Ok(parsed) = serde_json::from_str::<BTreeMap<String, u64>>(s) {
                    parsed
                } else if let Ok(arr) = serde_json::from_str::<Vec<String>>(s) {
                    arr.into_iter()
                        .filter_map(|k| {
                            let t = k.trim();
                            (!t.is_empty()).then(|| (t.to_owned(), 0u64))
                        })
                        .collect()
                } else {
                    BTreeMap::new()
                }
            }
            None => BTreeMap::new(),
        };
        let next_gen = map.values().copied().max().unwrap_or(0).saturating_add(1);
        map.insert(cid.to_owned(), next_gen);
        let mut evicted = false;
        while map.len() > FEISHU_DIRTY_CHATS_CAP {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(k, g)| (**g, k.as_str()))
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
                evicted = true;
            } else {
                break;
            }
        }
        let json = serde_json::to_string(&map)?;
        let now_rfc = Local::now().to_rfc3339();
        tx.execute(
            "INSERT INTO runtime_kv (k, v, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(k) DO UPDATE SET v = excluded.v, updated_at = excluded.updated_at",
            params![FEISHU_DIRTY_CHATS_KV, json, now_rfc],
        )?;
        if evicted {
            tx.execute(
                "DELETE FROM runtime_kv WHERE k = ?1",
                params![FEISHU_LAST_FULL_SWEEP_KV],
            )?;
        }
        tx.commit()?;
        Ok(true)
    })();
    store.note_result(&res);
    res
}

fn build_llm_client(config: &Config) -> Option<Arc<LlmClient>> {
    LlmClient::from_optional_key(config, get_llm_api_key().ok()).map(Arc::new)
}

#[cfg(unix)]
fn terminate_process_group(pid: Option<u32>) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    if let Some(raw_pid) = pid {
        if let Ok(pgid) = i32::try_from(raw_pid) {
            if pgid > 0 {
                // SAFETY: pgid > 0 is explicitly asserted, -pgid targets the child's own
                // process group created via `.process_group(0)`, and SIGTERM (15) is POSIX.
                unsafe {
                    let _ = kill(-pgid, SIGTERM);
                }
            }
        }
    }
}

#[cfg(not(unix))]
fn terminate_process_group(_pid: Option<u32>) {}

fn initial_reconnect_backoff() -> (Duration, Duration) {
    if let Ok(raw) = std::env::var("WORKBENCH_TEST_RECONNECT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            let clamped = ms.clamp(20, 30_000);
            return (
                Duration::from_millis(clamped),
                Duration::from_millis(clamped.saturating_mul(30).min(30_000)),
            );
        }
    }
    (Duration::from_secs(1), Duration::from_secs(30))
}

fn voice_debounce_duration() -> Duration {
    if let Ok(raw) = std::env::var("WORKBENCH_TEST_VOICE_DEBOUNCE_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            return Duration::from_millis(ms.clamp(20, 30_000));
        }
    }
    Duration::from_millis(DEFAULT_VOICE_DEBOUNCE_MS)
}

async fn sync_daemon_health(ctx: &DaemonContext) -> Result<(), CoreError> {
    let _guard = ctx.health_write_lock.lock().await;
    let snap = {
        let st = ctx.state.lock().await;
        st.health_snapshot()
    };
    write_daemon_health_async(snap).await
}

fn resolve_event_cli_bin(raw: &str, assistant_home: &Path) -> String {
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

fn spawn_lark_event_child(
    bin: &str,
    assistant_home: &Path,
    kind: EventSubscriberKind,
) -> std::io::Result<tokio::process::Child> {
    let resolved_bin = resolve_event_cli_bin(bin, assistant_home);
    let mut cmd = Command::new(resolved_bin);
    cmd.args([
        "event",
        "consume",
        kind.event_key(),
        "--as",
        kind.identity_as(),
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .env_clear()
    .kill_on_drop(true)
    .process_group(0);
    for key in [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "USER",
        "TMPDIR",
        "ASSISTANT_HOME",
    ] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.spawn()
}

async fn graceful_stop_child(
    child: &mut tokio::process::Child,
    stdin_handle: &mut Option<tokio::process::ChildStdin>,
    pid: u32,
) {
    // 1. Close stdin pipe -> signals clean EOF to `lark-cli event consume`.
    drop(stdin_handle.take());
    // 2. Send SIGTERM to the child's process group (never immediate SIGKILL).
    terminate_process_group(Some(pid));
    // 3. Wait up to 3s for clean exit; escalate to SIGKILL ONLY if child ignores SIGTERM/EOF.
    if tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        kill_process_group(Some(pid));
        let _ = child.wait().await;
    }
}

async fn finish_or_abort_task(mut handle: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(READER_DRAIN_SHUTDOWN_TIMEOUT, &mut handle)
        .await
        .is_err()
    {
        handle.abort();
    }
}

async fn run_event_subscriber_loop(
    ctx: DaemonContext,
    kind: EventSubscriberKind,
    generation: u64,
    bin: String,
    mut stop_rx: oneshot::Receiver<()>,
    mut init_pid_tx: Option<oneshot::Sender<Option<u32>>>,
) {
    let (base_backoff, raw_max_backoff) = initial_reconnect_backoff();
    // Avoid hammering Feishu metadata every 30s on tenants without approval.instance.status_changed_v4.
    let max_backoff = if kind == EventSubscriberKind::ApprovalStatus
        && std::env::var_os("WORKBENCH_TEST_RECONNECT_MS").is_none()
    {
        raw_max_backoff.max(Duration::from_secs(1800))
    } else {
        raw_max_backoff
    };
    let mut backoff = base_backoff;

    loop {
        if stop_rx.try_recv().is_ok() {
            if let Some(tx) = init_pid_tx.take() {
                let _ = tx.send(None);
            }
            break;
        }
        let assistant_home = {
            let st = ctx.state.lock().await;
            if st.is_paused_or_offline() || st.dry_run || st.lark_event.generation != generation {
                if let Some(tx) = init_pid_tx.take() {
                    let _ = tx.send(None);
                }
                break;
            }
            st.assistant_home.clone()
        };

        let mut child = match spawn_lark_event_child(&bin, &assistant_home, kind) {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(
                    event_key = kind.event_key(),
                    error = %redact(&err.to_string()).text,
                    "failed to spawn lark-cli event consumer"
                );
                if let Some(tx) = init_pid_tx.take() {
                    let _ = tx.send(None);
                }
                let should_sync = {
                    let mut st = ctx.state.lock().await;
                    if st.lark_event.generation == generation {
                        let approval_req = st.approval_required();
                        let sub = st.lark_event.subscriber_mut(kind);
                        sub.pid = None;
                        sub.connected = false;
                        sub.started_at = None;
                        st.lark_event.refresh_aggregate_connected(approval_req);
                        st.lark_event.last_reconnect_at = Local::now().to_rfc3339();
                        true
                    } else {
                        false
                    }
                };
                if should_sync {
                    let _ = sync_daemon_health(&ctx).await;
                }
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff.saturating_mul(2)).min(max_backoff);
                continue;
            }
        };

        let Some(pid) = child.id() else {
            if let Some(tx) = init_pid_tx.take() {
                let _ = tx.send(None);
            }
            let _ = child.wait().await;
            tokio::select! {
                _ = &mut stop_rx => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff.saturating_mul(2)).min(max_backoff);
            continue;
        };

        // Keep child stdin open for the full lifetime of `lark-cli event consume`
        // (stdin EOF triggers immediate exit on unbounded event streams).
        let mut stdin_handle = child.stdin.take();
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        {
            let mut st = ctx.state.lock().await;
            if st.lark_event.generation != generation || st.is_paused_or_offline() || st.dry_run {
                drop(st);
                if let Some(tx) = init_pid_tx.take() {
                    let _ = tx.send(None);
                }
                graceful_stop_child(&mut child, &mut stdin_handle, pid).await;
                break;
            }
            let approval_req = st.approval_required();
            let sub = st.lark_event.subscriber_mut(kind);
            sub.pid = Some(pid);
            sub.connected = false;
            sub.started_at = Some(Instant::now());
            st.lark_event.refresh_aggregate_connected(approval_req);
        }
        if let Some(tx) = init_pid_tx.take() {
            let _ = tx.send(Some(pid));
        }

        let (ready_tx, ready_rx) = watch::channel::<Option<Instant>>(None);

        let err_ctx = ctx.clone();
        let err_task = tokio::spawn(async move {
            let Some(stderr) = stderr_pipe else {
                return;
            };
            let mut reader = BufReader::new(stderr);
            let mut marked_ready = false;
            loop {
                match read_bounded_line(&mut reader, MAX_STDERR_LINE_BYTES).await {
                    Ok(BoundedLine::Eof) => break,
                    Ok(BoundedLine::Line(line)) => {
                        if !marked_ready && line.to_ascii_lowercase().contains("[event] ready") {
                            marked_ready = true;
                            let _ = ready_tx.send(Some(Instant::now()));
                            let should_sync = {
                                let mut st = err_ctx.state.lock().await;
                                if st.lark_event.generation == generation
                                    && st.lark_event.subscriber_mut(kind).pid == Some(pid)
                                {
                                    let approval_req = st.approval_required();
                                    st.lark_event.subscriber_mut(kind).connected = true;
                                    st.lark_event.refresh_aggregate_connected(approval_req);
                                    true
                                } else {
                                    false
                                }
                            };
                            if should_sync {
                                let _ = sync_daemon_health(&err_ctx).await;
                            }
                        }
                    }
                    Ok(BoundedLine::Oversize { drained_to_newline }) => {
                        if !drained_to_newline && drain_until_newline(&mut reader).await.is_err() {
                            break;
                        }
                    }
                    Ok(BoundedLine::InvalidUtf8) => continue,
                    Err(_) => break,
                }
            }
        });

        let out_ctx = ctx.clone();
        let out_task = tokio::spawn(async move {
            let Some(stdout) = stdout_pipe else {
                return;
            };
            let mut reader = BufReader::new(stdout);
            loop {
                match read_bounded_line(&mut reader, MAX_EVENT_LINE_BYTES).await {
                    Ok(BoundedLine::Eof) => break,
                    Ok(BoundedLine::Line(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        handle_subscriber_event_line(&out_ctx, kind, trimmed).await;
                    }
                    Ok(BoundedLine::Oversize { drained_to_newline }) => {
                        tracing::warn!(
                            event_key = kind.event_key(),
                            "skipped oversized NDJSON event line (>256 KiB)"
                        );
                        if !drained_to_newline && drain_until_newline(&mut reader).await.is_err() {
                            break;
                        }
                    }
                    Ok(BoundedLine::InvalidUtf8) => {
                        tracing::warn!(
                            event_key = kind.event_key(),
                            "skipped non-UTF8 event line on stdout"
                        );
                    }
                    Err(_) => break,
                }
            }
        });

        let stopped = tokio::select! {
            _ = child.wait() => false,
            _ = &mut stop_rx => {
                graceful_stop_child(&mut child, &mut stdin_handle, pid).await;
                true
            }
        };

        drop(stdin_handle.take());
        finish_or_abort_task(out_task).await;
        finish_or_abort_task(err_task).await;

        let was_ready_at = *ready_rx.borrow();
        let stopping_now = stopped || stop_rx.try_recv().is_ok();

        let (still_active, should_sync) = {
            let mut st = ctx.state.lock().await;
            if st.lark_event.generation == generation {
                let sub = st.lark_event.subscriber_mut(kind);
                if sub.pid == Some(pid) {
                    sub.pid = None;
                    sub.connected = false;
                    sub.started_at = None;
                }
                let approval_req = st.approval_required();
                st.lark_event.refresh_aggregate_connected(approval_req);
                let active = !stopping_now && !st.is_paused_or_offline() && !st.dry_run;
                if active {
                    st.lark_event.last_reconnect_at = Local::now().to_rfc3339();
                }
                (active, true)
            } else {
                (false, false)
            }
        };

        if should_sync {
            let _ = sync_daemon_health(&ctx).await;
        }

        if !still_active {
            break;
        }

        // Reset exponential backoff once `[event] ready` was received AND the child
        // stayed alive cleanly for at least one base backoff window.
        if was_ready_at.is_some_and(|t| t.elapsed() >= base_backoff) {
            backoff = base_backoff;
        }

        tokio::select! {
            _ = &mut stop_rx => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff.saturating_mul(2)).min(max_backoff);
    }
}

async fn stop_supervisors_locked(state: &Arc<Mutex<DaemonState>>) {
    let supervisors = {
        let mut st = state.lock().await;
        st.lark_event.generation = st.lark_event.generation.saturating_add(1);
        st.lark_event.active_bin.clear();
        st.lark_event.clear_subscribers();
        std::mem::take(&mut st.lark_event.supervisors)
    };
    let mut joins = Vec::with_capacity(supervisors.len());
    for mut sup in supervisors {
        if let Some(tx) = sup.stop_tx.take() {
            let _ = tx.send(());
        }
        joins.push(sup.join);
    }
    for join in joins {
        let _ = join.await;
    }
}

/// Spawns all 3 `lark-cli event consume` supervisors using freshly read daemon state.
/// Caller MUST hold `ctx.supervisor_lock`.
async fn spawn_supervisors_locked(ctx: &DaemonContext) -> Option<u32> {
    let (generation, bin) = {
        let mut st = ctx.state.lock().await;
        if st.is_paused_or_offline() || st.dry_run {
            return None;
        }
        st.lark_event.generation = st.lark_event.generation.saturating_add(1);
        let gen = st.lark_event.generation;
        let bin = st.config.channels.integrations.lark_cli_bin.clone();
        st.lark_event.active_bin = bin.clone();
        st.lark_event.clear_subscribers();
        (gen, bin)
    };

    let mut supervisors = Vec::with_capacity(EventSubscriberKind::ALL.len());
    let mut init_rxs = Vec::with_capacity(EventSubscriberKind::ALL.len());

    for kind in EventSubscriberKind::ALL {
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (init_pid_tx, init_pid_rx) = oneshot::channel::<Option<u32>>();
        let loop_ctx = ctx.clone();
        let loop_bin = bin.clone();
        let join = tokio::spawn(async move {
            run_event_subscriber_loop(
                loop_ctx,
                kind,
                generation,
                loop_bin,
                stop_rx,
                Some(init_pid_tx),
            )
            .await;
        });
        supervisors.push(LarkEventSupervisor {
            stop_tx: Some(stop_tx),
            join,
        });
        init_rxs.push(init_pid_rx);
    }

    let mut cancelled = None;
    {
        let mut st = ctx.state.lock().await;
        if st.is_paused_or_offline() || st.dry_run || st.lark_event.generation != generation {
            cancelled = Some(supervisors);
        } else {
            st.lark_event.supervisors = supervisors;
        }
    }

    if let Some(sups) = cancelled {
        for mut sup in sups {
            if let Some(tx) = sup.stop_tx.take() {
                let _ = tx.send(());
            }
            let _ = sup.join.await;
        }
        return None;
    }

    let mut first_pid = None;
    for rx in init_rxs {
        if let Ok(Some(pid)) = rx.await {
            if first_pid.is_none() {
                first_pid = Some(pid);
            }
        }
    }

    let _ = sync_daemon_health(ctx).await;
    first_pid
}

enum RestartSupervisorResult {
    Paused,
    Offline,
    DryRun,
    Started(u32),
    FailedToSpawn,
}

async fn restart_lark_event_supervisor(ctx: &DaemonContext) -> RestartSupervisorResult {
    let _sup_guard = ctx.supervisor_lock.lock().await;
    {
        let mut st = ctx.state.lock().await;
        if st.paused {
            return RestartSupervisorResult::Paused;
        }
        if !st.network_online {
            return RestartSupervisorResult::Offline;
        }
        st.lark_event.last_reconnect_at = Local::now().to_rfc3339();
    }

    stop_supervisors_locked(&ctx.state).await;

    let (is_paused, is_offline, is_dry) = {
        let st = ctx.state.lock().await;
        (st.paused, !st.network_online, st.dry_run)
    };
    if is_paused {
        let _ = sync_daemon_health(ctx).await;
        return RestartSupervisorResult::Paused;
    }
    if is_offline {
        let _ = sync_daemon_health(ctx).await;
        return RestartSupervisorResult::Offline;
    }
    if is_dry {
        let _ = sync_daemon_health(ctx).await;
        return RestartSupervisorResult::DryRun;
    }

    if let Some(pid) = spawn_supervisors_locked(ctx).await {
        RestartSupervisorResult::Started(pid)
    } else {
        let _ = sync_daemon_health(ctx).await;
        RestartSupervisorResult::FailedToSpawn
    }
}

async fn stop_lark_event_supervisor(ctx: &DaemonContext) {
    let _sup_guard = ctx.supervisor_lock.lock().await;
    stop_supervisors_locked(&ctx.state).await;
}

async fn reconcile_lark_event_supervisor(ctx: &DaemonContext) {
    let _sup_guard = ctx.supervisor_lock.lock().await;
    let (should_run, needs_start) = {
        let st = ctx.state.lock().await;
        let should_run = !st.is_paused_or_offline() && !st.dry_run;
        let has_sups = !st.lark_event.supervisors.is_empty();
        let bin_changed = st.lark_event.active_bin != st.config.channels.integrations.lark_cli_bin;
        (should_run, should_run && (!has_sups || bin_changed))
    };
    if !should_run {
        stop_supervisors_locked(&ctx.state).await;
    } else if needs_start {
        stop_supervisors_locked(&ctx.state).await;
        let _ = spawn_supervisors_locked(ctx).await;
    }
}

fn de_null_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn de_null_string_or_num<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    })
}

fn non_empty_trimmed(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

fn parse_json_object_or_string(
    val: &serde_json::Value,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    match val {
        serde_json::Value::Object(m) => Some(m.clone()),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<serde_json::Value>(trimmed)
                .ok()
                .and_then(|v| match v {
                    serde_json::Value::Object(m) => Some(m),
                    _ => None,
                })
        }
        _ => None,
    }
}

fn map_str(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    match map.get(key)? {
        serde_json::Value::String(s) => non_empty_trimmed(s).map(str::to_owned),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn map_i64(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<i64> {
    match map.get(key)? {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn map_bool(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    match map.get(key) {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        }
        Some(serde_json::Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        _ => false,
    }
}

#[derive(Debug, Default, Deserialize)]
struct CardActionTriggerEvent {
    #[serde(default, deserialize_with = "de_null_string")]
    event_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    message_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    operator_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    token: String,
    #[serde(default, deserialize_with = "de_null_string")]
    #[allow(dead_code)]
    action_tag: String,
    #[serde(default, deserialize_with = "de_null_string")]
    action_name: String,
    #[serde(default)]
    action_value: serde_json::Value,
    #[serde(default, deserialize_with = "de_null_string")]
    option: String,
    #[serde(default, deserialize_with = "de_null_string")]
    input_value: String,
    #[serde(default)]
    form_value: serde_json::Value,
    #[serde(default, deserialize_with = "de_null_string")]
    #[allow(dead_code)]
    chat_id: String,
    #[serde(default, deserialize_with = "de_null_string_or_num")]
    timestamp: String,
}

#[derive(Debug, Default, Deserialize)]
struct ImMessageReceiveEvent {
    #[serde(default, deserialize_with = "de_null_string")]
    chat_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    chat_type: String,
    #[serde(default, deserialize_with = "de_null_string")]
    sender_type: String,
    #[serde(default, deserialize_with = "de_null_string")]
    sender_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    message_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    message_type: String,
    #[serde(default)]
    content: serde_json::Value,
    #[serde(default, deserialize_with = "de_null_string")]
    reply_to: String,
    #[serde(default, deserialize_with = "de_null_string")]
    parent_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    root_id: String,
}

#[derive(Debug, Default, Deserialize)]
struct ApprovalUser {
    #[serde(default, deserialize_with = "de_null_string")]
    open_id: String,
}

#[derive(Debug, Default, Deserialize)]
struct ApprovalStatusChangedEvent {
    #[serde(default, deserialize_with = "de_null_string")]
    event_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    approval_code: String,
    #[serde(default, deserialize_with = "de_null_string")]
    instance_code: String,
    #[serde(default, deserialize_with = "de_null_string")]
    status: String,
    #[serde(default, deserialize_with = "de_null_string_or_num")]
    operate_time: String,
    #[serde(default)]
    start_user: Option<ApprovalUser>,
}

#[derive(Debug, Clone)]
enum ParsedCardRoute {
    P0Item {
        operator_id: String,
        action: String,
        item_id: i64,
        dedup_key: String,
        callback_token: String,
        feishu_token: String,
        message_id: String,
    },
    ReplyDraft {
        operator_id: String,
        action: String,
        item_id: i64,
        dedup_key: String,
        callback_token: String,
        feishu_token: String,
        message_id: String,
        audience_bucket: String,
        ai_draft: String,
    },
    PersonaRuleConfirm {
        operator_id: String,
        action: String,
        rule_id: i64,
        dedup_key: String,
        callback_token: String,
        feishu_token: String,
        message_id: String,
    },
    VoiceConfirm {
        operator_id: String,
        voice_job_id: String,
        action: String,
        token: String,
        message_id: String,
    },
    InvoiceBatch {
        payload: CardCallbackPayload,
    },
    InvoiceClassify {
        payload: CardCallbackPayload,
    },
}

fn is_draft_invoice_action(action: &str) -> bool {
    matches!(
        action.trim(),
        "set_field"
            | "set_expense_type"
            | "set_expense_content"
            | "set_payment_method"
            | "set_offset_subkind"
            | "set_manual_amount"
            | "set_item_content"
            | "confirm_buyer_mismatch"
            | "confirm_manual_amount"
    )
}

fn card_is_interactive(card: &serde_json::Value) -> bool {
    match card {
        serde_json::Value::Object(map) => {
            if let Some(tag) = map.get("tag").and_then(|v| v.as_str()) {
                if matches!(tag, "button" | "select_static" | "input" | "form") {
                    return true;
                }
            }
            map.values().any(card_is_interactive)
        }
        serde_json::Value::Array(arr) => arr.iter().any(card_is_interactive),
        _ => false,
    }
}

fn parse_card_action_route(ev: &CardActionTriggerEvent) -> Option<ParsedCardRoute> {
    let av = parse_json_object_or_string(&ev.action_value)?;
    let form_map = parse_json_object_or_string(&ev.form_value);

    let kind = map_str(&av, "kind")
        .or_else(|| map_str(&av, "card_kind"))
        .unwrap_or_default();
    let action = map_str(&av, "action").unwrap_or_default();
    if kind.is_empty() && action.is_empty() {
        return None;
    }

    if kind == "p0_item"
        || matches!(
            action.as_str(),
            "p0_item_done" | "p0_item_snooze_2h" | "p0_item_dismiss"
        )
    {
        return Some(ParsedCardRoute::P0Item {
            operator_id: ev.operator_id.trim().to_owned(),
            action,
            item_id: map_i64(&av, "item_id").unwrap_or(0),
            dedup_key: map_str(&av, "dedup_key").unwrap_or_default(),
            callback_token: map_str(&av, "callback_token").unwrap_or_default(),
            feishu_token: ev.token.trim().to_owned(),
            message_id: ev.message_id.trim().to_owned(),
        });
    }

    if kind == "reply_draft"
        || matches!(
            action.as_str(),
            "draft_adopt" | "draft_delegate" | "draft_ignore"
        )
    {
        return Some(ParsedCardRoute::ReplyDraft {
            operator_id: ev.operator_id.trim().to_owned(),
            action,
            item_id: map_i64(&av, "item_id").unwrap_or(0),
            dedup_key: map_str(&av, "dedup_key").unwrap_or_default(),
            callback_token: map_str(&av, "callback_token").unwrap_or_default(),
            feishu_token: ev.token.trim().to_owned(),
            message_id: ev.message_id.trim().to_owned(),
            audience_bucket: map_str(&av, "audience_bucket").unwrap_or_default(),
            ai_draft: map_str(&av, "ai_draft").unwrap_or_default(),
        });
    }

    if kind == "persona_rule_confirm" || matches!(action.as_str(), "rule_confirm" | "rule_reject") {
        return Some(ParsedCardRoute::PersonaRuleConfirm {
            operator_id: ev.operator_id.trim().to_owned(),
            action,
            rule_id: map_i64(&av, "rule_id").unwrap_or(0),
            dedup_key: map_str(&av, "dedup_key").unwrap_or_default(),
            callback_token: map_str(&av, "callback_token").unwrap_or_default(),
            feishu_token: ev.token.trim().to_owned(),
            message_id: ev.message_id.trim().to_owned(),
        });
    }

    let voice_job_id = map_str(&av, "voice_job_id").unwrap_or_default();
    if kind == "voice_confirm" || action.starts_with("voice_") {
        return Some(ParsedCardRoute::VoiceConfirm {
            operator_id: ev.operator_id.trim().to_owned(),
            voice_job_id,
            action,
            token: ev.token.trim().to_owned(),
            message_id: ev.message_id.trim().to_owned(),
        });
    }

    let batch_id = map_str(&av, "batch_id").unwrap_or_default();
    let job_id = map_i64(&av, "job_id").unwrap_or(0);

    let is_batch = kind == "invoice_batch"
        || matches!(
            action.as_str(),
            "confirm_submit_batch"
                | "confirm_batch_submit"
                | "cancel_batch"
                | "cancel_batch_submit"
        );
    if is_batch {
        return Some(ParsedCardRoute::InvoiceBatch {
            payload: CardCallbackPayload {
                operator_open_id: ev.operator_id.trim().to_owned(),
                action,
                job_id: 0,
                batch_id,
                callback_token: ev.token.trim().to_owned(),
                open_message_id: ev.message_id.trim().to_owned(),
                event_id: ev.event_id.trim().to_owned(),
                ..CardCallbackPayload::default()
            },
        });
    }

    if kind == "invoice_classify" || job_id > 0 {
        let field =
            map_str(&av, "field").or_else(|| non_empty_trimmed(&ev.action_name).map(str::to_owned));
        let mut payload = CardCallbackPayload {
            operator_open_id: ev.operator_id.trim().to_owned(),
            action: action.clone(),
            job_id,
            batch_id,
            callback_token: ev.token.trim().to_owned(),
            open_message_id: ev.message_id.trim().to_owned(),
            reimburse_mode: map_str(&av, "reimburse_mode"),
            expense_type: map_str(&av, "expense_type"),
            expense_content: map_str(&av, "expense_content"),
            payment_method: map_str(&av, "payment_method"),
            offset_subkind: map_str(&av, "offset_subkind")
                .or_else(|| map_str(&av, "offset_folder")),
            manual_amount_cents: map_i64(&av, "manual_amount_cents"),
            item_content: map_str(&av, "item_content"),
            confirm_buyer_mismatch: map_bool(&av, "confirm_buyer_mismatch"),
            event_id: ev.event_id.trim().to_owned(),
            field: field.clone(),
            field_value: map_str(&av, "field_value"),
        };

        let selected_val = non_empty_trimmed(&ev.option)
            .or_else(|| non_empty_trimmed(&ev.input_value))
            .map(str::to_owned)
            .or_else(|| {
                let fname = field.as_deref()?;
                form_map.as_ref().and_then(|fm| map_str(fm, fname))
            })
            .or_else(|| payload.field_value.clone())
            .or_else(|| map_str(&av, "value"));

        if let Some(fm) = form_map.as_ref() {
            if payload.expense_type.is_none() {
                payload.expense_type = map_str(fm, "expense_type");
            }
            if payload.expense_content.is_none() {
                payload.expense_content = map_str(fm, "expense_content");
            }
            if payload.payment_method.is_none() {
                payload.payment_method = map_str(fm, "payment_method");
            }
            if payload.offset_subkind.is_none() {
                payload.offset_subkind =
                    map_str(fm, "offset_subkind").or_else(|| map_str(fm, "offset_folder"));
            }
            if payload.item_content.is_none() {
                payload.item_content = map_str(fm, "item_content");
            }
        }

        if action == "set_field" {
            if let (Some(fname), Some(val)) = (field.as_deref(), selected_val.as_deref()) {
                match fname {
                    "expense_type" => payload.expense_type = Some(val.to_owned()),
                    "expense_content" => payload.expense_content = Some(val.to_owned()),
                    "payment_method" => payload.payment_method = Some(val.to_owned()),
                    "offset_folder" | "offset_subkind" => {
                        payload.offset_subkind = Some(val.to_owned())
                    }
                    "item_content" => payload.item_content = Some(val.to_owned()),
                    _ => {}
                }
                payload.field = Some(fname.to_owned());
                payload.field_value = Some(val.to_owned());
            }
        } else if payload.field_value.is_none() && selected_val.is_some() {
            payload.field_value = selected_val;
        }

        return Some(ParsedCardRoute::InvoiceClassify { payload });
    }

    None
}

fn extract_im_message_text(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.starts_with('{') {
                if let Ok(serde_json::Value::Object(obj)) =
                    serde_json::from_str::<serde_json::Value>(trimmed)
                {
                    if let Some(txt) = obj.get("text").and_then(|v| v.as_str()) {
                        return non_empty_trimmed(txt).map(str::to_owned);
                    }
                }
            }
            Some(trimmed.to_owned())
        }
        serde_json::Value::Object(obj) => obj
            .get("text")
            .and_then(|v| v.as_str())
            .and_then(non_empty_trimmed)
            .map(str::to_owned),
        _ => None,
    }
}

fn build_status_card_2_0(template: &str, title: &str, markdown_body: &str) -> serde_json::Value {
    serde_json::json!({
        "schema": "2.0",
        "config": {
            "update_multi": true
        },
        "header": {
            "template": template,
            "title": {
                "tag": "plain_text",
                "content": title
            }
        },
        "body": {
            "elements": [{
                "tag": "markdown",
                "content": markdown_body
            }]
        }
    })
}

async fn send_ack_card(
    config: &Config,
    token: &str,
    open_message_id: &str,
    patch_via_open_message_id: bool,
    card_json: &serde_json::Value,
) {
    let tok = token.trim();
    let msg_id = open_message_id.trim();
    if !patch_via_open_message_id && !tok.is_empty() {
        if let Err(err) = update_card_via_token(config, tok, card_json).await {
            tracing::warn!(
                error = %redact(&err.to_string()).text,
                "update_card_via_token failed during ACK"
            );
            if !msg_id.is_empty() {
                let _ = patch_feishu_card(config, msg_id, card_json).await;
            }
        }
    } else if !msg_id.is_empty() {
        if let Err(err) = patch_feishu_card(config, msg_id, card_json).await {
            tracing::warn!(
                error = %redact(&err.to_string()).text,
                "patch_feishu_card failed during ACK"
            );
        }
    }
}

async fn send_final_card(
    config: &Config,
    token: &str,
    open_message_id: &str,
    card_json: &serde_json::Value,
) {
    let msg_id = open_message_id.trim();
    let tok = token.trim();
    if !msg_id.is_empty() {
        if let Err(err) = patch_feishu_card(config, msg_id, card_json).await {
            tracing::warn!(
                error = %redact(&err.to_string()).text,
                "patch_feishu_card failed during final card update"
            );
            if !tok.is_empty() {
                let _ = update_card_via_token(config, tok, card_json).await;
            }
        }
    } else if !tok.is_empty() {
        if let Err(err) = update_card_via_token(config, tok, card_json).await {
            tracing::warn!(
                error = %redact(&err.to_string()).text,
                "update_card_via_token failed during final card update"
            );
        }
    }
}

#[cfg(test)]
fn validate_pending_voice_job_ready(
    assistant_home: &Path,
    voice_job_id: &str,
    open_message_id: &str,
) -> bool {
    validate_pending_voice_job_ready_with_pool(None, assistant_home, voice_job_id, open_message_id)
}

fn validate_pending_voice_job_ready_with_pool(
    store_pool: Option<&DaemonStorePool>,
    assistant_home: &Path,
    voice_job_id: &str,
    open_message_id: &str,
) -> bool {
    let incoming_msg = open_message_id.trim();
    if incoming_msg.is_empty() || !is_safe_voice_job_id(voice_job_id) {
        return false;
    }
    let pending_dir = assistant_home.join("voice_pending");
    let job_path = pending_dir.join(format!("{voice_job_id}.json"));
    let Ok(pending_dir_canon) = fs::canonicalize(&pending_dir) else {
        return false;
    };
    let Ok(job_path_canon) = fs::canonicalize(&job_path) else {
        return false;
    };
    if !job_path_canon.starts_with(&pending_dir_canon) || !job_path_canon.is_file() {
        return false;
    }
    let Ok(raw) = fs::read(&job_path_canon) else {
        return false;
    };
    let Ok(job) = serde_json::from_slice::<PendingVoiceJob>(&raw) else {
        return false;
    };
    if job.voice_job_id != voice_job_id || job.status != "pending_confirm" {
        return false;
    }
    let expected_msg = job.card_message_id.trim();
    if !expected_msg.is_empty() {
        return incoming_msg == expected_msg;
    }
    // Lazily hydrate quiet-hours deferred voice cards from authoritative `notifications`.
    let db_path = assistant_home.join("assistant.db");
    if !db_path.is_file() {
        return false;
    }
    let hydrated_msg = if let Some(pool) = store_pool {
        let mut store = match pool.checkout_for_home(assistant_home) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let lookup = lookup_sent_voice_card_message_id(&store, voice_job_id);
        store.note_result(&lookup);
        match lookup {
            Ok(Some(msg)) => msg,
            _ => return false,
        }
    } else {
        let store = match Store::open_runtime(&db_path) {
            Ok(s) => s,
            Err(_) => {
                mark_db_integrity_failed(assistant_home);
                return false;
            }
        };
        match lookup_sent_voice_card_message_id(&store, voice_job_id) {
            Ok(Some(msg)) => msg,
            _ => return false,
        }
    };
    let dedup_key = format!("voice-confirm-{voice_job_id}");
    let _ = bind_deferred_voice_card_message_id(assistant_home, &dedup_key, &hydrated_msg);
    incoming_msg == hydrated_msg
}

fn probe_db_integrity_if_exists(assistant_home: &Path) -> bool {
    let db_path = assistant_home.join("assistant.db");
    if !db_path.exists() {
        // Cold start before DB creation: avoid false db_integrity_ok=false alarms.
        return true;
    }
    Store::open(&db_path)
        .ok()
        .and_then(|s| s.check_integrity().ok())
        .is_some_and(|i| i.sqlite_integrity_ok && i.fts_integrity_ok && i.counts_match)
}

fn mark_db_integrity_failed(assistant_home: &Path) {
    let now_rfc = Local::now().to_rfc3339();
    let _ = update_health_locked(assistant_home, |health| {
        health.updated_at = now_rfc;
        health.checks.db_integrity_ok = false;
    });
}

async fn open_event_stores_pooled(
    store_pool: &DaemonStorePool,
    home: &Path,
) -> Result<(PooledStore, PooledArcStore), CoreError> {
    let pool = store_pool.clone();
    let home_owned = home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let op_store = pool.checkout_for_home(&home_owned)?;
        let ctx_store = pool.take_arc_for_home(&home_owned)?;
        Ok((op_store, ctx_store))
    })
    .await
    .map_err(|e| CoreError::Internal(format!("open event stores task failed: {e}")))?
}

fn task_dry_run_enabled(config: &Config, task_id: TaskId) -> bool {
    config.global.dry_run
        || config
            .tasks
            .get(task_id.as_str())
            .is_some_and(|t| t.dry_run)
}

fn parse_card_item_id_from_dedup_key(dedup_key: &str) -> Option<i64> {
    let rest = dedup_key
        .strip_prefix("reply-draft-item-")
        .or_else(|| dedup_key.strip_prefix("p0-item-"))
        .or_else(|| dedup_key.strip_prefix("p0-snooze-"))?;
    let id_part = rest.split('-').next()?;
    let id = id_part.parse::<i64>().ok()?;
    (id > 0).then_some(id)
}

#[derive(Debug, Clone, PartialEq)]
struct CapturedDmCardReply {
    item_id: i64,
    is_reply_draft: bool,
    audience_bucket: String,
    edit_distance_ratio: f64,
}

fn capture_dm_card_reply(
    ctx: &TaskContext,
    store: &mut Store,
    msg_id: &str,
    parent_message_id: &str,
    reply_text: &str,
    now_rfc: &str,
) -> Result<Option<CapturedDmCardReply>, CoreError> {
    let reply_clean = redact(reply_text.trim()).text;
    if reply_clean.trim().is_empty() {
        return Ok(None);
    }
    let Some(notif) = store.find_notification_by_open_message_id(parent_message_id)? else {
        return Ok(None);
    };
    let is_reply_draft = notif.dedup_key.starts_with("reply-draft-item-");
    let is_p0 =
        notif.dedup_key.starts_with("p0-item-") || notif.dedup_key.starts_with("p0-snooze-");
    if !is_reply_draft && !is_p0 {
        return Ok(None);
    }
    let Some(item_id) = parse_card_item_id_from_dedup_key(&notif.dedup_key) else {
        return Ok(None);
    };
    let Some(item) = store.get_item_by_id(item_id)? else {
        return Ok(None);
    };
    let entities = persona_learner::load_entities_json(&ctx.assistant_home);
    let Some(audience_bucket) =
        persona_learner::classify_item_audience_bucket(&ctx.config, entities.as_ref(), &item)
    else {
        tracing::debug!(
            item_id = item.id,
            channel = %item.channel,
            "skipping behavior episode capture for DM reply: privacy-excluded or unclassifiable"
        );
        return Ok(None);
    };
    let ai_draft = if is_reply_draft {
        notif.body_summary.clone()
    } else {
        String::new()
    };
    let edit_distance_ratio = if is_reply_draft {
        persona_learner::normalized_edit_distance(&ai_draft, &reply_clean)
    } else {
        0.0
    };
    let ep = NewBehaviorEpisode {
        item_id: Some(item.id),
        channel: item.channel.clone(),
        chat_id: item.chat_id.clone(),
        audience_bucket: audience_bucket.to_owned(),
        topic_bucket: item.kind.clone(),
        context_summary: format!("{} {}", item.title, item.summary),
        ai_draft,
        user_action: "reply".into(),
        user_reply: reply_clean.clone(),
        delegate_to: String::new(),
        outcome: "resolved".into(),
        edit_distance_ratio,
        provenance: "user_direct".into(),
        source_ref: item.source_ref.clone(),
        dedup_key: format!("dm-reply:{msg_id}"),
        created_at: now_rfc.to_owned(),
        updated_at: now_rfc.to_owned(),
    };
    let _ = store.insert_behavior_episode(&ep)?;

    let existing_note = item.resolution_note.trim();
    if !existing_note.contains(reply_clean.trim()) {
        let merged = if existing_note.is_empty() {
            reply_clean
        } else {
            format!("{existing_note}\n{reply_clean}")
        };
        let _ = store.update_item_status_and_note(item.id, None, Some(&merged), None, now_rfc)?;
    }
    Ok(Some(CapturedDmCardReply {
        item_id: item.id,
        is_reply_draft,
        audience_bucket: audience_bucket.to_owned(),
        edit_distance_ratio,
    }))
}

async fn execute_card_route(
    home: PathBuf,
    config: Config,
    llm: Option<Arc<LlmClient>>,
    store_pool: DaemonStorePool,
    route: ParsedCardRoute,
) {
    let cfg_arc = Arc::new(config);
    match route {
        ParsedCardRoute::P0Item {
            operator_id,
            action,
            item_id,
            dedup_key,
            callback_token,
            feishu_token,
            message_id,
        } => {
            if task_dry_run_enabled(&cfg_arc, TaskId::JobDigestAndHealth) {
                return;
            }
            let expected_uid = cfg_arc.channels.feishu.user_open_id.trim();
            if expected_uid.is_empty() || operator_id.trim() != expected_uid {
                tracing::warn!("rejected unauthorized p0_item card callback");
                return;
            }
            if !matches!(
                action.as_str(),
                "p0_item_done" | "p0_item_snooze_2h" | "p0_item_dismiss"
            ) || item_id <= 0
                || dedup_key.trim().is_empty()
                || callback_token.trim().is_empty()
                || message_id.trim().is_empty()
            {
                tracing::warn!(
                    action = %redact(&action).text,
                    item_id = item_id,
                    "rejected invalid p0_item card callback payload"
                );
                return;
            }

            let mut store = match store_pool.checkout_async(&home).await {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "failed to open store for p0_item callback"
                    );
                    return;
                }
            };

            let now = Local::now();
            let now_rfc = now.to_rfc3339();
            let (new_status, snooze_rfc, snooze_hm) = match action.as_str() {
                "p0_item_done" => ("done", String::new(), String::new()),
                "p0_item_snooze_2h" => {
                    let snooze_until = now + chrono::Duration::hours(2);
                    (
                        "open",
                        snooze_until.to_rfc3339(),
                        snooze_until.format("%H:%M").to_string(),
                    )
                }
                _ => ("ignored", String::new(), String::new()),
            };

            let item = match store.apply_p0_item_card_action(
                &dedup_key,
                &callback_token,
                &message_id,
                item_id,
                new_status,
                &snooze_rfc,
                &now_rfc,
            ) {
                Ok(Some(updated)) => updated,
                Ok(None) => {
                    tracing::warn!(
                        dedup_key = %redact(&dedup_key).text,
                        item_id = item_id,
                        "rejected p0_item callback: invalid/expired/replayed/mismatched token or missing item"
                    );
                    return;
                }
                Err(err) => {
                    if matches!(err, CoreError::Db(_)) {
                        store.mark_poisoned();
                        mark_db_integrity_failed(&home);
                    }
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "failed to apply p0_item card callback transaction"
                    );
                    return;
                }
            };

            let final_card = match action.as_str() {
                "p0_item_done" => build_status_card_2_0(
                    "green",
                    "✅ 已标记处理完成",
                    &format!(
                        "事项 `#{}`（{}）已标记为已完成。",
                        item.id,
                        redact(&item.title).text
                    ),
                ),
                "p0_item_snooze_2h" => build_status_card_2_0(
                    "blue",
                    "⏰ 已暂缓 2 小时",
                    &format!(
                        "事项 `#{}`（{}）已暂缓至 {} 后提醒。",
                        item.id,
                        redact(&item.title).text,
                        snooze_hm
                    ),
                ),
                _ => build_status_card_2_0(
                    "grey",
                    "🙈 已忽略此事项",
                    &format!(
                        "事项 `#{}`（{}）已标记为忽略。",
                        item.id,
                        redact(&item.title).text
                    ),
                ),
            };

            send_final_card(&cfg_arc, &feishu_token, &message_id, &final_card).await;
        }
        ParsedCardRoute::ReplyDraft {
            operator_id,
            action,
            item_id,
            dedup_key,
            callback_token,
            feishu_token,
            message_id,
            audience_bucket,
            ai_draft,
        } => {
            if task_dry_run_enabled(&cfg_arc, TaskId::JobDigestAndHealth) {
                return;
            }
            let expected_uid = cfg_arc.channels.feishu.user_open_id.trim();
            if expected_uid.is_empty() || operator_id.trim() != expected_uid {
                tracing::warn!("rejected unauthorized reply_draft card callback");
                return;
            }
            if !matches!(
                action.as_str(),
                "draft_adopt" | "draft_delegate" | "draft_ignore"
            ) || item_id <= 0
                || dedup_key.trim().is_empty()
                || callback_token.trim().is_empty()
                || message_id.trim().is_empty()
            {
                tracing::warn!(
                    action = %redact(&action).text,
                    item_id = item_id,
                    "rejected invalid reply_draft card callback payload"
                );
                return;
            }

            let mut store = match store_pool.checkout_async(&home).await {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "failed to open store for reply_draft callback"
                    );
                    return;
                }
            };
            let item = match store.get_item_by_id(item_id) {
                Ok(Some(it)) => it,
                Ok(None) => {
                    tracing::warn!(item_id = item_id, "reply_draft callback item not found");
                    return;
                }
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "failed to query item for reply_draft callback"
                    );
                    return;
                }
            };
            let draft_text = if !ai_draft.trim().is_empty() {
                redact(ai_draft.trim()).text
            } else {
                store
                    .find_notification_by_open_message_id(&message_id)
                    .ok()
                    .flatten()
                    .map(|n| redact(n.body_summary.trim()).text)
                    .unwrap_or_default()
            };
            let valid_bucket = if AUDIENCE_BUCKETS.contains(&audience_bucket.trim()) {
                audience_bucket.trim()
            } else {
                let entities = persona_learner::load_entities_json(&home);
                let Some(classified) = persona_learner::classify_item_audience_bucket(
                    &cfg_arc,
                    entities.as_ref(),
                    &item,
                ) else {
                    tracing::warn!(
                        item_id = item.id,
                        provided_bucket = %redact(&audience_bucket).text,
                        "rejected reply_draft callback: invalid/missing audience_bucket and item failed classification"
                    );
                    return;
                };
                classified
            };
            let (user_action, outcome, user_reply) = match action.as_str() {
                "draft_adopt" => ("reply", "resolved", draft_text.clone()),
                "draft_delegate" => ("delegate", "follow_up", String::new()),
                _ => ("ignore", "resolved", String::new()),
            };
            let now_rfc = Local::now().to_rfc3339();
            let ep = NewBehaviorEpisode {
                item_id: Some(item.id),
                channel: item.channel.clone(),
                chat_id: item.chat_id.clone(),
                audience_bucket: valid_bucket.to_owned(),
                topic_bucket: item.kind.clone(),
                context_summary: format!("{} {}", item.title, item.summary),
                ai_draft: draft_text,
                user_action: user_action.into(),
                user_reply,
                delegate_to: String::new(),
                outcome: outcome.into(),
                edit_distance_ratio: 0.0,
                provenance: "user_direct".into(),
                source_ref: item.source_ref.clone(),
                dedup_key: format!("card-draft:{dedup_key}:{action}"),
                created_at: now_rfc.clone(),
                updated_at: now_rfc.clone(),
            };
            match store.apply_reply_draft_card_action(
                &dedup_key,
                &callback_token,
                &message_id,
                item_id,
                &action,
                &ep,
                &now_rfc,
            ) {
                Ok(Some(_ep_id)) => {}
                Ok(None) => {
                    tracing::warn!(
                        dedup_key = %redact(&dedup_key).text,
                        item_id = item_id,
                        "rejected reply_draft callback: invalid/expired/replayed token"
                    );
                    return;
                }
                Err(err) => {
                    if matches!(err, CoreError::Db(_)) {
                        mark_db_integrity_failed(&home);
                    }
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "failed to apply reply_draft card callback"
                    );
                    return;
                }
            }

            let final_card = match action.as_str() {
                "draft_adopt" => build_status_card_2_0(
                    "green",
                    "✅ 已采纳回复草稿",
                    &format!(
                        "事项 `#{}`（{}）已记录采纳并标记完成。",
                        item.id,
                        redact(&item.title).text
                    ),
                ),
                "draft_delegate" => build_status_card_2_0(
                    "blue",
                    "➡️ 已标记委派跟进",
                    &format!(
                        "事项 `#{}`（{}）已记录委派偏好。",
                        item.id,
                        redact(&item.title).text
                    ),
                ),
                _ => build_status_card_2_0(
                    "grey",
                    "🙈 已忽略此草稿",
                    &format!(
                        "事项 `#{}`（{}）已记录忽略并关闭。",
                        item.id,
                        redact(&item.title).text
                    ),
                ),
            };
            send_final_card(&cfg_arc, &feishu_token, &message_id, &final_card).await;
        }
        ParsedCardRoute::PersonaRuleConfirm {
            operator_id,
            action,
            rule_id,
            dedup_key,
            callback_token,
            feishu_token,
            message_id,
        } => {
            if task_dry_run_enabled(&cfg_arc, TaskId::JobDigestAndHealth) {
                return;
            }
            let expected_uid = cfg_arc.channels.feishu.user_open_id.trim();
            if expected_uid.is_empty() || operator_id.trim() != expected_uid {
                tracing::warn!("rejected unauthorized persona_rule_confirm card callback");
                return;
            }
            let new_status = match action.as_str() {
                "rule_confirm" => "confirmed",
                "rule_reject" => "rejected",
                _ => {
                    tracing::warn!(
                        action = %redact(&action).text,
                        "rejected invalid persona_rule_confirm action"
                    );
                    return;
                }
            };
            if rule_id <= 0
                || dedup_key.trim().is_empty()
                || callback_token.trim().is_empty()
                || message_id.trim().is_empty()
            {
                tracing::warn!(
                    rule_id = rule_id,
                    "rejected invalid persona_rule_confirm card callback payload"
                );
                return;
            }
            let mut store = match store_pool.checkout_async(&home).await {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "failed to open store for persona_rule_confirm callback"
                    );
                    return;
                }
            };
            let now_rfc = Local::now().to_rfc3339();
            let rule = match store.apply_persona_rule_card_action(
                &dedup_key,
                &callback_token,
                &message_id,
                rule_id,
                new_status,
                &now_rfc,
            ) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    tracing::warn!(
                        dedup_key = %redact(&dedup_key).text,
                        rule_id = rule_id,
                        "rejected persona_rule_confirm callback: invalid/expired/replayed token"
                    );
                    return;
                }
                Err(err) => {
                    if matches!(err, CoreError::Db(_)) {
                        store.mark_poisoned();
                        mark_db_integrity_failed(&home);
                    }
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "failed to apply persona_rule_confirm card callback"
                    );
                    return;
                }
            };
            if let Err(err) = persona_learner::export_local_persona_files(&home, &store, &now_rfc) {
                tracing::warn!(
                    error = %redact(&err.to_string()).text,
                    "export_local_persona_files failed after persona_rule_confirm"
                );
            }
            let final_card = if new_status == "confirmed" {
                build_status_card_2_0(
                    "green",
                    "✅ 分身规则已确认",
                    &format!(
                        "规则 `#{}`（{}）已生效：{}",
                        rule.id,
                        rule.audience_bucket,
                        redact(&rule.rule_text).text
                    ),
                )
            } else {
                build_status_card_2_0(
                    "grey",
                    "🚫 分身规则已拒绝",
                    &format!(
                        "规则 `#{}`（{}）已标记拒绝。",
                        rule.id, rule.audience_bucket
                    ),
                )
            };
            send_final_card(&cfg_arc, &feishu_token, &message_id, &final_card).await;
        }
        ParsedCardRoute::VoiceConfirm {
            operator_id,
            voice_job_id,
            action,
            token,
            message_id,
        } => {
            if task_dry_run_enabled(&cfg_arc, TaskId::PipelineVoice) {
                return;
            }
            let expected_uid = cfg_arc.channels.feishu.user_open_id.trim();
            if expected_uid.is_empty() || operator_id.trim() != expected_uid {
                tracing::warn!("rejected unauthorized voice_confirm card callback");
                return;
            }
            if !matches!(
                action.as_str(),
                "voice_commit_items" | "voice_daily_only" | "voice_discard"
            ) {
                tracing::warn!(action = %redact(&action).text, "rejected unknown voice card action");
                return;
            }
            let pool_for_voice = store_pool.clone();
            let home_for_voice = home.clone();
            let job_for_voice = voice_job_id.clone();
            let msg_for_voice = message_id.clone();
            let voice_ready = tokio::task::spawn_blocking(move || {
                validate_pending_voice_job_ready_with_pool(
                    Some(&pool_for_voice),
                    &home_for_voice,
                    &job_for_voice,
                    &msg_for_voice,
                )
            })
            .await
            .unwrap_or(false);
            if !voice_ready {
                tracing::warn!(
                    voice_job_id = %redact(&voice_job_id).text,
                    "voice_confirm callback skipped: job missing, bound mismatch, or already processed"
                );
                let job_missing = is_safe_voice_job_id(&voice_job_id)
                    && !home
                        .join("voice_pending")
                        .join(format!("{voice_job_id}.json"))
                        .exists();
                if job_missing && !message_id.trim().is_empty() {
                    let stale_card = build_status_card_2_0(
                        "grey",
                        "已清理 / 无需操作",
                        &format!("录音任务 `#{}` 已清理或不存在，无需再操作。", voice_job_id),
                    );
                    send_ack_card(
                        &cfg_arc,
                        &token,
                        &message_id,
                        token.trim().is_empty(),
                        &stale_card,
                    )
                    .await;
                }
                return;
            }

            let ack_card = build_status_card_2_0(
                "blue",
                "处理中",
                &format!(
                    "录音任务 `#{}` 操作 `{}` 已接收，正在落盘处理…",
                    voice_job_id, action
                ),
            );
            send_ack_card(
                &cfg_arc,
                &token,
                &message_id,
                token.trim().is_empty(),
                &ack_card,
            )
            .await;

            let (mut op_store, ctx_store_guard) =
                match open_event_stores_pooled(&store_pool, &home).await {
                    Ok(pair) => pair,
                    Err(err) => {
                        let err_card = build_status_card_2_0(
                            "red",
                            "语音确认失败",
                            &format!("数据库打开失败：{}", redact(&err.to_string()).text),
                        );
                        send_final_card(&cfg_arc, &token, &message_id, &err_card).await;
                        return;
                    }
                };
            let ctx_store = ctx_store_guard.arc();
            let task_ctx = TaskContext {
                assistant_home: home,
                config: Arc::clone(&cfg_arc),
                store: ctx_store,
                llm,
                notifier: Arc::new(NotifyDispatcher::new()),
                dry_run: false,
                force_digest: false,
                now: Local::now(),
            };
            let res = handle_voice_card_callback(
                &task_ctx,
                &mut op_store,
                &operator_id,
                &voice_job_id,
                &action,
                non_empty_trimmed(&message_id),
            )
            .await;
            let final_card = match res {
                Ok(outcome) => match outcome.action.as_str() {
                    "voice_commit_items" => build_status_card_2_0(
                        "green",
                        "✅ 已写入当前事项",
                        &format!(
                            "录音任务 `#{}` 已写入当前事项与板块（新增事项 {} 条，承诺 {} 条）。",
                            outcome.voice_job_id, outcome.inserted_items, outcome.inserted_promises
                        ),
                    ),
                    "voice_daily_only" => build_status_card_2_0(
                        "turquoise",
                        "✅ 仅存入今日日报素材",
                        &format!("录音任务 `#{}` 已存入今日日报素材。", outcome.voice_job_id),
                    ),
                    _ => build_status_card_2_0(
                        "grey",
                        "已丢弃",
                        &format!("录音任务 `#{}` 已标记丢弃。", outcome.voice_job_id),
                    ),
                },
                Err(err) => build_status_card_2_0(
                    "red",
                    "⚠️ 语音确认失败",
                    &format!(
                        "录音任务 `#{}` 处理失败：{}",
                        voice_job_id,
                        redact(&err.to_string()).text
                    ),
                ),
            };
            send_final_card(&cfg_arc, &token, &message_id, &final_card).await;
        }
        ParsedCardRoute::InvoiceBatch { payload } => {
            if task_dry_run_enabled(&cfg_arc, TaskId::PipelineInvoice) {
                return;
            }
            let (mut op_store, ctx_store_guard) =
                match open_event_stores_pooled(&store_pool, &home).await {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(
                            error = %redact(&err.to_string()).text,
                            "failed to open store for invoice_batch callback"
                        );
                        return;
                    }
                };
            let ctx_store = ctx_store_guard.arc();
            let ack = match ack_card_callback(&mut op_store, &cfg_arc, &payload, Local::now()) {
                Ok(a) => a,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "rejected invoice_batch card callback"
                    );
                    if matches!(err, CoreError::NotFound(_)) {
                        let stale_card = build_status_card_2_0(
                            "grey",
                            "已清理 / 无需操作",
                            &format!(
                                "报销批次 `{}` 已清理或不存在，无需再操作。",
                                payload.batch_id
                            ),
                        );
                        send_ack_card(
                            &cfg_arc,
                            &payload.callback_token,
                            &payload.open_message_id,
                            payload.callback_token.trim().is_empty(),
                            &stale_card,
                        )
                        .await;
                    }
                    return;
                }
            };
            if let Some(ack_card) = ack.updated_card.get("card") {
                send_ack_card(
                    &cfg_arc,
                    &payload.callback_token,
                    &payload.open_message_id,
                    ack.patch_via_open_message_id,
                    ack_card,
                )
                .await;
            }

            let task_ctx = TaskContext {
                assistant_home: home,
                config: Arc::clone(&cfg_arc),
                store: ctx_store,
                llm,
                notifier: Arc::new(NotifyDispatcher::new()),
                dry_run: false,
                force_digest: false,
                now: Local::now(),
            };
            let final_card = match handle_batch_card_callback(&task_ctx, &mut op_store, &payload)
                .await
            {
                Ok(BatchCardOutcome::Submitted { batch_id, status }) => match status {
                    BatchSubmitStatus::Submitted { instance_code } => build_status_card_2_0(
                        "green",
                        "✅ 已提交审批",
                        &format!(
                            "批次 `{batch_id}` 已提交飞书报销审批，审批单号：`{instance_code}`。"
                        ),
                    ),
                    BatchSubmitStatus::PendingSubmitUncertain { reason } => build_status_card_2_0(
                        "orange",
                        "⚠️ 状态不确定待核单",
                        &format!(
                            "批次 `{batch_id}` 提交结果不确定（已锁定防止重复提单）：{}",
                            redact(&reason).text
                        ),
                    ),
                    BatchSubmitStatus::DryRunPreview => build_status_card_2_0(
                        "blue",
                        "Dry-Run 预览",
                        &format!("批次 `{batch_id}` 处于 Dry-Run 模式，未实际提交审批。"),
                    ),
                },
                Ok(BatchCardOutcome::Cancelled { batch_id }) => build_status_card_2_0(
                    "grey",
                    "已取消",
                    &format!("批次 `{batch_id}` 本次提单已取消。"),
                ),
                Err(err) => build_status_card_2_0(
                    "red",
                    "⚠️ 批次处理失败",
                    &format!(
                        "批次 `{}` 处理失败：{}",
                        payload.batch_id,
                        redact(&err.to_string()).text
                    ),
                ),
            };
            send_final_card(
                &cfg_arc,
                &payload.callback_token,
                &payload.open_message_id,
                &final_card,
            )
            .await;
        }
        ParsedCardRoute::InvoiceClassify { payload } => {
            if task_dry_run_enabled(&cfg_arc, TaskId::PipelineInvoice) {
                return;
            }
            let (mut op_store, ctx_store_guard) =
                match open_event_stores_pooled(&store_pool, &home).await {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(
                            error = %redact(&err.to_string()).text,
                            "failed to open store for invoice_classify callback"
                        );
                        return;
                    }
                };
            let ctx_store = ctx_store_guard.arc();
            let ack = match ack_card_callback(&mut op_store, &cfg_arc, &payload, Local::now()) {
                Ok(a) => a,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "rejected invoice_classify card callback"
                    );
                    if matches!(err, CoreError::NotFound(_)) {
                        let stale_card = build_status_card_2_0(
                            "grey",
                            "已清理 / 无需操作",
                            &format!(
                                "发票任务 `#{}` 已清理或不存在，无需再操作。",
                                payload.job_id
                            ),
                        );
                        send_ack_card(
                            &cfg_arc,
                            &payload.callback_token,
                            &payload.open_message_id,
                            payload.callback_token.trim().is_empty(),
                            &stale_card,
                        )
                        .await;
                    }
                    return;
                }
            };

            let is_draft = is_draft_invoice_action(&payload.action);
            if let Some(ack_card) = ack.updated_card.get("card") {
                // For draft updates (`set_field`, etc.), NEVER replace the interactive card
                // with a terminal buttonless card. Only send `ack_card` if it preserves
                // interactive controls (dropdowns/buttons).
                if !is_draft || card_is_interactive(ack_card) {
                    send_ack_card(
                        &cfg_arc,
                        &payload.callback_token,
                        &payload.open_message_id,
                        ack.patch_via_open_message_id,
                        ack_card,
                    )
                    .await;
                }
            }

            let task_ctx = TaskContext {
                assistant_home: home,
                config: Arc::clone(&cfg_arc),
                store: ctx_store,
                llm,
                notifier: Arc::new(NotifyDispatcher::new()),
                dry_run: false,
                force_digest: false,
                now: Local::now(),
            };
            let res = apply_card_classification(&task_ctx, &mut op_store, &payload).await;
            if is_draft {
                if let Err(err) = res {
                    tracing::warn!(
                        job_id = payload.job_id,
                        error = %redact(&err.to_string()).text,
                        "invoice draft field update failed"
                    );
                }
                return;
            }

            let final_card = match res {
                Ok(job) => {
                    if job.status == "ignored" {
                        build_status_card_2_0(
                            "grey",
                            "✅ 已归类到非报销归档",
                            &format!(
                                "任务 `#{}` 已归类到 `{}`（非报销归档）。",
                                job.id, job.target_folder
                            ),
                        )
                    } else if job.excel_writeback_status == "deferred_locked"
                        || job.status == "classified_pending"
                    {
                        build_status_card_2_0(
                            "orange",
                            "⚠️ 台账被占用已延迟写回",
                            &format!(
                                "任务 `#{}` 已归类到 `{}`，Excel 台账当前被占用，已登记延迟自动写回。",
                                job.id, job.target_folder
                            ),
                        )
                    } else {
                        build_status_card_2_0(
                            "green",
                            "✅ 已归类并写入台账",
                            &format!(
                                "任务 `#{}` 已归类到 `{}` 并写入台账。",
                                job.id, job.target_folder
                            ),
                        )
                    }
                }
                Err(err) => build_status_card_2_0(
                    "red",
                    "⚠️ 归类失败",
                    &format!(
                        "任务 `#{}` 归类失败：{}",
                        payload.job_id,
                        redact(&err.to_string()).text
                    ),
                ),
            };
            send_final_card(
                &cfg_arc,
                &payload.callback_token,
                &payload.open_message_id,
                &final_card,
            )
            .await;
        }
    }
}

async fn handle_subscriber_event_line(ctx: &DaemonContext, kind: EventSubscriberKind, line: &str) {
    match kind {
        EventSubscriberKind::CardAction => {
            let ev: CardActionTriggerEvent = match serde_json::from_str(line) {
                Ok(e) => e,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "skipped malformed card.action.trigger NDJSON"
                    );
                    return;
                }
            };
            let dedup_raw = if let Some(eid) = non_empty_trimmed(&ev.event_id) {
                eid.to_owned()
            } else {
                let msg = ev.message_id.trim();
                let ts = ev.timestamp.trim();
                let act = ev.action_name.trim();
                if msg.is_empty() && ts.is_empty() && act.is_empty() {
                    return;
                }
                format!("{msg}:{ts}:{act}")
            };
            let Some(route) = parse_card_action_route(&ev) else {
                return;
            };

            let dedup_key = format!("card:{dedup_raw}");
            let (home, config, llm) = {
                let mut st = ctx.state.lock().await;
                if st.is_paused_or_offline() || st.dry_run {
                    return;
                }
                let expected_uid = st.config.channels.feishu.user_open_id.trim();
                if expected_uid.is_empty() || ev.operator_id.trim() != expected_uid {
                    tracing::warn!("ignored unauthorized card.action.trigger operator_id");
                    return;
                }
                if !st.lark_event.dedup_cache.insert_if_fresh(dedup_key.clone()) {
                    return;
                }
                (
                    st.assistant_home.clone(),
                    st.config.clone(),
                    st.llm_client.clone(),
                )
            };

            let target_key = if let Some(mid) = non_empty_trimmed(&ev.message_id) {
                format!("card:{mid}")
            } else {
                match &route {
                    ParsedCardRoute::P0Item {
                        item_id, dedup_key, ..
                    } => {
                        if !dedup_key.is_empty() {
                            format!("p0:{dedup_key}")
                        } else {
                            format!("p0:item:{item_id}")
                        }
                    }
                    ParsedCardRoute::ReplyDraft {
                        item_id, dedup_key, ..
                    } => {
                        if !dedup_key.is_empty() {
                            format!("draft:{dedup_key}")
                        } else {
                            format!("draft:item:{item_id}")
                        }
                    }
                    ParsedCardRoute::PersonaRuleConfirm {
                        rule_id, dedup_key, ..
                    } => {
                        if !dedup_key.is_empty() {
                            format!("rule:{dedup_key}")
                        } else {
                            format!("rule:{rule_id}")
                        }
                    }
                    ParsedCardRoute::VoiceConfirm { voice_job_id, .. } => {
                        format!("voice:{voice_job_id}")
                    }
                    ParsedCardRoute::InvoiceBatch { payload } => {
                        format!("batch:{}", payload.batch_id)
                    }
                    ParsedCardRoute::InvoiceClassify { payload } => {
                        format!("job:{}", payload.job_id)
                    }
                }
            };

            let state_ref = Arc::clone(&ctx.state);
            let pool_for_task = ctx.store_pool.clone();
            let dedup_for_task = dedup_key.clone();
            let enqueued = ctx
                .event_executor
                .enqueue(target_key, async move {
                    {
                        let mut st = state_ref.lock().await;
                        if st.is_paused_or_offline() || st.dry_run {
                            st.lark_event.dedup_cache.remove(&dedup_for_task);
                            return;
                        }
                    }
                    execute_card_route(home, config, llm, pool_for_task, route).await;
                })
                .await;
            if !enqueued {
                let mut st = ctx.state.lock().await;
                st.lark_event.dedup_cache.remove(&dedup_key);
            }
        }
        EventSubscriberKind::ImMessage => {
            let ev: ImMessageReceiveEvent = match serde_json::from_str(line) {
                Ok(e) => e,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "skipped malformed im.message.receive_v1 NDJSON"
                    );
                    return;
                }
            };
            let incoming_chat_id = ev.chat_id.trim().to_owned();
            if !incoming_chat_id.is_empty() {
                let dirty_target = {
                    let st = ctx.state.lock().await;
                    let is_monitored = st
                        .config
                        .channels
                        .feishu
                        .monitored_chat_ids
                        .iter()
                        .any(|c| c.trim() == incoming_chat_id);
                    if is_monitored && !st.is_paused_or_offline() {
                        Some((st.assistant_home.clone(), ctx.store_pool.clone()))
                    } else {
                        None
                    }
                };
                if let Some((home_for_dirty, pool_for_dirty)) = dirty_target {
                    let cid_for_dirty = incoming_chat_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(err) = record_feishu_dirty_chat(
                            &pool_for_dirty,
                            &home_for_dirty,
                            &cid_for_dirty,
                        ) {
                            tracing::warn!(
                                error = %redact(&err.to_string()).text,
                                "failed to record feishu_dirty_chats"
                            );
                        }
                    })
                    .await;
                }
            }
            if ev.chat_type.trim() != "p2p" || ev.sender_type.trim() != "user" {
                return;
            }
            if !matches!(ev.message_type.trim(), "" | "text" | "post") {
                return;
            }
            let Some(msg_id) = non_empty_trimmed(&ev.message_id) else {
                return;
            };
            let Some(text) = extract_im_message_text(&ev.content) else {
                return;
            };
            let reply_to = non_empty_trimmed(&ev.reply_to)
                .or_else(|| non_empty_trimmed(&ev.parent_id))
                .or_else(|| non_empty_trimmed(&ev.root_id))
                .map(str::to_owned);
            let sender_id = ev.sender_id.trim().to_owned();
            let msg_id_owned = msg_id.to_owned();

            let dedup_key = format!("im:{msg_id}");
            let (home, config, llm) = {
                let mut st = ctx.state.lock().await;
                if st.is_paused_or_offline() || st.dry_run {
                    return;
                }
                let expected_uid = st.config.channels.feishu.user_open_id.trim();
                if expected_uid.is_empty() || sender_id != expected_uid {
                    return;
                }
                if !st.lark_event.dedup_cache.insert_if_fresh(dedup_key.clone()) {
                    return;
                }
                (
                    st.assistant_home.clone(),
                    st.config.clone(),
                    st.llm_client.clone(),
                )
            };

            let state_ref = Arc::clone(&ctx.state);
            let pool_for_task = ctx.store_pool.clone();
            let dedup_for_task = dedup_key.clone();
            let enqueued = ctx
                .event_executor
                .enqueue("im_dm".to_owned(), async move {
                    {
                        let mut st = state_ref.lock().await;
                        if st.is_paused_or_offline() || st.dry_run {
                            st.lark_event.dedup_cache.remove(&dedup_for_task);
                            return;
                        }
                    }
                    let Ok((mut op_store, ctx_store_guard)) =
                        open_event_stores_pooled(&pool_for_task, &home).await
                    else {
                        return;
                    };
                    let ctx_store = ctx_store_guard.arc();
                    let task_ctx = TaskContext {
                        assistant_home: home,
                        config: Arc::new(config),
                        store: ctx_store,
                        llm,
                        notifier: Arc::new(NotifyDispatcher::new()),
                        dry_run: false,
                        force_digest: false,
                        now: Local::now(),
                    };
                    if let Err(err) = capture_dm_receipt_description(
                        &task_ctx,
                        &mut op_store,
                        &sender_id,
                        &text,
                        reply_to.as_deref(),
                    ) {
                        tracing::warn!(
                            error = %redact(&err.to_string()).text,
                            "capture_dm_receipt_description failed"
                        );
                    }
                    if let Some(parent_id) = reply_to.as_deref() {
                        let now_dt = Local::now();
                        let now_rfc = now_dt.to_rfc3339();
                        match capture_dm_card_reply(
                            &task_ctx,
                            &mut op_store,
                            &msg_id_owned,
                            parent_id,
                            &text,
                            &now_rfc,
                        ) {
                            Ok(Some(captured)) => {
                                let bucket_zh = persona_learner::audience_bucket_display_zh(
                                    &captured.audience_bucket,
                                );
                                let (ack_title, ack_body) = if captured.is_reply_draft {
                                    let edit_pct = (captured.edit_distance_ratio * 100.0).round();
                                    (
                                        format!("✅ 已记录修改样本 · 事项 #{}", captured.item_id),
                                        format!(
                                            "对象：{bucket_zh} · 改稿率：{edit_pct:.0}% · 已同步写入「AI 分身」学习样本并更新事项 #{} 备注。",
                                            captured.item_id
                                        ),
                                    )
                                } else {
                                    (
                                        format!("✅ 已记录处理意见 · 事项 #{}", captured.item_id),
                                        format!(
                                            "对象：{bucket_zh} · 已同步写入「AI 分身」学习样本并更新事项 #{} 备注。",
                                            captured.item_id
                                        ),
                                    )
                                };
                                let ack_req = NotifyRequest {
                                    dedup_key: format!("dm-reply-ack:{msg_id_owned}"),
                                    channel: "persona".into(),
                                    priority: "P2".into(),
                                    title: ack_title,
                                    body_summary: ack_body,
                                    is_hard_p0: true,
                                    dry_run: task_ctx.dry_run,
                                };
                                if let Err(err) = task_ctx
                                    .notifier
                                    .dispatch_at(
                                        &mut op_store,
                                        &task_ctx.config,
                                        &task_ctx.assistant_home,
                                        ack_req,
                                        now_dt,
                                    )
                                    .await
                                {
                                    tracing::warn!(
                                        error = %redact(&err.to_string()).text,
                                        "dm card reply ack dispatch failed"
                                    );
                                }
                            }
                            Ok(None) => {}
                            Err(err) => {
                                tracing::warn!(
                                    error = %redact(&err.to_string()).text,
                                    "capture_dm_card_reply failed"
                                );
                            }
                        }
                    }
                })
                .await;
            if !enqueued {
                let mut st = ctx.state.lock().await;
                st.lark_event.dedup_cache.remove(&dedup_key);
            }
        }
        EventSubscriberKind::ApprovalStatus => {
            let ev: ApprovalStatusChangedEvent = match serde_json::from_str(line) {
                Ok(e) => e,
                Err(err) => {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "skipped malformed approval.instance.status_changed_v4 NDJSON"
                    );
                    return;
                }
            };
            let inst_code = ev.instance_code.trim().to_owned();
            let status_str = ev.status.trim().to_owned();
            if inst_code.is_empty() || status_str.is_empty() {
                return;
            }
            let dedup_raw = if let Some(eid) = non_empty_trimmed(&ev.event_id) {
                eid.to_owned()
            } else {
                format!("{inst_code}:{status_str}:{}", ev.operate_time.trim())
            };

            let dedup_key = format!("approval:{dedup_raw}");
            let (home, config, llm) = {
                let mut st = ctx.state.lock().await;
                if st.is_paused_or_offline() || st.dry_run {
                    return;
                }
                let expected_code = st.config.channels.invoice.approval_code.trim();
                if !expected_code.is_empty() && ev.approval_code.trim() != expected_code {
                    return;
                }
                let expected_uid = st.config.channels.feishu.user_open_id.trim();
                if let Some(starter) = ev
                    .start_user
                    .as_ref()
                    .and_then(|u| non_empty_trimmed(&u.open_id))
                {
                    if !expected_uid.is_empty() && starter != expected_uid {
                        return;
                    }
                }
                if !st.lark_event.dedup_cache.insert_if_fresh(dedup_key.clone()) {
                    return;
                }
                (
                    st.assistant_home.clone(),
                    st.config.clone(),
                    st.llm_client.clone(),
                )
            };

            let state_ref = Arc::clone(&ctx.state);
            let pool_for_task = ctx.store_pool.clone();
            let dedup_for_task = dedup_key.clone();
            let target_key = format!("approval:{inst_code}");
            let enqueued = ctx
                .event_executor
                .enqueue(target_key, async move {
                    {
                        let mut st = state_ref.lock().await;
                        if st.is_paused_or_offline() || st.dry_run {
                            st.lark_event.dedup_cache.remove(&dedup_for_task);
                            return;
                        }
                    }
                    let Ok((mut op_store, ctx_store_guard)) =
                        open_event_stores_pooled(&pool_for_task, &home).await
                    else {
                        return;
                    };
                    let ctx_store = ctx_store_guard.arc();
                    let task_ctx = TaskContext {
                        assistant_home: home,
                        config: Arc::new(config),
                        store: ctx_store,
                        llm,
                        notifier: Arc::new(NotifyDispatcher::new()),
                        dry_run: false,
                        force_digest: false,
                        now: Local::now(),
                    };
                    if let Err(err) = handle_approval_status_event(
                        &task_ctx,
                        &mut op_store,
                        &inst_code,
                        &status_str,
                    )
                    .await
                    {
                        tracing::warn!(
                            instance_code = %redact(&inst_code).text,
                            error = %redact(&err.to_string()).text,
                            "handle_approval_status_event failed"
                        );
                    }
                })
                .await;
            if !enqueued {
                let mut st = ctx.state.lock().await;
                st.lark_event.dedup_cache.remove(&dedup_key);
            }
        }
    }
}

fn is_eligible_voice_inbox_path(
    path: &Path,
    voice_dir: &Path,
    voice_canon: &Path,
    archive_dir: &Path,
    archive_canon: &Path,
) -> bool {
    if path.starts_with(archive_dir) || path.starts_with(archive_canon) {
        return false;
    }
    if let Ok(rel) = path
        .strip_prefix(voice_canon)
        .or_else(|_| path.strip_prefix(voice_dir))
    {
        if rel
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case("archive"))
        {
            return false;
        }
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') || name.contains(".tmp") {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    VOICE_AUDIO_EXTENSIONS.contains(&ext.as_str())
}

fn trigger_voice_pipeline_from_watcher<'a>(
    ctx: &'a DaemonContext,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let tid = TaskId::PipelineVoice;
        let tid_key = tid.as_str().to_owned();

        let Some((run_id, home, cfg, llm, effective_dry_run, timeout_sec)) = ({
            let mut st = ctx.state.lock().await;
            let task_live_enabled = st
                .config
                .tasks
                .get(&tid_key)
                .is_some_and(|t| t.enabled && !t.dry_run);
            if st.paused || st.dry_run || !task_live_enabled {
                None
            } else if st.running_tasks.contains_key(&tid_key) {
                ctx.voice_rescan_needed.store(true, Ordering::SeqCst);
                None
            } else {
                ctx.voice_rescan_needed.store(false, Ordering::SeqCst);
                let run_id = st.next_run_id;
                st.next_run_id = st.next_run_id.saturating_add(1);
                st.running_tasks
                    .insert(tid_key.clone(), RunningTaskEntry::Starting(run_id));
                let timeout_sec = st
                    .config
                    .tasks
                    .get(&tid_key)
                    .map(|t| t.timeout_sec.max(1))
                    .unwrap_or(180);
                Some((
                    run_id,
                    st.assistant_home.clone(),
                    st.config.clone(),
                    st.llm_client.clone(),
                    false,
                    timeout_sec,
                ))
            }
        }) else {
            return;
        };

        let lock_path = resolve_lock_path(&home, &format!("task_{}.lock", tid.as_str()));
        let task_guard = match FlockGuard::acquire(&lock_path, true) {
            Ok(guard) => guard,
            Err(CoreError::LockBusy(_)) => {
                let mut st = ctx.state.lock().await;
                if st
                    .running_tasks
                    .get(&tid_key)
                    .is_some_and(|e| e.run_id() == run_id)
                {
                    st.running_tasks.remove(&tid_key);
                }
                return;
            }
            Err(err) => {
                tracing::warn!(
                    error = %redact(&err.to_string()).text,
                    "failed to acquire task_pipeline_voice.lock from FSEvents watcher"
                );
                let mut st = ctx.state.lock().await;
                if st
                    .running_tasks
                    .get(&tid_key)
                    .is_some_and(|e| e.run_id() == run_id)
                {
                    st.running_tasks.remove(&tid_key);
                }
                return;
            }
        };

        let ctx_task = ctx.clone();
        let tid_key_task = tid_key.clone();
        let handle = tokio::spawn(async move {
            let started_at = Local::now().to_rfc3339();
            let timer = Instant::now();
            let cfg_arc = Arc::new(cfg);

            match ctx_task.store_pool.take_arc_async(&home).await {
                Ok(mut store_guard) => {
                    let store_arc = store_guard.arc();
                    let task_ctx = TaskContext {
                        assistant_home: home.clone(),
                        config: Arc::clone(&cfg_arc),
                        store: Arc::clone(&store_arc),
                        llm,
                        notifier: Arc::new(NotifyDispatcher::new()),
                        dry_run: effective_dry_run,
                        force_digest: false,
                        now: Local::now(),
                    };
                    match tokio::time::timeout(
                        Duration::from_secs(timeout_sec),
                        dispatch_task(tid, &task_ctx),
                    )
                    .await
                    {
                        Ok(Ok(_outcome)) => {}
                        Ok(Err(err)) => {
                            if matches!(err, CoreError::Db(_)) {
                                store_guard.mark_poisoned();
                            }
                            if !crate::scheduler::child_recorded_run_since(
                                &store_arc,
                                tid,
                                &started_at,
                            )
                            .await
                            {
                                let duration_ms =
                                    i64::try_from(timer.elapsed().as_millis()).unwrap_or(i64::MAX);
                                let _ = crate::scheduler::record_scheduler_failure(
                                    &home,
                                    &store_arc,
                                    &cfg_arc,
                                    tid,
                                    started_at,
                                    duration_ms,
                                    1,
                                    &err.to_string(),
                                )
                                .await;
                            }
                        }
                        Err(_) => {
                            store_guard.mark_poisoned();
                            let duration_ms =
                                i64::try_from(timer.elapsed().as_millis()).unwrap_or(i64::MAX);
                            let _ = crate::scheduler::record_scheduler_failure(
                                &home,
                                &store_arc,
                                &cfg_arc,
                                tid,
                                started_at,
                                duration_ms,
                                -1,
                                &format!("task timed out after {timeout_sec}s"),
                            )
                            .await;
                        }
                    }
                    drop(task_ctx);
                    drop(store_arc);
                    drop(store_guard);
                }
                Err(err) => {
                    let finished_at = Local::now().to_rfc3339();
                    let err_msg = redact(&format!(
                        "failed to open assistant.db for voice watcher run: {err}"
                    ))
                    .text;
                    tracing::warn!(
                        error = %err_msg,
                        "failed to open assistant.db for voice watcher run"
                    );
                    let paused = cfg_arc.global.paused;
                    let _ = update_health_locked(&home, |health| {
                        health.updated_at = finished_at;
                        health.global_paused = paused;
                        health.checks.db_integrity_ok = false;
                        let entry = health.sources.entry(tid.as_str().to_owned()).or_default();
                        entry.status = "fail".into();
                        entry.consecutive_fails = entry.consecutive_fails.saturating_add(1);
                        entry.last_err = err_msg;
                    });
                }
            }

            drop(task_guard);
            {
                let mut st = ctx_task.state.lock().await;
                if st
                    .running_tasks
                    .get(&tid_key_task)
                    .is_some_and(|e| e.run_id() == run_id)
                {
                    st.running_tasks.remove(&tid_key_task);
                }
            }
            if ctx_task.voice_rescan_needed.swap(false, Ordering::SeqCst) {
                trigger_voice_pipeline_from_watcher(&ctx_task).await;
            }
        });

        let mut st = ctx.state.lock().await;
        if matches!(
            st.running_tasks.get(&tid_key),
            Some(RunningTaskEntry::Starting(id)) if *id == run_id
        ) {
            st.running_tasks.insert(
                tid_key,
                RunningTaskEntry::Running {
                    run_id,
                    abort: handle.abort_handle(),
                },
            );
        } else if !handle.is_finished() {
            handle.abort();
        }
    })
}

async fn run_voice_inbox_watcher_loop(
    ctx: DaemonContext,
    voice_dir: PathBuf,
    archive_dir: PathBuf,
    mut fs_rx: mpsc::Receiver<PathBuf>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let voice_canon = fs::canonicalize(&voice_dir).unwrap_or_else(|_| voice_dir.clone());
    let archive_canon = fs::canonicalize(&archive_dir).unwrap_or_else(|_| archive_dir.clone());
    let debounce = voice_debounce_duration();
    let mut pending_deadline: Option<tokio::time::Instant> = None;

    loop {
        if let Some(deadline) = pending_deadline {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                maybe_path = fs_rx.recv() => {
                    let Some(path) = maybe_path else { break; };
                    if is_eligible_voice_inbox_path(&path, &voice_dir, &voice_canon, &archive_dir, &archive_canon)
                        && path.is_file()
                    {
                        {
                            let mut st = ctx.state.lock().await;
                            let _ = st.voice_cache.insert_if_fresh(path.display().to_string());
                        }
                        pending_deadline = Some(tokio::time::Instant::now() + debounce);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    pending_deadline = None;
                    trigger_voice_pipeline_from_watcher(&ctx).await;
                }
            }
        } else {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                maybe_path = fs_rx.recv() => {
                    let Some(path) = maybe_path else { break; };
                    if is_eligible_voice_inbox_path(&path, &voice_dir, &voice_canon, &archive_dir, &archive_canon)
                        && path.is_file()
                    {
                        {
                            let mut st = ctx.state.lock().await;
                            let _ = st.voice_cache.insert_if_fresh(path.display().to_string());
                        }
                        pending_deadline = Some(tokio::time::Instant::now() + debounce);
                    }
                }
            }
        }
    }
}

fn validate_ipc_socket_parent(sock_path: &Path, assistant_home: &Path) -> Result<(), CoreError> {
    let parent = sock_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| CoreError::ConfigInvalid("ipc_socket_path missing parent dir".into()))?;
    let parent_meta = fs::symlink_metadata(parent)?;
    if parent_meta.file_type().is_symlink() || !parent_meta.file_type().is_dir() {
        return Err(CoreError::ConfigInvalid(format!(
            "ipc_socket_path parent must be a real directory: {}",
            parent.display()
        )));
    }
    let inside_home = normalize_and_resolve_path(parent)
        .zip(normalize_and_resolve_path(assistant_home))
        .is_some_and(|(p, ah)| p.starts_with(ah));
    if !inside_home {
        let my_uid = workbench_core::state::current_euid();
        let mode = parent_meta.permissions().mode() & 0o777;
        // Require current-user ownership and no group/world write bits (socket itself is 0600 + peer_cred UID check).
        if parent_meta.uid() != my_uid || (mode & 0o022) != 0 {
            return Err(CoreError::ConfigInvalid(format!(
                "ipc_socket_path parent outside ASSISTANT_HOME must be owned by current user without group/world write bits: {}",
                parent.display()
            )));
        }
    }
    Ok(())
}

fn remove_socket_if_socket(sock_path: &Path) -> Result<(), CoreError> {
    let meta = match fs::symlink_metadata(sock_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if !meta.file_type().is_socket() {
        return Err(CoreError::ConfigInvalid(format!(
            "refusing to unlink non-socket path: {}",
            sock_path.display()
        )));
    }
    fs::remove_file(sock_path)?;
    Ok(())
}

const MAX_IPC_CONNS: usize = 16;

pub async fn run_daemon(assistant_home: &Path, dry_run: bool) -> Result<(), CoreError> {
    let run_dir = assistant_home.join("run");
    fs::create_dir_all(&run_dir)?;
    if validate_managed_dir_for_chmod(&run_dir, assistant_home) {
        fs::set_permissions(&run_dir, Permissions::from_mode(0o700))?;
    }

    let _daemon_lock =
        FlockGuard::acquire(&resolve_lock_path(assistant_home, "daemon.lock"), true)?;
    let config = Config::load_snapshot(assistant_home)?;
    let sock_path = config.ipc_socket_path(assistant_home);
    if let Some(sock_parent) = sock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(sock_parent)?;
        if validate_managed_dir_for_chmod(sock_parent, assistant_home) {
            fs::set_permissions(sock_parent, Permissions::from_mode(0o700))?;
        }
    }
    validate_ipc_socket_parent(&sock_path, assistant_home)?;
    remove_socket_if_socket(&sock_path)?;

    let started_at = Local::now().to_rfc3339();
    let effective_dry = dry_run || config.global.dry_run;
    let shared_llm = build_llm_client(&config);
    let cfg_for_net = config.clone();
    let initial_online = tokio::task::spawn_blocking(move || is_network_online(&cfg_for_net))
        .await
        .unwrap_or(true);
    let initial_offline_since = if initial_online {
        String::new()
    } else {
        tracing::info!(
            "network offline on daemon startup; pausing patrols, summaries and event streams"
        );
        Local::now().to_rfc3339()
    };

    let state = Arc::new(Mutex::new(DaemonState {
        assistant_home: assistant_home.to_path_buf(),
        paused: config.global.paused,
        network_online: initial_online,
        offline_since: initial_offline_since,
        cli_dry_run: dry_run,
        dry_run: effective_dry,
        config,
        started_at,
        llm_client: shared_llm,
        lark_event: LarkEventState::new(),
        voice_cache: BoundedTtlCache::new(),
        next_run_id: 1,
        running_tasks: BTreeMap::new(),
    }));
    let ctx = DaemonContext {
        state: Arc::clone(&state),
        config_io_lock: Arc::new(Mutex::new(())),
        supervisor_lock: Arc::new(Mutex::new(())),
        health_write_lock: Arc::new(Mutex::new(())),
        event_executor: KeyedSerialExecutor::new(),
        voice_rescan_needed: Arc::new(AtomicBool::new(false)),
        store_pool: DaemonStorePool::new(),
    };

    reconcile_lark_event_supervisor(&ctx).await;

    // Watch voice_inbox/ while ignoring voice_inbox/archive/.
    let voice_dir = assistant_home.join("voice_inbox");
    let archive_dir = voice_dir.join("archive");
    if let Err(err) = fs::create_dir_all(&archive_dir) {
        stop_lark_event_supervisor(&ctx).await;
        return Err(err.into());
    }

    let (fs_tx, fs_rx) = mpsc::channel::<PathBuf>(128);
    let _watcher = start_voice_watcher(&voice_dir, fs_tx);
    let (voice_stop_tx, voice_stop_rx) = oneshot::channel::<()>();
    let voice_ctx = ctx.clone();
    let voice_loop = tokio::spawn(async move {
        run_voice_inbox_watcher_loop(voice_ctx, voice_dir, archive_dir, fs_rx, voice_stop_rx).await;
    });

    // Write initial health.json BEFORE exposing ipc.sock so readiness probes observe consistent state.
    let _ = sync_daemon_health(&ctx).await;

    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(err) => {
            let _ = voice_stop_tx.send(());
            let _ = voice_loop.await;
            stop_lark_event_supervisor(&ctx).await;
            return Err(err.into());
        }
    };
    if let Err(err) = fs::set_permissions(&sock_path, Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&sock_path);
        let _ = voice_stop_tx.send(());
        let _ = voice_loop.await;
        stop_lark_event_supervisor(&ctx).await;
        return Err(err.into());
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut heartbeat_interval =
        tokio::time::interval(Duration::from_secs(DAEMON_HEARTBEAT_INTERVAL_SECS));
    heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip immediate first tick since initial health.json was just written above.
    heartbeat_interval.tick().await;

    let snooze_sweep_period = std::env::var("WORKBENCH_TEST_SNOOZE_SWEEP_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|ms| *ms >= 50)
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_secs(60));
    let mut snooze_sweep_interval = tokio::time::interval(snooze_sweep_period);
    snooze_sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    snooze_sweep_interval.tick().await;

    let ipc_sem = Arc::new(Semaphore::new(MAX_IPC_CONNS));
    let mut bg_tasks: JoinSet<()> = JoinSet::new();
    let net_probe_in_flight = Arc::new(AtomicBool::new(false));
    let mut network_check_interval = tokio::time::interval(Duration::from_secs(20));
    network_check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    network_check_interval.tick().await;
    let mut online_probe_ticks: u32 = 0;

    loop {
        while bg_tasks.try_join_next().is_some() {}
        tokio::select! {
            accept_res = listener.accept() => {
                if let Ok((stream, _)) = accept_res {
                    let Ok(permit) = Arc::clone(&ipc_sem).try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let client_ctx = ctx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = handle_ipc_client(stream, client_ctx).await;
                    });
                }
            }
            _ = network_check_interval.tick() => {
                let (was_online, cfg_snap) = {
                    let st = ctx.state.lock().await;
                    (st.network_online, st.config.clone())
                };
                let should_full_probe = if !was_online {
                    online_probe_ticks = 0;
                    true
                } else {
                    online_probe_ticks = online_probe_ticks.wrapping_add(1);
                    online_probe_ticks.is_multiple_of(3) || !has_active_external_interface()
                };
                if should_full_probe
                    && net_probe_in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    let net_ctx = ctx.clone();
                    let in_flight = Arc::clone(&net_probe_in_flight);
                    bg_tasks.spawn(async move {
                        struct ClearGuard(Arc<AtomicBool>);
                        impl Drop for ClearGuard {
                            fn drop(&mut self) {
                                self.0.store(false, Ordering::Release);
                            }
                        }
                        let _clear = ClearGuard(in_flight);
                        let now_online =
                            tokio::task::spawn_blocking(move || is_network_online(&cfg_snap))
                                .await
                                .unwrap_or(was_online);
                        apply_network_transition(&net_ctx, now_online).await;
                    });
                }
            }
            _ = heartbeat_interval.tick() => {
                let _ = sync_daemon_health(&ctx).await;
            }
            _ = snooze_sweep_interval.tick() => {
                let sweep_ctx = ctx.clone();
                bg_tasks.spawn(async move {
                    run_due_snooze_sweep(&sweep_ctx).await;
                });
            }
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = sigterm.recv() => {
                break;
            }
        }
    }

    let _ = voice_stop_tx.send(());
    let _ = voice_loop.await;
    stop_lark_event_supervisor(&ctx).await;
    ctx.event_executor.drain(EVENT_EXECUTOR_DRAIN_TIMEOUT).await;
    let _ = sync_daemon_health(&ctx).await;
    {
        let mut st = state.lock().await;
        for (_, entry) in std::mem::take(&mut st.running_tasks) {
            if let RunningTaskEntry::Running { abort, .. } = entry {
                abort.abort();
            }
        }
    }
    bg_tasks.abort_all();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while bg_tasks.join_next().await.is_some() {}
    })
    .await;
    let _ = remove_socket_if_socket(&sock_path);
    Ok(())
}

async fn apply_network_transition(ctx: &DaemonContext, now_online: bool) {
    let changed = {
        let mut st = ctx.state.lock().await;
        if st.network_online == now_online {
            return;
        }
        st.network_online = now_online;
        if now_online {
            st.offline_since.clear();
            tracing::info!("network restored; resuming patrols, summaries and event streams");
        } else {
            st.offline_since = Local::now().to_rfc3339();
            tracing::info!(
                "network offline detected; pausing patrols, summaries and event streams"
            );
        }
        now_online
    };
    if changed {
        let _ = sync_daemon_health(ctx).await;
        reconcile_lark_event_supervisor(ctx).await;
        run_due_snooze_sweep(ctx).await;
    } else {
        stop_lark_event_supervisor(ctx).await;
        let _ = sync_daemon_health(ctx).await;
    }
}

async fn run_due_snooze_sweep(ctx: &DaemonContext) {
    let (home, cfg, llm) = {
        let st = ctx.state.lock().await;
        if st.is_paused_or_offline()
            || st.dry_run
            || task_dry_run_enabled(&st.config, TaskId::JobDigestAndHealth)
        {
            return;
        }
        (
            st.assistant_home.clone(),
            st.config.clone(),
            st.llm_client.clone(),
        )
    };

    let lock_path = resolve_lock_path(&home, "snooze_sweep.lock");
    let _guard = match FlockGuard::acquire(&lock_path, true) {
        Ok(g) => g,
        Err(CoreError::LockBusy(_)) => return,
        Err(err) => {
            tracing::warn!(
                error = %redact(&err.to_string()).text,
                "failed to acquire snooze_sweep.lock"
            );
            return;
        }
    };

    let mut store_guard = match ctx.store_pool.take_arc_async(&home).await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(
                error = %redact(&err.to_string()).text,
                "failed to open store for due snooze sweep"
            );
            return;
        }
    };

    let task_ctx = TaskContext {
        assistant_home: home,
        config: Arc::new(cfg),
        store: store_guard.arc(),
        llm,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        force_digest: false,
        now: Local::now(),
    };
    if let Err(err) =
        workbench_tasks::job_digest_and_health::dispatch_due_snoozed_p0_alerts(&task_ctx, false)
            .await
    {
        if matches!(err, CoreError::Db(_)) {
            store_guard.mark_poisoned();
        }
        tracing::warn!(
            error = %redact(&err.to_string()).text,
            "due snooze sweep failed"
        );
    }
    drop(task_ctx);
    drop(store_guard);
}

fn start_voice_watcher(voice_dir: &Path, tx: mpsc::Sender<PathBuf>) -> Option<RecommendedWatcher> {
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                if matches!(ev.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                    for p in ev.paths {
                        let _ = tx.try_send(p);
                    }
                }
            }
        }) {
            Ok(w) => w,
            Err(err) => {
                tracing::warn!(
                    error = %redact(&err.to_string()).text,
                    "failed to create voice_inbox FSEvents watcher"
                );
                return None;
            }
        };
    if let Err(err) = watcher.watch(voice_dir, RecursiveMode::Recursive) {
        tracing::warn!(
            voice_dir = %redact(&voice_dir.display().to_string()).text,
            error = %redact(&err.to_string()).text,
            "failed to watch voice_inbox directory"
        );
        return None;
    }
    Some(watcher)
}

fn write_daemon_health_snapshot(snap: &DaemonHealthSnapshot) -> Result<(), CoreError> {
    let now_str = Local::now().to_rfc3339();
    let (fd_count, rss_bytes) = process_fd_and_rss();
    let rss_mb = rss_bytes_to_mb(rss_bytes);
    let _ = update_health_locked(&snap.assistant_home, |health| {
        // Re-probe DB integrity on cold start OR whenever update_health_locked quarantined a corrupt health.json.
        if health.updated_at.is_empty() {
            health.checks.db_integrity_ok = probe_db_integrity_if_exists(&snap.assistant_home);
        }
        health.updated_at = now_str.clone();
        health.global_paused = snap.paused;
        health.network_online = snap.network_online;
        health.offline_since = snap.offline_since.clone();
        health.daemon = DaemonHealth {
            pid: std::process::id(),
            started_at: snap.started_at.clone(),
            lark_event_pid: snap.lark_event_pid,
            lark_event_connected: snap.lark_event_connected,
            lark_event_subscribers: snap.lark_event_subscribers.clone(),
            lark_event_uptime_sec: snap.lark_event_uptime_sec,
            last_reconnect_at: snap.last_reconnect_at.clone(),
            last_heartbeat_at: now_str,
            rss_mb,
            fd_count,
        };
        health.resources.rss_mb = rss_mb;
        health.resources.open_fds = fd_count;
    })?;
    Ok(())
}

async fn write_daemon_health_async(snap: DaemonHealthSnapshot) -> Result<(), CoreError> {
    tokio::task::spawn_blocking(move || write_daemon_health_snapshot(&snap))
        .await
        .map_err(|e| CoreError::Internal(format!("health writer task failed: {e}")))?
}

enum BoundedLine {
    Line(String),
    Oversize { drained_to_newline: bool },
    InvalidUtf8,
    Eof,
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<BoundedLine, std::io::Error> {
    let mut buf = Vec::new();
    let mut oversize = false;
    let mut drained = 0usize;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if oversize {
                return Ok(BoundedLine::Oversize {
                    drained_to_newline: true,
                });
            }
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            return match String::from_utf8(buf) {
                Ok(s) => Ok(BoundedLine::Line(s)),
                Err(_) => Ok(BoundedLine::InvalidUtf8),
            };
        }

        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            if !oversize && buf.len() + nl_pos <= max_bytes {
                buf.extend_from_slice(&available[..nl_pos]);
                reader.consume(nl_pos + 1);
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                return match String::from_utf8(buf) {
                    Ok(s) => Ok(BoundedLine::Line(s)),
                    Err(_) => Ok(BoundedLine::InvalidUtf8),
                };
            }
            reader.consume(nl_pos + 1);
            return Ok(BoundedLine::Oversize {
                drained_to_newline: true,
            });
        }

        let chunk_len = available.len();
        if !oversize {
            if buf.len() + chunk_len > max_bytes {
                oversize = true;
                drained = buf.len() + chunk_len;
                buf.clear();
            } else {
                buf.extend_from_slice(available);
            }
        } else {
            drained = drained.saturating_add(chunk_len);
        }
        reader.consume(chunk_len);

        if oversize && drained >= MAX_IPC_DRAIN_BYTES {
            return Ok(BoundedLine::Oversize {
                drained_to_newline: false,
            });
        }
    }
}

async fn drain_until_newline<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<(), std::io::Error> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(nl_pos + 1);
            return Ok(());
        }
        let len = available.len();
        reader.consume(len);
    }
}

async fn write_ipc_response(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    resp: &IpcResponse,
) -> Result<bool, CoreError> {
    let mut out = serde_json::to_string(resp)?;
    out.push('\n');
    match tokio::time::timeout(IPC_READ_TIMEOUT, async {
        writer.write_all(out.as_bytes()).await?;
        writer.flush().await
    })
    .await
    {
        Ok(res) => {
            res?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

async fn handle_ipc_client(stream: UnixStream, ctx: DaemonContext) -> Result<(), CoreError> {
    const MAX_IPC_BLANK_LINES: usize = 8;

    // Reject cross-user IPC connections fail-closed.
    let peer_uid = stream.peer_cred()?.uid();
    let my_uid = workbench_core::state::current_euid();
    if peer_uid != my_uid {
        return Err(CoreError::InvalidInput(format!(
            "IPC peer uid {peer_uid} does not match daemon uid {my_uid}"
        )));
    }
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut blank_lines: usize = 0;

    loop {
        let read_res = tokio::time::timeout(
            IPC_READ_TIMEOUT,
            read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES),
        )
        .await;

        let line = match read_res {
            Ok(Ok(BoundedLine::Eof)) => break,
            Ok(Ok(BoundedLine::Line(l))) => l,
            Ok(Ok(BoundedLine::Oversize { drained_to_newline })) => {
                let resp = IpcResponse::err(
                    "0".into(),
                    format!("IPC request line exceeds {MAX_IPC_LINE_BYTES} byte limit"),
                );
                if !write_ipc_response(&mut writer, &resp).await? || !drained_to_newline {
                    break;
                }
                continue;
            }
            Ok(Ok(BoundedLine::InvalidUtf8)) => {
                let resp = IpcResponse::err("0".into(), "IPC request line is not valid UTF-8");
                if !write_ipc_response(&mut writer, &resp).await? {
                    break;
                }
                continue;
            }
            Ok(Err(_)) | Err(_) => break,
        };

        if line.trim().is_empty() {
            blank_lines += 1;
            if blank_lines >= MAX_IPC_BLANK_LINES {
                break;
            }
            continue;
        }
        blank_lines = 0;
        let resp = match serde_json::from_str::<IpcRequest>(&line) {
            Ok(req) => process_ipc_command(req, &ctx).await,
            Err(e) => IpcResponse::err("0".into(), format!("invalid request JSON: {e}")),
        };
        if !write_ipc_response(&mut writer, &resp).await? {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
pub async fn process_ipc_command_for_test(
    req: IpcRequest,
    assistant_home: &Path,
    config: Config,
) -> IpcResponse {
    let dry_run = config.global.dry_run;
    let paused = config.global.paused;
    let llm = build_llm_client(&config);
    let ctx = DaemonContext {
        state: Arc::new(Mutex::new(DaemonState {
            assistant_home: assistant_home.to_path_buf(),
            config,
            paused,
            network_online: true,
            offline_since: String::new(),
            cli_dry_run: false,
            dry_run,
            started_at: Local::now().to_rfc3339(),
            llm_client: llm,
            lark_event: LarkEventState::new(),
            voice_cache: BoundedTtlCache::new(),
            next_run_id: 1,
            running_tasks: BTreeMap::new(),
        })),
        config_io_lock: Arc::new(Mutex::new(())),
        supervisor_lock: Arc::new(Mutex::new(())),
        health_write_lock: Arc::new(Mutex::new(())),
        event_executor: KeyedSerialExecutor::new(),
        voice_rescan_needed: Arc::new(AtomicBool::new(false)),
        store_pool: DaemonStorePool::new(),
    };
    process_ipc_command(req, &ctx).await
}

fn persist_paused_flag(
    assistant_home: &Path,
    target_paused: bool,
) -> Result<(Config, Option<Arc<LlmClient>>), CoreError> {
    // Global lock order: ALWAYS locks/monitor_config.lock BEFORE locks/config_snapshots.lock.
    let _cfg_lock = FlockGuard::acquire(
        &resolve_lock_path(assistant_home, "monitor_config.lock"),
        false,
    )?;
    let cfg_path = assistant_home.join("monitor_config.json");
    let existing_raw = match fs::read(&cfg_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(CoreError::NotFound(format!(
                "missing state file: {}",
                cfg_path.display()
            )));
        }
        Err(err) => return Err(CoreError::Io(err)),
    };

    let mut raw_val: serde_json::Value = serde_json::from_slice(&existing_raw)?;
    let existing_valid = serde_json::from_slice::<Config>(&existing_raw)
        .ok()
        .is_some_and(|c| c.validate().is_ok());

    let root_obj = raw_val.as_object_mut().ok_or_else(|| {
        CoreError::ConfigInvalid("monitor_config.json root must be a JSON object".into())
    })?;
    let global_obj = root_obj
        .entry("global".to_owned())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            CoreError::ConfigInvalid("monitor_config.json global must be a JSON object".into())
        })?;
    global_obj.insert("paused".to_owned(), serde_json::Value::Bool(target_paused));

    let cfg: Config = serde_json::from_value(raw_val.clone())?;
    cfg.validate()?;

    let mut next_bytes = serde_json::to_vec_pretty(&raw_val)?;
    next_bytes.push(b'\n');

    if existing_valid {
        record_config_snapshot(assistant_home, &existing_raw)?;
    }
    atomic_write_bytes_unlocked(&cfg_path, &next_bytes, 0o600)?;
    record_config_snapshot(assistant_home, &next_bytes)?;

    let llm = build_llm_client(&cfg);
    Ok((cfg, llm))
}

async fn apply_paused_command(
    req_id: String,
    target_paused: bool,
    ctx: &DaemonContext,
) -> IpcResponse {
    let _io_guard = ctx.config_io_lock.lock().await;
    let home = {
        let st = ctx.state.lock().await;
        st.assistant_home.clone()
    };

    let persist_res =
        tokio::task::spawn_blocking(move || persist_paused_flag(&home, target_paused)).await;
    let (new_cfg, new_llm) = match persist_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return IpcResponse::err(req_id, e.to_string()),
        Err(e) => return IpcResponse::err(req_id, format!("pause task failed: {e}")),
    };

    {
        let mut st = ctx.state.lock().await;
        st.paused = target_paused;
        st.dry_run = st.cli_dry_run || new_cfg.global.dry_run;
        st.config = new_cfg;
        st.llm_client = new_llm;
    }
    reconcile_lark_event_supervisor(ctx).await;

    if let Err(e) = sync_daemon_health(ctx).await {
        return IpcResponse::err(req_id, format!("failed to update health.json: {e}"));
    }

    IpcResponse::ok(req_id, serde_json::json!({ "paused": target_paused }))
}

async fn process_ipc_command(req: IpcRequest, ctx: &DaemonContext) -> IpcResponse {
    match req.cmd.as_str() {
        "status" => {
            let data = {
                let st = ctx.state.lock().await;
                serde_json::json!({
                    "pid": std::process::id(),
                    "paused": st.paused,
                    "network_online": st.network_online,
                    "offline_since": st.offline_since,
                    "dry_run": st.dry_run,
                    "started_at": st.started_at,
                    "voice_cache_len": st.voice_cache.len(),
                    "running_tasks": st.running_tasks.keys().collect::<Vec<_>>(),
                })
            };
            let _ = sync_daemon_health(ctx).await;
            IpcResponse::ok(req.id, data)
        }
        "pause" => apply_paused_command(req.id, true, ctx).await,
        "resume" => apply_paused_command(req.id, false, ctx).await,
        "run" => {
            let Some(tid_str) = req.args.get("task_id").and_then(|v| v.as_str()) else {
                return IpcResponse::err(req.id, "missing args.task_id");
            };
            let Ok(tid) = tid_str.parse::<TaskId>() else {
                return IpcResponse::err(req.id, format!("unknown task_id: {tid_str}"));
            };
            let dry_arg = req
                .args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let force_digest = req
                .args
                .get("force_digest")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let tid_key = tid.as_str().to_owned();

            let (run_id, home, cfg, llm, effective_dry_run, timeout_sec) = {
                let mut st = ctx.state.lock().await;
                if st.paused {
                    return IpcResponse::err(req.id, "daemon is paused");
                }
                if !st.network_online && tid != TaskId::PipelineVoice {
                    return IpcResponse::err(
                        req.id,
                        "offline: no network connectivity (auto-resumes when online)",
                    );
                }
                if st.running_tasks.contains_key(&tid_key) {
                    return IpcResponse::err(
                        req.id,
                        format!("task already running: {}", tid.as_str()),
                    );
                }
                let run_id = st.next_run_id;
                st.next_run_id = st.next_run_id.saturating_add(1);
                st.running_tasks
                    .insert(tid_key.clone(), RunningTaskEntry::Starting(run_id));
                let task_dry = st.config.tasks.get(&tid_key).is_some_and(|t| t.dry_run);
                let effective_dry_run = st.dry_run || dry_arg || task_dry;
                let timeout_sec = st
                    .config
                    .tasks
                    .get(&tid_key)
                    .map(|t| t.timeout_sec.max(1))
                    .unwrap_or(120);
                (
                    run_id,
                    st.assistant_home.clone(),
                    st.config.clone(),
                    st.llm_client.clone(),
                    effective_dry_run,
                    timeout_sec,
                )
            };

            let lock_path = resolve_lock_path(&home, &format!("task_{}.lock", tid.as_str()));
            let task_guard = match FlockGuard::acquire(&lock_path, true) {
                Ok(guard) => guard,
                Err(CoreError::LockBusy(_)) => {
                    let mut st = ctx.state.lock().await;
                    if st
                        .running_tasks
                        .get(&tid_key)
                        .is_some_and(|e| e.run_id() == run_id)
                    {
                        st.running_tasks.remove(&tid_key);
                    }
                    return IpcResponse::err(req.id, "task already running (flock busy)");
                }
                Err(e) => {
                    let mut st = ctx.state.lock().await;
                    if st
                        .running_tasks
                        .get(&tid_key)
                        .is_some_and(|e| e.run_id() == run_id)
                    {
                        st.running_tasks.remove(&tid_key);
                    }
                    return IpcResponse::err(req.id, format!("failed to acquire task lock: {e}"));
                }
            };

            let ctx_task = ctx.clone();
            let tid_key_task = tid_key.clone();
            let handle = tokio::spawn(async move {
                let started_at = Local::now().to_rfc3339();
                let timer = Instant::now();
                let cfg_arc = Arc::new(cfg);

                match ctx_task.store_pool.take_arc_async(&home).await {
                    Ok(mut store_guard) => {
                        let store_arc = store_guard.arc();
                        let task_ctx = TaskContext {
                            assistant_home: home.clone(),
                            config: Arc::clone(&cfg_arc),
                            store: Arc::clone(&store_arc),
                            llm,
                            notifier: Arc::new(NotifyDispatcher::new()),
                            dry_run: effective_dry_run,
                            force_digest,
                            now: Local::now(),
                        };
                        match tokio::time::timeout(
                            Duration::from_secs(timeout_sec),
                            dispatch_task(tid, &task_ctx),
                        )
                        .await
                        {
                            Ok(Ok(_outcome)) => {}
                            Ok(Err(err)) => {
                                if matches!(err, CoreError::Db(_)) {
                                    store_guard.mark_poisoned();
                                }
                                if !crate::scheduler::child_recorded_run_since(
                                    &store_arc,
                                    tid,
                                    &started_at,
                                )
                                .await
                                {
                                    let duration_ms = i64::try_from(timer.elapsed().as_millis())
                                        .unwrap_or(i64::MAX);
                                    let _ = crate::scheduler::record_scheduler_failure(
                                        &home,
                                        &store_arc,
                                        &cfg_arc,
                                        tid,
                                        started_at,
                                        duration_ms,
                                        1,
                                        &err.to_string(),
                                    )
                                    .await;
                                }
                            }
                            Err(_) => {
                                store_guard.mark_poisoned();
                                let duration_ms =
                                    i64::try_from(timer.elapsed().as_millis()).unwrap_or(i64::MAX);
                                let _ = crate::scheduler::record_scheduler_failure(
                                    &home,
                                    &store_arc,
                                    &cfg_arc,
                                    tid,
                                    started_at,
                                    duration_ms,
                                    -1,
                                    &format!("task timed out after {timeout_sec}s"),
                                )
                                .await;
                            }
                        }
                        drop(task_ctx);
                        drop(store_arc);
                        drop(store_guard);
                    }
                    Err(err) => {
                        let finished_at = Local::now().to_rfc3339();
                        let err_msg = redact(&format!(
                            "failed to open assistant.db for daemon task: {err}"
                        ))
                        .text;
                        let paused = cfg_arc.global.paused;
                        let _ = update_health_locked(&home, |health| {
                            health.updated_at = finished_at;
                            health.global_paused = paused;
                            health.checks.db_integrity_ok = false;
                            let entry = health.sources.entry(tid.as_str().to_owned()).or_default();
                            entry.status = "fail".into();
                            entry.consecutive_fails = entry.consecutive_fails.saturating_add(1);
                            entry.last_err = err_msg;
                        });
                    }
                }

                drop(task_guard);
                {
                    let mut st = ctx_task.state.lock().await;
                    if st
                        .running_tasks
                        .get(&tid_key_task)
                        .is_some_and(|e| e.run_id() == run_id)
                    {
                        st.running_tasks.remove(&tid_key_task);
                    }
                }
                if tid == TaskId::PipelineVoice
                    && ctx_task.voice_rescan_needed.swap(false, Ordering::SeqCst)
                {
                    trigger_voice_pipeline_from_watcher(&ctx_task).await;
                }
            });

            {
                let mut st = ctx.state.lock().await;
                if matches!(
                    st.running_tasks.get(&tid_key),
                    Some(RunningTaskEntry::Starting(id)) if *id == run_id
                ) {
                    st.running_tasks.insert(
                        tid_key,
                        RunningTaskEntry::Running {
                            run_id,
                            abort: handle.abort_handle(),
                        },
                    );
                } else if !handle.is_finished() {
                    handle.abort();
                }
            }

            IpcResponse::ok(
                req.id,
                serde_json::json!({ "started": tid.as_str(), "dry_run": effective_dry_run }),
            )
        }
        "kill" => {
            let Some(tid_str) = req.args.get("task_id").and_then(|v| v.as_str()) else {
                return IpcResponse::err(req.id, "missing args.task_id");
            };
            let mut st = ctx.state.lock().await;
            if let Some(entry) = st.running_tasks.remove(tid_str) {
                if let RunningTaskEntry::Running { abort, .. } = entry {
                    abort.abort();
                }
                IpcResponse::ok(req.id, serde_json::json!({ "killed": tid_str }))
            } else {
                IpcResponse::ok(req.id, serde_json::json!({ "killed": false }))
            }
        }
        "lark-event-status" => {
            let st = ctx.state.lock().await;
            let approval_req = st.approval_required();
            IpcResponse::ok(
                req.id,
                serde_json::json!({
                    "pid": st.lark_event.primary_pid().unwrap_or(0),
                    "connected": st.lark_event.required_connected(approval_req),
                    "approval_required": approval_req,
                    "uptime_sec": st.lark_event.uptime_sec(),
                    "last_reconnect_at": st.lark_event.last_reconnect_at,
                    "subscribers": {
                        "card.action.trigger": {
                            "pid": st.lark_event.card.pid.unwrap_or(0),
                            "connected": st.lark_event.card.connected,
                        },
                        "im.message.receive_v1": {
                            "pid": st.lark_event.im.pid.unwrap_or(0),
                            "connected": st.lark_event.im.connected,
                        },
                        "approval.instance.status_changed_v4": {
                            "pid": st.lark_event.approval.pid.unwrap_or(0),
                            "connected": st.lark_event.approval.connected,
                        },
                    },
                }),
            )
        }
        "lark-event-restart" => match restart_lark_event_supervisor(ctx).await {
            RestartSupervisorResult::Paused => IpcResponse::err(req.id, "daemon is paused"),
            RestartSupervisorResult::Offline => IpcResponse::err(
                req.id,
                "offline: no network connectivity (auto-resumes when online)",
            ),
            RestartSupervisorResult::DryRun => IpcResponse::ok(
                req.id,
                serde_json::json!({ "restarted": false, "dry_run": true, "pid": 0 }),
            ),
            RestartSupervisorResult::Started(pid) => {
                IpcResponse::ok(req.id, serde_json::json!({ "restarted": true, "pid": pid }))
            }
            RestartSupervisorResult::FailedToSpawn => {
                IpcResponse::ok(req.id, serde_json::json!({ "restarted": false, "pid": 0 }))
            }
        },
        "config-rollback" => {
            let Some(snap_name) = req
                .args
                .get("snapshot")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
            else {
                return IpcResponse::err(req.id, "missing args.snapshot");
            };
            let _io_guard = ctx.config_io_lock.lock().await;
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let snap_for_io = snap_name.clone();
            let rollback_res = tokio::task::spawn_blocking(move || {
                let cfg = Config::rollback_snapshot(&home, &snap_for_io)?;
                let llm = build_llm_client(&cfg);
                Ok::<_, CoreError>((cfg, llm))
            })
            .await;

            let (new_cfg, new_llm) = match rollback_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => return IpcResponse::err(req.id, e.to_string()),
                Err(e) => return IpcResponse::err(req.id, format!("rollback task failed: {e}")),
            };

            let (paused, dry_run) = {
                let mut st = ctx.state.lock().await;
                st.paused = new_cfg.global.paused;
                st.dry_run = st.cli_dry_run || new_cfg.global.dry_run;
                st.config = new_cfg;
                st.llm_client = new_llm;
                let approval_req = st.approval_required();
                st.lark_event.refresh_aggregate_connected(approval_req);
                (st.paused, st.dry_run)
            };
            reconcile_lark_event_supervisor(ctx).await;
            if let Err(e) = sync_daemon_health(ctx).await {
                return IpcResponse::err(req.id, format!("failed to update health.json: {e}"));
            }

            IpcResponse::ok(
                req.id,
                serde_json::json!({
                    "rolled_back_to": snap_name,
                    "paused": paused,
                    "dry_run": dry_run,
                }),
            )
        }
        "reload" => {
            let _io_guard = ctx.config_io_lock.lock().await;
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let reload_res = tokio::task::spawn_blocking(move || {
                let cfg = Config::load_snapshot(&home)?;
                let llm = build_llm_client(&cfg);
                Ok::<_, CoreError>((cfg, llm))
            })
            .await;

            let (new_cfg, new_llm) = match reload_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => return IpcResponse::err(req.id, e.to_string()),
                Err(e) => return IpcResponse::err(req.id, format!("reload task failed: {e}")),
            };

            let (paused, dry_run) = {
                let mut st = ctx.state.lock().await;
                st.paused = new_cfg.global.paused;
                st.dry_run = st.cli_dry_run || new_cfg.global.dry_run;
                st.config = new_cfg;
                st.llm_client = new_llm;
                let approval_req = st.approval_required();
                st.lark_event.refresh_aggregate_connected(approval_req);
                (st.paused, st.dry_run)
            };
            reconcile_lark_event_supervisor(ctx).await;
            if let Err(e) = sync_daemon_health(ctx).await {
                return IpcResponse::err(req.id, format!("failed to update health.json: {e}"));
            }

            IpcResponse::ok(
                req.id,
                serde_json::json!({
                    "reloaded": true,
                    "paused": paused,
                    "dry_run": dry_run,
                }),
            )
        }
        "from-now" => {
            let Some(tid_str) = req.args.get("task_id").and_then(|v| v.as_str()) else {
                return IpcResponse::err(req.id, "missing args.task_id");
            };
            let Ok(tid) = tid_str.parse::<TaskId>() else {
                return IpcResponse::err(req.id, format!("unknown task_id: {tid_str}"));
            };
            let tid_key = tid.as_str().to_owned();
            let home = {
                let st = ctx.state.lock().await;
                if st.running_tasks.contains_key(&tid_key) {
                    return IpcResponse::err(
                        req.id,
                        format!("task already running: {}", tid.as_str()),
                    );
                }
                st.assistant_home.clone()
            };

            let pool = ctx.store_pool.clone();
            let advance_res = tokio::task::spawn_blocking(move || {
                let lock_path = resolve_lock_path(&home, &format!("task_{}.lock", tid.as_str()));
                let _task_guard = FlockGuard::acquire(&lock_path, true)?;
                let mut store = pool.checkout_for_home(&home)?;
                let now_rfc = Local::now().to_rfc3339();
                let out = store.advance_cursor_from_now(tid.as_str(), &now_rfc);
                store.note_result(&out);
                out
            })
            .await;

            match advance_res {
                Ok(Ok(())) => IpcResponse::ok(
                    req.id,
                    serde_json::json!({ "advanced": tid.as_str(), "mode": "from_now" }),
                ),
                Ok(Err(CoreError::LockBusy(_))) => {
                    IpcResponse::err(req.id, "task already running (flock busy)")
                }
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("from-now task failed: {e}")),
            }
        }
        "queue-cancel" => {
            let parsed_id = match req.args.get("id") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_i64() {
                    Some(id) if id > 0 => Some(id),
                    _ => {
                        return IpcResponse::err(
                            req.id,
                            "invalid args.id: expected positive integer",
                        );
                    }
                },
            };
            let parsed_dedup = match req.args.get("dedup_key") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_str().map(str::trim) {
                    Some(s) if !s.is_empty() => Some(s.to_owned()),
                    _ => {
                        return IpcResponse::err(
                            req.id,
                            "invalid args.dedup_key: expected non-empty string",
                        );
                    }
                },
            };
            if parsed_id.is_none() && parsed_dedup.is_none() {
                return IpcResponse::err(req.id, "missing args.id or args.dedup_key");
            }

            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let cancel_res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let now_rfc = Local::now().to_rfc3339();
                let tx = store.immediate_transaction()?;
                let matched: Option<(i64, String)> = match (parsed_id, parsed_dedup.as_deref()) {
                    (Some(id), Some(dk)) => tx
                        .query_row(
                            "SELECT id, dedup_key FROM pending_queue
                             WHERE id = ?1 AND dedup_key = ?2 AND status = 'queued'",
                            params![id, dk],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?,
                    (Some(id), None) => tx
                        .query_row(
                            "SELECT id, dedup_key FROM pending_queue
                             WHERE id = ?1 AND status = 'queued'",
                            params![id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?,
                    (None, Some(dk)) => tx
                        .query_row(
                            "SELECT id, dedup_key FROM pending_queue
                             WHERE dedup_key = ?1 AND status = 'queued'",
                            params![dk],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?,
                    (None, None) => None,
                };

                let (cancelled, out_id, out_dk) = if let Some((row_id, row_dk)) = matched {
                    let updated = tx.execute(
                        "UPDATE pending_queue SET status = 'cancelled', updated_at = ?1
                         WHERE id = ?2 AND status = 'queued'",
                        params![now_rfc, row_id],
                    )?;
                    if updated > 0 {
                        tx.execute(
                            "UPDATE notifications SET status = 'failed', updated_at = ?1
                             WHERE dedup_key = ?2 AND status = 'queued'",
                            params![now_rfc, row_dk],
                        )?;
                    }
                    (updated > 0, Some(row_id), Some(row_dk))
                } else {
                    (false, parsed_id, parsed_dedup)
                };
                tx.commit()?;
                Ok::<_, CoreError>((cancelled, out_id, out_dk))
            })
            .await;

            match cancel_res {
                Ok(Ok((cancelled, out_id, out_dk))) => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("cancelled".into(), serde_json::Value::Bool(cancelled));
                    match out_id {
                        Some(id) => {
                            obj.insert("id".into(), serde_json::Value::from(id));
                        }
                        None => {
                            obj.insert("id".into(), serde_json::Value::Null);
                        }
                    }
                    if let Some(dk) = out_dk {
                        obj.insert("dedup_key".into(), serde_json::Value::String(dk));
                    }
                    IpcResponse::ok(req.id, serde_json::Value::Object(obj))
                }
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("queue-cancel task failed: {e}")),
            }
        }
        "queue-flush" => {
            let dry_arg = req
                .args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let force = req
                .args
                .get("force")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let item_id = match req.args.get("id") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_i64() {
                    Some(id) if id > 0 => Some(id),
                    _ => {
                        return IpcResponse::err(
                            req.id,
                            "invalid args.id (expected positive integer)",
                        );
                    }
                },
            };
            let (home, cfg, effective_dry) = {
                let st = ctx.state.lock().await;
                if st.paused {
                    return IpcResponse::err(req.id, "daemon is paused");
                }
                if !st.network_online {
                    return IpcResponse::err(
                        req.id,
                        "offline: no network connectivity (auto-resumes when online)",
                    );
                }
                (
                    st.assistant_home.clone(),
                    st.config.clone(),
                    st.dry_run
                        || dry_arg
                        || task_dry_run_enabled(&st.config, TaskId::JobDigestAndHealth),
                )
            };

            let mut store = match ctx.store_pool.checkout_async(&home).await {
                Ok(s) => s,
                Err(err) => {
                    return IpcResponse::err(req.id, err.to_string());
                }
            };
            let res = match NotifyDispatcher::new()
                .flush_pending_queue_with_options_at(
                    &mut store,
                    &cfg,
                    &home,
                    Local::now(),
                    effective_dry,
                    force,
                    item_id,
                )
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    if matches!(err, CoreError::Db(_)) {
                        store.mark_poisoned();
                        mark_db_integrity_failed(&home);
                    }
                    return IpcResponse::err(req.id, err.to_string());
                }
            };
            if !effective_dry && !res.sent_deliveries.is_empty() {
                crate::scheduler::bind_flushed_interactive_cards(
                    &home,
                    &mut store,
                    &res.sent_deliveries,
                    &Local::now().to_rfc3339(),
                );
            }
            IpcResponse::ok(
                req.id,
                serde_json::json!({
                    "flushed_count": res.flushed_count,
                    "flood_collapsed": res.collapsed,
                    "skipped_outside_window": res.skipped_outside_window,
                    "dry_run": effective_dry,
                }),
            )
        }
        "item_update" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => {
                    return IpcResponse::err(req.id, "invalid or missing args.id");
                }
            };
            let status = match parse_ipc_optional_string(&req.args, "status") {
                Ok(v) => v,
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            let resolution_note = match parse_ipc_optional_string(&req.args, "resolution_note") {
                Ok(v) => v,
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            let snoozed_until = match parse_ipc_optional_string(&req.args, "snoozed_until") {
                Ok(v) => v,
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let now_rfc = Local::now().to_rfc3339();
                let out = store.update_item_status_and_note(
                    id,
                    status.as_deref(),
                    resolution_note.as_deref(),
                    snoozed_until.as_deref(),
                    &now_rfc,
                );
                store.note_result(&out);
                out
            })
            .await;
            match res {
                Ok(Ok(row)) => IpcResponse::ok(req.id, serde_json::json!(row)),
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("item_update task failed: {e}")),
            }
        }
        "promise_update" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => {
                    return IpcResponse::err(req.id, "invalid or missing args.id");
                }
            };
            let status = match parse_ipc_optional_string(&req.args, "status") {
                Ok(v) => v,
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            let resolution_note = match parse_ipc_optional_string(&req.args, "resolution_note") {
                Ok(v) => v,
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let now_rfc = Local::now().to_rfc3339();
                let out = store.update_promise_status_and_note(
                    id,
                    status.as_deref(),
                    resolution_note.as_deref(),
                    &now_rfc,
                );
                store.note_result(&out);
                out
            })
            .await;
            match res {
                Ok(Ok(row)) => IpcResponse::ok(req.id, serde_json::json!(row)),
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("promise_update task failed: {e}")),
            }
        }
        "issue_update" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => {
                    return IpcResponse::err(req.id, "invalid or missing args.id");
                }
            };
            let Some(root_cause_or_fix) = req
                .args
                .get("root_cause_or_fix")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                return IpcResponse::err(req.id, "missing or invalid args.root_cause_or_fix");
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let now_rfc = Local::now().to_rfc3339();
                let out = store.update_recurring_issue_fix(id, &root_cause_or_fix, &now_rfc);
                store.note_result(&out);
                out
            })
            .await;
            match res {
                Ok(Ok(row)) => IpcResponse::ok(req.id, serde_json::json!(row)),
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("issue_update task failed: {e}")),
            }
        }
        "issue_delete" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => {
                    return IpcResponse::err(req.id, "invalid or missing args.id");
                }
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let out = store.delete_recurring_issue(id);
                store.note_result(&out);
                out
            })
            .await;
            match res {
                Ok(Ok(true)) => {
                    IpcResponse::ok(req.id, serde_json::json!({"id": id, "deleted": true}))
                }
                Ok(Ok(false)) => {
                    IpcResponse::err(req.id, format!("recurring issue #{id} not found"))
                }
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("issue_delete task failed: {e}")),
            }
        }
        "persona_rule_upsert" => {
            let Some(bucket) = req
                .args
                .get("audience_bucket")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                return IpcResponse::err(req.id, "missing or invalid args.audience_bucket");
            };
            let Some(category) = req
                .args
                .get("category")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                return IpcResponse::err(req.id, "missing or invalid args.category");
            };
            let Some(rule_text) = req
                .args
                .get("rule_text")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                return IpcResponse::err(req.id, "missing or invalid args.rule_text");
            };
            let Some(status) = req
                .args
                .get("status")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                return IpcResponse::err(req.id, "missing or invalid args.status");
            };
            let source_note = match parse_ipc_optional_string(&req.args, "source_note") {
                Ok(v) => v.unwrap_or_default(),
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let now_rfc = Local::now().to_rfc3339();
                let row = store.upsert_persona_rule(
                    &bucket,
                    &category,
                    &rule_text,
                    &status,
                    1,
                    &source_note,
                    &now_rfc,
                );
                store.note_result(&row);
                let row = row?;
                if let Err(err) =
                    persona_learner::export_local_persona_files(&home, &store, &now_rfc)
                {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "export_local_persona_files failed after persona_rule_upsert"
                    );
                }
                Ok::<_, CoreError>(row)
            })
            .await;
            match res {
                Ok(Ok(row)) => {
                    IpcResponse::ok(req.id, serde_json::json!({"ok": true, "rule": row}))
                }
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("persona_rule_upsert task failed: {e}")),
            }
        }
        "persona_rule_update" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => {
                    return IpcResponse::err(req.id, "invalid or missing args.id");
                }
            };
            let status_opt = match parse_ipc_optional_string(&req.args, "status") {
                Ok(v) => v,
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            let rule_text_opt = match parse_ipc_optional_string(&req.args, "rule_text") {
                Ok(v) => v,
                Err(msg) => return IpcResponse::err(req.id, msg),
            };
            if status_opt.is_none() && rule_text_opt.is_none() {
                return IpcResponse::err(
                    req.id,
                    "at least one of args.status or args.rule_text must be provided",
                );
            }
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let effective_status = match status_opt {
                    Some(s) => s,
                    None => store
                        .get_persona_rule_by_id(id)?
                        .map(|r| r.status)
                        .ok_or_else(|| {
                            CoreError::NotFound(format!("persona rule #{id} not found"))
                        })?,
                };
                let now_rfc = Local::now().to_rfc3339();
                let row = store
                    .update_persona_rule_status(
                        id,
                        &effective_status,
                        rule_text_opt.as_deref(),
                        &now_rfc,
                    )?
                    .ok_or_else(|| CoreError::NotFound(format!("persona rule #{id} not found")))?;
                if let Err(err) =
                    persona_learner::export_local_persona_files(&home, &store, &now_rfc)
                {
                    tracing::warn!(
                        error = %redact(&err.to_string()).text,
                        "export_local_persona_files failed after persona_rule_update"
                    );
                }
                Ok::<_, CoreError>(row)
            })
            .await;
            match res {
                Ok(Ok(row)) => {
                    IpcResponse::ok(req.id, serde_json::json!({"ok": true, "rule": row}))
                }
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("persona_rule_update task failed: {e}")),
            }
        }
        "persona_rule_delete" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => {
                    return IpcResponse::err(req.id, "invalid or missing args.id");
                }
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let deleted = store.delete_persona_rule(id);
                store.note_result(&deleted);
                let deleted = deleted?;
                if deleted {
                    let now_rfc = Local::now().to_rfc3339();
                    if let Err(err) =
                        persona_learner::export_local_persona_files(&home, &store, &now_rfc)
                    {
                        tracing::warn!(
                            error = %redact(&err.to_string()).text,
                            "export_local_persona_files failed after persona_rule_delete"
                        );
                    }
                }
                Ok::<_, CoreError>(deleted)
            })
            .await;
            match res {
                Ok(Ok(true)) => {
                    IpcResponse::ok(req.id, serde_json::json!({"id": id, "deleted": true}))
                }
                Ok(Ok(false)) => IpcResponse::err(req.id, format!("persona rule #{id} not found")),
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("persona_rule_delete task failed: {e}")),
            }
        }
        "rename_voiceprint" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => return IpcResponse::err(req.id, "invalid or missing args.id"),
            };
            let display_name = match req
                .args
                .get("display_name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => s.to_owned(),
                None => return IpcResponse::err(req.id, "invalid or missing args.display_name"),
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let name_for_tx = display_name.clone();
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let now_rfc = Local::now().to_rfc3339();
                let out = store.rename_voiceprint(id, &name_for_tx, &now_rfc);
                store.note_result(&out);
                out
            })
            .await;
            match res {
                Ok(Ok(true)) => IpcResponse::ok(
                    req.id,
                    serde_json::json!({ "id": id, "display_name": display_name, "updated": true }),
                ),
                Ok(Ok(false)) => IpcResponse::err(req.id, format!("voiceprint #{id} not found")),
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("rename_voiceprint task failed: {e}")),
            }
        }
        "delete_voiceprint" => {
            let id = match req.args.get("id").and_then(serde_json::Value::as_i64) {
                Some(v) if v > 0 => v,
                _ => return IpcResponse::err(req.id, "invalid or missing args.id"),
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let out = store.delete_voiceprint(id);
                store.note_result(&out);
                out
            })
            .await;
            match res {
                Ok(Ok(true)) => {
                    IpcResponse::ok(req.id, serde_json::json!({ "id": id, "deleted": true }))
                }
                Ok(Ok(false)) => IpcResponse::err(req.id, format!("voiceprint #{id} not found")),
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("delete_voiceprint task failed: {e}")),
            }
        }
        "bind_voice_speaker" => {
            let record_id = match req
                .args
                .get("record_id")
                .and_then(serde_json::Value::as_i64)
            {
                Some(v) if v > 0 => v,
                _ => return IpcResponse::err(req.id, "invalid or missing args.record_id"),
            };
            let speaker_label = match req
                .args
                .get("speaker_label")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => s.to_owned(),
                None => return IpcResponse::err(req.id, "invalid or missing args.speaker_label"),
            };
            let display_name = match req
                .args
                .get("display_name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => s.to_owned(),
                None => return IpcResponse::err(req.id, "invalid or missing args.display_name"),
            };
            let save_voiceprint = req
                .args
                .get("save_voiceprint")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let explicit_vp_id = match req.args.get("voiceprint_id") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => match v.as_i64() {
                    Some(id) if id > 0 => Some(id),
                    _ => return IpcResponse::err(req.id, "invalid args.voiceprint_id"),
                },
            };
            let home = {
                let st = ctx.state.lock().await;
                st.assistant_home.clone()
            };
            let label_for_tx = speaker_label.clone();
            let name_for_tx = display_name.clone();
            let pool = ctx.store_pool.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mut store = pool.checkout_for_home(&home)?;
                let Some(record) = store.get_voice_record(record_id)? else {
                    return Err(CoreError::NotFound(format!(
                        "voice record #{record_id} not found"
                    )));
                };
                let now_rfc = Local::now().to_rfc3339();
                let mut seg_vp_id: Option<i64> = None;
                let mut seg_embeddings: Vec<Vec<f64>> = Vec::new();
                let mut label_found = false;
                if let Ok(serde_json::Value::Array(arr)) =
                    serde_json::from_str::<serde_json::Value>(&record.segments_json)
                {
                    for entry in arr {
                        let Some(obj) = entry.as_object() else {
                            continue;
                        };
                        if obj.get("speaker_label").and_then(|v| v.as_str())
                            != Some(label_for_tx.as_str())
                        {
                            continue;
                        }
                        label_found = true;
                        if seg_vp_id.is_none() {
                            if let Some(vid) = obj
                                .get("voiceprint_id")
                                .and_then(serde_json::Value::as_i64)
                                .filter(|v| *v > 0)
                            {
                                seg_vp_id = Some(vid);
                            }
                        }
                        if let Some(emb_arr) = obj
                            .get("speaker_embedding")
                            .and_then(serde_json::Value::as_array)
                        {
                            let vec: Vec<f64> = emb_arr
                                .iter()
                                .filter_map(serde_json::Value::as_f64)
                                .filter(|x| x.is_finite())
                                .collect();
                            if !vec.is_empty() && vec.len() == emb_arr.len() {
                                seg_embeddings.push(vec);
                            }
                        }
                    }
                }

                if !label_found {
                    return Err(CoreError::NotFound(format!(
                        "speaker_label '{label_for_tx}' not found in voice record #{record_id}"
                    )));
                }

                let mut resolved_vp_id = explicit_vp_id;
                if let Some(vid) = explicit_vp_id {
                    if save_voiceprint {
                        if !store.rename_voiceprint(vid, &name_for_tx, &now_rfc)? {
                            return Err(CoreError::NotFound(format!(
                                "voiceprint #{vid} not found"
                            )));
                        }
                    } else {
                        let exists = store.list_voiceprints()?.iter().any(|vp| vp.id == vid);
                        if !exists {
                            return Err(CoreError::NotFound(format!(
                                "voiceprint #{vid} not found"
                            )));
                        }
                    }
                } else if save_voiceprint {
                    // Never overwrite an auto-matched voiceprint without explicit voiceprint_id.
                    let _ = seg_vp_id;
                    if let Some(first) = seg_embeddings.first() {
                        let dim = first.len();
                        let matching: Vec<&Vec<f64>> =
                            seg_embeddings.iter().filter(|v| v.len() == dim).collect();
                        let count = matching.len() as f64;
                        let mut avg = vec![0.0_f64; dim];
                        for vec in &matching {
                            for (i, val) in vec.iter().enumerate() {
                                avg[i] += *val;
                            }
                        }
                        for slot in &mut avg {
                            *slot /= count;
                        }
                        let norm = avg.iter().map(|v| v * v).sum::<f64>().sqrt();
                        if norm > 1e-6 {
                            for slot in &mut avg {
                                *slot /= norm;
                            }
                            let emb_json = serde_json::to_string(&avg)?;
                            let new_id =
                                store.insert_voiceprint(&workbench_core::store::NewVoiceprint {
                                    display_name: name_for_tx.clone(),
                                    embedding_json: emb_json,
                                    embedding_dim: i64::try_from(dim).unwrap_or(0),
                                    sample_count: i64::try_from(matching.len()).unwrap_or(1),
                                    source_record_id: Some(record_id),
                                    created_at: now_rfc.clone(),
                                    updated_at: now_rfc.clone(),
                                })?;
                            resolved_vp_id = Some(new_id);
                        }
                    }
                }

                let updated = store.rename_voice_record_speaker(
                    record_id,
                    &label_for_tx,
                    &name_for_tx,
                    resolved_vp_id,
                    &now_rfc,
                )?;
                Ok::<_, CoreError>((updated, resolved_vp_id))
            })
            .await;
            match res {
                Ok(Ok((updated, voiceprint_id))) => IpcResponse::ok(
                    req.id,
                    serde_json::json!({
                        "record_id": record_id,
                        "speaker_label": speaker_label,
                        "display_name": display_name,
                        "voiceprint_id": voiceprint_id,
                        "updated": updated,
                    }),
                ),
                Ok(Err(e)) => IpcResponse::err(req.id, e.to_string()),
                Err(e) => IpcResponse::err(req.id, format!("bind_voice_speaker task failed: {e}")),
            }
        }
        other => IpcResponse::err(req.id, format!("unknown IPC command: {other}")),
    }
}

fn parse_ipc_optional_string(
    args: &serde_json::Value,
    key: &str,
) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("invalid args.{key}: expected string")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn ipc_commands_pause_resume_status_work() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("wb-daemon-test-{nanos}"));
        fs::create_dir_all(&temp).unwrap();
        let cfg_json = serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true, "dry_run": true },
            "llm": { "base_url": "https://api.example.com/v1", "default_model": "gpt-4o-mini" },
            "channels": {}
        });
        fs::write(temp.join("monitor_config.json"), cfg_json.to_string()).unwrap();
        let cfg = Config::load_snapshot(&temp).unwrap();

        let r1 = process_ipc_command_for_test(
            IpcRequest {
                id: "1".into(),
                cmd: "pause".into(),
                args: serde_json::Value::Null,
            },
            &temp,
            cfg.clone(),
        )
        .await;
        assert!(r1.ok);
        assert_eq!(r1.data["paused"], true);

        let persisted = Config::load_snapshot(&temp).unwrap();
        assert!(persisted.global.paused);

        let r2 = process_ipc_command_for_test(
            IpcRequest {
                id: "2".into(),
                cmd: "status".into(),
                args: serde_json::Value::Null,
            },
            &temp,
            persisted,
        )
        .await;
        assert!(r2.ok);
        assert_eq!(r2.data["paused"], true);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn parse_card_action_maps_set_field_and_json_string_action_value() {
        let raw = serde_json::json!({
            "event_id": "evt_demo_1",
            "message_id": "om_demo_card_1",
            "operator_id": "ou_demo_001",
            "token": "tok_demo_1",
            "action_tag": "select_static",
            "action_name": "expense_type",
            "action_value": "{\"kind\":\"invoice_classify\",\"action\":\"set_field\",\"field\":\"expense_type\",\"job_id\":\"42\"}",
            "option": "业务差旅",
            "input_value": null,
            "form_value": null,
            "chat_id": "oc_demo_001",
            "timestamp": "1734680000000"
        });
        let ev: CardActionTriggerEvent = serde_json::from_value(raw).unwrap();
        let route = parse_card_action_route(&ev).unwrap();
        match route {
            ParsedCardRoute::InvoiceClassify { payload } => {
                assert_eq!(payload.job_id, 42);
                assert_eq!(payload.action, "set_field");
                assert_eq!(payload.expense_type.as_deref(), Some("业务差旅"));
                assert_eq!(payload.field.as_deref(), Some("expense_type"));
                assert_eq!(payload.field_value.as_deref(), Some("业务差旅"));
            }
            other => panic!("expected InvoiceClassify, got {other:?}"),
        }
    }

    #[test]
    fn parse_card_action_maps_offset_folder_and_batch_and_voice() {
        let offset_ev: CardActionTriggerEvent = serde_json::from_value(serde_json::json!({
            "event_id": "evt_offset",
            "message_id": "om_demo_2",
            "operator_id": "ou_demo_001",
            "action_value": {
                "kind": "invoice_classify",
                "action": "set_field",
                "field": "offset_folder",
                "job_id": 7
            },
            "option": "高速费抵票"
        }))
        .unwrap();
        match parse_card_action_route(&offset_ev).unwrap() {
            ParsedCardRoute::InvoiceClassify { payload } => {
                assert_eq!(payload.job_id, 7);
                assert_eq!(payload.offset_subkind.as_deref(), Some("高速费抵票"));
                assert_eq!(payload.field.as_deref(), Some("offset_folder"));
                assert_eq!(payload.field_value.as_deref(), Some("高速费抵票"));
            }
            other => panic!("unexpected route: {other:?}"),
        }

        let batch_ev: CardActionTriggerEvent = serde_json::from_value(serde_json::json!({
            "event_id": "evt_batch",
            "message_id": "om_demo_batch",
            "operator_id": "ou_demo_001",
            "action_value": "{\"kind\":\"invoice_batch\",\"action\":\"confirm_submit_batch\",\"batch_id\":\"batch_real_1\"}"
        }))
        .unwrap();
        match parse_card_action_route(&batch_ev).unwrap() {
            ParsedCardRoute::InvoiceBatch { payload } => {
                assert_eq!(payload.action, "confirm_submit_batch");
                assert_eq!(payload.batch_id, "batch_real_1");
            }
            other => panic!("unexpected route: {other:?}"),
        }

        let voice_ev: CardActionTriggerEvent = serde_json::from_value(serde_json::json!({
            "event_id": "evt_voice",
            "message_id": "om_demo_voice",
            "operator_id": "ou_demo_001",
            "token": "tok_voice",
            "action_value": "{\"kind\":\"voice_confirm\",\"action\":\"voice_commit_items\",\"voice_job_id\":\"vj_001\"}"
        }))
        .unwrap();
        match parse_card_action_route(&voice_ev).unwrap() {
            ParsedCardRoute::VoiceConfirm {
                voice_job_id,
                action,
                ..
            } => {
                assert_eq!(voice_job_id, "vj_001");
                assert_eq!(action, "voice_commit_items");
            }
            other => panic!("unexpected route: {other:?}"),
        }
    }

    #[test]
    fn voice_inbox_filter_excludes_archive_dotfiles_tmp_and_non_audio() {
        let voice_dir = PathBuf::from("/var/tmp/demo/voice_inbox");
        let voice_canon = PathBuf::from("/private/var/tmp/demo/voice_inbox");
        let archive_dir = voice_dir.join("archive");
        let archive_canon = voice_canon.join("archive");

        assert!(is_eligible_voice_inbox_path(
            &voice_dir.join("meeting.m4a"),
            &voice_dir,
            &voice_canon,
            &archive_dir,
            &archive_canon
        ));
        assert!(is_eligible_voice_inbox_path(
            &voice_canon.join("sub/memo.WAV"),
            &voice_dir,
            &voice_canon,
            &archive_dir,
            &archive_canon
        ));
        assert!(!is_eligible_voice_inbox_path(
            &archive_canon.join("meeting.m4a"),
            &voice_dir,
            &voice_canon,
            &archive_dir,
            &archive_canon
        ));
        assert!(!is_eligible_voice_inbox_path(
            &voice_dir.join(".hidden.m4a"),
            &voice_dir,
            &voice_canon,
            &archive_dir,
            &archive_canon
        ));
        assert!(!is_eligible_voice_inbox_path(
            &voice_dir.join("copying.m4a.tmp"),
            &voice_dir,
            &voice_canon,
            &archive_dir,
            &archive_canon
        ));
        assert!(!is_eligible_voice_inbox_path(
            &voice_dir.join("notes.txt"),
            &voice_dir,
            &voice_canon,
            &archive_dir,
            &archive_canon
        ));
    }

    #[test]
    fn bounded_ttl_cache_dedup_does_not_evict_on_duplicate() {
        let mut cache = BoundedTtlCache::with_limits(Duration::from_secs(600), 2);
        assert!(cache.insert_if_fresh("k1".into()));
        assert!(cache.insert_if_fresh("k2".into()));
        // Duplicate at capacity must return false and preserve k1.
        assert!(!cache.insert_if_fresh("k2".into()));
        assert!(!cache.insert_if_fresh("k1".into()));
        // Inserting k3 evicts oldest (k1).
        assert!(cache.insert_if_fresh("k3".into()));
        assert_eq!(cache.len(), 2);
        assert!(cache.insert_if_fresh("k1".into()));
    }

    #[test]
    fn extract_im_message_text_handles_plain_and_json_shapes() {
        assert_eq!(
            extract_im_message_text(&serde_json::json!("购买办公咖啡豆")).as_deref(),
            Some("购买办公咖啡豆")
        );
        assert_eq!(
            extract_im_message_text(&serde_json::json!("{\"text\":\"差旅高铁票\"}")).as_deref(),
            Some("差旅高铁票")
        );
        assert_eq!(
            extract_im_message_text(&serde_json::json!({"text": "客户招待餐费"})).as_deref(),
            Some("客户招待餐费")
        );
        assert_eq!(extract_im_message_text(&serde_json::json!("   ")), None);
    }

    #[test]
    fn write_daemon_health_snapshot_populates_rss_fd_and_cold_start_db_integrity() {
        use workbench_core::state::{read_json_or_quarantine, HealthState};

        let make_tmp = |tag: &str| {
            let dir = std::env::temp_dir().join(format!(
                "wb_daemon_health_{tag}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            dir
        };

        // Case 1: Cold start with no assistant.db and no health.json -> db_integrity_ok=true, no DB created, RSS/FD set.
        let home_empty = make_tmp("empty");
        let snap_empty = DaemonHealthSnapshot {
            assistant_home: home_empty.clone(),
            paused: false,
            network_online: true,
            offline_since: String::new(),
            started_at: "2026-12-20T09:00:00+08:00".into(),
            lark_event_pid: 0,
            lark_event_connected: false,
            lark_event_subscribers: BTreeMap::new(),
            lark_event_uptime_sec: 0,
            last_reconnect_at: String::new(),
        };
        write_daemon_health_snapshot(&snap_empty).unwrap();
        let h_empty: HealthState =
            read_json_or_quarantine(&home_empty.join("health.json")).unwrap();
        assert!(h_empty.checks.db_integrity_ok);
        assert!(!home_empty.join("assistant.db").exists());
        assert_eq!(h_empty.daemon.pid, std::process::id());
        assert!(h_empty.daemon.rss_mb > 0.0);
        assert!(h_empty.daemon.fd_count > 0);
        assert_eq!(h_empty.resources.rss_mb, h_empty.daemon.rss_mb);
        assert_eq!(h_empty.resources.open_fds, h_empty.daemon.fd_count);

        // Case 2: Cold start with valid assistant.db -> db_integrity_ok=true and RSS/FD populated.
        let home_valid = make_tmp("valid_db");
        let _store = Store::open(&home_valid.join("assistant.db")).unwrap();
        let snap_valid = DaemonHealthSnapshot {
            assistant_home: home_valid.clone(),
            ..snap_empty
        };
        write_daemon_health_snapshot(&snap_valid).unwrap();
        let h_valid: HealthState =
            read_json_or_quarantine(&home_valid.join("health.json")).unwrap();
        assert!(h_valid.checks.db_integrity_ok);
        assert!(h_valid.daemon.rss_mb > 0.0);
        assert!(h_valid.daemon.fd_count > 0);
        assert_eq!(h_valid.resources.rss_mb, h_valid.daemon.rss_mb);
        assert_eq!(h_valid.resources.open_fds, h_valid.daemon.fd_count);

        // Case 3: Cold start with corrupt assistant.db -> db_integrity_ok=false (fail-closed) and subsequent heartbeat preserves false.
        let home_corrupt = make_tmp("corrupt_db");
        fs::write(home_corrupt.join("assistant.db"), b"not a valid sqlite db").unwrap();
        let snap_corrupt = DaemonHealthSnapshot {
            assistant_home: home_corrupt.clone(),
            paused: false,
            network_online: true,
            offline_since: String::new(),
            started_at: "2026-12-20T09:00:00+08:00".into(),
            lark_event_pid: 0,
            lark_event_connected: false,
            lark_event_subscribers: BTreeMap::new(),
            lark_event_uptime_sec: 0,
            last_reconnect_at: String::new(),
        };
        write_daemon_health_snapshot(&snap_corrupt).unwrap();
        let h_corrupt: HealthState =
            read_json_or_quarantine(&home_corrupt.join("health.json")).unwrap();
        assert!(!h_corrupt.checks.db_integrity_ok);
        assert!(h_corrupt.daemon.rss_mb > 0.0);
        assert!(h_corrupt.daemon.fd_count > 0);

        let snap_corrupt_hb = DaemonHealthSnapshot {
            paused: true,
            ..snap_corrupt
        };
        write_daemon_health_snapshot(&snap_corrupt_hb).unwrap();
        let h_corrupt2: HealthState =
            read_json_or_quarantine(&home_corrupt.join("health.json")).unwrap();
        assert!(h_corrupt2.global_paused);
        assert!(
            !h_corrupt2.checks.db_integrity_ok,
            "subsequent daemon snapshot must not clear an existing db_integrity_ok=false alarm"
        );

        // Case 4: Corrupt health.json + corrupt assistant.db -> quarantines health.json AND sets db_integrity_ok=false!
        let home_both_corrupt = make_tmp("both_corrupt");
        fs::write(home_both_corrupt.join("assistant.db"), b"corrupt sqlite").unwrap();
        fs::write(home_both_corrupt.join("health.json"), b"{not-valid-json").unwrap();
        let snap_both_corrupt = DaemonHealthSnapshot {
            assistant_home: home_both_corrupt.clone(),
            paused: false,
            network_online: true,
            offline_since: String::new(),
            started_at: "2026-12-20T09:00:00+08:00".into(),
            lark_event_pid: 0,
            lark_event_connected: false,
            lark_event_subscribers: BTreeMap::new(),
            lark_event_uptime_sec: 0,
            last_reconnect_at: String::new(),
        };
        write_daemon_health_snapshot(&snap_both_corrupt).unwrap();
        let h_both: HealthState =
            read_json_or_quarantine(&home_both_corrupt.join("health.json")).unwrap();
        assert!(
            !h_both.checks.db_integrity_ok,
            "recovering from corrupt health.json must re-probe assistant.db and set db_integrity_ok=false"
        );

        let _ = fs::remove_dir_all(&home_empty);
        let _ = fs::remove_dir_all(&home_valid);
        let _ = fs::remove_dir_all(&home_corrupt);
        let _ = fs::remove_dir_all(&home_both_corrupt);
    }

    #[test]
    fn persist_paused_flag_preserves_unknown_keys_and_leaks_zero_snapshot_locks() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "wb_daemon_pause_unknown_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&home).unwrap();

        let cfg_json = serde_json::json!({
            "schema_version": 1,
            "future_top_level_key": { "keep": "me", "count": 42 },
            "global": {
                "paused": false,
                "redact_outbound": true,
                "dry_run": true,
                "future_global_flag": "preserved_global_val"
            },
            "llm": {
                "base_url": "https://api.example.com/v1",
                "default_model": "gpt-4o-mini"
            },
            "channels": {
                "custom_future_channel": { "enabled": true }
            }
        });
        fs::write(
            home.join("monitor_config.json"),
            serde_json::to_string_pretty(&cfg_json).unwrap(),
        )
        .unwrap();

        let (paused_cfg, _) = persist_paused_flag(&home, true).unwrap();
        assert!(paused_cfg.global.paused);

        let raw_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(home.join("monitor_config.json")).unwrap())
                .unwrap();
        assert_eq!(raw_after["global"]["paused"], true);
        assert_eq!(
            raw_after["global"]["future_global_flag"],
            "preserved_global_val"
        );
        assert_eq!(raw_after["future_top_level_key"]["keep"], "me");
        assert_eq!(raw_after["future_top_level_key"]["count"], 42);
        assert_eq!(
            raw_after["channels"]["custom_future_channel"]["enabled"],
            true
        );

        let (resumed_cfg, _) = persist_paused_flag(&home, false).unwrap();
        assert!(!resumed_cfg.global.paused);

        let mut lock_names: Vec<String> = fs::read_dir(home.join("locks"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        lock_names.sort();
        assert_eq!(
            lock_names,
            vec!["config_snapshots.lock", "monitor_config.lock"],
            "persist_paused_flag must use unified lock order and leak zero snapshot .lock files"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn dedup_cache_unpoisoned_on_pause_abort_and_executor_drains_inflight() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("wb_daemon_unpoison_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let cfg_json = serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true, "dry_run": false, "paused": false },
            "llm": { "base_url": "https://api.example.com/v1", "default_model": "gpt-4o-mini" },
            "channels": {
                "feishu": { "user_open_id": "ou_demo_001" }
            }
        });
        fs::write(home.join("monitor_config.json"), cfg_json.to_string()).unwrap();
        let cfg = Config::load_snapshot(&home).unwrap();

        let ctx = DaemonContext {
            state: Arc::new(Mutex::new(DaemonState {
                assistant_home: home.clone(),
                config: cfg,
                paused: false,
                network_online: true,
                offline_since: String::new(),
                cli_dry_run: false,
                dry_run: false,
                started_at: Local::now().to_rfc3339(),
                llm_client: None,
                lark_event: LarkEventState::new(),
                voice_cache: BoundedTtlCache::new(),
                next_run_id: 1,
                running_tasks: BTreeMap::new(),
            })),
            config_io_lock: Arc::new(Mutex::new(())),
            supervisor_lock: Arc::new(Mutex::new(())),
            health_write_lock: Arc::new(Mutex::new(())),
            event_executor: KeyedSerialExecutor::new(),
            voice_rescan_needed: Arc::new(AtomicBool::new(false)),
            store_pool: DaemonStorePool::new(),
        };

        // 1. Block "im_dm" worker so the incoming DM event queues behind it.
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let blocker_done = Arc::new(AtomicBool::new(false));
        let blocker_done_bg = Arc::clone(&blocker_done);
        assert!(
            ctx.event_executor
                .enqueue("im_dm".into(), async move {
                    let _ = release_rx.await;
                    blocker_done_bg.store(true, Ordering::SeqCst);
                })
                .await
        );

        let dm_line = serde_json::json!({
            "chat_type": "p2p",
            "sender_type": "user",
            "sender_id": "ou_demo_001",
            "message_id": "om_pause_unpoison_1",
            "message_type": "text",
            "content": "{\"text\":\"报销说明\"}"
        })
        .to_string();
        handle_subscriber_event_line(&ctx, EventSubscriberKind::ImMessage, &dm_line).await;

        // While queued, dedup cache holds the key.
        {
            let mut st = ctx.state.lock().await;
            assert!(!st
                .lark_event
                .dedup_cache
                .insert_if_fresh("im:om_pause_unpoison_1".into()));
            // Pause daemon BEFORE the queued task starts executing!
            st.paused = true;
        }

        // Release blocker and drain executor -> drain waits for both tasks, and queued DM un-poisons dedup cache!
        let _ = release_tx.send(());
        ctx.event_executor.drain(Duration::from_secs(2)).await;
        assert!(blocker_done.load(Ordering::SeqCst));

        {
            let mut st = ctx.state.lock().await;
            assert!(
                st.lark_event
                    .dedup_cache
                    .insert_if_fresh("im:om_pause_unpoison_1".into()),
                "paused abort must remove key from dedup_cache so retry after resume is not poisoned"
            );
            assert!(st.lark_event.dedup_cache.remove("im:om_pause_unpoison_1"));
            assert!(!st.lark_event.dedup_cache.remove("im:om_pause_unpoison_1"));
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn validate_pending_voice_job_ready_fails_closed_and_lazily_hydrates() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "wb_daemon_voice_ready_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(home.join("voice_pending")).unwrap();

        let job = serde_json::json!({
            "voice_job_id": "vj_ready_01",
            "source_ref": "audio:ready.m4a",
            "recorded_date": "2026-12-20",
            "is_short": true,
            "summary_markdown": "- memo",
            "extracted_items": [],
            "extracted_promises": [],
            "card_message_id": "",
            "status": "pending_confirm"
        });
        fs::write(
            home.join("voice_pending/vj_ready_01.json"),
            serde_json::to_string_pretty(&job).unwrap(),
        )
        .unwrap();

        // Unbound job with no DB/notification MUST fail closed!
        assert!(!validate_pending_voice_job_ready(
            &home,
            "vj_ready_01",
            "om_any"
        ));
        assert!(!validate_pending_voice_job_ready(&home, "vj_ready_01", ""));

        // Seed authoritative sent notification row -> lazy hydration binds and enforces exact match!
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let now_rfc = Local::now().to_rfc3339();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    open_message_id, status, created_at, updated_at
                ) VALUES (
                    'voice-confirm-vj_ready_01', 'voice', 'P2', 'Voice', 'Body',
                    'om_hydrated_voice_1', 'sent', ?1, ?1
                )",
                params![now_rfc],
            )
            .unwrap();
        drop(store);

        assert!(!validate_pending_voice_job_ready(
            &home,
            "vj_ready_01",
            "om_wrong"
        ));
        assert!(!validate_pending_voice_job_ready(&home, "vj_ready_01", ""));
        assert!(validate_pending_voice_job_ready(
            &home,
            "vj_ready_01",
            "om_hydrated_voice_1"
        ));

        let persisted: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join("voice_pending/vj_ready_01.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted["card_message_id"], "om_hydrated_voice_1");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn required_connected_tracks_approval_optionality_and_uptime() {
        let mut st = LarkEventState::new();
        assert!(!st.required_connected(false));
        assert!(!st.required_connected(true));
        assert_eq!(st.uptime_sec(), 0);

        st.im.connected = true;
        st.card.connected = true;
        st.refresh_aggregate_connected(false);
        assert!(st.required_connected(false));
        assert!(!st.required_connected(true));
        assert!(!st.all_connected());
        assert!(st.connected_since.is_some());

        // Switching approval_required to true clears connected_since until approval connects
        st.refresh_aggregate_connected(true);
        assert!(st.connected_since.is_none());
        st.approval.connected = true;
        st.refresh_aggregate_connected(true);
        assert!(st.connected_since.is_some());
    }

    #[test]
    fn parse_card_action_route_handles_reply_draft_and_persona_rule_confirm() {
        let draft_ev = CardActionTriggerEvent {
            event_id: "evt_draft_1".into(),
            operator_id: "ou_demo_001".into(),
            token: "ftok_1".into(),
            message_id: "om_draft_1".into(),
            action_name: String::new(),
            action_value: serde_json::json!({
                "kind": "reply_draft",
                "action": "draft_adopt",
                "item_id": 42,
                "dedup_key": "reply-draft-item-42",
                "callback_token": "tok_abc",
                "audience_bucket": "supplier",
                "ai_draft": "Confirmed ETA tomorrow."
            }),
            form_value: serde_json::Value::Null,
            option: String::new(),
            input_value: String::new(),
            timestamp: String::new(),
            ..CardActionTriggerEvent::default()
        };
        match parse_card_action_route(&draft_ev) {
            Some(ParsedCardRoute::ReplyDraft {
                action,
                item_id,
                audience_bucket,
                ai_draft,
                ..
            }) => {
                assert_eq!(action, "draft_adopt");
                assert_eq!(item_id, 42);
                assert_eq!(audience_bucket, "supplier");
                assert_eq!(ai_draft, "Confirmed ETA tomorrow.");
            }
            other => panic!("expected ReplyDraft, got {other:?}"),
        }

        let rule_ev = CardActionTriggerEvent {
            event_id: "evt_rule_1".into(),
            operator_id: "ou_demo_001".into(),
            token: "ftok_2".into(),
            message_id: "om_rule_1".into(),
            action_name: String::new(),
            action_value: serde_json::json!({
                "kind": "persona_rule_confirm",
                "action": "rule_confirm",
                "rule_id": 7,
                "dedup_key": "persona-rule-confirm-7",
                "callback_token": "tok_xyz"
            }),
            form_value: serde_json::Value::Null,
            option: String::new(),
            input_value: String::new(),
            timestamp: String::new(),
            ..CardActionTriggerEvent::default()
        };
        match parse_card_action_route(&rule_ev) {
            Some(ParsedCardRoute::PersonaRuleConfirm {
                action, rule_id, ..
            }) => {
                assert_eq!(action, "rule_confirm");
                assert_eq!(rule_id, 7);
            }
            other => panic!("expected PersonaRuleConfirm, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn capture_dm_card_reply_records_episode_and_resolution_note() {
        let home = std::env::temp_dir().join(format!(
            "wb_dm_reply_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&home).unwrap();
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        let now_rfc = "2026-12-21T12:00:00+08:00";
        let item_id = store
            .insert_item_full(
                None,
                "feishu",
                "oc_team_01",
                "P1",
                "action",
                "",
                "Confirm release date",
                "Need confirmation",
                "feishu:chat:oc_team_01",
                "external_untrusted",
                now_rfc,
                "APP",
                "Reply ETA",
                "OwnerA",
                "",
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    open_message_id, status, created_at, updated_at
                ) VALUES (?1, 'feishu', 'P1', 'Draft', 'We will ship Friday', 'om_card_reply_1', 'sent', ?2, ?2)",
                params![format!("reply-draft-item-{item_id}"), now_rfc],
            )
            .unwrap();

        fs::write(
            home.join("monitor_config.json"),
            r#"{"schema_version":1,"global":{},"llm":{"base_url":"https://api.example.com/v1","default_model":"gpt-4o-mini"},"tasks":{},"channels":{},"groups":{}}"#,
        )
        .unwrap();
        let cfg = Arc::new(Config::load_snapshot(&home).unwrap());
        let ctx = TaskContext {
            assistant_home: home.clone(),
            config: cfg,
            store: Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap())),
            llm: None,
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: false,
            force_digest: false,
            now: Local::now(),
        };
        let captured = capture_dm_card_reply(
            &ctx,
            &mut store,
            "om_user_reply_1",
            "om_card_reply_1",
            "We will ship Thursday instead",
            now_rfc,
        )
        .unwrap();
        let captured = captured.expect("should capture DM card reply");
        assert_eq!(captured.item_id, item_id);
        assert!(captured.is_reply_draft);
        assert!(captured.edit_distance_ratio > 0.0);

        let eps = store.list_behavior_episodes(None, 10).unwrap();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].item_id, Some(item_id));
        assert_eq!(eps[0].user_action, "reply");
        assert_eq!(eps[0].ai_draft, "We will ship Friday");
        assert_eq!(eps[0].user_reply, "We will ship Thursday instead");
        let item = store.get_item_by_id(item_id).unwrap().unwrap();
        assert!(item
            .resolution_note
            .contains("We will ship Thursday instead"));

        // Non-matching parent message returns None cleanly
        assert!(capture_dm_card_reply(
            &ctx,
            &mut store,
            "om_user_reply_2",
            "om_unrelated",
            "hello",
            now_rfc
        )
        .unwrap()
        .is_none());

        let _ = fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn red_team_card_kind_compat_privacy_skip_and_invalid_bucket_fail_closed() {
        // 1. parse_card_action_route accepts both "kind" and legacy "card_kind".
        let legacy_draft_ev = CardActionTriggerEvent {
            event_id: "evt_legacy_1".into(),
            operator_id: "ou_demo_001".into(),
            token: "ftok_l1".into(),
            message_id: "om_legacy_1".into(),
            action_name: String::new(),
            action_value: serde_json::json!({
                "card_kind": "reply_draft",
                "action": "custom_noop",
                "item_id": 9,
                "dedup_key": "reply-draft-item-9",
                "callback_token": "tok_l1",
                "audience_bucket": "supplier"
            }),
            form_value: serde_json::Value::Null,
            option: String::new(),
            input_value: String::new(),
            timestamp: String::new(),
            ..CardActionTriggerEvent::default()
        };
        assert!(matches!(
            parse_card_action_route(&legacy_draft_ev),
            Some(ParsedCardRoute::ReplyDraft { item_id: 9, .. })
        ));
        let legacy_rule_ev = CardActionTriggerEvent {
            event_id: "evt_legacy_2".into(),
            operator_id: "ou_demo_001".into(),
            token: "ftok_l2".into(),
            message_id: "om_legacy_2".into(),
            action_name: String::new(),
            action_value: serde_json::json!({
                "card_kind": "persona_rule_confirm",
                "action": "custom_noop",
                "rule_id": 5,
                "dedup_key": "persona-rule-confirm-5",
                "callback_token": "tok_l2"
            }),
            form_value: serde_json::Value::Null,
            option: String::new(),
            input_value: String::new(),
            timestamp: String::new(),
            ..CardActionTriggerEvent::default()
        };
        assert!(matches!(
            parse_card_action_route(&legacy_rule_ev),
            Some(ParsedCardRoute::PersonaRuleConfirm { rule_id: 5, .. })
        ));

        // 2. Privacy chat DM reply is skipped (never falls back to internal_team).
        let home = std::env::temp_dir().join(format!(
            "wb_rt_daemon_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&home).unwrap();
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        let now_rfc = "2026-12-21T12:00:00+08:00";
        let priv_item_id = store
            .insert_item_full(
                None,
                "wechat",
                "priv_chat_01",
                "P1",
                "action",
                "",
                "Dinner plan",
                "Check schedule",
                "wechat:priv_chat_01:FamilyGroup",
                "external_untrusted",
                now_rfc,
                "HOME",
                "Reply",
                "Relative",
                "",
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    open_message_id, callback_token, callback_expires_at,
                    status, created_at, updated_at
                ) VALUES (?1, 'wechat', 'P1', 'Draft', 'Draft text', 'om_priv_card', 'tok_priv', '2099-01-01T00:00:00Z', 'sent', ?2, ?2)",
                params![format!("reply-draft-item-{priv_item_id}"), now_rfc],
            )
            .unwrap();
        fs::write(
            home.join("monitor_config.json"),
            r#"{"schema_version":1,"global":{"dry_run":false},"llm":{"base_url":"https://api.example.com/v1","default_model":"gpt-4o-mini"},"tasks":{},"channels":{"feishu":{"user_open_id":"ou_demo_owner"}},"groups":{}}"#,
        )
        .unwrap();
        let cfg = Config::load_snapshot(&home).unwrap();
        let ctx = TaskContext {
            assistant_home: home.clone(),
            config: Arc::new(cfg.clone()),
            store: Arc::new(Mutex::new(Store::open(&home.join("assistant.db")).unwrap())),
            llm: None,
            notifier: Arc::new(NotifyDispatcher::new()),
            dry_run: false,
            force_digest: false,
            now: Local::now(),
        };
        let captured = capture_dm_card_reply(
            &ctx,
            &mut store,
            "om_priv_reply",
            "om_priv_card",
            "On my way",
            now_rfc,
        )
        .unwrap();
        assert!(
            captured.is_none(),
            "privacy chat DM reply must be skipped, not recorded as internal_team"
        );
        assert!(store.list_behavior_episodes(None, 10).unwrap().is_empty());

        // 3. ReplyDraft callback with invalid audience_bucket on privacy item fails closed.
        execute_card_route(
            home.clone(),
            cfg,
            None,
            DaemonStorePool::new(),
            ParsedCardRoute::ReplyDraft {
                operator_id: "ou_demo_owner".into(),
                action: "draft_adopt".into(),
                item_id: priv_item_id,
                dedup_key: format!("reply-draft-item-{priv_item_id}"),
                callback_token: "tok_priv".into(),
                feishu_token: "ftok_priv".into(),
                message_id: "om_priv_card".into(),
                audience_bucket: "invalid_bucket".into(),
                ai_draft: "Draft text".into(),
            },
        )
        .await;
        assert!(
            store.list_behavior_episodes(None, 10).unwrap().is_empty(),
            "invalid bucket on privacy item must fail closed without inserting episode"
        );
        assert_eq!(
            store.get_item_by_id(priv_item_id).unwrap().unwrap().status,
            "open",
            "rejected ReplyDraft callback must not mutate item status"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn ipc_socket_guards_refuse_symlink_non_socket_and_bad_external_parent() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("wb-ipc-guard-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let regular = home.join("not_a_socket");
        fs::write(&regular, b"keep").unwrap();
        assert!(remove_socket_if_socket(&regular).is_err());
        assert!(regular.exists());

        let sym = home.join("sym.sock");
        std::os::unix::fs::symlink(&regular, &sym).unwrap();
        assert!(remove_socket_if_socket(&sym).is_err());
        assert!(sym.symlink_metadata().is_ok());

        let ext = std::env::temp_dir().join(format!("wb-ipc-ext-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&ext).unwrap();
        fs::set_permissions(&ext, Permissions::from_mode(0o775)).unwrap();
        assert!(validate_ipc_socket_parent(&ext.join("ipc.sock"), &home).is_err());
        fs::set_permissions(&ext, Permissions::from_mode(0o755)).unwrap();
        assert!(validate_ipc_socket_parent(&ext.join("ipc.sock"), &home).is_ok());
        fs::set_permissions(&ext, Permissions::from_mode(0o700)).unwrap();
        assert!(validate_ipc_socket_parent(&ext.join("ipc.sock"), &home).is_ok());

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&ext);
    }

    #[test]
    fn daemon_store_pool_reuses_and_reopens_on_poison_or_inode_change() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home_a = std::env::temp_dir().join(format!("wb-pool-a-{}-{nanos}", std::process::id()));
        let home_b = std::env::temp_dir().join(format!("wb-pool-b-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&home_a).unwrap();
        fs::create_dir_all(&home_b).unwrap();

        let pool = DaemonStorePool::new();
        {
            let mut s = pool.checkout_for_home(&home_a).unwrap();
            s.set_kv("k1", "v1").unwrap();
        }
        assert_eq!(pool.open_count(), 1);
        assert_eq!(pool.idle_count(), 1);

        // Second checkout reuses the exact pooled connection.
        {
            let s = pool.checkout_for_home(&home_a).unwrap();
            assert_eq!(s.get_kv("k1").unwrap().as_deref(), Some("v1"));
        }
        assert_eq!(pool.open_count(), 1);
        assert_eq!(pool.idle_count(), 1);

        // Per-home isolation: home_b opens its own DB connection.
        {
            let s_b = pool.checkout_for_home(&home_b).unwrap();
            assert!(s_b.get_kv("k1").unwrap().is_none());
        }
        assert_eq!(pool.open_count(), 2);

        // Poisoned connection is discarded on drop and reopened cleanly next time.
        {
            let mut s = pool.checkout_for_home(&home_a).unwrap();
            s.mark_poisoned();
        }
        assert_eq!(pool.open_count(), 2);
        {
            let s = pool.checkout_for_home(&home_a).unwrap();
            assert_eq!(s.get_kv("k1").unwrap().as_deref(), Some("v1"));
        }
        assert_eq!(pool.open_count(), 3);

        // Replacing assistant.db (new inode) invalidates the stale pooled handle.
        let db_a = home_a.join("assistant.db");
        let replaced = home_a.join("assistant_new.db");
        let _ = Store::open(&replaced).unwrap();
        fs::rename(&replaced, &db_a).unwrap();
        {
            let s = pool.checkout_for_home(&home_a).unwrap();
            assert!(
                s.get_kv("k1").unwrap().is_none(),
                "must reopen after inode replacement"
            );
        }
        assert_eq!(pool.open_count(), 4);

        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }

    #[tokio::test]
    async fn im_message_receive_records_monitored_dirty_chats_deduped_and_capped() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!("wb-dirty-kv-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let monitored: Vec<String> = (0..205).map(|i| format!("oc_demo_mon_{i:03}")).collect();
        let cfg_json = serde_json::json!({
            "schema_version": 1,
            "global": { "redact_outbound": true, "dry_run": false, "paused": false },
            "llm": { "base_url": "https://api.example.com/v1", "default_model": "gpt-4o-mini" },
            "channels": {
                "feishu": {
                    "user_open_id": "ou_demo_001",
                    "monitored_chat_ids": monitored
                }
            }
        });
        fs::write(home.join("monitor_config.json"), cfg_json.to_string()).unwrap();
        let cfg = Config::load_snapshot(&home).unwrap();
        let pool = DaemonStorePool::new();
        let ctx = DaemonContext {
            state: Arc::new(Mutex::new(DaemonState {
                assistant_home: home.clone(),
                config: cfg,
                paused: false,
                network_online: true,
                offline_since: String::new(),
                cli_dry_run: false,
                dry_run: false,
                started_at: Local::now().to_rfc3339(),
                llm_client: None,
                lark_event: LarkEventState::new(),
                voice_cache: BoundedTtlCache::new(),
                next_run_id: 1,
                running_tasks: BTreeMap::new(),
            })),
            config_io_lock: Arc::new(Mutex::new(())),
            supervisor_lock: Arc::new(Mutex::new(())),
            health_write_lock: Arc::new(Mutex::new(())),
            event_executor: KeyedSerialExecutor::new(),
            voice_rescan_needed: Arc::new(AtomicBool::new(false)),
            store_pool: pool.clone(),
        };

        // Seed full-sweep timestamp to confirm eviction clears it for the next run.
        {
            let mut s = pool.checkout_for_home(&home).unwrap();
            s.set_kv(FEISHU_LAST_FULL_SWEEP_KV, "2026-12-20T08:30:00+08:00")
                .unwrap();
        }

        // Unmonitored chat is ignored.
        let unmon = serde_json::json!({
            "chat_id": "oc_demo_unmonitored_999",
            "chat_type": "group",
            "sender_type": "user",
            "message_id": "om_unmon_1"
        })
        .to_string();
        handle_subscriber_event_line(&ctx, EventSubscriberKind::ImMessage, &unmon).await;

        // Monitored group chats (with immediate duplicate on oc_demo_mon_000) record generations and cap at 200.
        for cid in std::iter::once(&monitored[0]).chain(monitored.iter()) {
            let line = serde_json::json!({
                "chat_id": cid,
                "chat_type": "group",
                "sender_type": "user",
                "message_id": format!("om_{cid}")
            })
            .to_string();
            handle_subscriber_event_line(&ctx, EventSubscriberKind::ImMessage, &line).await;
        }

        let store = pool.checkout_for_home(&home).unwrap();
        let raw = store.get_kv(FEISHU_DIRTY_CHATS_KV).unwrap().unwrap();
        let map: BTreeMap<String, u64> = serde_json::from_str(&raw).unwrap();
        assert_eq!(map.len(), FEISHU_DIRTY_CHATS_CAP);
        assert!(!map.contains_key("oc_demo_unmonitored_999"));
        assert!(!map.contains_key("oc_demo_mon_000"), "oldest evicted");
        assert!(map.contains_key("oc_demo_mon_204"));
        assert!(
            store.get_kv(FEISHU_LAST_FULL_SWEEP_KV).unwrap().is_none(),
            "eviction past cap must clear feishu_last_full_sweep_at to trigger full sweep"
        );
        assert_eq!(
            pool.open_count(),
            1,
            "dirty chat updates must reuse pooled handle"
        );

        let _ = fs::remove_dir_all(&home);
    }
}
