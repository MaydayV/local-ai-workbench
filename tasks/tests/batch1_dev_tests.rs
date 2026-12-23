#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, File, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

use chrono::{Duration as ChronoDuration, Local, TimeZone};
use tokio::sync::Mutex;

use workbench_core::config::Config;
use workbench_core::notify::NotifyDispatcher;
use workbench_core::store::{NewEvent, Store};
use workbench_tasks::{collect_dev, TaskContext};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("wb-b1-dev-{prefix}-{nanos}-{seq}"));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    p
}

fn make_base_config_json(dry_run: bool) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "allow_hard_p0_night": true,
            "flood_threshold_msgs": 50,
            "flood_threshold_hours": 6,
            "max_concurrent_tasks": 2,
            "redact_outbound": true,
            "dry_run": dry_run
        },
        "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini",
            "task_models": {},
            "daily_call_cap": 100,
            "monthly_call_cap": 2000,
            "max_response_bytes": 1048576,
            "timeout_sec": 10,
            "allow_insecure_local_test": false
        },
        "tasks": {
            "collect_dev": {
                "enabled": true,
                "interval_sec": 900,
                "timeout_sec": 90,
                "dry_run": dry_run
            }
        },
        "channels": {
            "wechat": {},
            "whatsapp": {},
            "feishu": {
                "bot_app_id": "cli_demo_app",
                "user_open_id": "ou_demo_user"
            },
            "dev": {},
            "invoice": {},
            "voice": {},
            "integrations": {}
        },
        "groups": {}
    })
}

fn save_and_load_config(home: &Path, val: &serde_json::Value) -> Arc<Config> {
    fs::write(
        home.join("monitor_config.json"),
        serde_json::to_string_pretty(val).unwrap(),
    )
    .unwrap();
    Arc::new(Config::load_snapshot(home).unwrap())
}

