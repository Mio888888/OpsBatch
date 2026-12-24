use crate::ctx::Ctx;
use std::collections::HashMap;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dashmap::DashMap;
use russh::{client, ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::ssh;
use ops_core::db::Database;

const FORWARD_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SOCKS5_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const FORWARD_BUFFER_SIZE: usize = 64 * 1024;
const MAX_FORWARD_CONCURRENT_STREAMS: usize = 128;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardType {
    Local,
    Remote,
    Dynamic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForwardConfig {
    pub forward_type: ForwardType,
    pub local_addr: String,
    pub remote_addr: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardStatus {
    Active,
    Suspended,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForwardEntry {
    pub id: String,
    pub host_id: String,
    pub config: ForwardConfig,
    pub status: ForwardStatus,
    pub error: Option<String>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub connected_at: Option<i64>,
}

// ---------------------------------------------------------------------------
// Session handle (non-blocking cancellation on shared global runtime)
// ---------------------------------------------------------------------------

struct ForwardSession {
    cancel_tx: watch::Sender<bool>,
    abort_handle: tokio::task::AbortHandle,
    _stream_limiter: Arc<Semaphore>,
}

impl ForwardSession {
    fn signal_stop(&self) {
        let _ = self.cancel_tx.send(true);
    }

    fn stop_with_grace_abort(self) {
        let _ = self.cancel_tx.send(true);
        let abort = self.abort_handle;
        ops_core::rt::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            abort.abort();
        });
    }
}

// ---------------------------------------------------------------------------
// ForwardManager
// ---------------------------------------------------------------------------

pub struct ForwardManager {
    sessions: DashMap<String, ForwardSession>,
    host_forwards: Mutex<HashMap<String, Vec<String>>>,
    /// Last known state of every forward, so a panel opened later shows real addresses and statuses.
    latest: DashMap<String, ForwardEntry>,
}

impl Default for ForwardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ForwardManager {
    pub fn new() -> Self {
        Self {
            sessions: DashMap::new(),
            host_forwards: Mutex::new(HashMap::new()),
            latest: DashMap::new(),
        }
    }
}

impl Drop for ForwardManager {
    fn drop(&mut self) {
        let ids: Vec<String> = self.sessions.iter().map(|r| r.key().clone()).collect();
        for id in ids {
            if let Some((_, session)) = self.sessions.remove(&id) {
                let _ = session.cancel_tx.send(true);
                session.abort_handle.abort();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct ForwardActivityTracker {
    started_at: std::time::Instant,
    last_activity_secs: AtomicU64,
    active_conns: AtomicUsize,
}

impl ForwardActivityTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started_at: std::time::Instant::now(),
            last_activity_secs: AtomicU64::new(0),
            active_conns: AtomicUsize::new(0),
        })
    }

    fn touch(&self) {
        self.last_activity_secs
            .store(self.started_at.elapsed().as_secs(), Ordering::Release);
    }

    fn has_active_or_recent_io(&self, idle_secs: u64) -> bool {
        if self.active_conns.load(Ordering::Acquire) > 0 {
            return true;
        }
        let now_secs = self.started_at.elapsed().as_secs();
        let last = self.last_activity_secs.load(Ordering::Acquire);
        now_secs.saturating_sub(last) < idle_secs
    }
}

struct ActiveConnGuard(Arc<ForwardActivityTracker>);

impl ActiveConnGuard {
    fn enter(tracker: Arc<ForwardActivityTracker>) -> Self {
        tracker.touch();
        tracker.active_conns.fetch_add(1, Ordering::AcqRel);
        Self(tracker)
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.touch();
        self.0.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SessionCleanupGuard {
    app: Arc<Ctx>,
    forward_id: String,
    cancel_tx: watch::Sender<bool>,
}

impl Drop for SessionCleanupGuard {
    fn drop(&mut self) {
        self.app
            .forwards
            .sessions
            .remove_if(&self.forward_id, |_, s| {
                s.cancel_tx.same_channel(&self.cancel_tx)
            });
    }
}

/// 严格解析 `host:port` 或 `[ipv6]:port`，拒绝缺失端口、端口 0、越界/非数字端口及空主机名。
fn parse_addr(addr: &str) -> Result<(String, u16), String> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return Err("地址不能为空".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| format!("IPv6 地址缺少闭合括号: {}", trimmed))?;
        let host = rest[..end].trim();
        if host.is_empty() {
            return Err(format!("主机名不能为空: {}", trimmed));
        }
        let after = &rest[end + 1..];
        let port_str = after
            .strip_prefix(':')
            .ok_or_else(|| format!("转发地址缺少端口: {}", trimmed))?;
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("无效端口号: {}", port_str))?;
        return Ok((host.to_string(), port));
    }

    if let Some(idx) = trimmed.rfind(':') {
        // 裸 IPv6 含多个冒号而未用方括号指定端口
        if trimmed[..idx].contains(':') {
            return Err(format!(
                "IPv6 转发地址必须采用 [ipv6]:port 格式: {}",
                trimmed
            ));
        }
        let host = trimmed[..idx].trim();
        if host.is_empty() {
            return Err(format!("主机名不能为空: {}", trimmed));
        }
        let port_str = &trimmed[idx + 1..];
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("无效端口号: {}", port_str))?;
        Ok((host.to_string(), port))
    } else {
        Err(format!("转发地址缺少端口号（格式 host:port）: {}", trimmed))
    }
}

