mod host_key;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use dashmap::DashMap;
use russh::keys::ssh_key;
use russh::{
    cipher, client, compression, kex, mac, Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf,
    Preferred,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

use host_key::HostKeyVerifier;
pub use host_key::{
    confirm_host_key_change, endpoint_host_key_id, pending_host_key_change, scoped_host_key_id,
    HostKeyChange,
};

pub(crate) type RemoteForwardTable =
    Arc<DashMap<(String, u32), tokio::sync::mpsc::Sender<Channel<client::Msg>>>>;

#[derive(Clone, Serialize, Deserialize)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_type: String,
    pub password: Option<String>,
    pub private_key: Option<String>,
    pub proxy: Option<ProxySettings>,
}

impl std::fmt::Debug for SshConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("auth_type", &self.auth_type)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field(
                "private_key",
                &self.private_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("proxy", &self.proxy)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProxyType {
    Http,
    Socks5,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxySettings {
    pub enabled: bool,
    #[serde(rename = "type")]
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxySettings")
            .field("enabled", &self.enabled)
            .field("proxy_type", &self.proxy_type)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl ProxySettings {
    fn enabled_endpoint(&self) -> Option<(&str, u16)> {
        if !self.enabled || self.host.trim().is_empty() || self.port == 0 {
            return None;
        }
        Some((self.host.trim(), self.port))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub success: bool,
    pub output: String,
    pub exit_code: i32,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferResult {
    pub host: String,
    pub success: bool,
    pub error: Option<String>,
    pub file_size: u64,
    pub duration_ms: u64,
}

pub struct ClientHandler {
    verifier: HostKeyVerifier,
    remote_forwards: RemoteForwardTable,
}

impl ClientHandler {
    #[cfg(test)]
    fn new(
        endpoint_key: impl Into<String>,
        legacy_host_id: Option<String>,
        remote_forwards: RemoteForwardTable,
    ) -> Self {
        Self {
            verifier: HostKeyVerifier::new(endpoint_key, legacy_host_id),
            remote_forwards,
        }
    }
}

fn build_ssh_client_config() -> client::Config {
    client::Config {
        preferred: Preferred {
            kex: Cow::Borrowed(&[
                kex::CURVE25519,
                kex::CURVE25519_PRE_RFC_8731,
                kex::ECDH_SHA2_NISTP256,
                kex::ECDH_SHA2_NISTP384,
                kex::ECDH_SHA2_NISTP521,
                kex::DH_GEX_SHA256,
                kex::DH_G18_SHA512,
                kex::DH_G17_SHA512,
                kex::DH_G16_SHA512,
                kex::DH_G15_SHA512,
                kex::DH_G14_SHA256,
                kex::EXTENSION_SUPPORT_AS_CLIENT,
                kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
            ]),
            key: Cow::Borrowed(&[
                ssh_key::Algorithm::Ed25519,
                ssh_key::Algorithm::Ecdsa {
                    curve: ssh_key::EcdsaCurve::NistP256,
                },
                ssh_key::Algorithm::Ecdsa {
                    curve: ssh_key::EcdsaCurve::NistP384,
                },
                ssh_key::Algorithm::Ecdsa {
                    curve: ssh_key::EcdsaCurve::NistP521,
                },
                ssh_key::Algorithm::Rsa {
                    hash: Some(ssh_key::HashAlg::Sha512),
                },
                ssh_key::Algorithm::Rsa {
                    hash: Some(ssh_key::HashAlg::Sha256),
                },
            ]),
            cipher: Cow::Borrowed(&[
                cipher::CHACHA20_POLY1305,
                cipher::AES_256_GCM,
                cipher::AES_128_GCM,
                cipher::AES_256_CTR,
                cipher::AES_192_CTR,
                cipher::AES_128_CTR,
            ]),
            mac: Cow::Borrowed(&[
                mac::HMAC_SHA512_ETM,
                mac::HMAC_SHA256_ETM,
                mac::HMAC_SHA512,
                mac::HMAC_SHA256,
            ]),
            compression: Cow::Borrowed(&[compression::NONE]),
        },
        keepalive_interval: Some(std::time::Duration::from_secs(15)),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    }
}

fn resolve_socket_addrs(host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>, String> {
    let host = host.trim();
    // 直接使用元组 (host, port).to_socket_addrs()，原生兼容裸 IPv6 与域名解析
    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS解析失败 {}:{}: {}", host, port, e))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("未找到地址: {}:{}", host, port));
    }
    Ok(addrs)
}

fn connect_tcp_endpoint(host: &str, port: u16, timeout_secs: u64) -> Result<TcpStream, String> {
    let addrs = resolve_socket_addrs(host, port)?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut last_err = String::from("未找到可用地址");
    for socket_addr in addrs {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(format!("TCP连接超时 ({}s)", timeout_secs));
        };
        match TcpStream::connect_timeout(&socket_addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("TCP连接失败: {}", last_err))
}

fn connect_tcp_for_ssh(config: &SshConfig, timeout_secs: u64) -> Result<TcpStream, String> {
    connect_tcp_stream(
        &config.host,
        config.port,
        config.proxy.clone(),
        timeout_secs,
    )
}

pub fn connect_tcp_stream(
    host: &str,
    port: u16,
    proxy: Option<ProxySettings>,
    timeout_secs: u64,
) -> Result<TcpStream, String> {
    let config = SshConfig {
        host: host.to_string(),
        port,
        username: String::new(),
        auth_type: "password".to_string(),
        password: None,
        private_key: None,
        proxy,
    };

    match config
        .proxy
        .as_ref()
        .and_then(ProxySettings::enabled_endpoint)
    {
        Some(_) => connect_tcp_via_proxy(&config, timeout_secs),
        None => connect_tcp_endpoint(host, port, timeout_secs),
    }
}

fn apply_proxy_io_deadline(tcp: &TcpStream, deadline: Instant) -> Result<(), String> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "代理握手超时".to_string())?;
    tcp.set_read_timeout(Some(remaining))
        .map_err(|e| format!("设置代理读取超时失败: {}", e))?;
    tcp.set_write_timeout(Some(remaining))
        .map_err(|e| format!("设置代理写入超时失败: {}", e))?;
    Ok(())
}

fn connect_tcp_via_proxy(config: &SshConfig, timeout_secs: u64) -> Result<TcpStream, String> {
    let proxy = config
        .proxy
        .as_ref()
        .ok_or_else(|| "代理配置缺失".to_string())?;
    let (proxy_host, proxy_port) = proxy
        .enabled_endpoint()
        .ok_or_else(|| "代理配置不完整".to_string())?;
    let safe_timeout = timeout_secs.max(1);
    let deadline = Instant::now() + Duration::from_secs(safe_timeout);
    let mut tcp = connect_tcp_endpoint(proxy_host, proxy_port, safe_timeout)
        .map_err(|e| format!("代理 {}:{} 连接失败: {}", proxy_host, proxy_port, e))?;
    apply_proxy_io_deadline(&tcp, deadline)?;

    match proxy.proxy_type {
        ProxyType::Http => establish_http_proxy_tunnel(&mut tcp, config, proxy, deadline)?,
        ProxyType::Socks5 => establish_socks5_proxy_tunnel(&mut tcp, config, proxy, deadline)?,
    }

    tcp.set_read_timeout(None)
        .map_err(|e| format!("清理代理读取超时失败: {}", e))?;
    tcp.set_write_timeout(None)
        .map_err(|e| format!("清理代理写入超时失败: {}", e))?;
    Ok(tcp)
}

fn establish_http_proxy_tunnel(
    tcp: &mut TcpStream,
    config: &SshConfig,
    proxy: &ProxySettings,
    deadline: Instant,
) -> Result<(), String> {
    let host = config.host.trim();
    if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("目标主机名包含非法字符".to_string());
    }
    // RFC 7230: 裸 IPv6 地址必须使用方括号包裹
    let target = if host.contains(':') && !host.starts_with('[') {
        format!("[{}]:{}", host, config.port)
    } else {
        format!("{}:{}", host, config.port)
    };
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(username) = proxy.username.as_deref().filter(|value| !value.is_empty()) {
        let password = proxy.password.as_deref().unwrap_or("");
        let token = BASE64.encode(format!("{username}:{password}"));
        request.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    request.push_str("\r\n");
    apply_proxy_io_deadline(tcp, deadline)?;
    tcp.write_all(request.as_bytes())
        .map_err(|e| format!("HTTP 代理请求失败: {}", e))?;

    let mut response = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    let mut complete = false;
    // 循环前设置一次套接字超时，避免逐字节读取反复调用 setsockopt
    apply_proxy_io_deadline(tcp, deadline)?;
    while response.len() < 8192 {
        if Instant::now() >= deadline {
            return Err("代理握手超时".to_string());
        }
        tcp.read_exact(&mut byte)
            .map_err(|e| format!("HTTP 代理响应读取失败: {}", e))?;
        response.push(byte[0]);
        if response.ends_with(b"\r\n\r\n") {
            complete = true;
            break;
        }
    }
    if !complete {
        return Err("HTTP 代理响应头过长或未正常结束".to_string());
    }
    let response_text = String::from_utf8_lossy(&response);
    let status_line = response_text.lines().next().unwrap_or_default().trim();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let code = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") || code != "200" {
        return Err(format!("HTTP 代理 CONNECT 失败: {}", status_line));
    }
    Ok(())
}

/// 依据 RFC 1928 构建 SOCKS5 CONNECT 请求：IPv4 使用 `ATYP=0x01`，IPv6 使用 `ATYP=0x04`，域名使用 `ATYP=0x03`。
fn build_socks5_connect_request(host: &str, port: u16) -> Result<Vec<u8>, String> {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("目标主机名包含非法字符".to_string());
    }
    let bare_host = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let mut request = Vec::with_capacity(7 + bare_host.len());
    request.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ipv4) = bare_host.parse::<std::net::Ipv4Addr>() {
        request.push(0x01);
        request.extend_from_slice(&ipv4.octets());
    } else if let Ok(ipv6) = bare_host.parse::<std::net::Ipv6Addr>() {
        request.push(0x04);
        request.extend_from_slice(&ipv6.octets());
    } else {
        let host_bytes = bare_host.as_bytes();
        if host_bytes.len() > u8::MAX as usize {
            return Err("目标主机名过长，SOCKS5 无法连接".to_string());
        }
        request.push(0x03);
        request.push(host_bytes.len() as u8);
        request.extend_from_slice(host_bytes);
    }
    request.extend_from_slice(&port.to_be_bytes());
    Ok(request)
}