fn init_git_repo_with_commit(dir: &Path, commit_date_rfc3339: &str) {
    fs::create_dir_all(dir).unwrap();
    let run_git = |args: &[&str], extra_env: &[(&str, &str)]| {
        let mut cmd = StdCommand::new("git");
        cmd.args(args).current_dir(dir);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"], &[]);
    run_git(&["config", "user.email", "demo@example.com"], &[]);
    run_git(&["config", "user.name", "Demo"], &[]);
    fs::write(dir.join("README.md"), "init\n").unwrap();
    run_git(&["add", "README.md"], &[]);
    run_git(
        &["commit", "-m", "init"],
        &[
            ("GIT_AUTHOR_DATE", commit_date_rfc3339),
            ("GIT_COMMITTER_DATE", commit_date_rfc3339),
        ],
    );
}

#[tokio::test]
async fn collect_dev_ingests_issues_prs_comments_security_alerts_and_consecutive_ci_failures() {
    let tmp = TempDir::new("gh-deep");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let phase_file = tmp.path().join("gh_phase");
    fs::write(&phase_file, "1").unwrap();

    // Strict gh mock validating exact subcommand/flag contracts:
    // - Paginated discovery & notifications MUST pass `api --paginate --slurp <endpoint>`
    // - Bounded single-page repo queries MUST pass `api <endpoint>` (no --paginate/--slurp)
    // - `/actions/runs` returns a JSON object `{"total_count": ..., "workflow_runs": [...]}`
    let gh_script = write_exec_script(
        &bin_dir,
        "gh",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if len(args) < 2 or args[0] != "api":
    sys.stderr.write(f"unexpected gh subcommand: {{args}}\n")
    sys.exit(2)

phase = open("{}").read().strip()

paginated_endpoints = {{
    "/orgs/acme-demo/repos?per_page=100",
    "/users/demo-maintainer/repos?per_page=100",
    "/notifications?participating=true",
}}

single_endpoints = {{
    "/repos/acme-demo/sk27-fw/issues?state=open&sort=updated&direction=desc&per_page=30",
    "/repos/acme-demo/sk27-fw/dependabot/alerts?state=open&per_page=10",
    "/repos/acme-demo/sk27-fw/actions/runs?per_page=5",
    "/repos/acme-demo/legacy-lib/issues?state=open&sort=updated&direction=desc&per_page=30",
    "/repos/acme-demo/legacy-lib/dependabot/alerts?state=open&per_page=10",
    "/repos/acme-demo/legacy-lib/actions/runs?per_page=5",
    "/repos/demo-maintainer/personal-tool/issues?state=open&sort=updated&direction=desc&per_page=30",
    "/repos/demo-maintainer/personal-tool/dependabot/alerts?state=open&per_page=10",
    "/repos/demo-maintainer/personal-tool/actions/runs?per_page=5",
}}

if len(args) == 4 and args[1] == "--paginate" and args[2] == "--slurp":
    ep = args[3]
    if ep not in paginated_endpoints:
        sys.stderr.write(f"unexpected paginated endpoint: {{ep}}\n")
        sys.exit(2)
elif len(args) == 2:
    ep = args[1]
    if ep not in single_endpoints:
        sys.stderr.write(f"unexpected single endpoint: {{ep}}\n")
        sys.exit(2)
else:
    sys.stderr.write(f"unexpected flags/args: {{args}}\n")
    sys.exit(2)

if ep == "/orgs/acme-demo/repos?per_page=100":
    print(json.dumps([[
        {{"full_name": "acme-demo/sk27-fw", "updated_at": "2026-12-20T09:00:00Z", "pushed_at": "2026-12-20T09:00:00Z"}},
        {{"full_name": "acme-demo/legacy-lib", "updated_at": "2026-12-20T08:00:00Z", "pushed_at": "2026-12-20T08:00:00Z"}}
    ]]))
elif ep == "/users/demo-maintainer/repos?per_page=100":
    print(json.dumps([[
        {{"full_name": "demo-maintainer/personal-tool", "updated_at": "2026-12-20T07:00:00Z", "pushed_at": "2026-12-20T07:00:00Z"}}
    ]]))
elif ep == "/notifications?participating=true":
    print(json.dumps([[
        {{"id": "n1", "reason": "ci_activity", "updated_at": "2026-12-20T09:00:00Z", "subject": {{"title": "CI passed", "type": "CheckSuite"}}, "repository": {{"full_name": "acme-demo/sk27-fw"}}}},
        {{"id": "n2", "reason": "security_alert", "updated_at": "2026-12-20T09:01:00Z", "subject": {{"title": "Bump dependabot dep", "type": "Alert"}}, "repository": {{"full_name": "acme-demo/sk27-fw"}}}},
        {{"id": "n3", "reason": "review_requested", "updated_at": "2026-12-20T09:01:30Z", "subject": {{"title": "Configure Renovate", "type": "PullRequest"}}, "repository": {{"full_name": "acme-demo/sk27-fw"}}}},
        {{"id": "n4", "reason": "ci_activity", "updated_at": "2026-12-20T09:02:00Z", "subject": {{"title": "Build fail on main", "type": "CheckSuite"}}, "repository": {{"full_name": "acme-demo/sk27-fw"}}}}
    ]]))
elif ep == "/repos/acme-demo/sk27-fw/issues?state=open&sort=updated&direction=desc&per_page=30":
    issue12_updated = "2026-12-20T09:30:00Z" if phase == "2" else "2026-12-20T09:05:00Z"
    issue12_comments = 2 if phase == "2" else 1
    print(json.dumps([
        {{
            "number": 12,
            "title": "SD card mount panic on cold boot",
            "updated_at": issue12_updated,
            "created_at": "2026-12-19T12:00:00Z",
            "html_url": "https://github.com/acme-demo/sk27-fw/issues/12",
            "comments": issue12_comments,
            "user": {{"login": "external-dev"}},
            "labels": [{{"name": "bug"}}]
        }},
        {{
            "number": 15,
            "title": "Fix TLS cert pinning bypass",
            "updated_at": "2026-12-20T09:06:00Z",
            "created_at": "2026-12-20T08:00:00Z",
            "html_url": "https://github.com/acme-demo/sk27-fw/pull/15",
            "comments": 3,
            "user": {{"login": "partner-eng"}},
            "labels": [{{"name": "security"}}],
            "pull_request": {{"url": "https://api.github.com/repos/acme-demo/sk27-fw/pulls/15"}}
        }},
        {{
            "number": 16,
            "title": "Bump serde from 1.0.1 to 1.0.2",
            "updated_at": "2026-12-20T09:07:00Z",
            "user": {{"login": "dependabot[bot]"}},
            "labels": [{{"name": "dependencies"}}],
            "pull_request": {{"url": "https://api.github.com/repos/acme-demo/sk27-fw/pulls/16"}}
        }},
        {{
            "number": 17,
            "title": "Update rust crate tokio",
            "updated_at": "2026-12-20T09:08:00Z",
            "user": {{"login": "renovate[bot]"}},
            "labels": [{{"name": "dependencies"}}],
            "pull_request": {{"url": "https://api.github.com/repos/acme-demo/sk27-fw/pulls/17"}}
        }},
        {{
            "number": 18,
            "title": "Refactor LED blink helper",
            "updated_at": "2026-12-20T09:09:00Z",
            "user": {{"login": "demo-maintainer"}},
            "labels": [{{"name": "enhancement"}}]
        }}
    ]))
elif ep == "/repos/acme-demo/sk27-fw/dependabot/alerts?state=open&per_page=10":
    print(json.dumps([
        {{
            "number": 7,
            "state": "open",
            "created_at": "2026-12-19T10:00:00Z",
            "updated_at": "2026-12-20T08:30:00Z",
            "html_url": "https://github.com/acme-demo/sk27-fw/security/dependabot/7",
            "dependency": {{"package": {{"ecosystem": "cargo", "name": "openssl"}}}},
            "security_advisory": {{
                "ghsa_id": "GHSA-demo-0001-xxxx",
                "cve_id": "CVE-2026-0001",
                "summary": "Buffer overflow in TLS parser",
                "severity": "critical"
            }}
        }}
    ]))
elif ep == "/repos/acme-demo/sk27-fw/actions/runs?per_page=5":
    print(json.dumps({{
        "total_count": 5,
        "workflow_runs": [
            {{
                "id": 9003, "name": "CI", "workflow_id": 101, "head_branch": "main",
                "status": "in_progress", "conclusion": None,
                "created_at": "2026-12-20T09:14:00Z", "updated_at": "2026-12-20T09:14:30Z",
                "html_url": "https://github.com/acme-demo/sk27-fw/actions/runs/9003"
            }},
            {{
                "id": 9002, "name": "CI", "workflow_id": 101, "head_branch": "main",
                "status": "completed", "conclusion": "failure",
                "created_at": "2026-12-20T09:10:00Z", "updated_at": "2026-12-20T09:11:00Z",
                "html_url": "https://github.com/acme-demo/sk27-fw/actions/runs/9002"
            }},
            {{
                "id": 9001, "name": "CI", "workflow_id": 101, "head_branch": "main",
                "status": "completed", "conclusion": "failure",
                "created_at": "2026-12-20T08:50:00Z", "updated_at": "2026-12-20T08:51:00Z",
                "html_url": "https://github.com/acme-demo/sk27-fw/actions/runs/9001"
            }},
            {{
                "id": 8002, "name": "Lint", "workflow_id": 102, "head_branch": "main",
                "status": "completed", "conclusion": "failure",
                "created_at": "2026-12-20T09:05:00Z", "updated_at": "2026-12-20T09:06:00Z",
                "html_url": "https://github.com/acme-demo/sk27-fw/actions/runs/8002"
            }},
            {{
                "id": 8001, "name": "Lint", "workflow_id": 102, "head_branch": "main",
                "status": "completed", "conclusion": "success",
                "created_at": "2026-12-20T08:40:00Z", "updated_at": "2026-12-20T08:41:00Z",
                "html_url": "https://github.com/acme-demo/sk27-fw/actions/runs/8001"
            }}
        ]
    }}))
elif ep == "/repos/acme-demo/legacy-lib/dependabot/alerts?state=open&per_page=10":
    sys.stderr.write("gh: Dependabot alerts are disabled for this repository. (HTTP 403)\n")
    sys.exit(1)
elif ep == "/repos/acme-demo/legacy-lib/actions/runs?per_page=5":
    print(json.dumps({{
        "total_count": 4,
        "workflow_runs": [
            {{
                "id": 7004, "name": "Build", "workflow_id": 201, "head_branch": "main",
                "status": "completed", "conclusion": "failure",
                "created_at": "2026-12-20T09:00:00Z", "updated_at": "2026-12-20T09:01:00Z"
            }},
            {{
                "id": 7003, "name": "Build", "workflow_id": 201, "head_branch": "feat/demo",
                "status": "completed", "conclusion": "failure",
                "created_at": "2026-12-20T08:50:00Z", "updated_at": "2026-12-20T08:51:00Z"
            }},
            {{
                "id": 7002, "name": "Build", "workflow_id": 201, "head_branch": "release",
                "status": "completed", "conclusion": "success",
                "created_at": "2026-12-20T08:40:00Z", "updated_at": "2026-12-20T08:41:00Z"
            }},
            {{
                "id": 7001, "name": "Build", "workflow_id": 201, "head_branch": "release",
                "status": "completed", "conclusion": "failure",
                "created_at": "2026-12-20T08:30:00Z", "updated_at": "2026-12-20T08:31:00Z"
            }}
        ]
    }}))
elif ep == "/repos/demo-maintainer/personal-tool/dependabot/alerts?state=open&per_page=10":
    sys.stderr.write("gh: Not Found (HTTP 404)\n")
    sys.exit(1)
elif ep.endswith("/issues?state=open&sort=updated&direction=desc&per_page=30"):
    print("[]")
elif ep.endswith("/actions/runs?per_page=5"):
    print(json.dumps({{"total_count": 0, "workflow_runs": []}}))
else:
    sys.exit(2)
"#,
            phase_file.display()
        ),
    );

    let mut cfg_val = make_base_config_json(true);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": ["demo-maintainer"],
        "include_participating": true,
        "local_git_roots": [],
        "ignore_ci_activity": true
    });
    cfg_val["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_script.to_str().unwrap());

    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 20, 9, 15, 0).unwrap(),
        force_digest: false,
    };

    // Run 1:
    // 3 repo-sync + 3 non-bot issues/PRs (#12, #15, #18) + 1 security alert (#7)
    // + 1 consecutive CI failure (sk27-fw CI/main) + 1 kept notification (n4) = 9 events.
    // Disabled dependabot alerts (HTTP 403/404) are cleanly skipped with empty error_summary!
    let out1 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "dry_run", "errors={}", out1.error_summary);
    assert!(out1.error_summary.is_empty());
    assert_eq!(out1.inserted_count, 9);

    {
        let s = store.lock().await;
        // External issue #12 with bug label -> [GITHUB_EXTERNAL_ISSUE] + [GITHUB_P0]
        let issue12 = s.search_events("SD card mount panic", 10).unwrap();
        assert_eq!(issue12.len(), 1);
        assert!(issue12[0].body.contains("[GITHUB_EXTERNAL_ISSUE]"));
        assert!(issue12[0].body.contains("[GITHUB_P0]"));
        assert!(issue12[0].body.contains("comments=1"));

        // External PR #15 with security label -> [GITHUB_EXTERNAL_PR] + [GITHUB_P0]
        let pr15 = s.search_events("TLS cert pinning bypass", 10).unwrap();
        assert_eq!(pr15.len(), 1);
        assert!(pr15[0].body.contains("[GITHUB_EXTERNAL_PR]"));
        assert!(pr15[0].body.contains("[GITHUB_P0]"));

        // dependabot[bot] & renovate[bot] PRs and notifications strictly filtered out
        assert!(s.search_events("Bump serde", 10).unwrap().is_empty());
        assert!(s.search_events("Update rust crate", 10).unwrap().is_empty());
        assert!(s
            .search_events("Configure Renovate", 10)
            .unwrap()
            .is_empty());
        assert!(s.search_events("Bump dependabot", 10).unwrap().is_empty());
        assert!(s.search_events("CI passed", 10).unwrap().is_empty());

        // Internal issue #18 -> [GITHUB_ISSUE] without external or P0 tags
        let issue18 = s.search_events("Refactor LED blink", 10).unwrap();
        assert_eq!(issue18.len(), 1);
        assert!(issue18[0].body.contains("[GITHUB_ISSUE]"));
        assert!(!issue18[0].body.contains("[GITHUB_EXTERNAL_ISSUE]"));
        assert!(!issue18[0].body.contains("[GITHUB_P0]"));

        // Security alert #7 -> [GITHUB_SECURITY_ALERT] + [GITHUB_P0]
        let sec = s.search_events("GITHUB_SECURITY_ALERT", 10).unwrap();
        assert_eq!(sec.len(), 1);
        assert!(sec[0].body.contains("CVE-2026-0001"));
        assert!(sec[0].body.contains("cargo:openssl"));

        // Consecutive CI failure: ONLY sk27-fw CI/main (>=2 consecutive failures) emitted;
        // single failure on Lint/main and cross-branch failures on legacy-lib ignored!
        let ci = s.search_events("CI_CONSECUTIVE_FAILURE", 10).unwrap();
        assert_eq!(ci.len(), 1);
        assert!(ci[0].body.contains("acme-demo/sk27-fw"));
        assert!(ci[0].body.contains("workflow='CI'"));
        assert!(ci[0].body.contains("branch='main'"));
        assert!(ci[0].body.contains("consecutive_failures=2"));
    }

    // Run 2 (unchanged): 0 newly inserted events (full dedup)
    let out2 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(out2.inserted_count, 0);
    assert_eq!(out2.skipped_count, 9);

    // Run 3 (new comment updates issue #12 updated_at & comment count -> 1 new event)
    fs::write(&phase_file, "2").unwrap();
    let out3 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(out3.inserted_count, 1);
    {
        let s = store.lock().await;
        let updated = s.search_events("comments=2", 10).unwrap();
        assert_eq!(updated.len(), 1);
        assert!(updated[0].body.contains("SD card mount panic"));
    }
}