/// 严格解析远程转发绑定地址（`-R`）：允许 `host:0`、`[ipv6]:0` 或 `host:1..=65535`，
/// 禁止将裸 IPv6 地址（如 `2001:db8::0`）误截断为动态端口绑定。
fn parse_remote_bind_addr(addr: &str) -> Result<(String, u32), String> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return Err("地址不能为空".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| format!("IPv6 地址缺少闭合括号: {}", trimmed))?;
        let host = rest[..end].trim();
        if host.is_empty() {
            return Err(format!("主机名不能为空: {}", trimmed));
        }
        let after = &rest[end + 1..];
        let port_str = after
            .strip_prefix(':')
            .ok_or_else(|| format!("转发地址缺少端口: {}", trimmed))?;
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("无效端口号: {}", port_str))?;
        return Ok((host.to_string(), port as u32));
    }

    if let Some(idx) = trimmed.rfind(':') {
        if trimmed[..idx].contains(':') {
            return Err(format!(
                "IPv6 转发地址必须采用 [ipv6]:port 格式: {}",
                trimmed
            ));
        }
        let host = trimmed[..idx].trim();
        if host.is_empty() {
            return Err(format!("主机名不能为空: {}", trimmed));
        }
        let port_str = &trimmed[idx + 1..];
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("无效端口号: {}", port_str))?;
        Ok((host.to_string(), port as u32))
    } else {
        Err(format!("转发地址缺少端口号（格式 host:port）: {}", trimmed))
    }
}

fn emit_status(app: &Arc<Ctx>, host_id: &str, entry: ForwardEntry) {
    app.forwards.latest.insert(entry.id.clone(), entry.clone());
    app.emit(&format!("forward-status:{}", host_id), entry);
}

// ---------------------------------------------------------------------------
// Bi-directional relay between TCP and SSH channel (with full TCP half-close & cancellation)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn relay_pair(
    (mut tcp_read, mut tcp_write): (
        tokio::net::tcp::OwnedReadHalf,
        tokio::net::tcp::OwnedWriteHalf,
    ),
    (mut ch_read, ch_write): (ChannelReadHalf, ChannelWriteHalf<client::Msg>),
    app: Arc<Ctx>,
    host_id: String,
    forward_id: String,
    shared_conn: ssh::SharedSshConnection,
    tracker: Arc<ForwardActivityTracker>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let _conn_guard = ActiveConnGuard::enter(tracker.clone());
    shared_conn.touch();
    let mut buf_up = bytes::BytesMut::with_capacity(FORWARD_BUFFER_SIZE);
    let mut sent: u64 = 0;
    let mut received: u64 = 0;
    let mut local_eof = false;
    let mut remote_eof = false;

    while !(local_eof && remote_eof) {
        // 确保存在剩余可写容量，防止容量耗尽时 `read_buf` 返回 Ok(0) 被误判为 EOF。
        if !local_eof && buf_up.capacity() == buf_up.len() {
            buf_up.reserve(FORWARD_BUFFER_SIZE);
        }
        tokio::select! {
            read_result = tcp_read.read_buf(&mut buf_up), if !local_eof => match read_result {
                Ok(0) => {
                    local_eof = true;
                    let _ = ch_write.eof().await;
                }
                Err(_) => break,
                Ok(n) => {
                    tracker.touch();
                    shared_conn.touch();
                    sent += n as u64;
                    let payload = buf_up.split_to(n).freeze();
                    if ch_write.data_bytes(payload).await.is_err() {
                        break;
                    }
                }
            },
            msg = ch_read.wait(), if !remote_eof => match msg {
                Some(ChannelMsg::Data { data }) => {
                    tracker.touch();
                    shared_conn.touch();
                    received += data.len() as u64;
                    if tcp_write.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Some(ChannelMsg::Eof) => {
                    remote_eof = true;
                    let _ = tcp_write.shutdown().await;
                }
                Some(ChannelMsg::Close) | None => break,
                _ => {}
            },
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    break;
                }
            }
        }
    }

    shared_conn.touch();
    app.emit(
        &format!("forward-stats:{}", host_id),
        serde_json::json!({
            "id": forward_id, "bytesSent": sent, "bytesReceived": received,
        }),
    );
    if !local_eof {
        let _ = ch_write.eof().await;
    }
    let _ = ch_write.close().await;
}

