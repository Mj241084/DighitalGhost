//! Terminal and process tools: `shell_run`, `shell_start`, `shell_exec`,
//! `shell_output`, `shell_write`, `shell_wait`, `shell_kill`, `shell_list` (§9).
//!
//! Every shell of a session is owned by [`ShellManager`]: its process tree lives
//! in a Windows Job Object (`KILL_ON_JOB_CLOSE`, §9.3), its output is kept in a
//! bounded ring buffer plus a capped log file under `DG_HOME/shells/<session>/`
//! (§4.1), and its lifecycle is reported through `ShellStarted` /
//! `ShellOutputDelta` / `ShellExited` events (§9.4).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dg_permissions::{
    ShellContext, ShellVerdict, classify_shell, git_hardening_env, repo_has_filters, resolve_path,
};
use dg_store::{ShellRow, Store};
use dg_types::{
    Concurrency, EventKind, EventSink, PermissionCategory, PermissionNeed, RunId, SessionId,
    ShellId, ToolSpec, TurnId, now_ms,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use crate::win_proc::{
    JobObject, ShellFlavor as WrapperFlavor, assign_and_resume_pid, parse_end_marker,
    resume_primary_thread, strip_ansi, suspended_no_window_flags,
};
use crate::{
    Tool, ToolCtx, ToolOutput, ToolSettings, arg_bool, arg_opt_str, arg_str, arg_u64,
    object_schema, spec,
};

// ----------------------------------------------------------------------
// Small value types
// ----------------------------------------------------------------------

/// Shell kinds (§9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Oneshot,
    Background,
    Persistent,
}

impl ShellKind {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Oneshot => "oneshot",
            Self::Background => "background",
            Self::Persistent => "persistent",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "oneshot" => Some(Self::Oneshot),
            "background" => Some(Self::Background),
            "persistent" => Some(Self::Persistent),
            _ => None,
        }
    }
}

/// Live status of a shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellStatus {
    Running,
    Exited,
    WaitingInput,
    Lost,
}

impl ShellStatus {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::WaitingInput => "waiting_input",
            Self::Lost => "lost",
        }
    }
}

/// Public shell summary used by `shell_list` and `CoreHandle::shell_list`.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellInfo {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub command: String,
    pub cwd: String,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
}

struct Ring {
    buf: VecDeque<u8>,
    cap: usize,
    total: u64,
}

impl Ring {
    fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            cap: cap.max(1024),
            total: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        for b in bytes {
            if self.buf.len() >= self.cap {
                self.buf.pop_front();
            }
            self.buf.push_back(*b);
        }
    }

    fn cursor(&self) -> u64 {
        self.total
    }

    fn text(&self) -> String {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Returns the bytes written after `cursor` plus the number of bytes that
    /// were dropped from the ring buffer before the readable window.
    fn slice_from(&self, cursor: u64) -> (String, u64) {
        let start_total = self.total.saturating_sub(self.buf.len() as u64);
        let dropped = start_total.saturating_sub(cursor);
        let skip = usize::try_from(cursor.saturating_sub(start_total)).unwrap_or(usize::MAX);
        let buf_len = self.buf.len();
        if skip >= buf_len {
            return (String::new(), dropped);
        }
        let bytes: Vec<u8> = self.buf.iter().skip(skip).copied().collect();
        (String::from_utf8_lossy(&bytes).into_owned(), dropped)
    }
}

struct LogSink {
    file: Option<std::fs::File>,
    written: u64,
    cap: u64,
    truncated: bool,
}

impl LogSink {
    fn open(path: &Path, cap: u64) -> Self {
        let file = if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        } else {
            None
        };
        Self {
            file,
            written: 0,
            cap,
            truncated: false,
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if self.truncated || self.written >= self.cap {
            self.truncated = true;
            return;
        }
        use std::io::Write as _;
        if file.write_all(bytes).is_err() {
            self.file = None;
            return;
        }
        self.written += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if self.written >= self.cap {
            self.truncated = true;
        }
    }
}

struct OutState {
    status: ShellStatus,
    exit_code: Option<i32>,
    exit_reason: String,
    delta: String,
    last_output: Instant,
    started: Instant,
}

/// Shared output/status state of one shell.
struct ShellOut {
    ring: Mutex<Ring>,
    log: Mutex<LogSink>,
    state: Mutex<OutState>,
}

