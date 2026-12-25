use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, ETAG, IF_NONE_MATCH, LINK};
use reqwest::redirect::Policy;
use reqwest::StatusCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use workbench_core::config::{
    is_forbidden_scan_root, normalize_and_resolve_path, resolve_path_template,
};
use workbench_core::llm_client::{same_url_origin, validate_endpoint_url};
use workbench_core::notify::NotifyRequest;
use workbench_core::proc::{run_command, ProcRequest};
use workbench_core::redact::redact;
use workbench_core::rusqlite::params;
use workbench_core::store::{CursorRow, NewEvent};
use workbench_core::CoreError;

use crate::{TaskContext, TaskId, TaskOutcome};

const SOURCE_KEY: &str = "collect_dev";
const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const MAX_GH_SINGLE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_GH_PAGINATED_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_GH_PAGINATED_PAGES: usize = 10;
const MAX_GH_ETAG_LEN: usize = 256;
const MAX_GIT_REF_ENTRIES: usize = 256;
const MAX_GITHUB_REPOS_ALLOWLIST: usize = 50;
const KV_GIT_FP_PREFIX: &str = "dev_git_fp:";
const KV_GH_ETAG_PREFIX: &str = "dev_gh_etag:";
const MAX_REPOS_ENRICH_PER_RUN: usize = 20;
const GITHUB_ENRICH_CONCURRENCY: usize = 4;
const GH_SINGLE_TIMEOUT: Duration = Duration::from_secs(15);
const GH_TIMEOUT_RETRY_DELAY: Duration = Duration::from_millis(500);
const ENRICH_TIME_BUDGET: Duration = Duration::from_secs(55);
const STALE_DOC_DAYS: i64 = 14;
const CURSOR_LOOKBACK_DAYS: i64 = 30;
const MAX_LOCAL_GIT_REPOS_PER_ROOT: usize = 500;
const LOCAL_GIT_CONCURRENCY: usize = 6;
const LOCAL_GIT_SCAN_TIME_BUDGET: Duration = Duration::from_secs(45);
const MAX_GITDIR_FILE_BYTES: u64 = 4096;
const NOISE_DIR_NAMES_LOWER: &[&str] = &[
    "node_modules",
    "target",
    "venv",
    "pods",
    "build",
    "dist",
    "__pycache__",
    "vendor",
    "deriveddata",
    "carthage",
];

const BLACKLISTED_EXACT_COMPONENTS: &[&str] = &[
    "_private",
    "clash",
    "宝塔面板证书",
    "开发者证书",
    "开发证书",
    ".ssh",
    ".gnupg",
    ".lark-cli",
    ".mcp-auth",
];

#[derive(Debug, Deserialize)]
struct GhRepo {
    full_name: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    pushed_at: String,
}

#[derive(Debug, Clone)]
struct DiscoveredRepo {
    full_name: String,
    updated_at: String,
    pushed_at: String,
}

impl DiscoveredRepo {
    fn latest_activity_utc(&self) -> Option<DateTime<Utc>> {
        let pushed = parse_rfc3339_utc(&self.pushed_at);
        let updated = parse_rfc3339_utc(&self.updated_at);
        match (pushed, updated) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GhNotification {
    id: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    subject: GhSubject,
    #[serde(default)]
    repository: GhRepoRef,
    #[serde(default)]
    author: Option<GhUser>,
    #[serde(default)]
    sender: Option<GhUser>,
}

fn is_github_self(author: &str, github_users: &[String], self_aliases: &[String]) -> bool {
    let trimmed = author.trim();
    if trimmed.is_empty() {
        return false;
    }
    github_users.iter().chain(self_aliases.iter()).any(|u| {
        let cand = u.trim();
        !cand.is_empty() && cand.eq_ignore_ascii_case(trimmed)
    })
}

#[derive(Debug, Default, Deserialize)]
struct GhSubject {
    #[serde(default)]
    title: String,
    #[serde(default)]
    r#type: String,
}

#[derive(Debug, Default, Deserialize)]
struct GhRepoRef {
    #[serde(default)]
    full_name: String,
}

#[derive(Debug, Deserialize)]
struct GhUser {
    #[serde(default)]
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhLabel {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct GhIssue {
    number: u64,
    title: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    comments: u64,
    #[serde(default)]
    user: Option<GhUser>,
    #[serde(default)]
    labels: Vec<GhLabel>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct GhAlertPackage {
    #[serde(default)]
    ecosystem: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Default, Deserialize)]
struct GhAlertDependency {
    #[serde(default)]
    package: Option<GhAlertPackage>,
}

#[derive(Debug, Default, Deserialize)]
struct GhSecurityAdvisory {
    #[serde(default)]
    ghsa_id: String,
    #[serde(default)]
    cve_id: Option<String>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    severity: String,
}

#[derive(Debug, Default, Deserialize)]
struct GhSecurityVulnerability {
    #[serde(default)]
    severity: String,
}

#[derive(Debug, Deserialize)]
struct GhDependabotAlert {
    number: u64,
    state: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    dependency: Option<GhAlertDependency>,
    #[serde(default)]
    security_advisory: Option<GhSecurityAdvisory>,
    #[serde(default)]
    security_vulnerability: Option<GhSecurityVulnerability>,
}

#[derive(Debug, Deserialize)]
struct GhWorkflowRunsResponse {
    workflow_runs: Vec<GhWorkflowRun>,
}

#[derive(Debug, Deserialize)]
struct GhWorkflowRun {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    workflow_id: u64,
    #[serde(default)]
    head_branch: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Debug)]
enum GhApiError {
    Skippable,
    BudgetExhausted,
    RateLimitOrAuth(String),
    TimedOut(String),
    Other(String),
}

#[derive(Debug)]
struct RawFeishuMdmRow {
    id: i64,
    occurred_at: String,
    body: String,
}

#[derive(Debug)]
struct PendingMdmAlert {
    source_event_id: i64,
    body: String,
}

#[derive(Debug, Clone)]
struct ProjectsDocInfo {
    path_display: String,
    content_lower: String,
    mtime_utc: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct DiscoveredLocalRepo {
    path: PathBuf,
    repo_id: String,
    leaf_name: String,
}

#[derive(Debug, Default)]
struct CompiledExcludeRules {
    abs_prefixes: Vec<PathBuf>,
    abs_prefixes_lower: Vec<String>,
    rel_prefixes: Vec<String>,
    segment_names: HashSet<String>,
}

fn is_abs_or_template_rule(norm_slashes: &str) -> bool {
    norm_slashes.starts_with('/')
        || norm_slashes == "~"
        || norm_slashes.starts_with("~/")
        || norm_slashes == "$HOME"
        || norm_slashes.starts_with("$HOME/")
        || norm_slashes.starts_with("${HOME}")
        || norm_slashes == "$ASSISTANT_HOME"
        || norm_slashes.starts_with("$ASSISTANT_HOME/")
        || norm_slashes.starts_with("${ASSISTANT_HOME}")
}

fn push_abs_prefix(out: &mut CompiledExcludeRules, path: PathBuf) {
    let lower = path.to_string_lossy().trim_end_matches('/').to_lowercase();
    if !lower.is_empty() && !out.abs_prefixes_lower.contains(&lower) {
        out.abs_prefixes_lower.push(lower);
    }
    if !out.abs_prefixes.contains(&path) {
        out.abs_prefixes.push(path);
    }
}

fn path_matches_lower_prefix(path: &Path, prefix_lower: &str) -> bool {
    let raw = path.to_string_lossy().to_lowercase();
    let cand = raw.trim_end_matches('/');
    cand == prefix_lower
        || (cand.len() > prefix_lower.len()
            && cand.starts_with(prefix_lower)
            && cand.as_bytes()[prefix_lower.len()] == b'/')
}

impl CompiledExcludeRules {
    fn compile(raw_rules: &[String], assistant_home: &Path) -> Self {
        let mut out = Self::default();
        'rules: for raw in raw_rules {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let norm_slashes = trimmed.replace('\\', "/");
            if is_abs_or_template_rule(&norm_slashes) {
                let resolved = resolve_path_template(&norm_slashes, assistant_home);
                let Some(normalized) = normalize_and_resolve_path(&resolved) else {
                    continue;
                };
                if let Ok(canon) = std::fs::canonicalize(&normalized) {
                    if canon != normalized {
                        push_abs_prefix(&mut out, canon);
                    }
                }
                push_abs_prefix(&mut out, normalized);
                continue;
            }

            let mut segs: Vec<String> = Vec::new();
            for part in norm_slashes.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        if segs.pop().is_none() {
                            // Ignore malformed relative rule that escapes above root.
                            continue 'rules;
                        }
                    }
                    other => segs.push(other.to_lowercase()),
                }
            }
            if segs.is_empty() {
                continue;
            }
            if segs.len() == 1 {
                out.segment_names.insert(segs.remove(0));
            } else {
                out.rel_prefixes.push(segs.join("/"));
            }
        }
        out
    }

    fn is_abs_excluded(&self, path: &Path) -> bool {
        if self.abs_prefixes.is_empty() {
            return false;
        }
        let check_one = |p: &Path| {
            self.abs_prefixes.iter().any(|prefix| p.starts_with(prefix))
                || self
                    .abs_prefixes_lower
                    .iter()
                    .any(|prefix_lower| path_matches_lower_prefix(p, prefix_lower))
        };
        if check_one(path) {
            return true;
        }
        if let Some(norm) = normalize_and_resolve_path(path) {
            if norm != path && check_one(&norm) {
                return true;
            }
        }
        false
    }

    fn is_excluded(&self, path: &Path, rel_segments: &[String]) -> bool {
        if self.is_abs_excluded(path) {
            return true;
        }
        if rel_segments
            .iter()
            .any(|seg| self.segment_names.contains(&seg.to_lowercase()))
        {
            return true;
        }
        if !self.rel_prefixes.is_empty() && !rel_segments.is_empty() {
            let rel_lower = rel_segments.join("/").to_lowercase();
            if self.rel_prefixes.iter().any(|prefix| {
                rel_lower == *prefix
                    || (rel_lower.len() > prefix.len()
                        && rel_lower.starts_with(prefix.as_str())
                        && rel_lower.as_bytes()[prefix.len()] == b'/')
            }) {
                return true;
            }
        }
        false
    }
}

/// Checks `dir/.git` using `symlink_metadata` (never following symlinks).
/// Returns `(has_dot_git_entry, is_safe_repo)`.
fn inspect_dot_git(dir: &Path) -> (bool, bool) {
    let dot_git = dir.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
        return (false, false);
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return (true, false);
    }
    if ft.is_dir() {
        return (true, true);
    }
    if ft.is_file() {
        let Ok(file) = std::fs::File::open(&dot_git) else {
            return (true, false);
        };
        let mut buf = Vec::new();
        if file
            .take(MAX_GITDIR_FILE_BYTES)
            .read_to_end(&mut buf)
            .is_err()
        {
            return (true, false);
        }
        let text = String::from_utf8_lossy(&buf);
        let Some(raw_target) = text
            .lines()
            .next()
            .and_then(|line| line.trim().strip_prefix("gitdir:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return (true, false);
        };
        let target_path = Path::new(raw_target);
        let resolved = if target_path.is_relative() {
            dir.join(target_path)
        } else {
            target_path.to_path_buf()
        };
        if is_blacklisted_path(&resolved) {
            return (true, false);
        }
        if let Some(norm) = normalize_and_resolve_path(&resolved) {
            if is_blacklisted_path(&norm) {
                return (true, false);
            }
        }
        return (true, true);
    }
    (true, false)
}

fn discover_local_git_repos(
    root: &Path,
    max_depth: u32,
    exclude_rules: &CompiledExcludeRules,
) -> Vec<DiscoveredLocalRepo> {
    let mut repos: Vec<DiscoveredLocalRepo> = Vec::new();
    let mut queue: VecDeque<(PathBuf, u32, Vec<String>)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0, Vec::new()));

    while let Some((dir, depth, rel_segments)) = queue.pop_front() {
        if repos.len() >= MAX_LOCAL_GIT_REPOS_PER_ROOT {
            tracing::warn!(
                limit = MAX_LOCAL_GIT_REPOS_PER_ROOT,
                "local git repo discovery reached per-root cap"
            );
            break;
        }

        let (has_dot_git, safe_repo) = inspect_dot_git(&dir);
        if has_dot_git {
            if safe_repo {
                let leaf_name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("repo")
                    .to_owned();
                let repo_id = if rel_segments.len() <= 1 {
                    leaf_name.clone()
                } else {
                    rel_segments.join("/")
                };
                repos.push(DiscoveredLocalRepo {
                    path: dir,
                    repo_id,
                    leaf_name,
                });
            }
            continue;
        }

        if depth >= max_depth {
            continue;
        }

        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // Never follow symlinks during traversal (prevents loops and root escapes).
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if NOISE_DIR_NAMES_LOWER.contains(&name.to_ascii_lowercase().as_str()) {
                continue;
            }
            children.push((name, entry.path()));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, child_path) in children {
            if is_blacklisted_path(&child_path) {
                continue;
            }
            let mut next_rel = rel_segments.clone();
            next_rel.push(name);
            if !exclude_rules.is_excluded(&child_path, &next_rel) {
                queue.push_back((child_path, depth + 1, next_rel));
            }
        }
    }

    repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id).then_with(|| a.path.cmp(&b.path)));
    repos
}

fn format_meta_stamp(meta: &std::fs::Metadata) -> Option<String> {
    let mtime_nanos = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(format!(
            "len={}:mt={mtime_nanos}:ct={}.{}:ino={}",
            meta.len(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.ino()
        ))
    }
    #[cfg(not(unix))]
    {
        Some(format!("len={}:mt={mtime_nanos}", meta.len()))
    }
}

fn stamp_or_missing(path: &Path) -> Option<String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return None;
            }
            format_meta_stamp(&meta)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some("missing".to_owned()),
        Err(_) => None,
    }
}

fn collect_refs_tree_fingerprint(
    base_dir: &Path,
    label: &str,
    out: &mut Vec<String>,
    remaining: &mut usize,
) -> Option<()> {
    let root_meta = match std::fs::symlink_metadata(base_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            out.push(format!("{label}=missing"));
            return Some(());
        }
        Err(_) => return None,
    };
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return None;
    }
    out.push(format!("{label}={}", format_meta_stamp(&root_meta)?));

    let mut stack: Vec<(String, PathBuf)> = vec![(label.to_owned(), base_dir.to_path_buf())];
    while let Some((prefix, dir)) = stack.pop() {
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            if *remaining == 0 {
                return None;
            }
            *remaining -= 1;
            entries.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            ));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in entries {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() {
                return None;
            }
            let rel = format!("{prefix}/{name}");
            if meta.file_type().is_dir() {
                out.push(format!("ref:d:{rel}={}", format_meta_stamp(&meta)?));
                stack.push((rel, path));
            } else {
                out.push(format!("ref:f:{rel}={}", format_meta_stamp(&meta)?));
            }
        }
    }
    Some(())
}