// ---------------------------------------------------------------------------
// Local forwarding (-L)
// ---------------------------------------------------------------------------

fn spawn_local_forward(
    app: Arc<Ctx>,
    forward_id: String,
    host_id: String,
    config: ForwardConfig,
    shared_conn: ssh::SharedSshConnection,
) -> ForwardSession {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_tx_loop = cancel_tx.clone();
    let stream_limiter = Arc::new(Semaphore::new(MAX_FORWARD_CONCURRENT_STREAMS));
    let join = ops_core::rt::spawn(local_forward_loop(
        app,
        forward_id,
        host_id,
        config,
        shared_conn,
        Arc::clone(&stream_limiter),
        cancel_tx_loop,
        cancel_rx,
    ));
    ForwardSession {
        cancel_tx,
        abort_handle: join.abort_handle(),
        _stream_limiter: stream_limiter,
    }
}

#[allow(clippy::too_many_arguments)]
async fn local_forward_loop(
    app: Arc<Ctx>,
    forward_id: String,
    host_id: String,
    config: ForwardConfig,
    shared_conn: ssh::SharedSshConnection,
    stream_limiter: Arc<Semaphore>,
    cancel_tx: watch::Sender<bool>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let _activity_guard = shared_conn.acquire_activity_guard();
    let _session_guard = SessionCleanupGuard {
        app: app.clone(),
        forward_id: forward_id.clone(),
        cancel_tx,
    };

    let (remote_host, remote_port) = match parse_addr(&config.remote_addr) {
        Ok(parsed) => parsed,
        Err(e) => {
            emit_status(
                &app,
                &host_id,
                err_entry(&forward_id, &host_id, &config, &e),
            );
            return;
        }
    };

    let local_addr: SocketAddr = match config.local_addr.parse() {
        Ok(a) => a,
        Err(e) => {
            emit_status(
                &app,
                &host_id,
                err_entry(&forward_id, &host_id, &config, &format!("addr: {}", e)),
            );
            return;
        }
    };

    let listener = match tokio::net::TcpListener::bind(local_addr).await {
        Ok(l) => l,
        Err(e) => {
            emit_status(
                &app,
                &host_id,
                err_entry(&forward_id, &host_id, &config, &format!("bind: {}", e)),
            );
            return;
        }
    };

    let connected_at = chrono::Utc::now().timestamp();
    emit_status(
        &app,
        &host_id,
        ForwardEntry {
            id: forward_id.clone(),
            host_id: host_id.clone(),
            config: config.clone(),
            status: ForwardStatus::Active,
            error: None,
            bytes_sent: 0,
            bytes_received: 0,
            connected_at: Some(connected_at),
        },
    );

    let tracker = ForwardActivityTracker::new();
    let idle_sleep = tokio::time::sleep_until(Instant::now() + FORWARD_IDLE_TIMEOUT);
    tokio::pin!(idle_sleep);
    let mut stop_reason = "stopped";
    let mut relays = JoinSet::new();

    loop {
        tokio::select! {
            result = listener.accept() => match result {
                Ok((tcp, _)) => {
                    let Ok(permit) = Arc::clone(&stream_limiter).try_acquire_owned() else {
                        drop(tcp);
                        continue;
                    };
                    tracker.touch();
                    shared_conn.touch();
                    idle_sleep.as_mut().reset(Instant::now() + FORWARD_IDLE_TIMEOUT);
                    let conn = shared_conn.clone();
                    let rh = remote_host.clone();
                    let app_c = app.clone();
                    let hid = host_id.clone();
                    let fid = forward_id.clone();
                    let trk = tracker.clone();
                    let rx = cancel_rx.clone();
                    relays.spawn(async move {
                        let _permit = permit;
                        let channel = match tokio::time::timeout(
                            FORWARD_CONNECT_TIMEOUT,
                            conn.open_direct_tcpip_channel_async(&rh, remote_port as u32),
                        )
                        .await
                        {
                            Ok(Ok(ch)) => ch,
                            _ => return,
                        };
                        let (ch_read, ch_write) = channel.split();
                        let (tcp_read, tcp_write) = tcp.into_split();
                        relay_pair((tcp_read, tcp_write), (ch_read, ch_write), app_c, hid, fid, conn, trk, rx).await;
                    });
                }
                Err(_) => break,
            },
            Some(_) = relays.join_next(), if !relays.is_empty() => {}
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    break;
                }
            },
            _ = &mut idle_sleep => {
                if tracker.has_active_or_recent_io(FORWARD_IDLE_TIMEOUT.as_secs()) {
                    idle_sleep.as_mut().reset(Instant::now() + FORWARD_IDLE_TIMEOUT);
                } else {
                    stop_reason = "idle timeout";
                    break;
                }
            },
        }
    }

    relays.shutdown().await;

    emit_status(
        &app,
        &host_id,
        ForwardEntry {
            id: forward_id,
            host_id: host_id.clone(),
            config,
            status: ForwardStatus::Suspended,
            error: Some(stop_reason.into()),
            bytes_sent: 0,
            bytes_received: 0,
            connected_at: Some(connected_at),
        },
    );
}

