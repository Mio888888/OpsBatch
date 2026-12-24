//! Minimal async RFB client: handshake (3.3/3.7/3.8 incl. Apple's "003.889"), security None / VNC / ARD,
//! 32-bit BGRX true-colour framebuffer, Raw + CopyRect + ZRLE + DesktopSize, input and clipboard messages.

use std::io::{Read as _, Write as _};

use anyhow::{anyhow, bail, Context, Result};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf,
};
use zeroize::Zeroizing;

use crate::auth::{
    ard_client_response_with_key, ard_key_event_block, vnc_auth_response, ArdServerHello,
    MAX_DH_KEY_BYTES, MIN_DH_KEY_BYTES,
};

pub const SEC_NONE: u8 = 1;
pub const SEC_VNC: u8 = 2;
pub const SEC_ARD: u8 = 30;

#[derive(Clone, Debug)]
pub struct Options {
    pub username: Option<String>,
    pub password: Option<String>,
    pub shared: bool,
}

/// 根据用户填写的凭据严格选择认证模式，禁止从认证模式静默降级到 `None` 或更弱认证模式：
/// - 填写了用户名+密码 -> 仅接受 Apple ARD（绝不静默降级到 VNC 密码或无认证）；
/// - 仅填写了密码 -> 仅接受 VNC 密码认证（绝不静默降级到无认证）；
/// - 未填写密码 -> 仅接受无认证（None）。
pub fn choose_security(offered: &[u8], has_username: bool, has_password: bool) -> Option<u8> {
    let allowed: &[u8] = match (has_username, has_password) {
        (true, true) => &[SEC_ARD],
        (false, true) => &[SEC_VNC],
        (_, false) => &[SEC_NONE],
    };
    allowed.iter().copied().find(|t| offered.contains(t))
}

/// Why [`choose_security`] found nothing, in terms of what to fill in.
pub fn no_usable_security(
    server_version: &str,
    offered: &[u8],
    has_username: bool,
    has_password: bool,
) -> String {
    if has_username && has_password && !offered.contains(&SEC_ARD) {
        return format!(
            "服务器 {server_version} 未提供 Apple ARD 认证(提供 {offered:?})，为防止认证降级已拒绝连接；如需使用普通 VNC 密码认证，请清空「VNC 用户名」后重试"
        );
    }
    if has_password
        && !has_username
        && offered.contains(&SEC_NONE)
        && !offered.contains(&SEC_VNC)
        && !offered.contains(&SEC_ARD)
    {
        return format!(
            "服务器 {server_version} 仅提供无认证模式(提供 {offered:?})，已配置密码时拒绝静默降级为无认证连接"
        );
    }
    let ard_only =
        offered.contains(&SEC_ARD) && !offered.contains(&SEC_VNC) && !offered.contains(&SEC_NONE);
    if ard_only && !has_username {
        format!("服务器 {server_version} 未开启 VNC 密码认证, 只支持 Apple ARD(提供 {offered:?}): 请在「VNC 用户名」中填写远程 Mac 的登录账户名, 密码填写该账户的登录密码")
    } else if !has_password && (offered.contains(&SEC_VNC) || offered.contains(&SEC_ARD)) {
        format!("服务器 {server_version} 需要密码认证(提供 {offered:?}): 请填写 VNC 密码")
    } else {
        format!("服务器 {server_version} 只提供了不支持的认证方式 {offered:?}(支持 1=无、2=VNC 密码、30=Apple ARD)")
    }
}

fn security_name(sec: u8) -> &'static str {
    match sec {
        SEC_NONE => "无认证",
        SEC_VNC => "VNC 密码",
        SEC_ARD => "Apple ARD",
        _ => "其他",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug)]
pub enum ServerEvent {
    Update(Vec<Rect>),
    /// DesktopSize pseudo-encoding: the framebuffer was replaced by an empty one of this size.
    Resized {
        width: u16,
        height: u16,
    },
    Bell,
    CutText(String),
    /// RFB Extended Clipboard 协议消息（服务端剪贴板能力协商、通知、请求与 UTF-8 内容提供）。
    ExtendedClipboard {
        flags: u32,
        payload: Vec<u8>,
    },
    /// Apple Screen Sharing (`0x14` MiscStatus cmd=2) 通知：远程 Mac 剪贴板已更新，需要发送 `0x0b` 拉取。
    AppleClipboardChanged,
    ColorMap,
}

/// VNC 桌面单边最大分辨率与总 RGBA 缓冲上限（防恶意服务端触发 16 GiB 级 OOM）。
pub const MAX_FRAMEBUFFER_DIMENSION: u16 = 8192;
pub const MAX_FRAMEBUFFER_RGBA_BYTES: usize = 128 * 1024 * 1024;

/// 校验服务端下发的桌面分辨率是否安全（1..=8192 且 RGBA 缓冲不超过 128 MiB）。
pub fn validate_framebuffer_dimensions(width: u16, height: u16) -> Result<usize> {
    if width == 0
        || height == 0
        || width > MAX_FRAMEBUFFER_DIMENSION
        || height > MAX_FRAMEBUFFER_DIMENSION
    {
        bail!(
            "invalid framebuffer dimensions {width}x{height} (expected 1..={MAX_FRAMEBUFFER_DIMENSION})"
        );
    }
    let bytes = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("framebuffer dimensions overflow: {width}x{height}"))?;
    if bytes > MAX_FRAMEBUFFER_RGBA_BYTES {
        bail!(
            "framebuffer size {bytes} bytes exceeds limit {MAX_FRAMEBUFFER_RGBA_BYTES} ({width}x{height})"
        );
    }
    Ok(bytes)
}

/// BGRA framebuffer (matches GPUI's `RenderImage` byte order).
pub struct Framebuffer {
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
}

impl Framebuffer {
    pub fn new(width: u16, height: u16) -> Self {
        let len = validate_framebuffer_dimensions(width, height)
            .expect("framebuffer dimensions must be validated before allocation");
        Self {
            width,
            height,
            data: vec![0; len],
        }
    }
}

pub struct RfbInfo {
    pub name: String,
    pub version: (u32, u32),
    /// The server announced Apple's "003.889": the remote machine is a Mac (Command is its shortcut key).
    pub apple: bool,
    /// 服务端支持 Apple Screen Sharing 原生 PackedScrap (`0x1f`) 剪贴板通道。
    pub apple_pasteboard: bool,
    /// Apple ARD DH 认证导出的 16 字节 AES-128 密钥（用于加密 `0x10` 键盘事件）。
    pub ard_key: Option<[u8; 16]>,
    pub width: u16,
    pub height: u16,
}

/// The server's messages are made of many small fields (Hextile reads single bytes): reading them straight from the
/// socket costs a system call each, so they go through a buffer.
const READ_BUFFER: usize = 128 * 1024;

/// 单次 ZRLE 复用缓冲保留容量上限（4 MiB），超过该峰值后收缩以防长期常驻内存。
const MAX_RETAINED_ZRLE_BUFFER: usize = 4 * 1024 * 1024;

pub struct RfbReader<R> {
    stream: BufReader<R>,
    pub fb: Framebuffer,
    zrle: Decompress,
    /// 跨矩形复用的 ZRLE 压缩输入缓冲
    zrle_comp: Vec<u8>,
    /// 跨矩形复用的 ZRLE 解压输出缓冲
    zrle_out: Vec<u8>,
    /// 跨矩形复用的 64x64 tile 像素暂存区
    zrle_tile: Vec<[u8; 4]>,
    /// 是否连接至 Apple Screen Sharing (`RFB 003.889`) 服务端，以解析 Apple 私有服务端消息。
    apple: bool,
    /// Called as soon as a FramebufferUpdate starts arriving, before its rectangles are read and decoded.
    update_started: Option<Box<dyn FnMut() + Send>>,
}

