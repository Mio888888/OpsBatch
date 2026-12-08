//! Log entries of the whole app, newest first (port of `stores/log.ts`).

use std::collections::VecDeque;

use gpui_kit::{App, AppContext as _, Context, Entity, Global, Task};
use ops_core::log::{get_log_history, AppLogEntry, GLOBAL_LOG_TOPIC};
use ops_i18n::t;

use crate::services::blocking;

pub const MAX_LOG_ENTRIES: usize = 600;
const HISTORY_LIMIT: u32 = 200;

pub struct LogStore {
    /// Newest first.
    pub logs: VecDeque<AppLogEntry>,
    /// 单调递增修订号，供视图判断日志列表是否发生变更以复用过滤/格式化缓存。
    pub rev: u64,
    pub loading: bool,
    started: bool,
    _tasks: Vec<Task<()>>,
}

pub struct LogHandle(pub Entity<LogStore>);
impl Global for LogHandle {}

pub fn log_store(cx: &App) -> Entity<LogStore> {
    cx.global::<LogHandle>().0.clone()
}

pub fn init(cx: &mut App) {
    let store = cx.new(LogStore::new);
    cx.set_global(LogHandle(store));
}

impl LogStore {
    fn new(cx: &mut Context<Self>) -> Self {
        // Subscribe immediately so nothing logged before the window opens is lost.
        let events = crate::services::core(cx).events.subscribe(GLOBAL_LOG_TOPIC);
        let task = cx.spawn(async move |this, cx| {
            while let Ok(ev) = events.recv_async().await {
                let Some(entry) = ev.parse::<AppLogEntry>() else {
                    continue;
                };
                if this.update(cx, |this, cx| this.push(entry, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            logs: VecDeque::new(),
            rev: 0,
            loading: true,
            started: false,
            _tasks: vec![task],
        }
    }

    fn push(&mut self, entry: AppLogEntry, cx: &mut Context<Self>) {
        self.logs.push_front(entry);
        if self.logs.len() > MAX_LOG_ENTRIES {
            self.logs.pop_back();
        }
        self.rev = self.rev.wrapping_add(1);
        cx.notify();
    }

    /// Load the stored history once and announce the window (like `init()` of the Tauri store).
    pub fn ensure_started(&mut self, cx: &mut Context<Self>) {
        if self.started {
            return;
        }
        self.started = true;
        let core = crate::services::core(cx);
        let log_core = core.clone();
        cx.spawn(async move |this, cx| {
            let history = blocking(move || get_log_history(&log_core, Some(HISTORY_LIMIT))).await;
            let _ = this.update(cx, |this, cx| {
                // History is chronological; live entries that arrived meanwhile stay on top.
                let live = std::mem::take(&mut this.logs);
                this.logs = live
                    .into_iter()
                    .chain(history.unwrap_or_default().into_iter().rev())
                    .take(MAX_LOG_ENTRIES)
                    .collect();
                this.rev = this.rev.wrapping_add(1);
                this.loading = false;
                cx.notify();
            });
            let message = t!("log.connectedMessage");
            let _ = blocking(move || {
                ops_core::log::emit_log(&core, "info", "system", &message, "frontend");
                Ok(())
            })
            .await;
        })
        .detach();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let core = crate::services::core(cx);
        self.logs.clear();
        self.rev = self.rev.wrapping_add(1);
        cx.notify();
        cx.spawn(async move |_, _| {
            let _ = blocking(move || ops_core::log::clear_log_history(&core)).await;
        })
        .detach();
    }
}
