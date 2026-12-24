use crate::ctx::Ctx;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use russh::client;
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use tokio::sync::{mpsc as async_mpsc, watch};

use crate::ssh;
use crate::terminal_shell::{current_shell_platform, select_local_shell, utf8_env_vars};
use ops_core::security::reject_suspicious_local_path;

const OUTPUT_BATCH_MAX_BYTES: usize = 128 * 1024;
const OUTPUT_BATCH_WINDOW: Duration = Duration::from_millis(16);
const READ_BUFFER_SIZE: usize = 16 * 1024;
const LOCAL_READER_CHANNEL_CAPACITY: usize = 64;
const IDLE_SLEEP: Duration = Duration::from_millis(5);
const ACTOR_CHANNEL_CAPACITY: usize = 512;
const SSH_DISCONNECT_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(serde::Serialize)]
pub struct BackgroundProcessInfo {
    pub pid: u32,
    pub log_file: String,
}

// ---------------------------------------------------------------------------
// Actor command protocol
// ---------------------------------------------------------------------------

enum TerminalCommand {
    Write(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Disconnect,
}

// ---------------------------------------------------------------------------
// Session handles (SSH runs on shared global runtime; Local uses plain OS thread)
// ---------------------------------------------------------------------------

static NEXT_SESSION_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

struct SshSessionHandle {
    instance_id: u64,
    sender: async_mpsc::Sender<TerminalCommand>,
    cancel_tx: watch::Sender<bool>,
    actor_abort: tokio::task::AbortHandle,
    reader_abort: tokio::task::AbortHandle,
    connection_key: String,
}

struct LocalSessionHandle {
    instance_id: u64,
    sender: mpsc::SyncSender<TerminalCommand>,
    cancel: Arc<AtomicBool>,
    actor_thread: Option<std::thread::JoinHandle<()>>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>,
}

enum SessionHandle {
    Ssh(SshSessionHandle),
    Local(LocalSessionHandle),
}

impl SessionHandle {
    fn signal_disconnect(&self) {
        match self {
            SessionHandle::Ssh(s) => {
                let _ = s.cancel_tx.send(true);
                let _ = s.sender.try_send(TerminalCommand::Disconnect);
            }
            SessionHandle::Local(l) => {
                l.cancel.store(true, Ordering::Release);
                let _ = l.sender.try_send(TerminalCommand::Disconnect);
            }
        }
    }
}

fn touch_ssh_connection_by_host(app: &Arc<Ctx>, host_id: Option<&str>) {
    let Some(host_id) = host_id else {
        return;
    };
    app.registry.touch_connection(host_id);
}

fn touch_terminal_connection(pool: &ssh::SshConnectionRegistry, host_id: Option<&str>) {
    let Some(host_id) = host_id else {
        return;
    };
    pool.touch_connection(host_id);
}

// ---------------------------------------------------------------------------
// Terminal manager -- DashMap-backed concurrent session registry
// ---------------------------------------------------------------------------

pub struct TerminalManager {
    sessions: DashMap<String, SessionHandle>,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalManager {
    pub fn new() -> Self {
        Self {
            sessions: DashMap::new(),
        }
    }
}

impl Drop for TerminalManager {
    fn drop(&mut self) {
        let session_ids: Vec<String> = self.sessions.iter().map(|r| r.key().clone()).collect();
        let mut local_threads = Vec::new();
        let mut local_children = Vec::new();
        for id in session_ids {
            if let Some((_, handle)) = self.sessions.remove(&id) {
                handle.signal_disconnect();
                match handle {
                    SessionHandle::Ssh(s) => {
                        s.actor_abort.abort();
                        s.reader_abort.abort();
                    }
                    SessionHandle::Local(mut l) => {
                        local_children.push(l.child);
                        if let Some(t) = l.actor_thread.take() {
                            local_threads.push(t);
                        }
                    }
                }
            }
        }
        for child in local_children {
            if let Ok(mut c) = child.lock() {
                if c.kill().is_ok() {
                    let _ = c.wait();
                } else {
                    let _ = c.try_wait();
                }
            }
        }
        for thread in local_threads {
            let _ = thread.join();
        }
    }
}

fn cleanup_terminal_session_in_background(handle: SessionHandle) {
    match handle {
        SessionHandle::Ssh(s) => {
            let _ = s.cancel_tx.send(true);
            let _ = s.sender.try_send(TerminalCommand::Disconnect);
            let actor_abort = s.actor_abort;
            let reader_abort = s.reader_abort;
            ops_core::rt::spawn(async move {
                tokio::time::sleep(SSH_DISCONNECT_TIMEOUT).await;
                actor_abort.abort();
                reader_abort.abort();
            });
        }
        SessionHandle::Local(mut l) => {
            l.cancel.store(true, Ordering::Release);
            let _ = l.sender.try_send(TerminalCommand::Disconnect);
            let child = l.child;
            let actor_thread = l.actor_thread.take();
            drop(l.sender);
            ops_core::rt::spawn_blocking(move || {
                if let Ok(mut c) = child.lock() {
                    if c.kill().is_ok() {
                        let _ = c.wait();
                    } else {
                        let _ = c.try_wait();
                    }
                }
                if let Some(t) = actor_thread {
                    let _ = t.join();
                }
            });
        }
    }
}

fn default_background_log_file(app: &Arc<Ctx>) -> Result<PathBuf, String> {
    let dir = app.data_dir().join("background-processes");
    fs::create_dir_all(&dir).map_err(|e| format!("创建后台日志目录失败: {}", e))?;
    Ok(dir.join(format!(
        "terminal-{}.log",
        chrono::Local::now().format("%Y%m%d-%H%M%S-%3f")
    )))
}

/// 在跨目录检查前安全展开自定义日志路径，拒绝符号链接组件与 `..` 穿越逃逸。
fn resolve_canonical_prefix_or_self(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("获取当前目录失败: {}", e))?
            .join(path)
    };
    if let Ok(meta) = fs::symlink_metadata(&abs) {
        if meta.file_type().is_symlink() {
            return Err("后台日志路径不能是符号链接".to_string());
        }
    }
    let mut existing = abs.clone();
    let mut missing = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err("无效的后台日志路径".to_string());
        };
        missing.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Err("无效的后台日志路径".to_string());
        };
        existing = parent.to_path_buf();
    }
    let mut resolved =
        fs::canonicalize(&existing).map_err(|e| format!("解析后台日志父目录失败: {}", e))?;
    for seg in missing.into_iter().rev() {
        if seg == ".." {
            return Err("后台日志路径禁止包含 `..`".to_string());
        }
        if seg != "." {
            resolved.push(seg);
        }
    }
    Ok(resolved)
}