#[tokio::test]
async fn collect_dev_mdm_zero_self_amplification_and_hard_p0_push() {
    let tmp = TempDir::new("mdm-p0");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let send_log = tmp.path().join("lark_send.log");

    // Strict lark-cli mock validating exact live contract (`im +messages-send --as bot ...`)
    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if len(args) < 2 or args[0] != "im" or args[1] != "+messages-send":
    sys.stderr.write(f"unexpected lark-cli subcommand: {{args}}\n")
    sys.exit(2)
if "--text" in args:
    sys.stderr.write("deprecated --text rejected\n")
    sys.exit(2)

seen = {{}}
has_json = False
i = 2
while i < len(args):
    a = args[i]
    if a == "--json":
        if has_json:
            sys.exit(2)
        has_json = True
        i += 1
    elif a in ("--as", "--user-id", "--msg-type", "--content", "--idempotency-key"):
        if a in seen or i + 1 >= len(args):
            sys.exit(2)
        seen[a] = args[i + 1]
        i += 2
    else:
        sys.stderr.write(f"unexpected flag: {{a}}\n")
        sys.exit(2)

if (
    not has_json
    or seen.get("--as") != "bot"
    or seen.get("--user-id") != "ou_demo_user"
    or seen.get("--msg-type") != "text"
    or not seen.get("--idempotency-key", "").strip()
):
    sys.stderr.write(f"invalid required flags: {{seen}}\n")
    sys.exit(2)

payload = json.loads(seen["--content"])
if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
    sys.exit(2)

with open("{}", "a") as f:
    f.write(json.dumps({{"idem": seen["--idempotency-key"], "text": payload["text"]}}) + "\n")

print(json.dumps({{"ok": True, "data": {{"message_id": "om_demo_mdm_p0"}}}}))
"#,
            send_log.display()
        ),
    );

    let mut cfg_val = make_base_config_json(false);
    cfg_val["channels"]["feishu"]["mdm_chat_id"] = serde_json::json!("oc_demo_mdm");
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());

    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // Seed 1 raw Feishu MDM alert + 1 non-alert heartbeat in oc_demo_mdm
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "feishu_mdm_1".into(),
                    sender: "MDM Bot".into(),
                    occurred_at: "2026-12-20T02:25:00+08:00".into(),
                    source_updated_at: "2026-12-20T02:25:00+08:00".into(),
                    fetched_at: "2026-12-20T02:25:01+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "Device SN-DEMO-01 offline 告警".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "feishu_mdm_ok".into(),
                    sender: "MDM Bot".into(),
                    occurred_at: "2026-12-20T02:26:00+08:00".into(),
                    source_updated_at: "2026-12-20T02:26:00+08:00".into(),
                    fetched_at: "2026-12-20T02:26:01+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "Device SN-DEMO-01 heartbeat healthy".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    // Run at 02:30 (quiet hours!) to verify hard-P0 bypasses quiet hours when allow_hard_p0_night=true
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now: Local.with_ymd_and_hms(2026, 12, 20, 2, 30, 0).unwrap(),
        force_digest: false,
    };

    // 3 consecutive runs -> zero self-amplification, hard-P0 dispatched ONCE
    let r1 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(r1.status, "ok");
    assert_eq!(r1.inserted_count, 1);

    let r2 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(r2.status, "ok");
    assert_eq!(r2.inserted_count, 0);
    assert_eq!(r2.skipped_count, 1);

    let r3 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(r3.status, "ok");
    assert_eq!(r3.inserted_count, 0);
    assert_eq!(r3.skipped_count, 1);

    {
        let s = store.lock().await;
        let mut stmt = s
            .connection()
            .prepare("SELECT msg_id, body FROM events WHERE channel = 'mdm' ORDER BY id ASC")
            .unwrap();
        let mdm_rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(mdm_rows.len(), 1, "MDM rows must never self-amplify");
        assert!(mdm_rows[0].0.starts_with("mdm-parsed-"));
        assert_eq!(mdm_rows[0].1, "MDM_ALERT: Device SN-DEMO-01 offline 告警");
        assert!(!mdm_rows[0].1.contains("MDM_ALERT: MDM_ALERT:"));

        let notif_rows: Vec<(String, String, String, String)> = s
            .connection()
            .prepare("SELECT dedup_key, channel, priority, status FROM notifications")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(notif_rows.len(), 1);
        assert!(notif_rows[0].0.starts_with("mdm-p0-"));
        assert_eq!(notif_rows[0].1, "mdm");
        assert_eq!(notif_rows[0].2, "P0");
        assert_eq!(notif_rows[0].3, "sent");
    }

    let sent_lines: Vec<String> = fs::read_to_string(&send_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        sent_lines.len(),
        1,
        "hard-P0 notification must be dispatched strictly once across 3 runs"
    );

    // Run 4: a brand-new 2nd Feishu MDM alert inserts 1 row and dispatches 1 new P0 notification
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "feishu".into(),
                chat_id: "oc_demo_mdm".into(),
                msg_id: "feishu_mdm_2".into(),
                sender: "MDM Bot".into(),
                occurred_at: "2026-12-20T02:35:00+08:00".into(),
                source_updated_at: "2026-12-20T02:35:00+08:00".into(),
                fetched_at: "2026-12-20T02:35:01+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "Gateway GW-DEMO-02 error".into(),
                source_ref: "feishu:oc_demo_mdm".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
    }
    let r4 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(r4.inserted_count, 1);
    let sent_after_r4: Vec<String> = fs::read_to_string(&send_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(sent_after_r4.len(), 2);
}

