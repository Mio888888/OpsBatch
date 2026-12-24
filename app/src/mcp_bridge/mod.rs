//! The external MCP bridge inside the app: starts / stops the HTTP server from the settings, runs the tool calls of
//! outside agents against the terminal sessions (with the permission mode, blocklist and grants of the AI safety
//! settings) and reports everything to the activity window.

pub mod activity;
mod tools;
mod vault;
pub mod window;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use gpui_kit::*;
use ops_ai::mcp_bridge::{BridgeCall, BridgeHandle, ToolOutcome};
use ops_ai::prefs::external_mcp::{self, ApprovalAlert, Mode};
use ops_ai::prefs::PermissionMode;
use ops_i18n::t;
use serde_json::json;

use crate::ai::prefs_store::{self, PrefsStore};
use crate::terminal::executions::ExecStatus;
use crate::terminal::pane::TerminalPane;
use crate::terminal::workspace::{workspace, ConnState, TabKind};
use activity::{Decision, McpActivity, Status, Target};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeStatus {
    Disabled,
    Starting,
    Running(String),
    /// `port_in_use`, `invalid_address` or the system's message.
    Error(String),
}

/// MCP 审批卡片最大等待时间（5 分钟），超时自动拒绝以防挂死。
pub(super) const APPROVAL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub struct McpBridge {
    status: BridgeStatus,
    handle: Option<BridgeHandle>,
    /// `(address, port, token)` the running (or starting) server was started with.
    desired: Option<(String, u16, String)>,
    last_call: Instant,
    calls: flume::Sender<BridgeCall>,
    prefs: Entity<PrefsStore>,
    activity: Entity<McpActivity>,
    /// `<data dir>/mcp`: the discovery file and the launcher script live here.
    dir: std::path::PathBuf,
    launcher: Option<std::path::PathBuf>,
    /// 递增代次与写删锁：确保 discovery 文件写/删严格串行，防止过时启动覆盖或误删新配置。
    discovery_gen: Arc<AtomicU64>,
    discovery_lock: Arc<parking_lot::Mutex<()>>,
}

struct BridgeGlobal {
    bridge: Entity<McpBridge>,
    activity: Entity<McpActivity>,
}
impl Global for BridgeGlobal {}

pub fn bridge(cx: &App) -> Entity<McpBridge> {
    cx.global::<BridgeGlobal>().bridge.clone()
}

pub fn activity(cx: &App) -> Entity<McpActivity> {
    cx.global::<BridgeGlobal>().activity.clone()
}

pub fn shutdown_if_initialized(cx: &mut App) {
    let pair = cx
        .try_global::<BridgeGlobal>()
        .map(|g| (g.bridge.clone(), g.activity.clone()));
    if let Some((bridge, activity)) = pair {
        activity.update(cx, |a, cx| a.cancel_pending(cx));
        bridge.update(cx, |b, cx| {
            let gen = b.discovery_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let discovery =
                ops_ai::mcp_bridge::default_discovery_path(b.dir.parent().unwrap_or(&b.dir));
            let _guard = b.discovery_lock.lock();
            if b.discovery_gen.load(Ordering::Acquire) == gen {
                ops_ai::mcp_bridge::remove_discovery(&discovery);
            }
            drop(_guard);
            b.handle = None;
            b.desired = None;
            b.launcher = None;
            b.status = BridgeStatus::Disabled;
            cx.notify();
        });
    }
}

/// Creates the bridge, follows the shared preferences and serves the tool calls.
pub fn init(cx: &mut App) {
    let (tx, rx) = flume::unbounded::<BridgeCall>();
    let prefs = prefs_store::shared(cx);
    let activity = cx.new(|_| McpActivity::default());
    let activity_for_bridge = activity.clone();
    let bridge = cx.new(|cx| {
        cx.observe(&prefs, |this: &mut McpBridge, prefs, cx| {
            let settings = prefs.read(cx).prefs().external_mcp.clone();
            this.apply(&settings, cx);
        })
        .detach();
        McpBridge {
            status: BridgeStatus::Disabled,
            handle: None,
            desired: None,
            last_call: Instant::now(),
            calls: tx,
            prefs: prefs.clone(),
            activity: activity_for_bridge,
            dir: crate::services::core(cx).data_dir.join("mcp"),
            launcher: None,
            discovery_gen: Arc::new(AtomicU64::new(0)),
            discovery_lock: Arc::new(parking_lot::Mutex::new(())),
        }
    });
    cx.set_global(BridgeGlobal {
        bridge: bridge.clone(),
        activity,
    });
    cx.spawn(async move |cx| {
        while let Ok(call) = rx.recv_async().await {
            cx.update(|cx| dispatch(call, cx));
        }
    })
    .detach();
    // temporary mode switches itself off after the idle timeout
    let watched = bridge.clone();
    cx.spawn(async move |cx| loop {
        cx.background_executor()
            .timer(Duration::from_secs(30))
            .await;
        watched.update(cx, |b, cx| b.check_idle(cx));
    })
    .detach();
}

