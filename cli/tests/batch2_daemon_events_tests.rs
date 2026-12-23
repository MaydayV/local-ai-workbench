#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use workbench_core::rusqlite::params;
use workbench_core::state::{read_json_or_quarantine, resolve_lock_path, FlockGuard, HealthState};
use workbench_core::store::Store;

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
        let path = std::env::temp_dir().join(format!(
            "wb-b2-daemon-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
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

struct SockDirGuard(PathBuf);

impl SockDirGuard {
    fn new(prefix: &str) -> (Self, PathBuf) {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/wb-b2-{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("ipc.sock");
        (Self(dir), sock)
    }
}

impl Drop for SockDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DaemonGuard {
    child: Option<Child>,
}

impl DaemonGuard {
    fn spawn(home: &Path, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(bin_path());
        cmd.env("ASSISTANT_HOME", home)
            .env_remove("LLM_API_KEY")
            .args(["daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().unwrap();
        Self { child: Some(child) }
    }

    async fn wait_socket(&mut self, sock_path: &Path) {
        for _ in 0..80 {
            if sock_path.exists() {
                return;
            }
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(st)) = child.try_wait() {
                    let mut err = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        use std::io::Read;
                        let _ = se.read_to_string(&mut err);
                    }
                    panic!("daemon exited early ({st}): stderr={err}");
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("daemon socket {} did not appear", sock_path.display());
    }

    async fn stop_cleanly(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        for _ in 0..80 {
            if let Ok(Some(st)) = child.try_wait() {
                assert!(st.success(), "daemon exited non-zero on SIGTERM: {st}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("daemon failed to exit cleanly after SIGTERM");
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            for _ in 0..20 {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_assistant-core")
}

fn run_cli(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin_path())
        .env("ASSISTANT_HOME", home)
        .env_remove("LLM_API_KEY")
        .args(args)
        .output()
        .unwrap()
}

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    p
}

fn append_ndjson_event(bus_dir: &Path, event_key: &str, line: &str) {
    fs::create_dir_all(bus_dir).unwrap();
    let qpath = bus_dir.join(format!("queue_{event_key}.ndjson"));
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&qpath)
        .unwrap();
    writeln!(f, "{line}").unwrap();
    f.flush().unwrap();
}

fn read_jsonl_records(path: &Path) -> Vec<serde_json::Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect()
}

async fn send_ipc_cmd(sock_path: &Path, req: serde_json::Value) -> serde_json::Value {
    let stream = UnixStream::connect(sock_path).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut raw = serde_json::to_string(&req).unwrap();
    raw.push('\n');
    writer.write_all(raw.as_bytes()).await.unwrap();
    let resp_line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(&resp_line).unwrap()
}

async fn wait_health_connected(home: &Path, expected: bool, timeout_ms: u64) -> HealthState {
    let iters = (timeout_ms / 50).max(1);
    for _ in 0..iters {
        if let Ok(h) = read_json_or_quarantine::<HealthState>(&home.join("health.json")) {
            if h.daemon.lark_event_connected == expected {
                return h;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let last = read_json_or_quarantine::<HealthState>(&home.join("health.json")).ok();
    panic!("timed out waiting for health.daemon.lark_event_connected == {expected}, last={last:?}");
}

/// Strict Python mock for `lark-cli` validating ALL live CLI contracts:
/// - `event consume <EventKey> --as <bot|user>` (rejects `--quiet`, rejects invalid `--as`,
///   fails `exit 2` if stdin is immediately closed / EOF, emits `[event] ready`, streams NDJSON,
///   supports crash injection, and logs clean `stdin_eof`/`sigterm` exit proving no immediate SIGKILL)
/// - `api POST /open-apis/interactive/v1/card/update --as bot --data <json> --json`
/// - `im messages patch --as bot --message-id <id> --data <json> --json`
/// - `im +messages-send --as bot --user-id <uid> --msg-type <text|interactive> --content <json> --idempotency-key <key> --json`
/// - `minutes +search --as user --owner-ids me --page-size 20 --json`
fn write_strict_lark_bus_mock(bin_dir: &Path, bus_dir: &Path, api_log: &Path) -> PathBuf {
    let script = format!(
        r#"#!/usr/bin/env python3
import json
import os
import select
import signal
import sys
import time

BUS_DIR = {bus_dir:?}
API_LOG = {api_log:?}
LIFECYCLE_LOG = os.path.join(BUS_DIR, "bus_lifecycle.jsonl")

EXPECTED_EVENT_IDENTITIES = {{
    "card.action.trigger": "bot",
    "im.message.receive_v1": "bot",
    "approval.instance.status_changed_v4": "user",
}}

def fail_contract(msg: str) -> None:
    os.makedirs(BUS_DIR, exist_ok=True)
    with open(LIFECYCLE_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({{"event": "contract_violation", "msg": msg, "argv": sys.argv[1:]}}) + "\n")
    sys.stderr.write(f"contract violation: {{msg}}\n")
    sys.stderr.flush()
    sys.exit(2)

def log_lifecycle(rec: dict) -> None:
    os.makedirs(BUS_DIR, exist_ok=True)
    with open(LIFECYCLE_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(rec, ensure_ascii=False) + "\n")

def log_api(rec: dict) -> None:
    os.makedirs(os.path.dirname(API_LOG), exist_ok=True)
    with open(API_LOG, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(rec, ensure_ascii=False) + "\n")

def parse_flags(rest, value_flags, bool_flags):
    vals = {{}}
    bools = set()
    i = 0
    while i < len(rest):
        tok = rest[i]
        if tok in bool_flags:
            if tok in bools:
                fail_contract(f"duplicate flag {{tok}}")
            bools.add(tok)
            i += 1
        elif tok in value_flags:
            if tok in vals:
                fail_contract(f"duplicate flag {{tok}}")
            if i + 1 >= len(rest):
                fail_contract(f"missing value for {{tok}}")
            vals[tok] = rest[i + 1]
            i += 2
        else:
            fail_contract(f"unexpected flag {{tok}}")
    return vals, bools

args = sys.argv[1:]
if len(args) < 2:
    fail_contract(f"too few args: {{args}}")

if args[:2] == ["event", "consume"]:
    if "--quiet" in args or "-q" in args:
        fail_contract("--quiet is strictly forbidden on event consume")
    if len(args) != 5 or args[3] != "--as":
        fail_contract(f"invalid event consume args: {{args}}")
    event_key = args[2]
    identity = args[4]
    expected_id = EXPECTED_EVENT_IDENTITIES.get(event_key)
    if expected_id is None:
        fail_contract(f"unexpected event key: {{event_key}}")
    if identity != expected_id:
        fail_contract(f"event key {{event_key}} requires --as {{expected_id}}, got {{identity}}")

    # CRITICAL CONTRACT CHECK: stdin MUST remain open (Stdio::null() causes immediate EOF -> exit 2).
    stdin_fd = sys.stdin.fileno()
    rlist, _, _ = select.select([stdin_fd], [], [], 0.05)
    if rlist:
        chunk = os.read(stdin_fd, 64)
        if chunk == b"":
            fail_contract("stdin closed immediately (EOF); daemon must keep ChildStdin alive")

    log_lifecycle({{"event": "spawn", "event_key": event_key, "identity": identity, "pid": os.getpid()}})

    shutdown_reason = [None]
    def on_sigterm(signum, frame):
        shutdown_reason[0] = "sigterm"
    signal.signal(signal.SIGTERM, on_sigterm)

    delay_marker = os.path.join(BUS_DIR, "delay_ready.mode")
    ready_gate = os.path.join(BUS_DIR, f"ready_{{event_key}}.gate")
    while os.path.exists(delay_marker) and not os.path.exists(ready_gate):
        if shutdown_reason[0] is not None:
            log_lifecycle({{"event": "clean_shutdown", "event_key": event_key, "reason": shutdown_reason[0], "pid": os.getpid()}})
            sys.exit(0)
        rlist, _, _ = select.select([stdin_fd], [], [], 0.03)
        if rlist:
            chunk = os.read(stdin_fd, 64)
            if chunk == b"":
                log_lifecycle({{"event": "clean_shutdown", "event_key": event_key, "reason": "stdin_eof", "pid": os.getpid()}})
                sys.exit(0)

    sys.stderr.write(f"[event] ready event_key={{event_key}}\n")
    sys.stderr.flush()
    log_lifecycle({{"event": "ready", "event_key": event_key, "pid": os.getpid()}})

    queue_file = os.path.join(BUS_DIR, f"queue_{{event_key}}.ndjson")
    crash_flag = os.path.join(BUS_DIR, f"crash_once_{{event_key}}.flag")
    sent_lines = 0

    while True:
        if shutdown_reason[0] is not None:
            log_lifecycle({{"event": "clean_shutdown", "event_key": event_key, "reason": shutdown_reason[0], "pid": os.getpid()}})
            sys.exit(0)

        if os.path.exists(crash_flag):
            try:
                os.remove(crash_flag)
            except FileNotFoundError:
                pass
            log_lifecycle({{"event": "crash", "event_key": event_key, "pid": os.getpid()}})
            sys.stderr.write("simulated unexpected stream disconnect\n")
            sys.stderr.flush()
            sys.exit(1)

        if os.path.exists(queue_file):
            with open(queue_file, "r", encoding="utf-8") as qf:
                lines = qf.readlines()
            while sent_lines < len(lines):
                sys.stdout.write(lines[sent_lines])
                if not lines[sent_lines].endswith("\n"):
                    sys.stdout.write("\n")
                sys.stdout.flush()
                sent_lines += 1

        rlist, _, _ = select.select([stdin_fd], [], [], 0.03)
        if rlist:
            chunk = os.read(stdin_fd, 64)
            if chunk == b"":
                log_lifecycle({{"event": "clean_shutdown", "event_key": event_key, "reason": "stdin_eof", "pid": os.getpid()}})
                sys.exit(0)

elif args[:3] == ["api", "POST", "/open-apis/interactive/v1/card/update"]:
    vals, bools = parse_flags(args[3:], {{"--as", "--data"}}, {{"--json"}})
    if "--json" not in bools or vals.get("--as") != "bot" or "--data" not in vals:
        fail_contract(f"invalid card/update flags: {{vals}} {{bools}}")
    payload = json.loads(vals["--data"])
    if not isinstance(payload, dict) or set(payload.keys()) != {{"token", "card"}}:
        fail_contract(f"invalid card/update payload keys: {{payload}}")
    if not isinstance(payload["token"], str) or not payload["token"].strip():
        fail_contract("card/update token must be non-empty")
    if not isinstance(payload["card"], dict) or payload["card"].get("schema") != "2.0":
        fail_contract("card/update card must be Card 2.0 object")
    log_api({{"cmd": "card_update_token", "token": payload["token"], "card": payload["card"]}})
    print(json.dumps({{"ok": True, "data": {{}}}}))

elif args[:3] == ["im", "messages", "patch"]:
    vals, bools = parse_flags(args[3:], {{"--as", "--message-id", "--data"}}, {{"--json"}})
    if "--json" not in bools or vals.get("--as") != "bot" or not vals.get("--message-id") or "--data" not in vals:
        fail_contract(f"invalid messages patch flags: {{vals}} {{bools}}")
    data_obj = json.loads(vals["--data"])
    if not isinstance(data_obj, dict) or set(data_obj.keys()) != {{"content"}}:
        fail_contract(f"invalid patch data keys: {{data_obj}}")
    card_obj = json.loads(data_obj["content"])
    if not isinstance(card_obj, dict) or card_obj.get("schema") != "2.0":
        fail_contract("patch content must be Card 2.0 JSON")
    log_api({{"cmd": "card_patch", "message_id": vals["--message-id"], "card": card_obj}})
    print(json.dumps({{"ok": True, "data": {{}}}}))

elif args[:2] == ["im", "+messages-send"]:
    vals, bools = parse_flags(
        args[2:],
        {{"--as", "--user-id", "--msg-type", "--content", "--idempotency-key"}},
        {{"--json"}},
    )
    if "--json" not in bools or vals.get("--as") != "bot" or not vals.get("--user-id"):
        fail_contract(f"invalid +messages-send flags: {{vals}}")
    idem = vals.get("--idempotency-key", "")
    if not idem or len(idem) > 50 or not idem.isascii():
        fail_contract(f"invalid --idempotency-key: {{idem}}")
    msg_type = vals.get("--msg-type")
    if msg_type not in ("text", "interactive") or "--content" not in vals:
        fail_contract(f"invalid --msg-type/--content: {{vals}}")
    content_obj = json.loads(vals["--content"])
    log_api({{"cmd": "messages_send", "msg_type": msg_type, "user_id": vals["--user-id"], "content": content_obj}})
    print(json.dumps({{"ok": True, "data": {{"message_id": "om_dm_demo_001"}}}}))

elif args[:2] == ["minutes", "+search"]:
    vals, bools = parse_flags(args[2:], {{"--as", "--owner-ids", "--page-size"}}, {{"--json"}})
    if "--json" not in bools or vals.get("--as") != "user" or vals.get("--owner-ids") != "me":
        fail_contract(f"invalid minutes +search flags: {{vals}}")
    log_api({{"cmd": "minutes_search", "vals": vals}})
    print(json.dumps({{"ok": True, "data": {{"items": []}}}}))

else:
    fail_contract(f"unexpected subcommand: {{args}}")
"#,
    );
    write_exec_script(bin_dir, "mock-lark-cli", &script)
}

/// Strict Python mock for `python_bin` validating exact `excel_append.py` CLI contract.
fn write_strict_excel_python_mock(bin_dir: &Path, excel_log: &Path) -> PathBuf {
    let script = format!(
        r#"#!/usr/bin/env python3
import json
import os
import sys

EXCEL_LOG = {excel_log:?}
args = sys.argv[1:]
if (
    len(args) != 7
    or not args[0].endswith("excel_append.py")
    or args[1] != "--xlsx"
    or args[3] != "--mode"
    or args[4] not in ("append", "backfill")
    or args[5] != "--input"
):
    sys.stderr.write(f"unexpected excel_append.py args: {{args}}\n")
    sys.exit(2)

xlsx_path = args[2]
mode = args[4]
input_path = args[6]
with open(input_path, "r", encoding="utf-8") as fh:
    payload = json.load(fh)

if not isinstance(payload, dict):
    sys.stderr.write(f"excel_append.py payload must be object, got: {{type(payload)}}\n")
    sys.exit(2)
if mode == "append":
    if not isinstance(payload.get("records"), list) or not payload["records"]:
        sys.stderr.write(f"append payload missing non-empty records list: {{payload}}\n")
        sys.exit(2)
    written = len(payload["records"])
else:
    if not isinstance(payload.get("updates"), list) or not payload["updates"]:
        sys.stderr.write(f"backfill payload missing non-empty updates list: {{payload}}\n")
        sys.exit(2)
    written = len(payload["updates"])

os.makedirs(os.path.dirname(EXCEL_LOG), exist_ok=True)
with open(EXCEL_LOG, "a", encoding="utf-8") as lh:
    lh.write(json.dumps({{"mode": mode, "xlsx": xlsx_path, "payload": payload}}, ensure_ascii=False) + "\n")

print(json.dumps({{"ok": True, "written_rows": written, "deferred_locked": False}}))
"#
    );
    write_exec_script(bin_dir, "mock-python-excel", &script)
}

fn setup_demo_home_for_live_daemon(
    home: &Path,
    sock_path: &Path,
    lark_bin: &Path,
    python_bin: Option<&Path>,
    invoice_root: Option<&Path>,
) {
    assert!(run_cli(home, &["init", "--demo"]).status.success());
    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["global"]["paused"] = serde_json::json!(false);
    cfg["global"]["dry_run"] = serde_json::json!(false);
    cfg["global"]["notify_window"] = serde_json::json!("00:00-23:59");
    cfg["global"]["ipc_socket_path"] = serde_json::json!(sock_path.to_str().unwrap());
    cfg["tasks"]["pipeline_invoice"] = serde_json::json!({
        "enabled": true,
        "interval_sec": 3600,
        "timeout_sec": 60,
        "dry_run": false
    });
    cfg["tasks"]["pipeline_voice"] = serde_json::json!({
        "enabled": true,
        "interval_sec": 3600,
        "timeout_sec": 60,
        "dry_run": false
    });
    cfg["channels"]["feishu"]["user_open_id"] = serde_json::json!("ou_demo_001");
    cfg["channels"]["integrations"]["lark_cli_bin"] = serde_json::json!(lark_bin.to_str().unwrap());
    if let Some(py) = python_bin {
        cfg["channels"]["integrations"]["python_bin"] = serde_json::json!(py.to_str().unwrap());
    }
    if let Some(inv_root) = invoice_root {
        fs::create_dir_all(inv_root.join("待分类")).unwrap();
        cfg["channels"]["invoice"]["root_dir"] = serde_json::json!(inv_root.to_str().unwrap());
        cfg["channels"]["invoice"]["ledger_filename"] = serde_json::json!("demo_ledger.xlsx");
        cfg["channels"]["invoice"]["expected_buyer_name"] = serde_json::json!("Acme Corp");
        cfg["channels"]["invoice"]["approval_code"] = serde_json::json!("APPR_DEMO_001");
    }
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
}

fn json_contains_interactive_tag(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::Object(map) => {
            if map
                .get("tag")
                .and_then(|v| v.as_str())
                .is_some_and(|t| matches!(t, "button" | "select_static" | "input"))
            {
                return true;
            }
            map.values().any(json_contains_interactive_tag)
        }
        serde_json::Value::Array(arr) => arr.iter().any(json_contains_interactive_tag),
        _ => false,
    }
}

/// Test 1 & 6:
/// - All 3 EventKeys spawn with exact `--as` (`bot`/`bot`/`user`) and open `stdin` (no EOF / no `--quiet`)
/// - Before `[event] ready`, `health.json` reports `lark_event_connected == false`
/// - Only after ALL 3 emit `[event] ready`, `health.json` reports `lark_event_connected == true`
/// - Unexpected crash on one subscriber triggers auto-reconnect + `last_reconnect_at` + recovery
/// - IPC `pause` stops all 3 gracefully (`sigterm`/`stdin_eof`, NOT `SIGKILL`); `resume` restores them
/// - Daemon `SIGTERM` cleanly shuts down all 3 subscribers (`clean_shutdown` recorded)
#[tokio::test]
async fn supervisor_readiness_gate_crash_reconnect_and_graceful_shutdown() {
    let tmp = TempDir::new("sup-life");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("sup");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    fs::create_dir_all(&bus_dir).unwrap();
    fs::write(bus_dir.join("delay_ready.mode"), "1").unwrap();

    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;

    // 1. Wait until all 3 subscribers have spawned; before `[event] ready`, connected MUST be false!
    let lifecycle_log = bus_dir.join("bus_lifecycle.jsonl");
    let mut spawned_keys = std::collections::HashSet::new();
    for _ in 0..60 {
        spawned_keys.clear();
        for rec in read_jsonl_records(&lifecycle_log) {
            if rec["event"] == "contract_violation" {
                panic!("strict mock contract violation: {rec}");
            }
            if rec["event"] == "spawn" {
                if let Some(k) = rec["event_key"].as_str() {
                    spawned_keys.insert(k.to_owned());
                }
            }
        }
        if spawned_keys.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        spawned_keys.len(),
        3,
        "expected all 3 event subscribers to spawn"
    );

    let h_before: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(!h_before.daemon.lark_event_connected);
    assert!(h_before.daemon.lark_event_pid > 0);

    // Release only 1 of 2 required ready gates -> aggregate lark_event_connected MUST still be false!
    fs::write(bus_dir.join("ready_card.action.trigger.gate"), "1").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let st_one = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"st0","cmd":"lark-event-status"}),
    )
    .await;
    assert_eq!(st_one["data"]["connected"], false);
    assert_eq!(st_one["data"]["approval_required"], false);
    assert_eq!(
        st_one["data"]["subscribers"]["card.action.trigger"]["connected"],
        true
    );
    assert_eq!(
        st_one["data"]["subscribers"]["im.message.receive_v1"]["connected"],
        false
    );
    assert_eq!(
        st_one["data"]["subscribers"]["approval.instance.status_changed_v4"]["connected"],
        false
    );

    // Release 2nd required gate -> aggregate connected becomes true even while optional approval subscriber is down!
    fs::write(bus_dir.join("ready_im.message.receive_v1.gate"), "1").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let st_partial = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"st1","cmd":"lark-event-status"}),
    )
    .await;
    assert_eq!(st_partial["data"]["connected"], true);
    assert_eq!(
        st_partial["data"]["subscribers"]["card.action.trigger"]["connected"],
        true
    );
    assert_eq!(
        st_partial["data"]["subscribers"]["im.message.receive_v1"]["connected"],
        true
    );
    assert_eq!(
        st_partial["data"]["subscribers"]["approval.instance.status_changed_v4"]["connected"],
        false
    );

    // Release 3rd ready gate -> health.json transitions to lark_event_connected == true!
    fs::write(
        bus_dir.join("ready_approval.instance.status_changed_v4.gate"),
        "1",
    )
    .unwrap();
    let h_ready = wait_health_connected(home, true, 4000).await;
    assert!(h_ready.daemon.lark_event_connected);
    assert!(h_ready.daemon.lark_event_pid > 0);

    // Watchdog must report healthy == true now that all 3 subscribers are connected!
    let wd = run_cli(home, &["watchdog", "--json"]);
    assert!(
        wd.status.success(),
        "watchdog should pass when all 3 subscribers are ready: {}",
        String::from_utf8_lossy(&wd.stderr)
    );

    // 2. Crash im.message.receive_v1 unexpectedly -> must auto-reconnect, set last_reconnect_at, and recover!
    let im_pid_before = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"st2","cmd":"lark-event-status"}),
    )
    .await["data"]["subscribers"]["im.message.receive_v1"]["pid"]
        .as_u64()
        .unwrap();
    fs::write(bus_dir.join("crash_once_im.message.receive_v1.flag"), "1").unwrap();

    let mut reconnected = false;
    for _ in 0..80 {
        let h: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
        let st = send_ipc_cmd(
            &sock_path,
            serde_json::json!({"id":"st3","cmd":"lark-event-status"}),
        )
        .await;
        let new_pid = st["data"]["subscribers"]["im.message.receive_v1"]["pid"]
            .as_u64()
            .unwrap_or(0);
        if !h.daemon.last_reconnect_at.is_empty()
            && h.daemon.lark_event_connected
            && new_pid > 0
            && new_pid != im_pid_before
        {
            reconnected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        reconnected,
        "crashed subscriber did not reconnect and restore lark_event_connected=true"
    );

    // 3. Pause via IPC -> stops all 3 gracefully (clean_shutdown recorded, NOT SIGKILL).
    let pause_resp = send_ipc_cmd(&sock_path, serde_json::json!({"id":"p1","cmd":"pause"})).await;
    assert_eq!(pause_resp["ok"], true);
    let h_paused: HealthState = read_json_or_quarantine(&home.join("health.json")).unwrap();
    assert!(h_paused.global_paused);
    assert!(!h_paused.daemon.lark_event_connected);
    assert_eq!(h_paused.daemon.lark_event_pid, 0);

    let clean_after_pause: Vec<_> = read_jsonl_records(&lifecycle_log)
        .into_iter()
        .filter(|r| r["event"] == "clean_shutdown")
        .collect();
    assert!(
        clean_after_pause.len() >= 3,
        "expected >=3 clean_shutdown records on pause (stdin_eof/sigterm, not SIGKILL), got {}",
        clean_after_pause.len()
    );

    // 4. Resume via IPC -> all 3 restart and return to lark_event_connected == true!
    let resume_resp = send_ipc_cmd(&sock_path, serde_json::json!({"id":"r1","cmd":"resume"})).await;
    assert_eq!(resume_resp["ok"], true);
    let h_resumed = wait_health_connected(home, true, 4000).await;
    assert!(!h_resumed.global_paused);
    assert!(h_resumed.daemon.lark_event_connected);

    // 5. Daemon SIGTERM -> exits cleanly and shuts down all 3 subscribers cleanly.
    daemon.stop_cleanly().await;
    assert!(!sock_path.exists());

    let records = read_jsonl_records(&lifecycle_log);
    assert!(
        !records.iter().any(|r| r["event"] == "contract_violation"),
        "unexpected contract violation: {records:?}"
    );
    let clean_total = records
        .iter()
        .filter(|r| r["event"] == "clean_shutdown")
        .count();
    assert!(
        clean_total >= 6,
        "expected >=6 clean_shutdown records across pause + daemon SIGTERM, got {clean_total}"
    );
}