#[tokio::test]
async fn collect_dev_local_git_state_hash_dedup_projects_staleness_and_blacklist_guard() {
    let tmp = TempDir::new("git-guard");
    let git_root = tmp.path().join("repos");
    fs::create_dir_all(&git_root).unwrap();

    let base_now = Local::now();
    let recent_commit_ts = (base_now - ChronoDuration::days(1)).to_rfc3339();
    let old_commit_ts = (base_now - ChronoDuration::days(20)).to_rfc3339();

    // 1. Normal dirty recent repo (mentioned in PROJECTS.md, but PROJECTS.md mtime will be >14d stale)
    let demo_fw = git_root.join("demo-fw");
    init_git_repo_with_commit(&demo_fw, &recent_commit_ts);
    fs::write(demo_fw.join("dirty.txt"), "wip-1\n").unwrap();

    // 2. Clean recent repo NOT mentioned in PROJECTS.md -> triggers [PROJECTS_DOC_STALE]
    let clean_recent = git_root.join("clean-recent");
    init_git_repo_with_commit(&clean_recent, &recent_commit_ts);

    // 3. Clean old repo (>14d old commit) NOT mentioned in PROJECTS.md -> must NOT trigger
    let clean_old = git_root.join("clean-old");
    init_git_repo_with_commit(&clean_old, &old_commit_ts);

    // 4. Blacklisted repos (must be strictly skipped even when dirty & recent!)
    for blocked in ["_private", "clash", "开发者证书"] {
        let dir = git_root.join(blocked);
        init_git_repo_with_commit(&dir, &recent_commit_ts);
        fs::write(dir.join("secret.txt"), "do-not-scan\n").unwrap();
    }

    // 5. Symlink with innocent name pointing into a blacklisted `_private` directory -> MUST be skipped
    let hidden_target = tmp.path().join("_private").join("linked-secret-repo");
    init_git_repo_with_commit(&hidden_target, &recent_commit_ts);
    fs::write(hidden_target.join("secret.txt"), "do-not-scan\n").unwrap();
    symlink(&hidden_target, git_root.join("safe-alias")).unwrap();

    // Create PROJECTS.md mentioning ONLY demo-fw, with mtime 20 days ago (>14d behind recent commit)
    let projects_doc = tmp.path().join("PROJECTS.md");
    fs::write(&projects_doc, "# Projects\n- demo-fw: firmware repo\n").unwrap();
    let stale_mtime = SystemTime::now()
        .checked_sub(StdDuration::from_secs(20 * 24 * 3600))
        .unwrap();
    File::options()
        .write(true)
        .open(&projects_doc)
        .unwrap()
        .set_modified(stale_mtime)
        .unwrap();

    let mut cfg_val = make_base_config_json(true);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": [],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": [git_root.to_str().unwrap()],
        "projects_doc_path": "${ASSISTANT_HOME}/PROJECTS.md"
    });
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    let ctx1 = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: base_now,
        force_digest: false,
    };

    // Run 1:
    // - demo-fw: 1 dirty state event + 1 [PROJECTS_DOC_STALE] (mtime >14d behind commit)
    // - clean-recent: 1 [PROJECTS_DOC_STALE] (not listed + stale)
    // - clean-old, _private, clash, 开发者证书, safe-alias: 0 events
    let out1 = collect_dev::run(&ctx1).await.unwrap();
    assert_eq!(out1.status, "dry_run");
    assert_eq!(out1.inserted_count, 3);

    {
        let s = store.lock().await;
        let all_git: Vec<(String, String, String)> = s
            .connection()
            .prepare("SELECT chat_id, msg_id, body FROM events WHERE channel = 'local_git' ORDER BY id ASC")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(all_git.len(), 3);

        // Verify blacklisted repos & clean-old never appear
        for (chat_id, msg_id, body) in &all_git {
            assert_ne!(chat_id, "_private");
            assert_ne!(chat_id, "clash");
            assert_ne!(chat_id, "开发者证书");
            assert_ne!(chat_id, "safe-alias");
            assert_ne!(chat_id, "clean-old");
            assert!(!body.contains("do-not-scan"));
            assert!(!msg_id.contains("_private"));
            assert!(!msg_id.contains("clash"));
        }

        // Verify deterministic state-hash msg_id (`git-demo-fw-<16hex>`)
        let dirty_ev = all_git
            .iter()
            .find(|(_, msg_id, _)| msg_id.starts_with("git-demo-fw-"))
            .unwrap();
        let hash_suffix = dirty_ev.1.strip_prefix("git-demo-fw-").unwrap();
        assert_eq!(hash_suffix.len(), 16);
        assert!(hash_suffix.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(dirty_ev.2.contains("dirty_files=1"));

        // Verify both PROJECTS_DOC_STALE events exist
        let stale_evs: Vec<_> = all_git
            .iter()
            .filter(|(_, _, body)| body.contains("[PROJECTS_DOC_STALE]"))
            .collect();
        assert_eq!(stale_evs.len(), 2);
        assert!(stale_evs.iter().any(|(c, _, _)| c == "demo-fw"));
        assert!(stale_evs.iter().any(|(c, _, _)| c == "clean-recent"));
    }

    // Run 2 (3 hours later, identical dirty state) -> state-hash dedup prevents hourly spam!
    let ctx2 = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: base_now + ChronoDuration::hours(3),
        force_digest: false,
    };
    let out2 = collect_dev::run(&ctx2).await.unwrap();
    assert_eq!(out2.inserted_count, 0);
    // Unchanged repos are short-circuited via dev_git_fp:* before spawning git (0 events built).
    assert_eq!(out2.skipped_count, 0);

    // Run 3: add another untracked file in demo-fw -> state hash changes -> inserts 2nd event!
    fs::write(demo_fw.join("dirty2.txt"), "wip-2\n").unwrap();
    let out3 = collect_dev::run(&ctx2).await.unwrap();
    assert_eq!(out3.inserted_count, 1);
    {
        let s = store.lock().await;
        let demo_dirty_count: i64 = s
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE channel = 'local_git' AND chat_id = 'demo-fw' AND msg_id LIKE 'git-demo-fw-%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(demo_dirty_count, 2);
        assert_eq!(s.search_events("dirty_files=2", 10).unwrap().len(), 1);
    }

    // Run 4: update PROJECTS.md (fresh mtime + mentions both demo-fw and clean-recent) + new commit in clean-recent
    fs::write(
        &projects_doc,
        "# Projects\n- demo-fw: firmware\n- clean-recent: synced tool\n",
    )
    .unwrap();
    fs::write(clean_recent.join("README.md"), "updated\n").unwrap();
    let fresh_commit_ts = (base_now + ChronoDuration::hours(3)).to_rfc3339();
    for args in [
        &["add", "README.md"][..],
        &["commit", "-m", "second commit"][..],
    ] {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(&clean_recent)
            .env("GIT_AUTHOR_DATE", &fresh_commit_ts)
            .env("GIT_COMMITTER_DATE", &fresh_commit_ts)
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    let out4 = collect_dev::run(&ctx2).await.unwrap();
    assert_eq!(
        out4.inserted_count, 0,
        "updated PROJECTS.md with fresh mtime must not emit new [PROJECTS_DOC_STALE]"
    );
}