/// Write side: all client-to-server messages. Kept separate from the reader so a read in progress is never
/// interrupted by input (reading a message is not cancel-safe).
pub struct RfbWriter<W> {
    stream: W,
    width: u16,
    height: u16,
}

async fn read_u8<S: AsyncRead + Unpin>(s: &mut S) -> Result<u8> {
    Ok(s.read_u8().await?)
}

async fn read_reason<S: AsyncRead + Unpin>(s: &mut S) -> Result<String> {
    let len = s.read_u32().await? as usize;
    if len > 4096 {
        bail!("reason string too long");
    }
    let mut buf = vec![0; len];
    s.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 逐块丢弃流中固定数量的字节，避免为跳过扩展负载分配超大缓冲区。
async fn skip_exact<S: AsyncRead + Unpin>(s: &mut S, mut n: usize) -> Result<()> {
    let mut scratch = [0u8; 4096];
    while n > 0 {
        let chunk = n.min(scratch.len());
        s.read_exact(&mut scratch[..chunk]).await?;
        n -= chunk;
    }
    Ok(())
}

/// 按 UTF-8（合法时）或 Latin-1（回退）解码字节串并截断到首个 NUL 字符。
fn decode_text_bytes(bytes: &[u8]) -> String {
    let trimmed = match bytes.iter().position(|&b| b == 0) {
        Some(pos) => &bytes[..pos],
        None => bytes,
    };
    match std::str::from_utf8(trimmed) {
        Ok(s) => s.to_string(),
        Err(_) => trimmed.iter().map(|&c| c as char).collect(),
    }
}

/// 构造 Apple ARD 会话选择回复帧（74 字节：`0, 72, ...` + 64 字节用户名槽位）。
fn ard_session_command(user: &[u8]) -> [u8; 74] {
    let mut out = [0u8; 74];
    out[..10].copy_from_slice(&[0, 72, 0, 1, 0, 0, 0, 0, 1, 0]);
    let copy_len = user.len().min(64);
    out[10..10 + copy_len].copy_from_slice(&user[..copy_len]);
    out
}

/// 处理 Apple Screen Sharing `ClientInit` + `ServerInit` 后服务端发起的会话选择握手机制（`ard_flags & 0x04`）。
async fn ard_session_select<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) -> Result<()> {
    loop {
        let size = s.read_u16().await? as usize;
        if size < 10 {
            bail!("rfb: invalid ARD session info size {size}");
        }
        let mut meta = [0u8; 10];
        s.read_exact(&mut meta).await?;
        let mut user = vec![0u8; size - 10];
        s.read_exact(&mut user).await?;
        s.write_all(&ard_session_command(&user)).await?;

        let res_size = s.read_u16().await? as usize;
        if res_size < 6 {
            bail!("rfb: invalid ARD session result size {res_size}");
        }
        let _pad = s.read_u16().await?;
        let status = s.read_u32().await?;
        skip_exact(s, res_size - 6).await?;
        match status {
            2 | 3 => continue,
            0 | 4 => return Ok(()),
            _ => bail!("rfb: session selection denied (status={status})"),
        }
    }
}

/// Apple ARD `ViewerInfo`（`0x21`）：向 macOS `screensharingd` 声明查看器能力与版本，开启原生消息支持。
pub fn ard_viewer_info_message() -> [u8; 66] {
    let mut out = [0u8; 66];
    out[0] = 0x21;
    out[1] = 0;
    out[2..4].copy_from_slice(&62u16.to_be_bytes());
    out[4..6].copy_from_slice(&1u16.to_be_bytes());
    let mut offset = 6;
    for v in [2u32, 6, 1, 0, 15, 0, 0] {
        out[offset..offset + 4].copy_from_slice(&v.to_be_bytes());
        offset += 4;
    }
    out[offset] = 0xb0;
    out[offset + 2] = 0x0c;
    out[offset + 3] = 0x03;
    out[offset + 4] = 0x90;
    out[offset + 10] = 0x40;
    out
}

/// Apple ARD `SetMode`（`0x0a`）。
pub fn ard_set_mode_message(mode: u8) -> [u8; 4] {
    [0x0a, 0, 0, mode]
}

/// Apple ARD `SetDisplay`（`0x0d`）。
pub fn ard_set_display_message() -> [u8; 8] {
    [0x0d, 1, 0, 0, 0, 0, 0, 0]
}

/// Apple ARD `AutoPasteboard`（`0x15`）：通知 macOS 是否自动推送与接收剪贴板变更通知。
pub fn ard_auto_pasteboard_message(enable: bool) -> [u8; 8] {
    [0x15, 0, 0, if enable { 1 } else { 2 }, 0, 0, 0, 0]
}

/// Apple ARD 主动拉取远程 Mac 剪贴板内容（`0x0b`），服务端将以 `0x1f` PackedScrap 回复。
pub fn ard_fetch_pasteboard_message() -> [u8; 8] {
    [APPLE_MSG_REQUEST, 0, 0, 0, 0, 0, 0, 0]
}

/// Apple ARD 加密键盘事件帧（`0x10` + pad + 16 字节 AES-128-ECB 密文）。
pub fn ard_key_message(key: &[u8; 16], keysym: u32, down: bool, stamp: u32) -> [u8; 18] {
    let block = ard_key_event_block(key, keysym, down, stamp);
    let mut out = [0u8; 18];
    out[0] = 0x10;
    out[1] = 0;
    out[2..18].copy_from_slice(&block);
    out
}

/// Extended Clipboard 伪编码（TigerVNC / RealVNC / QEMU 等现代 VNC 服务端用于 UTF-8 双向剪贴板同步）。
pub const EXTENDED_CLIPBOARD: i32 = -1063131698;
pub const CLIP_FORMAT_UTF8: u32 = 1 << 0;
pub const CLIP_ACTION_CAPS: u32 = 1 << 24;
pub const CLIP_ACTION_REQUEST: u32 = 1 << 25;
pub const CLIP_ACTION_PEEK: u32 = 1 << 26;
pub const CLIP_ACTION_NOTIFY: u32 = 1 << 27;
pub const CLIP_ACTION_PROVIDE: u32 = 1 << 28;
pub const CLIP_MAX_UTF8_BYTES: u32 = 1024 * 1024;
const MAX_CLIPBOARD_WIRE_BYTES: usize = 16 << 20;
const MAX_APPLE_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;
const APPLE_CLIPBOARD_GROW_STEP: usize = 64 * 1024;
const APPLE_TEXT_FLAVOR: &[u8] = b"public.utf8-plain-text";
const APPLE_MSG_REQUEST: u8 = 0x0b;
const APPLE_MSG_MISC_STATUS: u8 = 0x14;
const APPLE_MSG_PACKED_SCRAP: u8 = 0x1f;

/// ZRLE first (best on slow links), then Hextile, CopyRect, Raw, plus DesktopSize (5 encodings for Apple RFB).
const BASE_ENCODINGS: [i32; 5] = [16, 5, 1, 0, -223];
/// Standard / modern VNC servers additionally negotiate TigerVNC Extended Clipboard for UTF-8 sync.
const EXTENDED_ENCODINGS: [i32; 6] = [16, 5, 1, 0, -223, EXTENDED_CLIPBOARD];

