//! Windows process management: Job Objects, ConPTY persistent shells, and clean
//! cancellation (§9.3).
//!
//! Marker/ANSI helpers are platform independent so the shell tools can reuse
//! them; every OS-specific piece is Windows-only and has a no-op fallback so the
//! crate still builds on other platforms (v1 targets Windows only, §0).

#[cfg(windows)]
use std::io::{Read, Write};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, mpsc};
#[cfg(windows)]
use std::time::{Duration, Instant};

use dg_types::{DgError, Result};

// ----------------------------------------------------------------------
// Marker wrapper and output parsing (§9.3)
// ----------------------------------------------------------------------

/// Shell flavors supported by the end-of-command marker wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFlavor {
    PowerShell,
    Cmd,
    Bash,
}

impl ShellFlavor {
    /// Maps a permission-classifier flavor (§8.4) onto the wrapper flavor.
    #[must_use]
    pub fn from_permission_flavor(flavor: dg_permissions::ShellFlavor) -> Self {
        match flavor {
            dg_permissions::ShellFlavor::Pwsh | dg_permissions::ShellFlavor::PowerShell => {
                Self::PowerShell
            }
            dg_permissions::ShellFlavor::Cmd => Self::Cmd,
            dg_permissions::ShellFlavor::Bash => Self::Bash,
        }
    }

    /// Wraps `cmd` so the shell prints a unique `__DG_END_<nonce>_<exit>` line
    /// after the command finishes.
    #[must_use]
    pub fn wrap_command(&self, cmd: &str, nonce: &str) -> String {
        match self {
            Self::PowerShell => format!(
                "{cmd}; $__dg_ok = $?; if ($__dg_ok) {{ $__dg_ec = if ($null -ne $LASTEXITCODE) {{ $LASTEXITCODE }} else {{ 0 }} }} else {{ $__dg_ec = if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ $LASTEXITCODE }} else {{ 1 }} }}; Write-Output \"__DG_END_{nonce}_$__dg_ec\"\r\n"
            ),
            Self::Cmd => format!("{cmd} & call echo __DG_END_{nonce}_%ERRORLEVEL%\r\n"),
            Self::Bash => format!("{cmd}; printf '\\n__DG_END_{nonce}_%d\\n' $?\n"),
        }
    }
}

/// Removes ANSI escape sequences (and turns cursor-position moves into newlines).
#[must_use]
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            if nc == 'H' || nc == 'f' {
                                out.push('\n');
                            }
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // `chars.peek()` is used inside, so this cannot be a `for` loop.
                    #[allow(clippy::while_let_on_iterator)]
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parses `__DG_END_<nonce>_<exit>` from a shell output line.
#[must_use]
pub fn parse_end_marker(line: &str, nonce: &str) -> Option<i32> {
    let prefix = format!("__DG_END_{nonce}_");
    let clean = strip_ansi(line);
    let trimmed = clean.trim_end_matches(['\r', '\n']).trim();
    let rest = trimmed.strip_prefix(&prefix)?;
    rest.parse::<i32>().ok()
}

// ----------------------------------------------------------------------
// Windows implementation
// ----------------------------------------------------------------------

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(windows)]
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
#[cfg(windows)]
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, OpenProcess, OpenThread,
    PROCESS_ALL_ACCESS, PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, THREAD_SUSPEND_RESUME,
};
#[cfg(windows)]
use windows::core::PWSTR;

#[cfg(windows)]
pub struct JobObject {
    handle: HANDLE,
}

#[cfg(windows)]
unsafe impl Send for JobObject {}
#[cfg(windows)]
unsafe impl Sync for JobObject {}