fn resolve_background_log_file(
    app: &Arc<Ctx>,
    log_file: Option<String>,
) -> Result<PathBuf, String> {
    match log_file
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        Some(path) => {
            reject_suspicious_local_path(&path)?;
            let raw_path = PathBuf::from(&path);
            let candidate = resolve_canonical_prefix_or_self(&raw_path)?;

            let bg_dir = app.data_dir().join("background-processes");
            let logs_dir = app.data_dir().join("logs");
            let mut in_app_dir = false;
            for allowed in [&bg_dir, &logs_dir] {
                if let Ok(base) = fs::canonicalize(allowed).or_else(|_| {
                    fs::create_dir_all(allowed)?;
                    fs::canonicalize(allowed)
                }) {
                    if candidate.starts_with(&base) {
                        in_app_dir = true;
                        break;
                    }
                }
            }
            if !in_app_dir {
                app.local_fs.ensure_authorized(&path).map_err(|_| {
                    "自定义后台日志路径必须位于应用日志目录或已授权本地目录内".to_string()
                })?;
            }

            if let Some(parent) = candidate.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("创建后台日志目录失败: {}", e))?;
                }
            }
            Ok(candidate)
        }
        None => default_background_log_file(app),
    }
}

#[cfg(any(unix, test))]
const BG_PID_MARKER: &str = "__OPSBATCH_BG_PID__=";

#[cfg(any(unix, test))]
fn parse_background_pid_output(stdout: &str) -> Result<u32, String> {
    stdout
        .lines()
        .rev()
        .find_map(|line| {
            line.trim()
                .strip_prefix(BG_PID_MARKER)
                .and_then(|v| v.trim().parse::<u32>().ok())
        })
        .ok_or_else(|| "后台进程已启动，但无法读取 PID".to_string())
}

