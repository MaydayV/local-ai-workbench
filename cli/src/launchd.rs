use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use plist::{Dictionary, Integer, Value};
use workbench_core::CoreError;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const DEFAULT_LAUNCHD_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

#[derive(Debug, Clone, Copy)]
enum JobSchedule {
    KeepAlive,
    StartInterval(i64),
}

#[derive(Debug, Clone, Copy)]
struct JobSpec<'a> {
    suffix: &'a str,
    subcommand: &'a str,
    schedule: JobSchedule,
    stdout_name: &'a str,
    stderr_name: &'a str,
}

const JOB_SPECS: [JobSpec<'static>; 3] = [
    JobSpec {
        suffix: "daemon",
        subcommand: "daemon",
        schedule: JobSchedule::KeepAlive,
        stdout_name: "daemon.stdout.log",
        stderr_name: "daemon.stderr.log",
    },
    JobSpec {
        suffix: "scheduler",
        subcommand: "tick",
        schedule: JobSchedule::StartInterval(900),
        stdout_name: "scheduler.stdout.log",
        stderr_name: "scheduler.stderr.log",
    },
    JobSpec {
        suffix: "watchdog",
        subcommand: "watchdog",
        schedule: JobSchedule::StartInterval(3600),
        stdout_name: "watchdog.stdout.log",
        stderr_name: "watchdog.stderr.log",
    },
];

pub fn run_launchd_templates(
    out: &Path,
    bin: &Path,
    home: &Path,
    label_prefix: &str,
) -> Result<Vec<PathBuf>, CoreError> {
    validate_label_prefix(label_prefix)?;

    let out_dir = normalize_path(out, "out")?;
    let bin_path = normalize_path(bin, "bin")?;
    let home_dir = normalize_path(home, "home")?;

    if out_dir == Path::new("/") {
        return Err(CoreError::InvalidInput(
            "out directory must not be filesystem root".into(),
        ));
    }
    if out_dir.exists() && !out_dir.is_dir() {
        return Err(CoreError::InvalidInput(format!(
            "out path exists and is not a directory: {}",
            out_dir.display()
        )));
    }

    if bin_path.file_name().is_none() {
        return Err(CoreError::InvalidInput(
            "bin path must refer to a binary file".into(),
        ));
    }
    if bin_path.exists() && bin_path.is_dir() {
        return Err(CoreError::InvalidInput(format!(
            "bin path exists and is a directory: {}",
            bin_path.display()
        )));
    }

    if home_dir == Path::new("/") {
        return Err(CoreError::InvalidInput(
            "home directory must not be filesystem root".into(),
        ));
    }
    if home_dir.exists() && !home_dir.is_dir() {
        return Err(CoreError::InvalidInput(format!(
            "home path exists and is not a directory: {}",
            home_dir.display()
        )));
    }

    let bin_str = path_to_utf8(&bin_path, "bin")?;
    let home_str = path_to_utf8(&home_dir, "home")?;
    let logs_dir = home_dir.join("logs");

    fs::create_dir_all(&out_dir)?;
    if !out_dir.is_dir() {
        return Err(CoreError::InvalidInput(format!(
            "out path is not a directory: {}",
            out_dir.display()
        )));
    }

    let mut written = Vec::with_capacity(JOB_SPECS.len());
    for spec in JOB_SPECS {
        let label = format!("{label_prefix}.{}", spec.suffix);
        let stdout_path = logs_dir.join(spec.stdout_name);
        let stderr_path = logs_dir.join(spec.stderr_name);
        let stdout_str = path_to_utf8(&stdout_path, "stdout_path")?;
        let stderr_str = path_to_utf8(&stderr_path, "stderr_path")?;

        let plist_val =
            build_plist_value(&label, &bin_str, &home_str, &stdout_str, &stderr_str, spec);
        let xml_bytes = serialize_and_verify_plist(&plist_val)?;

        let dest = out_dir.join(format!("{label}.plist"));
        atomic_write_plist(&dest, &xml_bytes)?;
        written.push(dest);
    }

    Ok(written)
}

fn validate_label_prefix(label_prefix: &str) -> Result<(), CoreError> {
    if label_prefix.is_empty() || label_prefix.len() > 128 {
        return Err(CoreError::InvalidInput(
            "label_prefix must be 1..=128 ASCII characters".into(),
        ));
    }
    if label_prefix.starts_with('.')
        || label_prefix.ends_with('.')
        || label_prefix.starts_with('-')
        || label_prefix.ends_with('-')
        || label_prefix.contains("..")
    {
        return Err(CoreError::InvalidInput(
            "label_prefix has invalid leading/trailing punctuation or '..'".into(),
        ));
    }
    if !label_prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(CoreError::InvalidInput(
            "label_prefix may only contain ASCII [A-Za-z0-9._-]".into(),
        ));
    }
    Ok(())
}

