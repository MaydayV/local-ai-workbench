use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::Instant as TokioInstant;

use crate::{CoreError, Result};

pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

const ALLOWED_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "USER",
    "TMPDIR",
    "ASSISTANT_HOME",
];

#[derive(Debug, Clone)]
pub struct ProcRequest<'a> {
    pub program: &'a str,
    pub args: &'a [&'a str],
    pub cwd: Option<&'a Path>,
    pub extra_env: &'a [(&'a str, &'a str)],
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl<'a> ProcRequest<'a> {
    pub fn new(program: &'a str, args: &'a [&'a str]) -> Self {
        Self {
            program,
            args,
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(60),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub output_truncated: bool,
}

struct ProcessGroupGuard {
    pid: Option<u32>,
    reaped: bool,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if !self.reaped {
            kill_process_group(self.pid);
        }
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    out_buf: Arc<Mutex<Vec<u8>>>,
    shared_total: Arc<AtomicUsize>,
    limit: usize,
    overflow_tx: watch::Sender<bool>,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        let prev = shared_total.fetch_add(n, Ordering::SeqCst);
        if prev.saturating_add(n) > limit {
            let allow = limit.saturating_sub(prev).min(n);
            if allow > 0 {
                let mut guard = out_buf.lock().unwrap_or_else(|e| e.into_inner());
                guard.extend_from_slice(&chunk[..allow]);
            }
            let _ = overflow_tx.send(true);
            return Ok(());
        }
        {
            let mut guard = out_buf.lock().unwrap_or_else(|e| e.into_inner());
            guard.extend_from_slice(&chunk[..n]);
        }
    }
}

fn take_buf(buf: &Mutex<Vec<u8>>) -> Vec<u8> {
    let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

pub fn kill_process_group(pid: Option<u32>) {
    if let Some(raw_pid) = pid {
        if let Ok(pgid) = i32::try_from(raw_pid) {
            if pgid > 0 {
                // SAFETY: pgid > 0 is explicitly asserted and the child was spawned with process_group(0).
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
        }
    }
}

pub async fn run_command(req: ProcRequest<'_>) -> Result<ProcOutput> {
    if req.program.trim().is_empty() {
        return Err(CoreError::InvalidInput("program must not be empty".into()));
    }

    let mut cmd = Command::new(req.program);
    cmd.args(req.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .kill_on_drop(true)
        .process_group(0);

    if let Some(dir) = req.cwd {
        cmd.current_dir(dir);
    }

    for key in ALLOWED_ENV_KEYS {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }

    for (k, v) in req.extra_env {
        if *k == "LLM_API_KEY" {
            return Err(CoreError::Proc(
                "refusing to pass LLM_API_KEY into subprocess environment".into(),
            ));
        }
        cmd.env(k, v);
    }

    let now = TokioInstant::now();
    let deadline = now
        .checked_add(req.timeout)
        .unwrap_or_else(|| now + Duration::from_secs(86_400 * 365));

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::Proc(format!("failed to spawn {}: {e}", req.program)))?;
    let pid = child.id();
    let mut guard = ProcessGroupGuard { pid, reaped: false };

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::Proc("missing child stdout pipe".into()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| CoreError::Proc("missing child stderr pipe".into()))?;

    let limit = req.max_output_bytes.max(1);
    let shared_total = Arc::new(AtomicUsize::new(0));
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let (overflow_tx, mut overflow_rx) = watch::channel(false);

    let out_fut = read_bounded(
        stdout_pipe,
        Arc::clone(&stdout_buf),
        Arc::clone(&shared_total),
        limit,
        overflow_tx.clone(),
    );
    let err_fut = read_bounded(
        stderr_pipe,
        Arc::clone(&stderr_buf),
        Arc::clone(&shared_total),
        limit,
        overflow_tx,
    );

    enum WaitOutcome {
        Completed(std::io::Result<()>, std::io::Result<()>),
        Overflow,
        TimedOut,
    }

    let outcome = tokio::select! {
        biased;
        _ = overflow_rx.wait_for(|v| *v) => {
            WaitOutcome::Overflow
        }
        res = tokio::time::timeout_at(deadline, async { tokio::join!(out_fut, err_fut) }) => {
            match res {
                Ok((o, e)) => WaitOutcome::Completed(o, e),
                Err(_) => WaitOutcome::TimedOut,
            }
        }
    };

    match outcome {
        WaitOutcome::Completed(o, e) => {
            o?;
            e?;
            let stdout = take_buf(&stdout_buf);
            let stderr = take_buf(&stderr_buf);
            let overflow = shared_total.load(Ordering::SeqCst) > limit;
            if overflow {
                kill_process_group(pid);
                let _ = child.wait().await;
                guard.reaped = true;
                return Ok(ProcOutput {
                    exit_code: -1,
                    stdout,
                    stderr,
                    timed_out: false,
                    output_truncated: true,
                });
            }
            match tokio::time::timeout_at(deadline, child.wait()).await {
                Ok(Ok(status)) => {
                    guard.reaped = true;
                    Ok(ProcOutput {
                        exit_code: status.code().unwrap_or(-1),
                        stdout,
                        stderr,
                        timed_out: false,
                        output_truncated: false,
                    })
                }
                Ok(Err(err)) => {
                    kill_process_group(pid);
                    let _ = child.wait().await;
                    guard.reaped = true;
                    Err(CoreError::Io(err))
                }
                Err(_) => {
                    kill_process_group(pid);
                    let _ = child.wait().await;
                    guard.reaped = true;
                    Ok(ProcOutput {
                        exit_code: -1,
                        stdout,
                        stderr,
                        timed_out: true,
                        output_truncated: false,
                    })
                }
            }
        }
        WaitOutcome::Overflow => {
            kill_process_group(pid);
            let _ = child.wait().await;
            guard.reaped = true;
            Ok(ProcOutput {
                exit_code: -1,
                stdout: take_buf(&stdout_buf),
                stderr: take_buf(&stderr_buf),
                timed_out: false,
                output_truncated: true,
            })
        }
        WaitOutcome::TimedOut => {
            kill_process_group(pid);
            let _ = child.wait().await;
            guard.reaped = true;
            Ok(ProcOutput {
                exit_code: -1,
                stdout: take_buf(&stdout_buf),
                stderr: take_buf(&stderr_buf),
                timed_out: true,
                output_truncated: false,
            })
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    async fn overflow_triggers_immediate_kill_without_timeout() {
        let start = Instant::now();
        let out = run_command(ProcRequest {
            program: "/usr/bin/yes",
            args: &["overflow_test"],
            cwd: None,
            extra_env: &[],
            timeout: Duration::from_secs(15),
            max_output_bytes: 1024,
        })
        .await
        .unwrap();

        assert!(out.output_truncated);
        assert!(!out.timed_out);
        assert!(!out.stdout.is_empty());
        assert!(out.stdout.len() <= 1024);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