#[cfg(any(windows, test))]
fn encode_powershell_command(command: &str) -> String {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    let mut utf16_bytes = Vec::with_capacity(command.len() * 2);
    for unit in command.encode_utf16() {
        utf16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    BASE64.encode(utf16_bytes)
}

#[cfg(unix)]
fn shell_quote(value: &str) -> String {
    ops_core::security::shell_quote_unchecked(value)
}

#[cfg(unix)]
fn spawn_detached_background_process(
    command: &str,
    cwd: Option<&str>,
    log_file: &Path,
) -> Result<u32, String> {
    if command.contains('\0') {
        return Err("后台命令包含非法 NUL 字符".to_string());
    }
    let quoted_log = ops_core::security::shell_quote(&log_file.to_string_lossy())?;
    let wrapper = format!(
        "nohup /bin/sh -lc {} >> {} 2>&1 < /dev/null & printf '\\n{}%s\\n' \"$!\"",
        shell_quote(command),
        quoted_log,
        BG_PID_MARKER
    );
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(wrapper)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(cwd) = cwd.filter(|value| !value.trim().is_empty()) {
        reject_suspicious_local_path(cwd)?;
        shell.current_dir(cwd);
    }

    let output = shell
        .output()
        .map_err(|e| format!("启动后台进程失败: {}", e))?;
    if !output.status.success() {
        return Err(format!("启动后台进程失败: exit {}", output.status));
    }

    parse_background_pid_output(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(windows)]
fn spawn_detached_background_process(
    command: &str,
    cwd: Option<&str>,
    log_file: &Path,
) -> Result<u32, String> {
    use std::os::windows::process::CommandExt;

    if command.contains('\0') {
        return Err("后台命令包含非法 NUL 字符".to_string());
    }

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let stdout = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
        .map_err(|e| format!("打开后台日志失败: {}", e))?;
    let stderr = stdout
        .try_clone()
        .map_err(|e| format!("打开后台日志失败: {}", e))?;

    let encoded = encode_powershell_command(command);
    let mut process = Command::new("powershell.exe");
    process
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-EncodedCommand")
        .arg(encoded)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    if let Some(cwd) = cwd.filter(|value| !value.trim().is_empty()) {
        reject_suspicious_local_path(cwd)?;
        process.current_dir(cwd);
    }

    let child = process
        .spawn()
        .map_err(|e| format!("启动后台进程失败: {}", e))?;
    Ok(child.id())
}

// ---------------------------------------------------------------------------
// Output batching helpers
// ---------------------------------------------------------------------------

const EMITTER_CHANNEL_CAPACITY: usize = 64;
const EMITTER_BATCH_WINDOW: Duration = Duration::from_millis(4);

struct TerminalOutputEmitter {
    sender: async_mpsc::Sender<String>,
}

impl TerminalOutputEmitter {
    #[cfg(test)]
    fn emit(&self, output: String) {
        let _ = self.sender.try_send(output);
    }

    /// 异步发送输出分片，短等背压以免高吞吐下静默丢帧破坏 ANSI 控制序列。
    async fn emit_async(&self, output: String) {
        match self.sender.try_send(output) {
            Ok(()) | Err(async_mpsc::error::TrySendError::Closed(_)) => {}
            Err(async_mpsc::error::TrySendError::Full(output)) => {
                let _ = tokio::time::timeout(Duration::from_millis(200), self.sender.send(output))
                    .await;
            }
        }
    }

    /// 本地 PTY 同步读取线程带短等回退的发送逻辑，避免瞬间满队列丢帧且不阻死关闭流程。
    fn emit_blocking(&self, output: String, cancel: &AtomicBool) {
        let mut pending = output;
        for _ in 0..20 {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            match self.sender.try_send(pending) {
                Ok(()) | Err(async_mpsc::error::TrySendError::Closed(_)) => return,
                Err(async_mpsc::error::TrySendError::Full(returned)) => {
                    pending = returned;
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    async fn emit_eof_async(&self) {
        let _ = self.sender.send(String::new()).await;
    }

    fn emit_eof_blocking(&self) {
        let _ = self.sender.blocking_send(String::new());
    }
}

struct TerminalStreamCloseGuard {
    app_handle: Arc<Ctx>,
    session_id: String,
}

impl Drop for TerminalStreamCloseGuard {
    fn drop(&mut self) {
        self.app_handle.terminals.close(&self.session_id);
    }
}

fn create_terminal_output_emitter(
    app_handle: Arc<Ctx>,
    session_id: String,
) -> TerminalOutputEmitter {
    app_handle.terminals.open(&session_id);
    let (sender, mut receiver) = async_mpsc::channel::<String>(EMITTER_CHANNEL_CAPACITY);
    ops_core::rt::spawn(async move {
        let _close_guard = TerminalStreamCloseGuard {
            app_handle: app_handle.clone(),
            session_id: session_id.clone(),
        };
        let mut buffer = String::with_capacity(OUTPUT_BATCH_MAX_BYTES);
        let mut pending_first: Option<String> = None;
        'outer: loop {
            let first = match receiver.recv().await {
                Some(data) => data,
                None => break 'outer,
            };

            if first.is_empty() {
                break 'outer;
            }

            // 首包已达批处理上限时直接透传所有权，避免额外等待合并窗口与复制。
            if first.len() >= OUTPUT_BATCH_MAX_BYTES {
                app_handle.terminals.emit(&session_id, first);
                continue;
            }

            pending_first = Some(first);
            let deadline = tokio::time::sleep(EMITTER_BATCH_WINDOW);
            tokio::pin!(deadline);

            loop {
                tokio::select! {
                    data = receiver.recv() => match data {
                        Some(data) if data.is_empty() => {
                            break 'outer;
                        }
                        Some(data) => {
                            if let Some(first) = pending_first.take() {
                                buffer.push_str(&first);
                            }
                            buffer.push_str(&data);
                            if buffer.len() >= OUTPUT_BATCH_MAX_BYTES {
                                app_handle.terminals.emit(&session_id, std::mem::take(&mut buffer));
                                break;
                            }
                        }
                        None => {
                            break 'outer;
                        }
                    },
                    _ = &mut deadline => {
                        if let Some(first) = pending_first.take() {
                            app_handle.terminals.emit(&session_id, first);
                        } else if !buffer.is_empty() {
                            app_handle.terminals.emit(&session_id, std::mem::take(&mut buffer));
                        }
                        break;
                    }
                }
            }
        }
        if let Some(first) = pending_first.take() {
            app_handle.terminals.emit(&session_id, first);
        }
        if !buffer.is_empty() {
            app_handle.terminals.emit(&session_id, buffer);
        }
    });
    TerminalOutputEmitter { sender }
}

/// 从输出缓冲提取完整 UTF-8 前缀；当 `flush_all == false` 时保留末尾 1..=3 字节未完结多字节序列。
fn drain_valid_utf8_prefix(batch: &mut Vec<u8>, flush_all: bool) -> String {
    if batch.is_empty() {
        return String::new();
    }
    if flush_all {
        let out = String::from_utf8_lossy(batch).to_string();
        batch.clear();
        return out;
    }
    let mut out = String::with_capacity(batch.len());
    let mut pos = 0usize;
    while pos < batch.len() {
        match std::str::from_utf8(&batch[pos..]) {
            Ok(valid) => {
                out.push_str(valid);
                pos = batch.len();
            }
            Err(err) => {
                let valid_up_to = pos + err.valid_up_to();
                if valid_up_to > pos {
                    if let Ok(valid) = std::str::from_utf8(&batch[pos..valid_up_to]) {
                        out.push_str(valid);
                    }
                }
                if let Some(error_len) = err.error_len() {
                    out.push('\u{FFFD}');
                    pos = valid_up_to + error_len;
                } else {
                    pos = valid_up_to;
                    break;
                }
            }
        }
    }
    if pos > 0 {
        batch.drain(..pos);
    }
    out
}

async fn flush_terminal_batch_async(
    emitter: &TerminalOutputEmitter,
    batch: &mut Vec<u8>,
    started_at: &mut Option<Instant>,
    flush_all: bool,
) {
    if batch.is_empty() {
        return;
    }
    let output = drain_valid_utf8_prefix(batch, flush_all);
    if !output.is_empty() {
        emitter.emit_async(output).await;
    }
    if batch.is_empty() {
        *started_at = None;
    }
}

fn flush_terminal_batch_blocking(
    emitter: &TerminalOutputEmitter,
    batch: &mut Vec<u8>,
    started_at: &mut Option<Instant>,
    flush_all: bool,
    cancel: &AtomicBool,
) {
    if batch.is_empty() {
        return;
    }
    let output = drain_valid_utf8_prefix(batch, flush_all);
    if !output.is_empty() {
        emitter.emit_blocking(output, cancel);
    }
    if batch.is_empty() {
        *started_at = None;
    }
}

// ---------------------------------------------------------------------------
// SSH reader async task (zero idle timer wakeups)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn spawn_ssh_reader(
    app_handle: Arc<Ctx>,
    session_id: String,
    instance_id: u64,
    host_id: Option<String>,
    _lease: ssh::SharedSshChannelLease,
    mut read_half: ChannelReadHalf,
    cancel_tx: watch::Sender<bool>,
    mut cancel_rx: watch::Receiver<bool>,
) -> tokio::task::AbortHandle {
    let join = ops_core::rt::spawn(async move {
        let emitter = create_terminal_output_emitter(app_handle.clone(), session_id.clone());
        let mut batch = Vec::with_capacity(OUTPUT_BATCH_MAX_BYTES);
        let mut batch_started_at: Option<Instant> = None;
        let mut closed = false;

        while !closed {
            let next_msg = if let Some(started) = batch_started_at {
                let remaining = OUTPUT_BATCH_WINDOW.saturating_sub(started.elapsed());
                tokio::select! {
                    msg = read_half.wait() => Some(msg),
                    _ = tokio::time::sleep(remaining) => None,
                    changed = cancel_rx.changed() => {
                        if changed.is_err() || *cancel_rx.borrow() {
                            closed = true;
                            continue;
                        }
                        continue;
                    }
                }
            } else {
                // Idle: wait purely on channel I/O or disconnect signal (zero 16ms polling wakeups).
                tokio::select! {
                    msg = read_half.wait() => Some(msg),
                    changed = cancel_rx.changed() => {
                        if changed.is_err() || *cancel_rx.borrow() {
                            closed = true;
                            continue;
                        }
                        continue;
                    }
                }
            };

            match next_msg {
                Some(Some(ChannelMsg::Data { data }))
                | Some(Some(ChannelMsg::ExtendedData { data, .. })) => {
                    touch_ssh_connection_by_host(&app_handle, host_id.as_deref());
                    if batch_started_at.is_none() {
                        batch_started_at = Some(Instant::now());
                    }
                    batch.extend_from_slice(&data);
                    if batch.len() >= OUTPUT_BATCH_MAX_BYTES
                        || batch_started_at
                            .map(|s| s.elapsed() >= OUTPUT_BATCH_WINDOW)
                            .unwrap_or(false)
                    {
                        flush_terminal_batch_async(
                            &emitter,
                            &mut batch,
                            &mut batch_started_at,
                            false,
                        )
                        .await;
                    }
                }
                Some(Some(ChannelMsg::Eof)) | Some(Some(ChannelMsg::Close)) | Some(None) => {
                    closed = true;
                }
                None => {
                    flush_terminal_batch_async(&emitter, &mut batch, &mut batch_started_at, false)
                        .await;
                }
                _ => {}
            }
        }

        flush_terminal_batch_async(&emitter, &mut batch, &mut batch_started_at, true).await;
        emitter.emit_eof_async().await;
        // 通知 Actor 任务停止并按实例代次原子清理自身会话句柄，防止复用连接与租约泄漏
        let _ = cancel_tx.send(true);
        app_handle.terminals_mgr.sessions.remove_if(
            &session_id,
            |_, handle| matches!(handle, SessionHandle::Ssh(s) if s.instance_id == instance_id),
        );
    });
    join.abort_handle()
}

// ---------------------------------------------------------------------------
// Local PTY reader thread (bounded channel + zero idle wakeups + reliable EOF)
// ---------------------------------------------------------------------------

fn spawn_local_reader(
    app_handle: Arc<Ctx>,
    session_id: String,
    instance_id: u64,
    mut reader: Box<dyn Read + Send>,
    child: Arc<Mutex<Box<dyn portable_pty::Child + Send + Sync>>>,
    cancel: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let emitter = create_terminal_output_emitter(app_handle.clone(), session_id.clone());
        let (tx, rx) = mpsc::sync_channel::<Option<Vec<u8>>>(LOCAL_READER_CHANNEL_CAPACITY);

        let reader_handle = std::thread::spawn(move || {
            let mut buf = [0u8; READ_BUFFER_SIZE];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(None);
                        break;
                    }
                    Ok(n) => {
                        if tx.send(Some(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(IDLE_SLEEP);
                    }
                    Err(_) => {
                        let _ = tx.send(None);
                        break;
                    }
                }
            }
        });

        let mut batch = Vec::with_capacity(OUTPUT_BATCH_MAX_BYTES);
        let mut batch_started_at: Option<Instant> = None;
        let mut closed = false;

        while !closed {
            let recv_res = if let Some(started) = batch_started_at {
                let remaining = OUTPUT_BATCH_WINDOW.saturating_sub(started.elapsed());
                rx.recv_timeout(remaining)
            } else {
                // Idle: block on channel recv with zero periodic wakeups.
                rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            };

            match recv_res {
                Ok(Some(chunk)) => {
                    if batch_started_at.is_none() {
                        batch_started_at = Some(Instant::now());
                    }
                    batch.extend_from_slice(&chunk);
                    if batch.len() >= OUTPUT_BATCH_MAX_BYTES
                        || batch_started_at
                            .map(|s| s.elapsed() >= OUTPUT_BATCH_WINDOW)
                            .unwrap_or(false)
                    {
                        flush_terminal_batch_blocking(
                            &emitter,
                            &mut batch,
                            &mut batch_started_at,
                            false,
                            &cancel,
                        );
                    }
                }
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    closed = true;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    flush_terminal_batch_blocking(
                        &emitter,
                        &mut batch,
                        &mut batch_started_at,
                        false,
                        &cancel,
                    );
                }
            }
        }

        flush_terminal_batch_blocking(&emitter, &mut batch, &mut batch_started_at, true, &cancel);
        emitter.emit_eof_blocking();
        let _ = reader_handle.join();
        // 按实例代次移除已退出的本地会话句柄
        app_handle.terminals_mgr.sessions.remove_if(
            &session_id,
            |_, handle| matches!(handle, SessionHandle::Local(l) if l.instance_id == instance_id),
        );
        // 回收已退出的本地子进程以消除僵尸进程（睡眠时不持锁，避免阻塞并发关闭流程）
        for attempt in 0..40 {
            let reaped = if let Ok(mut c) = child.lock() {
                match c.try_wait() {
                    Ok(Some(_)) | Err(_) => true,
                    Ok(None) => false,
                }
            } else {
                true
            };
            if reaped || cancel.load(Ordering::Acquire) || attempt == 39 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })
}

// ---------------------------------------------------------------------------
// SSH actor async task (no dedicated OS thread; out-of-band cancel via watch)
// ---------------------------------------------------------------------------

fn spawn_ssh_actor(
    lease: ssh::SharedSshChannelLease,
    write_half: ChannelWriteHalf<client::Msg>,
    mut cancel_rx: watch::Receiver<bool>,
) -> (
    async_mpsc::Sender<TerminalCommand>,
    tokio::task::AbortHandle,
) {
    let (sender, mut receiver) = async_mpsc::channel::<TerminalCommand>(ACTOR_CHANNEL_CAPACITY);

    let join = ops_core::rt::spawn(async move {
        let _lease = lease;
        loop {
            tokio::select! {
                biased;
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        let _ = write_half.eof().await;
                        let _ = write_half.close().await;
                        break;
                    }
                }
                cmd = receiver.recv() => match cmd {
                    Some(TerminalCommand::Write(bytes)) => {
                        if write_half.data_bytes(bytes).await.is_err() {
                            break;
                        }
                    }
                    Some(TerminalCommand::Resize { cols, rows }) => {
                        if write_half
                            .window_change(cols as u32, rows as u32, 0, 0)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(TerminalCommand::Disconnect) | None => {
                        let _ = write_half.eof().await;
                        let _ = write_half.close().await;
                        break;
                    }
                }
            }
        }
    });

    (sender, join.abort_handle())
}