// ---------------------------------------------------------------------------
// Dynamic SOCKS5 forwarding (-D)
// ---------------------------------------------------------------------------

fn spawn_dynamic_forward(
    app: Arc<Ctx>,
    forward_id: String,
    host_id: String,
    config: ForwardConfig,
    shared_conn: ssh::SharedSshConnection,
) -> ForwardSession {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_tx_loop = cancel_tx.clone();
    let stream_limiter = Arc::new(Semaphore::new(MAX_FORWARD_CONCURRENT_STREAMS));
    let join = ops_core::rt::spawn(dynamic_forward_loop(
        app,
        forward_id,
        host_id,
        config,
        shared_conn,
        Arc::clone(&stream_limiter),
        cancel_tx_loop,
        cancel_rx,
    ));
    ForwardSession {
        cancel_tx,
        abort_handle: join.abort_handle(),
        _stream_limiter: stream_limiter,
    }
}

#[allow(clippy::too_many_arguments)]
async fn dynamic_forward_loop(
    app: Arc<Ctx>,
    forward_id: String,
    host_id: String,
    config: ForwardConfig,
    shared_conn: ssh::SharedSshConnection,
    stream_limiter: Arc<Semaphore>,
    cancel_tx: watch::Sender<bool>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let _activity_guard = shared_conn.acquire_activity_guard();
    let _session_guard = SessionCleanupGuard {
        app: app.clone(),
        forward_id: forward_id.clone(),
        cancel_tx,
    };

    let local_addr: SocketAddr = match config.local_addr.parse() {
        Ok(a) => a,
        Err(e) => {
            emit_status(
                &app,
                &host_id,
                err_entry(&forward_id, &host_id, &config, &format!("addr: {}", e)),
            );
            return;
        }
    };
    if !local_addr.ip().is_loopback() {
        emit_status(
            &app,
            &host_id,
            err_entry(
                &forward_id,
                &host_id,
                &config,
                "无认证 SOCKS5 仅允许绑定回环地址（127.0.0.1 / ::1）",
            ),
        );
        return;
    }

    let listener = match tokio::net::TcpListener::bind(local_addr).await {
        Ok(l) => l,
        Err(e) => {
            emit_status(
                &app,
                &host_id,
                err_entry(&forward_id, &host_id, &config, &format!("bind: {}", e)),
            );
            return;
        }
    };

    let connected_at = chrono::Utc::now().timestamp();
    emit_status(
        &app,
        &host_id,
        ForwardEntry {
            id: forward_id.clone(),
            host_id: host_id.clone(),
            config: config.clone(),
            status: ForwardStatus::Active,
            error: None,
            bytes_sent: 0,
            bytes_received: 0,
            connected_at: Some(connected_at),
        },
    );

    let tracker = ForwardActivityTracker::new();
    let idle_sleep = tokio::time::sleep_until(Instant::now() + FORWARD_IDLE_TIMEOUT);
    tokio::pin!(idle_sleep);
    let mut stop_reason = "stopped";
    let mut relays = JoinSet::new();

    loop {
        tokio::select! {
            result = listener.accept() => match result {
                Ok((tcp, _)) => {
                    let Ok(permit) = Arc::clone(&stream_limiter).try_acquire_owned() else {
                        drop(tcp);
                        continue;
                    };
                    tracker.touch();
                    shared_conn.touch();
                    idle_sleep.as_mut().reset(Instant::now() + FORWARD_IDLE_TIMEOUT);
                    let conn = shared_conn.clone();
                    let trk = tracker.clone();
                    let rx = cancel_rx.clone();
                    let app_c = app.clone();
                    let fid = forward_id.clone();
                    let hid = host_id.clone();
                    relays.spawn(async move {
                        let _permit = permit;
                        socks5_connect_and_relay(tcp, conn, app_c, fid, hid, trk, rx).await;
                    });
                }
                Err(_) => break,
            },
            Some(_) = relays.join_next(), if !relays.is_empty() => {}
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    break;
                }
            },
            _ = &mut idle_sleep => {
                if tracker.has_active_or_recent_io(FORWARD_IDLE_TIMEOUT.as_secs()) {
                    idle_sleep.as_mut().reset(Instant::now() + FORWARD_IDLE_TIMEOUT);
                } else {
                    stop_reason = "idle timeout";
                    break;
                }
            },
        }
    }

    relays.shutdown().await;

    emit_status(
        &app,
        &host_id,
        ForwardEntry {
            id: forward_id,
            host_id: host_id.clone(),
            config,
            status: ForwardStatus::Suspended,
            error: Some(stop_reason.into()),
            bytes_sent: 0,
            bytes_received: 0,
            connected_at: Some(connected_at),
        },
    );
}

