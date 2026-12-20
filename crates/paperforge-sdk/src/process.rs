//! Subprocess runner with streaming stdout, bounded stderr tail, timeout,
//! scoped env/cwd, and cross-platform process-tree cancellation.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::error::SdkError;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const STDERR_TAIL_LINES: usize = 200;
const MAX_STDERR_LINE_BYTES: usize = 8192;
const POST_EXIT_DRAIN_QUIET: Duration = Duration::from_millis(500);
const POST_KILL_WAIT: Duration = Duration::from_secs(2);

/// A tool executable plus optional leading arguments, environment overrides,
/// and working directory (useful for `python -m`, managed venvs, or test doubles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub current_dir: Option<PathBuf>,
}

impl ToolCommand {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            envs: Vec::new(),
            current_dir: None,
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

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    pub fn with_envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.envs
            .extend(envs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    pub fn with_current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(dir.into());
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

    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        for (key, value) in &self.envs {
            command.env(key, value);
        }
        if let Some(dir) = self.current_dir.as_deref() {
            command.current_dir(dir);
        }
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
    Eof { is_stdout: bool },
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn push_stderr_line(stderr_tail: &mut VecDeque<String>, line: String) {
    if stderr_tail.len() == STDERR_TAIL_LINES {
        stderr_tail.pop_front();
    }
    stderr_tail.push_back(truncate_utf8_bytes(&line, MAX_STDERR_LINE_BYTES));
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
    let _ = tx.send(StreamItem::Eof { is_stdout });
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
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(job_attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *const c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    pub(super) struct ProcessTreeGuard {
        handle: *mut c_void,
    }

    impl ProcessTreeGuard {
        pub(super) fn attach(child: &Child) -> Self {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if job.is_null() {
                    return Self {
                        handle: std::ptr::null_mut(),
                    };
                }
                let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok == 0 {
                    let _ = CloseHandle(job);
                    return Self {
                        handle: std::ptr::null_mut(),
                    };
                }
                let assigned = AssignProcessToJobObject(job, child.as_raw_handle());
                if assigned == 0 {
                    let _ = CloseHandle(job);
                    return Self {
                        handle: std::ptr::null_mut(),
                    };
                }
                Self { handle: job }
            }
        }

        pub(super) fn terminate(&mut self, child: &mut Child) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = TerminateJobObject(self.handle, 1);
                }
            }
            let _ = child.kill();
        }
    }

    impl Drop for ProcessTreeGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(unix)]
mod unix_group {
    use std::process::Child;

    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    const SIGKILL: i32 = 9;

    pub(super) struct ProcessTreeGuard {
        pgid: i32,
    }

    impl ProcessTreeGuard {
        pub(super) fn attach(child: &Child) -> Self {
            Self {
                pgid: child.id() as i32,
            }
        }