// ---------------------------------------------------------------------------
// Local PTY actor: plain std::sync::mpsc::sync_channel (no per-PTY tokio Runtime)
// ---------------------------------------------------------------------------

fn spawn_local_actor(
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    cancel: Arc<AtomicBool>,
) -> (
    mpsc::SyncSender<TerminalCommand>,
    std::thread::JoinHandle<()>,
) {
    let (sender, receiver) = mpsc::sync_channel::<TerminalCommand>(ACTOR_CHANNEL_CAPACITY);

    let actor_thread = std::thread::spawn(move || {
        while let Ok(cmd) = receiver.recv() {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            match cmd {
                TerminalCommand::Write(bytes) => {
                    let mut w = match writer.lock() {
                        Ok(w) => w,
                        Err(_) => break,
                    };
                    if w.write_all(&bytes).is_err() || w.flush().is_err() {
                        break;
                    }
                }
                TerminalCommand::Resize { .. } => {
                    // Local PTY resize uses MasterPty directly in terminal_resize.
                }
                TerminalCommand::Disconnect => {
                    break;
                }
            }
        }
    });

    (sender, actor_thread)
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------
pub async fn terminal_connect(
    app: Arc<Ctx>,
    host_id: String,
    cols: Option<u16>,
    rows: Option<u16>,
    session_id: Option<String>,
) -> Result<String, String> {
    let session_id = session_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // Open the output stream before any await so the UI can claim it as soon as the id is returned.
    app.terminals.open(&session_id);
    match terminal_connect_inner(app.clone(), host_id, cols, rows, session_id.clone()).await {
        Ok(id) => Ok(id),
        Err(error) => {
            app.terminals.discard(&session_id);
            Err(error)
        }
    }
}

async fn terminal_connect_inner(
    app: Arc<Ctx>,
    host_id: String,
    cols: Option<u16>,
    rows: Option<u16>,
    session_id: String,
) -> Result<String, String> {
    let cols = cols.unwrap_or(80);
    let rows = rows.unwrap_or(24);

    ops_core::rt::run(async move {
        let db = app.core.db.clone();
        let pool = app.registry.clone();
        let hid_lookup = host_id.clone();
        let mut batch = ops_core::rt::run_blocking(move || {
            crate::hosts::load_hosts_batch(&db, &pool, &[hid_lookup])
        })
        .await??;
        let (_hid, _name, config, jump_configs) = batch
            .pop()
            .ok_or_else(|| format!("host not found: {}", host_id))?;

        let channel_result = if jump_configs.is_empty() {
            app.registry
                .open_terminal_channel_async(&host_id, &config, 10, cols, rows)
                .await
        } else {
            app.registry
                .open_terminal_channel_via_jump_async(
                    &host_id,
                    &config,
                    &jump_configs,
                    10,
                    cols,
                    rows,
                )
                .await
        }
        .map_err(|e| format!("连接失败: {}", e))?;

        let ssh::PooledTerminalChannel {
            read_half,
            write_half,
            lease,
            connection_key,
        } = channel_result;

        if let Some((_, old)) = app.terminals_mgr.sessions.remove(&session_id) {
            cleanup_terminal_session_in_background(old);
        }

        let instance_id = NEXT_SESSION_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let reader_abort = spawn_ssh_reader(
            app.clone(),
            session_id.clone(),
            instance_id,
            Some(connection_key.clone()),
            lease.clone(),
            read_half,
            cancel_tx.clone(),
            cancel_rx.clone(),
        );
        let (actor_sender, actor_abort) = spawn_ssh_actor(lease, write_half, cancel_rx);

        if let Some(old) = app.terminals_mgr.sessions.insert(
            session_id.clone(),
            SessionHandle::Ssh(SshSessionHandle {
                instance_id,
                sender: actor_sender,
                cancel_tx,
                actor_abort,
                reader_abort,
                connection_key,
            }),
        ) {
            cleanup_terminal_session_in_background(old);
        }

        Ok(session_id)
    })
    .await?
}

pub fn terminal_connect_local(
    app: Arc<Ctx>,
    manager: &TerminalManager,
    cols: Option<u16>,
    rows: Option<u16>,
) -> Result<String, String> {
    let shell = select_local_shell(
        current_shell_platform(),
        utf8_env_vars(std::env::vars_os()),
        |path| Path::new(path).exists(),
    );
    let cols = cols.unwrap_or(80);
    let rows = rows.unwrap_or(24);

    eprintln!(
        "[Terminal] Starting local PTY shell={} cols={} rows={}",
        shell, cols, rows
    );

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("创建本机 PTY 失败: {}", e))?;

    let mut command = CommandBuilder::new(shell.clone());
    command.env("TERM", "xterm-256color");

    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|e| format!("本机 shell 启动失败（{}）: {}", shell, e))?;

    let reader = match pair.master.try_clone_reader() {
        Ok(reader) => reader,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("初始化本机终端输出失败: {}", e));
        }
    };

    let writer = match pair.master.take_writer() {
        Ok(writer) => writer,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("初始化本机终端输入失败: {}", e));
        }
    };

    drop(pair.slave);

    let session_id = uuid::Uuid::new_v4().to_string();
    let instance_id = NEXT_SESSION_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
    app.terminals.open(&session_id);
    let cancel = Arc::new(AtomicBool::new(false));
    let child = Arc::new(Mutex::new(child));
    let _reader_handle = spawn_local_reader(
        app.clone(),
        session_id.clone(),
        instance_id,
        reader,
        Arc::clone(&child),
        Arc::clone(&cancel),
    );

    let writer = Arc::new(Mutex::new(writer));
    let master = Arc::new(Mutex::new(pair.master));

    let (actor_sender, actor_thread) = spawn_local_actor(writer, Arc::clone(&cancel));

    if let Some(old) = manager.sessions.insert(
        session_id.clone(),
        SessionHandle::Local(LocalSessionHandle {
            instance_id,
            sender: actor_sender,
            cancel,
            actor_thread: Some(actor_thread),
            master,
            child,
        }),
    ) {
        cleanup_terminal_session_in_background(old);
    }

    Ok(session_id)
}