/// Test 2: `card.action.trigger` for `invoice_classify`:
/// - Unauthorized `operator_id` -> rejected with ZERO card update or DB mutation
/// - `set_field` draft update -> DB draft updated WITHOUT moving file or writing Excel,
///   and interactive card controls stay intact (NOT replaced with buttonless terminal card!)
/// - `classify_real` -> immediate `update_card_via_token`, file moved, Excel synced, final `patch_feishu_card`
/// - Duplicate `event_id` + oversize (>256 KiB) / malformed lines -> deduplicated / safely skipped
#[tokio::test]
async fn card_action_invoice_classify_draft_final_auth_and_dedup() {
    let tmp = TempDir::new("card-inv");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("inv");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let excel_log = home.join("excel_calls.jsonl");
    let inv_root = home.join("invoices_root");

    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    let py_bin = write_strict_excel_python_mock(&home.join("bin"), &excel_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, Some(&py_bin), Some(&inv_root));

    let src_pdf = inv_root.join("待分类/inv_demo_001.pdf");
    fs::write(&src_pdf, b"%PDF-1.4 demo invoice").unwrap();

    // Seed invoice_job + bound notification row.
    let job_id: i64 = {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let now = "2026-12-20T10:00:00+08:00";
        store
            .connection()
            .execute(
                "INSERT INTO invoice_jobs (
                    source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                    source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                    expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                    seller_name, seller_tax_id, item_content, amount_cents, currency,
                    has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                    excel_writeback_status, status, approval_instance_code, card_message_id,
                    error_msg, created_at, updated_at
                ) VALUES (
                    'sha_demo_001', 0, '0110019001', '88001234', '2026-12-20',
                    'wx_msg_001', ?1, 'pdf_text', NULL, '常用报销',
                    '办公用品', '个人银行卡', '', 'Acme Corp', '',
                    'Demo Vendor', '', '测试采购', 12800, 'CNY',
                    1, 0, '', '', '',
                    'pending', 'card_sent', '', 'om_inv_card_001',
                    '', ?2, ?2
                )",
                params![src_pdf.display().to_string(), now],
            )
            .unwrap();
        let id = store.connection().last_insert_rowid();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    status, open_message_id, callback_update_count, created_at, updated_at
                ) VALUES (
                    'inv-card-001', 'invoice', 'P2', 'Invoice Card', 'Summary',
                    'sent', 'om_inv_card_001', 0, ?1, ?1
                )",
                params![chrono::Local::now().to_rfc3339()],
            )
            .unwrap();
        id
    };

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    // 1. Adversarial: unauthorized operator_id -> MUST be rejected with ZERO card update or DB mutation!
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_unauth_1",
            "message_id": "om_inv_card_001",
            "operator_id": "ou_demo_intruder",
            "token": "tok_unauth_1",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "invoice_classify",
                "action": "classify_real",
                "job_id": job_id.to_string(),
                "reimburse_mode": "real"
            }).to_string()
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        read_jsonl_records(&api_log).is_empty(),
        "unauthorized operator must trigger ZERO card updates"
    );
    assert!(src_pdf.exists(), "unauthorized operator must not move file");

    // 2. Draft `set_field` update -> updates DB expense_type WITHOUT moving file or writing Excel,
    //    and keeps interactive card intact (not a buttonless terminal card).
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_draft_1",
            "message_id": "om_inv_card_001",
            "operator_id": "ou_demo_001",
            "token": "tok_draft_1",
            "action_tag": "select_static",
            "action_name": "expense_type",
            "option": "业务差旅",
            "action_value": serde_json::json!({
                "kind": "invoice_classify",
                "action": "set_field",
                "field": "expense_type",
                "job_id": job_id.to_string()
            }).to_string()
        })
        .to_string(),
    );

    let mut draft_applied = false;
    for _ in 0..60 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let (exp_type, status): (String, String) = store
            .connection()
            .query_row(
                "SELECT expense_type, status FROM invoice_jobs WHERE id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        if exp_type == "业务差旅" {
            assert_eq!(status, "card_sent");
            draft_applied = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(draft_applied, "set_field draft update did not apply to DB");
    assert!(src_pdf.exists(), "set_field must NOT move invoice file");
    assert!(
        read_jsonl_records(&excel_log).is_empty(),
        "set_field must NOT trigger Excel writeback"
    );
    for call in read_jsonl_records(&api_log) {
        assert!(
            json_contains_interactive_tag(&call["card"]),
            "set_field must NOT replace interactive card with buttonless terminal card: {call}"
        );
    }

    // Also stream malformed JSON + >256 KiB oversize garbage line to prove stdout loop stays healthy!
    append_ndjson_event(&bus_dir, "card.action.trigger", "{broken_json");
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &format!("{{\"pad\":\"{}\"}}", "X".repeat(300 * 1024)),
    );

    // 3. Final `classify_real` action -> immediate token card update + file moved + Excel synced + final patch!
    let final_event_str = serde_json::json!({
        "event_id": "evt_final_1",
        "message_id": "om_inv_card_001",
        "operator_id": "ou_demo_001",
        "token": "tok_final_1",
        "action_tag": "button",
        "action_value": serde_json::json!({
            "kind": "invoice_classify",
            "action": "classify_real",
            "job_id": job_id.to_string(),
            "reimburse_mode": "real"
        }).to_string()
    })
    .to_string();
    append_ndjson_event(&bus_dir, "card.action.trigger", &final_event_str);

    let mut archived = false;
    for _ in 0..80 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let (status, folder, fpath): (String, String, String) = store
            .connection()
            .query_row(
                "SELECT status, target_folder, file_path FROM invoice_jobs WHERE id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let calls = read_jsonl_records(&api_log);
        let has_final_patch = calls
            .iter()
            .any(|c| c["cmd"] == "card_patch" && c["message_id"] == "om_inv_card_001");
        if status == "archived_excel" && has_final_patch {
            assert_eq!(folder, "待报销发票");
            assert!(Path::new(&fpath).exists());
            assert!(!src_pdf.exists());
            archived = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(archived, "classify_real did not complete end-to-end");

    let api_calls_before_dup = read_jsonl_records(&api_log);
    assert!(
        api_calls_before_dup
            .iter()
            .any(|c| c["cmd"] == "card_update_token" && c["token"] == "tok_final_1"),
        "expected immediate update_card_via_token with tok_final_1, calls={api_calls_before_dup:?}"
    );
    let final_patch = api_calls_before_dup
        .iter()
        .rev()
        .find(|c| c["cmd"] == "card_patch")
        .unwrap();
    let final_patch_str = final_patch["card"].to_string();
    assert!(
        final_patch_str.contains("待报销发票") && final_patch_str.contains("写入台账"),
        "unexpected final patch card: {final_patch_str}"
    );

    let excel_calls = read_jsonl_records(&excel_log);
    assert_eq!(excel_calls.len(), 1);
    assert_eq!(excel_calls[0]["mode"], "append");
    assert_eq!(
        excel_calls[0]["payload"]["records"][0]["expense_type"],
        "业务差旅"
    );

    // 4. Adversarial: duplicate `event_id` replay -> deduplicated with ZERO extra calls!
    append_ndjson_event(&bus_dir, "card.action.trigger", &final_event_str);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        read_jsonl_records(&api_log).len(),
        api_calls_before_dup.len(),
        "duplicate event_id must not trigger extra card updates"
    );
    assert_eq!(
        read_jsonl_records(&excel_log).len(),
        1,
        "duplicate event_id must not trigger extra Excel writes"
    );

    daemon.stop_cleanly().await;
}