fn establish_socks5_proxy_tunnel(
    tcp: &mut TcpStream,
    config: &SshConfig,
    proxy: &ProxySettings,
    deadline: Instant,
) -> Result<(), String> {
    let needs_auth = proxy
        .username
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let greeting: &[u8] = if needs_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    apply_proxy_io_deadline(tcp, deadline)?;
    tcp.write_all(greeting)
        .map_err(|e| format!("SOCKS5 握手失败: {}", e))?;

    let mut method = [0u8; 2];
    apply_proxy_io_deadline(tcp, deadline)?;
    tcp.read_exact(&mut method)
        .map_err(|e| format!("SOCKS5 方法响应读取失败: {}", e))?;
    if method[0] != 0x05 || method[1] == 0xff {
        return Err("SOCKS5 代理没有可用认证方式".to_string());
    }

    if method[1] == 0x02 {
        let username = proxy.username.as_deref().unwrap_or("");
        let password = proxy.password.as_deref().unwrap_or("");
        if username.len() > u8::MAX as usize || password.len() > u8::MAX as usize {
            return Err("SOCKS5 用户名或密码过长".to_string());
        }
        let mut auth = Vec::with_capacity(3 + username.len() + password.len());
        auth.push(0x01);
        auth.push(username.len() as u8);
        auth.extend_from_slice(username.as_bytes());
        auth.push(password.len() as u8);
        auth.extend_from_slice(password.as_bytes());
        apply_proxy_io_deadline(tcp, deadline)?;
        tcp.write_all(&auth)
            .map_err(|e| format!("SOCKS5 认证请求失败: {}", e))?;

        let mut auth_response = [0u8; 2];
        apply_proxy_io_deadline(tcp, deadline)?;
        tcp.read_exact(&mut auth_response)
            .map_err(|e| format!("SOCKS5 认证响应读取失败: {}", e))?;
        if auth_response != [0x01, 0x00] {
            return Err("SOCKS5 代理认证失败".to_string());
        }
    } else if method[1] != 0x00 {
        return Err(format!("SOCKS5 不支持的认证方式: {}", method[1]));
    }

    let request = build_socks5_connect_request(&config.host, config.port)?;
    apply_proxy_io_deadline(tcp, deadline)?;
    tcp.write_all(&request)
        .map_err(|e| format!("SOCKS5 CONNECT 请求失败: {}", e))?;

    let mut header = [0u8; 4];
    apply_proxy_io_deadline(tcp, deadline)?;
    tcp.read_exact(&mut header)
        .map_err(|e| format!("SOCKS5 CONNECT 响应读取失败: {}", e))?;
    if header[0] != 0x05 || header[1] != 0x00 {
        return Err(format!("SOCKS5 CONNECT 失败，状态码 {}", header[1]));
    }

    match header[3] {
        0x01 => read_and_discard(tcp, 6)?,
        0x03 => {
            let mut len = [0u8; 1];
            tcp.read_exact(&mut len)
                .map_err(|e| format!("SOCKS5 响应地址长度读取失败: {}", e))?;
            read_and_discard(tcp, len[0] as usize + 2)?;
        }
        0x04 => read_and_discard(tcp, 18)?,
        other => return Err(format!("SOCKS5 响应地址类型不支持: {}", other)),
    }

    Ok(())
}

fn read_and_discard(tcp: &mut TcpStream, len: usize) -> Result<(), String> {
    let mut buffer = vec![0u8; len];
    tcp.read_exact(&mut buffer)
        .map_err(|e| format!("SOCKS5 响应读取失败: {}", e))
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &ssh_key::PublicKey) -> Result<bool, Self::Error> {
        let key_owned = key.clone();
        let verifier = self.verifier.clone();
        // 在阻塞线程池中校验与持久化指纹（含只读检索 ~/.ssh/known_hosts），避免阻塞 tokio worker
        // 初次密钥交换时 russh 会将回调错误传给 connect_stream，不能把本地校验失败当成对端断开。
        tokio::task::spawn_blocking(move || verifier.verify_public_key(&key_owned))
            .await
            .map_err(|_| std::io::Error::other("SSH 主机密钥校验任务异常"))?
            .map_err(|reason| russh::Error::IO(std::io::Error::other(reason)))
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let tx = self
            .remote_forwards
            .get(&(connected_address.to_string(), connected_port))
            .map(|entry| entry.value().clone());
        if let Some(tx) = tx {
            if let Err(err) = tx.try_send(channel) {
                let _ = err.into_inner().close().await;
            }
        } else {
            let _ = channel.close().await;
        }
        Ok(())
    }
}

struct SharedSshConnectionInner {
    runtime: Handle,
    handle: client::Handle<ClientHandler>,
    /// Keep intermediate jump handles alive for the lifetime of the target transport.
    _jump_handles: Vec<client::Handle<ClientHandler>>,
    remote_forwards: RemoteForwardTable,
    /// 距离单调纪元的毫秒时间戳，由 SFTP、转发、终端等所有共享通道共同更新。
    last_activity_ms: std::sync::atomic::AtomicU64,
    /// 当前活跃的租约/转发会话数，>0 时跳过空闲驱逐与耗费 MaxSessions 的主动探测。
    active_sessions: std::sync::atomic::AtomicUsize,
}

/// 活跃会话计数守卫（供端口转发等长生命周期通道持有）。
pub struct SharedSshActivityGuard {
    inner: Arc<SharedSshConnectionInner>,
}