// shortcut: detects .git metadata, recursive refs/{heads,remotes}, PROJECTS.md mtime, and
// repo-root dir mtime (catches root-level file create/delete); edits to existing tracked files
// without touching .git or creating/deleting root files wait for the next .git change or cache clear.
fn compute_local_git_fingerprint(
    repo_path: &Path,
    projects_doc: Option<&ProjectsDocInfo>,
) -> Option<String> {
    let dot_git = repo_path.join(".git");
    let dot_git_meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if dot_git_meta.file_type().is_symlink() || !dot_git_meta.file_type().is_dir() {
        // Fail open for worktrees/gitdir files or symlinks.
        return None;
    }

    let mut parts: Vec<String> = Vec::with_capacity(16);
    parts.push(format!("root={}", stamp_or_missing(repo_path)?));
    for name in ["HEAD", "index", "packed-refs"] {
        parts.push(format!("{name}={}", stamp_or_missing(&dot_git.join(name))?));
    }

    let refs_dir = dot_git.join("refs");
    let mut remaining = MAX_GIT_REF_ENTRIES;
    collect_refs_tree_fingerprint(
        &refs_dir.join("heads"),
        "refs/heads",
        &mut parts,
        &mut remaining,
    )?;
    collect_refs_tree_fingerprint(
        &refs_dir.join("remotes"),
        "refs/remotes",
        &mut parts,
        &mut remaining,
    )?;

    match projects_doc {
        Some(doc) => parts.push(format!(
            "doc={}:{}",
            doc.path_display,
            doc.mtime_utc.timestamp_nanos_opt().unwrap_or(0)
        )),
        None => parts.push("doc=none".to_owned()),
    }

    let ref_strs: Vec<&str> = parts.iter().map(String::as_str).collect();
    Some(sha256_hex_prefix16(&ref_strs))
}

struct GitInspectResult {
    events: Vec<NewEvent>,
    new_fp: Option<(String, String)>,
}

async fn inspect_local_git_repo(
    repo: DiscoveredLocalRepo,
    git_bin: &str,
    now_utc: DateTime<Utc>,
    fetched_at: String,
    projects_doc: Option<Arc<ProjectsDocInfo>>,
    can_skip_with_fp: bool,
    cached_fp: Option<String>,
) -> GitInspectResult {
    let mut events = Vec::new();
    if is_blacklisted_path(&repo.path) {
        return GitInspectResult {
            events,
            new_fp: None,
        };
    }

    let current_fp = compute_local_git_fingerprint(&repo.path, projects_doc.as_deref());
    if can_skip_with_fp {
        if let (Some(curr), Some(prev)) = (current_fp.as_deref(), cached_fp.as_deref()) {
            if curr == prev {
                return GitInspectResult {
                    events,
                    new_fp: None,
                };
            }
        }
    }

    let status_out = run_command(ProcRequest {
        program: git_bin,
        args: &[
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain",
        ],
        cwd: Some(&repo.path),
        extra_env: &[],
        timeout: Duration::from_secs(10),
        max_output_bytes: 256 * 1024,
    })
    .await;
    let log_out = run_command(ProcRequest {
        program: git_bin,
        args: &[
            "-c",
            "core.fsmonitor=false",
            "log",
            "-1",
            "--format=%H%x1f%cI%x1f%h %s",
        ],
        cwd: Some(&repo.path),
        extra_env: &[],
        timeout: Duration::from_secs(10),
        max_output_bytes: 32 * 1024,
    })
    .await;
    let rev_out = run_command(ProcRequest {
        program: git_bin,
        args: &[
            "-c",
            "core.fsmonitor=false",
            "rev-list",
            "--left-right",
            "--count",
            "@{u}...HEAD",
        ],
        cwd: Some(&repo.path),
        extra_env: &[],
        timeout: Duration::from_secs(10),
        max_output_bytes: 64 * 1024,
    })
    .await;

    let status_ok = status_out
        .as_ref()
        .is_ok_and(|o| !o.timed_out && o.exit_code == 0);
    let log_ok = log_out
        .as_ref()
        .is_ok_and(|o| !o.timed_out && o.exit_code == 0);
    let rev_timed_out = rev_out.as_ref().is_ok_and(|o| o.timed_out);
    let new_fp = if status_ok && log_ok && !rev_timed_out {
        current_fp.map(|fp| (repo.repo_id.clone(), fp))
    } else {
        None
    };

    let mut status_lines: Vec<String> = status_out
        .as_ref()
        .ok()
        .filter(|o| o.exit_code == 0)
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim_end_matches('\r').to_owned())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();
    status_lines.sort();
    let dirty_lines = status_lines.len();
    let dirty_files_summary = status_lines.join("\n");

    let (head_sha, commit_iso, head_log) = log_out
        .as_ref()
        .ok()
        .filter(|o| o.exit_code == 0)
        .map(|o| {
            let raw = String::from_utf8_lossy(&o.stdout);
            let trimmed = raw.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.is_empty() {
                ("no-head".to_owned(), String::new(), String::new())
            } else {
                let mut parts = trimmed.splitn(3, '\x1f');
                let sha = parts.next().map(str::trim).unwrap_or("");
                let iso = parts.next().map(str::trim).unwrap_or("");
                let summary = parts.next().map(str::trim).unwrap_or("");
                (
                    if sha.is_empty() {
                        "no-head".to_owned()
                    } else {
                        sha.to_owned()
                    },
                    iso.to_owned(),
                    summary
                        .chars()
                        .filter(|c| !c.is_control())
                        .collect::<String>()
                        .trim()
                        .to_owned(),
                )
            }
        })
        .unwrap_or_else(|| ("no-head".to_owned(), String::new(), String::new()));

    let ahead_behind = rev_out
        .as_ref()
        .ok()
        .filter(|o| o.exit_code == 0)
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let has_ahead_behind = ahead_behind
        .split_whitespace()
        .filter_map(|n| n.parse::<u64>().ok())
        .any(|n| n > 0);

    let repo_id = &repo.repo_id;
    if dirty_lines > 0 || has_ahead_behind {
        let hash16 =
            sha256_hex_prefix16(&[repo_id, &head_sha, &dirty_files_summary, &ahead_behind]);
        events.push(NewEvent {
            channel: "local_git".into(),
            chat_id: repo_id.clone(),
            msg_id: format!("git-{repo_id}-{hash16}"),
            sender: "git".into(),
            occurred_at: fetched_at.clone(),
            source_updated_at: fetched_at.clone(),
            fetched_at: fetched_at.clone(),
            provenance: "user_direct".into(),
            body: format!(
                "repo={repo_id} dirty_files={dirty_lines} ahead_behind='{ahead_behind}' head='{head_log}'"
            ),
            source_ref: format!("git:{repo_id}"),
            group_id: String::new(),
            is_self: false,
        });
    }

    if let Some(doc) = projects_doc.as_deref() {
        if let Some(commit_dt_utc) = parse_rfc3339_utc(&commit_iso) {
            let commit_age = now_utc.signed_duration_since(commit_dt_utc);
            let active_within_14d = commit_age <= ChronoDuration::days(STALE_DOC_DAYS)
                && commit_age >= ChronoDuration::days(-1);
            if active_within_14d {
                let is_nested = repo_id != &repo.leaf_name;
                let repo_mentioned = doc_mentions_repo(&doc.content_lower, repo_id)
                    || doc_mentions_repo_impl(&doc.content_lower, &repo.leaf_name, is_nested);
                let mtime_lag = commit_dt_utc.signed_duration_since(doc.mtime_utc);
                let mtime_stale = mtime_lag > ChronoDuration::days(STALE_DOC_DAYS);

                if !repo_mentioned || mtime_stale {
                    let reason = match (!repo_mentioned, mtime_stale) {
                        (true, true) => "repo_unlisted_and_doc_mtime_gt_14d_behind",
                        (true, false) => "repo_unlisted_in_projects_doc",
                        (false, true) => "doc_mtime_gt_14d_behind_latest_commit",
                        (false, false) => "",
                    };
                    let head_short: String = head_sha.chars().take(12).collect();
                    events.push(NewEvent {
                        channel: "local_git".into(),
                        chat_id: repo_id.clone(),
                        msg_id: format!("projects-stale-{repo_id}-{head_sha}"),
                        sender: "projects_doc_guard".into(),
                        occurred_at: commit_iso.clone(),
                        source_updated_at: fetched_at.clone(),
                        fetched_at,
                        provenance: "user_direct".into(),
                        body: format!(
                            "[PROJECTS_DOC_STALE] repo={repo_id} head={head_short} latest_commit={commit_iso} reason={reason} doc={}",
                            doc.path_display
                        ),
                        source_ref: format!("git:{repo_id}"),
                        group_id: String::new(),
                        is_self: false,
                    });
                }
            }
        }
    }

    GitInspectResult { events, new_fp }
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn sha256_hex_prefix16(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            hasher.update(b"\x1f");
        }
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn path_has_blacklisted_component(path: &Path) -> bool {
    for comp in path.components() {
        if let Component::Normal(seg) = comp {
            let lower = seg.to_string_lossy().to_lowercase();
            if BLACKLISTED_EXACT_COMPONENTS
                .iter()
                .any(|blocked| lower == *blocked)
            {
                return true;
            }
            if lower.contains("1password") || lower.contains("开发证书") {
                return true;
            }
        }
    }
    false
}

fn is_blacklisted_path(path: &Path) -> bool {
    if path_has_blacklisted_component(path) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        if path_has_blacklisted_component(&canon) {
            return true;
        }
    }
    false
}

fn is_bot_author(login: &str) -> bool {
    let lower = login.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "dependabot[bot]" | "dependabot-preview[bot]" | "renovate[bot]" | "dependabot" | "renovate"
    ) || lower.starts_with("dependabot[")
        || lower.starts_with("renovate[")
}

fn is_p0_label(label: &str) -> bool {
    let lower = label.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "security" | "bug" | "critical" | "p0") {
        return true;
    }
    if lower.contains("security") || lower.contains("critical") {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "bug" || tok == "p0")
}

fn is_rate_limit_or_auth_error(combined_lower: &str) -> bool {
    combined_lower.contains("rate limit")
        || combined_lower.contains("http 429")
        || combined_lower.contains("(http 429)")
        || combined_lower.contains("http 401")
        || combined_lower.contains("(http 401)")
        || combined_lower.contains("bad credentials")
        || combined_lower.contains("not logged into any github hosts")
        || combined_lower.contains("authentication")
}

fn is_skippable_repo_endpoint_error(combined_lower: &str) -> bool {
    if is_rate_limit_or_auth_error(combined_lower) {
        return false;
    }
    combined_lower.contains("http 403")
        || combined_lower.contains("(http 403)")
        || combined_lower.contains("http 404")
        || combined_lower.contains("(http 404)")
        || combined_lower.contains("http 410")
        || combined_lower.contains("(http 410)")
        || combined_lower.contains("403 forbidden")
        || combined_lower.contains("404 not found")
        || combined_lower.contains("not found")
        || combined_lower.contains("dependabot alerts are disabled")
        || combined_lower.contains("vulnerability alerts are disabled")
        || combined_lower.contains("issues are disabled")
        || combined_lower.contains("resource not accessible")
        || combined_lower.contains("must have admin rights")
        || combined_lower.contains("disabled for this repository")
}

