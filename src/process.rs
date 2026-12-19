//! Subprocess runner with streaming stdout, bounded stderr tail, timeout, and cancellation.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::SdkError;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// A tool executable plus optional leading arguments (useful for `python -m` or test doubles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl ToolCommand {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    pub fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn program_display(&self) -> String {
        if self.args.is_empty() {
            self.program.to_string_lossy().into_owned()
        } else {
            let mut parts = vec![self.program.to_string_lossy().into_owned()];
            parts.extend(self.args.iter().cloned());
            parts.join(" ")
        }
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        command
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProcessOutput {
    pub returncode: Option<i32>,
    pub stderr: String,
    pub cancelled: bool,
    pub timed_out: bool,
}

enum StreamItem {
    Stdout(String),
    Stderr(String),
    Eof,
}

fn read_stream<R: Read>(reader: R, is_stdout: bool, tx: mpsc::Sender<StreamItem>) {
    let mut reader = BufReader::new(reader);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => break,
            Ok(_) => {
                while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
                    buffer.pop();
                }
                let line = String::from_utf8_lossy(&buffer).into_owned();
                let item = if is_stdout {
                    StreamItem::Stdout(line)
                } else {
                    StreamItem::Stderr(line)
                };
                if tx.send(item).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = tx.send(StreamItem::Eof);
}

fn configure_command(command: &mut Command, cancel_stdin: bool) {
    command
        .stdin(if cancel_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Run a command, forwarding stdout lines to `on_line` on the caller's thread.
///
/// Cancellation terminates the child after a short grace period when
/// `cancel_stdin` is true (used by `paperforge-trans --cancel-stdin`).
pub(crate) fn run_process(
    command: &mut Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    cancel_stdin: bool,
    envs: &[(String, String)],
    on_line: &mut dyn FnMut(&str),
) -> Result<ProcessOutput, SdkError> {
    for (key, value) in envs {
        command.env(key, value);
    }
    configure_command(command, cancel_stdin);

    if cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Ok(ProcessOutput {
            cancelled: true,
            ..ProcessOutput::default()
        });
    }

    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SdkError::not_installed(format!("tool executable not found: {program}"))
        } else {
            SdkError::Io(error)
        }
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut stdin: Option<ChildStdin> = child.stdin.take();
    let (tx, rx) = mpsc::channel::<StreamItem>();
    let tx_stdout = tx.clone();
    let stdout_thread = thread::spawn(move || {
        if let Some(stdout) = stdout {
            read_stream(stdout, true, tx_stdout);
        } else {
            let _ = tx_stdout.send(StreamItem::Eof);
        }
    });
    let tx_stderr = tx;
    let stderr_thread = thread::spawn(move || {
        if let Some(stderr) = stderr {
            read_stream(stderr, false, tx_stderr);
        } else {
            let _ = tx_stderr.send(StreamItem::Eof);
        }
    });

    let started = Instant::now();
    let effective_timeout = timeout.unwrap_or(DEFAULT_TIMEOUT);
    let mut cancelled = false;
    let mut timed_out = false;
    let mut cancel_deadline: Option<Instant> = None;
    let mut stderr_tail: VecDeque<String> = VecDeque::with_capacity(200);
    let mut eof_count = 0usize;

    loop {
        if !cancelled
            && cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            cancelled = true;
            if cancel_stdin {
                if let Some(mut handle) = stdin.take() {
                    let _ = handle.write_all(b"cancel\n");
                    let _ = handle.flush();
                }
                cancel_deadline = Some(Instant::now() + Duration::from_secs(3));
            } else {
                let _ = child.kill();
            }
        }
        if !cancelled && !timed_out && started.elapsed() >= effective_timeout {
            timed_out = true;
            let _ = child.kill();
        }
        if let Some(deadline) = cancel_deadline {
            if Instant::now() >= deadline {
                let _ = child.kill();
                cancel_deadline = None;
            }
        }
        if eof_count >= 2 {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(StreamItem::Stdout(line)) => on_line(&line),
            Ok(StreamItem::Stderr(line)) => {
                if stderr_tail.len() == 200 {
                    stderr_tail.pop_front();
                }
                stderr_tail.push_back(line);
            }
            Ok(StreamItem::Eof) => eof_count += 1,
            Err(RecvTimeoutError::Timeout) => {
                if let Ok(Some(_)) = child.try_wait() {
                    // Wait for reader threads to deliver EOF; the loop will break after both.
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    if cancelled || timed_out {
        let _ = child.kill();
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= effective_timeout {
                    timed_out = true;
                    let _ = child.kill();
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(SdkError::Io(error)),
        }
    };

    let _ = stdout_thread.join();
    let _ = stderr_thread.join();

    Ok(ProcessOutput {
        returncode: status.and_then(|status| status.code()),
        stderr: stderr_tail.into_iter().collect::<Vec<_>>().join("\n"),
        cancelled,
        timed_out,
    })
}

/// Convenience wrapper collecting stdout lines into a single string.
pub(crate) fn run_capture(
    command: &mut Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    envs: &[(String, String)],
) -> Result<(ProcessOutput, String), SdkError> {
    let mut lines = Vec::new();
    let mut on_line = |line: &str| lines.push(line.to_string());
    let output = run_process(command, cancel, timeout, false, envs, &mut on_line)?;
    Ok((output, lines.join("\n")))
}