pub async fn terminal_spawn_background_process(
    app: Arc<Ctx>,
    command: String,
    cwd: Option<String>,
    log_file: Option<String>,
) -> Result<BackgroundProcessInfo, String> {
    let command = command.trim().to_string();
    if command.is_empty() {
        return Err("后台命令不能为空".to_string());
    }

    ops_core::rt::run_blocking(move || {
        let log_file = resolve_background_log_file(&app, log_file)?;
        let pid = spawn_detached_background_process(&command, cwd.as_deref(), &log_file)?;
        ops_core::log::emit_log(
            &app,
            "info",
            "terminal",
            &format!(
                "Detached background process pid={} log={}",
                pid,
                log_file.display()
            ),
            "backend",
        );

        Ok(BackgroundProcessInfo {
            pid,
            log_file: log_file.to_string_lossy().to_string(),
        })
    })
    .await?
}

pub async fn terminal_write(
    manager: &TerminalManager,
    pool: &ssh::SshConnectionRegistry,
    session_id: String,
    data: String,
) -> Result<(), String> {
    enum WriteTarget {
        Ssh(async_mpsc::Sender<TerminalCommand>, String),
        Local(mpsc::SyncSender<TerminalCommand>),
    }

    let target = {
        let handle = manager
            .sessions
            .get(&session_id)
            .ok_or("session not found")?;
        match handle.value() {
            SessionHandle::Ssh(s) => WriteTarget::Ssh(s.sender.clone(), s.connection_key.clone()),
            SessionHandle::Local(l) => WriteTarget::Local(l.sender.clone()),
        }
    };

    match target {
        WriteTarget::Ssh(sender, host_id) => {
            let cmd = TerminalCommand::Write(data.into_bytes());
            match sender.try_send(cmd) {
                Ok(()) => {}
                Err(async_mpsc::error::TrySendError::Full(cmd)) => {
                    // 通道短暂繁忙时提供异步背压等待，避免快速粘贴直接报错丢输入
                    match tokio::time::timeout(Duration::from_millis(200), sender.send(cmd)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => {
                            let _ = manager.sessions.remove(&session_id);
                            return Err("session write channel closed".to_string());
                        }
                        Err(_) => return Err("session write channel busy".to_string()),
                    }
                }
                Err(async_mpsc::error::TrySendError::Closed(_)) => {
                    let _ = manager.sessions.remove(&session_id);
                    return Err("session write channel closed".to_string());
                }
            }
            touch_terminal_connection(pool, Some(&host_id));
        }
        WriteTarget::Local(sender) => {
            let mut pending = TerminalCommand::Write(data.into_bytes());
            let mut sent = false;
            for _ in 0..20 {
                match sender.try_send(pending) {
                    Ok(()) => {
                        sent = true;
                        break;
                    }
                    Err(mpsc::TrySendError::Full(returned)) => {
                        pending = returned;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        let _ = manager.sessions.remove(&session_id);
                        return Err("session write channel closed".to_string());
                    }
                }
            }
            if !sent {
                return Err("session write channel busy".to_string());
            }
        }
    }
    Ok(())
}

