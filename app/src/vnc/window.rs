//! The VNC window (port of `pages/Vnc/VncPage.tsx` + `vncClipboard.ts`): native RFB session, scaled picture,
//! pointer/keyboard forwarding, two-way clipboard sync, Ctrl+Alt+Del and the connection state cards.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _,
    TitleBar,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_i18n::t;
use ops_vnc::keys::{keysym_for_key, modifier_changes, Mods};
use ops_vnc::{start_session, VncCommand, VncEvent, VncSession};

use crate::rdp::input::{WheelAccumulator, NOTCH};
use crate::remote::surface::{contain_rect, map_point, RemoteSurface, TileLayer};
use crate::window::{self, WindowKind};

/// How long a connection attempt may take before the window gives up (`VNC_CONNECT_WATCHDOG_MS`).
pub const CONNECT_WATCHDOG: Duration = Duration::from_secs(15);
const CLIPBOARD_POLL: Duration = Duration::from_millis(500);
pub const CLIPBOARD_MAX_CHARS: usize = 1_000_000;

const BUTTON_LEFT: u8 = 1;
const BUTTON_MIDDLE: u8 = 2;
const BUTTON_RIGHT: u8 = 4;
const WHEEL_UP: u8 = 8;
const WHEEL_DOWN: u8 = 16;
const WHEEL_LEFT: u8 = 32;
const WHEEL_RIGHT: u8 = 64;