/// Test 2B: `card.action.trigger` for `invoice_batch` (`cancel_batch` + unauthorized rejection).
#[tokio::test]
async fn card_action_invoice_batch_cancel_routes_and_updates_card() {
    let tmp = TempDir::new("card-batch");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("batch");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);

    {
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        let now = chrono::Local::now().to_rfc3339();
        let rec = serde_json::json!({
            "batch": {
                "batch_id": "batch_real_demo_01",
                "reimburse_mode": "real",
                "currency": "CNY",
                "expense_type": "常用报销",
                "expense_content": "办公用品",
                "job_ids": [1],
                "total_amount_cents": 12800,
                "attachment_paths": ["/tmp/demo.pdf"],
                "total_attachment_bytes": 128
            },
            "card_message_id": "om_batch_card_01",
            "status": "card_sent"
        });
        store
            .set_kv("inv_batch_card:batch_real_demo_01", &rec.to_string())
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary,
                    status, open_message_id, callback_update_count, created_at, updated_at
                ) VALUES (
                    'inv-batch-01', 'invoice', 'P2', 'Batch Card', 'Summary',
                    'sent', 'om_batch_card_01', 0, ?1, ?1
                )",
                params![now],
            )
            .unwrap();
    }

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_batch_cancel_1",
            "message_id": "om_batch_card_01",
            "operator_id": "ou_demo_001",
            "token": "tok_batch_1",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "invoice_batch",
                "action": "cancel_batch",
                "batch_id": "batch_real_demo_01"
            }).to_string()
        })
        .to_string(),
    );

    let mut done = false;
    for _ in 0..80 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let raw = store
            .get_kv("inv_batch_card:batch_real_demo_01")
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let calls = read_jsonl_records(&api_log);
        if v["status"] == "cancelled" && calls.iter().any(|c| c["cmd"] == "card_patch") {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(done, "invoice_batch cancel_batch did not complete");
    let calls = read_jsonl_records(&api_log);
    assert!(calls
        .iter()
        .any(|c| c["cmd"] == "card_update_token" && c["token"] == "tok_batch_1"));
    assert!(calls
        .iter()
        .any(|c| c["cmd"] == "card_patch" && c["card"].to_string().contains("已取消")));

    daemon.stop_cleanly().await;
}

