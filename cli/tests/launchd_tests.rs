use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use plist::Value;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            env::temp_dir().join(format!("wb-launchd-it-{name}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn snapshot_dir_mtimes(
    dir: &Path,
) -> Result<BTreeMap<String, Option<SystemTime>>, Box<dyn std::error::Error>> {
    let mut map = BTreeMap::new();
    if !dir.exists() {
        return Ok(map);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let mtime = entry.metadata().ok().and_then(|m| m.modified().ok());
        map.insert(name, mtime);
    }
    Ok(map)
}

fn assert_plutil_lint(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("plutil").arg("-lint").arg(path).output()?;
        assert!(
            out.status.success(),
            "plutil -lint failed for {}: stdout={} stderr={}",
            path.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
    }
    Ok(())
}

fn assistant_core_bin() -> &'static str {
    env!("CARGO_BIN_EXE_assistant-core")
}

#[test]
fn cli_generates_valid_launchd_plists_without_touching_launch_agents(
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDirGuard::new("cli")?;
    let out_dir = tmp.path().join("out");
    let fake_home = tmp.path().join("wb-home");
    let isolated_user_home = tmp.path().join("user-home");
    fs::create_dir_all(&fake_home)?;
    fs::create_dir_all(&isolated_user_home)?;

    let real_launch_agents = env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join("Library/LaunchAgents"));
    let before_real = match real_launch_agents.as_deref() {
        Some(dir) => Some(snapshot_dir_mtimes(dir)?),
        None => None,
    };

    let output = Command::new(assistant_core_bin())
        .env("HOME", &isolated_user_home)
        .args([
            "--home",
            fake_home.to_str().ok_or("non-utf8 fake_home")?,
            "launchd-templates",
            "--out",
            out_dir.to_str().ok_or("non-utf8 out_dir")?,
            "--bin",
            "/tmp/fake-bin",
        ])
        .output()?;

    assert!(
        output.status.success(),
        "assistant-core launchd-templates failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let printed_paths: Vec<PathBuf> = serde_json::from_slice(&output.stdout)?;
    assert_eq!(printed_paths.len(), 3);

    // Ensure strict isolation: neither fake user's nor real user's LaunchAgents was touched,
    // and --home was not mutated.
    assert!(!isolated_user_home.join("Library/LaunchAgents").exists());
    assert!(!fake_home.join("logs").exists());
    if let (Some(dir), Some(before)) = (real_launch_agents.as_deref(), before_real) {
        let after = snapshot_dir_mtimes(dir)?;
        assert_eq!(
            before, after,
            "real LaunchAgents directory must stay untouched"
        );
    }

    // Only the 3 expected plist files should exist in out_dir (no stray lock/tmp files).
    let mut entries: Vec<String> = fs::read_dir(&out_dir)?
        .map(|e| e.map(|de| de.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "com.example.local-ai-workbench.daemon.plist",
            "com.example.local-ai-workbench.scheduler.plist",
            "com.example.local-ai-workbench.watchdog.plist",
        ]
    );

    let expected_home = fake_home.to_str().ok_or("non-utf8 fake_home")?;
    let specs = [
        (
            "com.example.local-ai-workbench.daemon",
            "daemon",
            Some(true),
            None::<i64>,
            "daemon.stdout.log",
            "daemon.stderr.log",
        ),
        (
            "com.example.local-ai-workbench.scheduler",
            "tick",
            None,
            Some(900),
            "scheduler.stdout.log",
            "scheduler.stderr.log",
        ),
        (
            "com.example.local-ai-workbench.watchdog",
            "watchdog",
            None,
            Some(3600),
            "watchdog.stdout.log",
            "watchdog.stderr.log",
        ),
    ];

    for (label, subcmd, keep_alive, interval, stdout_name, stderr_name) in specs {
        let plist_path = out_dir.join(format!("{label}.plist"));
        assert!(plist_path.exists());
        let mode = fs::metadata(&plist_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "plist mode must be 0644");

        assert_plutil_lint(&plist_path)?;

        let val = Value::from_file(&plist_path)?;
        let dict = val.as_dictionary().ok_or("plist root must be dictionary")?;

        assert_eq!(dict.get("Label").and_then(Value::as_string), Some(label));

        let prog = dict
            .get("ProgramArguments")
            .and_then(Value::as_array)
            .ok_or("missing ProgramArguments")?;
        assert_eq!(prog.len(), 2);
        assert_eq!(prog[0].as_string(), Some("/tmp/fake-bin"));
        assert_eq!(prog[1].as_string(), Some(subcmd));

        assert_eq!(
            dict.get("ProcessType").and_then(Value::as_string),
            Some("Background")
        );

        match keep_alive {
            Some(true) => {
                let ka_dict = dict
                    .get("KeepAlive")
                    .and_then(Value::as_dictionary)
                    .ok_or("daemon KeepAlive must be a dictionary with SuccessfulExit=false")?;
                assert_eq!(
                    ka_dict.get("SuccessfulExit").and_then(Value::as_boolean),
                    Some(false),
                    "daemon KeepAlive.SuccessfulExit must be false"
                );
                assert_eq!(
                    dict.get("RunAtLoad").and_then(Value::as_boolean),
                    Some(true),
                    "daemon RunAtLoad must align with KeepAlive (true once manually loaded)"
                );
            }
            Some(false) | None => {
                assert!(dict.get("KeepAlive").is_none());
            }
        }

        match interval {
            Some(expected_secs) => {
                assert_eq!(
                    dict.get("StartInterval").and_then(Value::as_signed_integer),
                    Some(expected_secs)
                );
            }
            None => {
                assert!(dict.get("StartInterval").is_none());
            }
        }

        let env_dict = dict
            .get("EnvironmentVariables")
            .and_then(Value::as_dictionary)
            .ok_or("missing EnvironmentVariables")?;
        assert_eq!(
            env_dict.get("ASSISTANT_HOME").and_then(Value::as_string),
            Some(expected_home)
        );
        let env_path = env_dict
            .get("PATH")
            .and_then(Value::as_string)
            .ok_or("missing EnvironmentVariables.PATH")?;
        assert!(
            env_path.contains("/opt/homebrew/bin"),
            "PATH must include /opt/homebrew/bin, got: {env_path}"
        );
        assert_eq!(
            env_path,
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );

        let expected_stdout = fake_home.join("logs").join(stdout_name);
        let expected_stderr = fake_home.join("logs").join(stderr_name);
        assert_eq!(
            dict.get("StandardOutPath").and_then(Value::as_string),
            expected_stdout.to_str()
        );
        assert_eq!(
            dict.get("StandardErrorPath").and_then(Value::as_string),
            expected_stderr.to_str()
        );
    }

    Ok(())
}