pub async fn terminal_resize(
    manager: &TerminalManager,
    pool: &ssh::SshConnectionRegistry,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    enum ResizeTarget {
        Ssh(async_mpsc::Sender<TerminalCommand>, String),
        Local(Arc<Mutex<Box<dyn MasterPty + Send>>>),
    }

    let target = {
        let handle = manager
            .sessions
            .get(&session_id)
            .ok_or("session not found")?;
        match handle.value() {
            SessionHandle::Ssh(s) => ResizeTarget::Ssh(s.sender.clone(), s.connection_key.clone()),
            SessionHandle::Local(l) => ResizeTarget::Local(Arc::clone(&l.master)),
        }
    };

    match target {
        ResizeTarget::Local(master) => {
            let m = master.lock().map_err(|e| e.to_string())?;
            m.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())?;
        }
        ResizeTarget::Ssh(sender, host_id) => {
            sender
                .try_send(TerminalCommand::Resize { cols, rows })
                .map_err(|err| match err {
                    async_mpsc::error::TrySendError::Full(_) => {
                        "session resize channel busy".to_string()
                    }
                    async_mpsc::error::TrySendError::Closed(_) => {
                        "session resize channel closed".to_string()
                    }
                })?;
            touch_terminal_connection(pool, Some(&host_id));
        }
    }

    Ok(())
}