fn is_real_gh_bin(gh_bin: &str) -> bool {
    matches!(
        gh_bin.trim(),
        "gh" | "/opt/homebrew/bin/gh" | "/usr/local/bin/gh"
    )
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

pub fn gh_etag_kv_key(endpoint: &str) -> String {
    format!("{KV_GH_ETAG_PREFIX}{}", sha256_hex_prefix16(&[endpoint]))
}

fn notifications_etag_kv_key(endpoint: &str, allowlist_lower: &HashSet<String>) -> String {
    if allowlist_lower.is_empty() {
        return gh_etag_kv_key(endpoint);
    }
    let mut sorted: Vec<&str> = allowlist_lower.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let scope = sorted.join(",");
    format!(
        "{KV_GH_ETAG_PREFIX}{}",
        sha256_hex_prefix16(&[endpoint, &scope])
    )
}

fn is_safe_gh_endpoint(endpoint: &str) -> bool {
    endpoint.starts_with('/')
        && !endpoint.starts_with("//")
        && !endpoint.contains('\\')
        && !endpoint.bytes().any(|b| b.is_ascii_control())
}

fn sanitize_etag_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_GH_ETAG_LEN {
        return None;
    }
    if trimmed.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn parse_link_next_url(headers: &HeaderMap, base_url: &Url) -> Option<Url> {
    let link_val = headers.get(LINK)?.to_str().ok()?;
    for part in link_val.split(',') {
        let mut segments = part.split(';');
        let raw_url = segments.next()?.trim();
        let is_next = segments.any(|seg| {
            seg.trim()
                .strip_prefix("rel=")
                .map(|v| v.trim().trim_matches('"').eq_ignore_ascii_case("next"))
                .unwrap_or(false)
        });
        if !is_next {
            continue;
        }
        let inner = raw_url.strip_prefix('<')?.strip_suffix('>')?.trim();
        let parsed = Url::parse(inner).ok()?;
        if parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.fragment().is_none()
            && parsed.scheme() == base_url.scheme()
            && same_url_origin(parsed.as_str(), base_url.as_str())
        {
            return Some(parsed);
        }
    }
    None
}

#[derive(Default)]
struct EtagCache {
    cached: BTreeMap<String, String>,
    updated: BTreeMap<String, String>,
}

enum GhHttpResult {
    Modified {
        value: serde_json::Value,
        etag_candidate: Option<(String, String)>,
    },
    NotModified,
}

struct GhHttpClient {
    http: reqwest::Client,
    base_url: Url,
    // Kept private and omitted from Debug so the token never leaks to logs/errors/DB.
    token: String,
    etag_cache: Arc<std::sync::Mutex<EtagCache>>,
}

impl std::fmt::Debug for GhHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GhHttpClient")
            .field("base_url", &self.base_url.as_str())
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl GhHttpClient {
    fn new(
        base_url_str: &str,
        token: String,
        cached_etags: BTreeMap<String, String>,
        allow_insecure_local_test: bool,
        timeout: Duration,
    ) -> Result<Self, CoreError> {
        let base_url = validate_endpoint_url(base_url_str, allow_insecure_local_test)?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .pool_max_idle_per_host(GITHUB_ENRICH_CONCURRENCY)
            .timeout(timeout)
            .user_agent("local-ai-workbench")
            .build()
            .map_err(|e| CoreError::Proc(format!("failed to build GitHub HTTP client: {e}")))?;
        Ok(Self {
            http,
            base_url,
            token,
            etag_cache: Arc::new(std::sync::Mutex::new(EtagCache {
                cached: cached_etags,
                updated: BTreeMap::new(),
            })),
        })
    }

    fn commit_etag(&self, etag_candidate: Option<(String, String)>) {
        if let Some((key, val)) = etag_candidate {
            if let Ok(mut guard) = self.etag_cache.lock() {
                guard.cached.insert(key.clone(), val.clone());
                guard.updated.insert(key, val);
            }
        }
    }

    fn take_updated_etags(&self) -> BTreeMap<String, String> {
        self.etag_cache
            .lock()
            .map(|mut guard| std::mem::take(&mut guard.updated))
            .unwrap_or_default()
    }

    fn build_request_url(&self, endpoint: &str) -> Result<Url, GhApiError> {
        if !is_safe_gh_endpoint(endpoint) {
            return Err(GhApiError::Other(format!(
                "unsafe GitHub endpoint path: {endpoint}"
            )));
        }
        let url = self
            .base_url
            .join(endpoint)
            .map_err(|e| GhApiError::Other(format!("invalid GitHub endpoint {endpoint}: {e}")))?;
        if url.scheme() != self.base_url.scheme()
            || !url.username().is_empty()
            || url.password().is_some()
            || !same_url_origin(url.as_str(), self.base_url.as_str())
        {
            return Err(GhApiError::Other(format!(
                "GitHub endpoint escaped pinned origin: {endpoint}"
            )));
        }
        Ok(url)
    }

    async fn read_bounded_body(
        mut resp: reqwest::Response,
        max_bytes: usize,
        endpoint: &str,
    ) -> Result<Vec<u8>, GhApiError> {
        if let Some(len) = resp.content_length() {
            if len as usize > max_bytes {
                return Err(GhApiError::Other(format!(
                    "GitHub response for {endpoint} exceeded {max_bytes} bytes"
                )));
            }
        }
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| GhApiError::Other(format!("GitHub body read error for {endpoint}: {e}")))?
        {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return Err(GhApiError::Other(format!(
                    "GitHub response for {endpoint} exceeded {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    async fn send_get_json(
        &self,
        url: Url,
        endpoint_label: &str,
        etag_key: Option<&str>,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<(GhHttpResult, HeaderMap), GhApiError> {
        let auth_value = HeaderValue::from_str(&format!("Bearer {}", self.token))
            .map_err(|_| GhApiError::RateLimitOrAuth("invalid GitHub auth token header".into()))?;
        let mut req = self
            .http
            .get(url)
            .timeout(timeout)
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(AUTHORIZATION, auth_value);

        if let Some(key) = etag_key {
            let cached = self
                .etag_cache
                .lock()
                .ok()
                .and_then(|g| g.cached.get(key).cloned());
            if let Some(etag) = cached.as_deref().and_then(sanitize_etag_value) {
                if let Ok(hv) = HeaderValue::from_str(&etag) {
                    req = req.header(IF_NONE_MATCH, hv);
                }
            }
        }

        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                GhApiError::TimedOut(format!("GitHub HTTP {endpoint_label} timed out"))
            } else {
                GhApiError::Other(format!("GitHub HTTP {endpoint_label} failed: {e}"))
            }
        })?;

        let status = resp.status();
        let headers = resp.headers().clone();

        if status == StatusCode::NOT_MODIFIED {
            return Ok((GhHttpResult::NotModified, headers));
        }

        if status == StatusCode::UNAUTHORIZED || status == StatusCode::TOO_MANY_REQUESTS {
            return Err(GhApiError::RateLimitOrAuth(format!(
                "GitHub HTTP {endpoint_label} failed (HTTP {})",
                status.as_u16()
            )));
        }

        if status == StatusCode::FORBIDDEN {
            let rl_zero = headers
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim() == "0");
            if rl_zero {
                return Err(GhApiError::RateLimitOrAuth(format!(
                    "GitHub HTTP {endpoint_label} rate limited (HTTP 403)"
                )));
            }
            let body = Self::read_bounded_body(resp, 32 * 1024, endpoint_label)
                .await
                .unwrap_or_default();
            let lower = String::from_utf8_lossy(&body).to_ascii_lowercase();
            if is_rate_limit_or_auth_error(&lower) {
                return Err(GhApiError::RateLimitOrAuth(format!(
                    "GitHub HTTP {endpoint_label} failed (HTTP 403)"
                )));
            }
            return Err(GhApiError::Skippable);
        }

        if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
            return Err(GhApiError::Skippable);
        }

        if status.is_redirection() {
            return Err(GhApiError::Skippable);
        }

        if !status.is_success() {
            return Err(GhApiError::Other(format!(
                "GitHub HTTP {endpoint_label} failed (HTTP {})",
                status.as_u16()
            )));
        }

        let etag_candidate = etag_key.and_then(|key| {
            let raw = headers.get(ETAG)?.to_str().ok()?;
            Some((key.to_owned(), sanitize_etag_value(raw)?))
        });

        let body = Self::read_bounded_body(resp, max_bytes, endpoint_label).await?;
        if body.iter().all(u8::is_ascii_whitespace) {
            return Ok((
                GhHttpResult::Modified {
                    value: serde_json::Value::Null,
                    etag_candidate,
                },
                headers,
            ));
        }
        let value: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
            GhApiError::Other(format!(
                "invalid GitHub HTTP JSON for {endpoint_label}: {e}"
            ))
        })?;
        Ok((
            GhHttpResult::Modified {
                value,
                etag_candidate,
            },
            headers,
        ))
    }

    async fn fetch_single_json(
        &self,
        endpoint: &str,
        use_etag: bool,
        timeout: Duration,
    ) -> Result<GhHttpResult, GhApiError> {
        let url = self.build_request_url(endpoint)?;
        let key = use_etag.then(|| gh_etag_kv_key(endpoint));
        let (res, _) = self
            .send_get_json(
                url,
                endpoint,
                key.as_deref(),
                timeout,
                MAX_GH_SINGLE_RESPONSE_BYTES,
            )
            .await?;
        Ok(res)
    }

    async fn fetch_paginated_json(
        &self,
        endpoint: &str,
        first_key: Option<&str>,
    ) -> Result<(Option<serde_json::Value>, Option<(String, String)>), CoreError> {
        let mut next_url = Some(
            self.build_request_url(endpoint)
                .map_err(|e| CoreError::Proc(format!("{e:?}")))?,
        );
        let mut first_etag: Option<(String, String)> = None;
        let mut truncated = false;
        let mut collected: Vec<serde_json::Value> = Vec::new();
        let mut page_idx = 0usize;

        while let Some(url) = next_url.take() {
            if page_idx >= MAX_GH_PAGINATED_PAGES {
                truncated = true;
                break;
            }
            let etag_key = if page_idx == 0 { first_key } else { None };
            let (res, headers) = self
                .send_get_json(
                    url,
                    endpoint,
                    etag_key,
                    Duration::from_secs(45),
                    MAX_GH_PAGINATED_RESPONSE_BYTES,
                )
                .await
                .map_err(|e| match e {
                    GhApiError::RateLimitOrAuth(m)
                    | GhApiError::TimedOut(m)
                    | GhApiError::Other(m) => CoreError::Proc(m),
                    GhApiError::Skippable => {
                        CoreError::Proc(format!("GitHub HTTP {endpoint} skipped/not found"))
                    }
                    GhApiError::BudgetExhausted => {
                        CoreError::Proc(format!("GitHub HTTP {endpoint} budget exhausted"))
                    }
                })?;

            match res {
                GhHttpResult::NotModified if page_idx == 0 => {
                    return Ok((None, None));
                }
                GhHttpResult::NotModified => {
                    truncated = true;
                    break;
                }
                GhHttpResult::Modified {
                    value,
                    etag_candidate,
                } => {
                    if page_idx == 0 {
                        first_etag = etag_candidate;
                    }
                    match value {
                        serde_json::Value::Array(items) => collected.extend(items),
                        serde_json::Value::Null => {}
                        _ => {
                            return Err(CoreError::Proc(format!(
                                "invalid GitHub HTTP JSON for {endpoint}: expected array"
                            )));
                        }
                    }
                }
            }
            next_url = parse_link_next_url(&headers, &self.base_url);
            page_idx += 1;
        }

        if truncated {
            first_etag = None;
        }

        Ok((Some(serde_json::Value::Array(collected)), first_etag))
    }
}

async fn resolve_gh_token_via_cli(gh_bin: &str) -> Option<String> {
    let out = run_command(ProcRequest {
        program: gh_bin,
        args: &["auth", "token"],
        cwd: None,
        extra_env: &[],
        timeout: Duration::from_secs(5),
        max_output_bytes: 16 * 1024,
    })
    .await
    .ok()?;
    if out.timed_out || out.exit_code != 0 {
        return None;
    }
    let token = String::from_utf8(out.stdout).ok()?;
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return None;
    }
    Some(trimmed.to_owned())
}

async fn build_gh_http_client(
    gh_bin: &str,
    env_token: Option<&str>,
    cached_etags: BTreeMap<String, String>,
) -> Option<Arc<GhHttpClient>> {
    if !is_real_gh_bin(gh_bin) {
        return None;
    }
    let token = match env_token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) if t.bytes().all(|b| (0x21..=0x7e).contains(&b)) => t.to_owned(),
        Some(_) => return None,
        None => resolve_gh_token_via_cli(gh_bin).await?,
    };
    match GhHttpClient::new(
        GITHUB_API_BASE_URL,
        token,
        cached_etags,
        false,
        GH_SINGLE_TIMEOUT,
    ) {
        Ok(client) => Some(Arc::new(client)),
        Err(err) => {
            tracing::warn!(error = %err, "falling back to gh api subprocess");
            None
        }
    }
}

/// Helper for integration testing `ETag` / `If-None-Match` (`304 Not Modified`) against a
/// strict loopback-only mock HTTP server (`validate_endpoint_url(base_url, true)` blocks
/// non-loopback `http://` hosts).
#[doc(hidden)]
pub async fn probe_gh_endpoint_etag_for_local_test(
    base_url: &str,
    endpoint: &str,
    cached_etag: Option<&str>,
) -> Result<(Option<serde_json::Value>, Option<String>, bool), CoreError> {
    let key = gh_etag_kv_key(endpoint);
    let mut cached = BTreeMap::new();
    if let Some(etag) = cached_etag {
        cached.insert(key, etag.to_owned());
    }
    let client = GhHttpClient::new(
        base_url,
        "test-token".to_owned(),
        cached,
        true,
        Duration::from_secs(5),
    )?;
    match client
        .fetch_single_json(endpoint, true, Duration::from_secs(5))
        .await
    {
        Ok(GhHttpResult::NotModified) => Ok((None, None, true)),
        Ok(GhHttpResult::Modified {
            value,
            etag_candidate,
        }) => {
            let new_etag = etag_candidate.map(|(_, v)| v);
            Ok((Some(value), new_etag, false))
        }
        Err(e) => Err(CoreError::Proc(format!("{e:?}"))),
    }
}

async fn run_gh_api(
    gh_bin: &str,
    endpoint: &str,
    gh_token: Option<&str>,
) -> Result<serde_json::Value, CoreError> {
    let env_slice: Vec<(&str, &str)> = gh_token.map(|t| vec![("GH_TOKEN", t)]).unwrap_or_default();
    let out = run_command(ProcRequest {
        program: gh_bin,
        args: &["api", "--paginate", "--slurp", endpoint],
        cwd: None,
        extra_env: &env_slice,
        timeout: Duration::from_secs(45),
        max_output_bytes: 4 * 1024 * 1024,
    })
    .await?;

    if out.timed_out || out.exit_code != 0 {
        return Err(CoreError::Proc(format!(
            "gh api {endpoint} failed (exit={})",
            out.exit_code
        )));
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Proc(format!("invalid gh api JSON: {e}")))?;
    let items = match val {
        serde_json::Value::Array(items) => items,
        _ => {
            return Err(CoreError::Proc(
                "invalid gh api --slurp JSON: expected array".into(),
            ));
        }
    };
    if items.iter().all(serde_json::Value::is_array) {
        let flattened = items
            .into_iter()
            .filter_map(|v| match v {
                serde_json::Value::Array(page) => Some(page),
                _ => None,
            })
            .flatten()
            .collect();
        Ok(serde_json::Value::Array(flattened))
    } else if items.iter().any(serde_json::Value::is_array) {
        Err(CoreError::Proc(
            "invalid gh api --slurp JSON: mixed page elements".into(),
        ))
    } else {
        Ok(serde_json::Value::Array(items))
    }
}

