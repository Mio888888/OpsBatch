//! Application bootstrap shared by `main` and the headless tests.

use std::sync::Arc;

use gpui_kit::{App, AppContext as _, Global, KeyBinding};
use ops_core::theme::ThemeSettings;
use ops_i18n::t;
use ops_ssh::Ctx;

use crate::window::{self, WindowKind};
use crate::workbench::Workbench;

gpui_kit::actions!(opsbatch, [Quit]);

/// Open the main window (or focus it). Shared state lives in `UiState`, so a window re-created from the tray
/// comes back with the same mode, sidebar and selection.
pub fn open_main_window(cx: &mut App) {
    let options = window::window_options(WindowKind::Main, &t!("app.title"), cx);
    window::open_or_focus("main", options, cx, |window, cx| {
        window
            .observe_window_appearance(|_, cx| crate::theme::on_system_appearance_changed(cx))
            .detach();
        let assets = cx.global::<crate::ui_state::UiState>().assets.clone();
        cx.new(|cx| Workbench::new(assets, window, cx))
    });
}

/// Everything that must exist before the first window: services, language, theme, registry, UI state.
pub fn init_globals(
    ctx: Arc<Ctx>,
    language_mode: ops_i18n::LanguageMode,
    theme: ThemeSettings,
    cx: &mut App,
) {
    gpui_kit::init(cx);
    crate::services::init(ctx, cx);
    crate::language::init(language_mode, cx);
    crate::theme::init(theme, cx);
    window::init(cx);
    crate::ui_state::init(cx);
    let ctx = crate::services::ctx(cx);
    crate::terminal::workspace::init(ctx, false, cx);
    crate::sftp::store::init(cx);
    crate::library::store::init(cx);
    crate::ai::store::init(cx);
    crate::vault::init(cx);
    crate::ai::runtime::init(cx);
    crate::mcp_bridge::init(cx);
    crate::workflow::store::init(cx);
    crate::log::store::init(cx);
    crate::update::init(cx);
    crate::workbench::motion::init(cx);
}

/// 通过 ID 标识的退出清理钩子条目，用于支持窗口销毁时按需反注册。
struct QuitHookEntry {
    id: u64,
    hook: Box<dyn FnOnce(&mut App)>,
}

struct QuitHooks {
    next_id: u64,
    entries: Vec<QuitHookEntry>,
}
impl Global for QuitHooks {}

struct Quitting;
impl Global for Quitting {}

/// 注册一次性退出清理钩子并返回唯一 ID；窗口释放时应调用 [`unregister_quit_hook`] 防止闭包泄漏。
pub fn register_quit_hook(hook: impl FnOnce(&mut App) + 'static, cx: &mut App) -> u64 {
    if cx.try_global::<QuitHooks>().is_none() {
        cx.set_global(QuitHooks {
            next_id: 1,
            entries: Vec::new(),
        });
    }
    let state = cx.global_mut::<QuitHooks>();
    let id = state.next_id;
    state.next_id = state.next_id.wrapping_add(1).max(1);
    state.entries.push(QuitHookEntry {
        id,
        hook: Box::new(hook),
    });
    id
}

/// 按 ID 注销此前注册的退出清理钩子。
pub fn unregister_quit_hook(id: u64, cx: &mut App) {
    if cx.try_global::<QuitHooks>().is_some() {
        cx.global_mut::<QuitHooks>()
            .entries
            .retain(|entry| entry.id != id);
    }
}

/// 执行幂等的退出清理流程：触发退出钩子、关闭全部远端/本地会话、停掉后台服务、刷盘 UI 日志并锁定本地 Vault。
pub fn run_quit_cleanup(cx: &mut App) {
    if cx.try_global::<Quitting>().is_some() {
        return;
    }
    cx.set_global(Quitting);

    if let Some(entries) = cx
        .try_global::<QuitHooks>()
        .is_some()
        .then(|| std::mem::take(&mut cx.global_mut::<QuitHooks>().entries))
    {
        for entry in entries {
            (entry.hook)(cx);
        }
    }
    if let Some(ws) = cx
        .try_global::<crate::terminal::workspace::WorkspaceHandle>()
        .map(|h| h.0.clone())
    {
        ws.update(cx, |w, cx| w.close_all_sessions(cx));
    }
    crate::sftp::store::cleanup_previews_on_quit(cx);
    crate::sftp::store::close_if_initialized(cx);
    crate::mcp_bridge::shutdown_if_initialized(cx);
    crate::logging::flush_ui_logs();
    ops_core::keychain::lock_local_vault();
}