/// 计算供展示和提示词使用的监听 URL。
fn display_url(url_host: &str, addr: std::net::SocketAddr) -> String {
    let url = external_mcp::http_url(url_host, addr.port(), "");
    if url.is_empty() {
        format!("http://{}{}", addr, external_mcp::HTTP_PATH)
    } else {
        url
    }
}

impl McpBridge {
    pub fn status(&self) -> &BridgeStatus {
        &self.status
    }

    /// The script an MCP client starts for the stdio transport (`opsbatch --mcp-stdio`), once the bridge is running.
    pub fn launcher_path(&self) -> Option<String> {
        matches!(self.status, BridgeStatus::Running(_))
            .then(|| self.launcher.as_ref().map(|p| p.display().to_string()))
            .flatten()
    }

    /// The file the launcher reads the port and token from, while the bridge is running.
    pub fn discovery_path(&self) -> Option<String> {
        matches!(self.status, BridgeStatus::Running(_)).then(|| {
            ops_ai::mcp_bridge::default_discovery_path(self.dir.parent().unwrap_or(&self.dir))
                .display()
                .to_string()
        })
    }

    /// Brings the server in line with the settings: running exactly while "external MCP" is on. The HTTP switch only
    /// decides whether it also listens on the configured address and port; otherwise it listens on loopback (any
    /// free port) for the stdio launcher.
    pub fn apply(&mut self, s: &external_mcp::ExternalMcpSettings, cx: &mut Context<Self>) {
        if !self.prefs.read(cx).loaded() {
            return;
        }
        if !s.enabled {
            self.stop(BridgeStatus::Disabled, cx);
            return;
        }
        if s.http.token.is_empty() {
            // the token protects the bridge whichever transport is used
            self.prefs.update(cx, |p, cx| {
                p.update(cx, |prefs| {
                    prefs.external_mcp.http.token = external_mcp::generate_token()
                })
            });
            return;
        }
        let (address, port) = if s.http.enabled {
            (s.http.listen_address.clone(), s.http.port)
        } else {
            (external_mcp::DEFAULT_HTTP_HOST.to_string(), 0)
        };
        let url_host = if external_mcp::is_wildcard_address(&address) {
            s.http.client_host.clone()
        } else {
            address.clone()
        };
        let wanted = (address.clone(), port, s.http.token.clone());
        if self.desired.as_ref() == Some(&wanted) {
            // 监听通配符地址时若用户只修改了 client_host，直接热更新展示 URL，无需重启监听端口。
            if let (BridgeStatus::Running(cur), Some(handle)) = (&self.status, &self.handle) {
                let next_url = display_url(&url_host, handle.addr);
                if *cur != next_url {
                    self.status = BridgeStatus::Running(next_url);
                    cx.notify();
                }
            }
            return;
        }
        self.handle = None;
        self.desired = Some(wanted.clone());
        self.status = BridgeStatus::Starting;
        cx.notify();
        let calls = self.calls.clone();
        let token = s.http.token.clone();
        let dir = self.dir.clone();
        let discovery = ops_ai::mcp_bridge::default_discovery_path(dir.parent().unwrap_or(&dir));
        let discovery_for_check = discovery.clone();
        let gen = self.discovery_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let current_gen = self.discovery_gen.clone();
        let lock = self.discovery_lock.clone();
        cx.spawn(async move |this, cx| {
            let current_gen_bg = current_gen.clone();
            let lock_bg = lock.clone();
            let result = ops_core::rt::run(async move {
                let handle =
                    ops_ai::mcp_bridge::start(&address, port, token.clone(), calls).await?;
                let addr = handle.addr;
                let dir_for_launcher = dir;
                // discovery 文件与 launcher 脚本的磁盘读写移到后台线程池加锁串行执行，避免阻塞主线程与并发覆盖。
                let launcher = tokio::task::spawn_blocking(move || {
                    let _guard = lock_bg.lock();
                    if current_gen_bg.load(Ordering::Acquire) != gen {
                        return None;
                    }
                    if let Err(e) = ops_ai::mcp_bridge::write_discovery(&discovery, addr, &token) {
                        log::warn!("could not write the MCP discovery file: {e}");
                    }
                    write_launcher(&dir_for_launcher)
                })
                .await
                .ok()
                .flatten();
                Ok::<_, String>((handle, launcher))
            })
            .await
            .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                // 启动过程中若用户修改或关闭了配置，则丢弃过时启动结果（绝不覆盖/误删新配置）。
                if this.desired.as_ref() != Some(&wanted) {
                    return;
                }
                match result {
                    Ok((handle, launcher)) => {
                        let url = display_url(&url_host, handle.addr);
                        this.launcher = launcher;
                        this.last_call = Instant::now();
                        this.status = BridgeStatus::Running(url);
                        this.handle = Some(handle);
                    }
                    Err(e) => {
                        let fail_gen = this.discovery_gen.fetch_add(1, Ordering::AcqRel) + 1;
                        let current_gen = this.discovery_gen.clone();
                        let lock = this.discovery_lock.clone();
                        cx.background_spawn(async move {
                            let _guard = lock.lock();
                            if current_gen.load(Ordering::Acquire) == fail_gen {
                                ops_ai::mcp_bridge::remove_discovery(&discovery_for_check);
                            }
                        })
                        .detach();
                        this.desired = None;
                        this.launcher = None;
                        this.status = BridgeStatus::Error(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn stop(&mut self, status: BridgeStatus, cx: &mut Context<Self>) {
        // 停止桥接时主动取消所有挂起的 Pending 审批卡片，避免客户端超时或卡片悬空。
        self.activity.update(cx, |a, cx| a.cancel_pending(cx));
        let changed = self.handle.is_some()
            || self.desired.is_some()
            || self.launcher.is_some()
            || self.status != status;
        let stop_gen = self.discovery_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let current_gen = self.discovery_gen.clone();
        let lock = self.discovery_lock.clone();
        let discovery =
            ops_ai::mcp_bridge::default_discovery_path(self.dir.parent().unwrap_or(&self.dir));
        cx.background_spawn(async move {
            let _guard = lock.lock();
            if current_gen.load(Ordering::Acquire) == stop_gen {
                ops_ai::mcp_bridge::remove_discovery(&discovery);
            }
        })
        .detach();
        self.handle = None;
        self.desired = None;
        self.launcher = None;
        self.status = status;
        if changed {
            cx.notify();
        }
    }

    fn check_idle(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, BridgeStatus::Running(_)) {
            return;
        }
        let s = &self.prefs.read(cx).prefs().external_mcp;
        if s.mode == Mode::Temporary
            && self.last_call.elapsed() >= Duration::from_secs(s.idle_timeout_minutes as u64 * 60)
        {
            self.prefs.update(cx, |p, cx| {
                p.update(cx, |prefs| prefs.external_mcp.enabled = false)
            });
        }
    }
}

impl Drop for McpBridge {
    fn drop(&mut self) {
        // 应用或桥接实体销毁时加锁串行清理 discovery.json，避免残留失效端口信息。
        let gen = self.discovery_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let _guard = self.discovery_lock.lock();
        if self.discovery_gen.load(Ordering::Acquire) == gen {
            ops_ai::mcp_bridge::remove_discovery(&ops_ai::mcp_bridge::default_discovery_path(
                self.dir.parent().unwrap_or(&self.dir),
            ));
        }
    }
}

/// Writes the script MCP clients start for the stdio transport: it runs this executable in `--mcp-stdio` mode (the
/// path is refreshed at every start, so moving the app does not break a client's config).
fn write_launcher(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    std::fs::create_dir_all(dir).ok()?;
    #[cfg(windows)]
    let (name, body) = (
        "opsbatch-mcp.cmd",
        format!("@echo off\r\n\"{}\" --mcp-stdio %*\r\n", exe.display()),
    );
    #[cfg(not(windows))]
    let (name, body) = (
        "opsbatch-mcp",
        format!(
            "#!/bin/sh\nexec '{}' --mcp-stdio \"$@\"\n",
            exe.display().to_string().replace('\'', "'\\''")
        ),
    );
    let path = dir.join(name);
    std::fs::write(&path, body).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).ok()?;
    }
    Some(path)
}

/// `opsbatch --mcp-stdio`: the stdio launcher. Returns the process exit code.
pub fn run_stdio_launcher() -> i32 {
    let discovery = std::env::var_os(ops_ai::mcp_bridge::DISCOVERY_ENV)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            ops_ai::mcp_bridge::default_discovery_path(&ops_core::paths::run_data_dir())
        });
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    match ops_ai::mcp_bridge::run_stdio_proxy(&discovery, stdin.lock(), &mut stdout) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("opsbatch --mcp-stdio: {e}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Tool calls
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Session {
    id: String,
    name: String,
    ip: String,
    local: bool,
    /// The saved host behind an SSH session.
    host_id: Option<String>,
    state: ConnState,
    active: bool,
    pane: Entity<TerminalPane>,
}

impl Session {
    fn target(&self) -> Target {
        Target {
            session_id: self.id.clone(),
            name: self.name.clone(),
            ip: self.ip.clone(),
            local: self.local,
        }
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "session_id": self.id,
            "name": self.name,
            "host": self.ip,
            "type": if self.local { "local" } else { "ssh" },
            "connected": self.state == ConnState::Connected,
            "active": self.active,
        })
    }
}

fn sessions(cx: &App) -> Vec<Session> {
    let ws = workspace(cx).read(cx);
    let active = ws.active_key().map(str::to_string);
    let mut out = Vec::new();
    for tab in ws.tabs() {
        let is_active = active.as_deref() == Some(tab.key.as_str());
        let name = if tab.kind == TabKind::Local && tab.host_name.is_empty() {
            t!("mcpwin.target.local")
        } else {
            tab.host_name.clone()
        };
        if let Some(pane) = &tab.pane {
            out.push(Session {
                id: pane.read(cx).session_id.clone(),
                name: name.clone(),
                ip: tab.host_ip.clone(),
                local: tab.kind == TabKind::Local,
                host_id: tab.host_id.clone(),
                state: tab.state,
                active: is_active,
                pane: pane.clone(),
            });
        }
        if let Some(split) = &tab.split {
            if let Some(pane) = &split.pane {
                out.push(Session {
                    id: pane.read(cx).session_id.clone(),
                    name: format!("{name} ({})", t!("mcpwin.target.split")),
                    ip: tab.host_ip.clone(),
                    local: tab.kind == TabKind::Local,
                    host_id: tab.host_id.clone(),
                    state: split.state,
                    active: false,
                    pane: pane.clone(),
                });
            }
        }
    }
    out
}

/// The session a call names, else the active one, else the first connected one.
fn resolve(session_id: Option<&str>, cx: &App) -> Result<Session, String> {
    let all = sessions(cx);
    match session_id.filter(|s| !s.is_empty()) {
        Some(id) => all.into_iter().find(|s| s.id == id).ok_or_else(|| {
            format!("Unknown session_id: {id}. Use list_sessions to see the open sessions.")
        }),
        None => all
            .iter()
            .find(|s| s.active && s.state == ConnState::Connected)
            .or_else(|| all.iter().find(|s| s.state == ConnState::Connected))
            .cloned()
            .ok_or_else(|| "No connected terminal session is open in OpsBatch.".to_string()),
    }
}

fn exec_status(s: ExecStatus) -> &'static str {
    match s {
        ExecStatus::Completed => "completed",
        ExecStatus::Closed => "closed",
        ExecStatus::Timeout => "timeout",
        ExecStatus::WriteFailed => "write_failed",
    }
}