impl ShellOut {
    fn new(ring_kb: usize, log_path: &Path, log_cap_mb: u64) -> Self {
        Self {
            ring: Mutex::new(Ring::new(ring_kb.saturating_mul(1024))),
            log: Mutex::new(LogSink::open(
                log_path,
                log_cap_mb.saturating_mul(1024 * 1024),
            )),
            state: Mutex::new(OutState {
                status: ShellStatus::Running,
                exit_code: None,
                exit_reason: String::new(),
                delta: String::new(),
                last_output: Instant::now(),
                started: Instant::now(),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, OutState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(&self, bytes: &[u8]) {
        {
            let mut ring = self
                .ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ring.push(bytes);
        }
        {
            let mut log = self
                .log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            log.write(bytes);
        }
        let mut state = self.lock_state();
        // Keep the ephemeral delta buffer bounded; the reader drops the rest.
        if state.delta.len() < 64 * 1024 {
            state.delta.push_str(&String::from_utf8_lossy(bytes));
        }
        state.last_output = Instant::now();
    }

    fn take_delta(&self) -> String {
        let mut state = self.lock_state();
        std::mem::take(&mut state.delta)
    }

    fn status(&self) -> ShellStatus {
        self.lock_state().status
    }

    fn exit_code(&self) -> Option<i32> {
        self.lock_state().exit_code
    }

    fn mark_exited(&self, code: Option<i32>, reason: &str) {
        let mut state = self.lock_state();
        if state.status == ShellStatus::Exited {
            return;
        }
        state.status = ShellStatus::Exited;
        state.exit_code = code;
        state.exit_reason = reason.to_owned();
    }

    fn elapsed(&self) -> Duration {
        self.lock_state().started.elapsed()
    }

    fn cursor(&self) -> u64 {
        self.ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cursor()
    }

    fn full_text(&self) -> String {
        self.ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .text()
    }

    fn since(&self, cursor: u64) -> (String, u64) {
        self.ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .slice_from(cursor)
    }

    /// Test hook: age the last-output timestamp to simulate an idle shell.
    #[cfg(test)]
    fn force_idle(&self, seconds: u64) {
        let mut state = self.lock_state();
        state.last_output = Instant::now() - Duration::from_secs(seconds);
    }

    /// True when the shell has been silent long enough that its last line looks
    /// like an interactive prompt (§9.3).
    fn waiting_for_input(&self, idle_s: u64) -> bool {
        let state = self.lock_state();
        if state.status != ShellStatus::Running {
            return false;
        }
        if state.last_output.elapsed() < Duration::from_secs(idle_s.max(1)) {
            return false;
        }
        let text = self.full_text();
        let last = text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        if last.is_empty() {
            return false;
        }
        let lower = last.to_ascii_lowercase();
        last.ends_with(':')
            || last.ends_with('?')
            || last.ends_with('>')
            || lower.contains("[y/n]")
            || lower.contains("(y/n)")
            || lower.contains("password")
            || lower.contains("press any key")
            || lower.contains("continue?")
    }
}

// ----------------------------------------------------------------------
// Persistent (ConPTY) driver
// ----------------------------------------------------------------------

enum PtyCmd {
    Exec {
        command: String,
        nonce: String,
        timeout: Duration,
        reply: oneshot::Sender<Result<i32, String>>,
    },
    Write {
        text: String,
    },
    Shutdown,
}

struct PtyDriver {
    tx: std::sync::mpsc::Sender<PtyCmd>,
    job: Mutex<Option<JobObject>>,
    master: Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>,
    closing: Arc<std::sync::atomic::AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// PID of the interactive shell process.
    pid: Option<u32>,
}

impl PtyDriver {
    #[cfg(windows)]
    fn spawn(
        exe: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        wrapper: WrapperFlavor,
        out: Arc<ShellOut>,
    ) -> Result<Self, String> {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 40,
                cols: 160,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty: {e}"))?;

        let mut builder = CommandBuilder::new(exe);
        for a in args {
            builder.arg(a);
        }
        builder.cwd(cwd);
        for (k, v) in env {
            builder.env(k, v);
        }
        builder.env("TERM", "xterm-256color");

        let child = pair
            .slave
            .spawn_command(builder)
            .map_err(|e| format!("spawn_command: {e}"))?;
        drop(pair.slave);

        let job =
            JobObject::new_kill_on_close().map_err(|e| format!("job object for {exe}: {e}"))?;
        let pid = child.process_id();
        if let Some(pid) = pid {
            let _ = job.assign_pid(pid);
        }

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("try_clone_reader: {e}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("take_writer: {e}"))?;

        let (tx_chunk, rx_chunk) = std::sync::mpsc::channel::<Vec<u8>>();
        let closing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closing_reader = Arc::clone(&closing);
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = [0u8; 4096];
            loop {
                if closing_reader.load(Ordering::Relaxed) {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx_chunk.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let (tx, rx) = std::sync::mpsc::channel::<PtyCmd>();
        let out_for_thread = Arc::clone(&out);
        let closing_thread = Arc::clone(&closing);
        let thread = std::thread::Builder::new()
            .name("dg-pty-driver".to_owned())
            .spawn(move || {
                pty_driver_loop(
                    &mut writer,
                    &rx_chunk,
                    &rx,
                    &out_for_thread,
                    &closing_thread,
                    child,
                    wrapper,
                );
            })
            .map_err(|e| format!("spawn pty driver thread: {e}"))?;

        Ok(Self {
            tx,
            job: Mutex::new(Some(job)),
            master: Mutex::new(Some(pair.master)),
            closing,
            thread: Mutex::new(Some(thread)),
            pid,
        })
    }

    #[cfg(not(windows))]
    fn spawn(
        _exe: &str,
        _args: &[String],
        _cwd: &Path,
        _env: &[(String, String)],
        _wrapper: WrapperFlavor,
        _out: Arc<ShellOut>,
    ) -> Result<Self, String> {
        Err("persistent shells need Windows ConPTY support".to_owned())
    }

    async fn exec(&self, command: String, nonce: String, timeout: Duration) -> Result<i32, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(PtyCmd::Exec {
                command,
                nonce,
                timeout,
                reply: tx,
            })
            .map_err(|_| "shell is closed".to_owned())?;
        match tokio::time::timeout(timeout + Duration::from_secs(5), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("shell driver stopped".to_owned()),
            Err(_) => Ok(i32::MIN), // caller treats this as "still running"
        }
    }

    fn write_raw(&self, text: String) -> Result<(), String> {
        self.tx
            .send(PtyCmd::Write { text })
            .map_err(|_| "shell is closed".to_owned())
    }

    fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(job) = self
            .job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = job.terminate(1);
            drop(job);
        }
        let _ = self.tx.send(PtyCmd::Shutdown);
        // Close ConPTY from another thread so the reader unblocks (§9.3).
        if let Some(master) = self
            .master
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = std::thread::spawn(move || drop(master));
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let start = Instant::now();
            while !handle.is_finished() && start.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

/// One command in flight on a persistent shell: marker nonce, reply channel, deadline.
type PendingExec = (String, oneshot::Sender<Result<i32, String>>, Instant);

#[allow(clippy::too_many_arguments)]
#[cfg(windows)]
fn pty_driver_loop(
    writer: &mut Box<dyn std::io::Write + Send>,
    rx_chunk: &std::sync::mpsc::Receiver<Vec<u8>>,
    rx_cmd: &std::sync::mpsc::Receiver<PtyCmd>,
    out: &Arc<ShellOut>,
    closing: &Arc<std::sync::atomic::AtomicBool>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    wrapper: WrapperFlavor,
) {
    use std::io::Write as _;

    let mut pending: Option<PendingExec> = None;
    let mut line_buf = String::new();
    let mut ticker = Instant::now();

    loop {
        match rx_cmd.recv_timeout(Duration::from_millis(15)) {
            Ok(PtyCmd::Exec {
                command,
                nonce,
                timeout,
                reply,
            }) => {
                let wrapped = wrapper.wrap_command(&command, &nonce);
                if writer
                    .write_all(wrapped.as_bytes())
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    let _ = reply.send(Err("could not write to the shell".to_owned()));
                } else {
                    pending = Some((nonce, reply, Instant::now() + timeout));
                }
            }
            Ok(PtyCmd::Write { text }) => {
                let _ = writer
                    .write_all(text.as_bytes())
                    .and_then(|_| writer.flush());
            }
            Ok(PtyCmd::Shutdown) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }

        let mut got_output = false;
        while let Ok(chunk) = rx_chunk.try_recv() {
            out.push(&chunk);
            line_buf.push_str(&strip_ansi(&String::from_utf8_lossy(&chunk)));
            got_output = true;
            if line_buf.len() > 512 * 1024 {
                line_buf.clear();
            }
        }
        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf.drain(..=pos).collect::<String>();
            let matched = match &pending {
                Some((nonce, _, _)) => parse_end_marker(line.as_str(), nonce),
                None => None,
            };
            if let Some(code) = matched
                && let Some((_, reply, _)) = pending.take()
            {
                let _ = reply.send(Ok(code));
                break;
            }
        }

        let timed_out = matches!(&pending, Some((_, _, deadline)) if Instant::now() >= *deadline);
        if timed_out && let Some((_, reply, _)) = pending.take() {
            let _ = reply.send(Err("timeout".to_owned()));
        }

        // Natural exit of the persistent shell itself.
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = i32::try_from(status.exit_code()).ok();
                out.mark_exited(code, "shell exited");
                break;
            }
            Ok(None) => {}
            Err(_) => {
                out.mark_exited(None, "shell wait failed");
                break;
            }
        }

        if closing.load(Ordering::Relaxed) && !got_output {
            out.mark_exited(None, "closed");
            break;
        }

        if ticker.elapsed() >= Duration::from_millis(5) {
            ticker = Instant::now();
        }
    }

    if let Some((_, reply, _)) = pending.take() {
        let _ = reply.send(Err("shell closed".to_owned()));
    }
    out.mark_exited(out.exit_code(), "closed");
    let _ = child.kill();
    let _ = child.wait();
}

// ----------------------------------------------------------------------
// Shell entries and manager
// ----------------------------------------------------------------------

/// Handles of a pipe-based (`oneshot`/`background`) shell.
struct ProcHandles {
    job: Mutex<Option<JobObject>>,
    child: AsyncMutex<Option<Child>>,
    stdin: AsyncMutex<Option<ChildStdin>>,
}

enum Backend {
    /// Boxed: `Child`/`ChildStdin` make the pipe handles much larger than a pointer.
    Proc(Box<ProcHandles>),
    /// Boxed: the ConPTY driver is much larger than the pipe handles.
    Pty(Box<PtyDriver>),
}

struct ShellEntry {
    id: ShellId,
    kind: Mutex<ShellKind>,
    command: Mutex<String>,
    cwd: PathBuf,
    pid: Option<u32>,
    out: Arc<ShellOut>,
    backend: Backend,
    /// Appended after every `shell_exec` marker so nonces stay unique.
    counter: AtomicU64,
}

impl ShellEntry {
    fn status(&self) -> ShellStatus {
        self.out.status()
    }

    fn kind(&self) -> ShellKind {
        *self
            .kind
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_kind(&self, kind: ShellKind) {
        *self
            .kind
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = kind;
    }

    fn command(&self) -> String {
        self.command
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn is_live(&self) -> bool {
        matches!(
            self.status(),
            ShellStatus::Running | ShellStatus::WaitingInput
        )
    }

    fn next_nonce(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{n}{}", dg_types::new_short_id())
    }

    async fn wait_exit(&self, timeout: Duration) -> Option<Option<i32>> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.status() == ShellStatus::Exited {
                return Some(self.out.exit_code());
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn write_input(&self, text: &str) -> Result<(), String> {
        match &self.backend {
            Backend::Proc(handles) => {
                let mut guard = handles.stdin.lock().await;
                let Some(stdin) = guard.as_mut() else {
                    return Err("this shell has no stdin".to_owned());
                };
                stdin
                    .write_all(text.as_bytes())
                    .await
                    .map_err(|e| format!("stdin write failed: {e}"))?;
                stdin
                    .flush()
                    .await
                    .map_err(|e| format!("stdin flush failed: {e}"))
            }
            Backend::Pty(driver) => driver.write_raw(text.to_owned()),
        }
    }

    async fn kill(&self) {
        match &self.backend {
            Backend::Proc(handles) => {
                let job = handles
                    .job
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(job) = job {
                    let _ = job.terminate(1);
                    drop(job); // KILL_ON_JOB_CLOSE kills anything still alive
                } else if let Ok(mut guard) = handles.child.try_lock()
                    && let Some(child) = guard.as_mut()
                {
                    let _ = child.start_kill();
                }
            }
            Backend::Pty(driver) => driver.close(),
        }
    }

    fn info(&self) -> ShellInfo {
        ShellInfo {
            id: self.id.as_str().to_owned(),
            kind: self.kind().as_str().to_owned(),
            status: self.status().as_str().to_owned(),
            command: self.command(),
            cwd: self.cwd.display().to_string(),
            pid: self.pid,
            exit_code: self.out.exit_code(),
            elapsed_ms: u64::try_from(self.out.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }
}

/// Everything a spawned task needs to keep reporting after the tool call ends.
#[derive(Clone)]
struct ShellScope {
    session: SessionId,
    run: Option<RunId>,
    turn: Option<TurnId>,
    store: Store,
    events: Arc<dyn EventSink>,
    line_max: usize,
}

impl ShellScope {
    fn from_ctx(ctx: &ToolCtx) -> Self {
        Self {
            session: ctx.session_id.clone(),
            run: Some(ctx.run_id.clone()),
            turn: Some(ctx.turn_id.clone()),
            store: ctx.store.clone(),
            events: Arc::clone(&ctx.events),
            line_max: ctx.settings.shell_line_max_chars,
        }
    }

    fn emit(&self, kind: EventKind) {
        self.events
            .emit(&self.session, self.run.as_ref(), self.turn.as_ref(), kind);
    }
}

/// Owns every shell of one session (§9.1–§9.3).
pub struct ShellManager {
    session_id: SessionId,
    shells: AsyncMutex<Vec<Arc<ShellEntry>>>,
}

impl ShellManager {
    /// Creates a manager for one session.
    #[must_use]
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            shells: AsyncMutex::new(Vec::new()),
        }
    }

    /// Session this manager belongs to.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    async fn all(&self) -> Vec<Arc<ShellEntry>> {
        self.shells.lock().await.clone()
    }

    async fn get(&self, id: &ShellId) -> Option<Arc<ShellEntry>> {
        self.shells
            .lock()
            .await
            .iter()
            .find(|e| &e.id == id)
            .cloned()
    }

    /// Live shells and live persistent shells of this session (§9.3 caps).
    async fn live_counts(&self, exclude: Option<&ShellId>) -> (usize, usize) {
        let mut live = 0;
        let mut persistent = 0;
        for entry in self.shells.lock().await.iter() {
            if !entry.is_live() || exclude.is_some_and(|id| &entry.id == id) {
                continue;
            }
            live += 1;
            if entry.kind() == ShellKind::Persistent {
                persistent += 1;
            }
        }
        (live, persistent)
    }

    /// Suggests a close match for an unknown shell id (§5.5).
    async fn suggest(&self, given: &str) -> Option<String> {
        self.shells
            .lock()
            .await
            .iter()
            .map(|e| e.id.as_str().to_owned())
            .find(|id| edit_distance_at_most_one(id, given))
    }

    /// Shell summaries (live first, then recent), used by `shell_list`.
    pub async fn list(&self) -> Vec<ShellInfo> {
        self.all().await.iter().map(|e| e.info()).collect()
    }

    /// Tail of a shell's output, used by `CoreHandle::shell_tail`.
    pub async fn tail(&self, id: &ShellId, lines: u32, line_max: usize) -> Option<String> {
        let entry = self.get(id).await?;
        Some(
            process_output(&entry.out.full_text(), line_max)
                .lines()
                .rev()
                .take(lines as usize)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// Kills a shell of this session, used by `CoreHandle::shell_kill`.
    pub async fn kill(&self, id: &ShellId) -> bool {
        let Some(entry) = self.get(id).await else {
            return false;
        };
        entry.kill().await;
        true
    }

    async fn insert(&self, entry: Arc<ShellEntry>) {
        self.shells.lock().await.push(entry);
    }

    async fn take_entry(
        &self,
        _ctx: &ToolCtx,
        input: &Value,
        tool: &str,
    ) -> Result<Arc<ShellEntry>, ToolOutput> {
        let raw = arg_str(input, "id")?;
        let id = ShellId::new(raw);
        if let Some(entry) = self.get(&id).await {
            return Ok(entry);
        }
        let hint = match self.suggest(raw).await {
            Some(candidate) => format!(" Unknown id `{raw}`; did you mean `{candidate}`?"),
            None => format!(" Unknown id `{raw}`; call {tool} to list shells."),
        };
        Err(ToolOutput::error("unknown_shell", hint))
    }

    /// Spawns an `oneshot`/`background` shell over pipes (§9.3).
    async fn spawn_proc(
        &self,
        ctx: &ToolCtx,
        command: &str,
        cwd: &Path,
        kind: ShellKind,
    ) -> Result<Arc<ShellEntry>, ToolOutput> {
        let settings = &ctx.settings;
        let (live, _) = self.live_counts(None).await;
        if live >= settings.shell_max_live {
            return Err(ToolOutput::error(
                "too_many_shells",
                format!(
                    "{} shells are already live (limit {}). Call shell_kill on an old shell, or shell_wait for one to finish.",
                    live, settings.shell_max_live
                ),
            ));
        }

        // Read-only git invocations are rewritten with hardened argv (§8.4).
        let rewritten = if is_readonly_git(command, ctx) {
            dg_permissions::rewrite_readonly_git(command, ctx.shell_flavor)
        } else {
            None
        };
        let invocation = rewritten.as_deref().unwrap_or(command);

        let (program, args) = shell_invocation(
            ctx.shell_flavor,
            invocation,
            settings.shell_path.as_deref(),
            settings.shell_profile,
            false,
        );
        let entry_id = ShellId::new(format!("sh_{}", dg_types::new_short_id()));
        let log_path = ctx
            .store
            .dg_home()
            .join("shells")
            .join(ctx.session_id.as_str())
            .join(format!("{}.log", entry_id.as_str()));
        let out = Arc::new(ShellOut::new(
            settings.shell_ring_buffer_kb,
            &log_path,
            settings.shell_log_cap_mb,
        ));

        let mut attempts = vec![program.clone()];
        if matches!(
            ctx.shell_flavor,
            dg_permissions::ShellFlavor::Pwsh | dg_permissions::ShellFlavor::PowerShell
        ) && program.to_ascii_lowercase().contains("pwsh")
        {
            attempts.push("powershell.exe".to_owned());
        }

        let mut spawned: Option<Child> = None;
        let mut last_error = String::new();
        for exe in attempts {
            let mut cmd = Command::new(&exe);
            cmd.args(&args);
            cmd.current_dir(cwd);
            cmd.stdin(std::process::Stdio::piped());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            cmd.kill_on_drop(false);
            apply_child_env(&mut cmd, settings, is_readonly_git(command, ctx));
            #[cfg(windows)]
            cmd.creation_flags(suspended_no_window_flags());
            match cmd.spawn() {
                Ok(child) => {
                    spawned = Some(child);
                    break;
                }
                Err(e) => last_error = format!("could not start {exe}: {e}"),
            }
        }
        let mut child = match spawned {
            Some(child) => child,
            None => {
                return Err(ToolOutput::error(
                    "spawn_failed",
                    format!("{last_error}. Check `shell.path` and the shell installation."),
                ));
            }
        };

        let job = JobObject::new_kill_on_close()
            .map_err(|e| ToolOutput::error("spawn_failed", format!("job object failed: {e}.")))?;
        let pid = child.id();
        if let Some(pid) = pid {
            attach_suspended(&job, pid, &mut child);
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();

        let entry = Arc::new(ShellEntry {
            id: entry_id.clone(),
            kind: Mutex::new(kind),
            command: Mutex::new(command.to_owned()),
            cwd: cwd.to_path_buf(),
            pid,
            out: Arc::clone(&out),
            backend: Backend::Proc(Box::new(ProcHandles {
                job: Mutex::new(Some(job)),
                child: AsyncMutex::new(Some(child)),
                stdin: AsyncMutex::new(stdin),
            })),
            counter: AtomicU64::new(0),
        });

        let scope = ShellScope::from_ctx(ctx);
        if let Some(stdout) = stdout {
            tokio::spawn(read_pipe(Arc::clone(&entry), stdout, scope.line_max));
        }
        if let Some(stderr) = stderr {
            tokio::spawn(read_pipe(Arc::clone(&entry), stderr, scope.line_max));
        }
        tokio::spawn(publish_deltas(Arc::clone(&entry), scope.clone()));
        tokio::spawn(monitor_proc(Arc::clone(&entry), scope.clone(), kind));

        self.insert(Arc::clone(&entry)).await;
        store_insert_shell(
            &scope,
            &entry,
            kind.as_str(),
            cwd,
            ctx.shell_flavor.as_str(),
        )
        .await;
        scope.emit(EventKind::ShellStarted {
            shell_id: entry.id.clone(),
            shell_kind: kind.as_str().to_owned(),
            command: command.to_owned(),
            cwd: cwd.display().to_string(),
        });
        Ok(entry)
    }

    /// Spawns a `persistent` ConPTY shell (§9.3).
    async fn spawn_persistent(
        &self,
        ctx: &ToolCtx,
        command: Option<&str>,
        cwd: &Path,
    ) -> Result<Arc<ShellEntry>, ToolOutput> {
        let settings = &ctx.settings;
        let (live, persistent) = self.live_counts(None).await;
        if live >= settings.shell_max_live || persistent >= settings.shell_max_persistent {
            return Err(ToolOutput::error(
                "too_many_shells",
                format!(
                    "{live} shells live (limit {}) and {persistent} persistent (limit {}). Call shell_kill on an old shell first.",
                    settings.shell_max_live, settings.shell_max_persistent
                ),
            ));
        }

        let (program, args) = shell_invocation(
            ctx.shell_flavor,
            "",
            settings.shell_path.as_deref(),
            settings.shell_profile,
            true,
        );
        let entry_id = ShellId::new(format!("sh_{}", dg_types::new_short_id()));
        let log_path = ctx
            .store
            .dg_home()
            .join("shells")
            .join(ctx.session_id.as_str())
            .join(format!("{}.log", entry_id.as_str()));
        let out = Arc::new(ShellOut::new(
            settings.shell_ring_buffer_kb,
            &log_path,
            settings.shell_log_cap_mb,
        ));
        let env = child_env(settings, true);
        let wrapper = WrapperFlavor::from_permission_flavor(ctx.shell_flavor);

        let mut driver = PtyDriver::spawn(&program, &args, cwd, &env, wrapper, Arc::clone(&out));
        if driver.is_err()
            && matches!(
                ctx.shell_flavor,
                dg_permissions::ShellFlavor::Pwsh | dg_permissions::ShellFlavor::PowerShell
            )
        {
            driver = PtyDriver::spawn(
                "powershell.exe",
                &args,
                cwd,
                &env,
                wrapper,
                Arc::clone(&out),
            );
        }
        let driver = match driver {
            Ok(driver) => driver,
            Err(e) => {
                return Err(ToolOutput::error(
                    "spawn_failed",
                    format!("{e}. Check `shell.path` and the shell installation."),
                ));
            }
        };
        let pid = driver.pid;

        let entry = Arc::new(ShellEntry {
            id: entry_id.clone(),
            kind: Mutex::new(ShellKind::Persistent),
            command: Mutex::new(command.unwrap_or("").to_owned()),
            cwd: cwd.to_path_buf(),
            pid,
            out: Arc::clone(&out),
            backend: Backend::Pty(Box::new(driver)),
            counter: AtomicU64::new(0),
        });

        let scope = ShellScope::from_ctx(ctx);
        tokio::spawn(publish_deltas(Arc::clone(&entry), scope.clone()));
        tokio::spawn(monitor_status(Arc::clone(&entry), scope.clone()));

        self.insert(Arc::clone(&entry)).await;
        store_insert_shell(
            &scope,
            &entry,
            ShellKind::Persistent.as_str(),
            cwd,
            ctx.shell_flavor.as_str(),
        )
        .await;
        scope.emit(EventKind::ShellStarted {
            shell_id: entry.id.clone(),
            shell_kind: ShellKind::Persistent.as_str().to_owned(),
            command: command.unwrap_or("").to_owned(),
            cwd: cwd.display().to_string(),
        });
        Ok(entry)
    }
}

fn edit_distance_at_most_one(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0usize, 0usize, 0u32);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Greater => i += 1,
            std::cmp::Ordering::Less => j += 1,
        }
    }
    edits + u32::from(i < a.len() || j < b.len()) <= 1
}

// ----------------------------------------------------------------------
// Output processing (§9.2)
// ----------------------------------------------------------------------

fn truncate_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        return line.to_owned();
    }
    let cut: String = line.chars().take(max_chars).collect();
    format!("{cut} … [line truncated]")
}

/// ANSI stripping, CRLF normalization, `\r` progress collapsing, and per-line
/// truncation (§9.2).
fn process_output(raw: &str, line_max: usize) -> String {
    let stripped = strip_ansi(raw);
    let normalized = stripped.replace("\r\n", "\n");
    let mut out = String::with_capacity(normalized.len());
    for (i, line) in normalized.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let last = line.rsplit('\r').next().unwrap_or(line);
        out.push_str(&truncate_line(last, line_max));
    }
    out.trim_end_matches('\n').to_owned()
}

fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        let secs = d.as_secs();
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

// ----------------------------------------------------------------------
// Env and shell invocation
// ----------------------------------------------------------------------

/// Extra environment for every shell: `DIGITALGHOST=1`, `shell.env`, and — for
/// read-only git invocations — the hardening variables (§9.1, §8.4). Never
/// contains API keys, and every `DG_*` variable is dropped.
fn child_env(settings: &ToolSettings, git_hardening: bool) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    if git_hardening {
        for (k, v) in git_hardening_env() {
            env.push((k.to_owned(), v.to_owned()));
        }
    }
    env.push(("DIGITALGHOST".to_owned(), "1".to_owned()));
    for (k, v) in &settings.shell_env {
        env.push((k.clone(), v.clone()));
    }
    env
}

