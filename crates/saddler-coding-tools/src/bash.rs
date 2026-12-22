//! Bash.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{CANCELED, MAX_TEXT_BYTES, clip_line};

const DEFAULT_TIMEOUT: f64 = 120.0;
const MAX_TIMEOUT: f64 = 600.0;
const MAX_LINES: usize = 500;
/// How much of a stream's start, and of its end, is kept.
const KEEP: usize = MAX_TEXT_BYTES / 4;
/// How long the pipes may stay open once the command is gone.
const DRAIN: Duration = Duration::from_secs(2);
const CUT: &str = "<output cut here>";

#[derive(Deserialize)]
pub(crate) struct Args {
    pub command: String,
    timeout: Option<f64>,
}

/// Kills the process group unless disarmed, also when the call is dropped.
struct Group(Option<Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

/// Runs `bash -c` with [`search_path`], in its own process group.
/// `Err` is the output of a command that failed, was cancelled or timed out.
pub(crate) async fn run(
    root: &Path,
    env_scrub: &[String],
    a: &Args,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let secs = a
        .timeout
        .filter(|t| *t > 0.0)
        .unwrap_or(DEFAULT_TIMEOUT)
        .min(MAX_TIMEOUT);
    let path = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(CANCELED.into()),
        path = search_path() => path,
    };
    let mut cmd = Command::new("bash");
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    for var in env_scrub {
        cmd.env_remove(var);
    }
    let mut child = cmd
        .arg("-c")
        .arg(&a.command)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("bash: {e}"))?;
    let mut group = Group(child.id().and_then(|id| Pid::from_raw(id as i32)));
    let stdout = Arc::new(Mutex::new(Capture::default()));
    let stderr = Arc::new(Mutex::new(Capture::default()));
    let mut pipes = tokio::task::JoinSet::new();
    pipes.spawn(drain(child.stdout.take(), Arc::clone(&stdout)));
    pipes.spawn(drain(child.stderr.take(), Arc::clone(&stderr)));

    let failure = tokio::select! {
        biased;
        () = cancel.cancelled() => Some(CANCELED.to_owned()),
        status = child.wait() => {
            group.0 = None;
            match status {
                Ok(s) if s.success() => None,
                Ok(s) => Some(match (s.code(), s.signal()) {
                    (Some(code), _) => format!("Exit code {code}"),
                    (_, Some(signal)) => format!("Killed by signal {signal}"),
                    _ => s.to_string(),
                }),
                Err(e) => Some(e.to_string()),
            }
        }
        () = tokio::time::sleep(Duration::from_secs_f64(secs)) => {
            Some(format!("Timed out after {secs} seconds"))
        }
    };
    if group.0.is_some() {
        drop(group);
        let _ = tokio::time::timeout(DRAIN, child.wait()).await;
    }
    let drained = tokio::time::timeout(DRAIN, async { while pipes.join_next().await.is_some() {} });
    let held = drained.await.is_err();
    pipes.abort_all();

    let failed = failure.is_some();
    let mut parts: Vec<String> = failure.into_iter().collect();
    parts.extend(Some(stdout.lock().text()).filter(|s| !s.is_empty()));
    let err = stderr.lock().text();
    if !err.is_empty() {
        parts.push(format!("stderr:\n{err}"));
    }
    if held && !failed {
        parts
            .push("<a background process still has the output open; the rest is not shown>".into());
    }
    if parts.is_empty() {
        parts.push("(no output)".into());
    }
    let text = parts.join("\n");
    if failed { Err(text) } else { Ok(text) }
}

/// The app's `PATH`, then what the login shell's adds: an app started from the
/// desktop has a minimal one.
async fn search_path() -> Option<OsString> {
    let own = std::env::var_os("PATH").filter(|p| !p.is_empty());
    let mut dirs: Vec<_> = own.iter().flat_map(std::env::split_paths).collect();
    for dir in std::env::split_paths(login_path().await?) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).ok()
}

/// The `PATH` of the user's login shell, read once.
async fn login_path() -> Option<&'static str> {
    static PATH: tokio::sync::OnceCell<Option<String>> = tokio::sync::OnceCell::const_new();
    // Profiles may print too.
    const MARK: &str = "__saddler_path__";
    PATH.get_or_init(|| async {
        let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty());
        let out = Command::new(shell.unwrap_or_else(|| "bash".into()))
            .args(["-lc", &format!("printf '{MARK}%s' \"$PATH\"")])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(Duration::from_secs(10), out);
        let text = String::from_utf8(out.await.ok()?.ok()?.stdout).ok()?;
        let path = text.rsplit_once(MARK)?.1;
        (!path.is_empty()).then(|| path.to_owned())
    })
    .await
    .as_deref()
}

async fn drain(pipe: Option<impl AsyncRead + Unpin>, into: Arc<Mutex<Capture>>) {
    let Some(mut pipe) = pipe else { return };
    let mut chunk = vec![0; 32 * 1024];
    while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
        into.lock().push(&chunk[..n]);
    }
}

/// The start and the end of a stream, however much it prints.
#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    cut: bool,
}

impl Capture {
    fn push(&mut self, data: &[u8]) {
        let (head, tail) = data.split_at(data.len().min(KEEP - self.head.len()));
        self.head.extend_from_slice(head);
        self.tail.extend(tail);
        let over = self.tail.len().saturating_sub(KEEP);
        self.tail.drain(..over);
        self.cut |= over > 0;
    }

    fn text(&self) -> String {
        let mut all = self.head.clone();
        if self.cut {
            all.extend_from_slice(format!("\n{CUT}\n").as_bytes());
        }
        all.extend(&self.tail);
        let text = String::from_utf8_lossy(&all);
        let mut lines: Vec<String> = text.trim_end_matches('\n').lines().map(clip_line).collect();
        if lines.len() > MAX_LINES {
            let half = MAX_LINES / 2;
            lines.splice(half..lines.len() - half, [CUT.to_owned()]);
        }
        lines.join("\n")
    }
}