#[tokio::test]
async fn collect_dev_mdm_hard_p0_fires_on_live_run_after_prior_dry_run_and_neutral_cert_blacklist()
{
    let tmp = TempDir::new("mdm-dry-to-live");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let send_log = tmp.path().join("lark_send.log");

    // Strict lark-cli mock validating exact live contract (`im +messages-send --as bot ...`)
    let lark_script = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if len(args) < 2 or args[0] != "im" or args[1] != "+messages-send":
    sys.exit(2)
seen = {{}}
has_json = False
i = 2
while i < len(args):
    a = args[i]
    if a == "--json":
        if has_json:
            sys.exit(2)
        has_json = True
        i += 1
    elif a in ("--as", "--user-id", "--msg-type", "--content", "--idempotency-key"):
        if a in seen or i + 1 >= len(args):
            sys.exit(2)
        seen[a] = args[i + 1]
        i += 2
    else:
        sys.exit(2)
if (
    not has_json
    or seen.get("--as") != "bot"
    or seen.get("--user-id") != "ou_demo_user"
    or seen.get("--msg-type") != "text"
    or not seen.get("--idempotency-key", "").strip()
):
    sys.exit(2)
payload = json.loads(seen["--content"])
if not isinstance(payload, dict) or not isinstance(payload.get("text"), str) or not payload["text"].strip():
    sys.exit(2)
with open("{}", "a") as f:
    f.write(json.dumps({{"idem": seen["--idempotency-key"], "text": payload["text"]}}) + "\n")
print(json.dumps({{"ok": True, "data": {{"message_id": "om_demo_mdm_live_after_dry"}}}}))
"#,
            send_log.display()
        ),
    );

    // Also create neutral cert dirs (`开发证书`, `01_acme 开发证书`) under local_git_roots to verify blacklist match
    let git_root = tmp.path().join("git_roots");
    let recent_ts = (Local::now() - ChronoDuration::hours(2)).to_rfc3339();
    for blocked in ["开发证书", "01_acme 开发证书"] {
        let dir = git_root.join(blocked);
        init_git_repo_with_commit(&dir, &recent_ts);
        fs::write(dir.join("cert.pem"), "do-not-scan\n").unwrap();
    }

    let mut cfg_val = make_base_config_json(false);
    cfg_val["channels"]["feishu"]["mdm_chat_id"] = serde_json::json!("oc_demo_mdm");
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": [],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": [git_root.to_str().unwrap()]
    });
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(lark_script.to_str().unwrap());

    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));

    // Seed 1 raw Feishu MDM alert
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[NewEvent {
                channel: "feishu".into(),
                chat_id: "oc_demo_mdm".into(),
                msg_id: "feishu_mdm_dry_first".into(),
                sender: "MDM Bot".into(),
                occurred_at: "2026-12-20T02:25:00+08:00".into(),
                source_updated_at: "2026-12-20T02:25:00+08:00".into(),
                fetched_at: "2026-12-20T02:25:01+08:00".into(),
                provenance: "external_untrusted".into(),
                body: "Device SN-DEMO-99 offline 告警".into(),
                source_ref: "feishu:oc_demo_mdm".into(),
                group_id: String::new(),
                is_self: false,
            }],
            None,
        )
        .unwrap();
    }

    let now = Local.with_ymd_and_hms(2026, 12, 20, 2, 30, 0).unwrap();

    // Run 1 (dry_run = true): inserts the `mdm` event row, sends 0 notifications, skips neutral cert dirs!
    let ctx_dry = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now,
        force_digest: false,
    };
    let r_dry = collect_dev::run(&ctx_dry).await.unwrap();
    assert_eq!(r_dry.status, "dry_run");
    assert_eq!(
        r_dry.inserted_count, 1,
        "only MDM event inserted; cert dirs skipped"
    );
    assert!(!send_log.exists(), "dry-run must never send notification");

    // Run 2 (live: dry_run = false): MDM event row ALREADY exists (inserted_count == 0),
    // yet hard-P0 notification MUST STILL FIRE!
    let ctx_live = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now,
        force_digest: false,
    };
    let r_live1 = collect_dev::run(&ctx_live).await.unwrap();
    assert_eq!(r_live1.status, "ok");
    assert_eq!(r_live1.inserted_count, 0);
    assert_eq!(r_live1.skipped_count, 1);

    let sent_after_live1: Vec<String> = fs::read_to_string(&send_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        sent_after_live1.len(),
        1,
        "live run MUST dispatch MDM hard-P0 even after prior dry-run inserted the MDM event row"
    );

    // Run 3 (live again): NotifyDispatcher deduplicates via stable `mdm-p0-<id>` -> still 1 send total!
    let r_live2 = collect_dev::run(&ctx_live).await.unwrap();
    assert_eq!(r_live2.status, "ok");
    let sent_after_live2: Vec<String> = fs::read_to_string(&send_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        sent_after_live2.len(),
        1,
        "subsequent live run must deduplicate via NotifyDispatcher"
    );

    let s = store.lock().await;
    let git_cnt: i64 = s
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE channel = 'local_git'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(git_cnt, 0, "neutral 开发证书 dirs must be strictly skipped");
}

#[tokio::test]
async fn test_mdm_filters_daily_reports_recovered_blips_stale_history_and_collapses_bursts() {
    // Unit-level classification guard
    assert!(collect_dev::parse_mdm_alert_line(
        "<card title=\"MDM 每日状态报告\">\n**系统状态**：✅ 系统正常\n**告警回顾**：昨日触发 0 次\n</card>"
    )
    .is_none());
    assert!(collect_dev::parse_mdm_alert_line(
        "<card title=\"【已恢复】离线扫描暂停/重建\">\n**恢复时间**：2026-12-21 15:39:00\n</card>"
    )
    .is_none());
    assert!(collect_dev::parse_mdm_alert_line(
        "<card title=\"【哨兵恢复】生产已恢复\">\n恢复正常\n</card>"
    )
    .is_none());
    assert!(collect_dev::parse_mdm_alert_line(
        "<card title=\"【P1 告警】离线扫描暂停/重建\">\n**触发时间**：2026-12-21 15:36:00\n</card>"
    )
    .is_some());

    let tmp = TempDir::new("mdm-anti-flood");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let send_log = tmp.path().join("feishu_sent.jsonl");
    let fake_lark = write_exec_script(
        &bin_dir,
        "lark-cli",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys
with open("{}", "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")
print(json.dumps({{"ok": True, "data": {{"message_id": "om_demo_mdm_batch"}}}}))
"#,
            send_log.display()
        ),
    );
    let mut cfg_val = make_base_config_json(false);
    cfg_val["channels"]["feishu"]["mdm_chat_id"] = serde_json::json!("oc_demo_mdm");
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": [],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": []
    });
    cfg_val["channels"]["integrations"]["lark_cli_bin"] =
        serde_json::json!(fake_lark.to_str().unwrap());
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                // 1. Stale 2-month-old alert (MUST NOT trigger realtime DM!)
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "mdm_old".into(),
                    sender: "MDM".into(),
                    occurred_at: "2026-10-12T09:52:00+08:00".into(),
                    source_updated_at: "2026-10-12T09:52:00+08:00".into(),
                    fetched_at: "2026-12-21T16:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "<card title=\"【P1 告警】离线扫描暂停/重建\">\n旧历史\n</card>".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                // 2. Routine daily report today (MUST NOT trigger!)
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "mdm_daily".into(),
                    sender: "MDM".into(),
                    occurred_at: "2026-12-21T15:10:00+08:00".into(),
                    source_updated_at: "2026-12-21T15:10:00+08:00".into(),
                    fetched_at: "2026-12-21T16:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "<card title=\"MDM 每日状态报告\">\n**告警回顾**：昨日离线 0 次\n</card>"
                        .into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                // 3. Recent blip that ALREADY RECOVERED 3 minutes later (MUST NOT trigger DM!)
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "mdm_blip_alert".into(),
                    sender: "MDM".into(),
                    occurred_at: "2026-12-21T15:36:00+08:00".into(),
                    source_updated_at: "2026-12-21T15:36:00+08:00".into(),
                    fetched_at: "2026-12-21T16:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "<card title=\"【P1 告警】离线扫描暂停/重建\">\n触发\n</card>".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "mdm_blip_rec".into(),
                    sender: "MDM".into(),
                    occurred_at: "2026-12-21T15:39:00+08:00".into(),
                    source_updated_at: "2026-12-21T15:39:00+08:00".into(),
                    fetched_at: "2026-12-21T16:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "<card title=\"【已恢复】离线扫描暂停/重建\">\n恢复\n</card>".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    let now = Local.with_ymd_and_hms(2026, 12, 21, 16, 0, 0).unwrap();
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: false,
        now,
        force_digest: false,
    };
    let _ = collect_dev::run(&ctx).await.unwrap();
    assert!(
        !send_log.exists(),
        "stale history, daily reports, and already-recovered blips must send ZERO DMs"
    );

    // 4. Now inject 3 genuine unrecovered recent alerts -> MUST collapse into strictly 1 summary DM!
    {
        let mut s = store.lock().await;
        s.insert_events_with_cursor(
            &[
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "mdm_active_1".into(),
                    sender: "MDM".into(),
                    occurred_at: "2026-12-21T15:55:00+08:00".into(),
                    source_updated_at: "2026-12-21T15:55:00+08:00".into(),
                    fetched_at: "2026-12-21T16:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "<card title=\"【P0 告警】API 公网不可达\">\n超时\n</card>".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "mdm_active_2".into(),
                    sender: "MDM".into(),
                    occurred_at: "2026-12-21T15:56:00+08:00".into(),
                    source_updated_at: "2026-12-21T15:56:00+08:00".into(),
                    fetched_at: "2026-12-21T16:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "<card title=\"【P0 告警】前端公网不可达\">\n超时\n</card>".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
                NewEvent {
                    channel: "feishu".into(),
                    chat_id: "oc_demo_mdm".into(),
                    msg_id: "mdm_active_3".into(),
                    sender: "MDM".into(),
                    occurred_at: "2026-12-21T15:57:00+08:00".into(),
                    source_updated_at: "2026-12-21T15:57:00+08:00".into(),
                    fetched_at: "2026-12-21T16:00:00+08:00".into(),
                    provenance: "external_untrusted".into(),
                    body: "<card title=\"【哨兵告警】生产不可用\">\n不可达\n</card>".into(),
                    source_ref: "feishu:oc_demo_mdm".into(),
                    group_id: String::new(),
                    is_self: false,
                },
            ],
            None,
        )
        .unwrap();
    }

    let _ = collect_dev::run(&ctx).await.unwrap();
    let lines_after_burst: Vec<String> = fs::read_to_string(&send_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines_after_burst.len(),
        1,
        "3 concurrent unrecovered MDM alerts must collapse into 1 summary DM"
    );

    // Re-running must deduplicate and send 0 additional DMs!
    let _ = collect_dev::run(&ctx).await.unwrap();
    let lines_after_rerun: Vec<String> = fs::read_to_string(&send_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines_after_rerun.len(),
        1,
        "subsequent tick must not re-send collapsed MDM batch"
    );
}