fn apply_child_env(cmd: &mut Command, settings: &ToolSettings, git_hardening: bool) {
    cmd.env_clear();
    for (k, v) in std::env::vars() {
        if k.starts_with("DG_") {
            continue;
        }
        cmd.env(k, v);
    }
    for (k, v) in child_env(settings, git_hardening) {
        cmd.env(k, v);
    }
}

/// True when the command is a single read-only git invocation, which gets the
/// `-c core.pager=cat …` hardening args and environment (§8.4).
fn is_readonly_git(command: &str, ctx: &ToolCtx) -> bool {
    let trimmed = command.trim();
    if !(trimmed == "git" || trimmed.starts_with("git ") || trimmed.starts_with("git.exe ")) {
        return false;
    }
    if trimmed.contains(['|', '&', ';', '>', '<', '\n', '`']) {
        return false;
    }
    let shell_ctx = ShellContext {
        flavor: ctx.shell_flavor,
        cwd: &ctx.project_root,
        policy: &ctx.policy,
        project_trusted: ctx.project_trusted,
        repo_has_filters: repo_has_filters(&ctx.project_root),
    };
    classify_shell(trimmed, &shell_ctx).category == PermissionCategory::ShellReadonly
}

/// Program + argv for a shell command (§9.1).
fn shell_invocation(
    flavor: dg_permissions::ShellFlavor,
    command: &str,
    explicit_path: Option<&str>,
    load_profile: bool,
    persistent: bool,
) -> (String, Vec<String>) {
    let mut args: Vec<String> = Vec::new();
    let program = match flavor {
        dg_permissions::ShellFlavor::Pwsh | dg_permissions::ShellFlavor::PowerShell => {
            args.push("-NoLogo".to_owned());
            if !load_profile {
                args.push("-NoProfile".to_owned());
            }
            if persistent {
                args.push("-NoExit".to_owned());
            } else {
                args.push("-NonInteractive".to_owned());
                args.push("-Command".to_owned());
                args.push(command.to_owned());
            }
            explicit_path.map_or_else(|| "pwsh.exe".to_owned(), str::to_owned)
        }
        dg_permissions::ShellFlavor::Cmd => {
            args.push("/Q".to_owned());
            if !persistent {
                args.push("/C".to_owned());
                args.push(command.to_owned());
            }
            explicit_path.map_or_else(|| "cmd.exe".to_owned(), str::to_owned)
        }
        dg_permissions::ShellFlavor::Bash => {
            if !persistent {
                args.push("-c".to_owned());
                args.push(command.to_owned());
            }
            explicit_path.map_or_else(|| "bash.exe".to_owned(), str::to_owned)
        }
    };
    (program, args)
}