/// Runs a single-page GitHub API call via reusable `GhHttpClient` (with `ETag`/`If-None-Match`)
/// when available, otherwise falls back to `gh api <endpoint>` (without `--paginate --slurp`).
/// Retries once on transient timeout when sufficient budget remains; never retries auth/rate-limit
/// or non-timeout exit errors.
#[allow(clippy::too_many_arguments)]
async fn run_gh_api_single_with_timeout(
    gh_bin: &str,
    gh_http: Option<&GhHttpClient>,
    endpoint: &str,
    gh_token: Option<&str>,
    deadline: tokio::time::Instant,
    abort_all: &AtomicBool,
    per_attempt_timeout: Duration,
    retry_delay: Duration,
    min_spawn_remaining: Duration,
    min_retry_remaining: Duration,
) -> Result<(Option<serde_json::Value>, Option<(String, String)>), GhApiError> {
    let env_slice: Vec<(&str, &str)> = gh_token.map(|t| vec![("GH_TOKEN", t)]).unwrap_or_default();

    for attempt in 0..=1 {
        if abort_all.load(Ordering::Acquire) {
            return Err(GhApiError::BudgetExhausted);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining < min_spawn_remaining || remaining.is_zero() {
            return Err(GhApiError::BudgetExhausted);
        }
        let timeout = per_attempt_timeout.min(remaining);

        if let Some(client) = gh_http {
            match client.fetch_single_json(endpoint, true, timeout).await {
                Ok(GhHttpResult::NotModified) => return Ok((None, None)),
                Ok(GhHttpResult::Modified {
                    value: serde_json::Value::Null,
                    etag_candidate,
                }) => return Ok((None, etag_candidate)),
                Ok(GhHttpResult::Modified {
                    value,
                    etag_candidate,
                }) => return Ok((Some(value), etag_candidate)),
                Err(GhApiError::TimedOut(msg)) => {
                    if timeout < per_attempt_timeout {
                        return Err(GhApiError::BudgetExhausted);
                    }
                    if attempt == 0 {
                        if abort_all.load(Ordering::Acquire) {
                            return Err(GhApiError::BudgetExhausted);
                        }
                        let after_delay = deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .saturating_sub(retry_delay);
                        if after_delay >= min_retry_remaining {
                            if !retry_delay.is_zero() {
                                tokio::time::sleep(retry_delay).await;
                            }
                            if abort_all.load(Ordering::Acquire) {
                                return Err(GhApiError::BudgetExhausted);
                            }
                            continue;
                        }
                    }
                    return Err(GhApiError::TimedOut(if attempt == 1 {
                        format!("{msg} after retry")
                    } else {
                        msg
                    }));
                }
                Err(err) => return Err(err),
            }
        }

        let out = run_command(ProcRequest {
            program: gh_bin,
            args: &["api", endpoint],
            cwd: None,
            extra_env: &env_slice,
            timeout,
            max_output_bytes: MAX_GH_SINGLE_RESPONSE_BYTES,
        })
        .await
        .map_err(|e| GhApiError::Other(format!("gh api {endpoint} spawn error: {e}")))?;

        if out.timed_out {
            // Clamped by the global enrichment deadline -> clean budget stop, not an endpoint error.
            if timeout < per_attempt_timeout {
                return Err(GhApiError::BudgetExhausted);
            }
            if attempt == 0 {
                if abort_all.load(Ordering::Acquire) {
                    return Err(GhApiError::BudgetExhausted);
                }
                let after_delay = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .saturating_sub(retry_delay);
                if after_delay >= min_retry_remaining {
                    if !retry_delay.is_zero() {
                        tokio::time::sleep(retry_delay).await;
                    }
                    if abort_all.load(Ordering::Acquire) {
                        return Err(GhApiError::BudgetExhausted);
                    }
                    continue;
                }
            }
            let msg = if attempt == 1 {
                format!("gh api {endpoint} timed out after retry")
            } else {
                format!("gh api {endpoint} timed out")
            };
            return Err(GhApiError::TimedOut(msg));
        }

        if out.exit_code != 0 {
            let stderr_str = String::from_utf8_lossy(&out.stderr);
            let stdout_str = String::from_utf8_lossy(&out.stdout);
            let combined_lower = format!("{stderr_str}\n{stdout_str}").to_ascii_lowercase();
            let msg = format!("gh api {endpoint} failed (exit={})", out.exit_code);
            if is_rate_limit_or_auth_error(&combined_lower) {
                return Err(GhApiError::RateLimitOrAuth(msg));
            }
            if is_skippable_repo_endpoint_error(&combined_lower) {
                return Err(GhApiError::Skippable);
            }
            return Err(GhApiError::Other(msg));
        }

        if out.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok((None, None));
        }

        let val: serde_json::Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| GhApiError::Other(format!("invalid gh api JSON for {endpoint}: {e}")))?;
        return Ok((Some(val), None));
    }

    Err(GhApiError::TimedOut(format!(
        "gh api {endpoint} timed out after retry"
    )))
}

struct GhEnrichConfig {
    gh_bin: String,
    gh_http: Option<Arc<GhHttpClient>>,
    gh_token: Option<String>,
    github_orgs: Vec<String>,
    github_users: Vec<String>,
    self_aliases: Vec<String>,
    fetched_at: String,
    per_attempt_timeout: Duration,
    retry_delay: Duration,
    min_spawn_remaining: Duration,
    min_retry_remaining: Duration,
    time_budget: Duration,
    concurrency: usize,
}

async fn enrich_single_repo(
    repo: DiscoveredRepo,
    cfg: &GhEnrichConfig,
    deadline: tokio::time::Instant,
    abort_all: &AtomicBool,
) -> (Vec<NewEvent>, Vec<String>, usize, bool) {
    let mut events = Vec::new();
    let mut errors = Vec::new();
    let mut fetched_count = 0usize;
    let mut any_ok = false;
    let full_name = repo.full_name.as_str();
    let repo_owner = full_name.split('/').next().unwrap_or("");
    let gh_bin = cfg.gh_bin.as_str();
    let gh_http = cfg.gh_http.as_deref();
    let gh_token = cfg.gh_token.as_deref();

    if abort_all.load(Ordering::Acquire) || tokio::time::Instant::now() >= deadline {
        return (events, errors, fetched_count, any_ok);
    }

    // Open issues & PRs (sorted by updated desc so new comments surface immediately)
    let issues_ep =
        format!("/repos/{full_name}/issues?state=open&sort=updated&direction=desc&per_page=30");
    match run_gh_api_single_with_timeout(
        gh_bin,
        gh_http,
        &issues_ep,
        gh_token,
        deadline,
        abort_all,
        cfg.per_attempt_timeout,
        cfg.retry_delay,
        cfg.min_spawn_remaining,
        cfg.min_retry_remaining,
    )
    .await
    {
        Ok((Some(val), etag_candidate)) => match serde_json::from_value::<Vec<GhIssue>>(val) {
            Ok(issues) => {
                any_ok = true;
                if let Some(client) = gh_http {
                    client.commit_etag(etag_candidate);
                }
                for issue in issues {
                    let author = issue.user.as_ref().map(|u| u.login.trim()).unwrap_or("");
                    if is_bot_author(author) {
                        continue;
                    }
                    let is_pr = issue.pull_request.is_some();
                    let is_internal = author.is_empty()
                        || author.eq_ignore_ascii_case(repo_owner)
                        || cfg
                            .github_orgs
                            .iter()
                            .any(|o| o.eq_ignore_ascii_case(author))
                        || cfg
                            .github_users
                            .iter()
                            .any(|u| u.eq_ignore_ascii_case(author));

                    let mut tags = Vec::new();
                    if !is_internal {
                        tags.push(if is_pr {
                            "[GITHUB_EXTERNAL_PR]"
                        } else {
                            "[GITHUB_EXTERNAL_ISSUE]"
                        });
                    } else {
                        tags.push(if is_pr {
                            "[GITHUB_PR]"
                        } else {
                            "[GITHUB_ISSUE]"
                        });
                    }
                    let label_names: Vec<&str> = issue
                        .labels
                        .iter()
                        .map(|l| l.name.trim())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if label_names.iter().any(|l| is_p0_label(l)) {
                        tags.push("[GITHUB_P0]");
                    }

                    let ts_key = if !issue.updated_at.is_empty() {
                        issue.updated_at.as_str()
                    } else if !issue.created_at.is_empty() {
                        issue.created_at.as_str()
                    } else {
                        "open"
                    };
                    let occurred_at = if !issue.updated_at.is_empty() {
                        issue.updated_at.clone()
                    } else if !issue.created_at.is_empty() {
                        issue.created_at.clone()
                    } else {
                        cfg.fetched_at.clone()
                    };
                    let source_ref = if !issue.html_url.is_empty() {
                        issue.html_url.clone()
                    } else {
                        format!("github:{full_name}#{}", issue.number)
                    };
                    let url_suffix = if issue.html_url.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", issue.html_url)
                    };
                    let sender = if author.is_empty() {
                        "github".to_owned()
                    } else {
                        author.to_owned()
                    };

                    fetched_count += 1;
                    let is_self = is_github_self(author, &cfg.github_users, &cfg.self_aliases);
                    events.push(NewEvent {
                        channel: "github".into(),
                        chat_id: full_name.to_owned(),
                        msg_id: format!("gh-issue-{full_name}-{}-{ts_key}", issue.number),
                        sender,
                        occurred_at,
                        source_updated_at: cfg.fetched_at.clone(),
                        fetched_at: cfg.fetched_at.clone(),
                        provenance: if is_self {
                            "user_direct".into()
                        } else {
                            "external_untrusted".into()
                        },
                        body: format!(
                            "{} #{} {} (by {}, comments={}, labels=[{}]){url_suffix}",
                            tags.join(" "),
                            issue.number,
                            issue.title,
                            if author.is_empty() { "unknown" } else { author },
                            issue.comments,
                            label_names.join(",")
                        ),
                        source_ref,
                        group_id: String::new(),
                        is_self,
                    });
                }
            }
            Err(e) => errors.push(format!("repo {full_name} issues parse: {e}")),
        },
        Ok((None, etag_candidate)) => {
            any_ok = true;
            if let Some(client) = gh_http {
                client.commit_etag(etag_candidate);
            }
        }
        Err(GhApiError::Skippable) => {}
        Err(GhApiError::BudgetExhausted) => return (events, errors, fetched_count, any_ok),
        Err(GhApiError::RateLimitOrAuth(m)) => {
            abort_all.store(true, Ordering::Release);
            errors.push(format!("repo {full_name} issues: {m}"));
            return (events, errors, fetched_count, any_ok);
        }
        Err(GhApiError::TimedOut(m)) | Err(GhApiError::Other(m)) => {
            errors.push(format!("repo {full_name} issues: {m}"));
        }
    }

    if abort_all.load(Ordering::Acquire) || tokio::time::Instant::now() >= deadline {
        return (events, errors, fetched_count, any_ok);
    }

    // Open Dependabot security alerts (HTTP 403/404 or disabled alerts cleanly skipped)
    let alerts_ep = format!("/repos/{full_name}/dependabot/alerts?state=open&per_page=10");
    match run_gh_api_single_with_timeout(
        gh_bin,
        gh_http,
        &alerts_ep,
        gh_token,
        deadline,
        abort_all,
        cfg.per_attempt_timeout,
        cfg.retry_delay,
        cfg.min_spawn_remaining,
        cfg.min_retry_remaining,
    )
    .await
    {
        Ok((Some(val), etag_candidate)) => {
            match serde_json::from_value::<Vec<GhDependabotAlert>>(val) {
                Ok(alerts) => {
                    any_ok = true;
                    if let Some(client) = gh_http {
                        client.commit_etag(etag_candidate);
                    }
                    for alert in alerts {
                        if !alert.state.eq_ignore_ascii_case("open") {
                            continue;
                        }
                        let pkg_name = alert
                            .dependency
                            .as_ref()
                            .and_then(|d| d.package.as_ref())
                            .map(|p| {
                                if p.ecosystem.is_empty() {
                                    p.name.clone()
                                } else {
                                    format!("{}:{}", p.ecosystem, p.name)
                                }
                            })
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "unknown-pkg".to_owned());
                        let severity = alert
                            .security_advisory
                            .as_ref()
                            .map(|a| a.severity.trim())
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                alert
                                    .security_vulnerability
                                    .as_ref()
                                    .map(|v| v.severity.trim())
                                    .filter(|s| !s.is_empty())
                            })
                            .unwrap_or("unknown");
                        let summary = alert
                            .security_advisory
                            .as_ref()
                            .map(|a| a.summary.trim())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Dependabot security alert");
                        let advisory_id = alert
                            .security_advisory
                            .as_ref()
                            .and_then(|a| {
                                a.cve_id
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        let g = a.ghsa_id.trim();
                                        if g.is_empty() {
                                            None
                                        } else {
                                            Some(g)
                                        }
                                    })
                            })
                            .unwrap_or("advisory");
                        let p0_prefix = if severity.eq_ignore_ascii_case("critical")
                            || severity.eq_ignore_ascii_case("high")
                        {
                            " [GITHUB_P0]"
                        } else {
                            ""
                        };
                        let ts_key = if !alert.updated_at.is_empty() {
                            alert.updated_at.as_str()
                        } else if !alert.created_at.is_empty() {
                            alert.created_at.as_str()
                        } else {
                            "open"
                        };
                        let occurred_at = if !alert.updated_at.is_empty() {
                            alert.updated_at.clone()
                        } else if !alert.created_at.is_empty() {
                            alert.created_at.clone()
                        } else {
                            cfg.fetched_at.clone()
                        };
                        let source_ref = if !alert.html_url.is_empty() {
                            alert.html_url.clone()
                        } else {
                            format!("github:{full_name}/security/dependabot/{}", alert.number)
                        };

                        fetched_count += 1;
                        events.push(NewEvent {
                        channel: "github".into(),
                        chat_id: full_name.to_owned(),
                        msg_id: format!("gh-sec-alert-{full_name}-{}-{ts_key}", alert.number),
                        sender: "dependabot_security".into(),
                        occurred_at,
                        source_updated_at: cfg.fetched_at.clone(),
                        fetched_at: cfg.fetched_at.clone(),
                        provenance: "external_untrusted".into(),
                        body: format!(
                            "[GITHUB_SECURITY_ALERT]{p0_prefix} [{severity}] #{} {pkg_name}: {summary} ({advisory_id})",
                            alert.number
                        ),
                        source_ref,
                        group_id: String::new(),
                        is_self: false,
                    });
                    }
                }
                Err(e) => errors.push(format!("repo {full_name} dependabot alerts parse: {e}")),
            }
        }
        Ok((None, etag_candidate)) => {
            any_ok = true;
            if let Some(client) = gh_http {
                client.commit_etag(etag_candidate);
            }
        }
        Err(GhApiError::Skippable) => {}
        Err(GhApiError::BudgetExhausted) => return (events, errors, fetched_count, any_ok),
        Err(GhApiError::RateLimitOrAuth(m)) => {
            abort_all.store(true, Ordering::Release);
            errors.push(format!("repo {full_name} dependabot alerts: {m}"));
            return (events, errors, fetched_count, any_ok);
        }
        Err(GhApiError::TimedOut(m)) | Err(GhApiError::Other(m)) => {
            errors.push(format!("repo {full_name} dependabot alerts: {m}"));
        }
    }

    if abort_all.load(Ordering::Acquire) || tokio::time::Instant::now() >= deadline {
        return (events, errors, fetched_count, any_ok);
    }

    // Recent CI workflow runs (JSON object `{ "workflow_runs": [...] }`)
    let runs_ep = format!("/repos/{full_name}/actions/runs?per_page=5");
    match run_gh_api_single_with_timeout(
        gh_bin,
        gh_http,
        &runs_ep,
        gh_token,
        deadline,
        abort_all,
        cfg.per_attempt_timeout,
        cfg.retry_delay,
        cfg.min_spawn_remaining,
        cfg.min_retry_remaining,
    )
    .await
    {
        Ok((Some(val), _)) if !val.is_object() => {
            errors.push(format!(
                "repo {full_name} actions runs: invalid gh api JSON for {runs_ep}: expected object"
            ));
        }
        Ok((Some(val), etag_candidate)) => {
            match serde_json::from_value::<GhWorkflowRunsResponse>(val) {
                Ok(resp) => {
                    any_ok = true;
                    if let Some(client) = gh_http {
                        client.commit_etag(etag_candidate);
                    }
                    let mut ci_evs = detect_consecutive_ci_failures(
                        full_name,
                        &resp.workflow_runs,
                        &cfg.fetched_at,
                    );
                    fetched_count += ci_evs.len();
                    events.append(&mut ci_evs);
                }
                Err(e) => errors.push(format!("repo {full_name} actions runs parse: {e}")),
            }
        }
        Ok((None, etag_candidate)) => {
            any_ok = true;
            if let Some(client) = gh_http {
                client.commit_etag(etag_candidate);
            }
        }
        Err(GhApiError::Skippable) | Err(GhApiError::BudgetExhausted) => {}
        Err(GhApiError::RateLimitOrAuth(m)) => {
            abort_all.store(true, Ordering::Release);
            errors.push(format!("repo {full_name} actions runs: {m}"));
        }
        Err(GhApiError::TimedOut(m)) | Err(GhApiError::Other(m)) => {
            errors.push(format!("repo {full_name} actions runs: {m}"));
        }
    }

    (events, errors, fetched_count, any_ok)
}