fn path_to_utf8(path: &Path, field: &str) -> Result<String, CoreError> {
    let s = path
        .to_str()
        .ok_or_else(|| CoreError::InvalidInput(format!("{field} must be valid UTF-8")))?;
    if s.trim().is_empty() {
        return Err(CoreError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }
    if s.chars().any(char::is_control) {
        return Err(CoreError::InvalidInput(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(s.to_owned())
}

fn normalize_path(path: &Path, field: &str) -> Result<PathBuf, CoreError> {
    let _ = path_to_utf8(path, field)?;
    let abs = if path.is_relative() {
        env::current_dir()?.join(path)
    } else {
        path.to_path_buf()
    };

    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(CoreError::InvalidInput(format!(
                        "{field} path traverses above root"
                    )));
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }

    if out.as_os_str().is_empty() {
        return Err(CoreError::InvalidInput(format!(
            "{field} normalized to an empty path"
        )));
    }
    Ok(out)
}

fn build_plist_value(
    label: &str,
    bin: &str,
    home: &str,
    stdout_path: &str,
    stderr_path: &str,
    spec: JobSpec<'_>,
) -> Value {
    let mut dict = Dictionary::new();
    dict.insert("Label".into(), Value::String(label.into()));
    dict.insert(
        "ProgramArguments".into(),
        Value::Array(vec![
            Value::String(bin.into()),
            Value::String(spec.subcommand.into()),
        ]),
    );

    match spec.schedule {
        JobSchedule::KeepAlive => {
            // Templates are never auto-loaded into ~/Library/LaunchAgents; once explicitly
            // loaded by the user, start on load and restart only on unexpected non-zero exit.
            let mut keep_alive = Dictionary::new();
            keep_alive.insert("SuccessfulExit".into(), Value::Boolean(false));
            dict.insert("KeepAlive".into(), Value::Dictionary(keep_alive));
            dict.insert("RunAtLoad".into(), Value::Boolean(true));
        }
        JobSchedule::StartInterval(secs) => {
            dict.insert("StartInterval".into(), Value::Integer(Integer::from(secs)));
        }
    }

    dict.insert("ProcessType".into(), Value::String("Background".into()));

    let mut env_vars = Dictionary::new();
    env_vars.insert("ASSISTANT_HOME".into(), Value::String(home.into()));
    env_vars.insert("PATH".into(), Value::String(DEFAULT_LAUNCHD_PATH.into()));
    dict.insert("EnvironmentVariables".into(), Value::Dictionary(env_vars));

    dict.insert("StandardOutPath".into(), Value::String(stdout_path.into()));
    dict.insert(
        "StandardErrorPath".into(),
        Value::String(stderr_path.into()),
    );

    Value::Dictionary(dict)
}

fn serialize_and_verify_plist(value: &Value) -> Result<Vec<u8>, CoreError> {
    let mut buf = Vec::new();
    plist::to_writer_xml(&mut buf, value)
        .map_err(|e| CoreError::Internal(format!("failed to serialize plist XML: {e}")))?;

    let parsed = Value::from_reader_xml(buf.as_slice())
        .map_err(|e| CoreError::Internal(format!("failed to verify generated plist XML: {e}")))?;
    if &parsed != value {
        return Err(CoreError::Internal(
            "generated plist failed round-trip verification".into(),
        ));
    }
    Ok(buf)
}

fn atomic_write_plist(dest: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| CoreError::InvalidInput("invalid plist destination path".into()))?;
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CoreError::InvalidInput("invalid plist file name".into()))?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> Result<(), CoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err));
    }

    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Result<Self, CoreError> {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "wb-launchd-unit-{tag}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rejects_invalid_inputs() -> Result<(), CoreError> {
        let tmp = TempDirGuard::new("invalid")?;
        let out = tmp.0.join("out");
        let bin = Path::new("/tmp/fake-bin");
        let home = tmp.0.join("home");

        for bad_prefix in [
            "",
            "../evil",
            "com/example/bad",
            ".leading.dot",
            "trailing.dot.",
            "a..b",
            "has space",
        ] {
            assert!(run_launchd_templates(&out, bin, &home, bad_prefix).is_err());
        }

        assert!(run_launchd_templates(&out, Path::new(""), &home, "com.example.wb").is_err());
        assert!(run_launchd_templates(&out, Path::new("/"), &home, "com.example.wb").is_err());
        assert!(run_launchd_templates(&out, bin, Path::new("/"), "com.example.wb").is_err());
        assert!(run_launchd_templates(&out, &tmp.0, &home, "com.example.wb").is_err());

        let file_as_home = tmp.0.join("not-a-dir");
        fs::write(&file_as_home, b"x")?;
        assert!(run_launchd_templates(&out, bin, &file_as_home, "com.example.wb").is_err());

        Ok(())
    }

    #[test]
    fn escapes_xml_special_characters_in_paths() -> Result<(), CoreError> {
        let tmp = TempDirGuard::new("xml-escape")?;
        let out = tmp.0.join("out");
        let bin = tmp.0.join("bin & <test>");
        let home = tmp.0.join("home'&\"dir");

        let paths = run_launchd_templates(&out, &bin, &home, "com.example.wb")?;
        assert_eq!(paths.len(), 3);

        for p in &paths {
            let parsed = Value::from_file(p)
                .map_err(|e| CoreError::Internal(format!("plist parse error: {e}")))?;
            let dict = parsed
                .as_dictionary()
                .ok_or_else(|| CoreError::Internal("plist root is not dict".into()))?;
            let prog = dict
                .get("ProgramArguments")
                .and_then(Value::as_array)
                .ok_or_else(|| CoreError::Internal("missing ProgramArguments".into()))?;
            assert_eq!(prog.first().and_then(Value::as_string), bin.to_str());
            let env_home = dict
                .get("EnvironmentVariables")
                .and_then(Value::as_dictionary)
                .and_then(|d| d.get("ASSISTANT_HOME"))
                .and_then(Value::as_string);
            assert_eq!(env_home, home.to_str());
        }
        Ok(())
    }
}