// ----------------------------------------------------------------------
// Spawned helper tasks
// ----------------------------------------------------------------------

async fn read_pipe<R: AsyncRead + Unpin>(entry: Arc<ShellEntry>, mut pipe: R, line_max: usize) {
    let _ = line_max;
    let mut buf = vec![0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => entry.out.push(&buf[..n]),
            Err(_) => break,
        }
    }
}

async fn publish_deltas(entry: Arc<ShellEntry>, scope: ShellScope) {
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    loop {
        ticker.tick().await;
        let chunk = entry.out.take_delta();
        if !chunk.is_empty() {
            scope.emit(EventKind::ShellOutputDelta {
                shell_id: entry.id.clone(),
                chunk,
            });
        }
        if entry.status() == ShellStatus::Exited {
            let rest = entry.out.take_delta();
            if rest.is_empty() {
                break;
            }
            scope.emit(EventKind::ShellOutputDelta {
                shell_id: entry.id.clone(),
                chunk: rest,
            });
            break;
        }
    }
}

async fn monitor_proc(entry: Arc<ShellEntry>, scope: ShellScope, kind: ShellKind) {
    loop {
        {
            let mut guard = match &entry.backend {
                Backend::Proc(handles) => handles.child.lock().await,
                Backend::Pty(_) => break,
            };
            let Some(child) = guard.as_mut() else {
                break;
            };
            match tokio::time::timeout(Duration::from_millis(100), child.wait()).await {
                Ok(Ok(status)) => {
                    let code = status.code();
                    drop(guard);
                    entry.out.mark_exited(code, "exited");
                    break;
                }
                Ok(Err(e)) => {
                    drop(guard);
                    entry.out.mark_exited(None, &format!("wait failed: {e}"));
                    break;
                }
                Err(_) => {}
            }
        }
        if entry.status() == ShellStatus::Exited {
            break;
        }
    }
    let exit_code = entry.out.exit_code();
    scope
        .store
        .update_shell_status(&entry.id, "exited", exit_code, Some(now_ms()))
        .await
        .ok();
    scope.emit(EventKind::ShellExited {
        shell_id: entry.id.clone(),
        exit_code,
        reason: if kind == ShellKind::Oneshot {
            "finished".to_owned()
        } else {
            "exited".to_owned()
        },
    });
}