/// 执行完整清理、关闭全部窗口并退出应用。
pub fn graceful_quit(cx: &mut App) {
    if cx.try_global::<Quitting>().is_some() {
        return;
    }
    run_quit_cleanup(cx);
    for handle in cx.windows() {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    }
    cx.quit();
}

pub fn run(ctx: Arc<Ctx>) {
    let (language_mode, theme, minimize_to_tray) = ops_core::rt::block_on(async {
        let map = ops_core::settings::get_general_settings(&ctx.db)
            .await
            .unwrap_or_default();
        (
            crate::language::mode_from_map(&map),
            ThemeSettings::from_map(&map),
            ops_core::settings::minimize_to_tray_from_map(&map),
        )
    });
    let exit_after: Option<u64> = std::env::var("OPSBATCH_EXIT_AFTER")
        .ok()
        .and_then(|s| s.parse().ok());

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .run(move |cx| {
            init_globals(ctx.clone(), language_mode, theme, cx);
            crate::ui_state::set_minimize_to_tray(minimize_to_tray, cx);
            crate::terminal::workspace::workspace(cx).update(cx, |ws, _| ws.set_auto_local(true));

            cx.on_action(|_: &Quit, cx| graceful_quit(cx));
            cx.bind_keys([
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("ctrl-q", Quit, None),
            ]);

            // Closing the last window quits unless "minimize to tray" is on.
            cx.on_window_closed(move |cx, _| {
                window::prune_closed(cx);
                if cx.windows().is_empty() && !crate::ui_state::minimize_to_tray(cx) {
                    graceful_quit(cx);
                }
            })
            .detach();
            // 系统级退出（如 macOS Dock 菜单或直接 cx.quit()）兜底清理，与 graceful_quit 共用幂等守卫。
            cx.on_app_quit(|cx| {
                run_quit_cleanup(cx);
                async {}
            })
            .detach();

            crate::tray::init(cx, open_main_window);
            open_main_window(cx);
            // The local vault opens before anything reads secrets (a no-op when it is already open).
            if let Some(main) = cx.windows().first().copied() {
                let _ = main.update(cx, |_, window, cx| {
                    drop(crate::vault::request_unlock(window, cx))
                });
            }

            // Quietly look for a newer release (the update button shows a dot when there is one).
            if std::env::var_os("OPSBATCH_SKIP_UPDATE_CHECK").is_none() {
                let store = crate::update::update_store(cx);
                store.update(cx, |s, cx| s.check(true, cx));
            }

            // Sync already-cached local library repositories if the UI language changed, and
            // pull repositories marked "update on startup" in the background.
            // (after the vault is open: private repositories need their token)
            let core = ctx.core.clone();
            let skip_remote_pull = std::env::var_os("OPSBATCH_SKIP_REPO_UPDATE").is_some();
            crate::vault::on_unlocked(cx, move |cx| {
                let target_lang = crate::language::current_mode(cx)
                    .resolve()
                    .code()
                    .to_string();
                let lang_sync =
                    crate::language::sync_cached_repos_on_startup(core.clone(), target_lang, cx);
                if skip_remote_pull {
                    lang_sync.detach();
                } else {
                    let pull_core = core.clone();
                    cx.spawn(async move |cx| {
                        lang_sync.await;
                        let results = ops_core::rt::run(async move {
                            ops_library::github::run_startup_repo_updates(&pull_core).await
                        })
                        .await
                        .and_then(|r| r);
                        match results {
                            Ok(r) if !r.is_empty() => {
                                cx.update(|cx| {
                                    if cx
                                        .try_global::<crate::library::store::LibraryHandle>()
                                        .is_some()
                                    {
                                        crate::library::store::library_store(cx)
                                            .update(cx, |l, cx| l.load_all(cx));
                                    }
                                });
                            }
                            Ok(_) => {}
                            Err(e) => log::warn!("startup repository update failed: {e}"),
                        }
                    })
                    .detach();
                }
            });

            // Start the workflow and cloud schedulers only after the vault opens (they may read encrypted secrets).
            {
                let ctx = ctx.clone();
                crate::vault::on_unlocked(cx, move |cx| {
                    let core = ctx.core.clone();
                    crate::workflow::scheduler::start(ctx.clone(), cx);
                    crate::cloud::scheduler::start(core, cx);
                });
            }

            if let Some(secs) = exit_after {
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(secs))
                        .await;
                    cx.update(graceful_quit);
                })
                .detach();
            }
        });
}
