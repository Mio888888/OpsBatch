//! One live VNC session: connect (optionally through the host's proxy), then run the RFB reader in its own task and
//! translate UI commands into RFB messages. The UI talks to it with two channels.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::io::WriteHalf;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use zeroize::Zeroize;

use crate::client::{
    ard_fetch_pasteboard_message, ard_key_message, connect, cut_text_message,
    cut_text_message_utf8, decode_extended_clipboard_utf8, encode_apple_packed_text,
    extended_clipboard_caps_message, extended_clipboard_notify_message,
    extended_clipboard_provide_utf8_message, extended_clipboard_request_utf8_message, key_message,
    parse_extended_clipboard_caps, pointer_message_for, Options, Rect, RfbWriter, ServerEvent,
    CLIP_ACTION_CAPS, CLIP_ACTION_NOTIFY, CLIP_ACTION_PEEK, CLIP_ACTION_PROVIDE,
    CLIP_ACTION_REQUEST, CLIP_FORMAT_UTF8,
};
use crate::config::VncHostConfig;
use crate::keys;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub enum VncEvent {
    Connected {
        width: u16,
        height: u16,
        name: String,
        apple: bool,
    },
    /// Updated rectangles with their BGRA pixels (row-major, tightly packed).
    Frame(Vec<(Rect, Vec<u8>)>),
    /// The desktop was resized; the next frame update covers the whole new area.
    Resized {
        width: u16,
        height: u16,
    },
    Clipboard(String),
    Bell,
    Closed {
        clean: bool,
        reason: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum VncCommand {
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    Key {
        keysym: u32,
        down: bool,
    },
    /// 原子粘贴流程：先同步剪贴板、等待远端消化，再按节奏发送粘贴组合键。
    Paste {
        text: String,
        remote_is_mac: bool,
    },
    /// 按节奏向远端发送复制组合键（macOS 为 Super+C，其他系统为 Ctrl+C）。
    Copy {
        remote_is_mac: bool,
    },
    /// 逐字符向远端发送模拟按键输入（当远端未同步 CutText 或剪贴板拦截时作为兜底）。
    TypeText(String),
    CtrlAltDel,
    Refresh,
    Clipboard(String),
    Disconnect,
}

pub struct VncSession {
    commands: mpsc::UnboundedSender<VncCommand>,
    pub events: flume::Receiver<VncEvent>,
    task: tokio::task::JoinHandle<()>,
}

impl VncSession {
    pub fn send(&self, command: VncCommand) -> bool {
        self.commands.send(command).is_ok()
    }

    pub fn disconnect(&self) {
        let _ = self.commands.send(VncCommand::Disconnect);
    }

    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for VncSession {
    fn drop(&mut self) {
        let _ = self.commands.send(VncCommand::Disconnect);
        self.task.abort();
    }
}

const VNC_EVENT_CHANNEL_CAPACITY: usize = 64;
const VNC_READER_CHANNEL_CAPACITY: usize = 64;
const CLOSED_EVENT_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// 单次 `TypeText` 允许的最大字符数，防超大文本长时间占用按键队列。
pub(crate) const MAX_TYPE_TEXT_CHARS: usize = 4096;
const MAX_PENDING_TYPE_EVENTS: usize = MAX_TYPE_TEXT_CHARS * 4;
const TYPE_TEXT_KEY_INTERVAL: Duration = Duration::from_millis(6);

pub(crate) async fn send_closed_event(
    event_tx: &flume::Sender<VncEvent>,
    closed: VncEvent,
    timeout: Duration,
) -> bool {
    match event_tx.try_send(closed) {
        Ok(()) => true,
        Err(flume::TrySendError::Full(closed)) => matches!(
            tokio::time::timeout(timeout, event_tx.send_async(closed)).await,
            Ok(Ok(()))
        ),
        Err(flume::TrySendError::Disconnected(_)) => false,
    }
}

/// Start a session for a loaded host configuration.
pub fn start_session(config: VncHostConfig) -> VncSession {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = flume::bounded(VNC_EVENT_CHANNEL_CAPACITY);
    let task = ops_core::rt::spawn(async move {
        let result = run(config, cmd_rx, &event_tx).await;
        let closed = match result {
            Ok(()) => VncEvent::Closed {
                clean: true,
                reason: None,
            },
            Err(e) => VncEvent::Closed {
                clean: false,
                reason: Some(e),
            },
        };
        // 退出前尽力异步发送 Closed 事件，避免阻塞 Tokio 工作线程
        let _ = send_closed_event(&event_tx, closed, CLOSED_EVENT_SEND_TIMEOUT).await;
    });
    VncSession {
        commands: cmd_tx,
        events: event_rx,
        task,
    }
}

/// Aborts the task when dropped, so cancelling the session future also stops the reader (and closes the socket).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn open_stream(config: &VncHostConfig) -> Result<tokio::net::TcpStream, String> {
    let (host, port, proxy) = (config.host.clone(), config.port, config.proxy.clone());
    let addr = format!("{host}:{port}");
    let std_tcp = tokio::task::spawn_blocking(move || {
        ops_ssh::ssh::connect_tcp_stream(&host, port, proxy, CONNECT_TIMEOUT.as_secs())
    })
    .await
    .map_err(|e| format!("VNC TCP 连接线程异常 {addr}: {e}"))?
    .map_err(|e| format!("VNC TCP 连接失败 {addr}: {e}"))?;
    std_tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
    let tcp = tokio::net::TcpStream::from_std(std_tcp).map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).map_err(|e| e.to_string())?;
    Ok(tcp)
}

enum ReaderMsg {
    Event(VncEvent),
    ExtendedClipboard { flags: u32, payload: Vec<u8> },
    AppleClipboardChanged,
}

/// 按会话安全模式编码键盘事件：Apple ARD 会话使用 AES-128 加密 `0x10` 帧，其余使用标准 RFB `0x04` 帧。
struct KeyEncoder {
    ard_key: Option<[u8; 16]>,
    clock: tokio::time::Instant,
}

impl Drop for KeyEncoder {
    fn drop(&mut self) {
        // 析构时清零内存中的 ARD AES-128 会话密钥。
        if let Some(key) = &mut self.ard_key {
            key.zeroize();
        }
    }
}

impl KeyEncoder {
    fn new(ard_key: Option<[u8; 16]>) -> Self {
        Self {
            ard_key,
            clock: tokio::time::Instant::now(),
        }
    }

    fn encode(&self, keysym: u32, down: bool) -> Vec<u8> {
        if let Some(key) = &self.ard_key {
            let stamp = (self.clock.elapsed().as_micros() as u32) | 1;
            ard_key_message(key, keysym, down, stamp).to_vec()
        } else {
            key_message(keysym, down).to_vec()
        }
    }
}

/// 会话级剪贴板状态：跟踪服务端是否完成 Extended Clipboard / Apple 原生剪贴板协商与本地文本。
struct ClipboardState {
    extended: bool,
    server_caps: u32,
    server_utf8_max: u32,
    local_text: Option<String>,
    apple: bool,
    apple_pasteboard: bool,
}

impl ClipboardState {
    fn new(apple: bool, apple_pasteboard: bool) -> Self {
        Self {
            extended: false,
            server_caps: 0,
            server_utf8_max: 0,
            local_text: None,
            apple,
            apple_pasteboard,
        }
    }

    /// 编码本地文本剪贴板为线缆字节；返回 `(wire_bytes, waited_for_request)`。
    fn encode_local(&self, text: &str) -> (Vec<u8>, bool) {
        if self.apple_pasteboard {
            if let Ok(frame) = encode_apple_packed_text(text) {
                return (frame, false);
            }
        }
        if self.extended && (self.server_caps & CLIP_FORMAT_UTF8) != 0 {
            let need_bytes = u32::try_from(text.len().saturating_add(1)).unwrap_or(u32::MAX);
            if self.server_utf8_max > 0
                && need_bytes <= self.server_utf8_max
                && (self.server_caps & CLIP_ACTION_PROVIDE) != 0
            {
                if let Ok(frame) = extended_clipboard_provide_utf8_message(text) {
                    return (frame, false);
                }
            }
            return (extended_clipboard_notify_message(true), true);
        }
        let frame = if self.apple {
            cut_text_message_utf8(text)
        } else {
            cut_text_message(text)
        };
        (frame, false)
    }

    /// 处理服务端发来的 Extended Clipboard 消息，返回可能需要推送到 UI 的剪贴板事件以及需回写的协议帧。
    fn handle_server(
        &mut self,
        flags: u32,
        payload: &[u8],
        view_only: bool,
    ) -> (Option<VncEvent>, Vec<Vec<u8>>, bool) {
        let mut ui_event = None;
        let mut replies = Vec::new();
        let mut fulfilled_request = false;

        if (flags & CLIP_ACTION_CAPS) != 0 {
            // CAPS 消息的高位动作 bit 表示对方支持哪些能力，并非本次消息动作，需直接结束分派。
            self.extended = true;
            self.server_caps = flags;
            self.server_utf8_max = parse_extended_clipboard_caps(flags, payload);
            replies.push(extended_clipboard_caps_message());
            if !view_only {
                if let Some(text) = &self.local_text {
                    replies.push(self.encode_local(text).0);
                }
            }
            return (ui_event, replies, fulfilled_request);
        }
        if (flags & CLIP_ACTION_NOTIFY) != 0 && (flags & CLIP_FORMAT_UTF8) != 0 {
            replies.push(extended_clipboard_request_utf8_message());
        }
        if (flags & CLIP_ACTION_PEEK) != 0 {
            let has_text = !view_only && self.local_text.is_some();
            replies.push(extended_clipboard_notify_message(has_text));
        }
        if (flags & CLIP_ACTION_REQUEST) != 0 && !view_only && (flags & CLIP_FORMAT_UTF8) != 0 {
            if let Some(text) = &self.local_text {
                if let Ok(frame) = extended_clipboard_provide_utf8_message(text) {
                    replies.push(frame);
                    fulfilled_request = true;
                }
            }
        }
        if (flags & CLIP_ACTION_PROVIDE) != 0 && (flags & CLIP_FORMAT_UTF8) != 0 {
            if let Ok(text) = decode_extended_clipboard_utf8(payload) {
                ui_event = Some(VncEvent::Clipboard(text));
            }
        }

        (ui_event, replies, fulfilled_request)
    }
}

/// 发送 VNC 事件到 UI 通道：高频画面/铃声在通道满时直接丢弃避免阻塞协议主循环；关键状态受断开/超时约束。
async fn emit_vnc_event(
    events: &flume::Sender<VncEvent>,
    event: VncEvent,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    if matches!(event, VncEvent::Frame(_) | VncEvent::Bell) {
        return match events.try_send(event) {
            Ok(()) | Err(flume::TrySendError::Full(_)) => true,
            Err(flume::TrySendError::Disconnected(_)) => false,
        };
    }
    match deadline {
        Some(until) => match tokio::time::timeout_at(until, events.send_async(event)).await {
            Ok(Ok(())) | Err(_) => true,
            Ok(Err(_)) => false,
        },
        None => events.send_async(event).await.is_ok(),
    }
}

/// 统一处理 reader 读出的服务端事件（画面、Resize、Extended Clipboard 交互）。
async fn handle_reader_msg(
    msg: Option<Result<ReaderMsg, String>>,
    writer: &mut RfbWriter<WriteHalf<TcpStream>>,
    events: &flume::Sender<VncEvent>,
    clip: &mut ClipboardState,
    view_only: bool,
    deadline: Option<tokio::time::Instant>,
) -> Result<(bool, bool), String> {
    match msg {
        Some(Ok(ReaderMsg::Event(event))) => {
            if let VncEvent::Resized { width, height } = &event {
                writer.set_size(*width, *height);
                writer
                    .request_update(false)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if !emit_vnc_event(events, event, deadline).await {
                return Ok((false, false));
            }
            Ok((true, false))
        }
        Some(Ok(ReaderMsg::ExtendedClipboard { flags, payload })) => {
            let (ui_event, replies, fulfilled) = clip.handle_server(flags, &payload, view_only);
            for raw in replies {
                writer.send_raw(&raw).await.map_err(|e| e.to_string())?;
            }
            if let Some(ev) = ui_event {
                if !emit_vnc_event(events, ev, deadline).await {
                    return Ok((false, fulfilled));
                }
            }
            Ok((true, fulfilled))
        }
        Some(Ok(ReaderMsg::AppleClipboardChanged)) => {
            writer
                .send_raw(&ard_fetch_pasteboard_message())
                .await
                .map_err(|e| e.to_string())?;
            Ok((true, false))
        }
        Some(Err(e)) => Err(e),
        None => Err("VNC 连接已断开".to_string()),
    }
}

/// 分步按节奏写出 4 步组合键（modifier down -> key down -> key up -> modifier up），避免同包粘连被远程 macOS 吞键。
async fn send_key_chord_paced(
    writer: &mut RfbWriter<WriteHalf<TcpStream>>,
    keys_enc: &KeyEncoder,
    chord: [(u32, bool); 4],
) -> Result<(), String> {
    const DELAYS_MS: [u64; 4] = [25, 20, 25, 0];
    for ((sym, down), delay_ms) in chord.into_iter().zip(DELAYS_MS) {
        writer
            .send_raw(&keys_enc.encode(sym, down))
            .await
            .map_err(|e| e.to_string())?;
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    Ok(())
}

/// 在截止时间前持续消费读通道上的服务端消息，确保剪贴板先行被对端落盘或完成 Extended Clipboard `REQUEST -> PROVIDE` 握手。
async fn settle_clipboard_deadline(
    read_rx: &mut mpsc::Receiver<Result<ReaderMsg, String>>,
    writer: &mut RfbWriter<WriteHalf<TcpStream>>,
    events: &flume::Sender<VncEvent>,
    clip: &mut ClipboardState,
    view_only: bool,
    deadline: tokio::time::Instant,
    wait_for_request: bool,
) -> Result<bool, String> {
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(true);
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Ok(true),
            msg = read_rx.recv() => {
                let (keep_going, fulfilled) =
                    handle_reader_msg(msg, writer, events, clip, view_only, Some(deadline)).await?;
                if !keep_going {
                    return Ok(false);
                }
                if wait_for_request && fulfilled {
                    // `PROVIDE` 刚发出，留出缓冲窗口避免紧随其后的快捷键抢跑。
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    return Ok(true);
                }
            }
        }
    }
}

async fn run(
    config: VncHostConfig,
    mut commands: mpsc::UnboundedReceiver<VncCommand>,
    events: &flume::Sender<VncEvent>,
) -> Result<(), String> {
    let tcp = open_stream(&config).await?;
    let opts = Options {
        username: config.username.clone(),
        password: config.password.clone(),
        shared: config.shared,
    };
    let (info, mut reader, mut writer) = tokio::time::timeout(CONNECT_TIMEOUT, connect(tcp, &opts))
        .await
        .map_err(|_| "VNC 握手超时".to_string())?
        .map_err(|e| format!("{e:#}"))?;
    let apple = info.apple;
    let apple_pasteboard = info.apple_pasteboard;
    let key_encoder = KeyEncoder::new(info.ard_key);
    if events
        .send_async(VncEvent::Connected {
            width: info.width,
            height: info.height,
            name: info.name,
            apple,
        })
        .await
        .is_err()
    {
        return Ok(());
    }
    writer
        .request_update(false)
        .await
        .map_err(|e| e.to_string())?;

    // The reader owns the framebuffer; it forwards what changed. It also tells this loop the moment an update starts
    // arriving, and the next request goes out right then, so the server does not wait for decoding and the UI.
    let (want_tx, mut want_rx) = mpsc::unbounded_channel::<()>();
    reader.set_update_hook(move || {
        let _ = want_tx.send(());
    });
    let (read_tx, mut read_rx) =
        mpsc::channel::<Result<ReaderMsg, String>>(VNC_READER_CHANNEL_CAPACITY);
    let _reader_guard = AbortOnDrop(tokio::spawn(async move {
        loop {
            let msg = match reader.next_event().await {
                Ok(ServerEvent::Update(rects)) => {
                    let fb = &reader.fb;
                    let regions = merge_rects(rects)
                        .into_iter()
                        .filter(|r| r.w > 0 && r.h > 0)
                        .map(|r| {
                            let mut pixels = Vec::with_capacity(r.w as usize * r.h as usize * 4);
                            for row in 0..r.h as usize {
                                let o =
                                    ((r.y as usize + row) * fb.width as usize + r.x as usize) * 4;
                                pixels.extend_from_slice(&fb.data[o..o + r.w as usize * 4]);
                            }
                            (r, pixels)
                        })
                        .collect();
                    ReaderMsg::Event(VncEvent::Frame(regions))
                }
                Ok(ServerEvent::Resized { width, height }) => {
                    ReaderMsg::Event(VncEvent::Resized { width, height })
                }
                Ok(ServerEvent::CutText(text)) => ReaderMsg::Event(VncEvent::Clipboard(text)),
                Ok(ServerEvent::ExtendedClipboard { flags, payload }) => {
                    ReaderMsg::ExtendedClipboard { flags, payload }
                }
                Ok(ServerEvent::AppleClipboardChanged) => ReaderMsg::AppleClipboardChanged,
                Ok(ServerEvent::Bell) => ReaderMsg::Event(VncEvent::Bell),
                Ok(ServerEvent::ColorMap) => continue,
                Err(e) => {
                    let _ = read_tx.send(Err(e.to_string())).await;
                    return;
                }
            };
            if read_tx.send(Ok(msg)).await.is_err() {
                return;
            }
        }
    }));

    let view_only = config.view_only;
    let mut clip = ClipboardState::new(apple, apple_pasteboard);
    let mut clipboard_settle_until: Option<tokio::time::Instant> = None;
    let mut clipboard_waiting_request = false;
    // TypeText 待发按键队列：由顶层 select 的 6ms 定时器驱动，保证发键期间 read_rx 与 Disconnect 正常响应。
    let mut pending_type_keys: VecDeque<(u32, bool)> = VecDeque::new();
    let mut type_interval = tokio::time::interval(TYPE_TEXT_KEY_INTERVAL);
    type_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let result = loop {
        tokio::select! {
            msg = read_rx.recv() => {
                match handle_reader_msg(msg, &mut writer, events, &mut clip, view_only, None).await {
                    Ok((true, _)) => {}
                    Ok((false, _)) => break Ok(()),
                    Err(e) => break Err(e),
                }
            },
            _ = type_interval.tick(), if !pending_type_keys.is_empty() => {
                if let Some((sym, down)) = pending_type_keys.pop_front() {
                    if let Err(e) = writer.send_raw(&key_encoder.encode(sym, down)).await {
                        break Err(e.to_string());
                    }
                }
            },
            Some(()) = want_rx.recv() => {
                while want_rx.try_recv().is_ok() {}
                writer.request_update(true).await.map_err(|e| e.to_string())?;
            }
            cmd = commands.recv() => {
                let Some(first) = cmd else { break Ok(()) };
                // Everything that queued up while the last write was in flight goes out together.
                let mut queued = vec![first];
                while queued.len() < 512 {
                    match commands.try_recv() {
                        Ok(c) => queued.push(c),
                        Err(_) => break,
                    }
                }
                // 剪贴板相关与模拟按键/组合键命令拆出单独按序调度，避免同一批或跨批写出时剪贴板未落地先触发快捷键。
                let mut idx = 0;
                let mut exit_ok = false;
                while idx < queued.len() {
                    let mut end = idx;
                    while end < queued.len()
                        && !matches!(
                            queued[end],
                            VncCommand::Clipboard(_)
                                | VncCommand::Paste { .. }
                                | VncCommand::Copy { .. }
                                | VncCommand::TypeText(_)
                        )
                    {
                        end += 1;
                    }
                    if end > idx {
                        let slice = &queued[idx..end];
                        let has_key_input = !view_only
                            && slice.iter().any(|c| {
                                matches!(c, VncCommand::Key { .. } | VncCommand::CtrlAltDel)
                            });
                        if has_key_input {
                            if let Some(deadline) = clipboard_settle_until.take() {
                                let wait_req = clipboard_waiting_request;
                                clipboard_waiting_request = false;
                                if tokio::time::Instant::now() < deadline {
                                    match settle_clipboard_deadline(
                                        &mut read_rx,
                                        &mut writer,
                                        events,
                                        &mut clip,
                                        view_only,
                                        deadline,
                                        wait_req,
                                    )
                                    .await
                                    {
                                        Ok(true) => {}
                                        Ok(false) => {
                                            exit_ok = true;
                                            break;
                                        }
                                        Err(e) => return Err(e),
                                    }
                                }
                            }
                        }
                        let (bytes, disconnect) = encode_commands_with_opts(
                            slice,
                            |incremental| writer.update_request(incremental),
                            view_only,
                            apple,
                            Some(&key_encoder),
                        );
                        if !bytes.is_empty() {
                            if let Err(e) = writer.send_raw(&bytes).await {
                                return Err(e.to_string());
                            }
                        }
                        if disconnect {
                            exit_ok = true;
                            break;
                        }
                    }
                    if end >= queued.len() {
                        break;
                    }
                    match &queued[end] {
                        VncCommand::Clipboard(text) if !view_only => {
                            clip.local_text = Some(text.clone());
                            let (wire, wait_for_request) = clip.encode_local(text);
                            if let Err(e) = writer.send_raw(&wire).await {
                                return Err(e.to_string());
                            }
                            let wait = if wait_for_request {
                                Duration::from_millis(80)
                            } else {
                                Duration::from_millis(120)
                            };
                            clipboard_settle_until = Some(tokio::time::Instant::now() + wait);
                            clipboard_waiting_request = wait_for_request;
                        }
                        VncCommand::Paste {
                            text,
                            remote_is_mac,
                        } if !view_only => {
                            clip.local_text = Some(text.clone());
                            let (wire, wait_for_request) = clip.encode_local(text);
                            if let Err(e) = writer.send_raw(&wire).await {
                                return Err(e.to_string());
                            }
                            let budget = if wait_for_request {
                                Duration::from_millis(120)
                            } else {
                                Duration::from_millis(150)
                            };
                            let deadline = tokio::time::Instant::now() + budget;
                            match settle_clipboard_deadline(
                                &mut read_rx,
                                &mut writer,
                                events,
                                &mut clip,
                                view_only,
                                deadline,
                                wait_for_request,
                            )
                            .await
                            {
                                Ok(true) => {}
                                Ok(false) => {
                                    exit_ok = true;
                                    break;
                                }
                                Err(e) => return Err(e),
                            }
                            clipboard_settle_until = None;
                            clipboard_waiting_request = false;
                            send_key_chord_paced(
                                &mut writer,
                                &key_encoder,
                                keys::paste_chord(*remote_is_mac),
                            )
                            .await?;
                        }
                        VncCommand::Copy { remote_is_mac } if !view_only => {
                            send_key_chord_paced(
                                &mut writer,
                                &key_encoder,
                                keys::copy_chord(*remote_is_mac),
                            )
                            .await?;
                            if clip.apple_pasteboard {
                                tokio::time::sleep(Duration::from_millis(80)).await;
                                writer
                                    .send_raw(&ard_fetch_pasteboard_message())
                                    .await
                                    .map_err(|e| e.to_string())?;
                            }
                        }
                        VncCommand::TypeText(text) if !view_only => {
                            let limited = limit_type_text(text);
                            for sym in keys::keysyms_for_text(limited) {
                                if pending_type_keys.len().saturating_add(2) > MAX_PENDING_TYPE_EVENTS
                                {
                                    break;
                                }
                                pending_type_keys.push_back((sym, true));
                                pending_type_keys.push_back((sym, false));
                            }
                        }
                        _ => {}
                    }
                    idx = end + 1;
                }
                if exit_ok {
                    break Ok(());
                }
            }
        }
    };
    result
}

/// 将单次 `TypeText` 输入安全截断至 `MAX_TYPE_TEXT_CHARS` 个字符（按字符边界）。
pub(crate) fn limit_type_text(text: &str) -> &str {
    match text.char_indices().nth(MAX_TYPE_TEXT_CHARS) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

/// 按默认标准 RFB 模式序列化一批 UI 命令（供现有单元测试调用）。
#[cfg(test)]
pub(crate) fn encode_commands(
    commands: Vec<VncCommand>,
    update_request: impl Fn(bool) -> [u8; 10],
    view_only: bool,
) -> (Vec<u8>, bool) {
    encode_commands_with_opts(&commands, update_request, view_only, false, None)
}

/// The wire bytes for a run of UI commands, and whether one of them asked to disconnect (anything after it is
/// dropped). Consecutive pointer moves with the same buttons collapse into the last one: the remote only needs to
/// know where the pointer ended up, and a slow link must not be left replaying every intermediate position.
fn encode_commands_with_opts(
    commands: &[VncCommand],
    update_request: impl Fn(bool) -> [u8; 10],
    view_only: bool,
    apple: bool,
    key_encoder: Option<&KeyEncoder>,
) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut pointer: Option<(u16, u16, u8)> = None;
    let flush = |out: &mut Vec<u8>, pointer: &mut Option<(u16, u16, u8)>| {
        if let Some((x, y, buttons)) = pointer.take() {
            out.extend_from_slice(&pointer_message_for(x, y, buttons, apple));
        }
    };
    let push_key = |out: &mut Vec<u8>, keysym: u32, down: bool| {
        if let Some(enc) = key_encoder {
            out.extend_from_slice(&enc.encode(keysym, down));
        } else {
            out.extend_from_slice(&key_message(keysym, down));
        }
    };
    let mut disconnect = false;
    for command in commands {
        match command {
            VncCommand::Disconnect => {
                disconnect = true;
                break;
            }
            VncCommand::Refresh => {
                flush(&mut out, &mut pointer);
                out.extend_from_slice(&update_request(false));
            }
            _ if view_only => {}
            VncCommand::Pointer { x, y, buttons } => match pointer {
                Some((_, _, b)) if b == *buttons => pointer = Some((*x, *y, *buttons)),
                _ => {
                    flush(&mut out, &mut pointer);
                    pointer = Some((*x, *y, *buttons));
                }
            },
            VncCommand::Key { keysym, down } => {
                flush(&mut out, &mut pointer);
                push_key(&mut out, *keysym, *down);
            }
            VncCommand::Paste {
                text,
                remote_is_mac,
            } => {
                flush(&mut out, &mut pointer);
                if apple {
                    if let Ok(frame) = encode_apple_packed_text(text) {
                        out.extend_from_slice(&frame);
                    }
                } else {
                    out.extend_from_slice(&cut_text_message(text));
                }
                for (sym, down) in keys::paste_chord(*remote_is_mac) {
                    push_key(&mut out, sym, down);
                }
            }
            VncCommand::Copy { remote_is_mac } => {
                flush(&mut out, &mut pointer);
                for (sym, down) in keys::copy_chord(*remote_is_mac) {
                    push_key(&mut out, sym, down);
                }
            }
            VncCommand::TypeText(text) => {
                flush(&mut out, &mut pointer);
                for sym in keys::keysyms_for_text(text) {
                    push_key(&mut out, sym, true);
                    push_key(&mut out, sym, false);
                }
            }
            VncCommand::CtrlAltDel => {
                flush(&mut out, &mut pointer);
                for (sym, down) in keys::ctrl_alt_del() {
                    push_key(&mut out, sym, down);
                }
            }
            VncCommand::Clipboard(text) => {
                flush(&mut out, &mut pointer);
                if apple {
                    if let Ok(frame) = encode_apple_packed_text(text) {
                        out.extend_from_slice(&frame);
                    }
                } else {
                    out.extend_from_slice(&cut_text_message(text));
                }
            }
        }
    }
    flush(&mut out, &mut pointer);
    (out, disconnect)
}

/// An update made of many small rectangles is forwarded as their bounding box when that costs little extra: one copy
/// and one UI patch instead of dozens. The pixels between the rectangles are already in the framebuffer, so the
/// box is always correct.
pub(crate) fn merge_rects(rects: Vec<Rect>) -> Vec<Rect> {
    if rects.len() < 4 {
        return rects;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    let mut covered = 0u64;
    for r in rects.iter().filter(|r| r.w > 0 && r.h > 0) {
        x0 = x0.min(u32::from(r.x));
        y0 = y0.min(u32::from(r.y));
        x1 = x1.max(u32::from(r.x) + u32::from(r.w));
        y1 = y1.max(u32::from(r.y) + u32::from(r.h));
        covered += u64::from(r.w) * u64::from(r.h);
    }
    if x1 <= x0 || y1 <= y0 {
        return rects;
    }
    let bounding = u64::from(x1 - x0) * u64::from(y1 - y0);
    if rects.len() > 64 || bounding <= covered * 3 {
        vec![Rect {
            x: x0 as u16,
            y: y0 as u16,
            w: (x1 - x0) as u16,
            h: (y1 - y0) as u16,
        }]
    } else {
        rects
    }
}