pub async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    opts: &Options,
) -> Result<(RfbInfo, RfbReader<ReadHalf<S>>, RfbWriter<WriteHalf<S>>)> {
    // --- version ---
    let mut ver = [0u8; 12];
    s.read_exact(&mut ver).await.context("握手第 1 步: 读取服务器 RFB 版本时连接被对端关闭(服务器接受了 TCP 连接但没有发出 VNC 欢迎信息; 请检查本机代理/VPN 是否接管了该地址, 以及服务器是否限制了来源 IP; 如果刚才多次认证失败, 服务器(如 macOS)可能临时拒绝本机连接, 请等几分钟再试)")?;
    let text = std::str::from_utf8(&ver)
        .map_err(|_| anyhow!("握手第 1 步: 对端发来的不是 RFB 版本串 {ver:?}"))?;
    if !text.starts_with("RFB ") || ver[11] != b'\n' {
        bail!("not an RFB server: {text:?}");
    }
    let major: u32 = text[4..7].parse()?;
    let minor: u32 = text[8..11].parse()?;
    let apple = major == 3 && minor == 889;
    // 对 Apple Screen Sharing (003.889) 原样回发 RFB 003.889 以启用 ARD 剪贴板与扩展协议；其余按 3.8 / 3.7 / 3.3 协商。
    let (cm, cn) = match (major, minor) {
        (3, n) if n >= 8 => (3, 8),
        (3, 7) => (3, 7),
        (m, _) if m > 3 => (3, 8),
        _ => (3, 3),
    };
    let server_version = text.trim_end().to_string();
    let reply_version = if apple {
        "RFB 003.889\n".to_string()
    } else {
        format!("RFB {cm:03}.{cn:03}\n")
    };
    s.write_all(reply_version.as_bytes()).await?;

    // --- security ---
    let has_pw = opts.password.as_deref().is_some_and(|p| !p.is_empty());
    let username = opts.username.as_deref().map(str::trim).unwrap_or("");
    let (sec, offered) = if cn == 3 {
        let t = s.read_u32().await.with_context(|| {
            format!("握手第 2 步: 读取安全类型时连接被对端关闭(服务器 {server_version})")
        })?;
        if t == 0 {
            bail!("server refused: {}", read_reason(&mut s).await?);
        }
        let sec = u8::try_from(t).map_err(|_| anyhow!("unsupported RFB 3.3 security type {t}"))?;
        (sec, vec![sec])
    } else {
        let n = read_u8(&mut s).await.with_context(|| {
            format!("握手第 2 步: 读取安全类型时连接被对端关闭(服务器 {server_version})")
        })? as usize;
        if n == 0 {
            bail!("server refused: {}", read_reason(&mut s).await?);
        }
        let mut types = vec![0u8; n];
        s.read_exact(&mut types).await.with_context(|| {
            format!("握手第 2 步: 读取安全类型列表时连接被对端关闭(服务器 {server_version})")
        })?;
        let chosen = choose_security(&types, !username.is_empty(), has_pw).ok_or_else(|| {
            anyhow!(no_usable_security(
                &server_version,
                &types,
                !username.is_empty(),
                has_pw
            ))
        })?;
        s.write_all(&[chosen]).await?;
        (chosen, types)
    };
    // RFB 3.3 服务端单方面指定安全类型时，同样必须满足本地凭据策略，严禁静默降级到 None/更弱模式。
    if choose_security(&[sec], !username.is_empty(), has_pw) != Some(sec) {
        bail!(no_usable_security(
            &server_version,
            &[sec],
            !username.is_empty(),
            has_pw
        ));
    }

    let mut ard_key: Option<Zeroizing<[u8; 16]>> = None;
    let auth_stage = || {
        format!(
            "握手第 3 步: 认证({}, 服务器 {server_version})时连接被对端关闭",
            security_name(sec)
        )
    };
    match sec {
        SEC_NONE => {}
        SEC_VNC => {
            let mut ch = [0u8; 16];
            s.read_exact(&mut ch).await.with_context(auth_stage)?;
            let pw = opts.password.clone().unwrap_or_default();
            s.write_all(&vnc_auth_response(&pw, &ch))
                .await
                .with_context(auth_stage)?;
        }
        SEC_ARD => {
            let generator = s.read_u16().await.with_context(auth_stage)?;
            let key_len = s.read_u16().await.with_context(auth_stage)? as usize;
            if !(MIN_DH_KEY_BYTES..=MAX_DH_KEY_BYTES).contains(&key_len) {
                bail!("bad ARD key length {key_len}");
            }
            let mut prime = vec![0; key_len];
            s.read_exact(&mut prime).await.with_context(auth_stage)?;
            let mut server_public = vec![0; key_len];
            s.read_exact(&mut server_public)
                .await
                .with_context(auth_stage)?;
            let (enc, cpub, key) = ard_client_response_with_key(
                &ArdServerHello {
                    generator,
                    prime,
                    server_public,
                },
                username,
                opts.password.as_deref().unwrap_or(""),
            )?;
            ard_key = Some(Zeroizing::new(key));
            s.write_all(&enc).await.with_context(auth_stage)?;
            s.write_all(&cpub).await.with_context(auth_stage)?;
        }
        other => bail!("unsupported security type {other}"),
    }
    // SecurityResult is sent for every type in 3.8, and for non-None types in 3.3/3.7.
    if cn == 8 || sec != SEC_NONE {
        let result = s.read_u32().await.with_context(|| format!("握手第 4 步: 等待认证结果时连接被对端关闭(服务器 {server_version}; 认证方式 {sec}; 常见原因: 密码不对而服务器直接断开, 或失败次数过多被临时封锁)"))?;
        if result != 0 {
            // macOS (003.889) 认证失败只发 4 字节状态码且保持 socket 打开不发送 reason 串，强行读取会一直挂死。
            let reason = if cn == 8 && !apple {
                read_reason(&mut s).await.unwrap_or_default()
            } else {
                String::new()
            };
            let check = if sec == SEC_ARD {
                "请检查账户名和登录密码"
            } else {
                "请检查 VNC 密码"
            };
            bail!(
                "authentication failed{}: 认证失败(认证方式 {}, 服务器 {server_version} 提供 {offered:?}), {check}; 多次失败后服务器可能临时拒绝连接",
                if reason.is_empty() { String::new() } else { format!(" ({reason})") },
                security_name(sec),
            );
        }
    }

    // --- init ---
    let init_stage = || {
        format!(
            "握手第 5 步: 读取桌面信息时连接被对端关闭(服务器 {server_version}; 认证方式={}; shared={}; 认证已通过, 可能是服务器拒绝共享连接或当前没有可用桌面)",
            security_name(sec),
            opts.shared
        )
    };
    let init_byte = if apple { 0xc1 } else { opts.shared as u8 };
    s.write_all(&[init_byte]).await.with_context(init_stage)?;
    let width = s.read_u16().await.with_context(init_stage)?;
    let height = s.read_u16().await.with_context(init_stage)?;
    validate_framebuffer_dimensions(width, height).with_context(init_stage)?;
    let mut _pf = [0u8; 16];
    s.read_exact(&mut _pf).await.with_context(init_stage)?;
    let name_bytes = {
        let len = s.read_u32().await.with_context(init_stage)? as usize;
        if len > 1 << 20 {
            bail!("server name too long");
        }
        let mut b = vec![0; len];
        s.read_exact(&mut b).await.with_context(init_stage)?;
        b
    };
    let (name, ard_flags, apple_pasteboard) =
        if apple && name_bytes.len() >= 22 && name_bytes[0] == 0 {
            let flags =
                u32::from_be_bytes([name_bytes[2], name_bytes[3], name_bytes[4], name_bytes[5]]);
            let commands = &name_bytes[6..22];
            let has_pasteboard = (commands[(APPLE_MSG_PACKED_SCRAP as usize) >> 3]
                & (0x80 >> (APPLE_MSG_PACKED_SCRAP & 7)))
                != 0;
            let tail = match name_bytes.iter().rposition(|&b| b == 0) {
                Some(pos) => &name_bytes[pos + 1..],
                None => &name_bytes[..],
            };
            (decode_text_bytes(tail), flags, has_pasteboard)
        } else {
            (decode_text_bytes(&name_bytes), 0, apple)
        };

    if apple && (ard_flags & 0x04) != 0 {
        ard_session_select(&mut s)
            .await
            .context("握手第 5 步: ARD 会话选择失败")?;
    }

    let mut writer_msg = Vec::new();
    if apple {
        // 发送 Apple Screen Sharing 初始化控制帧并打开 AutoPasteboard 自动剪贴板同步，不开启整条流加密。
        writer_msg.extend_from_slice(&ard_viewer_info_message());
        writer_msg.extend_from_slice(&ard_set_mode_message(1));
        writer_msg.extend_from_slice(&ard_set_display_message());
        writer_msg.extend_from_slice(&ard_auto_pasteboard_message(true));
    }
    writer_msg.extend(pixel_format_message());
    // 对 macOS Screen Sharing (RFB 003.889) 保持基础 5 项编码，不发送 TigerVNC Extended Clipboard 伪编码。
    let encodings: &[i32] = if apple {
        &BASE_ENCODINGS
    } else {
        &EXTENDED_ENCODINGS
    };
    writer_msg.extend(set_encodings_message(encodings));
    s.write_all(&writer_msg).await?;
    let (r, w) = tokio::io::split(s);
    Ok((
        RfbInfo {
            name,
            version: (cm, cn),
            apple,
            apple_pasteboard,
            ard_key: ard_key.map(|k| *k),
            width,
            height,
        },
        RfbReader {
            stream: BufReader::with_capacity(READ_BUFFER, r),
            fb: Framebuffer::new(width, height),
            zrle: Decompress::new(true),
            zrle_comp: Vec::new(),
            zrle_out: Vec::new(),
            zrle_tile: vec![[0u8; 4]; 64 * 64],
            apple,
            update_started: None,
        },
        RfbWriter {
            stream: w,
            width,
            height,
        },
    ))
}