pub async fn terminal_disconnect(
    manager: &TerminalManager,
    session_id: String,
    _host_id: Option<String>,
) -> Result<(), String> {
    if let Some((_, handle)) = manager.sessions.remove(&session_id) {
        handle.signal_disconnect();
        cleanup_terminal_session_in_background(handle);
    }

    Ok(())
}

#[cfg(test)]
mod background_process_tests {
    #[cfg(unix)]
    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(super::shell_quote("mio's app"), "'mio'\\''s app'");
    }

    #[cfg(unix)]
    #[test]
    fn shell_quote_handles_empty_values() {
        assert_eq!(super::shell_quote(""), "''");
    }
}

#[cfg(test)]
mod emitter_tests {
    use super::*;
    use std::time::Duration;

    fn drain_until_disconnected(
        rx: &flume::Receiver<String>,
        timeout: Duration,
    ) -> (String, usize) {
        let deadline = Instant::now() + timeout;
        let mut payload = String::new();
        let mut eof_markers = 0usize;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for stream close; payload={payload:?}"
            );
            match rx.recv_timeout(remaining) {
                Ok(chunk) if chunk.is_empty() => eof_markers += 1,
                Ok(chunk) => payload.push_str(&chunk),
                Err(flume::RecvTimeoutError::Disconnected) => return (payload, eof_markers),
                Err(flume::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for stream close; payload={payload:?}");
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn emitter_flushes_buffer_and_closes_stream_on_eof() {
        let core = ops_core::Core::open_temp("term-emitter-eof").unwrap();
        let ctx = Ctx::new(core);
        let sid = format!("sid-eof-{}", uuid::Uuid::new_v4());
        let emitter = create_terminal_output_emitter(ctx.clone(), sid.clone());
        let rx = ctx.terminals.take(&sid).expect("terminal stream");

        emitter.emit("hello ".into());
        emitter.emit("world".into());
        emitter.emit_eof_async().await;

        let (payload, eof_markers) = drain_until_disconnected(&rx, Duration::from_secs(3));
        assert_eq!(payload, "hello world");
        assert_eq!(eof_markers, 1);

        // Verify DashMap entry was removed on close (re-opening creates a fresh claimable entry).
        ctx.terminals.open(&sid);
        assert!(
            ctx.terminals.take(&sid).is_some(),
            "DashMap entry should have been removed after close"
        );
        ctx.terminals.discard(&sid);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn emitter_flushes_buffer_and_closes_stream_on_sender_drop_or_abort() {
        let core = ops_core::Core::open_temp("term-emitter-drop").unwrap();
        let ctx = Ctx::new(core);
        let sid = format!("sid-drop-{}", uuid::Uuid::new_v4());
        let emitter = create_terminal_output_emitter(ctx.clone(), sid.clone());
        let rx = ctx.terminals.take(&sid).expect("terminal stream");

        emitter.emit("buffered-before-abort".into());
        // Simulate reader_abort dropping the emitter without sending explicit EOF.
        drop(emitter);

        let (payload, eof_markers) = drain_until_disconnected(&rx, Duration::from_secs(3));
        assert_eq!(payload, "buffered-before-abort");
        assert_eq!(eof_markers, 1);

        ctx.terminals.open(&sid);
        assert!(
            ctx.terminals.take(&sid).is_some(),
            "DashMap entry should have been removed after sender drop"
        );
        ctx.terminals.discard(&sid);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn emitter_closes_stream_and_notifies_receiver_even_when_queue_is_full() {
        let core = ops_core::Core::open_temp("term-emitter-full").unwrap();
        let ctx = Ctx::new(core);
        let sid = format!("sid-full-{}", uuid::Uuid::new_v4());
        let emitter = create_terminal_output_emitter(ctx.clone(), sid.clone());
        let rx = ctx.terminals.take(&sid).expect("terminal stream");

        // Fill the underlying terminal stream channel completely before dropping the emitter.
        for _ in 0..5000 {
            ctx.terminals.emit(&sid, "x".into());
        }
        drop(emitter);

        let (payload, _eof_markers) = drain_until_disconnected(&rx, Duration::from_secs(3));
        assert!(!payload.is_empty());

        ctx.terminals.open(&sid);
        assert!(
            ctx.terminals.take(&sid).is_some(),
            "DashMap entry should have been removed even when queue was full"
        );
        ctx.terminals.discard(&sid);
    }

    #[test]
    fn drain_valid_utf8_prefix_preserves_trailing_incomplete_multibyte_sequence() {
        let mut buf = Vec::new();
        // "你" (E4 BD A0) + "好" 前 2 字节 (E5 A5)
        buf.extend_from_slice(&[0xE4, 0xBD, 0xA0, 0xE5, 0xA5]);
        let part1 = drain_valid_utf8_prefix(&mut buf, false);
        assert_eq!(part1, "你");
        assert_eq!(buf, vec![0xE5, 0xA5]);

        // 拼接 "好" 第 3 字节 (BD)
        buf.push(0xBD);
        let part2 = drain_valid_utf8_prefix(&mut buf, false);
        assert_eq!(part2, "好");
        assert!(buf.is_empty());

        // 中间非法字节替换为 U+FFFD，末尾仍保留不完整多字节直到 flush_all
        let mut mixed = vec![0xFF, b'a', 0xF0, 0x9F];
        assert_eq!(drain_valid_utf8_prefix(&mut mixed, false), "\u{FFFD}a");
        assert_eq!(mixed, vec![0xF0, 0x9F]);
        assert_eq!(drain_valid_utf8_prefix(&mut mixed, true), "\u{FFFD}");
        assert!(mixed.is_empty());
    }

    #[test]
    fn parse_background_pid_output_ignores_profile_noise_and_uses_last_marker() {
        let noisy =
            "Welcome from profile!\n12345\n__OPSBATCH_BG_PID__=999\n__OPSBATCH_BG_PID__=4242\n";
        assert_eq!(parse_background_pid_output(noisy).unwrap(), 4242);
        assert!(parse_background_pid_output("only noise\n1234").is_err());
    }

    #[test]
    fn encode_powershell_command_produces_utf16le_base64() {
        // "hi" -> 0x68,0x00, 0x69,0x00 -> "aABpAA=="
        assert_eq!(encode_powershell_command("hi"), "aABpAA==");
    }

    #[test]
    fn resolve_background_log_file_rejects_unauthorized_outside_path_and_symlink() {
        let core = ops_core::Core::open_temp("term-bg-log").unwrap();
        let ctx = Ctx::new(core);
        let outside =
            std::env::temp_dir().join(format!("ops-bg-outside-{}.log", uuid::Uuid::new_v4()));
        assert!(resolve_background_log_file(&ctx, Some(outside.to_string_lossy().into())).is_err());

        // 默认无参数和位于 app data logs 下应当允许
        assert!(resolve_background_log_file(&ctx, None).is_ok());
        let inside = ctx.data_dir().join("logs").join("custom.log");
        assert!(resolve_background_log_file(&ctx, Some(inside.to_string_lossy().into())).is_ok());
    }
}