/// Execute RFC 1928 SOCKS5 method negotiation and CONNECT request parsing using `read_exact`.
async fn socks5_handshake<S>(stream: &mut S) -> Result<(String, u16), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut greeting = [0u8; 2];
    stream
        .read_exact(&mut greeting)
        .await
        .map_err(|e| format!("socks5 greeting: {}", e))?;
    if greeting[0] != 0x05 {
        return Err("unsupported socks version".to_string());
    }
    let nmethods = greeting[1] as usize;
    let mut methods = vec![0u8; nmethods];
    stream
        .read_exact(&mut methods)
        .await
        .map_err(|e| format!("socks5 methods: {}", e))?;
    if !methods.contains(&0x00) {
        let _ = stream.write_all(&[0x05, 0xFF]).await;
        return Err("no acceptable socks5 auth method".to_string());
    }
    stream
        .write_all(&[0x05, 0x00])
        .await
        .map_err(|e| format!("socks5 auth reply: {}", e))?;

    let mut req_hdr = [0u8; 4];
    stream
        .read_exact(&mut req_hdr)
        .await
        .map_err(|e| format!("socks5 request header: {}", e))?;
    if req_hdr[0] != 0x05 || req_hdr[1] != 0x01 {
        let _ = stream
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err("unsupported socks5 command".to_string());
    }

    let target_host = match req_hdr[3] {
        0x01 => {
            let mut addr = [0u8; 4];
            stream
                .read_exact(&mut addr)
                .await
                .map_err(|e| format!("socks5 ipv4: {}", e))?;
            format!("{}.{}.{}.{}", addr[0], addr[1], addr[2], addr[3])
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            stream
                .read_exact(&mut len_buf)
                .await
                .map_err(|e| format!("socks5 domain len: {}", e))?;
            if len_buf[0] == 0 {
                let _ = stream
                    .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                return Err("empty socks5 domain".to_string());
            }
            let mut domain = vec![0u8; len_buf[0] as usize];
            stream
                .read_exact(&mut domain)
                .await
                .map_err(|e| format!("socks5 domain: {}", e))?;
            String::from_utf8(domain).map_err(|_| "invalid utf-8 domain in socks5".to_string())?
        }
        0x04 => {
            let mut addr = [0u8; 16];
            stream
                .read_exact(&mut addr)
                .await
                .map_err(|e| format!("socks5 ipv6: {}", e))?;
            Ipv6Addr::from(addr).to_string()
        }
        _ => {
            let _ = stream
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err("unsupported socks5 atyp".to_string());
        }
    };

    let mut port_buf = [0u8; 2];
    stream
        .read_exact(&mut port_buf)
        .await
        .map_err(|e| format!("socks5 port: {}", e))?;
    let target_port = u16::from_be_bytes(port_buf);
    if target_port == 0 {
        let _ = stream
            .write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err("invalid socks5 target port 0".to_string());
    }
    Ok((target_host, target_port))
}