fn tail(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    format!(
        "…{}",
        text.chars().skip(count - max_chars).collect::<String>()
    )
}

/// Removes terminal control sequences (colours, reverse video from the shell's paste highlight, OSC titles, ...) and
/// carriage returns, so records and answers contain readable text only.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek().copied() {
                // CSI: parameters, intermediates, one final byte
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ST (ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {}
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

/// zsh pads a missing final newline with a reverse-video `%` and spaces up to the terminal width (PROMPT_EOL_MARK),
/// then draws the next prompt on the same line. Everything from that marker on is prompt, not command output.
fn drop_prompt_artifacts(text: &str) -> String {
    let marker = |line: &str| -> Option<usize> {
        let at = line.find(['%', '#'])?;
        let spaces = line[at + 1..].chars().take_while(|c| *c == ' ').count();
        (spaces >= 10).then_some(at)
    };
    let mut out: Vec<&str> = Vec::new();
    for line in text.lines() {
        match marker(line) {
            Some(at) if line[..at].trim().is_empty() => {}
            Some(at) => out.push(&line[..at]),
            None => out.push(line),
        }
    }
    out.join("\n")
}

/// The line of an answer worth showing in the record: the first output line, else the status note.
fn detail_of(text: &str, command: &str) -> String {
    let clean = strip_ansi(text);
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    // the terminal echoes the command first, and the record already shows it; status notes come last
    let line = lines
        .iter()
        .find(|l| {
            !l.starts_with('[')
                && !command.trim().is_empty()
                && !l.ends_with(command.trim())
                && **l != command.trim()
        })
        .or_else(|| lines.iter().find(|l| !l.starts_with('[')))
        .or_else(|| lines.first())
        .copied()
        .unwrap_or("");
    line.chars().take(300).collect()
}

fn permission_label(mode: PermissionMode) -> &'static str {
    mode.as_str()
}