async fn monitor_status(entry: Arc<ShellEntry>, scope: ShellScope) {
    loop {
        if entry.status() == ShellStatus::Exited {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let exit_code = entry.out.exit_code();
    scope
        .store
        .update_shell_status(&entry.id, "exited", exit_code, Some(now_ms()))
        .await
        .ok();
    scope.emit(EventKind::ShellExited {
        shell_id: entry.id.clone(),
        exit_code,
        reason: "closed".to_owned(),
    });
}

async fn store_insert_shell(
    scope: &ShellScope,
    entry: &ShellEntry,
    kind: &str,
    cwd: &Path,
    flavor: &str,
) {
    scope
        .store
        .insert_shell(ShellRow {
            id: entry.id.clone(),
            session_id: scope.session.clone(),
            run_id: scope.run.clone(),
            kind: kind.to_owned(),
            command: Some(entry.command()),
            cwd: Some(cwd.display().to_string()),
            flavor: Some(flavor.to_owned()),
            status: "running".to_owned(),
            exit_code: None,
            pid: entry.pid,
            log_path: Some(
                scope
                    .store
                    .dg_home()
                    .join("shells")
                    .join(scope.session.as_str())
                    .join(format!("{}.log", entry.id.as_str()))
                    .display()
                    .to_string(),
            ),
            started_at: Some(now_ms()),
            ended_at: None,
        })
        .await
        .ok();
}

// ----------------------------------------------------------------------
// Permission helpers
// ----------------------------------------------------------------------

/// Classifies a command plus its working directory (§8.4, §9.1).
fn shell_needs(command: &str, ctx: &ToolCtx, cwd: &Path) -> Vec<PermissionNeed> {
    let shell_ctx = ShellContext {
        flavor: ctx.shell_flavor,
        cwd,
        policy: &ctx.policy,
        project_trusted: ctx.project_trusted,
        repo_has_filters: repo_has_filters(&ctx.project_root),
    };
    let verdict: ShellVerdict = classify_shell(command, &shell_ctx);
    let mut needs = verdict.needs;
    let resolved = resolve_path(&cwd.to_string_lossy(), &ctx.project_root, &ctx.policy);
    if !resolved.in_project && resolved.invalid.is_none() {
        let category = if verdict.category == PermissionCategory::ShellReadonly {
            PermissionCategory::ReadOutside
        } else {
            PermissionCategory::WriteOutside
        };
        needs.push(PermissionNeed::new(
            category,
            format!(
                "run a command outside the project in {}",
                resolved.display.display()
            ),
            resolved.display.display().to_string(),
        ));
    }
    needs
}

fn resolve_cwd(ctx: &ToolCtx, input: &Value) -> Result<PathBuf, ToolOutput> {
    let Some(raw) = arg_opt_str(input, "cwd") else {
        return Ok(ctx.project_root.clone());
    };
    let resolved = resolve_path(raw, &ctx.project_root, &ctx.policy);
    if let Some(invalid) = &resolved.invalid {
        return Err(ToolOutput::error(
            "invalid_cwd",
            format!("{raw}: {invalid}. Use a plain directory path."),
        ));
    }
    if resolved.in_dg_home {
        return Err(ToolOutput::error(
            "forbidden",
            "running commands inside DG_HOME is not allowed. Use a project directory.",
        ));
    }
    if !resolved.display.is_dir() {
        return Err(ToolOutput::error(
            "invalid_cwd",
            format!("{} is not a directory.", resolved.display.display()),
        ));
    }
    Ok(resolved.display.clone())
}

fn clamp_shell_timeout(requested: u64, default: u64, max: u64) -> u64 {
    let value = if requested == 0 { default } else { requested };
    value.clamp(1, max.max(1))
}

fn persistent_need(ctx: &ToolCtx, kind: ShellKind, name: Option<&str>) -> PermissionNeed {
    PermissionNeed::new(
        PermissionCategory::ProcessPersistent,
        format!("start a {} shell", kind.as_str()),
        name.map_or_else(
            || format!("{} shell in {}", kind.as_str(), ctx.project_root.display()),
            |n| format!("{} shell `{n}`", kind.as_str()),
        ),
    )
    .with_risk("the process keeps running after the turn ends")
}

// ----------------------------------------------------------------------
// Tools
// ----------------------------------------------------------------------

fn cwd_text(cwd: &Path) -> String {
    cwd.display().to_string()
}

/// `shell_run` (§9.2).
pub struct ShellRunTool;

#[async_trait]
impl Tool for ShellRunTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_run",
            "Run a command in the foreground and return its output. stdin is a pipe (interactive programs hang until the timeout). On timeout the process is promoted to a background shell by default: use shell_wait, shell_output or shell_kill with the returned id.",
            object_schema(
                json!({
                    "command": {"type": "string", "description": "Command line to run"},
                    "cwd": {"type": "string", "description": "Working directory (default: project root)"},
                    "timeout_s": {"type": "integer", "minimum": 1, "description": "Seconds before promoting/killing (default 180, cap 1800)"},
                    "on_timeout": {"type": "string", "enum": ["promote", "kill"], "description": "What to do on timeout (default: promote)"},
                    "max_output_chars": {"type": "integer", "minimum": 200, "description": "Maximum output characters returned (default 20000)"}
                }),
                &["command"],
            ),
            Concurrency::Serial,
            120,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let Ok(cwd) = resolve_cwd(ctx, input) else {
            return vec![];
        };
        match arg_opt_str(input, "command") {
            Some(command) => shell_needs(command, ctx, &cwd),
            None => vec![],
        }
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let command = match arg_str(&input, "command") {
            Ok(c) => c.to_owned(),
            Err(e) => return e,
        };
        let cwd = match resolve_cwd(&ctx, &input) {
            Ok(cwd) => cwd,
            Err(e) => return e,
        };
        let timeout_s = clamp_shell_timeout(
            arg_u64(&input, "timeout_s", ctx.settings.shell_foreground_timeout_s),
            ctx.settings.shell_foreground_timeout_s,
            ctx.settings.shell_max_timeout_s,
        );
        let on_timeout = arg_opt_str(&input, "on_timeout")
            .unwrap_or(&ctx.settings.shell_on_timeout)
            .to_ascii_lowercase();
        let max_chars = usize::try_from(arg_u64(
            &input,
            "max_output_chars",
            u64::try_from(ctx.settings.shell_max_output_chars).unwrap_or(20_000),
        ))
        .unwrap_or(ctx.settings.shell_max_output_chars)
        .min(ctx.settings.max_result_chars);

        let manager = Arc::clone(&ctx.shell_manager);
        let entry = match manager
            .spawn_proc(&ctx, &command, &cwd, ShellKind::Oneshot)
            .await
        {
            Ok(entry) => entry,
            Err(e) => return e,
        };
        let started = Instant::now();

        let cancel = ctx.cancel.clone();
        let waited = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                // A cancelled turn must not leave a foreground process tree behind (§6.6).
                entry.kill().await;
                return ToolOutput::error(
                    "cancelled",
                    "the command was killed because the turn was cancelled.",
                );
            }
            r = entry.wait_exit(Duration::from_secs(timeout_s)) => r,
        };
        match waited {
            Some(code) => {
                let text =
                    process_output(&entry.out.full_text(), ctx.settings.shell_line_max_chars);
                let text = if text.chars().count() > max_chars {
                    text.chars().take(max_chars).collect::<String>()
                } else {
                    text
                };
                let code_text = code.map_or("unknown".to_owned(), |c| c.to_string());
                let body = format!(
                    "{text}\n[exit_code={code_text} timed_out=false duration={}]",
                    format_duration(started.elapsed())
                );
                ToolOutput::text(body, format!("shell_run exit {code_text}"))
            }
            None if on_timeout == "kill" => {
                entry.kill().await;
                let text =
                    process_output(&entry.out.full_text(), ctx.settings.shell_line_max_chars);
                ToolOutput::error(
                    "timeout",
                    format!(
                        "command did not finish in {timeout_s}s and was killed with its process tree. \
                         Partial output:\n{text}\n[timed_out=true]\n\
                         Start it with shell_start kind=background for long jobs, or raise timeout_s (cap {}).",
                        ctx.settings.shell_max_timeout_s
                    ),
                )
            }
            None => {
                let (live, _) = manager.live_counts(Some(&entry.id)).await;
                if live >= ctx.settings.shell_max_live {
                    entry.kill().await;
                    let text =
                        process_output(&entry.out.full_text(), ctx.settings.shell_line_max_chars);
                    return ToolOutput::error(
                        "too_many_shells",
                        format!(
                            "the command passed {timeout_s}s but no free shell slot is left \
                             ({} live, limit {}), so it was killed. Partial output:\n{text}",
                            live + 1,
                            ctx.settings.shell_max_live
                        ),
                    );
                }
                entry.set_kind(ShellKind::Background);
                ctx.store
                    .update_shell_kind(&entry.id, "background", "running")
                    .await
                    .ok();
                let tail = manager
                    .tail(
                        &entry.id,
                        ctx.settings.shell_promote_tail_lines,
                        ctx.settings.shell_line_max_chars,
                    )
                    .await
                    .unwrap_or_default();
                let body = format!(
                    "{tail}\n[status=running promoted_to_background=true id={} elapsed={}]\n\
                     The command is still running. Use shell_wait(id, timeout_s) to block until it ends, \
                     shell_output(id) to read more output, or shell_kill(id) to stop it.",
                    entry.id.as_str(),
                    format_duration(started.elapsed())
                );
                ToolOutput::text(
                    body,
                    format!("shell_run promoted to background ({})", entry.id.as_str()),
                )
            }
        }
    }
}

/// `shell_start` (§9.2).
pub struct ShellStartTool;

#[async_trait]
impl Tool for ShellStartTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_start",
            "Start a background or persistent shell. background runs a command without blocking and keeps its process tree alive; persistent opens an interactive shell on a ConPTY where cwd and environment persist between shell_exec calls.",
            object_schema(
                json!({
                    "kind": {"type": "string", "enum": ["background", "persistent"]},
                    "command": {"type": "string", "description": "Command to run (required for background, optional initial command for persistent)"},
                    "cwd": {"type": "string", "description": "Working directory (default: project root)"},
                    "name": {"type": "string", "description": "Optional label for the shell"}
                }),
                &["kind"],
            ),
            Concurrency::Serial,
            30,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let Ok(cwd) = resolve_cwd(ctx, input) else {
            return vec![];
        };
        let kind = arg_opt_str(input, "kind")
            .and_then(ShellKind::from_name)
            .unwrap_or(ShellKind::Background);
        let mut needs = vec![persistent_need(ctx, kind, arg_opt_str(input, "name"))];
        if let Some(command) = arg_opt_str(input, "command") {
            needs.extend(shell_needs(command, ctx, &cwd));
        }
        needs
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let kind = match arg_opt_str(&input, "kind").and_then(ShellKind::from_name) {
            Some(kind @ (ShellKind::Background | ShellKind::Persistent)) => kind,
            _ => {
                return ToolOutput::error(
                    "invalid_args",
                    "`kind` must be `background` or `persistent`.",
                );
            }
        };
        let cwd = match resolve_cwd(&ctx, &input) {
            Ok(cwd) => cwd,
            Err(e) => return e,
        };
        let manager = Arc::clone(&ctx.shell_manager);
        let name = arg_opt_str(&input, "name").map(str::to_owned);

        match kind {
            ShellKind::Background => {
                let command = match arg_str(&input, "command") {
                    Ok(c) => c.to_owned(),
                    Err(_) => {
                        return ToolOutput::error(
                            "invalid_args",
                            "`command` is required for `kind=background`.",
                        );
                    }
                };
                match manager
                    .spawn_proc(&ctx, &command, &cwd, ShellKind::Background)
                    .await
                {
                    Ok(entry) => {
                        let pid = entry.pid.map_or("unknown".to_owned(), |p| p.to_string());
                        let mut body = format!(
                            "started {} (background, pid {pid}) in {}\ncommand: {command}",
                            entry.id.as_str(),
                            cwd_text(&cwd)
                        );
                        if let Some(name) = &name {
                            body.push_str(&format!("\nname: {name}"));
                        }
                        ToolOutput::text(
                            body,
                            format!("shell_start background ({})", entry.id.as_str()),
                        )
                    }
                    Err(e) => e,
                }
            }
            ShellKind::Persistent => {
                let initial = arg_opt_str(&input, "command").map(str::to_owned);
                let entry = match manager
                    .spawn_persistent(&ctx, initial.as_deref(), &cwd)
                    .await
                {
                    Ok(entry) => entry,
                    Err(e) => return e,
                };
                let mut body = format!(
                    "started {} (persistent) in {}\ncwd and environment persist; use shell_exec to run commands.",
                    entry.id.as_str(),
                    cwd_text(&cwd)
                );
                if let Some(name) = &name {
                    body.push_str(&format!("\nname: {name}"));
                }
                if let Some(command) = initial {
                    let timeout_s = ctx.settings.shell_foreground_timeout_s;
                    let output = match &entry.backend {
                        Backend::Pty(_) => {
                            let cursor = entry.out.cursor();
                            let nonce = entry.next_nonce();
                            let result = match &entry.backend {
                                Backend::Pty(driver) => {
                                    driver
                                        .exec(
                                            command.clone(),
                                            nonce,
                                            Duration::from_secs(timeout_s),
                                        )
                                        .await
                                }
                                Backend::Proc { .. } => Err("not persistent".to_owned()),
                            };
                            match result {
                                Ok(code) if code != i32::MIN => {
                                    let (text, _) = entry.out.since(cursor);
                                    format!(
                                        "{}\nexit_code: {code}",
                                        process_output(&text, ctx.settings.shell_line_max_chars)
                                    )
                                }
                                Ok(_) => {
                                    "[status=running initial command still running]".to_owned()
                                }
                                Err(e) => format!("[initial command: {e}]"),
                            }
                        }
                        Backend::Proc { .. } => String::new(),
                    };
                    body.push_str(&format!("\ninitial command output:\n{output}"));
                }
                ToolOutput::text(
                    body,
                    format!("shell_start persistent ({})", entry.id.as_str()),
                )
            }
            ShellKind::Oneshot => ToolOutput::error(
                "invalid_args",
                "`kind=oneshot` is only produced by shell_run.",
            ),
        }
    }
}