        pub(super) fn terminate(&mut self, child: &mut Child) {
            if self.pgid > 0 {
                unsafe {
                    let _ = kill(-self.pgid, SIGKILL);
                }
            }
            let _ = child.kill();
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod fallback_group {
    use std::process::Child;

    pub(super) struct ProcessTreeGuard;

    impl ProcessTreeGuard {
        pub(super) fn attach(_child: &Child) -> Self {
            Self
        }

        pub(super) fn terminate(&mut self, child: &mut Child) {
            let _ = child.kill();
        }
    }
}

#[cfg(not(any(windows, unix)))]
use fallback_group::ProcessTreeGuard;
#[cfg(unix)]
use unix_group::ProcessTreeGuard;
#[cfg(windows)]
use win_job::ProcessTreeGuard;

/// Run a command, forwarding stdout lines to `on_line` on the caller's thread.
///
/// Cancellation terminates the child process tree after a short grace period when
/// `cancel_stdin` is true (used by `paperforge-trans`/`ocr`/`fetch --cancel-stdin`).
pub fn run_process(
    command: &mut Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    cancel_stdin: bool,
    envs: &[(String, String)],
    on_line: &mut dyn FnMut(&str),
) -> Result<ProcessOutput, SdkError> {
    run_process_in_dir(command, cancel, timeout, cancel_stdin, envs, None, on_line)
}

/// Like [`run_process`], with an optional working-directory override.
pub fn run_process_in_dir(
    command: &mut Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    cancel_stdin: bool,
    envs: &[(String, String)],
    cwd: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
) -> Result<ProcessOutput, SdkError> {
    let mut ignore_stderr = |_line: &str| {};
    run_process_with_stderr_in_dir(
        command,
        cancel,
        timeout,
        cancel_stdin,
        envs,
        cwd,
        on_line,
        &mut ignore_stderr,
    )
}

/// Like [`run_process_in_dir`], additionally invoking `on_stderr` for each
/// stderr line as it arrives (while still retaining the bounded stderr tail).
#[allow(clippy::too_many_arguments)]
pub fn run_process_with_stderr_in_dir(
    command: &mut Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    cancel_stdin: bool,
    envs: &[(String, String)],
    cwd: Option<&Path>,
    on_line: &mut dyn FnMut(&str),
    on_stderr: &mut dyn FnMut(&str),
) -> Result<ProcessOutput, SdkError> {
    for (key, value) in envs {
        command.env(key, value);
    }
    if let Some(dir) = cwd {
        command.current_dir(dir);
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
    let mut tree_guard = ProcessTreeGuard::attach(&child);

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut stdin: Option<ChildStdin> = child.stdin.take();
    let (tx, rx) = mpsc::channel::<StreamItem>();
    let tx_stdout = tx.clone();
    let stdout_thread = thread::spawn(move || {
        if let Some(stdout) = stdout {
            read_stream(stdout, true, tx_stdout);
        } else {
            let _ = tx_stdout.send(StreamItem::Eof { is_stdout: true });
        }
    });
    let tx_stderr = tx;
    let stderr_thread = thread::spawn(move || {
        if let Some(stderr) = stderr {
            read_stream(stderr, false, tx_stderr);
        } else {
            let _ = tx_stderr.send(StreamItem::Eof { is_stdout: false });
        }
    });

    let started = Instant::now();
    let effective_timeout = timeout.unwrap_or(DEFAULT_TIMEOUT);
    let mut cancelled = false;
    let mut timed_out = false;
    let mut cancel_deadline: Option<Instant> = None;
    let mut post_exit_deadline: Option<Instant> = None;
    let mut stderr_tail: VecDeque<String> = VecDeque::with_capacity(STDERR_TAIL_LINES);
    let mut stdout_eof = false;
    let mut stderr_eof = false;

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
                tree_guard.terminate(&mut child);
            }
        }
        if !cancelled && !timed_out && started.elapsed() >= effective_timeout {
            timed_out = true;
            tree_guard.terminate(&mut child);
        }
        if let Some(deadline) = cancel_deadline {
            if Instant::now() >= deadline {
                tree_guard.terminate(&mut child);
                cancel_deadline = None;
            }
        }
        if stdout_eof && stderr_eof {
            break;
        }
        if let Some(deadline) = post_exit_deadline {
            if Instant::now() >= deadline {
                break;
            }
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(StreamItem::Stdout(line)) => {
                on_line(&line);
                if post_exit_deadline.is_some() {
                    post_exit_deadline = Some(Instant::now() + POST_EXIT_DRAIN_QUIET);
                }
            }
            Ok(StreamItem::Stderr(line)) => {
                on_stderr(&line);
                push_stderr_line(&mut stderr_tail, line);
                if post_exit_deadline.is_some() {
                    post_exit_deadline = Some(Instant::now() + POST_EXIT_DRAIN_QUIET);
                }
            }
            Ok(StreamItem::Eof { is_stdout }) => {
                if is_stdout {
                    stdout_eof = true;
                } else {
                    stderr_eof = true;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if post_exit_deadline.is_none() {
                    if let Ok(Some(_)) = child.try_wait() {
                        // Drain queued stdout/stderr lines until both EOFs arrive or the
                        // pipes stay quiet for POST_EXIT_DRAIN_QUIET (guards against
                        // grandchildren keeping pipes open after the child exits).
                        post_exit_deadline = Some(Instant::now() + POST_EXIT_DRAIN_QUIET);
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    drop(stdin);
    drop(rx);

    let mut reap_deadline = if cancelled || timed_out {
        tree_guard.terminate(&mut child);
        Some(Instant::now() + POST_KILL_WAIT)
    } else {
        None
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if !cancelled && !timed_out && started.elapsed() >= effective_timeout {
                    timed_out = true;
                    tree_guard.terminate(&mut child);
                    reap_deadline = Some(Instant::now() + POST_KILL_WAIT);
                }
                if let Some(deadline) = reap_deadline {
                    if Instant::now() >= deadline {
                        tree_guard.terminate(&mut child);
                        break None;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(SdkError::Io(error)),
        }
    };

    if stdout_eof {
        let _ = stdout_thread.join();
    }
    if stderr_eof {
        let _ = stderr_thread.join();
    }

    Ok(ProcessOutput {
        returncode: status.and_then(|status| status.code()),
        stderr: stderr_tail.into_iter().collect::<Vec<_>>().join("\n"),
        cancelled,
        timed_out,
    })
}

/// Convenience wrapper collecting stdout lines into a single string.
pub fn run_capture(
    command: &mut Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    envs: &[(String, String)],
) -> Result<(ProcessOutput, String), SdkError> {
    run_capture_in_dir(command, cancel, timeout, envs, None)
}

/// Like [`run_capture`], with an optional working-directory override.
pub fn run_capture_in_dir(
    command: &mut Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    envs: &[(String, String)],
    cwd: Option<&Path>,
) -> Result<(ProcessOutput, String), SdkError> {
    let mut lines = Vec::new();
    let mut on_line = |line: &str| lines.push(line.to_string());
    let output = run_process_in_dir(command, cancel, timeout, false, envs, cwd, &mut on_line)?;
    Ok((output, lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_utf8_bytes_preserves_char_boundaries() {
        let short = "hello";
        assert_eq!(truncate_utf8_bytes(short, MAX_STDERR_LINE_BYTES), short);

        // Each '中' is 3 bytes in UTF-8. 2731 * 3 = 8193 bytes (> 8192).
        let multibyte = "中".repeat(2731);
        assert_eq!(multibyte.len(), 8193);
        let truncated = truncate_utf8_bytes(&multibyte, MAX_STDERR_LINE_BYTES);
        assert!(truncated.len() <= MAX_STDERR_LINE_BYTES);
        assert_eq!(truncated.len(), 8190);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
    }

    #[test]
    fn stderr_ring_buffer_caps_lines_and_line_bytes() {
        let mut tail = VecDeque::new();
        for idx in 0..(STDERR_TAIL_LINES + 5) {
            let line = format!("{idx:03}:{}", "é".repeat(5000));
            push_stderr_line(&mut tail, line);
        }
        assert_eq!(tail.len(), STDERR_TAIL_LINES);
        assert!(tail.front().unwrap().starts_with("005:"));
        assert!(tail.back().unwrap().starts_with("204:"));
        for line in &tail {
            assert!(line.len() <= MAX_STDERR_LINE_BYTES);
        }
    }

    fn python_bin() -> Option<String> {
        for candidate in ["python", "python3", "py"] {
            if let Ok(output) = Command::new(candidate).arg("--version").output() {
                if output.status.success() {
                    return Some(candidate.to_string());
                }
            }
        }
        None
    }

    #[test]
    fn fast_exit_never_loses_final_stdout_line() {
        let Some(python) = python_bin() else {
            eprintln!("python not available; skipping fast-exit drain test");
            return;
        };
        for _ in 0..5 {
            let mut cmd = Command::new(&python);
            cmd.arg("-c").arg(
                "import sys; [sys.stdout.write(f'line-{i}\\n') for i in range(50)]; sys.stdout.write('FINAL_LINE\\n'); sys.stdout.flush()",
            );
            let mut lines = Vec::new();
            let output = run_process(
                &mut cmd,
                None,
                Some(Duration::from_secs(10)),
                false,
                &[],
                &mut |line| lines.push(line.to_string()),
            )
            .unwrap();
            assert_eq!(output.returncode, Some(0));
            assert_eq!(lines.len(), 51);
            assert_eq!(lines.last().map(String::as_str), Some("FINAL_LINE"));
        }
    }

    #[test]
    fn grandchild_holding_pipes_does_not_hang() {
        let Some(python) = python_bin() else {
            eprintln!("python not available; skipping grandchild pipe test");
            return;
        };
        let mut cmd = Command::new(&python);
        cmd.arg("-c").arg(
            "import subprocess, sys; subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(10)'], close_fds=False); print('parent-done', flush=True)",
        );
        let started = Instant::now();
        let mut lines = Vec::new();
        let output = run_process(
            &mut cmd,
            None,
            Some(Duration::from_secs(8)),
            false,
            &[],
            &mut |line| lines.push(line.to_string()),
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(output.returncode, Some(0));
        assert!(lines.contains(&"parent-done".to_string()));
        assert!(
            elapsed < Duration::from_secs(5),
            "run_process hung on grandchild pipe for {elapsed:?}"
        );
    }

    fn is_pid_alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
            const STILL_ACTIVE: u32 = 259;

            #[link(name = "kernel32")]
            extern "system" {
                fn OpenProcess(
                    desired_access: u32,
                    inherit_handle: i32,
                    process_id: u32,
                ) -> *mut c_void;
                fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
                fn CloseHandle(object: *mut c_void) -> i32;
            }

            unsafe {
                let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if handle.is_null() {
                    return false;
                }
                let mut exit_code: u32 = 0;
                let ok = GetExitCodeProcess(handle, &mut exit_code as *mut u32);
                let _ = CloseHandle(handle);
                ok != 0 && exit_code == STILL_ACTIVE
            }
        }
        #[cfg(unix)]
        {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            unsafe { kill(pid as i32, 0) == 0 }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = pid;
            false
        }
    }

    fn wait_pid_dead(pid: u32, max_wait: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < max_wait {
            if !is_pid_alive(pid) {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        !is_pid_alive(pid)
    }

    #[test]
    fn process_tree_kill_on_cancel_terminates_grandchild_without_hanging() {
        let Some(python) = python_bin() else {
            eprintln!("python not available; skipping cancel process-tree test");
            return;
        };
        let mut cmd = Command::new(&python);
        cmd.arg("-c").arg(
            "import subprocess, sys, time; \
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], close_fds=False); \
             print(f'GRANDCHILD_PID:{p.pid}', flush=True); \
             time.sleep(30)",
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let mut grandchild_pid: Option<u32> = None;
        let started = Instant::now();
        let output = run_process(
            &mut cmd,
            Some(cancel),
            Some(Duration::from_secs(10)),
            false,
            &[],
            &mut |line| {
                if let Some(rest) = line.strip_prefix("GRANDCHILD_PID:") {
                    if let Ok(pid) = rest.trim().parse::<u32>() {
                        grandchild_pid = Some(pid);
                        flag.store(true, Ordering::Relaxed);
                    }
                }
            },
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(output.cancelled, "expected cancelled output: {output:?}");
        assert!(
            elapsed < Duration::from_secs(5),
            "process-tree cancel took too long: {elapsed:?}"
        );
        let pid = grandchild_pid.expect("parent should have printed grandchild PID");
        assert!(
            wait_pid_dead(pid, Duration::from_secs(3)),
            "grandchild process {pid} survived parent tree cancellation"
        );
    }

    #[test]
    fn process_tree_kill_on_timeout_terminates_grandchild_without_hanging() {
        let Some(python) = python_bin() else {
            eprintln!("python not available; skipping timeout process-tree test");
            return;
        };
        let mut cmd = Command::new(&python);
        cmd.arg("-c").arg(
            "import subprocess, sys, time; \
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], close_fds=False); \
             print(f'GRANDCHILD_PID:{p.pid}', flush=True); \
             time.sleep(30)",
        );
        let mut grandchild_pid: Option<u32> = None;
        let started = Instant::now();
        let output = run_process(
            &mut cmd,
            None,
            Some(Duration::from_millis(800)),
            false,
            &[],
            &mut |line| {
                if let Some(rest) = line.strip_prefix("GRANDCHILD_PID:") {
                    if let Ok(pid) = rest.trim().parse::<u32>() {
                        grandchild_pid = Some(pid);
                    }
                }
            },
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(output.timed_out, "expected timed_out output: {output:?}");
        assert!(
            elapsed < Duration::from_secs(5),
            "process-tree timeout took too long: {elapsed:?}"
        );
        if let Some(pid) = grandchild_pid {
            assert!(
                wait_pid_dead(pid, Duration::from_secs(3)),
                "grandchild process {pid} survived parent tree timeout"
            );
        }
    }
}