fn dispatch(call: BridgeCall, cx: &mut App) {
    bridge(cx).update(cx, |b, _| b.last_call = Instant::now());
    let activity = activity(cx);
    window::show(false, cx);
    let BridgeCall {
        tool,
        arguments,
        reply,
    } = call;
    /// Records and answers a call that needs no waiting.
    fn finish_now(
        cx: &mut App,
        activity: &Entity<McpActivity>,
        reply: tokio::sync::oneshot::Sender<ToolOutcome>,
        tool: &str,
        summary: String,
        target: Option<Target>,
        outcome: ToolOutcome,
        detail: String,
    ) {
        let id = activity.update(cx, |a, cx| a.begin(tool, summary, target, cx));
        let status = if outcome.is_error {
            Status::Failed
        } else {
            Status::Done
        };
        let detail = if outcome.is_error && detail.is_empty() {
            tail(&outcome.text, 300)
        } else {
            detail
        };
        activity.update(cx, |a, cx| a.finish(&id, status, detail, cx));
        let _ = reply.send(outcome);
    }
    match tool.as_str() {
        "get_environment" => {
            let limits = crate::ai::runtime::limits(cx);
            let all = sessions(cx);
            let text = serde_json::to_string_pretty(&json!({
                "app": "OpsBatch",
                "version": env!("CARGO_PKG_VERSION"),
                "permission_mode": permission_label(limits.permission_mode),
                "command_timeout_seconds": limits.command_timeout,
                "sessions": all.iter().map(Session::json).collect::<Vec<_>>(),
            }))
            .unwrap_or_default();
            finish_now(
                cx,
                &activity,
                reply,
                "get_environment",
                String::new(),
                None,
                ToolOutcome::ok(text),
                t!(
                    "mcpwin.detail.environment",
                    count = all.len(),
                    mode = permission_label(limits.permission_mode)
                ),
            );
        }
        "list_sessions" => {
            let all = sessions(cx);
            let text =
                serde_json::to_string_pretty(&all.iter().map(Session::json).collect::<Vec<_>>())
                    .unwrap_or_default();
            finish_now(
                cx,
                &activity,
                reply,
                "list_sessions",
                String::new(),
                None,
                ToolOutcome::ok(text),
                t!("mcpwin.detail.sessions", count = all.len()),
            );
        }
        "terminal_read" => {
            let wanted = arguments.get("session_id").and_then(|v| v.as_str());
            let lines = arguments
                .get("lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .clamp(1, 500) as usize;
            match resolve(wanted, cx) {
                Ok(s) => {
                    let text = strip_ansi(&s.pane.read(cx).tail_text(lines));
                    let detail = text.lines().last().unwrap_or("").to_string();
                    finish_now(
                        cx,
                        &activity,
                        reply,
                        "terminal_read",
                        t!("mcpwin.detail.readLines", count = lines),
                        Some(s.target()),
                        ToolOutcome::ok(text),
                        detail,
                    );
                }
                Err(e) => finish_now(
                    cx,
                    &activity,
                    reply,
                    "terminal_read",
                    String::new(),
                    None,
                    ToolOutcome::error(e),
                    String::new(),
                ),
            }
        }
        "terminal_execute" => {
            let command = arguments
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if command.is_empty() {
                return finish_now(
                    cx,
                    &activity,
                    reply,
                    "terminal_execute",
                    String::new(),
                    None,
                    ToolOutcome::error("`command` is required."),
                    String::new(),
                );
            }
            let wanted = arguments
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let timeout = arguments.get("timeout_seconds").and_then(|v| v.as_u64());
            let session = match resolve(wanted.as_deref(), cx) {
                Ok(s) if s.state == ConnState::Connected => s,
                Ok(_) => {
                    return finish_now(
                        cx,
                        &activity,
                        reply,
                        "terminal_execute",
                        command,
                        None,
                        ToolOutcome::error("The session is not connected."),
                        String::new(),
                    )
                }
                Err(e) => {
                    return finish_now(
                        cx,
                        &activity,
                        reply,
                        "terminal_execute",
                        command,
                        None,
                        ToolOutcome::error(e),
                        String::new(),
                    )
                }
            };
            let id = activity.update(cx, |a, cx| {
                a.begin(
                    "terminal_execute",
                    command.clone(),
                    Some(session.target()),
                    cx,
                )
            });
            cx.spawn(async move |cx| {
                let summary_for_detail = command.clone();
                let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel::<ToolOutcome>();
                let (cancel_tx, cancel_rx) = futures::channel::oneshot::channel::<()>();
                let activity_exec = activity.clone();
                let id_exec = id.clone();
                cx.spawn(async move |cx| {
                    let outcome = execute(&id_exec, session, command, timeout, cancel_rx, cx).await;
                    let status = if outcome.is_error {
                        if outcome.text.starts_with("Refused")
                            || outcome.text.starts_with("Rejected")
                        {
                            Status::Denied
                        } else {
                            Status::Failed
                        }
                    } else {
                        Status::Done
                    };
                    let _ = cx.update(|cx| {
                        activity_exec.update(cx, |a, cx| {
                            a.finish(
                                &id_exec,
                                status,
                                detail_of(&outcome.text, &summary_for_detail),
                                cx,
                            )
                        })
                    });
                    let _ = outcome_tx.send(outcome);
                })
                .detach();

                // 监听调用方 reply.closed()：客户端断开或超时时立即取消审批卡片。
                let outcome = ops_core::rt::run(async move {
                    let mut reply = reply;
                    tokio::select! {
                        res = outcome_rx => {
                            if let Ok(o) = res {
                                let _ = reply.send(o);
                            }
                        }
                        _ = reply.closed() => {
                            drop(cancel_tx);
                        }
                    }
                })
                .await;
                let _ = outcome;
            })
            .detach();
        }
        other if tools::handles(other) => tools::dispatch(tool.clone(), arguments, reply, cx),
        other => {
            let _ = reply.send(ToolOutcome::error(format!("Unknown tool: {other}")));
        }
    }
}

/// 异步写入 AI 操作审计表（失败不影响主流程）。
pub(super) fn record_audit(
    core: ops_core::Core,
    action_id: String,
    event: &str,
    command: String,
    session_id: Option<String>,
    host: Option<String>,
    assessment: ops_ai::client::AiActionAssessment,
) {
    let event = event.to_string();
    let _ = ops_core::rt::spawn_blocking(move || {
        let _ = ops_ai::client::ai_record_action_event(
            &core.db,
            ops_ai::client::AiActionAuditEvent {
                action_id,
                event,
                command,
                conversation_id: Some("mcp-bridge".into()),
                session_id,
                host,
                assessment,
            },
        );
    });
}

/// 等待审批决策，并联动调用方断连 (`cancel_rx`) 与最大等待超时 (`APPROVAL_TIMEOUT`)。
pub(super) async fn wait_for_approval(
    rx: futures::channel::oneshot::Receiver<Decision>,
    cancel_rx: futures::channel::oneshot::Receiver<()>,
    cx: &mut AsyncApp,
) -> Result<Decision, &'static str> {
    let exec = cx.background_executor().clone();
    let mut rx_fut = rx.fuse();
    let mut cancel_fut = cancel_rx.fuse();
    let mut timeout_fut = exec.timer(APPROVAL_TIMEOUT).fuse();
    futures::select! {
        res = rx_fut => res.map_err(|_| "Rejected: the approval request was cancelled."),
        _ = cancel_fut => Err("Rejected: the MCP client disconnected."),
        _ = timeout_fut => Err("Rejected: approval timed out after 5 minutes."),
    }
}