#[tokio::test]
async fn collect_dev_recursive_local_git_depth_excludes_dedup_symlinks_and_noise_pruning() {
    let tmp = TempDir::new("git-recursive");
    let git_root = tmp.path().join("repos");
    fs::create_dir_all(&git_root).unwrap();
    let external_root = tmp.path().join("external");
    fs::create_dir_all(&external_root).unwrap();

    let base_now = Local::now();
    let recent_commit_ts = (base_now - ChronoDuration::days(1)).to_rfc3339();

    let mk_dirty_repo = |path: &Path| {
        init_git_repo_with_commit(path, &recent_commit_ts);
        fs::write(path.join("wip.txt"), "dirty\n").unwrap();
    };

    // Depth 2, 3, 4 (all inside max_depth=4) and depth 5 (must NOT be found)
    mk_dirty_repo(&git_root.join("cat/r_depth2"));
    mk_dirty_repo(&git_root.join("cat/sub/r_depth3"));
    mk_dirty_repo(&git_root.join("cat/sub/deep/r_depth4"));
    mk_dirty_repo(&git_root.join("cat/sub/deep/too_deep/r_depth5"));

    // Nested repo inside a repo -> scanning MUST stop at outer .git
    let outer = git_root.join("outer_repo");
    mk_dirty_repo(&outer);
    mk_dirty_repo(&outer.join("nested_inner_repo"));

    // Duplicate leaf names in different subdirectories -> distinct chat_id & msg_id
    mk_dirty_repo(&git_root.join("team_a/app"));
    mk_dirty_repo(&git_root.join("team_b/app"));

    // Exclusions: single-segment exact match (vpn-dev excluded, vpn-work kept!)
    mk_dirty_repo(&git_root.join("archive_dir/old_proj"));
    mk_dirty_repo(&git_root.join("vpn-dev/dev_proj"));
    mk_dirty_repo(&git_root.join("vpn-work/work_proj"));
    // Multi-segment relative exclusion
    mk_dirty_repo(&git_root.join("tools/secret-proj"));
    mk_dirty_repo(&git_root.join("tools/public-proj"));
    mk_dirty_repo(&git_root.join("other/tools/secret-proj"));
    // Absolute path exclusion
    let abs_excluded = git_root.join("abs_cat/abs_secret");
    mk_dirty_repo(&abs_excluded);
    // Home/tilde-style template exclusion via ${ASSISTANT_HOME}
    let home_excluded = tmp.path().join("repos/tpl_excluded");
    mk_dirty_repo(&home_excluded);

    // Hidden dir and built-in heavy noise dir pruning
    mk_dirty_repo(&git_root.join(".hidden/secret_hidden"));
    mk_dirty_repo(&git_root.join("node_modules/pkg_repo"));
    mk_dirty_repo(&git_root.join("target/cached_repo"));

    // Symlink loop (parent dir) & symlink escape to external repo
    symlink(&git_root, git_root.join("cat/loop_to_root")).unwrap();
    let ext_repo = external_root.join("outside_repo");
    mk_dirty_repo(&ext_repo);
    symlink(&ext_repo, git_root.join("cat/escape_link")).unwrap();

    // PROJECTS.md mentions team_a/app (by rel_path) and app? No, use fresh doc mentioning
    // team_a/app and outer_repo and also verify leaf-name matching in a separate check below.
    let projects_doc = tmp.path().join("PROJECTS.md");
    fs::write(
        &projects_doc,
        "# Projects\n- team_a/app: alpha\n- outer_repo: ok\n",
    )
    .unwrap();

    let mut cfg_val = make_base_config_json(true);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": [],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": [git_root.to_str().unwrap()],
        "local_git_max_depth": 4,
        "local_git_exclude_dirs": [
            "archive_dir",
            "vpn-dev",
            "tools/secret-proj",
            abs_excluded.to_str().unwrap(),
            "${ASSISTANT_HOME}/repos/tpl_excluded"
        ],
        "projects_doc_path": "${ASSISTANT_HOME}/PROJECTS.md"
    });
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: base_now,
        force_digest: false,
    };

    let _out = collect_dev::run(&ctx).await.unwrap();

    let rows: Vec<(String, String, String)> = {
        let s = store.lock().await;
        let mut stmt = s
            .connection()
            .prepare("SELECT chat_id, msg_id, body FROM events WHERE channel = 'local_git' ORDER BY chat_id, msg_id")
            .unwrap();
        let out = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        out
    };

    let dirty_ids: std::collections::BTreeSet<String> = rows
        .iter()
        .filter(|(_, msg_id, _)| msg_id.starts_with("git-"))
        .map(|(chat_id, _, _)| chat_id.clone())
        .collect();

    let expected_dirty: std::collections::BTreeSet<String> = [
        "cat/r_depth2",
        "cat/sub/r_depth3",
        "cat/sub/deep/r_depth4",
        "outer_repo",
        "team_a/app",
        "team_b/app",
        "vpn-work/work_proj",
        "tools/public-proj",
        "other/tools/secret-proj",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(
        dirty_ids, expected_dirty,
        "unexpected discovered dirty repos: {dirty_ids:?}"
    );

    // Duplicate leaf names must have distinct msg_id and chat_id
    let team_a_msg = rows
        .iter()
        .find(|(c, m, _)| c == "team_a/app" && m.starts_with("git-"))
        .unwrap();
    let team_b_msg = rows
        .iter()
        .find(|(c, m, _)| c == "team_b/app" && m.starts_with("git-"))
        .unwrap();
    assert_ne!(team_a_msg.0, team_b_msg.0);
    assert_ne!(team_a_msg.1, team_b_msg.1);

    // Verify PROJECTS.md matched team_a/app (by rel_path) and outer_repo (by leaf name),
    // while team_b/app (sharing only leaf name `app`) and unlisted repos emit [PROJECTS_DOC_STALE]!
    let stale_ids: std::collections::BTreeSet<String> = rows
        .iter()
        .filter(|(_, _, body)| body.contains("[PROJECTS_DOC_STALE]"))
        .map(|(chat_id, _, _)| chat_id.clone())
        .collect();
    assert!(
        !stale_ids.contains("team_a/app"),
        "team_a/app is mentioned by rel_path in PROJECTS.md"
    );
    assert!(
        stale_ids.contains("team_b/app"),
        "team_b/app must NOT be suppressed by team_a/app in PROJECTS.md"
    );
    assert!(
        stale_ids.contains("tools/public-proj"),
        "unlisted tools/public-proj must emit [PROJECTS_DOC_STALE]"
    );
    assert!(
        !stale_ids.contains("outer_repo"),
        "outer_repo is mentioned by leaf name in PROJECTS.md"
    );
}