/// `shell_exec` (§9.2).
pub struct ShellExecTool;

#[async_trait]
impl Tool for ShellExecTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_exec",
            "Run a command inside a persistent shell (shell_start kind=persistent) and wait for it to finish. cwd and environment changes persist between calls. On timeout the shell keeps running: use shell_wait, shell_output or shell_write to intervene.",
            object_schema(
                json!({
                    "id": {"type": "string", "description": "Shell id from shell_start or shell_list (sh_xxxxxx)"},
                    "command": {"type": "string", "description": "Command line to run"},
                    "timeout_s": {"type": "integer", "minimum": 1, "description": "Seconds to wait (default 180, cap 1800)"}
                }),
                &["id", "command"],
            ),
            Concurrency::Serial,
            180,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        match arg_opt_str(input, "command") {
            Some(command) => shell_needs(command, ctx, &ctx.project_root),
            None => vec![],
        }
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let command = match arg_str(&input, "command") {
            Ok(c) => c.to_owned(),
            Err(e) => return e,
        };
        let manager = Arc::clone(&ctx.shell_manager);
        let entry = match manager.take_entry(&ctx, &input, "shell_list").await {
            Ok(entry) => entry,
            Err(e) => return e,
        };
        let driver = match &entry.backend {
            Backend::Pty(driver) => driver,
            Backend::Proc { .. } => {
                return ToolOutput::error(
                    "wrong_kind",
                    format!(
                        "{} is not a persistent shell. Use shell_wait/shell_output for background shells, or start one with shell_start kind=persistent.",
                        entry.id.as_str()
                    ),
                );
            }
        };
        let timeout_s = clamp_shell_timeout(
            arg_u64(&input, "timeout_s", ctx.settings.shell_foreground_timeout_s),
            ctx.settings.shell_foreground_timeout_s,
            ctx.settings.shell_max_timeout_s,
        );
        let cursor = entry.out.cursor();
        let nonce = entry.next_nonce();
        let command = if is_readonly_git(&command, &ctx) {
            match dg_permissions::rewrite_readonly_git(&command, ctx.shell_flavor) {
                Some(rewritten) => rewritten,
                None => command,
            }
        } else {
            command
        };
        let cancel = ctx.cancel.clone();
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = driver.write_raw("\u{3}".to_owned()); // Ctrl-C
                return ToolOutput::error(
                    "cancelled",
                    "interrupted with Ctrl-C; the shell is still alive.",
                );
            }
            r = driver.exec(command.clone(), nonce, Duration::from_secs(timeout_s)) => r,
        };
        let (text, _) = entry.out.since(cursor);
        let text = process_output(&text, ctx.settings.shell_line_max_chars);
        match result {
            Ok(code) if code != i32::MIN => ToolOutput::text(
                format!("{text}\nexit_code: {code}"),
                format!("shell_exec exit {code}"),
            ),
            Ok(_) => ToolOutput::text(
                format!(
                    "{text}\n[status=running id={} after {timeout_s}s: the command continues in the shell. \
                     Use shell_wait(id), shell_output(id), or send Ctrl-C with shell_write to interrupt.]",
                    entry.id.as_str()
                ),
                format!("shell_exec running ({})", entry.id.as_str()),
            ),
            Err(e) => ToolOutput::error("shell_error", format!("{e}. Partial output:\n{text}")),
        }
    }
}

/// `shell_output` (§9.2).
pub struct ShellOutputTool;

#[async_trait]
impl Tool for ShellOutputTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_output",
            "Read the tail of a shell's output, or everything written after a cursor. Returns the status (running, exited, waiting_input) and exit code.",
            object_schema(
                json!({
                    "id": {"type": "string"},
                    "tail_lines": {"type": "integer", "minimum": 1, "description": "Lines from the end (default 50)"},
                    "since_cursor": {"type": "integer", "minimum": 0, "description": "Return output written after this cursor value from an earlier call"}
                }),
                &["id"],
            ),
            Concurrency::Parallel,
            10,
        )
    }

    fn classify(&self, _input: &Value, _ctx: &ToolCtx) -> Vec<PermissionNeed> {
        vec![]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let manager = Arc::clone(&ctx.shell_manager);
        let entry = match manager.take_entry(&ctx, &input, "shell_list").await {
            Ok(entry) => entry,
            Err(e) => return e,
        };
        let line_max = ctx.settings.shell_line_max_chars;
        let (text, dropped) =
            if let Some(cursor) = input.get("since_cursor").and_then(Value::as_u64) {
                let (raw, dropped) = entry.out.since(cursor);
                (process_output(&raw, line_max), dropped)
            } else {
                let lines = u32::try_from(arg_u64(
                    &input,
                    "tail_lines",
                    u64::from(ctx.settings.shell_output_tail_lines),
                ))
                .unwrap_or(ctx.settings.shell_output_tail_lines);
                let raw = entry.out.full_text();
                let processed = process_output(&raw, line_max);
                let tail = processed
                    .lines()
                    .rev()
                    .take(lines as usize)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                (tail, 0)
            };
        let waited = entry
            .out
            .waiting_for_input(ctx.settings.shell_idle_prompt_s);
        let status = if waited {
            "waiting_input"
        } else {
            entry.status().as_str()
        };
        if waited {
            ctx.events.emit(
                &ctx.session_id,
                Some(&ctx.run_id),
                Some(&ctx.turn_id),
                EventKind::Notice {
                    level: "info".to_owned(),
                    text: format!(
                        "shell {} looks like it is waiting for input; answer with shell_write or kill it.",
                        entry.id.as_str()
                    ),
                },
            );
        }
        let cursor = entry.out.cursor();
        let dropped_note = if dropped > 0 {
            format!(
                "\n[{dropped} bytes were dropped from the in-memory buffer; read the log file for the full output]"
            )
        } else {
            String::new()
        };
        let code = entry
            .out
            .exit_code()
            .map_or("null".to_owned(), |c| c.to_string());
        ToolOutput::text(
            format!("{text}{dropped_note}\n[status={status} cursor={cursor} exit_code={code}]"),
            format!("shell_output {status} ({})", entry.id.as_str()),
        )
    }
}

/// `shell_write` (§9.2).
pub struct ShellWriteTool;

#[async_trait]
impl Tool for ShellWriteTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_write",
            "Send input to a shell (answering a prompt). Appends a newline by default.",
            object_schema(
                json!({
                    "id": {"type": "string"},
                    "input": {"type": "string", "description": "Text to send"},
                    "newline": {"type": "boolean", "description": "Append a newline (default true)"}
                }),
                &["id", "input"],
            ),
            Concurrency::Serial,
            10,
        )
    }

    fn classify(&self, _input: &Value, _ctx: &ToolCtx) -> Vec<PermissionNeed> {
        vec![]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let text = match arg_str(&input, "input") {
            Ok(t) => t.to_owned(),
            Err(e) => return e,
        };
        let manager = Arc::clone(&ctx.shell_manager);
        let entry = match manager.take_entry(&ctx, &input, "shell_list").await {
            Ok(entry) => entry,
            Err(e) => return e,
        };
        let mut payload = text;
        if arg_bool(&input, "newline", true) {
            payload.push_str(if ctx.shell_flavor == dg_permissions::ShellFlavor::Bash {
                "\n"
            } else {
                "\r\n"
            });
        }
        match entry.write_input(&payload).await {
            Ok(()) => ToolOutput::text(
                format!("sent {} bytes to {}", payload.len(), entry.id.as_str()),
                format!("shell_write ({})", entry.id.as_str()),
            ),
            Err(e) => ToolOutput::error("no_stdin", format!("{e}.")),
        }
    }
}