fn pixel_format_message() -> Vec<u8> {
    // 32bpp depth 24 little-endian true colour, R<<16 G<<8 B => bytes in memory: B G R X (BGRA).
    let mut m = vec![0u8, 0, 0, 0];
    m.extend_from_slice(&[32, 24, 0, 1]);
    m.extend_from_slice(&255u16.to_be_bytes());
    m.extend_from_slice(&255u16.to_be_bytes());
    m.extend_from_slice(&255u16.to_be_bytes());
    m.extend_from_slice(&[16, 8, 0, 0, 0, 0]);
    m
}

fn set_encodings_message(encs: &[i32]) -> Vec<u8> {
    let mut m = vec![2u8, 0];
    m.extend_from_slice(&(encs.len() as u16).to_be_bytes());
    for e in encs {
        m.extend_from_slice(&e.to_be_bytes());
    }
    m
}

impl<W: AsyncWrite + Unpin> RfbWriter<W> {
    /// The server resized its desktop; update requests must cover the new size.
    pub fn set_size(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
    }

    pub async fn request_update(&mut self, incremental: bool) -> Result<()> {
        self.send_raw(&self.update_request(incremental)).await
    }

    /// FramebufferUpdateRequest for the whole desktop, for batching with [`Self::send_raw`].
    pub fn update_request(&self, incremental: bool) -> [u8; 10] {
        let (w, h) = (self.width.to_be_bytes(), self.height.to_be_bytes());
        [3, incremental as u8, 0, 0, 0, 0, w[0], w[1], h[0], h[1]]
    }

    pub async fn send_key(&mut self, keysym: u32, down: bool) -> Result<()> {
        self.send_raw(&key_message(keysym, down)).await
    }

    pub async fn send_pointer(&mut self, x: u16, y: u16, buttons: u8) -> Result<()> {
        self.send_raw(&pointer_message(x, y, buttons)).await
    }

    pub async fn send_cut_text(&mut self, text: &str) -> Result<()> {
        self.send_raw(&cut_text_message(text)).await
    }

    /// Several messages built with the `*_message` helpers go out in one write.
    pub async fn send_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.stream.write_all(bytes).await?;
        Ok(())
    }
}

pub fn key_message(keysym: u32, down: bool) -> [u8; 8] {
    let k = keysym.to_be_bytes();
    [4, down as u8, 0, 0, k[0], k[1], k[2], k[3]]
}

pub fn pointer_message(x: u16, y: u16, buttons: u8) -> [u8; 6] {
    let (x, y) = (x.to_be_bytes(), y.to_be_bytes());
    [5, buttons, x[0], x[1], y[0], y[1]]
}

/// 构造鼠标事件；Apple Screen Sharing (`RFB 003.889`) 中键 (`0x02`) 与右键 (`0x04`) 位恰好与标准 RFB 互换。
pub fn pointer_message_for(x: u16, y: u16, buttons: u8, apple: bool) -> [u8; 6] {
    let wire_buttons = if apple {
        (buttons & !0x06) | ((buttons & 0x02) << 1) | ((buttons & 0x04) >> 1)
    } else {
        buttons
    };
    pointer_message(x, y, wire_buttons)
}

fn normalize_clipboard_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 构造标准 RFB `ClientCutText` (type=6) 帧（大端无符号长度，发送侧受上限保护）。
fn build_cut_text_frame(bytes: &[u8]) -> Vec<u8> {
    let clamped = if bytes.len() > MAX_CLIPBOARD_WIRE_BYTES {
        &bytes[..MAX_CLIPBOARD_WIRE_BYTES]
    } else {
        bytes
    };
    let len = u32::try_from(clamped.len()).unwrap_or(0);
    let safe_len = len as usize;
    let mut m = Vec::with_capacity(8 + safe_len);
    m.extend_from_slice(&[6u8, 0, 0, 0]);
    m.extend_from_slice(&len.to_be_bytes());
    m.extend_from_slice(&clamped[..safe_len]);
    m
}

/// 编码经典 `ClientCutText`：先按 RFB 协议统一换行符为 `\n`，全为 Latin-1 字符时按单字节编码，含非 Latin-1 字符时按 UTF-8 发送。
pub fn cut_text_message(text: &str) -> Vec<u8> {
    let normalized = normalize_clipboard_text(text);
    if normalized.chars().all(|c| (c as u32) < 256) {
        let bytes: Vec<u8> = normalized
            .chars()
            .take(MAX_CLIPBOARD_WIRE_BYTES)
            .map(|c| c as u8)
            .collect();
        build_cut_text_frame(&bytes)
    } else {
        let bytes = truncate_utf8_bytes(normalized.as_str(), MAX_CLIPBOARD_WIRE_BYTES);
        build_cut_text_frame(bytes.as_bytes())
    }
}

/// Apple Screen Sharing（`RFB 003.889`）经典 `ClientCutText` 始终按 UTF-8 解析，发送前同样统一为 `\n`。
pub fn cut_text_message_utf8(text: &str) -> Vec<u8> {
    let normalized = normalize_clipboard_text(text);
    let truncated = truncate_utf8_bytes(normalized.as_str(), MAX_CLIPBOARD_WIRE_BYTES);
    build_cut_text_frame(truncated.as_bytes())
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 解码经典 `ServerCutText`：优先按 UTF-8 解码（兼容 Apple Screen Sharing 与现代 Linux VNC），非合法 UTF-8 时回退至 Latin-1。
pub fn decode_legacy_cut_text(bytes: &[u8]) -> String {
    let decoded = match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&c| c as char).collect(),
    };
    normalize_clipboard_text(&decoded)
}

