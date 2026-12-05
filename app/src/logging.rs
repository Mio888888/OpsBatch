//! Global log bridge (port of `utils/globalLogger.ts`): warnings/errors written through the `log` crate by our own
//! crates, panics and handled UI errors all reach the global log window (origin "frontend") and the diagnostics file.

use std::cell::Cell;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::OnceLock;

use ops_core::Core;

static CORE: OnceLock<Core> = OnceLock::new();

struct QueuedUiLog {
    core: Core,
    level: String,
    source: String,
    message: String,
}

enum UiLogMsg {
    Entry(QueuedUiLog),
    Flush(std::sync::mpsc::SyncSender<()>),
}

static UI_LOG_TX: OnceLock<Option<SyncSender<UiLogMsg>>> = OnceLock::new();
static DROPPED_UI_LOGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn ui_log_sender() -> Option<&'static SyncSender<UiLogMsg>> {
    UI_LOG_TX
        .get_or_init(|| {
            let (tx, rx) = sync_channel::<UiLogMsg>(512);
            match std::thread::Builder::new()
                .name("opsbatch-ui-log".into())
                .spawn(move || {
                    while let Ok(msg) = rx.recv() {
                        match msg {
                            UiLogMsg::Entry(item) => {
                                if let Some(_guard) = BridgeGuard::try_enter() {
                                    ops_core::log::emit_frontend_log(
                                        &item.core,
                                        &item.level,
                                        &item.source,
                                        &item.message,
                                    );
                                }
                            }
                            UiLogMsg::Flush(ack) => {
                                let _ = ack.send(());
                            }
                        }
                    }
                }) {
                Ok(_) => Some(tx),
                Err(error) => {
                    eprintln!("[opsbatch-ui-log] 后台日志线程启动失败: {error}");
                    None
                }
            }
        })
        .as_ref()
}

fn enqueue_ui_log(item: QueuedUiLog) {
    let Some(tx) = ui_log_sender() else {
        return;
    };
    if tx.try_send(UiLogMsg::Entry(item)).is_err() {
        let dropped = DROPPED_UI_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if dropped == 1 || dropped.is_multiple_of(64) {
            eprintln!("[opsbatch-ui-log] UI 日志队列已满或已关闭，已累计丢弃 {dropped} 条日志");
        }
    }
}

/// 刷新异步 UI 日志队列并有限等待后台写盘完成，用于退出清理阶段。
pub fn flush_ui_logs() {
    let Some(tx) = ui_log_sender() else {
        return;
    };
    let (ack_tx, ack_rx) = sync_channel::<()>(1);
    if tx.send(UiLogMsg::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(std::time::Duration::from_millis(500));
    }
}

thread_local! {
    /// Writing a log entry can itself log (database errors); never feed that back in.
    static IN_BRIDGE: Cell<bool> = const { Cell::new(false) };
}

struct BridgeGuard;

impl BridgeGuard {
    fn try_enter() -> Option<Self> {
        if IN_BRIDGE.with(|f| f.replace(true)) {
            None
        } else {
            Some(Self)
        }
    }
}

impl Drop for BridgeGuard {
    fn drop(&mut self) {
        IN_BRIDGE.with(|f| f.set(false));
    }
}

/// Targets whose warnings/errors are ours (third-party chatter such as font warnings stays on stderr only).
pub fn is_own_target(target: &str) -> bool {
    target.starts_with("ops") || target.starts_with("opsbatch")
}

pub fn level_name(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "error",
        log::Level::Warn => "warn",
        _ => "info",
    }
}

/// `env_logger` plus forwarding of our warnings and errors.
pub struct BridgeLogger {
    inner: env_logger::Logger,
}

impl BridgeLogger {
    pub fn init(default_filter: &str) {
        let inner = env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or(default_filter),
        )
        .build();
        let max = inner.filter();
        if log::set_boxed_logger(Box::new(Self { inner })).is_ok() {
            // warnings/errors must pass the level gate even if RUST_LOG is stricter than the bridge needs
            log::set_max_level(max.max(log::LevelFilter::Warn));
        }
    }
}

impl log::Log for BridgeLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.inner.enabled(metadata)
            || (metadata.level() <= log::Level::Warn && is_own_target(metadata.target()))
    }

    fn log(&self, record: &log::Record) {
        if self.inner.matches(record) {
            self.inner.log(record);
        }
        if record.level() <= log::Level::Warn && is_own_target(record.target()) {
            if let Some(core) = CORE.get() {
                if let Some(_guard) = BridgeGuard::try_enter() {
                    enqueue_ui_log(QueuedUiLog {
                        core: core.clone(),
                        level: level_name(record.level()).to_string(),
                        source: record.target().to_string(),
                        message: record.args().to_string(),
                    });
                }
            }
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// One line for a panic: message plus `file:line:col`.
pub fn panic_message(
    payload: &(dyn std::any::Any + Send),
    location: Option<&std::panic::Location>,
) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".to_string());
    match location {
        Some(l) => format!("{text} ({}:{}:{})", l.file(), l.line(), l.column()),
        None => text,
    }
}

/// Attach the opened core: from now on bridged records and panics are stored.
pub fn attach(core: &Core) {
    let _ = CORE.set(core.clone());
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        if let Some(core) = CORE.get() {
            let message = panic_message(info.payload(), info.location());
            if let Some(_guard) = BridgeGuard::try_enter() {
                ops_core::log::emit_frontend_log(core, "error", "panic", &message);
            }
        }
    }));
}

/// A handled UI error (port of `logHandledError`), queued onto a dedicated bounded writer thread.
pub fn log_handled_error(source: &str, error: &str, level: &str) {
    if let Some(core) = CORE.get() {
        enqueue_ui_log(QueuedUiLog {
            core: core.clone(),
            level: level.to_string(),
            source: source.to_string(),
            message: error.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{is_own_target, level_name, panic_message};

    #[test]
    fn only_our_crates_are_bridged() {
        assert!(is_own_target("opsbatch_app::sftp"));
        assert!(is_own_target("ops_ssh::ssh"));
        assert!(!is_own_target("gpui_apple::text_system"));
        assert_eq!(level_name(log::Level::Error), "error");
        assert_eq!(level_name(log::Level::Warn), "warn");
        assert_eq!(level_name(log::Level::Debug), "info");
    }

    #[test]
    fn panics_are_described_with_their_location() {
        let payload: Box<dyn std::any::Any + Send> = Box::new("boom");
        assert_eq!(panic_message(&*payload, None), "boom");
        let owned: Box<dyn std::any::Any + Send> = Box::new(String::from("kaput"));
        assert_eq!(panic_message(&*owned, None), "kaput");
        let other: Box<dyn std::any::Any + Send> = Box::new(5u8);
        assert_eq!(panic_message(&*other, None), "panic");
    }
}