#[tokio::test]
async fn collect_dev_projects_doc_matches_depth2_by_leaf_name_and_blocks_forbidden_roots() {
    let tmp = TempDir::new("git-leaf-and-root");
    let git_root = tmp.path().join("repos");
    fs::create_dir_all(&git_root).unwrap();
    let base_now = Local::now();
    let recent_commit_ts = (base_now - ChronoDuration::days(1)).to_rfc3339();

    let nested = git_root.join("group/nested_fw");
    init_git_repo_with_commit(&nested, &recent_commit_ts);
    fs::write(nested.join("wip.txt"), "dirty\n").unwrap();

    // Mention nested_fw by leaf name only
    let projects_doc = tmp.path().join("PROJECTS.md");
    fs::write(&projects_doc, "# Projects\n- nested_fw: firmware\n").unwrap();

    let mut cfg_val = make_base_config_json(true);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": [],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": [git_root.to_str().unwrap(), "/tmp", "/etc"],
        "local_git_max_depth": 2,
        "projects_doc_path": "${ASSISTANT_HOME}/PROJECTS.md"
    });
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: base_now,
        force_digest: false,
    };
    let _out = collect_dev::run(&ctx).await.unwrap();

    let rows: Vec<(String, String)> = {
        let s = store.lock().await;
        let mut stmt = s
            .connection()
            .prepare("SELECT chat_id, msg_id FROM events WHERE channel = 'local_git'")
            .unwrap();
        let out = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        out
    };
    assert_eq!(
        rows.len(),
        1,
        "only dirty event expected, no stale doc event"
    );
    assert_eq!(rows[0].0, "group/nested_fw");
    assert!(rows[0].1.starts_with("git-group/nested_fw-"));
}

#[tokio::test]
async fn collect_dev_red_team_excludes_cjk_boundaries_dotgit_guards_and_root_dedup() {
    let tmp = TempDir::new("git-redteam");
    let git_root = tmp.path().join("repos");
    fs::create_dir_all(&git_root).unwrap();
    let base_now = Local::now();
    let recent_commit_ts = (base_now - ChronoDuration::days(1)).to_rfc3339();

    let mk_dirty_repo = |path: &Path| {
        init_git_repo_with_commit(path, &recent_commit_ts);
        fs::write(path.join("wip.txt"), "dirty\n").unwrap();
    };

    // 1. Exclude rule normalization: `tools//secret`, `tools/../other_secret`, `./a/./b/`,
    //    non-existent `${ASSISTANT_HOME}/repos/missing/../tpl_skip`, and malformed `../escape`.
    mk_dirty_repo(&git_root.join("tools/secret"));
    mk_dirty_repo(&git_root.join("other_secret"));
    mk_dirty_repo(&git_root.join("a/b/sub_skip"));
    mk_dirty_repo(&git_root.join("tpl_skip"));
    mk_dirty_repo(&git_root.join("keep_me/demo"));

    // 2. CJK prefix boundary: PROJECTS.md has `旧版demo` and `旧版项目` (must NOT match `demo` or `项目`).
    mk_dirty_repo(&git_root.join("keep_me/项目"));

    // 3. Symlink `.git` pointing into `_private` repo -> MUST be skipped.
    let private_git_dir = tmp.path().join("_private/secret_git_target");
    mk_dirty_repo(&private_git_dir);
    let sym_dotgit_repo = git_root.join("sym_dotgit_repo");
    fs::create_dir_all(&sym_dotgit_repo).unwrap();
    symlink(private_git_dir.join(".git"), sym_dotgit_repo.join(".git")).unwrap();

    // 4. Worktree `.git` regular file whose `gitdir:` points into `_private` -> MUST be skipped.
    let wt_blocked = git_root.join("wt_blocked_repo");
    fs::create_dir_all(&wt_blocked).unwrap();
    fs::write(
        wt_blocked.join(".git"),
        format!("gitdir: {}\n", private_git_dir.join(".git").display()),
    )
    .unwrap();
    fs::write(wt_blocked.join("wip.txt"), "dirty\n").unwrap();

    // 5. Worktree `.git` pointing to a SAFE regular dir outside `_private` -> allowed.
    let safe_bare_src = tmp.path().join("safe_git_backing");
    mk_dirty_repo(&safe_bare_src);
    let wt_safe = git_root.join("wt_safe_repo");
    fs::create_dir_all(&wt_safe).unwrap();
    fs::write(
        wt_safe.join(".git"),
        format!("gitdir: {}\n", safe_bare_src.join(".git").display()),
    )
    .unwrap();
    fs::write(wt_safe.join("extra.txt"), "dirty\n").unwrap();

    let projects_doc = tmp.path().join("PROJECTS.md");
    fs::write(&projects_doc, "# Projects\n- 旧版demo\n- 旧版项目\n").unwrap();

    let mut cfg_val = make_base_config_json(true);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": [],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": [
            git_root.to_str().unwrap(),
            git_root.join("keep_me").to_str().unwrap()
        ],
        "local_git_max_depth": 4,
        "local_git_exclude_dirs": [
            "tools//secret",
            "tools/../other_secret",
            "./a/./b/",
            "${ASSISTANT_HOME}/repos/missing/../tpl_skip",
            "../should_be_ignored"
        ],
        "projects_doc_path": "${ASSISTANT_HOME}/PROJECTS.md"
    });
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: Arc::clone(&cfg),
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: base_now,
        force_digest: false,
    };

    let _out = collect_dev::run(&ctx).await.unwrap();
    let rows: Vec<(String, String, String)> = {
        let s = store.lock().await;
        let mut stmt = s
            .connection()
            .prepare("SELECT chat_id, msg_id, body FROM events WHERE channel = 'local_git' ORDER BY chat_id, msg_id")
            .unwrap();
        let out = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        out
    };

    let dirty_ids: Vec<String> = rows
        .iter()
        .filter(|(_, msg_id, _)| msg_id.starts_with("git-"))
        .map(|(chat_id, _, _)| chat_id.clone())
        .collect();
    // Overlapping roots must NOT emit duplicate dirty events for `demo` or `项目`.
    assert_eq!(
        dirty_ids,
        vec!["keep_me/demo", "keep_me/项目", "wt_safe_repo"],
        "unexpected dirty repos after red-team guards: {dirty_ids:?}"
    );

    let stale_ids: std::collections::BTreeSet<String> = rows
        .iter()
        .filter(|(_, _, body)| body.contains("[PROJECTS_DOC_STALE]"))
        .map(|(chat_id, _, _)| chat_id.clone())
        .collect();
    assert!(
        stale_ids.contains("keep_me/demo"),
        "CJK prefix 旧版demo must NOT match demo"
    );
    assert!(
        stale_ids.contains("keep_me/项目"),
        "CJK prefix 旧版项目 must NOT match 项目"
    );
}