impl Drop for SharedSshActivityGuard {
    fn drop(&mut self) {
        self.inner
            .last_activity_ms
            .store(monotonic_millis_now(), std::sync::atomic::Ordering::Relaxed);
        self.inner
            .active_sessions
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Keeps one shared SSH transport alive for the lifetime of an opened channel.
pub struct SharedSshChannelLease {
    connection: SharedSshConnection,
}

impl SharedSshChannelLease {
    fn new(connection: SharedSshConnection) -> Self {
        connection
            .inner
            .active_sessions
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        connection.touch();
        Self { connection }
    }

    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.connection.block_on(future)
    }

    pub fn is_closed(&self) -> bool {
        self.connection.is_closed()
    }

    pub fn touch(&self) {
        self.connection.touch();
    }

    /// 在已持有的共享传输上开辟一条独立的 SFTP 通道（带 30s 超时），避免大文件传输阻塞目录浏览会话。
    pub async fn open_sftp_session(&self) -> Result<russh_sftp::client::SftpSession, String> {
        self.connection.touch();
        tokio::time::timeout(Duration::from_secs(30), self.connection.open_sftp_session())
            .await
            .map_err(|_| "打开独立 SFTP 通道超时".to_string())?
    }
}

impl Clone for SharedSshChannelLease {
    fn clone(&self) -> Self {
        Self::new(self.connection.clone())
    }
}

impl Drop for SharedSshChannelLease {
    fn drop(&mut self) {
        self.connection.touch();
        self.connection
            .inner
            .active_sessions
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Cloneable reference to one authenticated SSH transport.
#[derive(Clone)]
pub struct SharedSshConnection {
    inner: Arc<SharedSshConnectionInner>,
}

impl SharedSshConnection {
    fn from_parts(
        runtime: Handle,
        handle: client::Handle<ClientHandler>,
        jump_handles: Vec<client::Handle<ClientHandler>>,
        remote_forwards: RemoteForwardTable,
    ) -> Self {
        Self {
            inner: Arc::new(SharedSshConnectionInner {
                runtime,
                handle,
                _jump_handles: jump_handles,
                remote_forwards,
                last_activity_ms: std::sync::atomic::AtomicU64::new(monotonic_millis_now()),
                active_sessions: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    #[inline]
    pub fn touch(&self) {
        self.inner
            .last_activity_ms
            .store(monotonic_millis_now(), std::sync::atomic::Ordering::Relaxed);
    }

    #[inline]
    pub fn idle_duration(&self) -> Duration {
        let last_ms = self
            .inner
            .last_activity_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        Duration::from_millis(monotonic_millis_now().saturating_sub(last_ms))
    }

    #[inline]
    pub fn has_active_sessions(&self) -> bool {
        self.inner
            .active_sessions
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
            || !self.inner.remote_forwards.is_empty()
    }

    pub fn acquire_activity_guard(&self) -> SharedSshActivityGuard {
        self.inner
            .active_sessions
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.touch();
        SharedSshActivityGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    fn same_transport(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn is_closed(&self) -> bool {
        self.inner.handle.is_closed() || self.inner._jump_handles.iter().any(|h| h.is_closed())
    }

    /// Non-blocking dead-connection check (never sleeps while callers may hold pool locks).
    pub fn is_dead(&self) -> bool {
        self.is_closed()
    }

    /// Async active probe: opens and immediately drops a temporary session channel within 5s.
    pub async fn health_probe_async(&self) -> bool {
        match tokio::time::timeout(Duration::from_secs(5), self.open_channel_async()).await {
            Ok(Ok(channel)) => {
                drop(channel);
                true
            }
            Ok(Err(_)) => false,
            Err(_) => {
                eprintln!("[SSH] health_probe: channel open timed out, connection likely dead");
                false
            }
        }
    }

    pub fn health_probe(&self) -> bool {
        let conn = self.clone();
        self.block_on(async move { conn.health_probe_async().await })
    }

    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.inner.runtime.block_on(future)
    }

    pub async fn open_channel_split_async(
        &self,
    ) -> Result<(ChannelReadHalf, ChannelWriteHalf<client::Msg>), String> {
        let channel = tokio::time::timeout(
            Duration::from_secs(30),
            self.inner.handle.channel_open_session(),
        )
        .await
        .map_err(|_| "channel open timed out (30s)".to_string())?
        .map_err(|e| format!("channel failed: {}", e))?;
        Ok(channel.split())
    }

    pub async fn open_channel_async(&self) -> Result<Channel<client::Msg>, String> {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.inner.handle.channel_open_session(),
        )
        .await
        .map_err(|_| "channel open timed out (30s)".to_string())?
        .map_err(|e| format!("channel failed: {}", e))
    }

    pub async fn open_direct_tcpip_channel_async(
        &self,
        host: &str,
        port: u32,
    ) -> Result<Channel<client::Msg>, String> {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.inner
                .handle
                .channel_open_direct_tcpip(host, port, "127.0.0.1", 0),
        )
        .await
        .map_err(|_| "direct-tcpip channel timed out (30s)".to_string())?
        .map_err(|e| format!("direct-tcpip channel failed: {}", e))
    }

    pub async fn tcpip_forward_async(&self, host: &str, port: u32) -> Result<u32, String> {
        let bound = tokio::time::timeout(
            Duration::from_secs(30),
            self.inner.handle.tcpip_forward(host, port),
        )
        .await
        .map_err(|_| "tcpip_forward timed out (30s)".to_string())?
        .map_err(|e| format!("tcpip_forward failed: {}", e))?;
        Ok(if bound == 0 && port > 0 { port } else { bound })
    }

    pub async fn cancel_tcpip_forward_async(&self, host: &str, port: u32) -> Result<(), String> {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.inner.handle.cancel_tcpip_forward(host, port),
        )
        .await
        .map_err(|_| "cancel_tcpip_forward timed out (30s)".to_string())?
        .map_err(|e| format!("cancel_tcpip_forward failed: {}", e))?;
        Ok(())
    }

    /// 注册远程端口转发（`-R`）：检查键冲突避免误杀已有活跃转发，并支持动态端口 `0` 返回真实监听端口。
    pub async fn register_remote_forward_async(
        &self,
        host: &str,
        port: u32,
    ) -> Result<(u32, tokio::sync::mpsc::Receiver<Channel<client::Msg>>), String> {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        if port > 0 {
            let key = (host.to_string(), port);
            match self.inner.remote_forwards.entry(key.clone()) {
                dashmap::mapref::entry::Entry::Occupied(_) => {
                    return Err(format!("远程转发 {}:{} 已存在活跃监听", host, port));
                }
                dashmap::mapref::entry::Entry::Vacant(slot) => {
                    slot.insert(tx.clone());
                }
            }
            match self.tcpip_forward_async(host, port).await {
                Ok(bound) => {
                    if bound != port {
                        // 若远端分配与请求不同的端口，迁移路由键但不误触其他会话
                        self.inner
                            .remote_forwards
                            .remove_if(&key, |_, v| v.same_channel(&tx));
                        self.inner
                            .remote_forwards
                            .insert((host.to_string(), bound), tx);
                    }
                    Ok((bound, rx))
                }
                Err(err) => {
                    self.inner
                        .remote_forwards
                        .remove_if(&key, |_, v| v.same_channel(&tx));
                    Err(err)
                }
            }
        } else {
            let bound = self.tcpip_forward_async(host, 0).await?;
            if bound == 0 {
                return Err("远端未返回有效的动态转发端口".to_string());
            }
            let key = (host.to_string(), bound);
            match self.inner.remote_forwards.entry(key) {
                dashmap::mapref::entry::Entry::Occupied(_) => {
                    let _ = self.cancel_tcpip_forward_async(host, bound).await;
                    Err(format!("远程转发 {}:{} 端口冲突", host, bound))
                }
                dashmap::mapref::entry::Entry::Vacant(slot) => {
                    slot.insert(tx);
                    Ok((bound, rx))
                }
            }
        }
    }

    pub async fn unregister_remote_forward_async(
        &self,
        host: &str,
        port: u32,
    ) -> Result<(), String> {
        self.inner.remote_forwards.remove(&(host.to_string(), port));
        self.cancel_tcpip_forward_async(host, port).await
    }

    pub async fn open_sftp_session(&self) -> Result<russh_sftp::client::SftpSession, String> {
        tokio::time::timeout(Duration::from_secs(30), async {
            let channel = self
                .open_channel_async()
                .await
                .map_err(|e| format!("open channel: {}", e))?;
            channel
                .request_subsystem(false, "sftp")
                .await
                .map_err(|e| format!("sftp subsystem: {}", e))?;
            let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
                .await
                .map_err(|e| format!("sftp init: {}", e))?;
            Ok(sftp)
        })
        .await
        .map_err(|_| "SFTP 子系统初始化超时 (30s)".to_string())?
    }
}

/// Connect and authenticate asynchronously on the global tokio runtime.
async fn connect_handle_async(
    host_id: &str,
    config: &SshConfig,
    timeout_secs: u64,
) -> Result<(client::Handle<ClientHandler>, RemoteForwardTable), String> {
    let config_for_tcp = config.clone();
    let tcp =
        tokio::task::spawn_blocking(move || connect_tcp_for_ssh(&config_for_tcp, timeout_secs))
            .await
            .map_err(|e| format!("TCP连接任务异常: {}", e))??;
    tcp.set_nonblocking(true)
        .map_err(|e| format!("设置非阻塞失败: {}", e))?;
    let tcp =
        tokio::net::TcpStream::from_std(tcp).map_err(|e| format!("TcpStream转换失败: {}", e))?;

    let remote_forwards: RemoteForwardTable = Arc::new(DashMap::new());
    let ssh_config = build_ssh_client_config();
    let endpoint_key = endpoint_host_key_id(&config.host, config.port);
    let handler = ClientHandler {
        verifier: HostKeyVerifier::direct(endpoint_key, host_id),
        remote_forwards: Arc::clone(&remote_forwards),
    };

    let timeout_dur = Duration::from_secs(timeout_secs.max(1));
    let handle = tokio::time::timeout(timeout_dur, async {
        let mut handle = client::connect_stream(Arc::new(ssh_config), tcp, handler)
            .await
            .map_err(|e| format!("SSH握手失败: {}", e))?;
        authenticate_handle(&mut handle, config).await?;
        Ok::<_, String>(handle)
    })
    .await
    .map_err(|_| format!("SSH连接超时 ({}s)", timeout_secs))??;

    Ok((handle, remote_forwards))
}

/// Connect through a jump chain asynchronously, retaining all intermediate handles to prevent drop leaks.
async fn connect_via_jump_handle_async(
    target_host_id: &str,
    target_config: &SshConfig,
    jump_configs: &[(String, SshConfig)],
    timeout_secs: u64,
) -> Result<
    (
        client::Handle<ClientHandler>,
        Vec<client::Handle<ClientHandler>>,
        RemoteForwardTable,
    ),
    String,
> {
    if jump_configs.is_empty() {
        let (handle, rf) =
            connect_handle_async(target_host_id, target_config, timeout_secs).await?;
        return Ok((handle, Vec::new(), rf));
    }

    let (first_id, first_config) = &jump_configs[0];
    let first_tcp_cfg = first_config.clone();
    let tcp =
        tokio::task::spawn_blocking(move || connect_tcp_for_ssh(&first_tcp_cfg, timeout_secs))
            .await
            .map_err(|e| format!("跳板机连接任务异常: {}", e))?
            .map_err(|e| format!("跳板机 {} 连接失败: {}", first_config.host, e))?;
    tcp.set_nonblocking(true)
        .map_err(|e| format!("设置非阻塞失败: {}", e))?;
    let tcp =
        tokio::net::TcpStream::from_std(tcp).map_err(|e| format!("TcpStream转换失败: {}", e))?;

    let timeout_dur = Duration::from_secs(timeout_secs.max(1));
    let first_rf: RemoteForwardTable = Arc::new(DashMap::new());
    let mut current_handle = tokio::time::timeout(timeout_dur, async {
        let ssh_config = build_ssh_client_config();
        let mut handle = client::connect_stream(
            Arc::new(ssh_config),
            tcp,
            ClientHandler {
                verifier: HostKeyVerifier::for_hop(
                    endpoint_host_key_id(&first_config.host, first_config.port),
                    Some(first_id.clone()),
                    Some(target_host_id.to_string()),
                    &first_config.host,
                    first_config.port,
                ),
                remote_forwards: first_rf,
            },
        )
        .await
        .map_err(|e| format!("跳板机 {} SSH握手失败: {}", first_config.host, e))?;
        authenticate_handle(&mut handle, first_config).await?;
        Ok::<_, String>(handle)
    })
    .await
    .map_err(|_| format!("跳板机 {} 连接超时 ({}s)", first_config.host, timeout_secs))??;

    let mut retained_handles = Vec::with_capacity(jump_configs.len());
    let mut jump_endpoint_prefix: Vec<(String, u16)> =
        vec![(first_config.host.clone(), first_config.port)];
    let mut hops: Vec<(Option<&str>, &SshConfig)> = jump_configs[1..]
        .iter()
        .map(|(id, cfg)| (Some(id.as_str()), cfg))
        .collect();
    hops.push((Some(target_host_id), target_config));

    let mut final_remote_forwards: RemoteForwardTable = Arc::new(DashMap::new());
    for (i, (hop_id, hop)) in hops.iter().enumerate() {
        let is_target = i == hops.len() - 1;
        let label = if is_target {
            "目标主机"
        } else {
            "跳板机"
        };
        let scoped_key = scoped_host_key_id(&jump_endpoint_prefix, &hop.host, hop.port);
        let hop_rf: RemoteForwardTable = Arc::new(DashMap::new());
        let next_handle = tokio::time::timeout(timeout_dur, async {
            let channel = current_handle
                .channel_open_direct_tcpip(&hop.host, hop.port as u32, "127.0.0.1", 0)
                .await
                .map_err(|e| {
                    format!(
                        "{} {}:{} direct-tcpip 通道打开失败: {}",
                        label, hop.host, hop.port, e
                    )
                })?;
            let stream = channel.into_stream();
            let ssh_config = build_ssh_client_config();
            let mut handle = client::connect_stream(
                Arc::new(ssh_config),
                stream,
                ClientHandler {
                    verifier: HostKeyVerifier::for_hop(
                        scoped_key,
                        hop_id.map(str::to_string),
                        Some(target_host_id.to_string()),
                        &hop.host,
                        hop.port,
                    ),
                    remote_forwards: Arc::clone(&hop_rf),
                },
            )
            .await
            .map_err(|e| format!("{} {}:{} SSH握手失败: {}", label, hop.host, hop.port, e))?;
            authenticate_handle(&mut handle, hop).await?;
            Ok::<_, String>(handle)
        })
        .await
        .map_err(|_| {
            format!(
                "{} {}:{} 连接超时 ({}s)",
                label, hop.host, hop.port, timeout_secs
            )
        })??;

        retained_handles.push(current_handle);
        current_handle = next_handle;
        jump_endpoint_prefix.push((hop.host.clone(), hop.port));
        if is_target {
            final_remote_forwards = hop_rf;
        }
    }

    Ok((current_handle, retained_handles, final_remote_forwards))
}

/// 经代理或跳板机链路探测目标 TCP 端口可达性（供 `check_host_status` 复用）。
pub fn probe_tcp_via_jump(
    target_host: &str,
    target_port: u16,
    jump_configs: &[(String, SshConfig)],
    timeout_secs: u64,
) -> Result<(), String> {
    let target_host = target_host.to_string();
    let jumps = jump_configs.to_vec();
    ops_core::rt::block_on(async move {
        let timeout_dur = Duration::from_secs(timeout_secs.max(1));
        let (first_id, first_cfg) = jumps.first().ok_or_else(|| "跳板机配置为空".to_string())?;
        let first_tcp_cfg = first_cfg.clone();
        let tcp =
            tokio::task::spawn_blocking(move || connect_tcp_for_ssh(&first_tcp_cfg, timeout_secs))
                .await
                .map_err(|e| format!("跳板机连接任务异常: {}", e))??;
        tcp.set_nonblocking(true)
            .map_err(|e| format!("设置非阻塞失败: {}", e))?;
        let tcp = tokio::net::TcpStream::from_std(tcp)
            .map_err(|e| format!("TcpStream转换失败: {}", e))?;

        let mut current = tokio::time::timeout(timeout_dur, async {
            let mut h = client::connect_stream(
                Arc::new(build_ssh_client_config()),
                tcp,
                ClientHandler {
                    verifier: HostKeyVerifier::for_hop(
                        endpoint_host_key_id(&first_cfg.host, first_cfg.port),
                        Some(first_id.clone()),
                        None,
                        &first_cfg.host,
                        first_cfg.port,
                    ),
                    remote_forwards: Arc::new(DashMap::new()),
                },
            )
            .await
            .map_err(|e| format!("跳板机握手失败: {}", e))?;
            authenticate_handle(&mut h, first_cfg).await?;
            Ok::<_, String>(h)
        })
        .await
        .map_err(|_| "跳板机探测超时".to_string())??;

        let mut prefix = vec![(first_cfg.host.clone(), first_cfg.port)];
        for (jid, jcfg) in &jumps[1..] {
            let scoped = scoped_host_key_id(&prefix, &jcfg.host, jcfg.port);
            let next = tokio::time::timeout(timeout_dur, async {
                let ch = current
                    .channel_open_direct_tcpip(&jcfg.host, jcfg.port as u32, "127.0.0.1", 0)
                    .await
                    .map_err(|e| format!("中间跳板通道失败: {}", e))?;
                let mut h = client::connect_stream(
                    Arc::new(build_ssh_client_config()),
                    ch.into_stream(),
                    ClientHandler {
                        verifier: HostKeyVerifier::for_hop(
                            scoped,
                            Some(jid.clone()),
                            None,
                            &jcfg.host,
                            jcfg.port,
                        ),
                        remote_forwards: Arc::new(DashMap::new()),
                    },
                )
                .await
                .map_err(|e| format!("中间跳板握手失败: {}", e))?;
                authenticate_handle(&mut h, jcfg).await?;
                Ok::<_, String>(h)
            })
            .await
            .map_err(|_| "中间跳板探测超时".to_string())??;
            current = next;
            prefix.push((jcfg.host.clone(), jcfg.port));
        }

        let probe_ch = tokio::time::timeout(
            timeout_dur,
            current.channel_open_direct_tcpip(&target_host, target_port as u32, "127.0.0.1", 0),
        )
        .await
        .map_err(|_| "目标探测超时".to_string())?
        .map_err(|e| format!("目标端口不可达: {}", e))?;
        let _ = probe_ch.close().await;
        Ok(())
    })
}

/// Authenticate an SSH handle using the given config.
async fn authenticate_handle(
    handle: &mut client::Handle<ClientHandler>,
    config: &SshConfig,
) -> Result<(), String> {
    let auth_result = match config.auth_type.as_str() {
        "password" => handle
            .authenticate_password(&config.username, config.password.as_deref().unwrap_or(""))
            .await
            .map_err(|e| format!("认证失败: {}", e))?,
        "key" => {
            let key_data = config.private_key.as_deref().unwrap_or("");
            if key_data.is_empty() {
                return Err("私钥内容为空".to_string());
            }
            let key_pair = russh::keys::decode_secret_key(key_data, None)
                .map_err(|e| format!("私钥解析失败: {}", e))?;
            let hash_alg = handle
                .best_supported_rsa_hash()
                .await
                .map_err(|e| format!("hash alg error: {}", e))?;
            let key_with_alg =
                russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg.flatten());
            handle
                .authenticate_publickey(&config.username, key_with_alg)
                .await
                .map_err(|e| format!("密钥认证失败: {}", e))?
        }
        _ => return Err(format!("不支持的认证类型: {}", config.auth_type)),
    };

    match auth_result {
        russh::client::AuthResult::Success => Ok(()),
        russh::client::AuthResult::Failure { .. } => Err("认证被拒绝".to_string()),
    }
}

enum SharedExecError {
    /// 打开 SSH 会话通道前失败（命令尚未发送到服务端，可安全重连重试一次）
    ChannelOpen(String),
    /// 已发送 `exec` 或读取结果期间失败（非幂等命令绝不重连二次下发）
    AfterExec(String),
}

impl SharedExecError {
    fn into_message(self) -> String {
        match self {
            Self::ChannelOpen(m) | Self::AfterExec(m) => m,
        }
    }
}

async fn wait_cancelled(cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>) {
    let Some(rx) = cancel_rx else {
        std::future::pending::<()>().await;
        return;
    };
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn execute_command_on_shared_connection_inner(
    conn: &SharedSshConnection,
    command: &str,
    connect_timeout_secs: u64,
    exec_timeout_secs: Option<u64>,
    start: std::time::Instant,
    cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<ExecResult, SharedExecError> {
    if cancel_rx.as_deref().is_some_and(|rx| *rx.borrow()) {
        return Err(SharedExecError::ChannelOpen("[已取消]".to_string()));
    }
    let timeout_dur = Duration::from_secs(connect_timeout_secs.max(1));
    let (mut read_half, write_half) =
        tokio::time::timeout(timeout_dur, conn.open_channel_split_async())
            .await
            .map_err(|_| {
                SharedExecError::ChannelOpen(format!(
                    "命令通道打开超时 ({}s)",
                    connect_timeout_secs
                ))
            })?
            .map_err(SharedExecError::ChannelOpen)?;

    tokio::time::timeout(timeout_dur, write_half.exec(true, command))
        .await
        .map_err(|_| {
            SharedExecError::AfterExec(format!("命令下发超时 ({}s)", connect_timeout_secs))
        })?
        .map_err(|e| SharedExecError::AfterExec(format!("exec failed: {}", e)))?;
    // 非交互式 exec 立即发送 stdin EOF，防止远端 sudo/read 等等待标准输入造成永久死锁
    let _ = write_half.eof().await;
    conn.touch();

    let Some(exec_secs) = exec_timeout_secs else {
        return tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => {
                let _ = write_half.close().await;
                Err(SharedExecError::AfterExec("[已取消]".to_string()))
            }
            res = read_command_output(&mut read_half, &write_half, start) => {
                conn.touch();
                res.map_err(SharedExecError::AfterExec)
            }
        };
    };

    let exec_dur = Duration::from_secs(exec_secs.max(1));
    let remaining = exec_dur.saturating_sub(start.elapsed());
    let wait_dur = if remaining.is_zero() {
        Duration::from_millis(1)
    } else {
        remaining
    };
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => {
            let _ = write_half.close().await;
            Err(SharedExecError::AfterExec("[已取消]".to_string()))
        }
        res = tokio::time::timeout(
            wait_dur,
            read_command_output(&mut read_half, &write_half, start),
        ) => match res {
            Ok(inner) => {
                conn.touch();
                inner.map_err(SharedExecError::AfterExec)
            }
            Err(_) => {
                let _ = write_half.close().await;
                Err(SharedExecError::AfterExec(format!(
                    "命令执行超时 ({}s)",
                    exec_secs
                )))
            }
        }
    }
}

/// 流式读取命令输出的最大内存缓冲限制（1 MiB），防止多并发大输出造成 OOM。
const MAX_STREAM_OUTPUT_BUFFER_BYTES: usize = 1024 * 1024;

fn append_bounded_tail(
    buf: &mut std::collections::VecDeque<u8>,
    chunk: &[u8],
    truncated: &mut bool,
) {
    if chunk.is_empty() {
        return;
    }
    if chunk.len() >= MAX_STREAM_OUTPUT_BUFFER_BYTES {
        *truncated = true;
        buf.clear();
        buf.extend(&chunk[chunk.len() - MAX_STREAM_OUTPUT_BUFFER_BYTES..]);
        return;
    }
    let projected = buf.len() + chunk.len();
    if projected > MAX_STREAM_OUTPUT_BUFFER_BYTES {
        *truncated = true;
        let drop_len = projected - MAX_STREAM_OUTPUT_BUFFER_BYTES;
        buf.drain(..drop_len);
    }
    buf.extend(chunk);
}

async fn read_command_output(
    read_half: &mut ChannelReadHalf,
    write_half: &ChannelWriteHalf<client::Msg>,
    start: std::time::Instant,
) -> Result<ExecResult, String> {
    let mut output = std::collections::VecDeque::new();
    let mut truncated = false;
    let mut exit_code = -1i32;
    let mut saw_exit_signal = false;

    while let Some(msg) = read_half.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                append_bounded_tail(&mut output, &data, &mut truncated);
            }
            ChannelMsg::ExtendedData { data, .. } => {
                append_bounded_tail(&mut output, &data, &mut truncated);
            }
            ChannelMsg::ExitStatus { exit_status } => {
                exit_code = exit_status as i32;
            }
            ChannelMsg::ExitSignal { signal_name, .. } => {
                saw_exit_signal = true;
                eprintln!("[SSH Exec] ExitSignal={:?}", signal_name);
            }
            ChannelMsg::Eof => {}
            ChannelMsg::Close => break,
            _ => {}
        }
    }