/// Policy check, approval and the run of one `terminal_execute`.
async fn execute(
    id: &str,
    session: Session,
    command: String,
    timeout: Option<u64>,
    cancel_rx: futures::channel::oneshot::Receiver<()>,
    cx: &mut AsyncApp,
) -> ToolOutcome {
    let (core, limits, activity) = cx.update(|cx| {
        (
            crate::services::core(cx),
            crate::ai::runtime::limits(cx),
            activity(cx),
        )
    });
    // 观察者模式最先硬拦截，避免在只读模式下触发多余审批或数据库评估。
    if limits.permission_mode == PermissionMode::Observer {
        let assessment = ops_ai::client::AiActionAssessment {
            decision: ops_ai::client::AiActionDecision::Block,
            risk_level: ops_ai::client::AiActionRiskLevel::High,
            risk_score: 90,
            matched_rule: "AI_OBSERVER_MODE".into(),
            reason: "当前为观察者模式（只读），AI 不能执行任何命令。".into(),
            capabilities: vec!["shell".into()],
        };
        let reason = assessment.reason.clone();
        record_audit(
            core,
            id.to_string(),
            "mcp_blocked",
            command,
            Some(session.id.clone()),
            session.host_id.clone(),
            assessment,
        );
        return ToolOutcome::error(format!("Refused by OpsBatch: {reason}"));
    }
    let assess = command.clone();
    let core_for_assess = core.clone();
    let base_assessment = ops_core::rt::run(async move {
        ops_ai::client::ai_assess_action_base(&core_for_assess.db, &assess)
    })
    .await
    .and_then(|r| r);
    let base_assessment = match base_assessment {
        Ok(a) => a,
        Err(e) => {
            return ToolOutcome::error(format!(
                "Refused: the safety policy could not be evaluated ({e})."
            ))
        }
    };
    // 叠加主线程内存中的最新 `limits` 与真实 `session_id` / `host_id` 作用域。
    let assessment = ops_ai::client::apply_prefs_policy_with_context(
        base_assessment,
        &command,
        &limits,
        Some(&session.id),
        session.host_id.as_deref(),
    );
    if assessment.decision == ops_ai::client::AiActionDecision::Block {
        record_audit(
            core,
            id.to_string(),
            "mcp_blocked",
            command,
            Some(session.id.clone()),
            session.host_id.clone(),
            assessment.clone(),
        );
        return ToolOutcome::error(format!("Refused by OpsBatch: {}", assessment.reason));
    }
    let needs_approval = assessment.decision != ops_ai::client::AiActionDecision::Safe
        && limits.permission_mode != PermissionMode::Auto;
    if needs_approval {
        let id_for_request = id.to_string();
        let rx = cx.update(|cx| {
            let rx = activity.update(cx, |a, cx| a.request_approval(&id_for_request, cx));
            let alert = prefs_store::shared(cx)
                .read(cx)
                .prefs()
                .external_mcp
                .approval_alert;
            let focused = cx.active_window().is_some();
            window::show(
                alert == ApprovalAlert::Always || (alert == ApprovalAlert::Unfocused && !focused),
                cx,
            );
            rx
        });
        match wait_for_approval(rx, cancel_rx, cx).await {
            Ok(Decision::Approve) => {}
            Ok(Decision::AlwaysAllow) => {
                let command = command.clone();
                let session_scope = match session.host_id.as_deref() {
                    Some(host_id) if !host_id.is_empty() => format!("host:{host_id}"),
                    _ => session.id.clone(),
                };
                cx.update(|cx| {
                    let patterns = ops_ai::prefs::safety::always_allow_patterns(&command);
                    prefs_store::shared(cx).update(cx, |s, cx| {
                        s.update(cx, |p| {
                            for pattern in patterns {
                                let mut rule = ops_ai::prefs::safety::new_grant();
                                rule.capability_id = "terminal.execute".into();
                                rule.session_pattern = session_scope.clone();
                                rule.command_pattern = Some(pattern);
                                rule.note = Some("MCP".into());
                                p.permission_grants.push(rule);
                            }
                        })
                    });
                });
            }
            Err(msg) => {
                record_audit(
                    core,
                    id.to_string(),
                    "mcp_rejected",
                    command,
                    Some(session.id.clone()),
                    session.host_id.clone(),
                    assessment,
                );
                return ToolOutcome::error(msg);
            }
            Ok(Decision::Reject) => {
                record_audit(
                    core,
                    id.to_string(),
                    "mcp_rejected",
                    command,
                    Some(session.id.clone()),
                    session.host_id.clone(),
                    assessment,
                );
                return ToolOutcome::error(
                    "Rejected: the user did not approve this command in OpsBatch.",
                );
            }
        }
    }
    record_audit(
        core,
        id.to_string(),
        "mcp_executed",
        command.clone(),
        Some(session.id.clone()),
        session.host_id.clone(),
        assessment,
    );
    let seconds = timeout
        .map(|t| t.clamp(1, 3600) as u32)
        .unwrap_or(limits.command_timeout);
    let pane = session.pane.clone();
    let rx = cx.update(|cx| {
        pane.update(cx, |p, cx| {
            p.execute_command(&command, Some(Duration::from_secs(seconds as u64)), cx)
        })
    });
    match rx.await {
        Ok(result) => {
            let formatted = ops_ai::follow_up::format_terminal_command_result(
                &ops_ai::follow_up::TerminalCommandResult {
                    status: exec_status(result.status).into(),
                    output: result.output,
                    exit_code: result.exit_code,
                },
            );
            let failed =
                result.exit_code.is_some_and(|c| c != 0) || result.status != ExecStatus::Completed;
            ToolOutcome {
                text: tail(&drop_prompt_artifacts(&strip_ansi(&formatted)), 20_000),
                is_error: failed,
            }
        }
        Err(_) => ToolOutcome::error("The terminal session closed before the command finished."),
    }
}