#[derive(Debug, Clone)]
pub struct VncHost {
    pub host_id: String,
    pub name: String,
    pub ip: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VncState {
    Idle,
    Connecting,
    Connected,
    Disconnected,
    Error,
}

impl VncState {
    fn label(self) -> String {
        match self {
            Self::Idle => t!("vnc.state.idle"),
            Self::Connecting => t!("vnc.state.connecting"),
            Self::Connected => t!("vnc.state.connected"),
            Self::Disconnected => t!("vnc.state.disconnected"),
            Self::Error => t!("vnc.state.error"),
        }
    }
}

/// 计算剪贴板文本指纹 `(byte_len, hash)`，用于轮询短路去重，避免超限大文本反复全量拷贝与计数。
fn clipboard_fingerprint(text: &str) -> (usize, u64) {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    (text.len(), hasher.finish())
}

/// Text from the other side is only mirrored when it is small enough and actually new.
pub fn is_syncable_clipboard_text(text: &str, last: Option<&str>) -> bool {
    // 先判重再短路统计字符数，避免剪贴板未变动或超限时遍历整段大文本。
    last != Some(text) && text.chars().take(CLIPBOARD_MAX_CHARS + 1).count() <= CLIPBOARD_MAX_CHARS
}

pub struct VncWindow {
    host: Option<VncHost>,
    query_host_id: String,
    state: VncState,
    status_message: Option<String>,
    session: Option<VncSession>,
    view_only: bool,
    desktop: (u16, u16),
    surface: RemoteSurface,
    /// The picture on screen, one image per tile; only the tiles that changed are replaced.
    tiles: TileLayer,
    focus: FocusHandle,
    stage_bounds: Rc<Cell<(f32, f32, f32, f32)>>,
    last_mods: Modifiers,
    buttons: u8,
    pointer: (u16, u16),
    down_keys: HashMap<String, (u32, Option<Modifiers>)>,
    last_clipboard: Option<String>,
    /// 最近一次轮询观察到的本机剪贴板指纹（含超限文本），防止每 500ms 重复处理大文本。
    last_clipboard_fingerprint: Option<(usize, u64)>,
    clipboard_open: bool,
    clipboard_input: Entity<TextareaState>,
    clipboard_input_synced_local: Option<String>,
    remote_clipboard: Option<String>,
    clipboard_status: Option<String>,
    /// The remote is a Mac (ARD login or Apple's RFB version): Command stays Command. Otherwise it is sent as Ctrl.
    remote_is_mac: bool,
    /// A trackpad sends many small scroll deltas; the remote wants whole notches.
    wheel: WheelAccumulator,
    generation: u64,
    tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl VncWindow {
    pub fn open(host: VncHost, cx: &mut App) {
        let options = window::window_options(WindowKind::Vnc, &t!("vnc.windowTitle"), cx);
        let label = format!("vnc-{}", host.host_id);
        window::open_or_focus(&label, options, cx, move |window, cx| {
            cx.new(|cx| Self::new(Some(host), String::new(), window, cx))
        });
    }

    pub fn open_empty(query_host_id: &str, cx: &mut App) {
        let options = window::window_options(WindowKind::Vnc, &t!("vnc.windowTitle"), cx);
        let q = query_host_id.to_string();
        window::open_or_focus("vnc", options, cx, move |window, cx| {
            cx.new(|cx| Self::new(None, q, window, cx))
        });
    }

    pub fn new(
        host: Option<VncHost>,
        query_host_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak_quit = cx.entity().downgrade();
        let hook_id = crate::app::register_quit_hook(
            move |cx| {
                let _ = weak_quit.update(cx, |this, _| this.disconnect_active());
            },
            cx,
        );
        cx.on_release(move |_, cx| crate::app::unregister_quit_hook(hook_id, cx))
            .detach();
        let focus = cx.focus_handle();
        // Leaving the window (or the picture) must not leave keys and buttons held down on the remote machine.
        let subscriptions = vec![
            cx.on_blur(&focus, window, |this, _, _| this.release_all_input()),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    // 切回 VNC 窗口时立即同步本机剪贴板，并在已连接时自动聚焦画面。
                    this.push_local_clipboard(false, cx);
                    if this.state == VncState::Connected {
                        window.focus(&this.focus, cx);
                    }
                } else {
                    this.release_all_input();
                }
            }),
        ];
        let clipboard_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(t!("vnc.clipboardInputPlaceholder"))
                .auto_grow(3, 6)
        });
        let mut this = Self {
            host,
            query_host_id,
            state: VncState::Idle,
            status_message: None,
            session: None,
            view_only: false,
            desktop: (0, 0),
            surface: RemoteSurface::default(),
            tiles: TileLayer::default(),
            focus,
            stage_bounds: Rc::new(Cell::new((0.0, 0.0, 0.0, 0.0))),
            last_mods: Modifiers::default(),
            buttons: 0,
            pointer: (0, 0),
            down_keys: HashMap::new(),
            last_clipboard: None,
            last_clipboard_fingerprint: None,
            clipboard_open: false,
            clipboard_input,
            clipboard_input_synced_local: None,
            remote_clipboard: None,
            clipboard_status: None,
            remote_is_mac: false,
            wheel: WheelAccumulator::default(),
            generation: 0,
            tasks: Vec::new(),
            _subscriptions: subscriptions,
        };
        if this.host.is_some() {
            window.focus(&this.focus, cx);
            this.connect(window, cx);
        }
        this
    }

    // ---- accessors ----

    pub fn state(&self) -> VncState {
        self.state
    }
    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }
    pub fn desktop(&self) -> (u16, u16) {
        self.desktop
    }
    pub fn surface(&self) -> &RemoteSurface {
        &self.surface
    }
    pub fn view_only(&self) -> bool {
        self.view_only
    }
    /// How many tiles of the picture have an image on screen (all of them once a frame has been drawn).
    pub fn tile_images(&self) -> usize {
        self.tiles.count()
    }
    pub fn clipboard_open(&self) -> bool {
        self.clipboard_open
    }
    pub fn remote_clipboard(&self) -> Option<&str> {
        self.remote_clipboard.as_deref()
    }
    pub fn clipboard_input_text(&self, cx: &App) -> String {
        self.clipboard_input.read(cx).value().to_string()
    }
    pub fn clipboard_status(&self) -> Option<&str> {
        self.clipboard_status.as_deref()
    }

    // ---- connection ----

    pub fn disconnect_active(&mut self) {
        if let Some(session) = self.session.take() {
            session.disconnect();
        }
        self.tasks.clear();
    }

    pub fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        self.disconnect_active();
        self.generation += 1;
        let generation = self.generation;
        self.state = VncState::Connecting;
        self.status_message = Some(t!("vnc.state.connecting"));
        self.surface.clear();
        self.tiles.clear(window);
        self.buttons = 0;
        self.down_keys.clear();
        self.wheel.reset();
        self.last_clipboard = None;
        self.last_clipboard_fingerprint = None;
        self.clipboard_open = false;
        self.clipboard_input_synced_local = None;
        self.remote_clipboard = None;
        self.clipboard_status = None;
        cx.notify();

        let core = crate::services::core(cx);
        let host_id = host.host_id.clone();
        self.tasks.push(cx.spawn_in(window, async move |this, cx| {
            let loaded = ops_core::rt::run(async move {
                let db = core.db.clone();
                ops_core::rt::spawn_blocking(move || ops_vnc::load_vnc_host_config(&db, &host_id))
                    .await
                    .map_err(|e| e.to_string())?
            })
            .await
            .and_then(|r| r);
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match loaded {
                    Ok(config) => this.start(config, generation, window, cx),
                    Err(e) => {
                        this.state = VncState::Error;
                        this.status_message = Some(e);
                        cx.notify();
                    }
                }
            });
        }));

        // The watchdog: a handshake that never finishes becomes an error card.
        self.tasks.push(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CONNECT_WATCHDOG).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation && this.state == VncState::Connecting {
                    this.disconnect_session_only();
                    this.state = VncState::Error;
                    this.status_message = Some(t!("vnc.connectTimeout"));
                    cx.notify();
                }
            });
        }));
    }

    fn disconnect_session_only(&mut self) {
        if let Some(session) = self.session.take() {
            session.disconnect();
        }
    }

    fn start(
        &mut self,
        config: ops_vnc::VncHostConfig,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.view_only = config.view_only;
        // Set from the server's "RFB 003.889" once connected.
        self.remote_is_mac = false;
        let session = start_session(config);
        let events = session.events.clone();
        self.session = Some(session);
        self.tasks.push(cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = events.recv_async().await {
                let mut batch = vec![first];
                while batch.len() < 32 {
                    match events.try_recv() {
                        Ok(e) => batch.push(e),
                        Err(_) => break,
                    }
                }
                if this
                    .update_in(cx, |this, window, cx| {
                        this.on_events(generation, batch, window, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
        // Local clipboard → remote while the window has focus.
        self.tasks
            .push(cx.spawn_in(window, async move |this, cx| loop {
                cx.background_executor().timer(CLIPBOARD_POLL).await;
                if this
                    .update_in(cx, |this, window, cx| {
                        this.sync_local_clipboard(generation, window, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }));
    }

    pub fn on_events(
        &mut self,
        generation: u64,
        batch: Vec<VncEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.generation != generation {
            return;
        }
        let mut changed = false;
        for event in batch {
            match event {
                VncEvent::Connected {
                    width,
                    height,
                    name,
                    apple,
                } => {
                    self.remote_is_mac |= apple;
                    self.desktop = (width, height);
                    self.surface.resize(width, height);
                    self.state = VncState::Connected;
                    self.status_message = (!name.is_empty()).then_some(name);
                    // 会话连上后自动聚焦桌面，剪贴板同步延后到首帧画面就绪后触发（避免首帧前抢发 CutText）。
                    window.focus(&self.focus, cx);
                    changed = true;
                }
                VncEvent::Frame(regions) => {
                    for (rect, bgra) in regions {
                        if self
                            .surface
                            .apply_bgra(self.desktop, rect.x, rect.y, rect.w, rect.h, &bgra)
                            .is_err()
                        {
                            log::warn!("vnc: dropped an out-of-range update");
                        } else {
                            changed = true;
                        }
                    }
                }
                VncEvent::Resized { width, height } => {
                    self.desktop = (width, height);
                    self.surface.resize(width, height);
                    changed = true;
                }
                VncEvent::Clipboard(text) => {
                    self.remote_clipboard = Some(text.clone());
                    self.clipboard_status = Some(t!("vnc.clipboardStatusReceived"));
                    if is_syncable_clipboard_text(&text, self.last_clipboard.as_deref()) {
                        self.last_clipboard = Some(text.clone());
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    changed = true;
                }
                VncEvent::Bell => {}
                VncEvent::Closed { clean, reason } => {
                    if matches!(self.state, VncState::Disconnected | VncState::Error) {
                        continue;
                    }
                    self.state = if clean {
                        VncState::Disconnected
                    } else {
                        VncState::Error
                    };
                    self.status_message = Some(if clean {
                        t!("vnc.state.disconnected")
                    } else {
                        reason.unwrap_or_else(|| t!("vnc.connectionClosedUnexpectedly"))
                    });
                    self.session = None;
                    changed = true;
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn sync_local_clipboard(
        &mut self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.generation != generation
            || self.state != VncState::Connected
            || self.view_only
            || !window.is_window_active()
        {
            return;
        }
        self.push_local_clipboard(false, cx);
    }

    /// 将本机文本剪贴板同步到远端。`force` 为 true 时（按粘贴快捷键前调用）跳过与 `last_clipboard` 的去重，保证远端一定拿到最新内容。
    fn push_local_clipboard(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.view_only || !self.can_send() || !self.surface.has_frame() {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else {
            return;
        };
        let fp = clipboard_fingerprint(&text);
        if !force && self.last_clipboard_fingerprint == Some(fp) {
            return;
        }
        self.last_clipboard_fingerprint = Some(fp);
        if text.chars().take(CLIPBOARD_MAX_CHARS + 1).count() > CLIPBOARD_MAX_CHARS {
            return;
        }
        let last = (!force).then_some(self.last_clipboard.as_deref()).flatten();
        if last == Some(text.as_str()) {
            return;
        }
        if force && text.is_empty() {
            return;
        }
        if let Some(session) = &self.session {
            session.send(VncCommand::Clipboard(text.clone()));
            self.last_clipboard = Some(text);
        }
    }

    /// 切换右上角剪贴板浮层面板；打开时释放远端残留按键并按需自动同步最新本机剪贴板文本，关闭时恢复桌面焦点。
    fn toggle_clipboard_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clipboard_open = !self.clipboard_open;
        if self.clipboard_open {
            self.release_all_input();
            self.clipboard_status = None;
            if let Some(local) = Self::non_empty_local_clipboard(cx) {
                let current = self.clipboard_input.read(cx).value().to_string();
                let should_refresh = current.is_empty()
                    || (self.clipboard_input_synced_local.as_deref() == Some(current.as_str())
                        && local != current);
                if should_refresh {
                    self.clipboard_input
                        .update(cx, |s, cx| s.set_value(local.clone(), window, cx));
                    self.clipboard_input_synced_local = Some(local);
                }
            }
            window.focus(&self.clipboard_input.focus_handle(cx), cx);
        } else {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    /// 读取本机剪贴板中的非空文本。
    fn non_empty_local_clipboard(cx: &App) -> Option<String> {
        cx.read_from_clipboard()
            .and_then(|c| c.text())
            .filter(|t| !t.is_empty())
    }

    /// 从本机系统剪贴板加载文本到浮层输入框。
    fn load_local_clipboard_into_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = Self::non_empty_local_clipboard(cx) {
            self.clipboard_input
                .update(cx, |s, cx| s.set_value(text.clone(), window, cx));
            self.clipboard_input_synced_local = Some(text);
            self.clipboard_status = Some(t!("vnc.clipboardStatusLoaded"));
        } else {
            self.clipboard_status = Some(t!("vnc.clipboardStatusLocalEmpty"));
        }
        cx.notify();
    }

    /// 优先获取浮层输入框内的文本，若为空则回退读取本机系统剪贴板。
    fn clipboard_text_to_send(&self, cx: &App) -> Option<String> {
        let input = self.clipboard_input.read(cx).value().to_string();
        if !input.is_empty() {
            Some(input)
        } else {
            Self::non_empty_local_clipboard(cx)
        }
    }

    /// 将浮层/本机文本同步到远端剪贴板，并在 `trigger_paste` 为真时通过原子粘贴命令等待远端消化后再按节奏触发粘贴组合键。
    fn send_clipboard_to_remote(
        &mut self,
        trigger_paste: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_send() || self.view_only {
            return;
        }
        let Some(text) = self.clipboard_text_to_send(cx) else {
            self.clipboard_status = Some(t!("vnc.clipboardStatusEmptyInput"));
            cx.notify();
            return;
        };
        if trigger_paste {
            self.release_all_input();
            self.clipboard_open = false;
            window.focus(&self.focus, cx);
            self.send(VncCommand::Paste {
                text: text.clone(),
                remote_is_mac: self.remote_is_mac,
            });
            self.last_clipboard = Some(text);
            self.clipboard_status = Some(t!("vnc.clipboardStatusPasted"));
        } else {
            self.send(VncCommand::Clipboard(text.clone()));
            self.last_clipboard = Some(text);
            self.clipboard_status = Some(t!("vnc.clipboardStatusSent"));
        }
        cx.notify();
    }

    /// 将文本转为逐字符按键事件输入远端焦点处（用于 CutText 被禁用或登录框等场景兜底）。
    fn type_clipboard_to_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_send() || self.view_only {
            return;
        }
        let Some(text) = self.clipboard_text_to_send(cx) else {
            self.clipboard_status = Some(t!("vnc.clipboardStatusEmptyInput"));
            cx.notify();
            return;
        };
        self.clipboard_open = false;
        window.focus(&self.focus, cx);
        self.send(VncCommand::TypeText(text));
        self.clipboard_status = Some(t!("vnc.clipboardStatusTyped"));
        cx.notify();
    }

    /// 向远端桌面发送复制快捷键（macOS 为 Super+C，其他系统为 Ctrl+C），触发远端剪贴板回传。
    fn trigger_remote_copy(&mut self, cx: &mut Context<Self>) {
        if !self.can_send() || self.view_only {
            return;
        }
        self.release_all_input();
        self.last_clipboard = None;
        self.last_clipboard_fingerprint = None;
        self.send(VncCommand::Copy {
            remote_is_mac: self.remote_is_mac,
        });
        self.clipboard_status = Some(t!("vnc.clipboardStatusPulling"));
        cx.notify();
    }

    /// 将面板中已收到的远端剪贴板文本再次写入本机系统剪贴板。
    fn copy_remote_to_local(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.remote_clipboard.clone() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.last_clipboard = Some(text);
        self.clipboard_status = Some(t!("vnc.clipboardStatusCopied"));
        cx.notify();
    }

    // ---- input ----

    fn can_send(&self) -> bool {
        self.state == VncState::Connected && self.session.is_some()
    }

    fn send(&self, command: VncCommand) {
        if self.can_send() && !self.view_only {
            if let Some(session) = &self.session {
                session.send(command);
            }
        }
    }

    fn remote_point(&self, pos: Point<Pixels>) -> Option<(u16, u16)> {
        map_point(
            self.stage_bounds.get(),
            self.desktop,
            (f32::from(pos.x), f32::from(pos.y)),
        )
    }

    fn send_pointer(&mut self, point: (u16, u16)) {
        self.pointer = point;
        self.send(VncCommand::Pointer {
            x: point.0,
            y: point.1,
            buttons: self.buttons,
        });
    }

    fn mouse_button(
        &mut self,
        button: MouseButton,
        pos: Point<Pixels>,
        down: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if down {
            window.focus(&self.focus, cx);
        }
        let bit = match button {
            MouseButton::Left => BUTTON_LEFT,
            MouseButton::Middle => BUTTON_MIDDLE,
            MouseButton::Right => BUTTON_RIGHT,
            _ => return,
        };
        let Some(point) = self.remote_point(pos) else {
            return;
        };
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.send_pointer(point);
    }

    /// Sent at once: the session merges the moves that pile up while a write is in flight, and nothing here needs a
    /// repaint (the remote picture shows the pointer itself), so a move costs neither a frame of delay nor a redraw.
    fn mouse_moved(&mut self, pos: Point<Pixels>) {
        let Some(point) = self.remote_point(pos) else {
            return;
        };
        if point != self.pointer {
            self.send_pointer(point);
        }
    }

    fn wheel(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let Some(point) = self.remote_point(ev.position) else {
            return;
        };
        let delta = ev.delta.pixel_delta(px(20.));
        // Same accumulator as the RDP window: a mouse wheel click is one notch, a trackpad adds up to whole notches.
        for (vertical, amount) in self.wheel.push(f32::from(delta.x), f32::from(delta.y)) {
            let bit = match (vertical, amount > 0) {
                (true, true) => WHEEL_UP,
                (true, false) => WHEEL_DOWN,
                (false, false) => WHEEL_LEFT,
                (false, true) => WHEEL_RIGHT,
            };
            for _ in 0..amount.unsigned_abs() / NOTCH as u16 {
                // A wheel notch is a press and release of a virtual button.
                self.send(VncCommand::Pointer {
                    x: point.0,
                    y: point.1,
                    buttons: self.buttons | bit,
                });
                self.send(VncCommand::Pointer {
                    x: point.0,
                    y: point.1,
                    buttons: self.buttons,
                });
            }
        }
        cx.stop_propagation();
    }

    fn key_down(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let m = k.modifiers;
        let key_lower = k.key.to_ascii_lowercase();
        let shortcut = m.control || m.alt || m.platform;
        // 组合快捷键以物理主键语义发送，避免 CapsLock 影响 Cmd+C/Cmd+V 或 Ctrl 产生 ASCII 控制字符。
        let shifted_letter;
        let text = if shortcut {
            shifted_letter = (k.key.chars().count() == 1).then(|| {
                if m.shift {
                    k.key.to_uppercase()
                } else {
                    key_lower.clone()
                }
            });
            shifted_letter.as_deref().or(Some(key_lower.as_str()))
        } else {
            k.key_char.as_deref()
        };
        let Some(sym) = keysym_for_key(&key_lower, text) else {
            return;
        };
        let is_copy_or_cut =
            matches!(key_lower.as_str(), "c" | "x") && (m.platform || m.control) && !m.alt;
        let is_paste = (key_lower == "v" && (m.platform || m.control) && !m.alt)
            || (key_lower == "insert" && m.shift && !m.alt);
        if is_copy_or_cut {
            // 远端即将产出剪贴板文本，清掉本地去重缓存以免相同文本回流被跳过。
            self.last_clipboard = None;
        }
        if is_paste && self.can_send() {
            self.push_local_clipboard(true, cx);
        }

        // 先补齐远端缺失的修饰键状态（避免平台/测试直接投递 KeyDown 组合键时远端只收到孤立字母）。
        let prev_mods = self.last_mods;
        let mods_changed = m != prev_mods;
        if mods_changed {
            self.apply_modifier_changes(m);
        }
        self.send(VncCommand::Key {
            keysym: sym,
            down: true,
        });
        if m.platform {
            // macOS 会吞掉 Command 组合键的 key-up：立即释放主键；若修饰键属于本次临时补按，一并还原防卡键。
            self.send(VncCommand::Key {
                keysym: sym,
                down: false,
            });
            if mods_changed && !prev_mods.platform {
                self.apply_modifier_changes(prev_mods);
            }
        } else {
            self.down_keys
                .insert(key_lower, (sym, mods_changed.then_some(prev_mods)));
        }
        cx.stop_propagation();
    }

    fn key_up(&mut self, ev: &KeyUpEvent) {
        let key_lower = ev.keystroke.key.to_ascii_lowercase();
        if let Some((sym, restore)) = self.down_keys.remove(&key_lower) {
            self.send(VncCommand::Key {
                keysym: sym,
                down: false,
            });
            if let Some(prev) = restore {
                self.apply_modifier_changes(prev);
            }
        }
    }

    fn apply_modifier_changes(&mut self, now: Modifiers) {
        let cmd_as_ctrl = !self.remote_is_mac;
        let mods = |m: Modifiers| {
            Mods {
                shift: m.shift,
                control: m.control,
                alt: m.alt,
                platform: m.platform,
            }
            .for_remote(cmd_as_ctrl)
        };
        for (sym, down) in modifier_changes(mods(self.last_mods), mods(now)) {
            self.send(VncCommand::Key { keysym: sym, down });
        }
        self.last_mods = now;
    }

    fn modifiers_changed(&mut self, now: Modifiers) {
        // 真实硬件修饰键事件到来时，接管先前 key_down 挂起的临时修饰键还原，避免互相冲突。
        for (_, restore) in self.down_keys.values_mut() {
            *restore = None;
        }
        self.apply_modifier_changes(now);
    }

    /// Lets go of everything held down: keys, modifiers and mouse buttons (focus left, or the mouse button was
    /// released outside the picture, where no release event reaches it).
    pub fn release_all_input(&mut self) {
        let keys: Vec<u32> = self.down_keys.drain().map(|(_, (sym, _))| sym).collect();
        for sym in keys {
            self.send(VncCommand::Key {
                keysym: sym,
                down: false,
            });
        }
        self.apply_modifier_changes(Modifiers::default());
        if self.buttons != 0 {
            self.buttons = 0;
            let p = self.pointer;
            self.send_pointer(p);
        }
    }

    pub fn send_ctrl_alt_del(&mut self) {
        self.send(VncCommand::CtrlAltDel);
    }

    // ---- actions ----

    fn close_window(&mut self, window: &mut Window) {
        self.disconnect_active();
        window.remove_window();
    }

    fn close_and_open_assets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.disconnect_active();
        crate::window::request_open_assets(cx);
        window.remove_window();
    }

    fn pill_color(&self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self.state {
            VncState::Connected => theme.success,
            VncState::Connecting => theme.warning,
            VncState::Error => theme.danger,
            _ => theme.muted_foreground,
        }
    }
}

impl Drop for VncWindow {
    fn drop(&mut self) {
        self.disconnect_active();
    }
}

impl Render for VncWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        self.tiles.refresh(&mut self.surface, window);

        let Some(host) = self.host.clone() else {
            return v_flex()
                .id("vnc-window")
                .test_support()
                .size_full()
                .bg(theme.background)
                .text_color(theme.foreground)
                .child(
                    TitleBar::new().child(div().text_size(px(13.)).child(format!(
                        "{} · {}",
                        t!("vnc.windowTitle"),
                        if self.query_host_id.is_empty() {
                            t!("vnc.state.idle")
                        } else {
                            self.query_host_id.clone()
                        }
                    ))),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(t!("vnc.emptyTitle")),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .child(t!("vnc.emptySubtitle")),
                        )
                        .child(
                            Button::new("vnc-open-assets")
                                .primary()
                                .label(t!("vnc.openAssets"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_and_open_assets(window, cx)
                                })),
                        ),
                )
                .into_any_element();
        };

        let connecting = self.state == VncState::Connecting;
        let failed = self.state == VncState::Error;
        let pill = self.pill_color(cx);
        let connected = self.state == VncState::Connected;
        // How much the picture is scaled to fit the window, and what the remote machine calls itself.
        let scale_percent = connected
            .then(|| contain_rect(self.stage_bounds.get(), self.desktop))
            .flatten()
            .map(|(_, _, scale)| (scale * 100.0).round() as u32);
        let server_name = connected.then(|| self.status_message.clone()).flatten();
        let chip = |text: String| {
            div()
                .flex_none()
                .px_1p5()
                .rounded(px(4.))
                .bg(theme.muted)
                .text_size(px(10.))
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let target = if host.ip.is_empty() {
            host.name.clone()
        } else {
            host.ip.clone()
        };
        let bounds_cell = self.stage_bounds.clone();
        let (tiles, desktop, show_picture) =
            (self.tiles.snapshot(), self.desktop, !connecting && !failed);

        let stage = div()
            .id("vnc-stage")
            .test_support()
            .relative()
            .size_full()
            .bg(rgb(0x101417))
            .track_focus(&self.focus)
            .key_context("VncStage")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.mouse_button(MouseButton::Left, ev.position, true, window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.mouse_button(MouseButton::Middle, ev.position, true, window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.mouse_button(MouseButton::Right, ev.position, true, window, cx)
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.mouse_button(MouseButton::Left, ev.position, false, window, cx)
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.mouse_button(MouseButton::Middle, ev.position, false, window, cx)
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.mouse_button(MouseButton::Right, ev.position, false, window, cx)
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.mouse_button(MouseButton::Left, ev.position, false, window, cx)
                }),
            )
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.mouse_button(MouseButton::Middle, ev.position, false, window, cx)
                }),
            )
            .on_mouse_up_out(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.mouse_button(MouseButton::Right, ev.position, false, window, cx)
                }),
            )
            .on_mouse_move(
                cx.listener(|this, ev: &MouseMoveEvent, _, _| this.mouse_moved(ev.position)),
            )
            .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| this.wheel(ev, cx)))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| this.key_down(ev, cx)))
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _, _| this.key_up(ev)))
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, _| {
                this.modifiers_changed(ev.modifiers)
            }))
            .child(
                canvas(
                    move |bounds, _, _| {
                        bounds_cell.set((
                            f32::from(bounds.origin.x),
                            f32::from(bounds.origin.y),
                            f32::from(bounds.size.width),
                            f32::from(bounds.size.height),
                        ));
                        bounds
                    },
                    move |_, bounds, window, _| {
                        if show_picture {
                            let stage = (
                                f32::from(bounds.origin.x),
                                f32::from(bounds.origin.y),
                                f32::from(bounds.size.width),
                                f32::from(bounds.size.height),
                            );
                            if let Some((ox, oy, scale)) = contain_rect(stage, desktop) {
                                tiles.paint(window, desktop, ox, oy, scale);
                            }
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .when(connecting, |d| {
                d.child(
                    v_flex()
                        .id("vnc-connecting")
                        .test_support()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(
                            v_flex()
                                .w(px(460.))
                                .gap_2()
                                .p_4()
                                .rounded(px(12.))
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.popover)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .text_size(px(12.))
                                        .text_color(theme.muted_foreground)
                                        .child(div().size(px(8.)).rounded_full().bg(theme.warning))
                                        .child(t!("vnc.connectingTitle")),
                                )
                                .child(
                                    h_flex().gap_3().items_center().child(Spinner::new()).child(
                                        v_flex()
                                            .child(div().font_weight(FontWeight::SEMIBOLD).child(
                                                t!("vnc.connectTo", target = target.clone()),
                                            ))
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(theme.muted_foreground)
                                                    .child(t!("vnc.connectingSubtitle")),
                                            ),
                                    ),
                                )
                                .child(
                                    div()
                                        .p_2()
                                        .rounded(px(6.))
                                        .bg(theme.muted)
                                        .font_family(crate::theme::mono_font())
                                        .text_size(px(11.))
                                        .child(format!("$ opsbatch vnc connect --target {target}")),
                                ),
                        ),
                )
            })
            .when(failed, |d| {
                d.child(
                    v_flex()
                        .id("vnc-error")
                        .test_support()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .child(
                            v_flex()
                                .w(px(460.))
                                .gap_2()
                                .p_4()
                                .rounded(px(12.))
                                .border_1()
                                .border_color(theme.danger)
                                .bg(theme.popover)
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .text_size(px(12.))
                                        .text_color(theme.danger)
                                        .child(div().size(px(8.)).rounded_full().bg(theme.danger))
                                        .child(t!("vnc.connectFailed")),
                                )
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(t!("vnc.sessionStartFailed")),
                                )
                                .child(
                                    div()
                                        .id("vnc-error-message")
                                        .test_support()
                                        .text_size(px(12.))
                                        .text_color(theme.muted_foreground)
                                        .child(
                                            self.status_message
                                                .clone()
                                                .unwrap_or_else(|| t!("vnc.errorFallback")),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Button::new("vnc-reconnect-card")
                                                .primary()
                                                .label(t!("vnc.reconnect"))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.connect(window, cx)
                                                })),
                                        )
                                        .child(
                                            Button::new("vnc-open-assets")
                                                .label(t!("vnc.openAssets"))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.close_and_open_assets(window, cx)
                                                })),
                                        ),
                                ),
                        ),
                )
            });

        v_flex()
            .id("vnc-window")
            .test_support()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_3()
                        .items_center()
                        .child(
                            v_flex()
                                .min_w_0()
                                .max_w(px(260.))
                                .child(
                                    div()
                                        .id("vnc-host-name")
                                        .test_support()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(host.name.clone()),
                                )
                                .child(
                                    div()
                                        .id("vnc-host-address")
                                        .test_support()
                                        .truncate()
                                        .text_size(px(10.))
                                        .text_color(theme.muted_foreground)
                                        .child(format!("{}:{}", host.ip, host.port)),
                                ),
                        )
                        .child(
                            h_flex()
                                .id("vnc-status")
                                .test_support()
                                .flex_none()
                                .gap_1()
                                .items_center()
                                .text_size(px(11.))
                                .text_color(pill)
                                .child(div().size(px(6.)).rounded_full().bg(pill))
                                .child(self.state.label()),
                        )
                        .when(connected, |bar| {
                            bar.child(
                                h_flex()
                                    .id("vnc-info")
                                    .test_support()
                                    .min_w_0()
                                    .gap_1p5()
                                    .items_center()
                                    .child(chip(format!("{} × {}", self.desktop.0, self.desktop.1)))
                                    .when_some(scale_percent, |row, percent| {
                                        row.child(chip(format!("{percent}%")))
                                    })
                                    .when(self.view_only, |row| {
                                        row.child(
                                            chip(t!("vnc.viewOnly")).text_color(theme.warning),
                                        )
                                    })
                                    .when_some(server_name.clone(), |row, name| {
                                        row.child(
                                            div()
                                                .id("vnc-server-name")
                                                .test_support()
                                                .truncate()
                                                .max_w(px(200.))
                                                .text_size(px(10.))
                                                .text_color(theme.muted_foreground)
                                                .child(name),
                                        )
                                    }),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            Button::new("vnc-clipboard-toggle")
                                .small()
                                .icon(Icon::new(IconName::Copy))
                                .label(t!("vnc.clipboard"))
                                .selected(self.clipboard_open)
                                .disabled(!connected)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_clipboard_panel(window, cx)
                                })),
                        )
                        .child(
                            Button::new("vnc-reconnect")
                                .small()
                                .icon(Icon::new(IconName::RefreshCw))
                                .label(t!("vnc.reconnect"))
                                .disabled(connecting)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.connect(window, cx)),
                                ),
                        )
                        .child(
                            Button::new("vnc-cad")
                                .small()
                                .label("Ctrl Alt Del")
                                .disabled(self.state != VncState::Connected || self.view_only)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.send_ctrl_alt_del();
                                    window.focus(&this.focus, cx);
                                })),
                        )
                        .child(
                            Button::new("vnc-disconnect")
                                .small()
                                .icon(Icon::new(IconName::X))
                                .label(t!("vnc.disconnect"))
                                .on_click(
                                    cx.listener(|this, _, window, _| this.close_window(window)),
                                ),
                        ),
                ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(stage)
                    .when(connected && self.clipboard_open, |container| {
                        let has_remote = self.remote_clipboard.is_some();
                        let remote_preview = self
                            .remote_clipboard
                            .clone()
                            .unwrap_or_else(|| t!("vnc.clipboardEmptyRemote"));
                        container.child(
                            v_flex()
                                .id("vnc-clipboard-panel")
                                .test_support()
                                .absolute()
                                .top(px(12.))
                                .right(px(12.))
                                .w(px(380.))
                                .p_3()
                                .gap_3()
                                .rounded(px(12.))
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.popover)
                                .shadow_lg()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_mouse_down(MouseButton::Middle, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(Icon::new(IconName::Copy).size_3p5())
                                                .child(t!("vnc.clipboardTitle")),
                                        )
                                        .child(
                                            Button::new("vnc-clipboard-close")
                                                .xsmall()
                                                .ghost()
                                                .icon(Icon::new(IconName::X))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_clipboard_panel(window, cx)
                                                })),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(theme.muted_foreground)
                                                        .child(t!("vnc.clipboardToRemote")),
                                                )
                                                .child(
                                                    Button::new("vnc-clipboard-load-local")
                                                        .xsmall()
                                                        .label(t!("vnc.clipboardReadLocal"))
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            this.load_local_clipboard_into_input(
                                                                window, cx,
                                                            )
                                                        })),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .font_family(crate::theme::mono_font())
                                                .text_size(px(12.))
                                                .child(Textarea::new(&self.clipboard_input)),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .flex_wrap()
                                                .child(
                                                    Button::new("vnc-clipboard-paste")
                                                        .small()
                                                        .primary()
                                                        .label(t!("vnc.clipboardPasteAction"))
                                                        .disabled(self.view_only)
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.send_clipboard_to_remote(
                                                                    true, window, cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("vnc-clipboard-send")
                                                        .small()
                                                        .label(t!("vnc.clipboardSendOnly"))
                                                        .disabled(self.view_only)
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.send_clipboard_to_remote(
                                                                    false, window, cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("vnc-clipboard-type")
                                                        .small()
                                                        .label(t!("vnc.clipboardTypeText"))
                                                        .disabled(self.view_only)
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.type_clipboard_to_remote(
                                                                    window, cx,
                                                                )
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                                .child(div().h(px(1.)).w_full().bg(theme.border))
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(theme.muted_foreground)
                                                        .child(t!("vnc.clipboardFromRemote")),
                                                )
                                                .child(
                                                    Button::new("vnc-clipboard-pull")
                                                        .xsmall()
                                                        .label(t!("vnc.clipboardPullAction"))
                                                        .disabled(self.view_only)
                                                        .on_click(cx.listener(
                                                            |this, _, _, cx| {
                                                                this.trigger_remote_copy(cx)
                                                            },
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("vnc-clipboard-remote-text")
                                                .test_support()
                                                .w_full()
                                                .min_h(px(56.))
                                                .max_h(px(110.))
                                                .overflow_y_scroll()
                                                .p_2()
                                                .rounded(px(6.))
                                                .border_1()
                                                .border_color(theme.border)
                                                .bg(theme.muted)
                                                .font_family(crate::theme::mono_font())
                                                .text_size(px(11.))
                                                .text_color(if has_remote {
                                                    theme.foreground
                                                } else {
                                                    theme.muted_foreground
                                                })
                                                .child(remote_preview),
                                        )
                                        .child(
                                            h_flex().justify_end().child(
                                                Button::new("vnc-clipboard-copy-local")
                                                    .small()
                                                    .icon(Icon::new(IconName::Copy))
                                                    .label(t!("vnc.clipboardCopyLocal"))
                                                    .disabled(!has_remote)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.copy_remote_to_local(cx)
                                                    })),
                                            ),
                                        ),
                                )
                                .when_some(self.clipboard_status.clone(), |panel, status| {
                                    panel.child(
                                        div()
                                            .id("vnc-clipboard-status")
                                            .test_support()
                                            .text_size(px(11.))
                                            .text_color(theme.muted_foreground)
                                            .child(status),
                                    )
                                }),
                        )
                    }),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{is_syncable_clipboard_text, CLIPBOARD_MAX_CHARS};

    #[test]
    fn clipboard_text_is_synced_only_when_new_and_not_huge() {
        assert!(is_syncable_clipboard_text("hello", None));
        assert!(!is_syncable_clipboard_text("hello", Some("hello")));
        assert!(is_syncable_clipboard_text("hello", Some("other")));
        assert!(!is_syncable_clipboard_text(
            &"x".repeat(CLIPBOARD_MAX_CHARS + 1),
            None
        ));
        assert!(is_syncable_clipboard_text(
            &"x".repeat(CLIPBOARD_MAX_CHARS),
            None
        ));
    }
}