/// `shell_wait` (§9.2).
pub struct ShellWaitTool;

#[async_trait]
impl Tool for ShellWaitTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_wait",
            "Block until a shell exits, until the output matches a regex, or until the timeout. No model tokens are used while waiting. Returns the status and the latest lines.",
            object_schema(
                json!({
                    "id": {"type": "string"},
                    "timeout_s": {"type": "integer", "minimum": 1, "description": "Seconds to block (default 60, cap 1800)"},
                    "until_regex": {"type": "string", "description": "Return early when a new output line matches this regex"}
                }),
                &["id"],
            ),
            Concurrency::Serial,
            60,
        )
    }

    fn classify(&self, _input: &Value, _ctx: &ToolCtx) -> Vec<PermissionNeed> {
        vec![]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let manager = Arc::clone(&ctx.shell_manager);
        let entry = match manager.take_entry(&ctx, &input, "shell_list").await {
            Ok(entry) => entry,
            Err(e) => return e,
        };
        let timeout_s = clamp_shell_timeout(
            arg_u64(&input, "timeout_s", 60),
            60,
            ctx.settings.shell_wait_max_s,
        );
        let regex = match arg_opt_str(&input, "until_regex") {
            Some(pattern) => match regex::Regex::new(pattern) {
                Ok(re) => Some(re),
                Err(e) => {
                    return ToolOutput::error(
                        "invalid_args",
                        format!("`until_regex` is not a valid regular expression: {e}."),
                    );
                }
            },
            None => None,
        };

        let cursor = entry.out.cursor();
        let deadline = Instant::now() + Duration::from_secs(timeout_s);
        let line_max = ctx.settings.shell_line_max_chars;
        let mut outcome = "timeout";
        loop {
            if ctx.cancel.is_cancelled() {
                return ToolOutput::error(
                    "cancelled",
                    "wait cancelled; the shell keeps running (use shell_kill to stop it).",
                );
            }
            if entry.status() == ShellStatus::Exited {
                outcome = "exited";
                break;
            }
            if entry
                .out
                .waiting_for_input(ctx.settings.shell_idle_prompt_s)
            {
                outcome = "waiting_input";
                break;
            }
            if let Some(regex) = &regex {
                let (raw, _) = entry.out.since(cursor);
                let processed = process_output(&raw, line_max);
                if let Some(line) = processed.lines().find(|l| regex.is_match(l)) {
                    let matched = line.to_owned();
                    let text = tail_of(&entry, ctx.settings.shell_output_tail_lines, line_max);
                    return ToolOutput::text(
                        format!(
                            "{text}\n[status=running matched=true line={matched:?} id={}]",
                            entry.id.as_str()
                        ),
                        format!("shell_wait matched ({})", entry.id.as_str()),
                    );
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let text = tail_of(&entry, ctx.settings.shell_output_tail_lines, line_max);
        let code = entry
            .out
            .exit_code()
            .map_or("null".to_owned(), |c| c.to_string());
        ToolOutput::text(
            format!(
                "{text}\n[status={outcome} id={} exit_code={code} waited={}]",
                entry.id.as_str(),
                format_duration(Duration::from_secs(timeout_s).min(entry.out.elapsed()))
            ),
            format!("shell_wait {outcome} ({})", entry.id.as_str()),
        )
    }
}

fn tail_of(entry: &Arc<ShellEntry>, lines: u32, line_max: usize) -> String {
    let processed = process_output(&entry.out.full_text(), line_max);
    processed
        .lines()
        .rev()
        .take(lines as usize)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// `shell_kill` (§9.2).
pub struct ShellKillTool;

#[async_trait]
impl Tool for ShellKillTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_kill",
            "Kill a shell and its whole process tree. Only shells started in this session (never arbitrary PIDs).",
            object_schema(
                json!({
                    "id": {"type": "string"},
                    "force": {"type": "boolean", "description": "Skip graceful shutdown (default false)"}
                }),
                &["id"],
            ),
            Concurrency::Serial,
            10,
        )
    }

    fn classify(&self, _input: &Value, _ctx: &ToolCtx) -> Vec<PermissionNeed> {
        vec![]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let manager = Arc::clone(&ctx.shell_manager);
        let entry = match manager.take_entry(&ctx, &input, "shell_list").await {
            Ok(entry) => entry,
            Err(e) => return e,
        };
        let force = arg_bool(&input, "force", false);
        entry.kill().await;
        let _ = entry
            .wait_exit(Duration::from_secs(if force { 2 } else { 5 }))
            .await;
        entry.out.mark_exited(entry.out.exit_code(), "killed");
        ctx.store
            .update_shell_status(&entry.id, "killed", entry.out.exit_code(), Some(now_ms()))
            .await
            .ok();
        ToolOutput::text(
            format!(
                "killed {} ({} {} tree)",
                entry.id.as_str(),
                entry.kind().as_str(),
                if force { "with" } else { "and" }
            ),
            format!("shell_kill ({})", entry.id.as_str()),
        )
    }
}

/// `shell_list` (§9.2).
pub struct ShellListTool;

#[async_trait]
impl Tool for ShellListTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "shell_list",
            "List the shells of this session with their status, kind, pid and elapsed time.",
            object_schema(json!({}), &[]),
            Concurrency::Parallel,
            10,
        )
    }

    fn classify(&self, _input: &Value, _ctx: &ToolCtx) -> Vec<PermissionNeed> {
        vec![]
    }

    async fn run(&self, _input: Value, ctx: ToolCtx) -> ToolOutput {
        let manager = Arc::clone(&ctx.shell_manager);
        let mut infos = manager.list().await;
        let live_ids: Vec<String> = infos.iter().map(|i| i.id.clone()).collect();
        if let Ok(rows) = ctx.store.list_shells(&ctx.session_id).await {
            for row in rows {
                if live_ids.contains(&row.id.as_str().to_owned()) {
                    continue;
                }
                infos.push(ShellInfo {
                    id: row.id.as_str().to_owned(),
                    kind: row.kind.clone(),
                    status: row.status.clone(),
                    command: row.command.unwrap_or_default(),
                    cwd: row.cwd.unwrap_or_default(),
                    pid: row.pid,
                    exit_code: row.exit_code,
                    elapsed_ms: match (row.started_at, row.ended_at) {
                        (Some(start), Some(end)) => u64::try_from(end - start).unwrap_or(0),
                        (Some(start), None) => u64::try_from(now_ms() - start).unwrap_or(0),
                        _ => 0,
                    },
                });
            }
        }
        if infos.is_empty() {
            return ToolOutput::text("no shells in this session", "shell_list 0 shells");
        }
        let live = infos.iter().filter(|i| i.status == "running").count();
        let mut out = String::new();
        for info in &infos {
            out.push_str(&format!(
                "{}  {}  {}  pid={}  {}  {}  {}\n",
                info.id,
                info.kind,
                info.status,
                info.pid.map_or("-".to_owned(), |p| p.to_string()),
                format_duration(Duration::from_millis(info.elapsed_ms)),
                info.cwd,
                info.command.chars().take(120).collect::<String>()
            ));
        }
        ToolOutput::text(
            out,
            format!("shell_list {} shells ({} live)", infos.len(), live),
        )
    }
}

/// Registers all shell tools into a registry.
pub fn register_shell_tools(registry: &mut crate::ToolRegistry) {
    registry.register(Box::new(ShellRunTool));
    registry.register(Box::new(ShellStartTool));
    registry.register(Box::new(ShellExecTool));
    registry.register(Box::new(ShellOutputTool));
    registry.register(Box::new(ShellWriteTool));
    registry.register(Box::new(ShellWaitTool));
    registry.register(Box::new(ShellKillTool));
    registry.register(Box::new(ShellListTool));
}

/// Assigns a just-spawned suspended process to its job and resumes it (§9.3).
///
/// The process is created with `CREATE_SUSPENDED`; if it cannot be attached it
/// must still be resumed (never left suspended) and killed when even that fails.
#[cfg(windows)]
fn attach_suspended(job: &JobObject, pid: u32, child: &mut Child) {
    let attached = assign_and_resume_pid(job, pid).is_ok();
    if !attached && resume_primary_thread(pid).is_err() {
        // Could not attach or resume: never leave a suspended orphan behind.
        let _ = child.start_kill();
    }
}

#[cfg(not(windows))]
fn attach_suspended(_job: &JobObject, _pid: u32, _child: &mut Child) {}

/// Helper for tests and `dg-core`: a shell log path inside `DG_HOME`.
#[must_use]
pub fn shell_log_path(dg_home: &Path, session: &SessionId, id: &ShellId) -> PathBuf {
    dg_home
        .join("shells")
        .join(session.as_str())
        .join(format!("{}.log", id.as_str()))
}

