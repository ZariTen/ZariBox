//! Subprocess execution with optional timeout and output limits.

use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

/// A single elapsed-time budget shared by all stages of an exec.
#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    started: Instant,
    budget: Duration,
}

impl Deadline {
    pub fn new(budget: Duration) -> Self {
        Self {
            started: Instant::now(),
            budget,
        }
    }

    pub fn remaining(self) -> Result<Duration> {
        let remaining = self.budget.saturating_sub(self.started.elapsed());
        if remaining.is_zero() {
            return Err(DeadlineExceeded.into());
        }
        Ok(remaining)
    }
}

#[derive(Debug)]
pub(crate) struct DeadlineExceeded;

impl std::fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("exec deadline exceeded")
    }
}

impl std::error::Error for DeadlineExceeded {}

/// Exit code reported when the timeout expires (as in `timeout(1)`).
pub const TIMEOUT_EXIT_CODE: i32 = 124;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

impl Output {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunOptions {
    /// Capture stdout/stderr instead of inheriting the terminal.
    pub capture: bool,
    pub timeout: Option<Duration>,
    /// Combined stdout+stderr budget; extra output is dropped.
    pub max_output: Option<usize>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            capture: true,
            timeout: None,
            max_output: None,
        }
    }
}

/// Whether `binary` resolves to an executable file on `$PATH`.
pub fn command_exists(binary: &str) -> bool {
    let executable = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if binary.contains('/') {
        return executable(Path::new(binary));
    }
    std::env::var_os("PATH").is_some_and(|search| {
        std::env::split_paths(&search).any(|dir| executable(&dir.join(binary)))
    })
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

fn wait_until(child: &mut Child, deadline: Option<Deadline>) -> Result<Option<ExitStatus>> {
    let Some(deadline) = deadline else {
        return Ok(Some(child.wait()?));
    };
    let mut delay = Duration::from_micros(500);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let Ok(remaining) = deadline.remaining() else {
            return Ok(None);
        };
        thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(Duration::from_millis(50));
    }
}

/// Shared output budget for the stdout and stderr readers.
struct Budget {
    remaining: Option<usize>,
    truncated: bool,
}

fn drain(
    mut stream: impl Read + AsFd,
    budget: Arc<Mutex<Budget>>,
    deadline: Option<Deadline>,
) -> Result<(Vec<u8>, bool)> {
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if let Some(deadline) = deadline {
            let Ok(remaining) = deadline.remaining() else {
                return Ok((kept, true));
            };
            let timeout = PollTimeout::try_from(remaining.as_millis().clamp(1, i32::MAX as u128))?;
            let mut fd = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fd, timeout) {
                Ok(0) | Err(Errno::EINTR) => continue,
                Ok(_) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let read = match stream.read(&mut chunk) {
            Ok(0) => return Ok((kept, false)),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let mut budget = budget.lock().expect("budget lock");
        match budget.remaining {
            None => kept.extend_from_slice(&chunk[..read]),
            Some(remaining) => {
                let take = remaining.min(read);
                kept.extend_from_slice(&chunk[..take]);
                budget.remaining = Some(remaining - take);
                budget.truncated |= take != read;
            }
        }
    }
}

/// Run `args`, honouring the timeout and output budget in `options`.
pub fn run(args: &[String], options: RunOptions) -> Result<Output> {
    let deadline = options.timeout.map(Deadline::new);
    let (program, rest) = args.split_first().context("empty command")?;
    let mut command = Command::new(program);
    command.args(rest);
    if options.capture {
        // Non-interactive: never let a background process group touch the tty.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to run {program}"))?;

    let budget = Arc::new(Mutex::new(Budget {
        remaining: options.max_output,
        truncated: false,
    }));
    let readers = options.capture.then(|| {
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (out_budget, err_budget) = (Arc::clone(&budget), Arc::clone(&budget));
        (
            thread::spawn(move || drain(stdout, out_budget, deadline)),
            thread::spawn(move || drain(stderr, err_budget, deadline)),
        )
    });

    let status = match wait_until(&mut child, deadline)? {
        Some(status) => Some(status),
        None => {
            if options.capture {
                let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
            } else {
                let _ = child.kill();
            }
            // Reap even if the local process takes time to respond to SIGKILL,
            // but don't make that cleanup extend the client's timeout.
            if !matches!(child.try_wait(), Ok(Some(_))) {
                thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            None
        }
    };
    let ((stdout, stdout_timed_out), (stderr, stderr_timed_out)) = match readers {
        Some((out, err)) => (
            out.join()
                .map_err(|_| anyhow::anyhow!("stdout reader panicked"))??,
            err.join()
                .map_err(|_| anyhow::anyhow!("stderr reader panicked"))??,
        ),
        None => ((Vec::new(), false), (Vec::new(), false)),
    };
    let timed_out = status.is_none() || stdout_timed_out || stderr_timed_out;
    let truncated = budget.lock().expect("budget lock").truncated;
    Ok(Output {
        exit_code: if timed_out {
            TIMEOUT_EXIT_CODE
        } else {
            status.map_or(1, exit_code)
        },
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        timed_out,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn output_capture_stops_waiting_for_a_late_eof() {
        use std::os::unix::net::UnixStream;
        let (reader, writer) = UnixStream::pair().unwrap();
        let budget = Arc::new(Mutex::new(Budget {
            remaining: Some(16),
            truncated: false,
        }));
        let started = Instant::now();
        let elapsed = thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(300));
                drop(writer);
            });
            let (bytes, timed_out) = drain(
                reader,
                budget,
                Some(Deadline::new(Duration::from_millis(20))),
            )
            .unwrap();
            assert!(bytes.is_empty());
            assert!(timed_out);
            started.elapsed()
        });
        assert!(elapsed < Duration::from_millis(200));
    }

    #[test]
    fn output_budget_truncates() {
        let options = RunOptions {
            max_output: Some(64),
            ..RunOptions::default()
        };
        let output = run(&sh("printf '%01000d' 0"), options).unwrap();
        assert!(output.success());
        assert_eq!(output.stdout.len(), 64);
        assert!(output.truncated);
    }

    #[test]
    fn timeout_kills_process_group() {
        let started = Instant::now();
        let options = RunOptions {
            timeout: Some(Duration::from_millis(50)),
            ..RunOptions::default()
        };
        let output = run(&sh("sleep 10 & sleep 10"), options).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(output.exit_code, TIMEOUT_EXIT_CODE);
        assert!(output.timed_out);
    }

    #[test]
    fn captures_streams_and_exit_code() {
        let output = run(&sh("echo out; echo err >&2; exit 3"), RunOptions::default()).unwrap();
        assert_eq!(output.exit_code, 3);
        assert_eq!(output.stdout, "out\n");
        assert_eq!(output.stderr, "err\n");
    }

    #[test]
    fn missing_binary_is_an_error() {
        let error = run(&["zaribox-missing-binary".into()], RunOptions::default()).unwrap_err();
        assert!(format!("{error:#}").starts_with("failed to run zaribox-missing-binary"));
        assert!(command_exists("sh"));
        assert!(!command_exists("zaribox-missing-binary"));
    }
}