#[test]
fn cli_supports_custom_label_prefix_and_rejects_traversal() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempDirGuard::new("prefix")?;
    let out_dir = tmp.path().join("out");
    let fake_home = tmp.path().join("home");

    let ok_out = Command::new(assistant_core_bin())
        .args([
            "--home",
            fake_home.to_str().ok_or("non-utf8 home")?,
            "launchd-templates",
            "--out",
            out_dir.to_str().ok_or("non-utf8 out")?,
            "--bin",
            "/tmp/fake-bin",
            "--label-prefix",
            "org.acme.workbench",
        ])
        .output()?;
    assert!(ok_out.status.success());

    for suffix in ["daemon", "scheduler", "watchdog"] {
        let p = out_dir.join(format!("org.acme.workbench.{suffix}.plist"));
        assert_plutil_lint(&p)?;
        let val = Value::from_file(&p)?;
        let dict = val.as_dictionary().ok_or("plist root must be dictionary")?;
        assert_eq!(
            dict.get("Label").and_then(Value::as_string),
            Some(format!("org.acme.workbench.{suffix}").as_str())
        );
    }

    let bad_out = Command::new(assistant_core_bin())
        .args([
            "--home",
            fake_home.to_str().ok_or("non-utf8 home")?,
            "launchd-templates",
            "--out",
            out_dir.to_str().ok_or("non-utf8 out")?,
            "--bin",
            "/tmp/fake-bin",
            "--label-prefix",
            "../escape",
        ])
        .output()?;
    assert!(!bad_out.status.success());

    Ok(())
}

#[test]
fn reference_templates_render_valid_plists() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDirGuard::new("templates")?;
    let templates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("missing workspace root")?
        .join("templates/launchd");

    for role in ["daemon", "scheduler", "watchdog"] {
        let tpl_path = templates_dir.join(format!(
            "com.example.local-ai-workbench.{role}.plist.template"
        ));
        let raw = fs::read_to_string(&tpl_path)?;
        let rendered = raw
            .replace("__LABEL_PREFIX__", "com.example.local-ai-workbench")
            .replace("__BIN_PATH__", "/tmp/fake-bin")
            .replace("__ASSISTANT_HOME__", "/tmp/fake-wb-home");
        let out_file = tmp.path().join(format!("{role}.plist"));
        fs::write(&out_file, rendered)?;
        assert_plutil_lint(&out_file)?;
        let parsed = Value::from_file(&out_file)?;
        let dict = parsed
            .as_dictionary()
            .ok_or("template plist root must be dictionary")?;
        let env_path = dict
            .get("EnvironmentVariables")
            .and_then(Value::as_dictionary)
            .and_then(|d| d.get("PATH"))
            .and_then(Value::as_string)
            .ok_or("template missing EnvironmentVariables.PATH")?;
        assert!(
            env_path.contains("/opt/homebrew/bin"),
            "template {role} PATH must include /opt/homebrew/bin, got: {env_path}"
        );
        if role == "daemon" {
            let ka_dict = dict
                .get("KeepAlive")
                .and_then(Value::as_dictionary)
                .ok_or("daemon template KeepAlive must be dictionary")?;
            assert_eq!(
                ka_dict.get("SuccessfulExit").and_then(Value::as_boolean),
                Some(false)
            );
            assert_eq!(
                dict.get("RunAtLoad").and_then(Value::as_boolean),
                Some(true)
            );
        }
    }

    Ok(())
}