// ----------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{harness, only_shell_id};
    use dg_types::Mode;

    #[test]
    fn process_output_strips_ansi_normalizes_newlines_and_collapses_progress() {
        let raw = "\u{1b}[31mred\u{1b}[0m\r\nprogress 1\rprogress 2\rprogress 3\n";
        assert_eq!(process_output(raw, 200), "red\nprogress 3");

        let long = "x".repeat(50);
        let truncated = process_output(&long, 10);
        assert!(truncated.starts_with(&"x".repeat(10)));
        assert!(truncated.contains("[line truncated]"));
    }

    #[test]
    fn ring_cursor_reports_dropped_bytes_and_returns_the_tail() {
        let mut ring = Ring::new(1024);
        ring.push(b"hello");
        let cursor = ring.cursor();
        assert_eq!(cursor, 5);
        ring.push(b" world");
        let (text, dropped) = ring.slice_from(cursor);
        assert_eq!(text, " world");
        assert_eq!(dropped, 0);

        let mut big = Ring::new(1024);
        big.push(&vec![b'x'; 5000]);
        let (tail, dropped) = big.slice_from(0);
        assert_eq!(dropped, 5000 - tail.len() as u64);
        assert_eq!(tail.len(), 1024);
    }

    #[test]
    fn waiting_input_is_detected_after_the_idle_window() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = ShellOut::new(4, &dir.path().join("s.log"), 1);
        out.push(b"Install packages? [y/N] ");
        assert!(!out.waiting_for_input(30));
        out.force_idle(31);
        assert!(out.waiting_for_input(30));

        let quiet = ShellOut::new(4, &dir.path().join("q.log"), 1);
        quiet.push(b"building...\n");
        quiet.force_idle(31);
        assert!(!quiet.waiting_for_input(30));
    }

    #[test]
    fn shell_id_suggestions_allow_a_single_typo() {
        assert!(edit_distance_at_most_one("sh_abc123", "sh_abc123"));
        assert!(edit_distance_at_most_one("sh_abc123", "sh_abc124"));
        assert!(!edit_distance_at_most_one("sh_abc123", "sh_xyz789"));
    }

    /// `shell_run` returns the exit code and output of a foreground command (§9.2).
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shell_run_reports_exit_code_and_output() {
        let h = harness(Mode::Unrestricted).await;
        let out = ShellRunTool
            .run(
                json!({"command": "Write-Output 'hello-shell'"}),
                h.ctx.clone(),
            )
            .await;
        assert!(!out.is_error, "{}", out.plain_text());
        let text = out.plain_text();
        assert!(text.contains("hello-shell"), "{text}");
        assert!(text.contains("exit_code=0"), "{text}");

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(h.sink.has("shell_started"), "{:?}", h.sink.kinds());
        assert!(h.sink.has("shell_exited"), "{:?}", h.sink.kinds());
        assert!(h.sink.has("shell_output_delta"), "{:?}", h.sink.kinds());
    }

    /// A timed-out run is promoted without restarting the process, and the
    /// returned id works with `shell_wait` and `shell_kill` (§9.2, acceptance 3).
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shell_run_promotes_to_background_then_wait_and_kill_work() {
        let h = harness(Mode::Unrestricted).await;
        let out = ShellRunTool
            .run(
                json!({"command": "Start-Sleep -Seconds 30", "timeout_s": 1}),
                h.ctx.clone(),
            )
            .await;
        assert!(!out.is_error, "{}", out.plain_text());
        assert!(
            out.plain_text().contains("promoted_to_background=true"),
            "{}",
            out.plain_text()
        );
        let id = only_shell_id(&h.manager).await;
        assert_eq!(
            h.manager.list().await.first().map(|s| s.kind.clone()),
            Some("background".to_owned())
        );

        // The promoted shell has no stdin consumers; killing must end it.
        let killed = ShellKillTool
            .run(json!({"id": id.clone(), "force": true}), h.ctx.clone())
            .await;
        assert!(!killed.is_error, "{}", killed.plain_text());
        tokio::time::sleep(Duration::from_millis(500)).await;
        let listed = ShellListTool.run(json!({}), h.ctx.clone()).await;
        assert!(
            listed.plain_text().contains("exited") || listed.plain_text().contains("killed"),
            "{}",
            listed.plain_text()
        );
    }

    /// `shell_wait` blocks until a promoted shell exits and reports its status.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shell_wait_blocks_until_a_promoted_shell_exits() {
        let h = harness(Mode::Unrestricted).await;
        let out = ShellRunTool
            .run(
                json!({"command": "Start-Sleep -Seconds 3", "timeout_s": 1}),
                h.ctx.clone(),
            )
            .await;
        assert!(!out.is_error, "{}", out.plain_text());
        let id = only_shell_id(&h.manager).await;
        let waited = ShellWaitTool
            .run(json!({"id": id, "timeout_s": 60}), h.ctx.clone())
            .await;
        assert!(
            waited.plain_text().contains("status=exited"),
            "{}",
            waited.plain_text()
        );
    }

    /// `shell_wait` also returns early on `until_regex` (§9.2).
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shell_wait_returns_early_when_output_matches_regex() {
        let h = harness(Mode::Unrestricted).await;
        ShellStartTool
            .run(
                json!({"kind": "background", "command": "Write-Output 'ready-now'; Start-Sleep -Seconds 20"}),
                h.ctx.clone(),
            )
            .await;
        let id = only_shell_id(&h.manager).await;
        let waited = ShellWaitTool
            .run(
                json!({"id": id.clone(), "timeout_s": 30, "until_regex": "ready-now"}),
                h.ctx.clone(),
            )
            .await;
        assert!(
            waited.plain_text().contains("matched=true"),
            "{}",
            waited.plain_text()
        );
        let _ = ShellKillTool.run(json!({"id": id}), h.ctx.clone()).await;
    }

    /// A persistent ConPTY shell keeps state between `shell_exec` calls (§9.2, §9.3).
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistent_shell_exec_output_and_kill() {
        let h = harness(Mode::Unrestricted).await;
        let started = ShellStartTool
            .run(json!({"kind": "persistent"}), h.ctx.clone())
            .await;
        assert!(!started.is_error, "{}", started.plain_text());
        let id = only_shell_id(&h.manager).await;

        let exec = ShellExecTool
            .run(
                json!({"id": id.clone(), "command": "Write-Output 'persist-ok'", "timeout_s": 90}),
                h.ctx.clone(),
            )
            .await;
        assert!(
            exec.plain_text().contains("exit_code: 0"),
            "{}",
            exec.plain_text()
        );

        let output = ShellOutputTool
            .run(json!({"id": id.clone(), "tail_lines": 30}), h.ctx.clone())
            .await;
        assert!(
            output.plain_text().contains("persist-ok"),
            "{}",
            output.plain_text()
        );
        assert!(
            output.plain_text().contains("status=running"),
            "{}",
            output.plain_text()
        );

        // A background shell cannot run shell_exec (§9.2).
        let wrong_kind = ShellExecTool
            .run(
                json!({"id": "sh_missing", "command": "Write-Output 'nope'"}),
                h.ctx.clone(),
            )
            .await;
        assert!(wrong_kind.is_error);
        assert!(
            wrong_kind.plain_text().contains("unknown_shell"),
            "{}",
            wrong_kind.plain_text()
        );

        let killed = ShellKillTool.run(json!({"id": id}), h.ctx.clone()).await;
        assert!(!killed.is_error, "{}", killed.plain_text());
    }

    /// Unknown shell ids are actionable errors with a suggestion (§5.5).
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_shell_id_is_an_actionable_error() {
        let h = harness(Mode::Unrestricted).await;
        let out = ShellOutputTool
            .run(json!({"id": "sh_zzzzzz"}), h.ctx.clone())
            .await;
        assert!(out.is_error);
        assert!(
            out.plain_text().contains("unknown_shell"),
            "{}",
            out.plain_text()
        );
    }

    /// The live-shell cap is enforced before spawning (§9.3).
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_shell_cap_is_enforced() {
        let h = harness(Mode::Unrestricted).await;
        let mut ctx = h.ctx.clone();
        ctx.settings.shell_max_live = 1;
        let first = ShellStartTool
            .run(
                json!({"kind": "background", "command": "Start-Sleep -Seconds 20"}),
                ctx.clone(),
            )
            .await;
        assert!(!first.is_error, "{}", first.plain_text());

        let second = ShellRunTool
            .run(json!({"command": "Write-Output 'nope'"}), ctx.clone())
            .await;
        assert!(second.is_error, "{}", second.plain_text());
        assert!(
            second.plain_text().contains("too_many_shells"),
            "{}",
            second.plain_text()
        );

        let id = only_shell_id(&h.manager).await;
        let _ = ShellKillTool.run(json!({"id": id}), ctx).await;
    }

    /// The registry validates arguments, publishes events, and rejects unknown
    /// tools (§6.3, §8.2).
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registry_executes_tools_and_rejects_unknown_or_invalid_calls() {
        let h = harness(Mode::Unrestricted).await;
        let mut registry = crate::ToolRegistry::new();
        crate::fs_tools::register_fs_tools(&mut registry);
        register_shell_tools(&mut registry);
        crate::ask_user::register_ask_user_tool(&mut registry);
        assert!(registry.get("shell_run").is_some());
        assert!(registry.get("ask_user").is_some());
        assert!(registry.len() >= 20);

        let listed = registry
            .execute("shell_list", "call1", json!({}), &h.ctx)
            .await;
        assert!(!listed.is_error, "{}", listed.plain_text());

        let unknown = registry
            .execute("no_such_tool", "call2", json!({}), &h.ctx)
            .await;
        assert!(unknown.is_error);
        assert!(unknown.plain_text().contains("unknown_tool"));

        let invalid = registry
            .execute("shell_run", "call3", json!({}), &h.ctx)
            .await;
        assert!(invalid.is_error);
        assert!(
            invalid.plain_text().contains("invalid_args"),
            "{}",
            invalid.plain_text()
        );

        assert!(h.sink.has("tool_call_requested"), "{:?}", h.sink.kinds());
        assert!(h.sink.has("tool_call_finished"), "{:?}", h.sink.kinds());
    }
}