    let duration_ms = start.elapsed().as_millis() as u64;
    let _ = write_half.eof().await;

    let contiguous = output.make_contiguous();
    let text = if truncated {
        let mut s = String::from("...[输出已超流式上限截断，仅保留尾部内容]...\n");
        s.push_str(&String::from_utf8_lossy(contiguous));
        s
    } else {
        String::from_utf8_lossy(contiguous).to_string()
    };

    Ok(ExecResult {
        success: !saw_exit_signal && exit_code == 0,
        output: text,
        exit_code,
        duration_ms,
    })
}

pub struct PooledSftpSession {
    pub sftp: russh_sftp::client::SftpSession,
    pub lease: SharedSshChannelLease,
}

pub struct PooledTerminalChannel {
    pub read_half: ChannelReadHalf,
    pub write_half: ChannelWriteHalf<client::Msg>,
    pub lease: SharedSshChannelLease,
    pub connection_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionState {
    Connecting,
    Active,
    Idle,
    LinkDown,
    Reconnecting,
}

fn monotonic_epoch() -> Instant {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

#[inline]
fn monotonic_millis_now() -> u64 {
    monotonic_epoch().elapsed().as_millis() as u64
}

struct ConnectionEntry {
    host_id: String,
    connection: SharedSshConnection,
    state: Mutex<ConnectionState>,
    /// All host IDs along this transport route (target + jump hosts) for accurate cascade cleanup.
    route_host_ids: Vec<String>,
}

impl ConnectionEntry {
    fn new(host_id: String, connection: SharedSshConnection, route_host_ids: Vec<String>) -> Self {
        connection.touch();
        Self {
            host_id,
            connection,
            state: Mutex::new(ConnectionState::Active),
            route_host_ids,
        }
    }

    #[inline]
    fn touch(&self) {
        self.connection.touch();
    }

    #[inline]
    fn idle_duration(&self) -> Duration {
        self.connection.idle_duration()
    }
}

struct CachedSshConfig {
    config: SshConfig,
    stored_at: Instant,
}

fn jump_connection_key(host_id: &str, jump_configs: &[(String, SshConfig)]) -> String {
    format!(
        "{}:jump:{}",
        host_id,
        jump_configs
            .iter()
            .map(|(id, c)| format!("{}@{}:{}", id, c.host, c.port))
            .collect::<Vec<_>>()
            .join(",")
    )
}

pub struct SshConnectionRegistry {
    connections: DashMap<String, ConnectionEntry>,
    config_cache: DashMap<String, CachedSshConfig>,
    connection_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    core: std::sync::OnceLock<ops_core::Core>,
    idle_timeout: Duration,
    config_cache_ttl: Duration,
    shared_runtime: Handle,
}

impl Default for SshConnectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SshConnectionRegistry {
    pub fn new() -> Self {
        Self {
            connections: DashMap::new(),
            config_cache: DashMap::new(),
            connection_locks: DashMap::new(),
            core: std::sync::OnceLock::new(),
            idle_timeout: Duration::from_secs(15 * 60),
            config_cache_ttl: Duration::from_secs(120),
            shared_runtime: ops_core::rt::handle(),
        }
    }

    #[cfg(test)]
    fn new_with_config_cache_ttl(config_cache_ttl: Duration) -> Self {
        Self {
            connections: DashMap::new(),
            config_cache: DashMap::new(),
            connection_locks: DashMap::new(),
            core: std::sync::OnceLock::new(),
            idle_timeout: Duration::from_secs(15 * 60),
            config_cache_ttl,
            shared_runtime: ops_core::rt::handle(),
        }
    }

    pub fn remember_config(&self, host_id: &str, config: &SshConfig) {
        self.config_cache.insert(
            host_id.to_string(),
            CachedSshConfig {
                config: config.clone(),
                stored_at: Instant::now(),
            },
        );
    }

    pub fn cached_config(&self, host_id: &str) -> Option<SshConfig> {
        let cached = self.config_cache.get(host_id)?;
        if cached.stored_at.elapsed() <= self.config_cache_ttl {
            return Some(cached.config.clone());
        }
        drop(cached);
        self.config_cache.remove(host_id);
        None
    }

    pub fn forget_config(&self, host_id: &str) {
        self.config_cache.remove(host_id);
    }

    pub fn set_core(&self, core: ops_core::Core) {
        // 启动时设置一次,之后只读;OnceLock 避免后续每次状态推送时的锁开销
        let _ = self.core.set(core);
    }

    fn emit_connection_status(&self, host_id: &str, state: ConnectionState) {
        let Some(app) = self.core.get() else {
            return;
        };
        let status = match state {
            ConnectionState::Connecting => "connecting",
            ConnectionState::Active => "active",
            ConnectionState::Idle => "idle_disconnected",
            ConnectionState::LinkDown => "link_down",
            ConnectionState::Reconnecting => "reconnecting",
        };
        app.emit(
            "connection_status_changed",
            serde_json::json!({ "hostId": host_id, "status": status }),
        );

        // 推入全局日志
        let level = match state {
            ConnectionState::LinkDown => "error",
            ConnectionState::Reconnecting => "warn",
            _ => "info",
        };
        let msg = match state {
            ConnectionState::Connecting => format!("主机 {} 正在连接...", host_id),
            ConnectionState::Active => format!("主机 {} 已连接", host_id),
            ConnectionState::Idle => format!("主机 {} 连接空闲", host_id),
            ConnectionState::LinkDown => format!("主机 {} 连接断开", host_id),
            ConnectionState::Reconnecting => format!("主机 {} 正在重连...", host_id),
        };
        ops_core::log::emit_log(app, level, "ssh", &msg, "backend");
    }

    fn log(&self, level: &str, message: &str) {
        let Some(app) = self.core.get() else {
            return;
        };
        ops_core::log::emit_log(app, level, "ssh", message, "backend");
    }

    pub fn start_idle_reaper(registry: Arc<SshConnectionRegistry>) {
        // Hold only a Weak reference so dropping Ctx/Registry lets the reaper task terminate cleanly.
        let weak: Weak<SshConnectionRegistry> = Arc::downgrade(&registry);
        drop(registry);
        ops_core::rt::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            ticker.tick().await; // skip immediate first tick
            loop {
                ticker.tick().await;
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                registry.reap_and_health_check_async().await;
            }
        });
    }