/// 构造 Extended Clipboard 消息（`length` 为负数 `-(4 + payload.len())`，发送侧受上限与溢出保护）。
pub fn extended_clipboard_message(flags: u32, payload: &[u8]) -> Vec<u8> {
    let max_payload = MAX_CLIPBOARD_WIRE_BYTES.saturating_sub(4);
    let clamped = if payload.len() > max_payload {
        &payload[..max_payload]
    } else {
        payload
    };
    let total = i32::try_from(4usize.saturating_add(clamped.len())).unwrap_or(4);
    let safe_payload_len = (total as usize).saturating_sub(4);
    let mut m = Vec::with_capacity(8 + 4 + safe_payload_len);
    m.extend_from_slice(&[6u8, 0, 0, 0]);
    m.extend_from_slice(&(-total).to_be_bytes());
    m.extend_from_slice(&flags.to_be_bytes());
    m.extend_from_slice(&clamped[..safe_payload_len]);
    m
}

/// 向服务端声明本客户端支持 UTF-8 Extended Clipboard 能力与最大接收字节数。
pub fn extended_clipboard_caps_message() -> Vec<u8> {
    let flags = CLIP_FORMAT_UTF8
        | CLIP_ACTION_CAPS
        | CLIP_ACTION_REQUEST
        | CLIP_ACTION_PEEK
        | CLIP_ACTION_NOTIFY
        | CLIP_ACTION_PROVIDE;
    extended_clipboard_message(flags, &CLIP_MAX_UTF8_BYTES.to_be_bytes())
}

/// 通知服务端本地剪贴板是否拥有可用 UTF-8 文本。
pub fn extended_clipboard_notify_message(has_utf8: bool) -> Vec<u8> {
    let flags = CLIP_ACTION_NOTIFY | if has_utf8 { CLIP_FORMAT_UTF8 } else { 0 };
    extended_clipboard_message(flags, &[])
}

/// 向服务端请求拉取 UTF-8 剪贴板数据。
pub fn extended_clipboard_request_utf8_message() -> Vec<u8> {
    extended_clipboard_message(CLIP_ACTION_REQUEST | CLIP_FORMAT_UTF8, &[])
}

/// 使用 zlib 压缩打包 Extended Clipboard UTF-8 `PROVIDE` 数据（`4 字节长度 + UTF-8 内容 + NUL`）。
pub fn extended_clipboard_provide_utf8_message(text: &str) -> Result<Vec<u8>> {
    if text.len() >= MAX_CLIPBOARD_WIRE_BYTES {
        bail!("extended clipboard text too large: {} bytes", text.len());
    }
    let len_with_nul = u32::try_from(
        text.len()
            .checked_add(1)
            .ok_or_else(|| anyhow!("length overflow"))?,
    )
    .map_err(|_| anyhow!("extended clipboard text exceeds u32 length"))?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&len_with_nul.to_be_bytes())?;
    encoder.write_all(text.as_bytes())?;
    encoder.write_all(&[0u8])?;
    let compressed = encoder.finish()?;
    if compressed.len() > MAX_CLIPBOARD_WIRE_BYTES.saturating_sub(4) {
        bail!("extended clipboard compressed payload too large");
    }
    Ok(extended_clipboard_message(
        CLIP_ACTION_PROVIDE | CLIP_FORMAT_UTF8,
        &compressed,
    ))
}

/// 从 Extended Clipboard `CAPS` 消息中解析服务端支持的最大 UTF-8 字节数（若不支持 UTF-8 返回 `0`）。
pub fn parse_extended_clipboard_caps(flags: u32, payload: &[u8]) -> u32 {
    if (flags & CLIP_FORMAT_UTF8) == 0 || payload.len() < 4 {
        return 0;
    }
    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
}

