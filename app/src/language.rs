//! UI language (system / zh-CN / en-US), persisted as `languageMode` in `general_settings`.

use gpui_kit::{App, Global};
use ops_i18n::{Language, LanguageMode};

const KEY: &str = "languageMode";

pub struct LanguageState {
    pub mode: LanguageMode,
}

impl Global for LanguageState {}

fn apply(mode: LanguageMode) {
    let lang = mode.resolve();
    ops_i18n::set_current_language(lang);
    // gpui-component ships its own strings (dialog buttons, calendar, ...).
    gpui_kit::component::set_locale(match lang {
        Language::ZhCn => "zh-CN",
        Language::EnUs => "en",
    });
}

pub fn mode_from_map(map: &std::collections::HashMap<String, String>) -> LanguageMode {
    map.get(KEY)
        .and_then(|v| LanguageMode::parse(v))
        .unwrap_or(LanguageMode::System)
}

/// Read the stored mode (default: follow the system) and make it current.
pub async fn load_mode(db: &ops_core::Database) -> LanguageMode {
    let map = ops_core::settings::get_general_settings(db)
        .await
        .unwrap_or_default();
    mode_from_map(&map)
}

pub fn init(mode: LanguageMode, cx: &mut App) {
    apply(mode);
    cx.set_global(LanguageState { mode });
}

pub fn current_mode(cx: &App) -> LanguageMode {
    cx.global::<LanguageState>().mode
}

static SYNC_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SYNC_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

/// Switch language everywhere immediately and persist it.
pub fn set_mode(mode: LanguageMode, cx: &mut App) {
    apply(mode);
    cx.global_mut::<LanguageState>().mode = mode;
    let core = crate::services::core(cx);
    let target_lang = mode.resolve().code();
    let gen = SYNC_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let handle = ops_core::rt::spawn(async move {
        let lock = SYNC_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _guard = lock.lock().await;
        if SYNC_GEN.load(std::sync::atomic::Ordering::SeqCst) != gen {
            return Result::<usize, String>::Ok(0);
        }
        let mut m = std::collections::HashMap::new();
        m.insert(KEY.to_string(), mode.as_str().to_string());
        if let Err(error) = ops_core::settings::save_general_settings(&core.db, m).await {
            log::warn!("could not save language mode: {error}");
        }
        if SYNC_GEN.load(std::sync::atomic::Ordering::SeqCst) != gen {
            return Result::<usize, String>::Ok(0);
        }
        ops_library::github::sync_cached_repos_for_language(
            core.data_dir.clone(),
            &core.db,
            target_lang,
        )
        .await
    });
    cx.spawn(async move |cx| {
        let synced =
            ops_core::rt::run(
                async move { handle.await.map_err(|e| e.to_string()).and_then(|r| r) },
            )
            .await
            .and_then(|r| r);
        match synced {
            Ok(n) if n > 0 && SYNC_GEN.load(std::sync::atomic::Ordering::SeqCst) == gen => {
                cx.update(|cx| {
                    if cx
                        .try_global::<crate::library::store::LibraryHandle>()
                        .is_some()
                    {
                        crate::library::store::library_store(cx).update(cx, |l, cx| l.load_all(cx));
                    }
                });
            }
            Ok(_) => {}
            Err(error) => {
                log::warn!("could not sync library repositories for {target_lang}: {error}");
            }
        }
    })
    .detach();
    cx.refresh_windows();
}

/// 启动解锁后按当前界面语言同步本地缓存仓库；与 [`set_mode`] 共用互斥锁和代次计数器，防止覆盖最新语言选择。
pub fn sync_cached_repos_on_startup(
    core: ops_core::Core,
    target_lang: String,
    cx: &mut App,
) -> gpui_kit::Task<()> {
    let gen = SYNC_GEN.load(std::sync::atomic::Ordering::SeqCst);
    let handle = ops_core::rt::spawn(async move {
        let lock = SYNC_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _guard = lock.lock().await;
        if SYNC_GEN.load(std::sync::atomic::Ordering::SeqCst) != gen {
            return Result::<usize, String>::Ok(0);
        }
        ops_library::github::sync_cached_repos_if_language_changed(
            core.data_dir.clone(),
            &core.db,
            &target_lang,
        )
        .await
    });
    cx.spawn(async move |cx| {
        let synced =
            ops_core::rt::run(
                async move { handle.await.map_err(|e| e.to_string()).and_then(|r| r) },
            )
            .await
            .and_then(|r| r);
        match synced {
            Ok(n) if n > 0 && SYNC_GEN.load(std::sync::atomic::Ordering::SeqCst) == gen => {
                cx.update(|cx| {
                    if cx
                        .try_global::<crate::library::store::LibraryHandle>()
                        .is_some()
                    {
                        crate::library::store::library_store(cx).update(cx, |l, cx| l.load_all(cx));
                    }
                });
            }
            Ok(_) => {}
            Err(e) => log::warn!("cached repository language sync failed: {e}"),
        }
    })
}

#[cfg(test)]
static TEST_LANGUAGE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct LanguageTestGuard {
    prev: Language,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for LanguageTestGuard {
    fn drop(&mut self) {
        ops_i18n::set_current_language(self.prev);
    }
}

#[cfg(test)]
pub(crate) fn test_language_guard(lang: Language) -> LanguageTestGuard {
    let lock = TEST_LANGUAGE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = ops_i18n::current_language();
    ops_i18n::set_current_language(lang);
    LanguageTestGuard { prev, _lock: lock }
}