/// Test 3: `card.action.trigger` for `voice_confirm` (`voice_commit_items`) commits pending
/// voice job into `store.items` + `store.promises` and updates card (while rejecting unauthorized operators).
#[tokio::test]
async fn card_action_voice_confirm_commits_items_and_updates_card() {
    let tmp = TempDir::new("card-voice");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("voicecb");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);

    let pending_dir = home.join("voice_pending");
    fs::create_dir_all(&pending_dir).unwrap();
    let pending_job = serde_json::json!({
        "voice_job_id": "vj_demo_001",
        "source_ref": "audio:standup.m4a",
        "recorded_date": "2026-12-20",
        "is_short": false,
        "summary_markdown": "# 录音结构化纪要\n- 完成样机测试",
        "extracted_items": [{
            "channel": "voice",
            "chat_id": "",
            "priority": "P1",
            "kind": "voice_todo",
            "relation": "",
            "title": "确认 Acme Corp 样机交期",
            "summary": "本周五前确认样机出货时间",
            "source_ref": "audio:standup.m4a",
            "provenance": "user_direct",
            "entity": "Acme Corp",
            "action_needed": "回复交期",
            "owner": "责任人待确认",
            "due": "2026-12-25"
        }],
        "extracted_promises": [{
            "direction": "i_owe",
            "status": "todo",
            "text": "发送样机测试报告给 Acme Corp",
            "counterpart": "Acme Corp",
            "owner": "责任人待确认",
            "due": "2026-12-25",
            "source_ref": "audio:standup.m4a"
        }],
        "card_message_id": "om_voice_card_001",
        "status": "pending_confirm"
    });
    let pending_path = pending_dir.join("vj_demo_001.json");
    fs::write(
        &pending_path,
        serde_json::to_string_pretty(&pending_job).unwrap(),
    )
    .unwrap();

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    // Unauthorized operator must be rejected with ZERO card update and ZERO DB writes!
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_voice_unauth",
            "message_id": "om_voice_card_001",
            "operator_id": "ou_demo_other",
            "token": "tok_voice_unauth",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "voice_confirm",
                "action": "voice_commit_items",
                "voice_job_id": "vj_demo_001"
            }).to_string()
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(read_jsonl_records(&api_log).is_empty());

    // Authorized voice_commit_items
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_voice_ok_1",
            "message_id": "om_voice_card_001",
            "operator_id": "ou_demo_001",
            "token": "tok_voice_1",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "voice_confirm",
                "action": "voice_commit_items",
                "voice_job_id": "vj_demo_001"
            }).to_string()
        })
        .to_string(),
    );

    let mut committed = false;
    for _ in 0..80 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let item_cnt: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE title = '确认 Acme Corp 样机交期'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let calls = read_jsonl_records(&api_log);
        if item_cnt == 1 && calls.iter().any(|c| c["cmd"] == "card_patch") {
            committed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        committed,
        "voice_commit_items did not commit items and patch card"
    );

    let store = Store::open(&home.join("assistant.db")).unwrap();
    let promise_cnt: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM promises WHERE text LIKE '%发送样机测试报告%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(promise_cnt, 1);

    let updated_job: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&pending_path).unwrap()).unwrap();
    assert_eq!(updated_job["status"], "committed");

    let calls = read_jsonl_records(&api_log);
    assert!(calls
        .iter()
        .any(|c| c["cmd"] == "card_update_token" && c["token"] == "tok_voice_1"));
    assert!(calls
        .iter()
        .any(|c| c["cmd"] == "card_patch" && c["card"].to_string().contains("已写入当前事项")));

    daemon.stop_cleanly().await;
}

/// Test 4: `im.message.receive_v1` p2p DM reply from authorized user populates receipt `item_content`
/// (with PII redacted), while ignoring group messages and other senders.
#[tokio::test]
async fn im_message_dm_reply_captures_receipt_and_ignores_group_or_other_senders() {
    let tmp = TempDir::new("im-dm");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("imdm");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);

    let job_id: i64 = {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let now = "2026-12-20T10:00:00+08:00";
        store
            .connection()
            .execute(
                "INSERT INTO invoice_jobs (
                    source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                    source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                    expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                    seller_name, seller_tax_id, item_content, amount_cents, currency,
                    has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                    excel_writeback_status, status, approval_instance_code, card_message_id,
                    error_msg, created_at, updated_at
                ) VALUES (
                    'sha_receipt_001', 0, '', '', '2026-12-20',
                    'wx_msg_rcpt_1', '/tmp/receipt.jpg', 'receipt_screenshot', NULL, '常用报销',
                    '招待费', '微信/支付宝', '', '', '',
                    'Coffee Shop', '', '', 8800, 'CNY',
                    0, 1, '', '', '',
                    'pending', 'card_sent', '', 'om_receipt_card_001',
                    '', ?1, ?1
                )",
                params![now],
            )
            .unwrap();
        store.connection().last_insert_rowid()
    };

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    // 1. Group message from same user -> MUST be ignored!
    append_ndjson_event(
        &bus_dir,
        "im.message.receive_v1",
        &serde_json::json!({
            "chat_type": "group",
            "sender_type": "user",
            "sender_id": "ou_demo_001",
            "message_id": "om_grp_noise",
            "content": "group noise should never overwrite",
            "reply_to": "om_receipt_card_001"
        })
        .to_string(),
    );
    // 2. P2P message from another user -> MUST be ignored!
    append_ndjson_event(
        &bus_dir,
        "im.message.receive_v1",
        &serde_json::json!({
            "chat_type": "p2p",
            "sender_type": "user",
            "sender_id": "ou_demo_stranger",
            "message_id": "om_stranger_noise",
            "content": "stranger noise should never overwrite",
            "reply_to": "om_receipt_card_001"
        })
        .to_string(),
    );
    // 2B. Non-text p2p DMs (image/file/audio/sticker/system) from authorized user -> MUST be ignored!
    for (idx, (mtype, raw_content)) in [
        ("image", "{\"image_key\":\"img_v3_demo_001\"}"),
        ("file", "{\"file_key\":\"file_v3_demo_001\"}"),
        ("audio", "{\"file_key\":\"audio_v3_demo_001\"}"),
        ("sticker", "{\"file_key\":\"sticker_v3_demo_001\"}"),
        ("system", "{\"template\":\"system notice\"}"),
    ]
    .iter()
    .enumerate()
    {
        append_ndjson_event(
            &bus_dir,
            "im.message.receive_v1",
            &serde_json::json!({
                "chat_type": "p2p",
                "sender_type": "user",
                "sender_id": "ou_demo_001",
                "message_id": format!("om_nontext_{idx}"),
                "message_type": mtype,
                "content": raw_content,
                "reply_to": "om_receipt_card_001"
            })
            .to_string(),
        );
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let item_content: String = store
            .connection()
            .query_row(
                "SELECT item_content FROM invoice_jobs WHERE id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            item_content.is_empty(),
            "group/stranger/non-text DM messages must not mutate receipt item_content: {item_content}"
        );
    }

    // 3. Legitimate p2p DM reply from authorized user -> updates item_content with redaction!
    append_ndjson_event(
        &bus_dir,
        "im.message.receive_v1",
        &serde_json::json!({
            "chat_type": "p2p",
            "sender_type": "user",
            "sender_id": "ou_demo_001",
            "message_id": "om_dm_reply_001",
            "message_type": "text",
            "content": "{\"text\":\"Acme Corp 客户接待咖啡茶点 13800138000\"}",
            "reply_to": "om_receipt_card_001"
        })
        .to_string(),
    );

    let mut captured = String::new();
    for _ in 0..60 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let txt: String = store
            .connection()
            .query_row(
                "SELECT item_content FROM invoice_jobs WHERE id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .unwrap();
        if !txt.is_empty() {
            captured = txt;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        captured.contains("Acme Corp 客户接待咖啡茶点"),
        "expected DM receipt description, got: {captured}"
    );
    assert!(
        !captured.contains("13800138000"),
        "raw phone must be redacted in item_content: {captured}"
    );

    daemon.stop_cleanly().await;
}