    /// Async idle reaper + health check; never holds DashMap guards across `.await`.
    async fn reap_and_health_check_async(&self) {
        let now = Instant::now();
        // 清理过期的明文凭据缓存，避免不再访问主机的敏感配置长期滞留内存
        self.config_cache.retain(|_, cached| {
            now.saturating_duration_since(cached.stored_at) <= self.config_cache_ttl
        });

        let keys: Vec<String> = self.connections.iter().map(|r| r.key().clone()).collect();
        for key in keys {
            let snapshot = self.connections.get(&key).map(|entry| {
                let target_host_id = entry.host_id.clone();
                let conn = entry.connection.clone();
                let state = *entry.state.lock().unwrap_or_else(|e| e.into_inner());
                let idle_duration = entry.idle_duration();
                (target_host_id, conn, state, idle_duration)
            });
            let Some((target_host_id, conn, state, idle_duration)) = snapshot else {
                continue;
            };

            if conn.is_dead() {
                eprintln!(
                    "[SSH Registry] Dead connection detected for {}, state={:?}",
                    key, state
                );
                self.remove_if_same(&key, &conn);
                self.prune_lock_if_idle(&key);
                self.emit_connection_status(&target_host_id, ConnectionState::LinkDown);
                continue;
            }

            if state != ConnectionState::Active {
                continue;
            }

            // 存在活跃 SFTP/终端/端口转发会话或近期有流量时，跳过空闲驱逐与耗费 MaxSessions 的健康探测
            if conn.has_active_sessions() || idle_duration <= Duration::from_secs(60) {
                continue;
            }

            if idle_duration > self.idle_timeout {
                self.remove_if_same(&key, &conn);
                self.prune_lock_if_idle(&key);
                eprintln!(
                    "[SSH Registry] Idle timeout for {} (idle {:.0}s)",
                    key,
                    idle_duration.as_secs_f64()
                );
                self.emit_connection_status(&target_host_id, ConnectionState::Idle);
                continue;
            }

            if !conn.health_probe_async().await {
                eprintln!(
                    "[SSH Registry] Health probe failed for {} (idle {:.0}s), marking dead",
                    key,
                    idle_duration.as_secs_f64()
                );
                if let Some(e) = self.connections.get(&key) {
                    *e.state.lock().unwrap_or_else(|e| e.into_inner()) = ConnectionState::LinkDown;
                }
                self.remove_if_same(&key, &conn);
                self.prune_lock_if_idle(&key);
                self.emit_connection_status(&target_host_id, ConnectionState::LinkDown);
            }
        }

        // 兜底回收所有不再持有的空闲连接锁
        self.connection_locks
            .retain(|_, lock| !(Arc::strong_count(lock) == 1 && lock.try_lock().is_ok()));
    }