#[cfg(test)]
mod tests {
    use super::{detail_of, drop_prompt_artifacts, strip_ansi};

    #[test]
    fn the_zsh_end_of_line_marker_and_prompt_are_dropped() {
        let pad = " ".repeat(40);
        let out = format!(
            "[当前命令：completed，退出码 0]\necho hi\nhi\n%{pad}macuser@Mac ~ % \n\n[OpsBatch] ok"
        );
        assert_eq!(
            drop_prompt_artifacts(&out),
            "[当前命令：completed，退出码 0]\necho hi\nhi\n\n[OpsBatch] ok"
        );
        // output without a newline keeps what came before the marker; a lone "%" in real output stays
        assert_eq!(drop_prompt_artifacts(&format!("50%{pad}$ ")), "50");
        assert_eq!(
            drop_prompt_artifacts("progress 50% done\n# comment"),
            "progress 50% done\n# comment"
        );
    }

    #[test]
    fn control_sequences_are_removed() {
        assert_eq!(strip_ansi("\x1b[7muname -a\x1b[27m"), "uname -a");
        assert_eq!(strip_ansi("\x1b[1;32mok\x1b[0m done\r\n"), "ok done\n");
        assert_eq!(strip_ansi("\x1b]0;title\x07text"), "text");
        assert_eq!(strip_ansi("\x1b]0;title\x1b\\text"), "text");
        assert_eq!(strip_ansi("a\tb\x07c"), "a\tbc");
        assert_eq!(strip_ansi("\x1b[?2004hprompt\x1b[?2004l"), "prompt");
        assert_eq!(strip_ansi("plain 中文"), "plain 中文");
        assert_eq!(strip_ansi("trailing \x1b"), "trailing ");
    }

    #[test]
    fn the_record_detail_skips_the_echo_and_status_notes() {
        let out = "\x1b[7muname -a && df -h /\x1b[27m\nDarwin Mac-mini.local 25.6.0\n\n[当前命令：completed，退出码 0]";
        assert_eq!(
            detail_of(out, "uname -a && df -h /"),
            "Darwin Mac-mini.local 25.6.0"
        );
        assert_eq!(detail_of("macuser@Mac ~ % echo hi\nhi", "echo hi"), "hi");
        assert_eq!(
            detail_of("[当前命令：completed，退出码 0]", "true"),
            "[当前命令：completed，退出码 0]"
        );
        assert_eq!(detail_of("", "true"), "");
    }
}