/// 解压并解码 Extended Clipboard `PROVIDE` 携带的 UTF-8 文本，限制最大解压体积以防异常包。
pub fn decode_extended_clipboard_utf8(payload: &[u8]) -> Result<String> {
    let mut raw = Vec::new();
    let decoder = ZlibDecoder::new(payload);
    decoder
        .take((MAX_CLIPBOARD_WIRE_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_CLIPBOARD_WIRE_BYTES {
        bail!("extended clipboard payload too large");
    }
    if raw.len() < 4 {
        bail!("extended clipboard payload truncated");
    }
    let size = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    let end = 4usize.saturating_add(size).min(raw.len());
    let text_bytes = &raw[4..end];
    let text = String::from_utf8_lossy(text_bytes);
    Ok(normalize_clipboard_text(text.trim_end_matches('\0')))
}

/// 构造 Apple PackedScrap (`0x1f`) 剪贴板写入帧：使用 `public.utf8-plain-text` flavor 并以 `Z_SYNC_FLUSH` 压缩边界输出。
pub fn encode_apple_packed_text(text: &str) -> Result<Vec<u8>> {
    let normalized = normalize_clipboard_text(text);
    let data = normalized.as_bytes();
    let scrap = if data.is_empty() {
        vec![0u8; 4]
    } else {
        let fixed = 4 + 4 + APPLE_TEXT_FLAVOR.len() + 4 + 4 + 4;
        if data.len() > MAX_APPLE_CLIPBOARD_BYTES - fixed {
            bail!("apple clipboard text too large");
        }
        let flavor_len = u32::try_from(APPLE_TEXT_FLAVOR.len())
            .map_err(|_| anyhow!("apple clipboard flavor length overflow"))?;
        let data_len = u32::try_from(data.len())
            .map_err(|_| anyhow!("apple clipboard data length overflow"))?;
        let mut s = Vec::with_capacity(fixed + data.len());
        s.extend_from_slice(&1u32.to_be_bytes());
        s.extend_from_slice(&flavor_len.to_be_bytes());
        s.extend_from_slice(APPLE_TEXT_FLAVOR);
        s.extend_from_slice(&0u32.to_be_bytes()); // translation flag
        s.extend_from_slice(&0u32.to_be_bytes()); // no UTI tags
        s.extend_from_slice(&data_len.to_be_bytes());
        s.extend_from_slice(data);
        s
    };

    let mut zbytes = Vec::with_capacity(scrap.len().min(APPLE_CLIPBOARD_GROW_STEP) + 64);
    let mut comp = Compress::new(Compression::best(), true);
    let mut consumed = 0usize;
    loop {
        zbytes.reserve(4096);
        let cap_before = zbytes.capacity();
        let prev_in = comp.total_in();
        let status = comp.compress_vec(&scrap[consumed..], &mut zbytes, FlushCompress::Sync)?;
        consumed += (comp.total_in() - prev_in) as usize;
        if zbytes.len() > MAX_APPLE_CLIPBOARD_BYTES {
            bail!("apple clipboard compressed payload too large");
        }
        if consumed >= scrap.len()
            && (zbytes.len() < cap_before || matches!(status, Status::StreamEnd))
        {
            break;
        }
    }
    if zbytes.len() > MAX_APPLE_CLIPBOARD_BYTES {
        bail!("apple clipboard compressed payload too large");
    }

    let scrap_len =
        u32::try_from(scrap.len()).map_err(|_| anyhow!("apple clipboard scrap length overflow"))?;
    let zbytes_len = u32::try_from(zbytes.len())
        .map_err(|_| anyhow!("apple clipboard compressed length overflow"))?;
    let mut msg = Vec::with_capacity(16 + zbytes.len());
    msg.extend_from_slice(&[APPLE_MSG_PACKED_SCRAP, 0, 0, 0, 0, 0, 0, 0]);
    msg.extend_from_slice(&scrap_len.to_be_bytes());
    msg.extend_from_slice(&zbytes_len.to_be_bytes());
    msg.extend_from_slice(&zbytes);
    Ok(msg)
}

/// 解压并解析 Apple PackedScrap (`0x1f`) 载荷中的首个纯文本 flavor（小容量渐进扩容，忽略非文本及多余富文本格式）。
pub fn decode_apple_packed_text(
    compressed: &[u8],
    uncompressed_size: usize,
) -> Result<Option<String>> {
    if uncompressed_size == 0 {
        return Ok(None);
    }
    if uncompressed_size > MAX_APPLE_CLIPBOARD_BYTES
        || compressed.is_empty()
        || compressed.len() > MAX_APPLE_CLIPBOARD_BYTES
    {
        bail!("apple clipboard size out of range");
    }
    // 使用小容量初始分配并按需渐进扩容，避免恶意服务端仅凭头部声明 16 MiB 触发瞬时大块分配。
    let mut scrap = Vec::with_capacity(uncompressed_size.min(APPLE_CLIPBOARD_GROW_STEP));
    let mut decomp = Decompress::new(true);
    let mut consumed = 0usize;
    while scrap.len() < uncompressed_size {
        let remaining = uncompressed_size - scrap.len();
        let step = remaining.min(APPLE_CLIPBOARD_GROW_STEP);
        if scrap.capacity() - scrap.len() < step {
            scrap.reserve(step);
        }
        let prev_in = decomp.total_in();
        let prev_out = scrap.len();
        let status =
            decomp.decompress_vec(&compressed[consumed..], &mut scrap, FlushDecompress::Sync)?;
        consumed += (decomp.total_in() - prev_in) as usize;
        if scrap.len() >= uncompressed_size {
            break;
        }
        if matches!(status, Status::StreamEnd) {
            bail!("apple clipboard truncated before uncompressed size");
        }
        if consumed >= compressed.len() && scrap.len() == prev_out {
            bail!("apple clipboard compressed data truncated");
        }
    }
    scrap.truncate(uncompressed_size);
    extract_apple_scrap_text(&scrap)
}

fn read_be_u32_at(buf: &[u8], pos: &mut usize) -> Result<u32> {
    if *pos + 4 > buf.len() {
        bail!("truncated apple clipboard archive");
    }
    let v = u32::from_be_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos += 4;
    Ok(v)
}

fn read_counted_utf8<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a str> {
    let n = read_be_u32_at(buf, pos)? as usize;
    if *pos + n > buf.len() {
        bail!("truncated apple clipboard string");
    }
    let s = std::str::from_utf8(&buf[*pos..*pos + n])
        .map_err(|_| anyhow!("invalid UTF-8 in apple clipboard UTI"))?;
    *pos += n;
    Ok(s)
}

fn decode_apple_flavor(data: &[u8], typ: &str) -> Option<String> {
    match typ {
        "public.utf16-plain-text" => {
            let (slice, big) =
                if data.len() >= 2 && (data[0] == 0xfe || data[0] == 0xff) && data[0] != data[1] {
                    (&data[2..], data[0] == 0xfe)
                } else {
                    (data, true)
                };
            let decode_units = |bytes: &[u8], is_be: bool| -> Option<String> {
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| {
                        if is_be {
                            u16::from_be_bytes([c[0], c[1]])
                        } else {
                            u16::from_le_bytes([c[0], c[1]])
                        }
                    })
                    .collect();
                String::from_utf16(&units).ok()
            };
            decode_units(slice, big).or_else(|| decode_units(slice, !big))
        }
        "public.utf8-plain-text" | "public.plain-text" | "NSStringPboardType" => {
            Some(match std::str::from_utf8(data) {
                Ok(s) => s.to_string(),
                Err(_) => data.iter().map(|&b| b as char).collect(),
            })
        }
        _ => None,
    }
}

fn extract_apple_scrap_text(scrap: &[u8]) -> Result<Option<String>> {
    let mut pos = 0usize;
    while pos < scrap.len() {
        let flavors = read_be_u32_at(scrap, &mut pos)?;
        if flavors > 4096 {
            bail!("apple clipboard flavor count out of range: {flavors}");
        }
        for _ in 0..flavors {
            let typ = read_counted_utf8(scrap, &mut pos)?.to_string();
            let _translation = read_be_u32_at(scrap, &mut pos)?;
            let tags = read_be_u32_at(scrap, &mut pos)?;
            if tags > 4096 {
                bail!("apple clipboard UTI tag count out of range: {tags}");
            }
            let mut candidates = vec![typ];
            for _ in 0..tags {
                let class = read_counted_utf8(scrap, &mut pos)?.to_string();
                let value = read_counted_utf8(scrap, &mut pos)?.to_string();
                candidates.push(class);
                candidates.push(value);
            }
            let data_len = read_be_u32_at(scrap, &mut pos)? as usize;
            if pos + data_len > scrap.len() {
                bail!("truncated apple clipboard data");
            }
            let data = &scrap[pos..pos + data_len];
            pos += data_len;
            for candidate in &candidates {
                if let Some(text) = decode_apple_flavor(data, candidate) {
                    return Ok(Some(normalize_clipboard_text(&text)));
                }
            }
        }
    }
    Ok(None)
}

impl<R: AsyncRead + Unpin> RfbReader<R> {
    /// `hook` runs when a FramebufferUpdate starts arriving. Asking for the next update right then (instead of after
    /// the whole one is read and decoded) keeps the server sending while this side is still busy.
    pub fn set_update_hook(&mut self, hook: impl FnMut() + Send + 'static) {
        self.update_started = Some(Box::new(hook));
    }

    /// Read one server message and apply it to the framebuffer.
    pub async fn next_event(&mut self) -> Result<ServerEvent> {
        loop {
            let msg_type = read_u8(&mut self.stream).await?;
            if self.apple {
                match msg_type {
                    // 无负载的 Apple 心跳/空状态通知：直接忽略继续读下一帧。
                    0x04 | 0x07 => continue,
                    APPLE_MSG_MISC_STATUS => {
                        let _pad = read_u8(&mut self.stream).await?;
                        let len = self.stream.read_u16().await? as usize;
                        let mut body = vec![0; len];
                        self.stream.read_exact(&mut body).await?;
                        if body.len() >= 4 && u16::from_be_bytes([body[2], body[3]]) == 2 {
                            return Ok(ServerEvent::AppleClipboardChanged);
                        }
                        continue;
                    }
                    APPLE_MSG_PACKED_SCRAP => {
                        skip_exact(&mut self.stream, 7).await?;
                        let uncompressed = self.stream.read_u32().await? as usize;
                        let compressed_len = self.stream.read_u32().await? as usize;
                        if uncompressed > MAX_APPLE_CLIPBOARD_BYTES
                            || compressed_len > MAX_APPLE_CLIPBOARD_BYTES
                        {
                            bail!("apple clipboard message too large");
                        }
                        let mut compressed = vec![0; compressed_len];
                        self.stream.read_exact(&mut compressed).await?;
                        // 忽略损坏或非文本富剪贴板负载，保证远程桌面显示会话不中断。
                        if let Ok(Some(text)) = decode_apple_packed_text(&compressed, uncompressed)
                        {
                            return Ok(ServerEvent::CutText(text));
                        }
                        continue;
                    }
                    0x20 => {
                        skip_exact(&mut self.stream, 4).await?;
                        let len = self.stream.read_u32().await? as usize;
                        if len > MAX_APPLE_CLIPBOARD_BYTES {
                            bail!("apple drag event too large");
                        }
                        skip_exact(&mut self.stream, len).await?;
                        continue;
                    }
                    0x22 => {
                        let _pad = read_u8(&mut self.stream).await?;
                        let len = self.stream.read_u32().await? as usize;
                        if len > (64 << 20) {
                            bail!("apple file copy record too large");
                        }
                        skip_exact(&mut self.stream, len).await?;
                        continue;
                    }
                    0x23 | 0x51 => {
                        let len = self.stream.read_u16().await? as usize;
                        skip_exact(&mut self.stream, len).await?;
                        continue;
                    }
                    _ => {}
                }
            }
            match msg_type {
                0 => {
                    let _pad = read_u8(&mut self.stream).await?;
                    let n = self.stream.read_u16().await?;
                    if let Some(hook) = self.update_started.as_mut() {
                        hook();
                    }
                    let mut rects = Vec::new();
                    let mut resized = None;
                    for _ in 0..n {
                        let r = Rect {
                            x: self.stream.read_u16().await?,
                            y: self.stream.read_u16().await?,
                            w: self.stream.read_u16().await?,
                            h: self.stream.read_u16().await?,
                        };
                        let enc = self.stream.read_i32().await?;
                        match enc {
                            0 => self.read_raw(r).await?,
                            1 => self.read_copyrect(r).await?,
                            5 => self.read_hextile(r).await?,
                            16 => self.read_zrle(r).await?,
                            -223 => {
                                validate_framebuffer_dimensions(r.w, r.h)?;
                                self.fb = Framebuffer::new(r.w, r.h);
                                resized = Some((r.w, r.h));
                            }
                            other => bail!("unsupported encoding {other}"),
                        }
                        rects.push(r);
                    }
                    if let Some((width, height)) = resized {
                        return Ok(ServerEvent::Resized { width, height });
                    }
                    return Ok(ServerEvent::Update(rects));
                }
                1 => {
                    let mut hdr = [0u8; 5];
                    self.stream.read_exact(&mut hdr).await?;
                    let n = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                    skip_exact(&mut self.stream, n * 6).await?;
                    return Ok(ServerEvent::ColorMap);
                }
                2 => return Ok(ServerEvent::Bell),
                3 => {
                    let mut pad = [0u8; 3];
                    self.stream.read_exact(&mut pad).await?;
                    let signed_len = self.stream.read_i32().await?;
                    if signed_len < 0 {
                        let len = signed_len.unsigned_abs() as usize;
                        if !(4..=MAX_CLIPBOARD_WIRE_BYTES).contains(&len) {
                            bail!("extended cut text length out of range: {len}");
                        }
                        let mut b = vec![0; len];
                        self.stream.read_exact(&mut b).await?;
                        let flags = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                        return Ok(ServerEvent::ExtendedClipboard {
                            flags,
                            payload: b[4..].to_vec(),
                        });
                    } else {
                        let len = signed_len as usize;
                        if len > MAX_CLIPBOARD_WIRE_BYTES {
                            bail!("cut text too large");
                        }
                        let mut b = vec![0; len];
                        self.stream.read_exact(&mut b).await?;
                        return Ok(ServerEvent::CutText(decode_legacy_cut_text(&b)));
                    }
                }
                other => bail!("unknown server message {other}"),
            }
        }
    }

    fn clip(&self, r: Rect) -> Result<()> {
        if r.x as u32 + r.w as u32 > self.fb.width as u32
            || r.y as u32 + r.h as u32 > self.fb.height as u32
        {
            bail!(
                "rect {r:?} outside {}x{} framebuffer",
                self.fb.width,
                self.fb.height
            );
        }
        Ok(())
    }

    async fn read_raw(&mut self, r: Rect) -> Result<()> {
        self.clip(r)?;
        let row_len = r.w as usize * 4;
        for y in 0..r.h as usize {
            let o = ((r.y as usize + y) * self.fb.width as usize + r.x as usize) * 4;
            let row = &mut self.fb.data[o..o + row_len];
            self.stream.read_exact(row).await?;
            // the fourth byte of a 32-bit pixel is padding
            row.as_chunks_mut::<4>()
                .0
                .iter_mut()
                .for_each(|px| px[3] = 255);
        }
        Ok(())
    }

    async fn read_copyrect(&mut self, r: Rect) -> Result<()> {
        self.clip(r)?;
        let sx = self.stream.read_u16().await? as usize;
        let sy = self.stream.read_u16().await? as usize;
        let src = Rect {
            x: sx as u16,
            y: sy as u16,
            w: r.w,
            h: r.h,
        };
        self.clip(src)?;
        let stride = self.fb.width as usize * 4;
        let row_len = r.w as usize * 4;
        // Rows move in place (memmove per row); the order keeps overlapping source rows intact.
        let rows = 0..r.h as usize;
        let mut copy = |y: usize| {
            let from = (sy + y) * stride + sx * 4;
            let to = (r.y as usize + y) * stride + r.x as usize * 4;
            self.fb.data.copy_within(from..from + row_len, to);
        };
        if r.y as usize > sy {
            rows.rev().for_each(&mut copy);
        } else {
            rows.for_each(&mut copy);
        }
        Ok(())
    }

    async fn read_hextile(&mut self, r: Rect) -> Result<()> {
        self.clip(r)?;
        let stride = self.fb.width as usize * 4;
        let mut background = [0u8, 0, 0, 255];
        let mut foreground = [0u8, 0, 0, 255];
        let mut tile = [0u8; 16 * 16 * 4];
        let mut ty = 0u16;
        while ty < r.h {
            let th = (r.h - ty).min(16) as usize;
            let mut tx = 0u16;
            while tx < r.w {
                let tw = (r.w - tx).min(16) as usize;
                let sub = self.stream.read_u8().await?;
                let origin =
                    (r.y as usize + ty as usize) * stride + (r.x as usize + tx as usize) * 4;
                // fills the part of a tile's sub-rectangle that lies inside the tile
                let put =
                    |fb: &mut Framebuffer, x: usize, y: usize, w: usize, h: usize, c: [u8; 4]| {
                        if x >= tw {
                            return;
                        }
                        for yy in y..(y + h).min(th) {
                            let o = origin + yy * stride + x * 4;
                            fb.data[o..o + ((x + w).min(tw) - x) * 4]
                                .as_chunks_mut::<4>()
                                .0
                                .iter_mut()
                                .for_each(|px| px.copy_from_slice(&c));
                        }
                    };
                if sub & 1 != 0 {
                    // raw tile: one read, then row copies
                    let bytes = &mut tile[..tw * th * 4];
                    self.stream.read_exact(bytes).await?;
                    for (y, src) in bytes.chunks_exact(tw * 4).enumerate() {
                        let o = origin + y * stride;
                        let row = &mut self.fb.data[o..o + tw * 4];
                        row.copy_from_slice(src);
                        row.as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .for_each(|px| px[3] = 255);
                    }
                } else {
                    if sub & 2 != 0 {
                        let mut px = [0u8; 4];
                        self.stream.read_exact(&mut px).await?;
                        background = [px[0], px[1], px[2], 255];
                    }
                    if sub & 4 != 0 {
                        let mut px = [0u8; 4];
                        self.stream.read_exact(&mut px).await?;
                        foreground = [px[0], px[1], px[2], 255];
                    }
                    put(&mut self.fb, 0, 0, tw, th, background);
                    if sub & 8 != 0 {
                        let count = self.stream.read_u8().await?;
                        for _ in 0..count {
                            let colour = if sub & 16 != 0 {
                                let mut px = [0u8; 4];
                                self.stream.read_exact(&mut px).await?;
                                [px[0], px[1], px[2], 255]
                            } else {
                                foreground
                            };
                            let xy = self.stream.read_u8().await?;
                            let wh = self.stream.read_u8().await?;
                            let (x, y) = ((xy >> 4) as usize, (xy & 15) as usize);
                            let (w, h) = (((wh >> 4) + 1) as usize, ((wh & 15) + 1) as usize);
                            put(&mut self.fb, x, y, w, h, colour);
                        }
                    }
                }
                tx += 16;
            }
            ty += 16;
        }
        Ok(())
    }

    async fn read_zrle(&mut self, r: Rect) -> Result<()> {
        self.clip(r)?;
        let len = self.stream.read_u32().await? as usize;
        if len > 64 << 20 {
            bail!("ZRLE payload too large");
        }
        self.zrle_comp.resize(len, 0);
        self.stream.read_exact(&mut self.zrle_comp).await?;
        // 整条连接复用同一个 zlib 解压流，并对单矩形解压输出严格设限，阻断 zlib 炸弹引发 OOM。
        let tiles = (r.w as usize)
            .div_ceil(64)
            .checked_mul((r.h as usize).div_ceil(64))
            .ok_or_else(|| anyhow!("ZRLE tile count overflow"))?;
        let px_bytes = (r.w as usize)
            .checked_mul(r.h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow!("ZRLE rect dimensions overflow"))?;
        let max_out = px_bytes
            .saturating_add(tiles.saturating_mul(8))
            .saturating_add(64)
            .min(64 << 20);
        self.zrle_out.clear();
        let before_in = self.zrle.total_in();
        while (self.zrle.total_in() - before_in) < self.zrle_comp.len() as u64 {
            let consumed = (self.zrle.total_in() - before_in) as usize;
            let out_before = self.zrle_out.len();
            if out_before > max_out {
                self.zrle_out.clear();
                bail!("ZRLE decompressed payload exceeds limit");
            }
            let step = (max_out + 1 - out_before).min(64 * 1024);
            let avail = self.zrle_out.capacity() - out_before;
            if avail < step {
                self.zrle_out.reserve(step);
            }
            let decomp_res = self.zrle.decompress_vec(
                &self.zrle_comp[consumed..],
                &mut self.zrle_out,
                FlushDecompress::Sync,
            );
            let written = self.zrle_out.len() - out_before;
            if let Err(e) = decomp_res {
                self.zrle_out.clear();
                bail!("zlib: {e}");
            }
            if self.zrle_out.len() > max_out {
                self.zrle_out.clear();
                bail!("ZRLE decompressed payload exceeds limit");
            }
            if (self.zrle.total_in() - before_in) as usize == consumed && written == 0 {
                bail!("ZRLE stream made no progress");
            }
        }
        let result = decode_zrle_tiles(&self.zrle_out, r, &mut self.fb, &mut self.zrle_tile);
        if self.zrle_comp.capacity() > MAX_RETAINED_ZRLE_BUFFER {
            self.zrle_comp.clear();
            self.zrle_comp.shrink_to(MAX_RETAINED_ZRLE_BUFFER);
        }
        if self.zrle_out.capacity() > MAX_RETAINED_ZRLE_BUFFER {
            self.zrle_out.clear();
            self.zrle_out.shrink_to(MAX_RETAINED_ZRLE_BUFFER);
        }
        result
    }
}

fn decode_zrle_tiles(
    data: &[u8],
    r: Rect,
    fb: &mut Framebuffer,
    scratch: &mut [[u8; 4]],
) -> Result<()> {
    let mut p = 0usize;
    let need = |p: usize, n: usize| -> Result<()> {
        if p + n > data.len() {
            bail!("ZRLE truncated")
        } else {
            Ok(())
        }
    };
    let cpix = |d: &[u8]| -> [u8; 4] { [d[0], d[1], d[2], 255] }; // CPIXEL = B,G,R (3 bytes) for our format
    let stride = fb.width as usize * 4;
    // 栈上固定调色板（ZRLE 调色板上限 127），避免每个 tile 堆分配 Vec。
    let mut pal = [[0u8; 4]; 128];
    let mut ty = 0u16;
    while ty < r.h {
        let th = (r.h - ty).min(64) as usize;
        let mut tx = 0u16;
        while tx < r.w {
            let tw = (r.w - tx).min(64) as usize;
            need(p, 1)?;
            let sub = data[p];
            p += 1;
            let packed = sub & 0x80 != 0; // RLE
            let pal_size = (sub & 0x7f) as usize;
            let pixels = &mut scratch[..tw * th];
            match (packed, pal_size) {
                (false, 0) => {
                    need(p, tw * th * 3)?;
                    for px in pixels.iter_mut() {
                        *px = cpix(&data[p..]);
                        p += 3;
                    }
                }
                (false, 1) => {
                    need(p, 3)?;
                    let c = cpix(&data[p..]);
                    p += 3;
                    pixels.fill(c);
                }
                (false, 2..=16) => {
                    need(p, pal_size * 3)?;
                    for entry in pal.iter_mut().take(pal_size) {
                        *entry = cpix(&data[p..]);
                        p += 3;
                    }
                    let bits = match pal_size {
                        2 => 1,
                        3..=4 => 2,
                        _ => 4,
                    };
                    let row_bytes = (tw * bits).div_ceil(8);
                    need(p, row_bytes * th)?;
                    for y in 0..th {
                        for x in 0..tw {
                            let bit = x * bits;
                            let byte = data[p + y * row_bytes + bit / 8];
                            let idx =
                                ((byte >> (8 - bits - (bit % 8))) & ((1 << bits) - 1)) as usize;
                            if idx >= pal_size {
                                bail!("bad palette index");
                            }
                            pixels[y * tw + x] = pal[idx];
                        }
                    }
                    p += row_bytes * th;
                }
                (true, 0) => {
                    let mut i = 0;
                    while i < pixels.len() {
                        need(p, 3)?;
                        let c = cpix(&data[p..]);
                        p += 3;
                        let run = read_run(data, &mut p)?;
                        if i + run > pixels.len() {
                            bail!("RLE overrun");
                        }
                        pixels[i..i + run].fill(c);
                        i += run;
                    }
                }
                (true, 2..=127) => {
                    need(p, pal_size * 3)?;
                    for entry in pal.iter_mut().take(pal_size) {
                        *entry = cpix(&data[p..]);
                        p += 3;
                    }
                    let mut i = 0;
                    while i < pixels.len() {
                        need(p, 1)?;
                        let b = data[p];
                        p += 1;
                        let idx = (b & 0x7f) as usize;
                        if idx >= pal_size {
                            bail!("bad palette index");
                        }
                        let c = pal[idx];
                        let run = if b & 0x80 != 0 {
                            read_run(data, &mut p)?
                        } else {
                            1
                        };
                        if i + run > pixels.len() {
                            bail!("RLE overrun");
                        }
                        pixels[i..i + run].fill(c);
                        i += run;
                    }
                }
                _ => bail!("invalid ZRLE subencoding {sub}"),
            }
            for y in 0..th {
                let o =
                    (r.y as usize + ty as usize + y) * stride + (r.x as usize + tx as usize) * 4;
                fb.data[o..o + tw * 4].copy_from_slice(pixels[y * tw..(y + 1) * tw].as_flattened());
            }
            tx += 64;
        }
        ty += 64;
    }
    Ok(())
}

fn read_run(data: &[u8], p: &mut usize) -> Result<usize> {
    let mut run = 1usize;
    loop {
        if *p >= data.len() {
            bail!("ZRLE run truncated");
        }
        let b = data[*p] as usize;
        *p += 1;
        run += b;
        if b != 255 {
            return Ok(run);
        }
    }
}