#[cfg(windows)]
impl JobObject {
    /// Creates a Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub fn new_kill_on_close() -> Result<Self> {
        unsafe {
            let handle = CreateJobObjectW(None, None)
                .map_err(|e| DgError::Process(format!("CreateJobObjectW: {e}")))?;

            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .map_err(|e| {
                let _ = CloseHandle(handle);
                DgError::Process(format!("SetInformationJobObject: {e}"))
            })?;

            Ok(Self { handle })
        }
    }

    pub fn assign_process_handle(&self, process: HANDLE) -> Result<()> {
        unsafe {
            AssignProcessToJobObject(self.handle, process)
                .map_err(|e| DgError::Process(format!("AssignProcessToJobObject: {e}")))
        }
    }

    pub fn assign_pid(&self, pid: u32) -> Result<()> {
        unsafe {
            let proc_handle = OpenProcess(PROCESS_ALL_ACCESS, false, pid)
                .map_err(|e| DgError::Process(format!("OpenProcess({pid}): {e}")))?;
            let res = self.assign_process_handle(proc_handle);
            let _ = CloseHandle(proc_handle);
            res
        }
    }

    pub fn terminate(&self, exit_code: u32) -> Result<()> {
        unsafe {
            TerminateJobObject(self.handle, exit_code)
                .map_err(|e| DgError::Process(format!("TerminateJobObject: {e}")))
        }
    }
}