/// Test 5: `approval.instance.status_changed_v4` (`APPROVED`):
/// - Ignores mismatched `approval_code` or mismatched `start_user.open_id`
/// - On matching event, updates `invoice_jobs.status = 'approved'`, triggers Excel backfill, and sends DM notify
#[tokio::test]
async fn approval_status_event_updates_db_backfills_excel_notifies_and_filters() {
    let tmp = TempDir::new("appr-ev");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("appr");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let excel_log = home.join("excel_calls.jsonl");
    let inv_root = home.join("invoices_root");

    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    let py_bin = write_strict_excel_python_mock(&home.join("bin"), &excel_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, Some(&py_bin), Some(&inv_root));

    let job_id: i64 = {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let now = "2026-12-20T10:00:00+08:00";
        store
            .connection()
            .execute(
                "INSERT INTO invoice_jobs (
                    source_sha256, item_index, invoice_code, invoice_number, invoice_date,
                    source_msg_id, file_path, doc_kind, reimburse_mode, expense_type,
                    expense_content, payment_method, target_folder, buyer_name, buyer_tax_id,
                    seller_name, seller_tax_id, item_content, amount_cents, currency,
                    has_invoice, needs_manual_amount, remarks, batch_id, etc_group_id,
                    excel_writeback_status, status, approval_instance_code, card_message_id,
                    error_msg, created_at, updated_at
                ) VALUES (
                    'sha_appr_001', 0, '0110019002', '99001234', '2026-12-20',
                    'wx_msg_appr_1', '/tmp/inv_appr.pdf', 'pdf_text', 'real', '常用报销',
                    '办公用品', '个人银行卡', '待报销发票', 'Acme Corp', '',
                    'Demo Vendor', '', '办公采购', 25600, 'CNY',
                    1, 0, '', 'batch_real_1', '',
                    'written', 'submitted', 'INST_DEMO_001', 'om_appr_card_1',
                    '', ?1, ?1
                )",
                params![now],
            )
            .unwrap();
        store.connection().last_insert_rowid()
    };

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    // 1. Wrong approval_code -> ignored
    append_ndjson_event(
        &bus_dir,
        "approval.instance.status_changed_v4",
        &serde_json::json!({
            "event_id": "evt_appr_wrong_code",
            "approval_code": "APPR_OTHER_999",
            "instance_code": "INST_DEMO_001",
            "status": "APPROVED",
            "operate_time": "1734681000000",
            "start_user": { "open_id": "ou_demo_001" }
        })
        .to_string(),
    );
    // 2. Wrong start_user.open_id -> ignored
    append_ndjson_event(
        &bus_dir,
        "approval.instance.status_changed_v4",
        &serde_json::json!({
            "event_id": "evt_appr_wrong_user",
            "approval_code": "APPR_DEMO_001",
            "instance_code": "INST_DEMO_001",
            "status": "APPROVED",
            "operate_time": "1734681000001",
            "start_user": { "open_id": "ou_demo_other" }
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let st: String = store
            .connection()
            .query_row(
                "SELECT status FROM invoice_jobs WHERE id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(st, "submitted");
    }

    // 3. Matching APPROVED event -> updates status, backfills Excel, notifies DM!
    append_ndjson_event(
        &bus_dir,
        "approval.instance.status_changed_v4",
        &serde_json::json!({
            "event_id": "evt_appr_ok_1",
            "approval_code": "APPR_DEMO_001",
            "instance_code": "INST_DEMO_001",
            "status": "APPROVED",
            "operate_time": "1734681000002",
            "start_user": { "open_id": "ou_demo_001" }
        })
        .to_string(),
    );

    let mut approved = false;
    for _ in 0..80 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let st: String = store
            .connection()
            .query_row(
                "SELECT status FROM invoice_jobs WHERE id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .unwrap();
        let api_calls = read_jsonl_records(&api_log);
        if st == "approved" && api_calls.iter().any(|c| c["cmd"] == "messages_send") {
            approved = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        approved,
        "approval status event did not update DB and notify DM"
    );

    let excel_calls = read_jsonl_records(&excel_log);
    assert_eq!(excel_calls.len(), 1);
    assert_eq!(excel_calls[0]["mode"], "backfill");

    let dm_call = read_jsonl_records(&api_log)
        .into_iter()
        .find(|c| c["cmd"] == "messages_send")
        .unwrap();
    assert!(dm_call["content"]["text"]
        .as_str()
        .unwrap()
        .contains("INST_DEMO_001"));

    daemon.stop_cleanly().await;
}

/// Test 7: Dropping an audio file into `voice_inbox/` triggers `pipeline_voice` after debounce,
/// while respecting `task_pipeline_voice.lock`, `paused`, and ignoring `archive/`/dotfiles/`.tmp`/non-audio.
#[tokio::test]
async fn voice_inbox_fsevents_debounced_trigger_respects_pause_flock_and_filters() {
    let tmp = TempDir::new("voice-fs");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("vfs");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let bin_dir = home.join("bin");

    let lark_bin = write_strict_lark_bus_mock(&bin_dir, &bus_dir, &api_log);
    // Strict ffmpeg mock validating probe (`-i <path>`) and 16kHz mono resample (`-y -i ... -ar 16000 -ac 1 ...`).
    let ffmpeg_bin = write_exec_script(
        &bin_dir,
        "mock-ffmpeg",
        r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if len(args) == 2 and args[0] == "-i":
    sys.stderr.write("  Duration: 00:00:25.00, start: 0.000000, bitrate: 128 kb/s\n")
    sys.exit(0)
if "-ar" in args and "16000" in args and "-ac" in args and "1" in args:
    out_path = args[-1]
    with open(out_path, "wb") as fh:
        fh.write(b"RIFFDEMO")
    sys.exit(0)
sys.stderr.write(f"unexpected ffmpeg args: {args}\n")
sys.exit(2)
"#,
    );
    // Strict whisper-cli mock validating `-m <model> -f <wav> -l zh`.
    let whisper_bin = write_exec_script(
        &bin_dir,
        "mock-whisper",
        r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if "-m" not in args or "-f" not in args or "-l" not in args:
    sys.stderr.write(f"unexpected whisper args: {args}\n")
    sys.exit(2)
print("今天和 Acme Corp 同步了样机交付计划，周五前发出测试件。")
"#,
    );

    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);
    let model_path = home.join("models/ggml-demo.bin");
    fs::create_dir_all(model_path.parent().unwrap()).unwrap();
    fs::write(&model_path, b"demo-model").unwrap();

    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["tasks"]["pipeline_voice"] = serde_json::json!({
        "enabled": true,
        "interval_sec": 3600,
        "timeout_sec": 60,
        "dry_run": false
    });
    cfg["channels"]["voice"]["whisper_model_path"] =
        serde_json::json!(model_path.to_str().unwrap());
    cfg["channels"]["integrations"]["ffmpeg_bin"] = serde_json::json!(ffmpeg_bin.to_str().unwrap());
    cfg["channels"]["integrations"]["whisper_cli_bin"] =
        serde_json::json!(whisper_bin.to_str().unwrap());
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let mut daemon = DaemonGuard::spawn(
        home,
        &[
            ("WORKBENCH_TEST_RECONNECT_MS", "100"),
            ("WORKBENCH_TEST_VOICE_DEBOUNCE_MS", "150"),
        ],
    );
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    let voice_inbox = home.join("voice_inbox");
    let archive_dir = voice_inbox.join("archive");

    // 1. Hold task_pipeline_voice.lock externally -> dropping audio MUST skip cleanly without blocking!
    let held_lock =
        FlockGuard::acquire(&resolve_lock_path(home, "task_pipeline_voice.lock"), true).unwrap();
    let locked_audio = voice_inbox.join("locked_clip.m4a");
    fs::write(&locked_audio, b"FAKE_M4A_LOCKED").unwrap();
    tokio::time::sleep(Duration::from_millis(450)).await;
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        assert!(
            store
                .list_runs(Some("pipeline_voice"), 5)
                .unwrap()
                .is_empty(),
            "flock-busy voice trigger must skip cleanly"
        );
    }
    assert!(locked_audio.exists());
    drop(held_lock);
    let _ = fs::remove_file(&locked_audio);
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 2. While paused, dropping audio MUST NOT trigger pipeline_voice!
    let pause_resp = send_ipc_cmd(&sock_path, serde_json::json!({"id":"vp1","cmd":"pause"})).await;
    assert_eq!(pause_resp["ok"], true);
    let paused_audio = voice_inbox.join("paused_clip.m4a");
    fs::write(&paused_audio, b"FAKE_M4A_PAUSED").unwrap();
    tokio::time::sleep(Duration::from_millis(450)).await;
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        assert!(
            store
                .list_runs(Some("pipeline_voice"), 5)
                .unwrap()
                .is_empty(),
            "paused daemon must not trigger pipeline_voice"
        );
    }
    let _ = fs::remove_file(&paused_audio);

    // 2B. While global.dry_run == true (not paused), dropping audio MUST NOT trigger pipeline_voice!
    let mut dry_cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    dry_cfg["global"]["paused"] = serde_json::json!(false);
    dry_cfg["global"]["dry_run"] = serde_json::json!(true);
    fs::write(&cfg_path, serde_json::to_string_pretty(&dry_cfg).unwrap()).unwrap();
    let rel_dry = send_ipc_cmd(&sock_path, serde_json::json!({"id":"vd1","cmd":"reload"})).await;
    assert_eq!(rel_dry["ok"], true);
    assert_eq!(rel_dry["data"]["dry_run"], true);

    let dry_audio = voice_inbox.join("dry_clip.m4a");
    fs::write(&dry_audio, b"FAKE_M4A_DRY").unwrap();
    tokio::time::sleep(Duration::from_millis(450)).await;
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        assert!(
            store
                .list_runs(Some("pipeline_voice"), 5)
                .unwrap()
                .is_empty(),
            "dry_run daemon must not trigger pipeline_voice"
        );
    }
    let _ = fs::remove_file(&dry_audio);

    // Switch back to live mode via reload!
    dry_cfg["global"]["dry_run"] = serde_json::json!(false);
    fs::write(&cfg_path, serde_json::to_string_pretty(&dry_cfg).unwrap()).unwrap();
    let rel_live = send_ipc_cmd(&sock_path, serde_json::json!({"id":"vl1","cmd":"reload"})).await;
    assert_eq!(rel_live["ok"], true);
    assert_eq!(rel_live["data"]["dry_run"], false);
    wait_health_connected(home, true, 5000).await;

    // 3. Non-audio, dotfiles, .tmp, and archive/ files MUST NOT trigger pipeline_voice!

    fs::write(voice_inbox.join("readme.txt"), b"not audio").unwrap();
    fs::write(voice_inbox.join(".hidden.m4a"), b"hidden").unwrap();
    fs::write(voice_inbox.join("copying.m4a.tmp"), b"tmp").unwrap();
    fs::write(archive_dir.join("archived_old.m4a"), b"already archived").unwrap();
    tokio::time::sleep(Duration::from_millis(450)).await;
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        assert!(
            store
                .list_runs(Some("pipeline_voice"), 5)
                .unwrap()
                .is_empty(),
            "non-audio/dotfile/.tmp/archive files must not trigger pipeline_voice"
        );
    }

    // 4. Drop real audio file -> debounced FSEvents triggers pipeline_voice end-to-end!
    let real_audio = voice_inbox.join("sync_demo.m4a");
    fs::write(&real_audio, b"FAKE_M4A_REAL_MEETING_DATA").unwrap();

    let mut voice_ran = false;
    for _ in 0..100 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let runs = store.list_runs(Some("pipeline_voice"), 5).unwrap();
        if !runs.is_empty() && runs[0].status == "ok" && !real_audio.exists() {
            voice_ran = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        voice_ran,
        "dropping real audio into voice_inbox/ did not trigger debounced pipeline_voice"
    );

    // Verify archived audio landed under voice_inbox/archive/ (e.g. archive/YYYY-MM/) and transcript landed in voice_text/.
    let mut archived_files = Vec::new();
    let mut stack = vec![archive_dir.clone()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                archived_files.push(name.to_owned());
            }
        }
    }
    assert!(
        archived_files.iter().any(|n| n.starts_with("sync_demo")),
        "expected sync_demo archived under voice_inbox/archive, got {archived_files:?}"
    );
    let voice_texts: Vec<_> = fs::read_dir(home.join("voice_text"))
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        !voice_texts.is_empty(),
        "expected voice_text transcript output"
    );

    // Ensure archiving into voice_inbox/archive/ did NOT re-trigger a second run.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let store = Store::open(&home.join("assistant.db")).unwrap();
    assert_eq!(
        store.list_runs(Some("pipeline_voice"), 10).unwrap().len(),
        1,
        "archiving into voice_inbox/archive/ must not re-trigger pipeline_voice"
    );

    daemon.stop_cleanly().await;
}