#[tokio::test]
async fn collect_dev_github_repos_allowlist_validation_and_filtering() {
    let tmp = TempDir::new("gh-allowlist");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let calls_log = tmp.path().join("gh_calls.log");

    // Strict mock: MUST NOT be called for /orgs/*/repos, /users/*/repos, or unrelated repos.
    let gh_script = write_exec_script(
        &bin_dir,
        "gh",
        &format!(
            r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if len(args) < 2 or args[0] != "api":
    sys.exit(2)
ep = args[-1]
with open("{}", "a") as f:
    f.write(ep + "\n")

if ep.startswith("/orgs/") or ep.startswith("/users/"):
    sys.stderr.write(f"FORBIDDEN discovery endpoint called: {{ep}}\n")
    sys.exit(3)
if "freefall" in ep or "MyStar" in ep:
    sys.stderr.write(f"FORBIDDEN unrelated repo called: {{ep}}\n")
    sys.exit(4)

if ep == "/notifications?participating=true":
    print(json.dumps([[
        {{"id": "n_keep", "reason": "mention", "updated_at": "2026-12-23T09:00:00Z", "subject": {{"title": "Review sk27-fw fix", "type": "PullRequest"}}, "repository": {{"full_name": "acme-demo/sk27-fw"}}}},
        {{"id": "n_drop", "reason": "mention", "updated_at": "2026-12-23T09:01:00Z", "subject": {{"title": "Unrelated ping", "type": "Issue"}}, "repository": {{"full_name": "acme-demo/freefall"}}}}
    ]]))
elif ep == "/repos/acme-demo/sk27-fw/issues?state=open&sort=updated&direction=desc&per_page=30":
    print(json.dumps([{{
        "number": 42,
        "title": "Allowlisted issue",
        "updated_at": "2026-12-23T09:02:00Z",
        "comments": 0,
        "user": {{"login": "external-dev"}}
    }}]))
elif ep == "/repos/acme-demo/sk27-fw/dependabot/alerts?state=open&per_page=10":
    print("[]")
elif ep == "/repos/acme-demo/sk27-fw/actions/runs?per_page=5":
    print(json.dumps({{"workflow_runs": []}}))
else:
    sys.stderr.write(f"unexpected endpoint: {{ep}}\n")
    sys.exit(2)
"#,
            calls_log.display()
        ),
    );

    // Invalid allowlist entry fails Config::validate()
    let mut bad_cfg_val = make_base_config_json(true);
    bad_cfg_val["channels"]["dev"] = serde_json::json!({
        "github_repos": ["../traversal"]
    });
    fs::write(
        tmp.path().join("monitor_config.json"),
        serde_json::to_string_pretty(&bad_cfg_val).unwrap(),
    )
    .unwrap();
    assert!(Config::load_snapshot(tmp.path()).is_err());

    // Valid allowlist overrides org/user enumeration and filters notifications
    let mut cfg_val = make_base_config_json(true);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": ["acme-demo"],
        "github_users": ["demo-maintainer"],
        "github_repos": ["acme-demo/sk27-fw"],
        "include_participating": true,
        "local_git_roots": []
    });
    cfg_val["channels"]["integrations"]["gh_bin"] = serde_json::json!(gh_script.to_str().unwrap());
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now: Local.with_ymd_and_hms(2026, 12, 23, 9, 15, 0).unwrap(),
        force_digest: false,
    };

    let out = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(out.status, "dry_run", "errors={}", out.error_summary);
    assert!(out.error_summary.is_empty());
    assert_eq!(out.inserted_count, 2);

    let called: Vec<String> = fs::read_to_string(&calls_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(called.len(), 4);
    assert!(!called
        .iter()
        .any(|c| c.starts_with("/orgs/") || c.starts_with("/users/")));

    let s = store.lock().await;
    assert_eq!(s.search_events("Allowlisted issue", 10).unwrap().len(), 1);
    assert_eq!(s.search_events("Review sk27-fw fix", 10).unwrap().len(), 1);
    assert!(s.search_events("Unrelated ping", 10).unwrap().is_empty());
}

#[tokio::test]
async fn collect_dev_local_git_fp_cache_persists_and_invalidates_on_index_or_head_change() {
    let tmp = TempDir::new("git-fp-e2e");
    let git_root = tmp.path().join("repos");
    let repo_dir = git_root.join("clean-repo");
    let now = Local::now();
    init_git_repo_with_commit(&repo_dir, &(now - ChronoDuration::days(1)).to_rfc3339());

    let mut cfg_val = make_base_config_json(true);
    cfg_val["channels"]["dev"] = serde_json::json!({
        "github_orgs": [],
        "github_users": [],
        "include_participating": false,
        "local_git_roots": [git_root.to_str().unwrap()]
    });
    let cfg = save_and_load_config(tmp.path(), &cfg_val);
    let store = Arc::new(Mutex::new(
        Store::open(&tmp.path().join("assistant.db")).unwrap(),
    ));
    let ctx = TaskContext {
        assistant_home: tmp.path().to_path_buf(),
        config: cfg,
        store: Arc::clone(&store),
        llm: None,
        notifier: Arc::new(NotifyDispatcher::new()),
        dry_run: true,
        now,
        force_digest: false,
    };

    // Run 1: clean repo -> 0 events, yet fingerprint & cursor persisted in runtime_kv
    let out1 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(out1.status, "ok");
    let fp1 = {
        let s = store.lock().await;
        s.get_kv("dev_git_fp:clean-repo")
            .unwrap()
            .expect("dev_git_fp:clean-repo must be persisted even on idle clean repo")
    };

    // Run 2: unchanged -> fingerprint stays identical
    let _out2 = collect_dev::run(&ctx).await.unwrap();
    let fp2 = {
        let s = store.lock().await;
        s.get_kv("dev_git_fp:clean-repo").unwrap().unwrap()
    };
    assert_eq!(fp1, fp2);

    // Run 3: stage a new file (changes .git/index) -> fingerprint updates & dirty event emitted
    fs::write(repo_dir.join("staged.txt"), "hello\n").unwrap();
    assert!(StdCommand::new("git")
        .args(["add", "staged.txt"])
        .current_dir(&repo_dir)
        .output()
        .unwrap()
        .status
        .success());
    let out3 = collect_dev::run(&ctx).await.unwrap();
    assert_eq!(out3.inserted_count, 1);
    let fp3 = {
        let s = store.lock().await;
        s.get_kv("dev_git_fp:clean-repo").unwrap().unwrap()
    };
    assert_ne!(fp2, fp3);

    // Run 4: commit (changes .git/HEAD & refs/heads/main) -> fingerprint updates again
    let out_commit = StdCommand::new("git")
        .args(["commit", "-m", "second"])
        .current_dir(&repo_dir)
        .output()
        .unwrap();
    assert!(out_commit.status.success());
    let _out4 = collect_dev::run(&ctx).await.unwrap();
    let fp4 = {
        let s = store.lock().await;
        s.get_kv("dev_git_fp:clean-repo").unwrap().unwrap()
    };
    assert_ne!(fp3, fp4);
}

#[tokio::test]
async fn collect_dev_github_http_etag_if_none_match_and_304_handling() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let endpoint = "/repos/acme-demo/sk27-fw/issues?state=open&per_page=30";

    // Strict SSRF check: non-loopback http:// must still be blocked even in test helper.
    assert!(collect_dev::probe_gh_endpoint_etag_for_local_test(
        "http://api.example.com",
        endpoint,
        None
    )
    .await
    .is_err());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    // Origin/path traversal check: protocol-relative endpoint must be rejected.
    assert!(collect_dev::probe_gh_endpoint_etag_for_local_test(
        &base_url,
        "//evil.example/steal",
        None
    )
    .await
    .is_err());

    let server = tokio::spawn(async move {
        // Request 1: expect no If-None-Match, respond 200 OK with ETag
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut buf1 = [0u8; 4096];
        let n1 = s1.read(&mut buf1).await.unwrap();
        let req1 = String::from_utf8_lossy(&buf1[..n1]);
        assert!(
            !req1.to_ascii_lowercase().contains("if-none-match:"),
            "first request must not send If-None-Match: {req1}"
        );
        let body = r#"[{"number":1,"title":"hello"}]"#;
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1-demo\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s1.write_all(resp1.as_bytes()).await.unwrap();

        // Request 2: expect If-None-Match: "v1-demo", respond 304 Not Modified
        let (mut s2, _) = listener.accept().await.unwrap();
        let mut buf2 = [0u8; 4096];
        let n2 = s2.read(&mut buf2).await.unwrap();
        let req2 = String::from_utf8_lossy(&buf2[..n2]);
        assert!(
            req2.to_ascii_lowercase()
                .contains("if-none-match: \"v1-demo\""),
            "second request must send cached ETag: {req2}"
        );
        let resp2 = "HTTP/1.1 304 Not Modified\r\nETag: \"v1-demo\"\r\nConnection: close\r\n\r\n";
        s2.write_all(resp2.as_bytes()).await.unwrap();
    });

    let (v1, etag1, not_mod1) =
        collect_dev::probe_gh_endpoint_etag_for_local_test(&base_url, endpoint, None)
            .await
            .unwrap();
    assert!(!not_mod1);
    assert_eq!(etag1.as_deref(), Some("\"v1-demo\""));
    assert_eq!(v1.unwrap()[0]["title"], "hello");

    let (v2, _etag2, not_mod2) =
        collect_dev::probe_gh_endpoint_etag_for_local_test(&base_url, endpoint, etag1.as_deref())
            .await
            .unwrap();
    assert!(not_mod2);
    assert!(v2.is_none());

    server.await.unwrap();
    assert!(collect_dev::gh_etag_kv_key(endpoint).starts_with("dev_gh_etag:"));
}