async fn enrich_repos_concurrent(
    repos: &[DiscoveredRepo],
    cfg: Arc<GhEnrichConfig>,
) -> (Vec<NewEvent>, Vec<String>, usize, bool) {
    let deadline = tokio::time::Instant::now() + cfg.time_budget;
    let abort_all = Arc::new(AtomicBool::new(false));
    let sem = Arc::new(Semaphore::new(cfg.concurrency.max(1)));
    let mut join_set = JoinSet::new();

    for (repo_idx, repo) in repos.iter().cloned().enumerate() {
        let sem = Arc::clone(&sem);
        let cfg = Arc::clone(&cfg);
        let abort_all = Arc::clone(&abort_all);
        join_set.spawn(async move {
            let _permit = match tokio::time::timeout_at(deadline, sem.acquire_owned()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) | Err(_) => return (repo_idx, Vec::new(), Vec::new(), 0, false),
            };
            if abort_all.load(Ordering::Acquire) || tokio::time::Instant::now() >= deadline {
                return (repo_idx, Vec::new(), Vec::new(), 0, false);
            }
            let (evs, errs, cnt, ok) = enrich_single_repo(repo, &cfg, deadline, &abort_all).await;
            (repo_idx, evs, errs, cnt, ok)
        });
    }

    type RepoEnrichResult = (usize, Vec<NewEvent>, Vec<String>, usize, bool);
    let drain_deadline = deadline + Duration::from_secs(2);
    let mut results: Vec<RepoEnrichResult> = Vec::with_capacity(repos.len());
    let mut drain_errors: Vec<String> = Vec::new();
    loop {
        match tokio::time::timeout_at(drain_deadline, join_set.join_next()).await {
            Ok(Some(Ok(item))) => results.push(item),
            Ok(Some(Err(join_err))) => {
                let msg = format!("github enrichment task failed: {join_err}");
                tracing::warn!(error = %join_err, "github enrichment task panicked or cancelled");
                drain_errors.push(msg);
            }
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    budget_sec = cfg.time_budget.as_secs(),
                    "github enrichment reached drain deadline; aborting remaining tasks"
                );
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                break;
            }
        }
    }

    results.sort_by_key(|(idx, _, _, _, _)| *idx);
    let mut events = Vec::new();
    let mut errors = Vec::new();
    let mut fetched_count = 0usize;
    let mut any_ok = false;
    for (_, mut evs, mut errs, cnt, ok) in results {
        events.append(&mut evs);
        errors.append(&mut errs);
        fetched_count += cnt;
        any_ok |= ok;
    }
    errors.append(&mut drain_errors);
    (events, errors, fetched_count, any_ok)
}

fn detect_consecutive_ci_failures(
    full_name: &str,
    runs: &[GhWorkflowRun],
    fetched_at: &str,
) -> Vec<NewEvent> {
    let mut grouped: BTreeMap<(String, String), Vec<&GhWorkflowRun>> = BTreeMap::new();
    for run in runs {
        if !run.status.eq_ignore_ascii_case("completed") {
            continue;
        }
        let wf_key = if run.workflow_id > 0 {
            format!("wf:{}", run.workflow_id)
        } else if !run.name.trim().is_empty() {
            format!("name:{}", run.name.trim())
        } else {
            "wf:default".to_owned()
        };
        let branch = if run.head_branch.trim().is_empty() {
            "default".to_owned()
        } else {
            run.head_branch.trim().to_owned()
        };
        grouped.entry((wf_key, branch)).or_default().push(run);
    }

    let mut events = Vec::new();
    for ((wf_key, branch), mut group_runs) in grouped {
        group_runs.sort_by(|a, b| {
            let ta = parse_rfc3339_utc(&a.created_at).or_else(|| parse_rfc3339_utc(&a.updated_at));
            let tb = parse_rfc3339_utc(&b.created_at).or_else(|| parse_rfc3339_utc(&b.updated_at));
            tb.cmp(&ta).then_with(|| b.id.cmp(&a.id))
        });

        let consecutive_failures = group_runs
            .iter()
            .take_while(|r| {
                r.conclusion
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("failure"))
            })
            .count();

        if consecutive_failures >= 2 {
            if let Some(latest) = group_runs.first() {
                let wf_label = if latest.name.trim().is_empty() {
                    wf_key.as_str()
                } else {
                    latest.name.trim()
                };
                let occurred_at = if !latest.updated_at.is_empty() {
                    latest.updated_at.clone()
                } else if !latest.created_at.is_empty() {
                    latest.created_at.clone()
                } else {
                    fetched_at.to_owned()
                };
                let source_ref = if !latest.html_url.is_empty() {
                    latest.html_url.clone()
                } else {
                    format!("github:{full_name}/actions/runs/{}", latest.id)
                };
                let url_suffix = if latest.html_url.is_empty() {
                    String::new()
                } else {
                    format!(" {}", latest.html_url)
                };
                events.push(NewEvent {
                    channel: "github".into(),
                    chat_id: full_name.to_owned(),
                    msg_id: format!("gh-ci-fail-{full_name}-{wf_key}-{branch}-{}", latest.id),
                    sender: "github_actions".into(),
                    occurred_at,
                    source_updated_at: fetched_at.to_owned(),
                    fetched_at: fetched_at.to_owned(),
                    provenance: "external_untrusted".into(),
                    body: format!(
                        "[CI_CONSECUTIVE_FAILURE] {full_name} workflow='{wf_label}' branch='{branch}' consecutive_failures={consecutive_failures} latest_run_id={}{url_suffix}",
                        latest.id
                    ),
                    source_ref,
                    group_id: String::new(),
                    is_self: false,
                });
            }
        }
    }

    events
}

fn select_repos_for_enrichment(
    repos: &[DiscoveredRepo],
    prev_cursor: Option<&CursorRow>,
) -> Vec<DiscoveredRepo> {
    let mut unique: Vec<DiscoveredRepo> = Vec::new();
    let mut seen = HashSet::new();
    for repo in repos {
        let key = repo.full_name.to_ascii_lowercase();
        if seen.insert(key) {
            unique.push(repo.clone());
        }
    }

    unique.sort_by(|a, b| {
        b.latest_activity_utc()
            .cmp(&a.latest_activity_utc())
            .then_with(|| a.full_name.cmp(&b.full_name))
    });

    if unique.len() > MAX_REPOS_ENRICH_PER_RUN {
        if let Some(cursor_ts) = prev_cursor.and_then(|c| parse_rfc3339_utc(&c.last_ok_fetched_at))
        {
            let cutoff = cursor_ts - ChronoDuration::days(CURSOR_LOOKBACK_DAYS);
            unique.retain(|r| r.latest_activity_utc().is_none_or(|ts| ts >= cutoff));
        }
        unique.truncate(MAX_REPOS_ENRICH_PER_RUN);
    }

    unique
}

fn doc_mentions_repo(content_lower: &str, repo_name: &str) -> bool {
    doc_mentions_repo_impl(content_lower, repo_name, false)
}

fn doc_mentions_repo_impl(content_lower: &str, repo_name: &str, reject_slash_prefix: bool) -> bool {
    let needle = repo_name.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let is_ident = |ch: char| ch.is_alphanumeric() || ch == '-' || ch == '_';
    let mut start = 0usize;
    while let Some(rel) = content_lower[start..].find(&needle) {
        let pos = start + rel;
        let end = pos + needle.len();
        let prev = content_lower[..pos].chars().next_back();
        let next = content_lower[end..].chars().next();
        let slash_blocked = reject_slash_prefix && prev == Some('/');
        let before_ok = !slash_blocked && prev.is_none_or(|ch| !is_ident(ch));
        let after_ok = next.is_none_or(|ch| !is_ident(ch));
        if before_ok && after_ok {
            return true;
        }
        start = pos + 1;
        while start < content_lower.len() && !content_lower.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

fn load_projects_doc(raw_path: &str, assistant_home: &Path) -> Option<ProjectsDocInfo> {
    use std::io::Read as _;
    const MAX_PROJECTS_DOC_BYTES: u64 = 2 * 1024 * 1024;
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = resolve_path_template(trimmed, assistant_home);
    if is_blacklisted_path(&resolved) {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(target_os = "macos")]
        const NOFOLLOW_NONBLOCK: i32 = 0x0100 | 0x0004;
        #[cfg(not(target_os = "macos"))]
        const NOFOLLOW_NONBLOCK: i32 = 0x0002_0000 | 0x0800;
        opts.custom_flags(NOFOLLOW_NONBLOCK);
    }
    let file = opts.open(&resolved).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut content = String::new();
    file.take(MAX_PROJECTS_DOC_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    if content.len() as u64 > MAX_PROJECTS_DOC_BYTES {
        return None;
    }
    let mtime = meta.modified().ok()?;
    Some(ProjectsDocInfo {
        path_display: resolved.display().to_string(),
        content_lower: content.to_lowercase(),
        mtime_utc: DateTime::<Utc>::from(mtime),
    })
}

#[allow(clippy::too_many_arguments)]
async fn scan_local_git_root(
    root: &Path,
    max_depth: u32,
    exclude_dirs: &[String],
    assistant_home: &Path,
    now_utc: DateTime<Utc>,
    fetched_at: &str,
    projects_doc: Option<&ProjectsDocInfo>,
    seen_canon_paths: &mut HashSet<PathBuf>,
    can_skip_with_fp: bool,
    cached_git_fps: &BTreeMap<String, String>,
) -> (Vec<NewEvent>, Vec<(String, String)>) {
    if !root.exists()
        || is_forbidden_scan_root(root, Some(assistant_home))
        || is_blacklisted_path(root)
    {
        return (Vec::new(), Vec::new());
    }

    let exclude_rules = CompiledExcludeRules::compile(exclude_dirs, assistant_home);
    if exclude_rules.is_abs_excluded(root) {
        return (Vec::new(), Vec::new());
    }

    let root_owned = root.to_path_buf();
    let repos = tokio::task::spawn_blocking(move || {
        discover_local_git_repos(&root_owned, max_depth, &exclude_rules)
    })
    .await
    .unwrap_or_else(|join_err| {
        tracing::warn!(error = %join_err, "local git discovery task failed");
        Vec::new()
    });

    let deadline = tokio::time::Instant::now() + LOCAL_GIT_SCAN_TIME_BUDGET;
    let sem = Arc::new(Semaphore::new(LOCAL_GIT_CONCURRENCY));
    let shared_doc = projects_doc.cloned().map(Arc::new);
    let mut join_set = JoinSet::new();

    for repo in repos {
        let canon = std::fs::canonicalize(&repo.path).unwrap_or_else(|_| repo.path.clone());
        if !seen_canon_paths.insert(canon) {
            continue;
        }
        let sem = Arc::clone(&sem);
        let doc = shared_doc.clone();
        let fetched_owned = fetched_at.to_owned();
        let cached_fp = cached_git_fps.get(&repo.repo_id).cloned();
        join_set.spawn(async move {
            let _permit = match tokio::time::timeout_at(deadline, sem.acquire_owned()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => {
                    return GitInspectResult {
                        events: Vec::new(),
                        new_fp: None,
                    };
                }
                Err(_) => {
                    tracing::warn!(
                        repo = %repo.repo_id,
                        "local git scan time budget reached while waiting for permit"
                    );
                    return GitInspectResult {
                        events: Vec::new(),
                        new_fp: None,
                    };
                }
            };
            inspect_local_git_repo(
                repo,
                "/usr/bin/git",
                now_utc,
                fetched_owned,
                doc,
                can_skip_with_fp,
                cached_fp,
            )
            .await
        });
    }

    let mut events = Vec::new();
    let mut updated_fps = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, join_set.join_next()).await {
            Ok(Some(Ok(mut res))) => {
                events.append(&mut res.events);
                if let Some(fp_entry) = res.new_fp {
                    updated_fps.push(fp_entry);
                }
            }
            Ok(Some(Err(join_err))) => {
                tracing::warn!(error = %join_err, "local git inspection task failed");
            }
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    budget_sec = LOCAL_GIT_SCAN_TIME_BUDGET.as_secs(),
                    "local git scan reached time budget; aborting remaining tasks"
                );
                join_set.abort_all();
                break;
            }
        }
    }
    events.sort_by(|a, b| {
        a.chat_id
            .cmp(&b.chat_id)
            .then_with(|| a.msg_id.cmp(&b.msg_id))
    });
    (events, updated_fps)
}

const MDM_REALTIME_LOOKBACK_HOURS: i64 = 2;
const KV_MDM_NOTIFIED_IDS: &str = "mdm_notified_source_ids";

fn extract_mdm_card_title(first_line: &str) -> Option<&str> {
    let start = first_line.find("title=\"")?;
    let rest = &first_line[start + 7..];
    let end = rest.find('"')?;
    Some(rest[..end].trim())
}

fn strip_bracket_prefix(title: &str) -> &str {
    if let Some(pos) = title.find('】') {
        title[pos + '】'.len_utf8()..].trim()
    } else if let Some(pos) = title.find(']') {
        title[pos + 1..].trim()
    } else {
        title.trim()
    }
}