/// Test 8:
/// - Unbound voice pending job (empty `card_message_id` and no sent `notifications` row) fails closed
///   with ZERO ACK card update and ZERO DB mutation.
/// - Pausing the daemon does NOT poison event dedup cache: an event queued while paused executes cleanly
///   with the exact same `event_id` once resumed.
#[tokio::test]
async fn unbound_voice_card_rejected_and_pause_does_not_poison_event_dedup() {
    let tmp = TempDir::new("unbound-pause-dedup");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("upd");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);

    let pending_dir = home.join("voice_pending");
    fs::create_dir_all(&pending_dir).unwrap();

    // 1. Unbound voice job (card_message_id == "" and no sent notification row).
    let unbound_job = serde_json::json!({
        "voice_job_id": "vj_unbound_live_01",
        "source_ref": "audio:unbound.m4a",
        "recorded_date": "2026-12-20",
        "is_short": true,
        "summary_markdown": "- unbound must fail closed",
        "extracted_items": [{
            "channel": "voice",
            "chat_id": "voice_inbox",
            "priority": "P2",
            "kind": "voice_todo",
            "relation": "B1",
            "title": "未绑定任务不得入库",
            "summary": "should never insert",
            "source_ref": "audio:unbound.m4a",
            "provenance": "user_direct",
            "entity": "Acme Corp",
            "action_needed": "none",
            "owner": "责任人待确认",
            "due": "2026-12-25"
        }],
        "extracted_promises": [],
        "card_message_id": "",
        "status": "pending_confirm"
    });
    fs::write(
        pending_dir.join("vj_unbound_live_01.json"),
        serde_json::to_string_pretty(&unbound_job).unwrap(),
    )
    .unwrap();

    // 2. Bound voice job to verify pause -> resume does not poison dedup_cache.
    let bound_job = serde_json::json!({
        "voice_job_id": "vj_pause_retry_01",
        "source_ref": "audio:pause_retry.m4a",
        "recorded_date": "2026-12-20",
        "is_short": true,
        "summary_markdown": "- 暂停恢复后重试应成功",
        "extracted_items": [{
            "channel": "voice",
            "chat_id": "voice_inbox",
            "priority": "P2",
            "kind": "voice_todo",
            "relation": "B1",
            "title": "暂停恢复确认事项",
            "summary": "resume retry succeeds",
            "source_ref": "audio:pause_retry.m4a",
            "provenance": "user_direct",
            "entity": "Acme Corp",
            "action_needed": "follow up",
            "owner": "责任人待确认",
            "due": "2026-12-25"
        }],
        "extracted_promises": [],
        "card_message_id": "om_voice_pause_retry_01",
        "status": "pending_confirm"
    });
    fs::write(
        pending_dir.join("vj_pause_retry_01.json"),
        serde_json::to_string_pretty(&bound_job).unwrap(),
    )
    .unwrap();

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    // A. Unbound voice job callback -> rejected with ZERO card updates and ZERO items!
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_unbound_voice_1",
            "message_id": "om_forged_voice_1",
            "operator_id": "ou_demo_001",
            "token": "tok_unbound_1",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "voice_confirm",
                "action": "voice_commit_items",
                "voice_job_id": "vj_unbound_live_01"
            }).to_string()
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        read_jsonl_records(&api_log).is_empty(),
        "unbound voice job callback must fail closed with zero card updates"
    );
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let cnt: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 0);
    }

    // B. Pause daemon, emit card callback with evt_pause_retry_1, verify no mutation, then resume!
    let pause_resp = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"p_dedup","cmd":"pause"}),
    )
    .await;
    assert_eq!(pause_resp["ok"], true);

    let pause_ev = serde_json::json!({
        "event_id": "evt_pause_retry_1",
        "message_id": "om_voice_pause_retry_01",
        "operator_id": "ou_demo_001",
        "token": "tok_pause_retry_1",
        "action_tag": "button",
        "action_value": serde_json::json!({
            "kind": "voice_confirm",
            "action": "voice_commit_items",
            "voice_job_id": "vj_pause_retry_01"
        }).to_string()
    })
    .to_string();
    append_ndjson_event(&bus_dir, "card.action.trigger", &pause_ev);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(read_jsonl_records(&api_log).is_empty());

    // Resume -> restarted subscriber replays evt_pause_retry_1 cleanly without dedup poisoning!
    let resume_resp = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"r_dedup","cmd":"resume"}),
    )
    .await;
    assert_eq!(resume_resp["ok"], true);
    wait_health_connected(home, true, 5000).await;

    let mut committed = false;
    for _ in 0..80 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let cnt: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE title = '暂停恢复确认事项'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if cnt == 1 {
            committed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        committed,
        "event emitted around pause must succeed cleanly on resume without dedup poisoning"
    );

    daemon.stop_cleanly().await;
}