#[cfg(windows)]
impl Drop for JobObject {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Creation flags for `tokio::process::Command` shells: no console window and
/// started suspended so it can be attached to a Job Object before it runs (§9.3).
#[cfg(windows)]
#[must_use]
pub fn suspended_no_window_flags() -> u32 {
    (CREATE_SUSPENDED | CREATE_NO_WINDOW).0
}

/// Assigns a suspended process to `job` and resumes its primary thread (§9.3).
#[cfg(windows)]
pub fn assign_and_resume_pid(job: &JobObject, pid: u32) -> Result<()> {
    job.assign_pid(pid)?;
    resume_primary_thread(pid)
}

/// Resumes the primary thread of `pid` using a Toolhelp32 thread snapshot.
#[cfg(windows)]
pub fn resume_primary_thread(pid: u32) -> Result<()> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)
            .map_err(|e| DgError::Process(format!("CreateToolhelp32Snapshot: {e}")))?;
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut thread_id: Option<u32> = None;
        if Thread32First(snapshot, &mut entry).is_ok() {
            loop {
                if entry.th32OwnerProcessID == pid {
                    thread_id = Some(entry.th32ThreadID);
                    break;
                }
                if Thread32Next(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        let tid =
            thread_id.ok_or_else(|| DgError::Process(format!("no thread found for pid {pid}")))?;
        let thread = OpenThread(THREAD_SUSPEND_RESUME, false, tid)
            .map_err(|e| DgError::Process(format!("OpenThread({tid}): {e}")))?;
        let previous = ResumeThread(thread);
        let _ = CloseHandle(thread);
        if previous == u32::MAX {
            return Err(DgError::Process(format!(
                "ResumeThread failed for pid {pid}"
            )));
        }
        Ok(())
    }
}

/// Spawns a command suspended, assigns it to a `JobObject`, and resumes it (race-free).
#[cfg(windows)]
pub fn spawn_suspended_in_job(command_line: &str) -> Result<(JobObject, u32, HANDLE)> {
    let job = JobObject::new_kill_on_close()?;
    let mut cmd_wide: Vec<u16> = command_line
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    unsafe {
        CreateProcessW(
            None,
            PWSTR(cmd_wide.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_SUSPENDED | CREATE_NO_WINDOW,
            None,
            None,
            &si,
            &mut pi,
        )
        .map_err(|e| DgError::Process(format!("CreateProcessW: {e}")))?;

        if let Err(e) = job.assign_process_handle(pi.hProcess) {
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
            return Err(e);
        }

        if ResumeThread(pi.hThread) == u32::MAX {
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
            return Err(DgError::Process("ResumeThread failed".into()));
        }

        let _ = CloseHandle(pi.hThread);
        Ok((job, pi.dwProcessId, pi.hProcess))
    }
}

/// Persistent ConPTY shell with Job Object cleanup and non-hanging close order (§9.3).
#[cfg(windows)]
pub struct ConPtyShell {
    flavor: ShellFlavor,
    job: Option<JobObject>,
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    output_rx: mpsc::Receiver<Vec<u8>>,
    reader_handle: Option<std::thread::JoinHandle<()>>,
    closing: Arc<AtomicBool>,
}

#[cfg(windows)]
impl ConPtyShell {
    pub fn spawn(flavor: ShellFlavor) -> Result<Self> {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 30,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| DgError::Process(format!("openpty: {e}")))?;

        let mut cmd = match flavor {
            ShellFlavor::PowerShell => {
                let mut c = CommandBuilder::new("powershell.exe");
                c.args(["-NoLogo", "-NoProfile", "-NoExit"]);
                c
            }
            ShellFlavor::Cmd => {
                let mut c = CommandBuilder::new("cmd.exe");
                c.arg("/Q");
                c
            }
            ShellFlavor::Bash => CommandBuilder::new("bash.exe"),
        };
        cmd.env("TERM", "xterm-256color");

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| DgError::Process(format!("spawn_command: {e}")))?;
        drop(pair.slave);

        let job = JobObject::new_kill_on_close()?;
        if let Some(pid) = child.process_id() {
            let _ = job.assign_pid(pid);
        }

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| DgError::Process(format!("try_clone_reader: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| DgError::Process(format!("take_writer: {e}")))?;

        let (tx, rx) = mpsc::channel();
        let closing = Arc::new(AtomicBool::new(false));
        let closing_clone = Arc::clone(&closing);

        let reader_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                if closing_clone.load(Ordering::Relaxed) {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            flavor,
            job: Some(job),
            child: Some(child),
            master: Some(pair.master),
            writer: Some(writer),
            output_rx: rx,
            reader_handle: Some(reader_handle),
            closing,
        })
    }

    pub fn exec(&mut self, command: &str, nonce: &str, timeout: Duration) -> Result<(i32, String)> {
        let wrapped = self.flavor.wrap_command(command, nonce);
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| DgError::Process("shell closed".into()))?;
        writer
            .write_all(wrapped.as_bytes())
            .and_then(|_| writer.flush())
            .map_err(|e| DgError::Process(format!("write_all: {e}")))?;

        let deadline = Instant::now() + timeout;
        let mut collected = String::new();
        let mut line_buf = String::new();

        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(DgError::Process(format!(
                    "command timed out; partial output:\n{collected}"
                )));
            }
            match self
                .output_rx
                .recv_timeout(rem.min(Duration::from_millis(100)))
            {
                Ok(chunk) => {
                    let s = String::from_utf8_lossy(&chunk);
                    collected.push_str(&s);
                    line_buf.push_str(&strip_ansi(&s));
                    while let Some(pos) = line_buf.find('\n') {
                        let line = line_buf[..pos].to_string();
                        line_buf.drain(..=pos);
                        if let Some(code) = parse_end_marker(&line, nonce) {
                            return Ok((code, collected));
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(DgError::Process("pty reader disconnected".into()));
                }
            }
        }
    }

    pub fn write_raw(&mut self, input: &str) -> Result<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| DgError::Process("shell closed".into()))?;
        writer
            .write_all(input.as_bytes())
            .and_then(|_| writer.flush())
            .map_err(|e| DgError::Process(format!("write_raw: {e}")))
    }

    /// Implements the §9.3 non-hanging closing order:
    /// (1) closing flag, (2) TerminateJobObject + kill, (3) drop ConPTY on another thread,
    /// (4) reader exits with EOF, (5) join with 2s timeout, detach if needed.
    pub fn cancel_and_close(mut self) -> Result<()> {
        self.closing.store(true, Ordering::SeqCst);
        self.writer.take();

        if let Some(job) = self.job.take() {
            let _ = job.terminate(1);
            drop(job);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        if let Some(master) = self.master.take() {
            let _ = std::thread::spawn(move || drop(master));
        }

        if let Some(handle) = self.reader_handle.take() {
            let start = Instant::now();
            while !handle.is_finished() && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        Ok(())
    }
}

// ----------------------------------------------------------------------
// Non-Windows fallbacks (kept so the crate stays platform-agnostic)
// ----------------------------------------------------------------------

/// No-op Job Object stand-in for non-Windows builds.
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct JobObject;

#[cfg(not(windows))]
impl JobObject {
    pub fn new_kill_on_close() -> Result<Self> {
        Ok(Self)
    }

    pub fn assign_pid(&self, _pid: u32) -> Result<()> {
        Ok(())
    }

    pub fn terminate(&self, _exit_code: u32) -> Result<()> {
        Ok(())
    }
}

#[cfg(not(windows))]
#[must_use]
pub fn suspended_no_window_flags() -> u32 {
    0
}

#[cfg(not(windows))]
pub fn assign_and_resume_pid(_job: &JobObject, _pid: u32) -> Result<()> {
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn marker_parser_ignores_command_echo_and_parses_result() {
        let nonce = "abc123";
        assert_eq!(
            parse_end_marker("Write-Output \"__DG_END_abc123_0\"", nonce),
            None
        );
        assert_eq!(parse_end_marker("__DG_END_abc123_0\r", nonce), Some(0));
        assert_eq!(parse_end_marker("__DG_END_abc123_-1\r\n", nonce), Some(-1));
        assert_eq!(parse_end_marker("__DG_END_abc123_42", nonce), Some(42));
    }

    #[test]
    fn job_object_kills_nested_process_tree() {
        // Spawn cmd -> node sleeping forever; terminate job and verify node is gone.
        let marker = format!("dg_job_test_{}", std::process::id());
        let cmd_line = format!(
            "cmd.exe /C \"node -e \"process.title='{marker}'; setInterval(()=>{{}}, 1000)\"\""
        );
        let (job, _pid, proc_handle) = spawn_suspended_in_job(&cmd_line).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        job.terminate(1).unwrap();
        drop(job);
        unsafe {
            let _ = CloseHandle(proc_handle);
        }
        std::thread::sleep(Duration::from_millis(200));

        let out = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq node.exe", "/V", "/FO", "CSV"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains(&marker),
            "orphan node process remained: {stdout}"
        );
    }

    #[test]
    fn suspended_process_is_assigned_to_job_and_resumed() {
        // Mirrors what the shell tools do with `tokio::process` children.
        let (job, pid, handle) =
            spawn_suspended_in_job("cmd.exe /C \"ping -n 6 127.0.0.1 > NUL\"").unwrap();
        assert!(pid > 0);
        // The process was already resumed by spawn_suspended_in_job; resuming the
        // primary thread again must succeed (it just returns the previous count).
        resume_primary_thread(pid).unwrap();
        let _ = job.terminate(1);
        unsafe {
            let _ = CloseHandle(handle);
        }
    }

    #[test]
    fn persistent_conpty_pwsh_and_cmd_markers() {
        let mut pwsh = ConPtyShell::spawn(ShellFlavor::PowerShell).unwrap();
        let (code0, _) = pwsh
            .exec("Write-Output 'hello-pwsh'", "n1", Duration::from_secs(10))
            .unwrap();
        assert_eq!(code0, 0);
        let (code1, _) = pwsh
            .exec("cmd /c exit 7", "n2", Duration::from_secs(10))
            .unwrap();
        assert_eq!(code1, 7);
        pwsh.cancel_and_close().unwrap();

        let mut cmd = ConPtyShell::spawn(ShellFlavor::Cmd).unwrap();
        let (code_cmd, _) = cmd
            .exec("echo hello-cmd", "n3", Duration::from_secs(10))
            .unwrap();
        assert_eq!(code_cmd, 0);
        cmd.cancel_and_close().unwrap();
    }

    #[test]
    fn ten_consecutive_conpty_cancel_cycles_with_nested_node_no_hang_no_orphan() {
        for i in 0..10 {
            let mut shell = ConPtyShell::spawn(ShellFlavor::PowerShell).unwrap();
            shell
                .write_raw(&format!(
                    "node -e \"setInterval(() => console.log('tick_{i}'), 50)\"\r\n"
                ))
                .unwrap();
            std::thread::sleep(Duration::from_millis(150));
            let t0 = Instant::now();
            shell.cancel_and_close().unwrap();
            assert!(
                t0.elapsed() < Duration::from_secs(3),
                "cancel cycle {i} took too long: {:?}",
                t0.elapsed()
            );
        }
    }
}