fn mdm_recovery_topic(body: &str) -> Option<String> {
    let first_line = body.lines().next().unwrap_or(body).trim();
    let probe = extract_mdm_card_title(first_line).unwrap_or(first_line);
    let lower = probe.to_ascii_lowercase();
    if probe.contains("哨兵恢复") {
        return Some("__sentinel__".to_owned());
    }
    if probe.contains("已恢复")
        || probe.contains("恢复通知")
        || probe.contains("恢复正常")
        || lower.contains("resolved")
        || lower.contains("recovered")
    {
        let topic = strip_bracket_prefix(probe);
        if !topic.is_empty() {
            return Some(topic.to_owned());
        }
    }
    None
}

fn mdm_alert_topic(body: &str) -> Option<String> {
    let first_line = body.lines().next().unwrap_or(body).trim();
    let probe = extract_mdm_card_title(first_line).unwrap_or(first_line);
    if probe.contains("哨兵告警") {
        return Some("__sentinel__".to_owned());
    }
    let topic = strip_bracket_prefix(probe);
    if topic.is_empty() {
        None
    } else {
        Some(topic.to_owned())
    }
}

fn parse_rfc3339_ts(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

pub fn parse_mdm_alert_line(body: &str) -> Option<String> {
    let first_line = body.lines().next().unwrap_or(body).trim();
    if first_line.is_empty() {
        return None;
    }

    // Structured Feishu <card title="..."> messages: decide strictly from the card title so
    // routine daily reports ("MDM 每日状态报告" whose body contains "告警回顾") and
    // recovery cards ("【已恢复】..." / "【哨兵恢复】...") are never misclassified as alerts.
    if let Some(title) = extract_mdm_card_title(first_line) {
        let lower_title = title.to_ascii_lowercase();
        if title.contains("每日状态报告")
            || title.contains("状态报告")
            || title.contains("已恢复")
            || title.contains("哨兵恢复")
            || title.contains("恢复正常")
            || title.contains("恢复通知")
            || lower_title.contains("daily status")
            || lower_title.contains("resolved")
            || lower_title.contains("recovered")
        {
            return None;
        }
        let is_active_alert = title.contains("告警")
            || title.contains("异常")
            || title.contains("故障")
            || title.contains("不可用")
            || title.contains("离线")
            || lower_title.contains("p0")
            || lower_title.contains("p1")
            || lower_title.contains("offline")
            || lower_title.contains("error")
            || lower_title.contains("alert")
            || lower_title.contains("critical")
            || lower_title.contains("down");
        if is_active_alert {
            return Some(format!("MDM_ALERT: {first_line}"));
        }
        return None;
    }

    // Plain-text fallback: reject recovery/routine status lines first.
    let lower_first = first_line.to_ascii_lowercase();
    if first_line.contains("每日状态报告")
        || first_line.contains("已恢复")
        || first_line.contains("哨兵恢复")
        || first_line.contains("系统正常")
        || first_line.contains("恢复正常")
        || lower_first.contains("resolved")
        || lower_first.contains("recovered")
    {
        return None;
    }

    let lower = body.to_ascii_lowercase();
    if lower.contains("offline")
        || lower.contains("error")
        || body.contains("离线")
        || body.contains("告警")
        || body.contains("异常")
        || body.contains("故障")
    {
        if first_line.starts_with("MDM_ALERT:") {
            Some(first_line.to_owned())
        } else {
            Some(format!("MDM_ALERT: {first_line}"))
        }
    } else {
        None
    }
}

fn query_recent_feishu_mdm_events(
    conn: &workbench_core::rusqlite::Connection,
    mdm_chat_id: &str,
    since_rfc: &str,
) -> Result<Vec<RawFeishuMdmRow>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, chat_id, msg_id, sender, occurred_at, body, source_ref
         FROM events
         WHERE channel = 'feishu' AND chat_id = ?1 AND occurred_at >= ?2 AND is_self = 0
         ORDER BY occurred_at DESC, id DESC LIMIT 50",
    )?;
    let rows = stmt
        .query_map(params![mdm_chat_id, since_rfc], |r| {
            Ok(RawFeishuMdmRow {
                id: r.get(0)?,
                occurred_at: r.get(4)?,
                body: r.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn load_kv_by_prefix(
    conn: &workbench_core::rusqlite::Connection,
    prefix: &str,
) -> Result<BTreeMap<String, String>, CoreError> {
    let pattern = format!("{prefix}%");
    let mut stmt = conn.prepare("SELECT k, v FROM runtime_kv WHERE k LIKE ?1")?;
    let rows = stmt
        .query_map(params![pattern], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().collect())
}

fn persist_dev_caches(
    store: &mut workbench_core::store::Store,
    updated_git_fps: &[(String, String)],
    gh_http: Option<&GhHttpClient>,
) {
    for (repo_id, fp) in updated_git_fps {
        let key = format!("{KV_GIT_FP_PREFIX}{repo_id}");
        if let Err(err) = store.set_kv(&key, fp) {
            tracing::warn!(repo = %repo_id, error = %err, "failed to persist git fingerprint");
        }
    }
    if let Some(client) = gh_http {
        for (key, etag) in client.take_updated_etags() {
            if let Err(err) = store.set_kv(&key, &etag) {
                tracing::warn!(key = %key, error = %err, "failed to persist GitHub ETag");
            }
        }
    }
}

pub async fn run(ctx: &TaskContext) -> Result<TaskOutcome, CoreError> {
    let dcfg = &ctx.config.channels.dev;
    let mdm_chat_id = ctx.config.channels.feishu.mdm_chat_id.trim();
    if dcfg.github_orgs.is_empty()
        && dcfg.github_users.is_empty()
        && dcfg.github_repos.is_empty()
        && dcfg.local_git_roots.is_empty()
        && !dcfg.include_participating
        && mdm_chat_id.is_empty()
    {
        return Ok(TaskOutcome::skipped(
            TaskId::CollectDev,
            "dev channels not configured",
        ));
    }

    let now_utc = ctx.now.with_timezone(&Utc);
    let fetched_at = ctx.now.to_rfc3339();
    let gh_bin = ctx.config.channels.integrations.gh_bin.as_str();
    let gh_token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let (prev_cursor, cached_git_fps, cached_gh_etags) = {
        let store = ctx.store.lock().await;
        let cursor = store.get_cursor(SOURCE_KEY)?;
        let raw_fps = if dcfg.local_git_roots.is_empty() {
            BTreeMap::new()
        } else {
            load_kv_by_prefix(store.connection(), KV_GIT_FP_PREFIX)?
        };
        let fps = raw_fps
            .into_iter()
            .filter_map(|(k, v)| {
                k.strip_prefix(KV_GIT_FP_PREFIX)
                    .map(|id| (id.to_owned(), v))
            })
            .collect::<BTreeMap<_, _>>();
        let etags = load_kv_by_prefix(store.connection(), KV_GH_ETAG_PREFIX)?;
        (cursor, fps, etags)
    };
    let can_skip_git_with_fp = prev_cursor.is_some();

    let gh_enabled = !dcfg.github_orgs.is_empty()
        || !dcfg.github_users.is_empty()
        || !dcfg.github_repos.is_empty()
        || dcfg.include_participating;
    let gh_http = if gh_enabled {
        build_gh_http_client(gh_bin, gh_token.as_deref(), cached_gh_etags).await
    } else {
        None
    };

    let mut events = Vec::new();
    let mut fetched_count = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut any_gh_attempted = false;
    let mut any_gh_succeeded = false;
    let mut discovered_repos: Vec<DiscoveredRepo> = Vec::new();
    let mut repo_allowlist_lower: HashSet<String> = HashSet::new();
    let mut updated_git_fps: Vec<(String, String)> = Vec::new();

    // 1. Repository discovery: explicit `github_repos` allowlist short-circuits org/user enumeration.
    if !dcfg.github_repos.is_empty() {
        for raw_slug in &dcfg.github_repos {
            let trimmed = raw_slug.trim();
            if !is_valid_github_repo_slug(trimmed) {
                errors.push(format!("invalid github_repos entry skipped: '{trimmed}'"));
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if repo_allowlist_lower.insert(key) {
                discovered_repos.push(DiscoveredRepo {
                    full_name: trimmed.to_owned(),
                    updated_at: String::new(),
                    pushed_at: String::new(),
                });
            }
        }
        if discovered_repos.len() > MAX_GITHUB_REPOS_ALLOWLIST {
            discovered_repos.truncate(MAX_GITHUB_REPOS_ALLOWLIST);
        }
    } else {
        for org in &dcfg.github_orgs {
            any_gh_attempted = true;
            let ep = format!("/orgs/{org}/repos?per_page=100");
            let res = match gh_http.as_deref() {
                Some(client) => client
                    .fetch_paginated_json(&ep, None)
                    .await
                    .map(|(v, _)| v.unwrap_or(serde_json::Value::Array(Vec::new()))),
                None => run_gh_api(gh_bin, &ep, gh_token.as_deref()).await,
            };
            match res {
                Ok(val) => {
                    any_gh_succeeded = true;
                    let repos: Vec<GhRepo> = serde_json::from_value(val).map_err(|e| {
                        CoreError::Proc(format!("invalid gh org repos JSON for {org}: {e}"))
                    })?;
                    fetched_count += repos.len();
                    for r in repos {
                        discovered_repos.push(DiscoveredRepo {
                            full_name: r.full_name.clone(),
                            updated_at: r.updated_at.clone(),
                            pushed_at: r.pushed_at.clone(),
                        });
                        events.push(NewEvent {
                            channel: "github".into(),
                            chat_id: r.full_name.clone(),
                            msg_id: format!("repo-sync-{}-{}", r.full_name, r.updated_at),
                            sender: org.clone(),
                            occurred_at: if r.updated_at.is_empty() {
                                fetched_at.clone()
                            } else {
                                r.updated_at
                            },
                            source_updated_at: fetched_at.clone(),
                            fetched_at: fetched_at.clone(),
                            provenance: "external_untrusted".into(),
                            body: format!("Discovered org repo {}", r.full_name),
                            source_ref: format!("github:{}", r.full_name),
                            group_id: String::new(),
                            is_self: false,
                        });
                    }
                }
                Err(e) => errors.push(format!("org {org}: {e}")),
            }
        }

        for user in &dcfg.github_users {
            any_gh_attempted = true;
            let ep = format!("/users/{user}/repos?per_page=100");
            let res = match gh_http.as_deref() {
                Some(client) => client
                    .fetch_paginated_json(&ep, None)
                    .await
                    .map(|(v, _)| v.unwrap_or(serde_json::Value::Array(Vec::new()))),
                None => run_gh_api(gh_bin, &ep, gh_token.as_deref()).await,
            };
            match res {
                Ok(val) => {
                    any_gh_succeeded = true;
                    let repos: Vec<GhRepo> = serde_json::from_value(val).map_err(|e| {
                        CoreError::Proc(format!("invalid gh user repos JSON for {user}: {e}"))
                    })?;
                    fetched_count += repos.len();
                    for r in repos {
                        discovered_repos.push(DiscoveredRepo {
                            full_name: r.full_name.clone(),
                            updated_at: r.updated_at.clone(),
                            pushed_at: r.pushed_at.clone(),
                        });
                        events.push(NewEvent {
                            channel: "github".into(),
                            chat_id: r.full_name.clone(),
                            msg_id: format!("repo-sync-{}-{}", r.full_name, r.updated_at),
                            sender: user.clone(),
                            occurred_at: if r.updated_at.is_empty() {
                                fetched_at.clone()
                            } else {
                                r.updated_at
                            },
                            source_updated_at: fetched_at.clone(),
                            fetched_at: fetched_at.clone(),
                            provenance: "external_untrusted".into(),
                            body: format!("Discovered user repo {}", r.full_name),
                            source_ref: format!("github:{}", r.full_name),
                            group_id: String::new(),
                            is_self: false,
                        });
                    }
                }
                Err(e) => errors.push(format!("user {user}: {e}")),
            }
        }
    }

    // 1b. Per-repo deep monitoring: open issues/PRs, Dependabot security alerts, consecutive CI failures
    let repos_to_enrich = if !dcfg.github_repos.is_empty() {
        discovered_repos.clone()
    } else {
        select_repos_for_enrichment(&discovered_repos, prev_cursor.as_ref())
    };
    if !repos_to_enrich.is_empty() {
        any_gh_attempted = true;
        let enrich_cfg = Arc::new(GhEnrichConfig {
            gh_bin: gh_bin.to_owned(),
            gh_http: gh_http.clone(),
            gh_token: gh_token.clone(),
            github_orgs: dcfg.github_orgs.clone(),
            github_users: dcfg.github_users.clone(),
            self_aliases: ctx.config.persona.self_aliases.clone(),
            fetched_at: fetched_at.clone(),
            per_attempt_timeout: GH_SINGLE_TIMEOUT,
            retry_delay: GH_TIMEOUT_RETRY_DELAY,
            min_spawn_remaining: Duration::from_millis(500),
            min_retry_remaining: Duration::from_secs(2),
            time_budget: ENRICH_TIME_BUDGET,
            concurrency: GITHUB_ENRICH_CONCURRENCY,
        });
        let (mut enrich_events, mut enrich_errors, enrich_fetched, enrich_ok) =
            enrich_repos_concurrent(&repos_to_enrich, enrich_cfg).await;
        any_gh_succeeded |= enrich_ok;
        fetched_count += enrich_fetched;
        events.append(&mut enrich_events);
        errors.append(&mut enrich_errors);
    }

    // 2. Participating notifications (filter dependabot & renovate, skip non-failure ci_activity)
    if dcfg.include_participating {
        any_gh_attempted = true;
        let notif_ep = "/notifications?participating=true";
        let notif_etag_key = notifications_etag_kv_key(notif_ep, &repo_allowlist_lower);
        let notif_res = match gh_http.as_deref() {
            Some(client) => {
                client
                    .fetch_paginated_json(notif_ep, Some(&notif_etag_key))
                    .await
            }
            None => run_gh_api(gh_bin, notif_ep, gh_token.as_deref())
                .await
                .map(|v| (Some(v), None)),
        };
        match notif_res {
            Ok((None, _)) => {
                // 304 Not Modified: 0 new notifications, 0 subprocess spawns.
                any_gh_succeeded = true;
            }
            Ok((Some(val), etag_candidate)) => {
                any_gh_succeeded = true;
                let notifs: Vec<GhNotification> = serde_json::from_value(val)
                    .map_err(|e| CoreError::Proc(format!("invalid gh notifications JSON: {e}")))?;
                if let Some(client) = gh_http.as_deref() {
                    client.commit_etag(etag_candidate);
                }
                for n in notifs {
                    if !repo_allowlist_lower.is_empty()
                        && !repo_allowlist_lower
                            .contains(&n.repository.full_name.to_ascii_lowercase())
                    {
                        continue;
                    }
                    let lower_title = n.subject.title.to_ascii_lowercase();
                    if lower_title.contains("dependabot") || lower_title.contains("renovate") {
                        continue;
                    }
                    if dcfg.ignore_ci_activity
                        && n.reason == "ci_activity"
                        && !lower_title.contains("fail")
                    {
                        continue;
                    }
                    fetched_count += 1;
                    let notif_actor = n
                        .sender
                        .as_ref()
                        .or(n.author.as_ref())
                        .map(|u| u.login.trim())
                        .unwrap_or("");
                    let is_self = is_github_self(
                        notif_actor,
                        &dcfg.github_users,
                        &ctx.config.persona.self_aliases,
                    );
                    events.push(NewEvent {
                        channel: "github".into(),
                        chat_id: n.repository.full_name.clone(),
                        msg_id: format!("notif-{}", n.id),
                        sender: if !notif_actor.is_empty() {
                            notif_actor.to_owned()
                        } else {
                            n.reason.clone()
                        },
                        occurred_at: if n.updated_at.is_empty() {
                            fetched_at.clone()
                        } else {
                            n.updated_at
                        },
                        source_updated_at: fetched_at.clone(),
                        fetched_at: fetched_at.clone(),
                        provenance: if is_self {
                            "user_direct".into()
                        } else {
                            "external_untrusted".into()
                        },
                        body: format!("[{}] {}", n.subject.r#type, n.subject.title),
                        source_ref: format!("github:{}", n.repository.full_name),
                        group_id: String::new(),
                        is_self,
                    });
                }
            }
            Err(e) => errors.push(format!("notifications: {e}")),
        }
    }

    // 3. Local Git read-only scans (with blacklist guard, mtime short-circuit, state-hash dedup, and PROJECTS.md staleness)
    let projects_doc = load_projects_doc(&dcfg.projects_doc_path, &ctx.assistant_home);
    let mut seen_canon_paths: HashSet<PathBuf> = HashSet::new();
    for root in &dcfg.local_git_roots {
        let resolved_root = resolve_path_template(root, &ctx.assistant_home);
        let (mut git_evs, mut fps) = scan_local_git_root(
            &resolved_root,
            dcfg.local_git_max_depth,
            &dcfg.local_git_exclude_dirs,
            &ctx.assistant_home,
            now_utc,
            &fetched_at,
            projects_doc.as_ref(),
            &mut seen_canon_paths,
            can_skip_git_with_fp,
            &cached_git_fps,
        )
        .await;
        fetched_count += git_evs.len();
        events.append(&mut git_evs);
        updated_git_fps.append(&mut fps);
    }

    // 4. MDM structured card parsing from recent raw Feishu MDM events ONLY (zero self-amplification,
    //    strictly bounded to the last 2 hours, suppressing routine reports and already-recovered blips).
    let mut pending_mdm_alerts: Vec<PendingMdmAlert> = Vec::new();
    if !mdm_chat_id.is_empty() {
        let mdm_since = (ctx.now - ChronoDuration::hours(MDM_REALTIME_LOOKBACK_HOURS)).to_rfc3339();
        let recent = {
            let store = ctx.store.lock().await;
            query_recent_feishu_mdm_events(store.connection(), mdm_chat_id, &mdm_since)?
        };
        let mut latest_recovery_by_topic: BTreeMap<String, i64> = BTreeMap::new();
        for ev in &recent {
            if let (Some(topic), Some(ts)) = (
                mdm_recovery_topic(&ev.body),
                parse_rfc3339_ts(&ev.occurred_at),
            ) {
                latest_recovery_by_topic
                    .entry(topic)
                    .and_modify(|prev| *prev = (*prev).max(ts))
                    .or_insert(ts);
            }
        }
        for ev in recent {
            if let Some(alert) = parse_mdm_alert_line(&ev.body) {
                let msg_id = format!("mdm-parsed-{}", ev.id);
                fetched_count += 1;
                let recovered = match (mdm_alert_topic(&ev.body), parse_rfc3339_ts(&ev.occurred_at))
                {
                    (Some(topic), Some(alert_ts)) => latest_recovery_by_topic
                        .get(&topic)
                        .is_some_and(|rec_ts| *rec_ts >= alert_ts),
                    _ => false,
                };
                if !recovered {
                    pending_mdm_alerts.push(PendingMdmAlert {
                        source_event_id: ev.id,
                        body: alert.clone(),
                    });
                }
                events.push(NewEvent {
                    channel: "mdm".into(),
                    chat_id: mdm_chat_id.to_owned(),
                    msg_id,
                    sender: "mdm_parser".into(),
                    occurred_at: ev.occurred_at,
                    source_updated_at: fetched_at.clone(),
                    fetched_at: fetched_at.clone(),
                    provenance: "external_untrusted".into(),
                    body: alert,
                    source_ref: format!("mdm:{mdm_chat_id}"),
                    group_id: String::new(),
                    is_self: false,
                });
            }
        }
    }

    if any_gh_attempted
        && !any_gh_succeeded
        && dcfg.local_git_roots.is_empty()
        && mdm_chat_id.is_empty()
        && !errors.is_empty()
    {
        let err_joined = errors.join("; ");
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

    if events.is_empty() && errors.is_empty() {
        let mut store = ctx.store.lock().await;
        let needs_cursor_init = prev_cursor.is_none()
            || prev_cursor
                .as_ref()
                .is_some_and(|p| p.consecutive_fails > 0 || p.writeback_status != "ok");
        if needs_cursor_init {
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
                meta_json: prev_cursor
                    .as_ref()
                    .map(|p| p.meta_json.clone())
                    .unwrap_or_else(|| "{}".into()),
            };
            store.insert_events_with_cursor(&[], Some(&recovered))?;
        }
        persist_dev_caches(&mut store, &updated_git_fps, gh_http.as_deref());
        return Ok(TaskOutcome::ok(
            TaskId::CollectDev,
            "dev idle (0 new events)",
        ));
    }

    let is_partial = !errors.is_empty();
    let err_summary = if is_partial {
        redact(&errors.join("; ")).text
    } else {
        String::new()
    };
    let (
        latest_event_at,
        source_updated_at,
        last_ok_fetched_at,
        last_ok_cursor,
        writeback_status,
        consecutive_fails,
    ) = if is_partial {
        let prev_latest = prev_cursor
            .as_ref()
            .map(|c| c.latest_event_at.clone())
            .unwrap_or_default();
        let prev_updated = prev_cursor
            .as_ref()
            .map(|c| c.source_updated_at.clone())
            .unwrap_or_default();
        let prev_fetched = prev_cursor
            .as_ref()
            .map(|c| c.last_ok_fetched_at.clone())
            .unwrap_or_default();
        let prev_ok_cursor = prev_cursor
            .as_ref()
            .map(|c| c.last_ok_cursor.clone())
            .unwrap_or_default();
        let prev_fails = prev_cursor.as_ref().map_or(0, |c| c.consecutive_fails);
        let latest = if events.is_empty() {
            prev_latest
        } else {
            fetched_at.clone()
        };
        let updated = if events.is_empty() {
            prev_updated
        } else {
            fetched_at.clone()
        };
        (
            latest,
            updated,
            prev_fetched,
            prev_ok_cursor,
            "partial".to_owned(),
            prev_fails.saturating_add(1),
        )
    } else {
        (
            fetched_at.clone(),
            fetched_at.clone(),
            fetched_at.clone(),
            fetched_at,
            "ok".to_owned(),
            0,
        )
    };
    let cursor = CursorRow {
        source_key: SOURCE_KEY.into(),
        latest_event_at,
        source_updated_at,
        last_ok_fetched_at,
        last_ok_cursor,
        processed_cursor: prev_cursor
            .as_ref()
            .map(|c| c.processed_cursor.clone())
            .unwrap_or_default(),
        writeback_status,
        last_err: err_summary.clone(),
        consecutive_fails,
        meta_json: prev_cursor
            .as_ref()
            .map(|c| c.meta_json.clone())
            .unwrap_or_else(|| "{}".into()),
    };

    let effective_dry = ctx.dry_run
        || ctx.config.global.dry_run
        || ctx.config.tasks.get(SOURCE_KEY).is_some_and(|t| t.dry_run);

    let mut store = ctx.store.lock().await;
    let batch = store.insert_events_with_cursor(&events, Some(&cursor))?;
    persist_dev_caches(&mut store, &updated_git_fps, gh_http.as_deref());

    if !effective_dry && !pending_mdm_alerts.is_empty() {
        let mut notified_ids: BTreeSet<i64> = store
            .get_kv(KV_MDM_NOTIFIED_IDS)?
            .and_then(|raw| serde_json::from_str::<Vec<i64>>(&raw).ok())
            .unwrap_or_default()
            .into_iter()
            .collect();

        let mut fresh_alerts: Vec<PendingMdmAlert> = Vec::new();
        for alert in pending_mdm_alerts.into_iter().rev() {
            if notified_ids.contains(&alert.source_event_id) {
                continue;
            }
            let single_key = format!("mdm-p0-{}", alert.source_event_id);
            let already_handled = store
                .list_notifications_filtered(Some(&single_key), 1)?
                .first()
                .is_some_and(|n| {
                    matches!(n.status.as_str(), "sent" | "queued" | "uncertain_timeout")
                });
            if !already_handled {
                fresh_alerts.push(alert);
            }
        }

        if fresh_alerts.len() == 1 {
            let alert = &fresh_alerts[0];
            let dedup_key = format!("mdm-p0-{}", alert.source_event_id);
            if let Err(err) = ctx
                .notifier
                .dispatch_at(
                    &mut store,
                    &ctx.config,
                    &ctx.assistant_home,
                    NotifyRequest {
                        dedup_key: dedup_key.clone(),
                        channel: "mdm".into(),
                        priority: "P0".into(),
                        title: "MDM P0 告警".into(),
                        body_summary: alert.body.clone(),
                        is_hard_p0: true,
                        dry_run: false,
                    },
                    ctx.now,
                )
                .await
            {
                tracing::warn!(
                    dedup_key = %dedup_key,
                    error = %err,
                    "failed to dispatch MDM hard-P0 notification"
                );
            }
        } else if fresh_alerts.len() >= 2 {
            // Anti-flood collapse: never spam individual DMs during a burst; send 1 concise summary.
            let min_id = fresh_alerts
                .iter()
                .map(|a| a.source_event_id)
                .min()
                .unwrap_or(0);
            let max_id = fresh_alerts
                .iter()
                .map(|a| a.source_event_id)
                .max()
                .unwrap_or(0);
            let dedup_key = format!("mdm-p0-batch-{min_id}-{max_id}-{}", fresh_alerts.len());
            let mut distinct_lines: Vec<String> = Vec::new();
            for a in &fresh_alerts {
                if !distinct_lines.contains(&a.body) && distinct_lines.len() < 5 {
                    distinct_lines.push(a.body.clone());
                }
            }
            let mut summary = distinct_lines.join("\n");
            if fresh_alerts.len() > distinct_lines.len() {
                summary.push_str(&format!("\n（共 {} 条未恢复告警）", fresh_alerts.len()));
            }
            match ctx
                .notifier
                .dispatch_at(
                    &mut store,
                    &ctx.config,
                    &ctx.assistant_home,
                    NotifyRequest {
                        dedup_key: dedup_key.clone(),
                        channel: "mdm".into(),
                        priority: "P0".into(),
                        title: format!("MDM 告警汇总（{} 条未恢复）", fresh_alerts.len()),
                        body_summary: summary,
                        is_hard_p0: true,
                        dry_run: false,
                    },
                    ctx.now,
                )
                .await
            {
                Ok(_) => {
                    for a in &fresh_alerts {
                        notified_ids.insert(a.source_event_id);
                    }
                    let trimmed: Vec<i64> = notified_ids
                        .into_iter()
                        .rev()
                        .take(200)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    if let Ok(json_str) = serde_json::to_string(&trimmed) {
                        let _ = store.set_kv(KV_MDM_NOTIFIED_IDS, &json_str);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        dedup_key = %dedup_key,
                        error = %err,
                        "failed to dispatch MDM batch P0 notification"
                    );
                }
            }
        }
    }

    let status = if !err_summary.is_empty() {
        "partial"
    } else if effective_dry {
        "dry_run"
    } else {
        "ok"
    };

    let coverage_range = crate::format_coverage_range(
        "已巡检研发与 Git",
        &batch.inserted_by_chat,
        &std::collections::BTreeMap::new(),
        &[],
    );

    Ok(TaskOutcome {
        task_id: TaskId::CollectDev,
        status: status.into(),
        fetched_count,
        inserted_count: batch.inserted,
        skipped_count: batch.skipped,
        redacted_count: batch.redacted_count,
        llm_calls: 0,
        est_tokens: 0,
        summary: format!("{} dev events inserted", batch.inserted),
        coverage_range,
        error_summary: err_summary,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("wb-{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_mock_gh(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("mock_gh.sh");
        let full = format!("#!/bin/sh\n{body}\n");
        std::fs::write(&path, full).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn make_enrich_cfg(
        gh_bin: &Path,
        per_attempt_timeout: Duration,
        budget: Duration,
    ) -> Arc<GhEnrichConfig> {
        Arc::new(GhEnrichConfig {
            gh_bin: gh_bin.to_string_lossy().into_owned(),
            gh_http: None,
            gh_token: None,
            github_orgs: vec!["example-org".into()],
            github_users: Vec::new(),
            self_aliases: Vec::new(),
            fetched_at: "2026-12-22T09:00:00Z".into(),
            per_attempt_timeout,
            retry_delay: Duration::from_millis(20),
            min_spawn_remaining: Duration::from_millis(50),
            min_retry_remaining: Duration::from_millis(100),
            time_budget: budget,
            concurrency: GITHUB_ENRICH_CONCURRENCY,
        })
    }

    fn mk_repo(name: &str) -> DiscoveredRepo {
        DiscoveredRepo {
            full_name: name.into(),
            updated_at: "2026-12-22T08:00:00Z".into(),
            pushed_at: "2026-12-22T08:00:00Z".into(),
        }
    }

    #[tokio::test]
    async fn gh_api_single_retries_once_on_transient_timeout_and_recovers() {
        let tmp = make_temp_dir("gh-retry");
        let flag = tmp.join("seen_once");
        let log = tmp.join("attempts.log");
        let gh = write_mock_gh(
            &tmp,
            &format!(
                r#"if [ ! -f "{f}" ]; then
  : > "{f}"
  echo 1 >> "{l}"
  sleep 2
fi
echo 2 >> "{l}"
echo '[]'"#,
                f = flag.display(),
                l = log.display()
            ),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let abort_all = AtomicBool::new(false);
        let res = run_gh_api_single_with_timeout(
            gh.to_str().unwrap(),
            None,
            "/repos/example-org/a/dependabot/alerts?state=open&per_page=10",
            None,
            deadline,
            &abort_all,
            Duration::from_millis(450),
            Duration::from_millis(20),
            Duration::from_millis(50),
            Duration::from_millis(100),
        )
        .await;
        assert!(
            matches!(res, Ok((Some(serde_json::Value::Array(_)), None))),
            "expected Ok((Some(Array), None)), got: {res:?} (attempts={:?})",
            std::fs::read_to_string(&log)
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn gh_enrich_persistent_timeout_in_one_repo_does_not_abort_siblings() {
        let tmp = make_temp_dir("gh-timeout-isolate");
        let gh = write_mock_gh(
            &tmp,
            r#"ep="$2"
case "$ep" in
  *"/example-org/r1/dependabot/alerts"*) sleep 1 ;;
  *"/issues"*)
    repo=$(echo "$ep" | cut -d'/' -f4)
    echo "[{\"number\":1,\"title\":\"issue-$repo\",\"updated_at\":\"2026-12-22T08:00:00Z\",\"comments\":0,\"user\":{\"login\":\"ext\"}}]"
    ;;
  *"/dependabot/alerts"*) echo '[]' ;;
  *"/actions/runs"*) echo '{"workflow_runs":[]}' ;;
esac"#,
        );
        let repos = vec![
            mk_repo("example-org/r0"),
            mk_repo("example-org/r1"),
            mk_repo("example-org/r2"),
            mk_repo("example-org/r3"),
        ];
        let cfg = make_enrich_cfg(&gh, Duration::from_millis(350), Duration::from_secs(5));
        let (evs, errs, fetched, _) = enrich_repos_concurrent(&repos, cfg).await;
        assert_eq!(fetched, 4);
        assert_eq!(evs.len(), 4, "all 4 repos' issues must still be collected");
        assert_eq!(errs.len(), 1, "only r1 dependabot timeout should error");
        assert!(errs[0].contains("r1") && errs[0].contains("timed out after retry"));
        let chat_ids: Vec<&str> = evs.iter().map(|e| e.chat_id.as_str()).collect();
        assert_eq!(
            chat_ids,
            vec![
                "example-org/r0",
                "example-org/r1",
                "example-org/r2",
                "example-org/r3"
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn gh_enrich_rate_limit_trips_abort_all_and_suppresses_retries_and_queue() {
        let tmp = make_temp_dir("gh-abort");
        let hits = tmp.join("hits.log");
        let gh = write_mock_gh(
            &tmp,
            &format!(
                r#"ep="$2"
echo "$ep" >> "{h}"
case "$ep" in
  *"/example-org/r0/issues"*)
    echo "HTTP 429 rate limit exceeded" >&2
    exit 1
    ;;
  *"/example-org/r1/issues"*)
    sleep 1
    ;;
  *"/issues"*) echo '[]' ;;
  *"/dependabot/alerts"*) echo '[]' ;;
  *"/actions/runs"*) echo '{{"workflow_runs":[]}}' ;;
esac"#,
                h = hits.display()
            ),
        );
        let repos: Vec<DiscoveredRepo> = (0..6)
            .map(|i| mk_repo(&format!("example-org/r{i}")))
            .collect();
        let mut cfg_inner = Arc::try_unwrap(make_enrich_cfg(
            &gh,
            Duration::from_millis(450),
            Duration::from_secs(5),
        ))
        .ok()
        .unwrap();
        cfg_inner.concurrency = 2; // r0 hits 429 while r1 times out in-flight; r1 MUST NOT retry
        let (evs, errs, fetched, _) = enrich_repos_concurrent(&repos, Arc::new(cfg_inner)).await;
        assert_eq!(fetched, 0);
        assert!(evs.is_empty());
        assert_eq!(errs.len(), 1, "only r0 429 should error, got {errs:?}");
        assert!(errs[0].contains("r0"));
        let called: Vec<String> = std::fs::read_to_string(&hits)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            called.len() <= 2,
            "abort_all must suppress r1 retry and queued r2..r5, got {called:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn gh_enrich_budget_exhaustion_stops_cleanly_without_false_partial_errors() {
        let tmp = make_temp_dir("gh-budget-stop");
        let gh = write_mock_gh(
            &tmp,
            r#"ep="$2"
case "$ep" in
  *"/issues"*) sleep 2 ;;
  *"/dependabot/alerts"*) echo '[]' ;;
  *"/actions/runs"*) echo '{"workflow_runs":[]}' ;;
esac"#,
        );
        let repos = vec![mk_repo("example-org/r0"), mk_repo("example-org/r1")];
        // Global budget (180ms) < per_attempt_timeout (500ms) so attempts are clamped by deadline
        let cfg = make_enrich_cfg(&gh, Duration::from_millis(500), Duration::from_millis(180));
        let (evs, errs, fetched, _) = enrich_repos_concurrent(&repos, cfg).await;
        assert_eq!(fetched, 0);
        assert!(evs.is_empty());
        assert!(
            errs.is_empty(),
            "global enrichment budget exhaustion must stop cleanly with zero errors, got {errs:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn gh_enrich_runs_4_way_parallel_with_deterministic_order() {
        let tmp = make_temp_dir("gh-parallel");
        let gh = write_mock_gh(
            &tmp,
            r#"ep="$2"
case "$ep" in
  *"/issues"*)
    sleep 0.3
    repo=$(echo "$ep" | cut -d'/' -f4)
    echo "[{\"number\":1,\"title\":\"ok-$repo\",\"updated_at\":\"2026-12-22T08:00:00Z\",\"comments\":0,\"user\":{\"login\":\"ext\"}}]"
    ;;
  *"/dependabot/alerts"*) echo '[]' ;;
  *"/actions/runs"*) echo '{"workflow_runs":[]}' ;;
esac"#,
        );
        let repos: Vec<DiscoveredRepo> = (0..6)
            .map(|i| mk_repo(&format!("example-org/r{i}")))
            .collect();
        let cfg = make_enrich_cfg(&gh, Duration::from_secs(2), Duration::from_secs(5));
        let start = Instant::now();
        let (evs, errs, fetched, _) = enrich_repos_concurrent(&repos, cfg).await;
        let elapsed = start.elapsed();
        assert!(errs.is_empty(), "unexpected errors: {errs:?}");
        assert_eq!(fetched, 6);
        let chat_ids: Vec<&str> = evs.iter().map(|e| e.chat_id.as_str()).collect();
        assert_eq!(
            chat_ids,
            vec![
                "example-org/r0",
                "example-org/r1",
                "example-org/r2",
                "example-org/r3",
                "example-org/r4",
                "example-org/r5",
            ]
        );
        assert!(
            elapsed < Duration::from_millis(1800),
            "expected 4-way parallel speedup (<1800ms for 6x300ms), got {elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn inspect_local_git_repo_fp_short_circuit_skips_git_spawns_and_re_inspects_on_change() {
        let tmp = make_temp_dir("git-fp-spawns");
        let repo_dir = tmp.join("demo-repo");
        let dot_git = repo_dir.join(".git");
        let refs_heads = dot_git.join("refs").join("heads");
        std::fs::create_dir_all(&refs_heads).unwrap();
        std::fs::write(dot_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(dot_git.join("index"), "idx-v1").unwrap();
        std::fs::write(refs_heads.join("main"), "0123456789abcdef\n").unwrap();

        let count_file = tmp.join("git_spawns.log");
        let mock_git = tmp.join("mock_git.sh");
        std::fs::write(
            &mock_git,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\nexit 0\n",
                count_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&mock_git).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_git, perms).unwrap();

        let spawn_count = || -> usize {
            std::fs::read_to_string(&count_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        let repo = DiscoveredLocalRepo {
            path: repo_dir.clone(),
            repo_id: "demo-repo".into(),
            leaf_name: "demo-repo".into(),
        };
        let now_utc = Utc::now();
        let git_bin = mock_git.to_str().unwrap();

        // Run 1: no prior cursor -> spawns git 3 times and returns fingerprint
        let r1 = inspect_local_git_repo(
            repo.clone(),
            git_bin,
            now_utc,
            now_utc.to_rfc3339(),
            None,
            false,
            None,
        )
        .await;
        assert_eq!(spawn_count(), 3);
        let fp1 = r1.new_fp.expect("expected fingerprint on success").1;

        // Run 2: valid prior cursor + matching fp -> 0 git spawns!
        let r2 = inspect_local_git_repo(
            repo.clone(),
            git_bin,
            now_utc,
            now_utc.to_rfc3339(),
            None,
            true,
            Some(fp1.clone()),
        )
        .await;
        assert_eq!(
            spawn_count(),
            3,
            "unchanged repo must skip all 3 git spawns"
        );
        assert!(r2.new_fp.is_none());

        // Run 3: no prior cursor even with matching fp -> must inspect (fail-open)
        let _r3 = inspect_local_git_repo(
            repo.clone(),
            git_bin,
            now_utc,
            now_utc.to_rfc3339(),
            None,
            false,
            Some(fp1.clone()),
        )
        .await;
        assert_eq!(spawn_count(), 6);

        // Run 4: .git/index changed -> re-inspects immediately and updates fp
        std::fs::write(dot_git.join("index"), "idx-v2-longer").unwrap();
        let r4 = inspect_local_git_repo(
            repo.clone(),
            git_bin,
            now_utc,
            now_utc.to_rfc3339(),
            None,
            true,
            Some(fp1.clone()),
        )
        .await;
        assert_eq!(
            spawn_count(),
            9,
            ".git/index change must trigger re-inspect"
        );
        let fp2 = r4.new_fp.expect("expected updated fp after index change").1;
        assert_ne!(fp1, fp2);

        // Run 5: .git/HEAD changed -> re-inspects immediately and updates fp
        std::fs::write(
            dot_git.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        let r5 = inspect_local_git_repo(
            repo.clone(),
            git_bin,
            now_utc,
            now_utc.to_rfc3339(),
            None,
            true,
            Some(fp2.clone()),
        )
        .await;
        assert_eq!(
            spawn_count(),
            12,
            ".git/HEAD change must trigger re-inspect"
        );
        let fp3 = r5.new_fp.expect("expected updated fp after HEAD change").1;
        assert_ne!(fp2, fp3);

        // Run 6: symlinked .git/HEAD -> fails open (spawns git, refuses to cache fp)
        let head_path = dot_git.join("HEAD");
        let outside_head = tmp.join("outside_head");
        std::fs::write(&outside_head, "ref: refs/heads/main\n").unwrap();
        std::fs::remove_file(&head_path).unwrap();
        std::os::unix::fs::symlink(&outside_head, &head_path).unwrap();
        let r6 = inspect_local_git_repo(
            repo,
            git_bin,
            now_utc,
            now_utc.to_rfc3339(),
            None,
            true,
            Some(fp3),
        )
        .await;
        assert_eq!(spawn_count(), 15);
        assert!(r6.new_fp.is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compute_local_git_fingerprint_tracks_nested_branches_and_refs_remotes() {
        let tmp = make_temp_dir("git-fp-nested");
        let repo_dir = tmp.join("repo");
        let dot_git = repo_dir.join(".git");
        let nested_head = dot_git.join("refs/heads/feat/area");
        let remote_ref_dir = dot_git.join("refs/remotes/origin");
        std::fs::create_dir_all(&nested_head).unwrap();
        std::fs::create_dir_all(&remote_ref_dir).unwrap();
        std::fs::write(dot_git.join("HEAD"), "ref: refs/heads/feat/area/topic\n").unwrap();
        std::fs::write(nested_head.join("topic"), "1111111111111111\n").unwrap();
        std::fs::write(remote_ref_dir.join("main"), "2222222222222222\n").unwrap();

        let fp1 = compute_local_git_fingerprint(&repo_dir, None).unwrap();

        // Update 2+-level nested branch ref -> fingerprint must change
        std::fs::write(nested_head.join("topic"), "33333333333333333333\n").unwrap();
        let fp2 = compute_local_git_fingerprint(&repo_dir, None).unwrap();
        assert_ne!(fp1, fp2, "2+-level nested branch edit must invalidate fp");

        // Update refs/remotes/origin/main (simulating git fetch) -> fingerprint must change
        std::fs::write(remote_ref_dir.join("main"), "44444444444444444444\n").unwrap();
        let fp3 = compute_local_git_fingerprint(&repo_dir, None).unwrap();
        assert_ne!(fp2, fp3, "refs/remotes edit must invalidate fp");

        // Symlink inside nested refs dir -> fail open (None)
        let outside = tmp.join("outside_ref");
        std::fs::write(&outside, "5555\n").unwrap();
        std::os::unix::fs::symlink(&outside, nested_head.join("bad_link")).unwrap();
        assert!(compute_local_git_fingerprint(&repo_dir, None).is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn paginated_etag_dropped_when_truncated_and_scoped_by_allowlist() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let ep = "/notifications?participating=true";
        let empty = HashSet::new();
        let a: HashSet<String> = ["acme/one".to_owned()].into_iter().collect();
        let b: HashSet<String> = ["acme/one".to_owned(), "acme/two".to_owned()]
            .into_iter()
            .collect();
        let k_empty = notifications_etag_kv_key(ep, &empty);
        let k_a = notifications_etag_kv_key(ep, &a);
        let k_b = notifications_etag_kv_key(ep, &b);
        assert_ne!(k_empty, k_a);
        assert_ne!(k_a, k_b);
        assert_ne!(k_empty, k_b);

        // Server always links to page+1 so pagination hits MAX_GH_PAGINATED_PAGES and truncates.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        let server = tokio::spawn(async move {
            for i in 0..MAX_GH_PAGINATED_PAGES {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await.unwrap();
                let next_page = i + 2;
                let body = r#"[{"id":"1"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"p1-trunc\"\r\nLink: <http://127.0.0.1:{port}/notifications?participating=true&page={next_page}>; rel=\"next\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = GhHttpClient::new(
            &base_url,
            "test-token".to_owned(),
            BTreeMap::new(),
            true,
            Duration::from_secs(5),
        )
        .unwrap();
        let (val, etag_candidate) = client.fetch_paginated_json(ep, Some(&k_a)).await.unwrap();
        server.await.unwrap();
        assert_eq!(
            val.unwrap().as_array().unwrap().len(),
            MAX_GH_PAGINATED_PAGES
        );
        assert!(
            etag_candidate.is_none(),
            "truncated paginated response must NOT return an ETag to persist"
        );
    }
}