    pub fn execute(
        &self,
        host_id: &str,
        config: &SshConfig,
        command: &str,
        timeout_secs: u64,
    ) -> Result<String, String> {
        let result = self
            .shared_runtime
            .block_on(self.execute_with_result_inner(
                host_id,
                config,
                &[],
                command,
                timeout_secs,
                Some(timeout_secs),
                None,
            ))?;
        Ok(result.output)
    }

    pub fn execute_with_jump(
        &self,
        host_id: &str,
        config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        command: &str,
        timeout_secs: u64,
    ) -> Result<String, String> {
        let result = self
            .shared_runtime
            .block_on(self.execute_with_result_inner(
                host_id,
                config,
                jump_configs,
                command,
                timeout_secs,
                Some(timeout_secs),
                None,
            ))?;
        Ok(result.output)
    }

    pub async fn execute_with_result_async(
        &self,
        host_id: &str,
        config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        command: &str,
        timeout_secs: u64,
    ) -> Result<ExecResult, String> {
        self.execute_with_result_inner(
            host_id,
            config,
            jump_configs,
            command,
            timeout_secs,
            None,
            None,
        )
        .await
    }

    pub async fn execute_with_result_cancellable_async(
        &self,
        host_id: &str,
        config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        command: &str,
        timeout_secs: u64,
        cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) -> Result<ExecResult, String> {
        self.execute_with_result_inner(
            host_id,
            config,
            jump_configs,
            command,
            timeout_secs,
            None,
            cancel_rx,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_with_result_inner(
        &self,
        host_id: &str,
        config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        command: &str,
        timeout_secs: u64,
        exec_timeout_secs: Option<u64>,
        mut cancel_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) -> Result<ExecResult, String> {
        let start = Instant::now();
        let conn = if jump_configs.is_empty() {
            self.get_or_connect_async(host_id, config, timeout_secs)
                .await?
        } else {
            self.get_shared_connection_via_jump_async(host_id, config, jump_configs, timeout_secs)
                .await?
        };
        match execute_command_on_shared_connection_inner(
            &conn,
            command,
            timeout_secs,
            exec_timeout_secs,
            start,
            cancel_rx.as_deref_mut(),
        )
        .await
        {
            Ok(result) => Ok(result),
            Err(SharedExecError::AfterExec(err)) => {
                // 命令已发送 exec（或随后读取阶段失败），绝不重连二次下发非幂等命令
                Err(err)
            }
            Err(SharedExecError::ChannelOpen(err)) if err == "[已取消]" => Err(err),
            Err(SharedExecError::ChannelOpen(err)) => {
                eprintln!(
                    "[SSH Registry] Shared connection failed for {} before exec (opening channel): {}; reconnecting once",
                    host_id, err
                );
                let pool_key = if jump_configs.is_empty() {
                    host_id.to_string()
                } else {
                    jump_connection_key(host_id, jump_configs)
                };
                self.remove_if_same(&pool_key, &conn);
                let conn = if jump_configs.is_empty() {
                    self.reconnect_and_store_async(host_id, config, timeout_secs)
                        .await?
                } else {
                    self.get_shared_connection_via_jump_async(
                        host_id,
                        config,
                        jump_configs,
                        timeout_secs,
                    )
                    .await?
                };
                execute_command_on_shared_connection_inner(
                    &conn,
                    command,
                    timeout_secs,
                    exec_timeout_secs,
                    Instant::now(),
                    cancel_rx,
                )
                .await
                .map_err(SharedExecError::into_message)
            }
        }
    }

    pub async fn open_sftp_session_async(
        &self,
        host_id: &str,
        config: &SshConfig,
        timeout_secs: u64,
    ) -> Result<PooledSftpSession, String> {
        let conn = self
            .get_or_connect_async(host_id, config, timeout_secs)
            .await?;
        match Self::open_sftp_on_shared_async(conn.clone()).await {
            Ok(session) => Ok(session),
            Err(err) => {
                eprintln!(
                    "[SSH Registry] Failed to open SFTP on shared connection for {}: {}; reconnecting once",
                    host_id, err
                );
                self.remove_if_same(host_id, &conn);
                let conn = self
                    .reconnect_and_store_async(host_id, config, timeout_secs)
                    .await?;
                Self::open_sftp_on_shared_async(conn).await
            }
        }
    }

    pub fn open_sftp_session(
        &self,
        host_id: &str,
        config: &SshConfig,
        timeout_secs: u64,
    ) -> Result<PooledSftpSession, String> {
        self.shared_runtime
            .block_on(self.open_sftp_session_async(host_id, config, timeout_secs))
    }

    pub async fn open_terminal_channel_async(
        &self,
        host_id: &str,
        config: &SshConfig,
        timeout_secs: u64,
        cols: u16,
        rows: u16,
    ) -> Result<PooledTerminalChannel, String> {
        let conn = self
            .get_or_connect_async(host_id, config, timeout_secs)
            .await?;
        match Self::open_terminal_on_shared_async(conn.clone(), host_id.to_string(), cols, rows)
            .await
        {
            Ok(channel) => Ok(channel),
            Err(err) => {
                eprintln!(
                    "[SSH Registry] Failed to open terminal on shared connection for {}: {}; reconnecting once",
                    host_id, err
                );
                self.remove_if_same(host_id, &conn);
                let conn = self
                    .reconnect_and_store_async(host_id, config, timeout_secs)
                    .await?;
                Self::open_terminal_on_shared_async(conn, host_id.to_string(), cols, rows).await
            }
        }
    }

    pub async fn open_sftp_session_via_jump_async(
        &self,
        host_id: &str,
        target_config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        timeout_secs: u64,
    ) -> Result<PooledSftpSession, String> {
        if jump_configs.is_empty() {
            return self
                .open_sftp_session_async(host_id, target_config, timeout_secs)
                .await;
        }
        let pool_key = jump_connection_key(host_id, jump_configs);
        let conn = self
            .get_shared_connection_via_jump_async(
                host_id,
                target_config,
                jump_configs,
                timeout_secs,
            )
            .await?;
        match Self::open_sftp_on_shared_async(conn.clone()).await {
            Ok(session) => Ok(session),
            Err(err) => {
                eprintln!(
                    "[SSH Registry] Failed to open SFTP via jump for {}: {}; reconnecting once",
                    host_id, err
                );
                self.remove_if_same(&pool_key, &conn);
                let conn = self
                    .get_shared_connection_via_jump_async(
                        host_id,
                        target_config,
                        jump_configs,
                        timeout_secs,
                    )
                    .await?;
                Self::open_sftp_on_shared_async(conn).await
            }
        }
    }

    pub fn open_sftp_session_via_jump(
        &self,
        host_id: &str,
        target_config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        timeout_secs: u64,
    ) -> Result<PooledSftpSession, String> {
        self.shared_runtime
            .block_on(self.open_sftp_session_via_jump_async(
                host_id,
                target_config,
                jump_configs,
                timeout_secs,
            ))
    }

    async fn open_sftp_on_shared_async(
        conn: SharedSshConnection,
    ) -> Result<PooledSftpSession, String> {
        let sftp = tokio::time::timeout(Duration::from_secs(30), conn.open_sftp_session())
            .await
            .map_err(|_| "打开 SFTP 会话超时 (30s)".to_string())??;
        Ok(PooledSftpSession {
            sftp,
            lease: SharedSshChannelLease::new(conn),
        })
    }

    async fn open_terminal_on_shared_async(
        conn: SharedSshConnection,
        connection_key: String,
        cols: u16,
        rows: u16,
    ) -> Result<PooledTerminalChannel, String> {
        let timeout_dur = Duration::from_secs(30);
        let (read_half, write_half) = tokio::time::timeout(timeout_dur, async {
            let (read_half, write_half) = conn.open_channel_split_async().await?;
            write_half
                .request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
                .await
                .map_err(|e| {
                    eprintln!("[Terminal] PTY request failed: {}", e);
                    format!("pty request failed: {}", e)
                })?;
            write_half.request_shell(false).await.map_err(|e| {
                eprintln!("[Terminal] Shell request failed: {}", e);
                format!("shell failed: {}", e)
            })?;
            Ok::<_, String>((read_half, write_half))
        })
        .await
        .map_err(|_| "打开远程终端通道超时 (30s)".to_string())??;
        Ok(PooledTerminalChannel {
            read_half,
            write_half,
            lease: SharedSshChannelLease::new(conn),
            connection_key,
        })
    }

    pub fn get_shared_connection(
        &self,
        host_id: &str,
        config: &SshConfig,
        timeout_secs: u64,
    ) -> Result<SharedSshConnection, String> {
        self.shared_runtime
            .block_on(self.get_or_connect_async(host_id, config, timeout_secs))
    }

    fn host_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.connection_locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn get_or_connect_async(
        &self,
        host_id: &str,
        config: &SshConfig,
        timeout_secs: u64,
    ) -> Result<SharedSshConnection, String> {
        if let Some(conn) = self.get_existing_async(host_id).await {
            return Ok(conn);
        }

        let host_lock = self.host_lock(host_id);
        let _host_guard = host_lock.lock().await;

        if let Some(conn) = self.get_existing_async(host_id).await {
            drop(_host_guard);
            self.prune_lock_if_idle(host_id);
            return Ok(conn);
        }

        let res = self
            .connect_and_store_locked_async(host_id, config, timeout_secs)
            .await;
        drop(_host_guard);
        self.prune_lock_if_idle(host_id);
        res
    }

    async fn get_existing_async(&self, key: &str) -> Option<SharedSshConnection> {
        let snapshot = self.connections.get(key).map(|entry| {
            let target_host_id = entry.host_id.clone();
            let conn = entry.connection.clone();
            let idle_duration = entry.idle_duration();
            (target_host_id, conn, idle_duration)
        });
        let (target_host_id, conn, idle_duration) = snapshot?;

        if conn.is_dead() {
            self.remove_if_same(key, &conn);
            self.prune_lock_if_idle(key);
            eprintln!("[SSH Registry] Dropping dead shared connection for {}", key);
            return None;
        }

        if !conn.has_active_sessions()
            && idle_duration > Duration::from_secs(30)
            && !conn.health_probe_async().await
        {
            self.remove_if_same(key, &conn);
            self.prune_lock_if_idle(key);
            eprintln!(
                "[SSH Registry] Health probe failed on get_existing for {}, removing",
                key
            );
            self.emit_connection_status(&target_host_id, ConnectionState::LinkDown);
            return None;
        }

        if let Some(e) = self.connections.get(key) {
            e.touch();
            Some(e.connection.clone())
        } else {
            None
        }
    }

    async fn reconnect_and_store_async(
        &self,
        host_id: &str,
        config: &SshConfig,
        timeout_secs: u64,
    ) -> Result<SharedSshConnection, String> {
        let host_lock = self.host_lock(host_id);
        let _host_guard = host_lock.lock().await;

        if let Some(conn) = self.get_existing_async(host_id).await {
            drop(_host_guard);
            self.prune_lock_if_idle(host_id);
            return Ok(conn);
        }

        let res = self
            .connect_and_store_locked_async(host_id, config, timeout_secs)
            .await;
        drop(_host_guard);
        self.prune_lock_if_idle(host_id);
        res
    }

    async fn connect_and_store_locked_async(
        &self,
        host_id: &str,
        config: &SshConfig,
        timeout_secs: u64,
    ) -> Result<SharedSshConnection, String> {
        self.log(
            "info",
            &format!(
                "主机 {} 正在连接 {}:{}...",
                host_id, config.host, config.port
            ),
        );

        match connect_handle_async(host_id, config, timeout_secs).await {
            Ok((handle, remote_forwards)) => {
                let shared = SharedSshConnection::from_parts(
                    self.shared_runtime.clone(),
                    handle,
                    Vec::new(),
                    remote_forwards,
                );

                if let Some(existing) = self.connections.get(host_id) {
                    if !existing.connection.is_closed() {
                        return Ok(existing.connection.clone());
                    }
                }

                self.connections.insert(
                    host_id.to_string(),
                    ConnectionEntry::new(
                        host_id.to_string(),
                        shared.clone(),
                        vec![host_id.to_string()],
                    ),
                );

                self.log(
                    "success",
                    &format!("主机 {} ({}) 已连接", host_id, config.host),
                );

                Ok(shared)
            }
            Err(e) => {
                self.log("error", &format!("主机 {} 连接失败: {}", host_id, e));
                Err(e)
            }
        }
    }

    fn remove_if_same(&self, key: &str, conn: &SharedSshConnection) {
        self.connections
            .remove_if(key, |_, entry| entry.connection.same_transport(conn));
    }

    fn prune_lock_if_idle(&self, key: &str) {
        self.connection_locks.remove_if(key, |_, lock| {
            Arc::strong_count(lock) == 1 && lock.try_lock().is_ok()
        });
    }

    /// Remove the direct connection for `host_id` AND every jump connection that either targets
    /// `host_id` or routes through `host_id`. Returns all removed pool keys.
    pub fn remove_connections_for_host(&self, host_id: &str) -> Vec<String> {
        let keys: Vec<String> = self
            .connections
            .iter()
            .filter_map(|entry| {
                let key = entry.key();
                if key == host_id
                    || entry.route_host_ids.iter().any(|id| id == host_id)
                    || key.starts_with(&format!("{}:jump:", host_id))
                {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();
        let mut removed = Vec::new();
        for key in keys {
            if self.connections.remove(&key).is_some() {
                removed.push(key.clone());
            }
            self.prune_lock_if_idle(&key);
        }
        removed
    }

    pub fn touch_connection(&self, host_id: &str) -> bool {
        let Some(entry) = self.connections.get(host_id) else {
            return false;
        };
        entry.touch();
        true
    }

    pub async fn get_shared_connection_via_jump_async(
        &self,
        host_id: &str,
        target_config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        timeout_secs: u64,
    ) -> Result<SharedSshConnection, String> {
        if jump_configs.is_empty() {
            return self
                .get_or_connect_async(host_id, target_config, timeout_secs)
                .await;
        }

        let pool_key = jump_connection_key(host_id, jump_configs);

        if let Some(conn) = self.get_existing_async(&pool_key).await {
            return Ok(conn);
        }

        let host_lock = self.host_lock(&pool_key);
        let _host_guard = host_lock.lock().await;

        if let Some(conn) = self.get_existing_async(&pool_key).await {
            drop(_host_guard);
            self.prune_lock_if_idle(&pool_key);
            return Ok(conn);
        }

        let res =
            connect_via_jump_handle_async(host_id, target_config, jump_configs, timeout_secs).await;
        match res {
            Ok((handle, jump_handles, remote_forwards)) => {
                let shared = SharedSshConnection::from_parts(
                    self.shared_runtime.clone(),
                    handle,
                    jump_handles,
                    remote_forwards,
                );
                let mut route_host_ids: Vec<String> =
                    jump_configs.iter().map(|(id, _)| id.clone()).collect();
                route_host_ids.push(host_id.to_string());

                self.connections.insert(
                    pool_key.clone(),
                    ConnectionEntry::new(host_id.to_string(), shared.clone(), route_host_ids),
                );
                drop(_host_guard);
                self.prune_lock_if_idle(&pool_key);
                Ok(shared)
            }
            Err(err) => {
                drop(_host_guard);
                self.prune_lock_if_idle(&pool_key);
                Err(err)
            }
        }
    }

    pub fn get_shared_connection_via_jump(
        &self,
        host_id: &str,
        target_config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        timeout_secs: u64,
    ) -> Result<SharedSshConnection, String> {
        self.shared_runtime
            .block_on(self.get_shared_connection_via_jump_async(
                host_id,
                target_config,
                jump_configs,
                timeout_secs,
            ))
    }

    pub async fn open_terminal_channel_via_jump_async(
        &self,
        host_id: &str,
        target_config: &SshConfig,
        jump_configs: &[(String, SshConfig)],
        timeout_secs: u64,
        cols: u16,
        rows: u16,
    ) -> Result<PooledTerminalChannel, String> {
        let pool_key = jump_connection_key(host_id, jump_configs);
        let conn = self
            .get_shared_connection_via_jump_async(
                host_id,
                target_config,
                jump_configs,
                timeout_secs,
            )
            .await?;
        match Self::open_terminal_on_shared_async(conn.clone(), pool_key.clone(), cols, rows).await
        {
            Ok(channel) => Ok(channel),
            Err(err) => {
                eprintln!(
                    "[SSH Registry] Failed to open terminal via jump for {}: {}; reconnecting once",
                    host_id, err
                );
                self.remove_if_same(&pool_key, &conn);
                let conn = self
                    .get_shared_connection_via_jump_async(
                        host_id,
                        target_config,
                        jump_configs,
                        timeout_secs,
                    )
                    .await?;
                Self::open_terminal_on_shared_async(conn, pool_key, cols, rows).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ProxySettings, ProxyType, SshConfig, SshConnectionRegistry};
    use std::time::Duration;

    fn sample_config(host: &str) -> SshConfig {
        SshConfig {
            host: host.to_string(),
            port: 22,
            username: "root".to_string(),
            auth_type: "password".to_string(),
            password: Some("secret".to_string()),
            private_key: None,
            proxy: None,
        }
    }

    #[test]
    fn ssh_config_can_carry_proxy_settings() {
        let mut config = sample_config("192.0.2.10");
        config.proxy = Some(ProxySettings {
            enabled: true,
            proxy_type: ProxyType::Socks5,
            host: "proxy.internal".to_string(),
            port: 1080,
            username: Some("deploy".to_string()),
            password: Some("secret".to_string()),
        });

        let proxy = config.proxy.expect("proxy should be present");

        assert!(proxy.enabled);
        assert_eq!(proxy.host, "proxy.internal");
        assert_eq!(proxy.port, 1080);
        assert!(matches!(proxy.proxy_type, ProxyType::Socks5));
    }

    #[test]
    fn cached_config_returns_recent_resolved_config() {
        let registry = SshConnectionRegistry::new_with_config_cache_ttl(Duration::from_secs(60));
        let config = sample_config("192.0.2.10");

        registry.remember_config("host-1", &config);

        assert_eq!(
            registry.cached_config("host-1").map(|cached| cached.host),
            Some("192.0.2.10".to_string())
        );
    }

    #[test]
    fn cached_config_expires_and_can_be_forgotten() {
        let registry = SshConnectionRegistry::new_with_config_cache_ttl(Duration::from_millis(0));
        let config = sample_config("192.0.2.20");

        registry.remember_config("host-2", &config);
        assert!(registry.cached_config("host-2").is_none());

        let registry = SshConnectionRegistry::new();
        registry.remember_config("host-2", &config);
        registry.forget_config("host-2");
        assert!(registry.cached_config("host-2").is_none());
    }

    #[tokio::test]
    async fn handshake_rejects_changed_host_key_without_masking_or_replacing_pin() {
        struct Server;
        impl russh::server::Handler for Server {
            type Error = russh::Error;
        }

        let endpoint = format!("{}.invalid:22", uuid::Uuid::new_v4());
        let host_id = uuid::Uuid::new_v4().to_string();
        let pinned = "SHA256:previous";
        ops_core::keychain::store_ssh_host_key(&endpoint, pinned).unwrap();
        let (client, server) = tokio::io::duplex(65536);
        let config = russh::server::Config {
            preferred: russh::Preferred {
                kex: std::borrow::Cow::Borrowed(&[
                    russh::kex::MLKEM768X25519_SHA256,
                    russh::kex::CURVE25519,
                ]),
                cipher: std::borrow::Cow::Borrowed(&[russh::cipher::CHACHA20_POLY1305]),
                ..Default::default()
            },
            keys: vec![super::ssh_key::private::Ed25519Keypair::from_seed(&[7; 32]).into()],
            ..Default::default()
        };
        let (result, _session) = tokio::join!(
            russh::client::connect_stream(
                super::build_ssh_client_config().into(),
                client,
                super::ClientHandler {
                    verifier: super::HostKeyVerifier::direct(endpoint.clone(), &host_id),
                    remote_forwards: Default::default(),
                },
            ),
            russh::server::run_stream(config.into(), server, Server),
        );
        let error = result.err().expect("changed key must fail").to_string();
        assert_eq!(
            ops_core::keychain::get_ssh_host_key(&endpoint).unwrap(),
            pinned
        );
        assert!(error.contains("主机密钥指纹不匹配"), "{error}");
        assert!(!error.contains(pinned));
        let full = format!("连接失败: SSH握手失败: {error}");
        let change = super::pending_host_key_change(&host_id, &full).unwrap();
        assert_eq!(change.endpoint, endpoint);
        assert!(change.fingerprint.starts_with("SHA256:"));
        assert!(super::pending_host_key_change("other", &full).is_none());
        let forged = full.replace(&change.fingerprint, "SHA256:forged");
        assert!(super::pending_host_key_change(&host_id, &forged).is_none());
        let mut tampered = change.clone();
        tampered.fingerprint = "SHA256:forged".into();
        assert!(super::confirm_host_key_change(tampered).is_err());
        super::confirm_host_key_change(change.clone()).unwrap();
        assert_eq!(
            ops_core::keychain::get_ssh_host_key(&endpoint).unwrap(),
            change.fingerprint
        );
        assert!(super::confirm_host_key_change(change).is_err());
        ops_core::keychain::delete_ssh_host_key(&endpoint).unwrap();
    }

    #[tokio::test]
    async fn handshake_distinguishes_remote_disconnect_from_host_key_failure() {
        use tokio::io::AsyncWriteExt;

        let (client, mut peer) = tokio::io::duplex(65536);
        peer.write_all(b"SSH-2.0-test\r\n").await.unwrap();
        // SSH_MSG_DISCONNECT (ByApplication), empty message/language, six padding bytes.
        peer.write_all(&[
            0, 0, 0, 20, 6, 1, 0, 0, 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ])
        .await
        .unwrap();
        peer.shutdown().await.unwrap();
        let result = russh::client::connect_stream(
            super::build_ssh_client_config().into(),
            client,
            super::ClientHandler::new("peer.invalid:22", None, Default::default()),
        )
        .await;
        assert!(matches!(result, Err(russh::Error::Disconnect)));
    }

    #[test]
    fn default_ssh_config_excludes_weak_sha1_and_cbc_algorithms() {
        let cfg = super::build_ssh_client_config();
        assert!(!cfg.preferred.kex.contains(&russh::kex::DH_G14_SHA1));
        assert!(!cfg.preferred.kex.contains(&russh::kex::DH_GEX_SHA1));
        assert!(!cfg
            .preferred
            .key
            .contains(&russh::keys::ssh_key::Algorithm::Rsa { hash: None }));
        assert!(!cfg.preferred.cipher.contains(&russh::cipher::AES_256_CBC));
        assert!(!cfg.preferred.cipher.contains(&russh::cipher::AES_128_CBC));
        assert!(!cfg.preferred.mac.contains(&russh::mac::HMAC_SHA1));
        assert!(!cfg.preferred.mac.contains(&russh::mac::HMAC_SHA1_ETM));
    }

    #[test]
    fn build_socks5_connect_request_encodes_rfc1928_atyp_and_trims_host() {
        let v4 = super::build_socks5_connect_request(" 127.0.0.1 ", 2222).unwrap();
        assert_eq!(v4, vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0x08, 0xae]);

        let v6 = super::build_socks5_connect_request("[2001:db8::1]", 22).unwrap();
        assert_eq!(v6[..4], [0x05, 0x01, 0x00, 0x04]);
        assert_eq!(v6.len(), 22);
        assert_eq!(&v6[20..22], &22u16.to_be_bytes());

        let v6_bare = super::build_socks5_connect_request("  ::1 ", 443).unwrap();
        assert_eq!(v6_bare[..4], [0x05, 0x01, 0x00, 0x04]);
        assert_eq!(v6_bare.len(), 22);

        let domain = super::build_socks5_connect_request(" example.com ", 22).unwrap();
        assert_eq!(domain[..5], [0x05, 0x01, 0x00, 0x03, 11]);
        assert_eq!(&domain[5..16], b"example.com");

        assert!(super::build_socks5_connect_request("bad host", 22).is_err());
        assert!(super::build_socks5_connect_request("bad\nhost", 22).is_err());
    }
}