async fn socks5_connect_and_relay(
    mut stream: tokio::net::TcpStream,
    shared_conn: ssh::SharedSshConnection,
    app: Arc<Ctx>,
    forward_id: String,
    host_id: String,
    tracker: Arc<ForwardActivityTracker>,
    cancel_rx: watch::Receiver<bool>,
) {
    let (target_host, target_port) =
        match tokio::time::timeout(SOCKS5_HANDSHAKE_TIMEOUT, socks5_handshake(&mut stream)).await {
            Ok(Ok(target)) => target,
            _ => return,
        };

    let channel = match tokio::time::timeout(
        FORWARD_CONNECT_TIMEOUT,
        shared_conn.open_direct_tcpip_channel_async(&target_host, target_port as u32),
    )
    .await
    {
        Ok(Ok(ch)) => ch,
        _ => {
            let _ = stream
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return;
        }
    };
    if stream
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .is_err()
    {
        return;
    }

    let (ch_read, ch_write) = channel.split();
    let (tcp_read, tcp_write) = stream.into_split();
    relay_pair(
        (tcp_read, tcp_write),
        (ch_read, ch_write),
        app,
        host_id,
        forward_id,
        shared_conn,
        tracker,
        cancel_rx,
    )
    .await;
}

// ---------------------------------------------------------------------------
// Remote forwarding (-R)
// ---------------------------------------------------------------------------

fn spawn_remote_forward(
    app: Arc<Ctx>,
    forward_id: String,
    host_id: String,
    config: ForwardConfig,
    shared_conn: ssh::SharedSshConnection,
) -> ForwardSession {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_tx_loop = cancel_tx.clone();
    let stream_limiter = Arc::new(Semaphore::new(MAX_FORWARD_CONCURRENT_STREAMS));
    let join = ops_core::rt::spawn(remote_forward_loop(
        app,
        forward_id,
        host_id,
        config,
        shared_conn,
        Arc::clone(&stream_limiter),
        cancel_tx_loop,
        cancel_rx,
    ));
    ForwardSession {
        cancel_tx,
        abort_handle: join.abort_handle(),
        _stream_limiter: stream_limiter,
    }
}

#[allow(clippy::too_many_arguments)]
async fn remote_forward_loop(
    app: Arc<Ctx>,
    forward_id: String,
    host_id: String,
    config: ForwardConfig,
    shared_conn: ssh::SharedSshConnection,
    stream_limiter: Arc<Semaphore>,
    cancel_tx: watch::Sender<bool>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let _activity_guard = shared_conn.acquire_activity_guard();
    let _session_guard = SessionCleanupGuard {
        app: app.clone(),
        forward_id: forward_id.clone(),
        cancel_tx,
    };

    // 远程绑定地址允许 host:0、`[ipv6]:0` 或 `host:1..=65535`，严格拒绝裸 IPv6 地址
    let (remote_host, remote_port): (String, u32) =
        match parse_remote_bind_addr(&config.remote_addr) {
            Ok(parsed) => parsed,
            Err(e) => {
                emit_status(
                    &app,
                    &host_id,
                    err_entry(&forward_id, &host_id, &config, &e),
                );
                return;
            }
        };

    let (bound_port, mut incoming_rx) = match shared_conn
        .register_remote_forward_async(&remote_host, remote_port)
        .await
    {
        Ok(res) => res,
        Err(e) => {
            emit_status(
                &app,
                &host_id,
                err_entry(
                    &forward_id,
                    &host_id,
                    &config,
                    &format!("tcpip_forward: {}", e),
                ),
            );
            return;
        }
    };

    let connected_at = chrono::Utc::now().timestamp();
    emit_status(
        &app,
        &host_id,
        ForwardEntry {
            id: forward_id.clone(),
            host_id: host_id.clone(),
            config: config.clone(),
            status: ForwardStatus::Active,
            error: None,
            bytes_sent: 0,
            bytes_received: 0,
            connected_at: Some(connected_at),
        },
    );

    let local_target = config.local_addr.clone();
    let tracker = ForwardActivityTracker::new();
    let idle_sleep = tokio::time::sleep_until(Instant::now() + FORWARD_IDLE_TIMEOUT);
    tokio::pin!(idle_sleep);
    let mut stop_reason = "stopped";
    let mut relays = JoinSet::new();

    loop {
        tokio::select! {
            incoming = incoming_rx.recv() => match incoming {
                Some(channel) => {
                    let Ok(permit) = Arc::clone(&stream_limiter).try_acquire_owned() else {
                        let _ = channel.close().await;
                        continue;
                    };
                    tracker.touch();
                    shared_conn.touch();
                    idle_sleep.as_mut().reset(Instant::now() + FORWARD_IDLE_TIMEOUT);
                    let target = local_target.clone();
                    let app_c = app.clone();
                    let hid = host_id.clone();
                    let fid = forward_id.clone();
                    let conn = shared_conn.clone();
                    let trk = tracker.clone();
                    let rx = cancel_rx.clone();
                    relays.spawn(async move {
                        let _permit = permit;
                        let tcp = match tokio::time::timeout(
                            FORWARD_CONNECT_TIMEOUT,
                            tokio::net::TcpStream::connect(&target),
                        )
                        .await
                        {
                            Ok(Ok(stream)) => stream,
                            _ => {
                                let _ = channel.close().await;
                                return;
                            }
                        };
                        let (ch_read, ch_write) = channel.split();
                        let (tcp_read, tcp_write) = tcp.into_split();
                        relay_pair((tcp_read, tcp_write), (ch_read, ch_write), app_c, hid, fid, conn, trk, rx).await;
                    });
                }
                None => break,
            },
            Some(_) = relays.join_next(), if !relays.is_empty() => {}
            changed = cancel_rx.changed() => {
                if changed.is_err() || *cancel_rx.borrow() {
                    break;
                }
            },
            _ = &mut idle_sleep => {
                if tracker.has_active_or_recent_io(FORWARD_IDLE_TIMEOUT.as_secs()) {
                    idle_sleep.as_mut().reset(Instant::now() + FORWARD_IDLE_TIMEOUT);
                } else {
                    stop_reason = "idle timeout";
                    break;
                }
            },
        }
    }

    relays.shutdown().await;
    let _ = shared_conn
        .unregister_remote_forward_async(&remote_host, bound_port)
        .await;

    emit_status(
        &app,
        &host_id,
        ForwardEntry {
            id: forward_id,
            host_id: host_id.clone(),
            config,
            status: ForwardStatus::Suspended,
            error: Some(stop_reason.into()),
            bytes_sent: 0,
            bytes_received: 0,
            connected_at: Some(connected_at),
        },
    );
}