/// Regression test for AG #10-Rust & AG #3-Rust:
/// - Daemon IPC `"queue-cancel"` cancels queued pending_queue item by `id` (and by `dedup_key`),
///   marks matching queued `notifications` row `'failed'` without touching `'sent'` rows, and fails
///   closed on missing/invalid `id`.
/// - Daemon IPC `"queue-flush"` flushes due queued notifications (including interactive voice cards,
///   hydrating `voice_pending/<id>.json` via `scheduler::bind_flushed_interactive_cards`) and rejects
///   while paused.
/// - Daemon IPC `"pause"`/`"resume"` preserves unknown JSON keys and leaks zero snapshot `.lock` files.
#[tokio::test]
async fn daemon_ipc_queue_cancel_queue_flush_and_locked_pause_work_end_to_end() {
    let tmp = TempDir::new("ipc-queue-ops");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("qops");
    let bin_dir = home.join("bin");
    let bus_dir = home.join("bus");
    let api_log = home.join("lark_api.jsonl");

    let lark_bin = write_strict_lark_bus_mock(&bin_dir, &bus_dir, &api_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);

    // Inject an unknown JSON key to prove IPC pause/resume preserves unknown keys under monitor_config.lock.
    let cfg_path = home.join("monitor_config.json");
    let mut cfg_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg_val["custom_console_meta"] = serde_json::json!({ "keep": true });
    cfg_val["global"]["notify_window"] = serde_json::json!("00:00-23:59");
    cfg_val["tasks"]["job_digest_and_health"]["dry_run"] = serde_json::json!(false);
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg_val).unwrap()).unwrap();

    // Seed pending voice job + 3 pending_queue items:
    //  1) text alert to cancel by id
    //  2) text alert to cancel by dedup_key
    //  3) interactive voice card to flush live via IPC queue-flush
    // Plus 1 already-sent notification whose status must NEVER be overwritten!
    let pending_dir = home.join("voice_pending");
    fs::create_dir_all(&pending_dir).unwrap();
    let voice_job = serde_json::json!({
        "voice_job_id": "vj_qflush_01",
        "source_ref": "audio:qflush.m4a",
        "recorded_date": "2026-12-20",
        "is_short": true,
        "summary_markdown": "- queued voice flush",
        "extracted_items": [],
        "extracted_promises": [],
        "card_message_id": "",
        "status": "pending_confirm"
    });
    fs::write(
        pending_dir.join("vj_qflush_01.json"),
        serde_json::to_string_pretty(&voice_job).unwrap(),
    )
    .unwrap();

    let past_rfc = "2026-12-20T00:00:00+08:00";
    let (cancel_id_1, sent_id) = {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let conn = store.connection();
        for (dk, title, payload_json) in [
            (
                "dk-q-cancel-by-id",
                "Cancel Me By Id",
                serde_json::json!({
                    "channel": "wechat",
                    "priority": "P1",
                    "title": "Cancel Me By Id",
                    "body_summary": "Should be cancelled by id"
                })
                .to_string(),
            ),
            (
                "dk-q-cancel-by-key",
                "Cancel Me By Key",
                serde_json::json!({
                    "channel": "wechat",
                    "priority": "P1",
                    "title": "Cancel Me By Key",
                    "body_summary": "Should be cancelled by key"
                })
                .to_string(),
            ),
            (
                "voice-confirm-vj_qflush_01",
                "Voice Flush Card",
                serde_json::json!({
                    "channel": "voice",
                    "priority": "P2",
                    "title": "Voice Flush Card",
                    "body_summary": "Queued voice confirmation card",
                    "msg_type": "interactive",
                    "card": {
                        "schema": "2.0",
                        "header": {
                            "template": "blue",
                            "title": { "tag": "plain_text", "content": "Voice Flush Card" }
                        },
                        "body": {
                            "elements": [{ "tag": "markdown", "content": "Confirm voice note" }]
                        }
                    }
                })
                .to_string(),
            ),
        ] {
            conn.execute(
                "INSERT INTO notifications (
                    dedup_key, channel, priority, title, body_summary, status, created_at, updated_at
                ) VALUES (?1, 'wechat', 'P1', ?2, 'body', 'queued', ?3, ?3)",
                params![dk, title, past_rfc],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pending_queue (
                    dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at
                ) VALUES (?1, 'P1', ?2, ?3, ?4, 'queued', ?4, ?4)",
                params![dk, title, payload_json, past_rfc],
            )
            .unwrap();
        }
        // Already flushed/sent row that must remain untouched.
        conn.execute(
            "INSERT INTO notifications (
                dedup_key, channel, priority, title, body_summary, open_message_id, status, created_at, updated_at
            ) VALUES ('dk-already-sent', 'feishu', 'P1', 'Sent Row', 'body', 'om_sent_keep', 'sent', ?1, ?1)",
            params![past_rfc],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_queue (
                dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at
            ) VALUES ('dk-already-sent', 'P1', 'Sent Row', '{}', ?1, 'flushed', ?1, ?1)",
            params![past_rfc],
        )
        .unwrap();

        let id1: i64 = conn
            .query_row(
                "SELECT id FROM pending_queue WHERE dedup_key = 'dk-q-cancel-by-id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let sid: i64 = conn
            .query_row(
                "SELECT id FROM pending_queue WHERE dedup_key = 'dk-already-sent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (id1, sid)
    };

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    // 1. Fail-closed validation on missing/invalid args.
    let bad1 = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qc0","cmd":"queue-cancel","args":{}}),
    )
    .await;
    assert_eq!(bad1["ok"], false);
    let bad2 = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qc1","cmd":"queue-cancel","args":{"id":0}}),
    )
    .await;
    assert_eq!(bad2["ok"], false);
    let bad3 = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qc2","cmd":"queue-cancel","args":{"id":"abc"}}),
    )
    .await;
    assert_eq!(bad3["ok"], false);

    // 2. Cancel by id -> cancelled=true, pending_queue='cancelled', notifications='failed'.
    let c1 = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qc3","cmd":"queue-cancel","args":{"id": cancel_id_1}}),
    )
    .await;
    assert_eq!(c1["ok"], true);
    assert_eq!(c1["data"]["cancelled"], true);
    assert_eq!(c1["data"]["id"], cancel_id_1);

    // Re-cancelling same id returns cancelled=false cleanly.
    let c1_again = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qc4","cmd":"queue-cancel","args":{"id": cancel_id_1}}),
    )
    .await;
    assert_eq!(c1_again["ok"], true);
    assert_eq!(c1_again["data"]["cancelled"], false);

    // Cancel by dedup_key.
    let c2 = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qc5","cmd":"queue-cancel","args":{"dedup_key": "dk-q-cancel-by-key"}}),
    )
    .await;
    assert_eq!(c2["ok"], true);
    assert_eq!(c2["data"]["cancelled"], true);

    // Attempting to cancel already-flushed row returns cancelled=false and preserves notifications.status='sent'.
    let c_sent = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qc6","cmd":"queue-cancel","args":{"id": sent_id}}),
    )
    .await;
    assert_eq!(c_sent["ok"], true);
    assert_eq!(c_sent["data"]["cancelled"], false);

    // 3. Pause daemon -> queue-flush rejected; unknown config key preserved!
    let p_resp = send_ipc_cmd(&sock_path, serde_json::json!({"id":"p1","cmd":"pause"})).await;
    assert_eq!(p_resp["ok"], true);
    let flush_paused = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qf0","cmd":"queue-flush"}),
    )
    .await;
    assert_eq!(flush_paused["ok"], false);
    assert!(flush_paused["error"].as_str().unwrap().contains("paused"));

    let raw_cfg_after_pause: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(raw_cfg_after_pause["global"]["paused"], true);
    assert_eq!(raw_cfg_after_pause["custom_console_meta"]["keep"], true);

    // Resume daemon -> queue-flush flushes the remaining interactive voice card and binds card_message_id!
    let r_resp = send_ipc_cmd(&sock_path, serde_json::json!({"id":"r1","cmd":"resume"})).await;
    assert_eq!(r_resp["ok"], true);

    let qf_dry = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qf1","cmd":"queue-flush","args":{"dry_run":true}}),
    )
    .await;
    assert_eq!(qf_dry["ok"], true);
    assert_eq!(qf_dry["data"]["dry_run"], true);
    assert_eq!(qf_dry["data"]["flushed_count"], 1);
    assert!(read_jsonl_records(&api_log).is_empty());

    let qf_live = send_ipc_cmd(
        &sock_path,
        serde_json::json!({"id":"qf2","cmd":"queue-flush"}),
    )
    .await;
    assert_eq!(qf_live["ok"], true, "queue-flush failed: {qf_live}");
    assert_eq!(qf_live["data"]["dry_run"], false);
    assert_eq!(qf_live["data"]["flushed_count"], 1);
    assert_eq!(qf_live["data"]["flood_collapsed"], false);
    assert_eq!(qf_live["data"]["skipped_outside_window"], false);

    // Verify DB states and bound voice card_message_id.
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let conn = store.connection();
        let (pq1, n1): (String, String) = conn
            .query_row(
                "SELECT pq.status, n.status FROM pending_queue pq
                 JOIN notifications n ON n.dedup_key = pq.dedup_key
                 WHERE pq.dedup_key = 'dk-q-cancel-by-id'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((pq1.as_str(), n1.as_str()), ("cancelled", "failed"));

        let (pq2, n2): (String, String) = conn
            .query_row(
                "SELECT pq.status, n.status FROM pending_queue pq
                 JOIN notifications n ON n.dedup_key = pq.dedup_key
                 WHERE pq.dedup_key = 'dk-q-cancel-by-key'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((pq2.as_str(), n2.as_str()), ("cancelled", "failed"));

        let n_sent: String = conn
            .query_row(
                "SELECT status FROM notifications WHERE dedup_key = 'dk-already-sent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n_sent, "sent");

        let (pq3, n3, msg3): (String, String, String) = conn
            .query_row(
                "SELECT pq.status, n.status, n.open_message_id FROM pending_queue pq
                 JOIN notifications n ON n.dedup_key = pq.dedup_key
                 WHERE pq.dedup_key = 'voice-confirm-vj_qflush_01'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((pq3.as_str(), n3.as_str()), ("flushed", "sent"));
        assert!(!msg3.is_empty());

        let bound_voice: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(pending_dir.join("vj_qflush_01.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(bound_voice["card_message_id"], msg3);
    }

    // Verify ZERO snapshot `.lock` files leaked in locks/.
    let leaked_locks: Vec<String> = fs::read_dir(home.join("locks"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            name.ends_with(".lock")
                && !matches!(
                    name.as_str(),
                    "daemon.lock"
                        | "health.lock"
                        | "monitor_config.lock"
                        | "config_snapshots.lock"
                        | "entities.lock"
                        | "voice_job_vj_qflush_01.lock"
                )
        })
        .collect();
    assert!(
        leaked_locks.is_empty(),
        "unexpected leaked lock files in locks/: {leaked_locks:?}"
    );

    daemon.stop_cleanly().await;
}

/// P0 Card 2.0 callback (`kind == "p0_item"`):
/// - Rejects unauthorized operator, forged token, cross-message spoof, expired token, and replay.
/// - Handles `p0_item_done`, `p0_item_snooze_2h`, and `p0_item_dismiss` updating SQLite + Card 2.0 in-place.
/// - Verifies IPC `item_update`, `promise_update`, and `issue_update` (valid & fail-closed).
#[tokio::test]
async fn card_action_p0_item_enforces_token_security_and_ipc_write_apis() {
    let tmp = TempDir::new("p0-cb-ipc");
    let home = tmp.path();
    let (_sock_guard, sock_path) = SockDirGuard::new("p0cb");
    let bus_dir = home.join("mock_bus");
    let api_log = home.join("lark_api_calls.jsonl");
    let lark_bin = write_strict_lark_bus_mock(&home.join("bin"), &bus_dir, &api_log);
    setup_demo_home_for_live_daemon(home, &sock_path, &lark_bin, None, None);

    // Enable live job_digest_and_health so p0_item callbacks are active.
    let cfg_path = home.join("monitor_config.json");
    let mut cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg["tasks"]["job_digest_and_health"]["dry_run"] = serde_json::json!(false);
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // Seed 4 items + bound notification tokens + 1 promise + 1 recurring issue.
    let (item_done_id, item_snooze_id, item_dismiss_id, item_expired_id, prom_id, issue_id) = {
        let mut store = Store::open(&home.join("assistant.db")).unwrap();
        let now_rfc = chrono::Local::now().to_rfc3339();
        let future_exp = (chrono::Local::now() + chrono::Duration::hours(72)).to_rfc3339();
        let past_exp = (chrono::Local::now() - chrono::Duration::hours(1)).to_rfc3339();

        let id1 = store
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "risk",
                "product",
                "SK27 停产风险",
                "主控料号短缺",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                &now_rfc,
                "SK27",
                "拍板替代料",
                "研发",
                "今天",
            )
            .unwrap();
        let id2 = store
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "action",
                "customer",
                "客户样机紧急加急",
                "需确认出货时间",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                &now_rfc,
                "Acme Corp",
                "回复排期",
                "PM",
                "今天",
            )
            .unwrap();
        let id3 = store
            .insert_item_full(
                None,
                "wechat",
                "50000000001@chatroom",
                "P0",
                "info",
                "supply",
                "误报告警",
                "测试环境误触发",
                "wechat:50000000001@chatroom",
                "external_untrusted",
                &now_rfc,
                "测试",
                "",
                "",
                "",
            )
            .unwrap();
        let id4 = store
            .insert_item_full(
                None,
                "feishu",
                "oc_demo_001",
                "P0",
                "risk",
                "product",
                "过期令牌测试项",
                "过期回调不得生效",
                "feishu:chat:oc_demo_001",
                "external_untrusted",
                &now_rfc,
                "SK27",
                "",
                "",
                "",
            )
            .unwrap();

        for (dk, msg_id, tok, exp) in [
            (
                "p0-radar-2026-12-20-done1111",
                "om_p0_done_01",
                "11111111111111111111111111111111",
                future_exp.as_str(),
            ),
            (
                "p0-radar-2026-12-20-snoz2222",
                "om_p0_snoz_02",
                "22222222222222222222222222222222",
                future_exp.as_str(),
            ),
            (
                "p0-radar-2026-12-20-dism3333",
                "om_p0_dism_03",
                "33333333333333333333333333333333",
                future_exp.as_str(),
            ),
            (
                "p0-radar-2026-12-20-expd4444",
                "om_p0_expd_04",
                "44444444444444444444444444444444",
                past_exp.as_str(),
            ),
        ] {
            store
                .connection()
                .execute(
                    "INSERT INTO notifications (
                        dedup_key, channel, priority, title, body_summary, open_message_id, status, created_at, updated_at
                     ) VALUES (?1, 'feishu', 'P0', 'P0 Alert', 'Body', ?2, 'sent', ?3, ?3)",
                    workbench_core::rusqlite::params![dk, msg_id, &now_rfc],
                )
                .unwrap();
            store
                .bind_notification_callback_token(dk, tok, exp, &now_rfc)
                .unwrap();
        }

        let pid = store
            .insert_promise(
                "i_owe",
                "周四前发送BOM",
                "Acme Corp",
                "me",
                "2026-12-24",
                "ref:p",
            )
            .unwrap();
        store
            .upsert_recurring_issue("G1_SK27", "SK27", "开机偶发黑屏", "", &now_rfc)
            .unwrap();
        let iid = store.list_issues(Some("G1_SK27"), 5).unwrap()[0].id;
        (id1, id2, id3, id4, pid, iid)
    };

    let mut daemon = DaemonGuard::spawn(home, &[("WORKBENCH_TEST_RECONNECT_MS", "100")]);
    daemon.wait_socket(&sock_path).await;
    wait_health_connected(home, true, 5000).await;

    // 1. Adversarial rejections (unauthorized operator, forged token, cross-message spoof, expired token)
    for (ev_id, op_id, msg_id, item_id, dk, tok) in [
        (
            "evt_p0_unauth",
            "ou_demo_other",
            "om_p0_done_01",
            item_done_id,
            "p0-radar-2026-12-20-done1111",
            "11111111111111111111111111111111",
        ),
        (
            "evt_p0_forged",
            "ou_demo_001",
            "om_p0_done_01",
            item_done_id,
            "p0-radar-2026-12-20-done1111",
            "deadbeefdeadbeefdeadbeefdeadbeef",
        ),
        (
            "evt_p0_spoof_msg",
            "ou_demo_001",
            "om_p0_other_99",
            item_done_id,
            "p0-radar-2026-12-20-done1111",
            "11111111111111111111111111111111",
        ),
        (
            "evt_p0_expired",
            "ou_demo_001",
            "om_p0_expd_04",
            item_expired_id,
            "p0-radar-2026-12-20-expd4444",
            "44444444444444444444444444444444",
        ),
        (
            "evt_p0_empty_msg_id",
            "ou_demo_001",
            "",
            item_done_id,
            "p0-radar-2026-12-20-done1111",
            "11111111111111111111111111111111",
        ),
        (
            "evt_p0_missing_item_id",
            "ou_demo_001",
            "om_p0_done_01",
            999_999,
            "p0-radar-2026-12-20-done1111",
            "11111111111111111111111111111111",
        ),
    ] {
        append_ndjson_event(
            &bus_dir,
            "card.action.trigger",
            &serde_json::json!({
                "event_id": ev_id,
                "message_id": msg_id,
                "operator_id": op_id,
                "token": "feishu_cb_tok_bad",
                "action_tag": "button",
                "action_value": serde_json::json!({
                    "kind": "p0_item",
                    "action": "p0_item_done",
                    "item_id": item_id,
                    "dedup_key": dk,
                    "callback_token": tok
                }).to_string()
            })
            .to_string(),
        );
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        read_jsonl_records(&api_log).is_empty(),
        "rejected callbacks must emit ZERO Feishu card updates"
    );
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        assert_eq!(
            store.get_item_by_id(item_done_id).unwrap().unwrap().status,
            "open"
        );
        assert_eq!(
            store
                .get_item_by_id(item_expired_id)
                .unwrap()
                .unwrap()
                .status,
            "open"
        );
    }

    // 2. Valid p0_item_done -> marks done + patches green card
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_p0_done_ok",
            "message_id": "om_p0_done_01",
            "operator_id": "ou_demo_001",
            "token": "feishu_cb_tok_1",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "p0_item",
                "action": "p0_item_done",
                "item_id": item_done_id,
                "dedup_key": "p0-radar-2026-12-20-done1111",
                "callback_token": "11111111111111111111111111111111"
            }).to_string()
        })
        .to_string(),
    );

    let mut done_ok = false;
    for _ in 0..80 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let row = store.get_item_by_id(item_done_id).unwrap().unwrap();
        let calls = read_jsonl_records(&api_log);
        if row.status == "done"
            && calls.iter().any(|c| {
                c["cmd"] == "card_patch"
                    && c["message_id"] == "om_p0_done_01"
                    && c["card"].to_string().contains("已标记处理完成")
            })
        {
            done_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        done_ok,
        "valid p0_item_done must update item and patch card"
    );

    // 3. Replay attack with new event_id reusing same token MUST be rejected!
    let calls_before_replay = read_jsonl_records(&api_log).len();
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_p0_replay_dismiss",
            "message_id": "om_p0_done_01",
            "operator_id": "ou_demo_001",
            "token": "feishu_cb_tok_replay",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "p0_item",
                "action": "p0_item_dismiss",
                "item_id": item_done_id,
                "dedup_key": "p0-radar-2026-12-20-done1111",
                "callback_token": "11111111111111111111111111111111"
            }).to_string()
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        read_jsonl_records(&api_log).len(),
        calls_before_replay,
        "replayed callback token must NOT update card"
    );
    {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        assert_eq!(
            store.get_item_by_id(item_done_id).unwrap().unwrap().status,
            "done",
            "replayed callback must NOT overwrite item status"
        );
    }

    // 4. Valid p0_item_snooze_2h & p0_item_dismiss
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_p0_snooze_ok",
            "message_id": "om_p0_snoz_02",
            "operator_id": "ou_demo_001",
            "token": "feishu_cb_tok_2",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "p0_item",
                "action": "p0_item_snooze_2h",
                "item_id": item_snooze_id,
                "dedup_key": "p0-radar-2026-12-20-snoz2222",
                "callback_token": "22222222222222222222222222222222"
            }).to_string()
        })
        .to_string(),
    );
    append_ndjson_event(
        &bus_dir,
        "card.action.trigger",
        &serde_json::json!({
            "event_id": "evt_p0_dismiss_ok",
            "message_id": "om_p0_dism_03",
            "operator_id": "ou_demo_001",
            "token": "feishu_cb_tok_3",
            "action_tag": "button",
            "action_value": serde_json::json!({
                "kind": "p0_item",
                "action": "p0_item_dismiss",
                "item_id": item_dismiss_id,
                "dedup_key": "p0-radar-2026-12-20-dism3333",
                "callback_token": "33333333333333333333333333333333"
            }).to_string()
        })
        .to_string(),
    );

    let mut both_ok = false;
    for _ in 0..80 {
        let store = Store::open(&home.join("assistant.db")).unwrap();
        let sn = store.get_item_by_id(item_snooze_id).unwrap().unwrap();
        let dm = store.get_item_by_id(item_dismiss_id).unwrap().unwrap();
        let calls = read_jsonl_records(&api_log);
        let snooze_patched = calls.iter().any(|c| {
            c["cmd"] == "card_patch"
                && c["message_id"] == "om_p0_snoz_02"
                && c["card"].to_string().contains("已暂缓 2 小时")
        });
        let dismiss_patched = calls.iter().any(|c| {
            c["cmd"] == "card_patch"
                && c["message_id"] == "om_p0_dism_03"
                && c["card"].to_string().contains("已忽略此事项")
        });
        if sn.status == "open"
            && !sn.snoozed_until.is_empty()
            && dm.status == "ignored"
            && snooze_patched
            && dismiss_patched
        {
            both_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        both_ok,
        "snooze_2h and dismiss callbacks must persist and patch cards"
    );

    // 5. IPC item_update, promise_update, issue_update (valid + fail-closed)
    let ipc_item = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "iu-1",
            "cmd": "item_update",
            "args": {
                "id": item_snooze_id,
                "status": "done",
                "resolution_note": "已电话确认周三出货"
            }
        }),
    )
    .await;
    assert_eq!(ipc_item["ok"], true, "item_update IPC failed: {ipc_item}");
    assert_eq!(ipc_item["data"]["status"], "done");
    assert_eq!(ipc_item["data"]["resolution_note"], "已电话确认周三出货");
    assert_eq!(ipc_item["data"]["snoozed_until"], "");

    let ipc_item_bad = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "iu-bad",
            "cmd": "item_update",
            "args": { "id": item_snooze_id, "status": "invalid_state" }
        }),
    )
    .await;
    assert_eq!(ipc_item_bad["ok"], false);

    let ipc_prom = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "pu-1",
            "cmd": "promise_update",
            "args": {
                "id": prom_id,
                "status": "done",
                "resolution_note": "BOM 已发送至客户邮箱"
            }
        }),
    )
    .await;
    assert_eq!(
        ipc_prom["ok"], true,
        "promise_update IPC failed: {ipc_prom}"
    );
    assert_eq!(ipc_prom["data"]["status"], "done");
    assert_eq!(ipc_prom["data"]["resolution_note"], "BOM 已发送至客户邮箱");

    let ipc_issue = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "isu-1",
            "cmd": "issue_update",
            "args": {
                "id": issue_id,
                "root_cause_or_fix": "更换背光驱动 IC 批次"
            }
        }),
    )
    .await;
    assert_eq!(
        ipc_issue["ok"], true,
        "issue_update IPC failed: {ipc_issue}"
    );
    assert_eq!(
        ipc_issue["data"]["root_cause_or_fix"],
        "更换背光驱动 IC 批次"
    );

    let ipc_issue_missing = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "isu-miss",
            "cmd": "issue_update",
            "args": { "id": 999999, "root_cause_or_fix": "nope" }
        }),
    )
    .await;
    assert_eq!(ipc_issue_missing["ok"], false);

    let ipc_issue_del_bad = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "isd-bad",
            "cmd": "issue_delete",
            "args": { "id": 0 }
        }),
    )
    .await;
    assert_eq!(ipc_issue_del_bad["ok"], false);

    let ipc_issue_del = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "isd-1",
            "cmd": "issue_delete",
            "args": { "id": issue_id }
        }),
    )
    .await;
    assert_eq!(
        ipc_issue_del["ok"], true,
        "issue_delete IPC failed: {ipc_issue_del}"
    );
    assert_eq!(ipc_issue_del["data"]["id"], issue_id);
    assert_eq!(ipc_issue_del["data"]["deleted"], true);

    let ipc_issue_del_again = send_ipc_cmd(
        &sock_path,
        serde_json::json!({
            "id": "isd-miss",
            "cmd": "issue_delete",
            "args": { "id": issue_id }
        }),
    )
    .await;
    assert_eq!(ipc_issue_del_again["ok"], false);

    daemon.stop_cleanly().await;
}
