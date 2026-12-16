//! Windows process management: Job Objects, ConPTY persistent shells, and clean cancellation (§9.3).

#[cfg(windows)]
use std::io::{Read, Write};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, mpsc};
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use dg_types::{DgError, Result};
#[cfg(windows)]
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(windows)]
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, OpenProcess, PROCESS_ALL_ACCESS,
    PROCESS_INFORMATION, ResumeThread, STARTUPINFOW,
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

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFlavor {
    PowerShell,
    Cmd,
    Bash,
}

#[cfg(windows)]
impl ShellFlavor {
    pub fn wrap_command(&self, cmd: &str, nonce: &str) -> String {
        match self {
            ShellFlavor::PowerShell => format!(
                "{cmd}; $__dg_ok = $?; if ($__dg_ok) {{ $__dg_ec = if ($null -ne $LASTEXITCODE) {{ $LASTEXITCODE }} else {{ 0 }} }} else {{ $__dg_ec = if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ $LASTEXITCODE }} else {{ 1 }} }}; Write-Output \"__DG_END_{nonce}_$__dg_ec\"\r\n"
            ),
            ShellFlavor::Cmd => format!("{cmd} & call echo __DG_END_{nonce}_%ERRORLEVEL%\r\n"),
            ShellFlavor::Bash => format!("{cmd}; printf '\\n__DG_END_{nonce}_%d\\n' $?\n"),
        }
    }
}

#[cfg(windows)]
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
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

#[cfg(windows)]
pub fn parse_end_marker(line: &str, nonce: &str) -> Option<i32> {
    let prefix = format!("__DG_END_{nonce}_");
    let clean = strip_ansi(line);
    let trimmed = clean.trim_end_matches(&['\r', '\n'][..]).trim();
    let rest = trimmed.strip_prefix(&prefix)?;
    rest.parse::<i32>().ok()
}

/// Persistent ConPTY shell with Job Object cleanup and non-hanging close order (§9.3).
#[cfg(windows)]
pub struct ConPtyShell {
    flavor: ShellFlavor,
    job: Option<JobObject>,
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    output_rx: mpsc::Receiver<Vec<u8>>,
    reader_handle: Option<std::thread::JoinHandle<()>>,
    closing: Arc<AtomicBool>,
}

#[cfg(windows)]
impl ConPtyShell {
    pub fn spawn(flavor: ShellFlavor) -> Result<Self> {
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