// ---------------------------------------------------------------------------
// Helper to create error entry
// ---------------------------------------------------------------------------

fn err_entry(id: &str, host_id: &str, config: &ForwardConfig, error: &str) -> ForwardEntry {
    ForwardEntry {
        id: id.to_string(),
        host_id: host_id.to_string(),
        config: config.clone(),
        status: ForwardStatus::Error,
        error: Some(error.to_string()),
        bytes_sent: 0,
        bytes_received: 0,
        connected_at: None,
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------
pub fn forward_list(
    manager: &ForwardManager,
    host_id: String,
) -> Result<Vec<ForwardEntry>, String> {
    let host_forwards = manager.host_forwards.lock().map_err(|e| e.to_string())?;
    let ids = host_forwards.get(&host_id).cloned().unwrap_or_default();
    drop(host_forwards);

    Ok(ids
        .into_iter()
        .filter_map(|id| manager.latest.get(&id).map(|e| e.value().clone()))
        .collect())
}

pub fn forward_add(
    app: Arc<Ctx>,
    db: &Database,
    pool: &ssh::SshConnectionRegistry,
    manager: &ForwardManager,
    host_id: String,
    config: ForwardConfig,
) -> Result<ForwardEntry, String> {
    match config.forward_type {
        ForwardType::Local => {
            let _: SocketAddr = config
                .local_addr
                .parse()
                .map_err(|e| format!("本地监听地址无效: {}", e))?;
            parse_addr(&config.remote_addr)?;
        }
        ForwardType::Dynamic => {
            let local_addr: SocketAddr = config
                .local_addr
                .parse()
                .map_err(|e| format!("SOCKS5 监听地址无效: {}", e))?;
            if !local_addr.ip().is_loopback() {
                return Err("无认证 SOCKS5 仅允许绑定回环地址（127.0.0.1 / ::1）".to_string());
            }
        }
        ForwardType::Remote => {
            parse_remote_bind_addr(&config.remote_addr)?;
            parse_addr(&config.local_addr)?;
        }
    }

    let forward_id = uuid::Uuid::new_v4().to_string();
    let mut batch = crate::hosts::load_hosts_batch(db, pool, std::slice::from_ref(&host_id))?;
    let (_, _, ssh_config, jump_configs) = batch
        .pop()
        .ok_or_else(|| format!("host {} not found", host_id))?;
    let shared_conn = if jump_configs.is_empty() {
        pool.get_shared_connection(&host_id, &ssh_config, 10)?
    } else {
        pool.get_shared_connection_via_jump(&host_id, &ssh_config, &jump_configs, 10)?
    };

    let session = match config.forward_type {
        ForwardType::Local => spawn_local_forward(
            app,
            forward_id.clone(),
            host_id.clone(),
            config.clone(),
            shared_conn,
        ),
        ForwardType::Remote => spawn_remote_forward(
            app,
            forward_id.clone(),
            host_id.clone(),
            config.clone(),
            shared_conn,
        ),
        ForwardType::Dynamic => spawn_dynamic_forward(
            app,
            forward_id.clone(),
            host_id.clone(),
            config.clone(),
            shared_conn,
        ),
    };

    manager.sessions.insert(forward_id.clone(), session);

    {
        let mut host_forwards = manager.host_forwards.lock().map_err(|e| e.to_string())?;
        host_forwards
            .entry(host_id.clone())
            .or_default()
            .push(forward_id.clone());
    }

    let entry = ForwardEntry {
        id: forward_id.clone(),
        host_id,
        config,
        status: ForwardStatus::Active,
        error: None,
        bytes_sent: 0,
        bytes_received: 0,
        connected_at: Some(chrono::Utc::now().timestamp()),
    };
    // A failure already reported by the forward task (e.g. port in use) wins over this optimistic entry.
    manager
        .latest
        .entry(forward_id)
        .or_insert_with(|| entry.clone());
    Ok(manager
        .latest
        .get(&entry.id)
        .map(|e| e.value().clone())
        .unwrap_or(entry))
}

pub fn forward_remove(
    manager: &ForwardManager,
    host_id: String,
    forward_id: String,
) -> Result<(), String> {
    if let Some((_, session)) = manager.sessions.remove(&forward_id) {
        session.stop_with_grace_abort();
    }
    manager.latest.remove(&forward_id);
    {
        let mut host_forwards = manager.host_forwards.lock().map_err(|e| e.to_string())?;
        if let Some(ids) = host_forwards.get_mut(&host_id) {
            ids.retain(|id| id != &forward_id);
        }
    }
    Ok(())
}

pub fn forward_stop(
    manager: &ForwardManager,
    _host_id: String,
    forward_id: String,
) -> Result<(), String> {
    if let Some(session) = manager.sessions.get(&forward_id) {
        session.signal_stop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_addr_handles_ipv4_hostname_and_bracketed_ipv6() {
        assert_eq!(
            parse_addr("127.0.0.1:8080").unwrap(),
            ("127.0.0.1".into(), 8080)
        );
        assert_eq!(
            parse_addr("example.com:443").unwrap(),
            ("example.com".into(), 443)
        );
        assert_eq!(parse_addr("[::1]:8443").unwrap(), ("::1".into(), 8443));
        assert!(parse_addr("[2001:db8::1]").is_err());
        assert!(parse_addr("::1").is_err());
        assert!(parse_addr("127.0.0.1:0").is_err());
        assert!(parse_addr("127.0.0.1:99999").is_err());
        assert!(parse_addr("db:abc").is_err());
    }

    #[test]
    fn parse_remote_bind_addr_supports_port_zero_and_rejects_bare_ipv6() {
        assert_eq!(
            parse_remote_bind_addr("0.0.0.0:0").unwrap(),
            ("0.0.0.0".into(), 0)
        );
        assert_eq!(
            parse_remote_bind_addr("[::1]:0").unwrap(),
            ("::1".into(), 0)
        );
        assert_eq!(
            parse_remote_bind_addr("[::]:8080").unwrap(),
            ("::".into(), 8080)
        );
        assert_eq!(
            parse_remote_bind_addr("127.0.0.1:9000").unwrap(),
            ("127.0.0.1".into(), 9000)
        );
        // 裸 IPv6 地址（即使以 :0 结尾）必须被拒绝，不能误截断
        assert!(parse_remote_bind_addr("2001:db8::0").is_err());
        assert!(parse_remote_bind_addr("::0").is_err());
        assert!(parse_remote_bind_addr("::1").is_err());
    }

    #[test]
    fn socks5_handshake_handles_fragmented_reads_and_ipv6() {
        ops_core::rt::block_on(async {
            let (mut client, mut server) = tokio::io::duplex(256);
            let server_task = tokio::spawn(async move { socks5_handshake(&mut server).await });

            // Send greeting 1 byte at a time to verify read_exact framing.
            for byte in [0x05u8, 0x02, 0x02, 0x00] {
                client.write_all(&[byte]).await.unwrap();
            }
            let mut auth_resp = [0u8; 2];
            client.read_exact(&mut auth_resp).await.unwrap();
            assert_eq!(auth_resp, [0x05, 0x00]);

            // Send IPv6 CONNECT request for [2001:db8::1]:443 fragmented 1 byte at a time.
            let ipv6: Ipv6Addr = "2001:db8::1".parse().unwrap();
            let mut req = vec![0x05, 0x01, 0x00, 0x04];
            req.extend_from_slice(&ipv6.octets());
            req.extend_from_slice(&443u16.to_be_bytes());
            for byte in req {
                client.write_all(&[byte]).await.unwrap();
            }

            let (host, port) = server_task.await.unwrap().unwrap();
            assert_eq!(host, "2001:db8::1");
            assert_eq!(port, 443);
        });
    }
}
