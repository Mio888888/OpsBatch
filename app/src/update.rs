//! 软件内更新：检查新版本、流式下载并校验、在受支持平台原地替换或调度重启安装，并在重启后生效。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_core::update::{
    check_app_update_from, cleanup_update_artifacts, download_update_cancellable, install_update,
    is_update_cancelled_error, open_installer, spawn_restart_after_exit, AppUpdateInfo,
    PreparedUpdate, UpdateSource,
};
use ops_i18n::t;

use crate::widgets::toast;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Checking,
    Downloading,
    Installing,
    Ready,
    Restarting,
    Error,
}

#[derive(Debug, Clone)]
pub enum UpdateEvent {
    Available(String),
    UpToDate(String),
    CheckFailed(String),
    Ready,
    InstallFailed(String),
    RestartFailed(String),
}

pub type Installer = Arc<dyn Fn(&Path, &Path) -> Result<PreparedUpdate, String> + Send + Sync>;
pub type Restarter = Arc<dyn Fn(&PreparedUpdate, &Path, &Path) -> Result<(), String> + Send + Sync>;

pub struct UpdateStore {
    pub info: Option<AppUpdateInfo>,
    pub check_busy: bool,
    pub phase: Phase,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed_bps: Option<u64>,
    pub error: Option<String>,
    pub installer: Option<PathBuf>,
    pub prepared: Option<PreparedUpdate>,
    source: UpdateSource,
    current_version: String,
    platform: (String, String),
    data_dir: PathBuf,
    download_dir: PathBuf,
    cancel_flag: Option<Arc<AtomicBool>>,
    ready_version: Option<String>,
    installer_fn: Installer,
    restarter_fn: Restarter,
}

impl EventEmitter<UpdateEvent> for UpdateStore {}

pub struct UpdateHandle(pub Entity<UpdateStore>);
impl Global for UpdateHandle {}

pub fn update_store(cx: &App) -> Entity<UpdateStore> {
    cx.global::<UpdateHandle>().0.clone()
}

pub fn init(cx: &mut App) {
    let data_dir = crate::services::core(cx).data_dir().to_path_buf();
    let dir = data_dir.join("updates");
    let cleanup_dir = dir.clone();
    let _ = std::thread::Builder::new()
        .name("opsbatch-update-cleanup".into())
        .spawn(move || {
            cleanup_update_artifacts(&cleanup_dir, env!("CARGO_PKG_VERSION"));
        });
    let store = cx.new(|_| UpdateStore {
        info: None,
        check_busy: false,
        phase: Phase::Idle,
        downloaded: 0,
        total: None,
        speed_bps: None,
        error: None,
        installer: None,
        prepared: None,
        source: UpdateSource::from_env(),
        current_version: env!("CARGO_PKG_VERSION").to_string(),
        platform: (
            std::env::consts::OS.to_string(),
            std::env::consts::ARCH.to_string(),
        ),
        data_dir,
        download_dir: dir,
        cancel_flag: None,
        ready_version: None,
        installer_fn: Arc::new(install_update),
        restarter_fn: Arc::new(spawn_restart_after_exit),
    });
    cx.set_global(UpdateHandle(store));
}

/// 将字节数格式化为类似 `1.5 MB` 的可读尺寸字符串。
pub fn format_bytes(value: u64) -> String {
    if value == 0 {
        return "-".into();
    }
    let units = ["B", "KB", "MB", "GB"];
    let (mut size, mut unit) = (value as f64, 0);
    while size >= 1024.0 && unit < units.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    let precision = if size >= 100.0 || unit == 0 { 0 } else { 1 };
    format!("{size:.precision$} {}", units[unit])
}

/// 将每秒字节数格式化为类似 `1.5 MB/s` 的下载速率文案；为 0 时返回空串。
pub fn format_speed(bps: u64) -> String {
    if bps == 0 {
        return String::new();
    }
    format!("{}/s", format_bytes(bps))
}

impl UpdateStore {
    /// 指向自定义更新源、版本、平台、下载目录和安装器实现（用于测试或镜像）。
    pub fn configure(
        &mut self,
        source: UpdateSource,
        current_version: &str,
        os: &str,
        arch: &str,
        download_dir: PathBuf,
        installer: Installer,
    ) {
        self.source = source;
        self.current_version = current_version.to_string();
        self.platform = (os.to_string(), arch.to_string());
        self.data_dir = download_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| download_dir.clone());
        self.download_dir = download_dir;
        self.installer_fn = installer;
    }

    /// 覆盖应用退出后的重启执行器（用于测试中验证重启链路而不派生外部进程）。
    pub fn configure_restarter(&mut self, restarter: Restarter) {
        self.restarter_fn = restarter;
    }

    pub fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Checking | Phase::Downloading | Phase::Installing | Phase::Restarting
        )
    }

    pub fn has_update(&self) -> bool {
        self.info.as_ref().is_some_and(|i| i.has_update)
    }

    pub fn percent(&self) -> u32 {
        self.total
            .filter(|t| *t > 0)
            .map(|t| {
                ((self.downloaded as f64 / t as f64) * 100.0)
                    .round()
                    .min(100.0) as u32
            })
            .unwrap_or(0)
    }

    pub fn check(&mut self, silent: bool, cx: &mut Context<Self>) {
        if self.check_busy {
            return;
        }
        self.check_busy = true;
        cx.notify();
        let (source, current) = (self.source.clone(), self.current_version.clone());
        cx.spawn(async move |this, cx| {
            let r =
                ops_core::rt::run(async move { check_app_update_from(&source, &current).await })
                    .await
                    .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.check_busy = false;
                match r {
                    Ok(info) => {
                        if this.phase == Phase::Ready {
                            let same_ready = info.has_update
                                && info.latest_version.as_deref() == this.ready_version.as_deref();
                            if !same_ready {
                                this.phase = Phase::Idle;
                                this.prepared = None;
                                this.installer = None;
                                this.ready_version = None;
                                this.downloaded = 0;
                                this.total = None;
                                this.speed_bps = None;
                                this.error = None;
                            }
                        }
                        if !silent {
                            cx.emit(if info.has_update {
                                UpdateEvent::Available(
                                    info.latest_version.clone().unwrap_or_default(),
                                )
                            } else {
                                UpdateEvent::UpToDate(info.current_version.clone())
                            });
                        }
                        this.info = Some(info);
                    }
                    Err(e) => {
                        if !silent {
                            cx.emit(UpdateEvent::CheckFailed(e));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn reset_install(&mut self, cx: &mut Context<Self>) {
        self.cancel_flag = None;
        self.phase = Phase::Idle;
        self.downloaded = 0;
        self.total = None;
        self.speed_bps = None;
        self.error = None;
        self.prepared = None;
        self.installer = None;
        self.ready_version = None;
        cx.notify();
    }

    /// 在下载准备或传输阶段主动取消当前更新任务并重置状态。
    pub fn cancel_install(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Checking | Phase::Downloading) {
            return;
        }
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.phase = Phase::Idle;
        self.downloaded = 0;
        self.total = None;
        self.speed_bps = None;
        self.error = None;
        cx.notify();
    }

    /// 下载并校验最新版本安装包，随后执行软件内安装准备（原地替换或调度重启安装）。
    pub fn install(&mut self, cx: &mut Context<Self>) {
        if self.busy() || self.phase == Phase::Ready {
            return;
        }
        let Some(tag) = self
            .info
            .as_ref()
            .filter(|i| i.has_update)
            .and_then(|i| i.latest_version.clone())
        else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel.clone());
        self.phase = Phase::Checking;
        self.downloaded = 0;
        self.total = None;
        self.speed_bps = None;
        self.error = None;
        self.prepared = None;
        self.installer = None;
        self.ready_version = None;
        cx.notify();
        let (source, dir, (os, arch), installer_fn, current_version) = (
            self.source.clone(),
            self.download_dir.clone(),
            self.platform.clone(),
            self.installer_fn.clone(),
            self.info
                .as_ref()
                .map(|i| i.current_version.clone())
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
        );
        let (progress_tx, progress_rx) = flume::unbounded::<(u64, Option<u64>)>();
        let (done_tx, done_rx) = flume::bounded(1);
        let cancel_dl = cancel.clone();
        let dl_dir = dir.clone();
        let dl_tag = tag.clone();
        ops_core::rt::spawn(async move {
            let r = download_update_cancellable(
                &source,
                &dl_tag,
                &current_version,
                &os,
                &arch,
                &dl_dir,
                Some(cancel_dl),
                move |d, t| {
                    let _ = progress_tx.send((d, t));
                },
            )
            .await;
            let _ = done_tx.send_async(r).await;
        });
        cx.spawn(async move |this, cx| {
            const PROGRESS_NOTIFY_INTERVAL: Duration = Duration::from_millis(60);
            let mut last_sample_at = Instant::now();
            let mut last_sample_bytes = 0u64;
            let mut last_ui_notify: Option<Instant> = None;
            let mut latest_speed: Option<u64> = None;
            let mut deferred_progress: Option<(u64, Option<u64>, Option<u64>)> = None;
            while let Ok((mut downloaded, mut total)) = progress_rx.recv_async().await {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                while let Ok((next_downloaded, next_total)) = progress_rx.try_recv() {
                    downloaded = next_downloaded;
                    total = next_total;
                }
                let now = Instant::now();
                let elapsed = now.duration_since(last_sample_at);
                if elapsed >= Duration::from_millis(200) && downloaded >= last_sample_bytes {
                    let secs = elapsed.as_secs_f64();
                    if secs > 0.0 {
                        latest_speed =
                            Some(((downloaded - last_sample_bytes) as f64 / secs).round() as u64);
                    }
                    last_sample_at = now;
                    last_sample_bytes = downloaded;
                }
                let is_complete = total.is_some_and(|t| t > 0 && downloaded >= t);
                let should_notify = is_complete
                    || last_ui_notify
                        .is_none_or(|prev| now.duration_since(prev) >= PROGRESS_NOTIFY_INTERVAL);
                if !should_notify {
                    deferred_progress = Some((downloaded, total, latest_speed));
                    continue;
                }
                deferred_progress = None;
                last_ui_notify = Some(now);
                let speed_to_apply = latest_speed.take();
                if this
                    .update(cx, |this, cx| {
                        if !this
                            .cancel_flag
                            .as_ref()
                            .is_some_and(|c| Arc::ptr_eq(c, &cancel))
                        {
                            return;
                        }
                        this.phase = Phase::Downloading;
                        this.downloaded = downloaded;
                        this.total = total;
                        if let Some(bps) = speed_to_apply {
                            this.speed_bps = Some(bps);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            if let Some((downloaded, total, speed_to_apply)) = deferred_progress {
                if !cancel.load(Ordering::Relaxed)
                    && this
                        .update(cx, |this, cx| {
                            if !this
                                .cancel_flag
                                .as_ref()
                                .is_some_and(|c| Arc::ptr_eq(c, &cancel))
                            {
                                return;
                            }
                            this.phase = Phase::Downloading;
                            this.downloaded = downloaded;
                            this.total = total;
                            if let Some(bps) = speed_to_apply {
                                this.speed_bps = Some(bps);
                            }
                            cx.notify();
                        })
                        .is_err()
                {
                    return;
                }
            }
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let downloaded = done_rx
                .recv_async()
                .await
                .map_err(|_| t!("appUpdate.cancelled"))
                .and_then(|r| r);
            if cancel.load(Ordering::Relaxed)
                || downloaded
                    .as_ref()
                    .is_err_and(|e| is_update_cancelled_error(e))
            {
                let _ = this.update(cx, |this, cx| {
                    if this
                        .cancel_flag
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c, &cancel))
                    {
                        this.cancel_flag = None;
                        this.phase = Phase::Idle;
                        this.downloaded = 0;
                        this.total = None;
                        this.speed_bps = None;
                        this.error = None;
                        cx.notify();
                    }
                });
                return;
            }
            let outcome = match downloaded {
                Ok(path) => {
                    let _ = this.update(cx, |this, cx| {
                        if !this
                            .cancel_flag
                            .as_ref()
                            .is_some_and(|c| Arc::ptr_eq(c, &cancel))
                        {
                            return;
                        }
                        this.phase = Phase::Installing;
                        this.speed_bps = None;
                        cx.notify();
                    });
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let install_dir = dir.clone();
                    crate::services::blocking(move || installer_fn(&path, &install_dir)).await
                }
                Err(e) => Err(e),
            };
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if !this
                    .cancel_flag
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &cancel))
                {
                    return;
                }
                this.cancel_flag = None;
                this.speed_bps = None;
                match outcome {
                    Ok(prepared) => {
                        this.downloaded = this.total.unwrap_or(this.downloaded);
                        this.installer = Some(prepared.installer_path().to_path_buf());
                        this.prepared = Some(prepared);
                        this.ready_version = Some(tag);
                        this.error = None;
                        this.phase = Phase::Ready;
                        cx.emit(UpdateEvent::Ready);
                        cx.notify();
                    }
                    Err(e) => {
                        this.phase = Phase::Error;
                        this.error = Some(e.clone());
                        cx.emit(UpdateEvent::InstallFailed(e));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 执行更新后的重启流程：手动安装直接退出；自动替换或重启安装先派生等待器再安全退出应用。
    pub fn restart_now(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Ready {
            return;
        }
        let Some(prepared) = self.prepared.clone() else {
            cx.dispatch_action(&crate::app::Quit);
            return;
        };
        if !prepared.supports_auto_restart() {
            cx.dispatch_action(&crate::app::Quit);
            return;
        }

        self.phase = Phase::Restarting;
        self.error = None;
        cx.notify();

        let (restarter, download_dir, data_dir) = (
            self.restarter_fn.clone(),
            self.download_dir.clone(),
            self.data_dir.clone(),
        );
        cx.spawn(async move |this, cx| {
            let outcome =
                crate::services::blocking(move || restarter(&prepared, &download_dir, &data_dir))
                    .await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(()) => {
                    cx.dispatch_action(&crate::app::Quit);
                }
                Err(e) => {
                    this.phase = Phase::Ready;
                    this.error = Some(e.clone());
                    cx.emit(UpdateEvent::RestartFailed(e));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 手动安装回退模式下，校验安装包非符号链接且位于 `download_dir` 内后，再调用系统打开器并反馈错误。
    pub fn open_manual_installer(&mut self, cx: &mut Context<Self>) {
        let Some(PreparedUpdate::ManualInstall { installer_path, .. }) = self.prepared.as_ref()
        else {
            return;
        };
        let path = installer_path.clone();
        let download_dir = self.download_dir.clone();
        cx.spawn(async move |this, cx| {
            let outcome = crate::services::blocking(move || {
                let meta = std::fs::symlink_metadata(&path)
                    .map_err(|e| format!("无法读取安装包信息: {e}"))?;
                if meta.file_type().is_symlink() {
                    return Err("拒绝打开符号链接路径的安装包".to_string());
                }
                let canonical_dir = download_dir
                    .canonicalize()
                    .map_err(|e| format!("无法解析更新目录: {e}"))?;
                let canonical_path = path
                    .canonicalize()
                    .map_err(|e| format!("无法解析安装包路径: {e}"))?;
                if !canonical_path.starts_with(&canonical_dir) {
                    return Err("安装包不在受信任的更新下载目录内".to_string());
                }
                open_installer(&canonical_path)
            })
            .await;
            if let Err(err) = outcome {
                log::warn!("failed to open manual installer: {err}");
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(err.clone());
                    cx.emit(UpdateEvent::InstallFailed(err));
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

/// 软件更新弹窗。
pub struct UpdateModal {
    store: Entity<UpdateStore>,
    _subs: Vec<Subscription>,
}

impl UpdateModal {
    /// 打开弹窗；首次打开时自动检查一次更新。
    pub fn open(window: &mut Window, cx: &mut App) -> Entity<Self> {
        let store = update_store(cx);
        if store.read(cx).info.is_none() {
            store.update(cx, |s, cx| s.check(false, cx));
        }
        let view = cx.new(|cx| Self::new(store, window, cx));
        let shown = view.clone();
        window.open_dialog(cx, move |d, _, _| {
            d.title(t!("appUpdate.modalTitle"))
                .w(px(560.))
                .overlay_closable(false)
                .child(shown.clone())
        });
        view
    }

    pub fn new(store: Entity<UpdateStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sub = cx.subscribe_in(
            &store,
            window,
            |_, _, ev: &UpdateEvent, window, cx| match ev {
                UpdateEvent::Available(v) => {
                    toast::success(window, cx, t!("appUpdate.available", version = v))
                }
                UpdateEvent::UpToDate(v) => {
                    toast::success(window, cx, t!("appUpdate.upToDate", version = v))
                }
                UpdateEvent::CheckFailed(e) => {
                    toast::error(window, cx, t!("appUpdate.checkFailed", error = e))
                }
                UpdateEvent::Ready => toast::success(window, cx, t!("appUpdate.installReady")),
                UpdateEvent::InstallFailed(e) => {
                    toast::error(window, cx, t!("appUpdate.installFailed", error = e))
                }
                UpdateEvent::RestartFailed(e) => {
                    toast::error(window, cx, t!("appUpdate.restartFailed", error = e))
                }
            },
        );
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            _subs: vec![sub],
        }
    }
}

impl Render for UpdateModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let s = self.store.read(cx);
        let (info, phase, busy, check_busy) = (s.info.clone(), s.phase, s.busy(), s.check_busy);
        let has_update = s.has_update();
        let percent = s.percent();
        let progress_label = match s.total {
            Some(total) => format!("{} / {}", format_bytes(s.downloaded), format_bytes(total)),
            None => format_bytes(s.downloaded),
        };
        let speed_text = s.speed_bps.map(format_speed).filter(|v| !v.is_empty());
        let error = s.error.clone();
        let prepared = s.prepared.clone();
        let is_manual = matches!(prepared, Some(PreparedUpdate::ManualInstall { .. }));
        let can_cancel = matches!(phase, Phase::Checking | Phase::Downloading);
        let close_disabled = matches!(phase, Phase::Installing | Phase::Restarting);
        let title = match &info {
            Some(i) if i.has_update => t!(
                "appUpdate.available",
                version = i.latest_version.clone().unwrap_or_default()
            ),
            Some(i) => t!("appUpdate.upToDate", version = i.current_version.clone()),
            None => t!("appUpdate.checking"),
        };
        let desc = match &info {
            Some(i) if i.has_update => t!("appUpdate.availableDesc"),
            Some(_) => t!("appUpdate.upToDateDesc"),
            None => t!("appUpdate.checkingDesc"),
        };
        let header = match phase {
            Phase::Ready => t!("appUpdate.readyToRestart"),
            Phase::Restarting => t!("appUpdate.restarting"),
            Phase::Installing => t!("appUpdate.installing"),
            Phase::Checking => t!("appUpdate.prepareDownload"),
            Phase::Error => t!("appUpdate.downloadError"),
            _ => t!("appUpdate.downloadProgress"),
        };
        let meta = match phase {
            Phase::Ready => {
                if let Some(err) = error.clone() {
                    err
                } else {
                    match &prepared {
                        Some(PreparedUpdate::InstallOnRestart { .. }) => {
                            t!("appUpdate.readyDescInstallOnRestart")
                        }
                        Some(PreparedUpdate::ManualInstall { reason, .. }) => {
                            if reason.trim().is_empty() {
                                t!("appUpdate.readyDescManual")
                            } else {
                                format!("{} ({reason})", t!("appUpdate.readyDescManual"))
                            }
                        }
                        _ => t!("appUpdate.readyDesc"),
                    }
                }
            }
            Phase::Restarting => t!("appUpdate.restartingDesc"),
            Phase::Error => error
                .clone()
                .unwrap_or_else(|| t!("appUpdate.downloadError")),
            Phase::Idle => t!("appUpdate.inAppInstallDesc"),
            Phase::Checking => t!("appUpdate.prepareDownloadDesc"),
            Phase::Installing => t!("appUpdate.installingDesc"),
            Phase::Downloading => match speed_text {
                Some(speed) => format!("{progress_label} · {speed}"),
                None => progress_label.clone(),
            },
        };
        let action_label = match phase {
            Phase::Ready => {
                if is_manual {
                    t!("appUpdate.quitNow")
                } else {
                    t!("appUpdate.restartNow")
                }
            }
            Phase::Restarting => t!("appUpdate.restarting"),
            Phase::Checking => t!("appUpdate.prepareDownload"),
            Phase::Installing => t!("appUpdate.installing"),
            Phase::Downloading => t!("appUpdate.downloading"),
            Phase::Error => t!("common.retry"),
            Phase::Idle => t!("appUpdate.downloadAndInstall"),
        };
        let action_disabled = busy || check_busy || !has_update;
        let show_error_meta = phase == Phase::Error || (phase == Phase::Ready && error.is_some());
        let ui = crate::theme::ui(cx);
        let mix = crate::widgets::form::mix;
        let value_box = |label: String, value: String, id: &'static str| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(5.))
                .px(px(12.))
                .py(px(11.))
                .bg(ui.card)
                .border_1()
                .border_color(ui.border)
                .rounded(px(8.))
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .line_height(relative(1.1))
                        .text_color(ui.text_muted)
                        .child(label),
                )
                .child(
                    div()
                        .id(id)
                        .test_support()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(FontWeight::BOLD)
                        .line_height(relative(1.15))
                        .text_color(ui.text)
                        .child(value),
                )
        };
        let (status_bg, status_border) = if has_update {
            (
                mix(ui.input_bg, theme.primary, 0.10),
                mix(ui.border, theme.primary, 0.42),
            )
        } else {
            (ui.input_bg, ui.border)
        };
        v_flex()
            .id("update-modal")
            .test_support()
            .gap(px(14.))
            .pt(px(4.))
            .child(
                h_flex()
                    .gap(px(12.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .bg(status_bg)
                    .border_1()
                    .border_color(status_border)
                    .items_center()
                    .child(
                        div()
                            .size(px(34.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.))
                            .bg(theme.primary.opacity(0.12))
                            .border_1()
                            .border_color(theme.primary.opacity(0.22))
                            .child(
                                Icon::new(IconName::CircleFadingArrowUp)
                                    .size_4()
                                    .text_color(theme.primary),
                            ),
                    )
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .id("update-status")
                                    .test_support()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::BOLD)
                                    .line_height(relative(1.15))
                                    .text_color(ui.text)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .mt(px(3.))
                                    .text_size(px(10.))
                                    .line_height(relative(1.15))
                                    .text_color(ui.text_secondary)
                                    .child(desc),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(10.))
                    .child(value_box(
                        t!("appUpdate.currentVersion"),
                        info.as_ref()
                            .map(|i| i.current_version.clone())
                            .unwrap_or_else(|| "-".into()),
                        "update-current",
                    ))
                    .child(value_box(
                        t!("appUpdate.latestVersion"),
                        info.as_ref()
                            .and_then(|i| i.latest_version.clone())
                            .unwrap_or_else(|| "-".into()),
                        "update-latest",
                    )),
            )
            .when(has_update, |d| {
                let (bg, border) = match phase {
                    Phase::Ready | Phase::Restarting if error.is_none() => (
                        mix(ui.card, theme.success, 0.10),
                        mix(ui.border, theme.success, 0.42),
                    ),
                    Phase::Error | Phase::Ready => (
                        mix(ui.card, theme.danger, 0.08),
                        mix(ui.border, theme.danger, 0.38),
                    ),
                    _ => (ui.card, ui.border),
                };
                d.child(
                    v_flex()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(11.))
                        .rounded(px(8.))
                        .bg(bg)
                        .border_1()
                        .border_color(border)
                        .child(
                            h_flex()
                                .justify_between()
                                .gap(px(10.))
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ui.text_secondary)
                                .child(div().id("update-phase").test_support().child(header))
                                .child(div().text_color(ui.text).child(
                                    if self.store.read(cx).total.is_some() {
                                        format!("{percent}%")
                                    } else {
                                        progress_label.clone()
                                    },
                                )),
                        )
                        .child(
                            Progress::new("update-progress")
                                .value(if matches!(phase, Phase::Ready | Phase::Restarting) {
                                    100.0
                                } else {
                                    percent as f32
                                })
                                .loading(matches!(
                                    phase,
                                    Phase::Checking | Phase::Installing | Phase::Restarting
                                )),
                        )
                        .child(
                            div()
                                .id("update-meta")
                                .test_support()
                                .min_h(px(18.))
                                .text_size(px(10.))
                                .text_color(if show_error_meta {
                                    theme.danger
                                } else {
                                    ui.text_muted
                                })
                                .child(meta),
                        ),
                )
            })
            .child(
                v_flex()
                    .overflow_hidden()
                    .bg(ui.card)
                    .border_1()
                    .border_color(ui.border)
                    .rounded(px(8.))
                    .child(
                        h_flex()
                            .justify_between()
                            .gap(px(10.))
                            .px(px(12.))
                            .py(px(10.))
                            .border_b_1()
                            .border_color(ui.border)
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ui.text_muted)
                            .child(
                                div().child(
                                    info.as_ref()
                                        .and_then(|i| i.release_title.clone())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| t!("appUpdate.releaseNotes")),
                                ),
                            )
                            .child(
                                div().text_size(px(9.)).child(
                                    info.as_ref()
                                        .and_then(|i| i.published_at.clone())
                                        .unwrap_or_default(),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .id("update-notes")
                            .test_support()
                            .max_h(px(220.))
                            .overflow_y_scroll()
                            .p(px(12.))
                            .text_size(px(10.))
                            .line_height(relative(1.65))
                            .text_color(ui.text_secondary)
                            .child(
                                info.as_ref()
                                    .and_then(|i| i.release_notes.clone())
                                    .map(|n| n.trim().to_string())
                                    .filter(|n| !n.is_empty())
                                    .unwrap_or_else(|| t!("appUpdate.noReleaseNotes")),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .mt(px(4.))
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("update-close")
                            .label(t!("common.close"))
                            .disabled(close_disabled)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .when(can_cancel, |d| {
                        d.child(
                            Button::new("update-cancel")
                                .label(t!("appUpdate.cancelDownload"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.cancel_install(cx))
                                })),
                        )
                    })
                    .when(phase == Phase::Ready && is_manual, |d| {
                        d.child(
                            Button::new("update-open-installer")
                                .label(t!("appUpdate.openInstaller"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.open_manual_installer(cx))
                                })),
                        )
                    })
                    .when(phase == Phase::Error, |d| {
                        d.child(
                            Button::new("update-reset")
                                .label(t!("common.cancel"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.reset_install(cx))
                                })),
                        )
                    })
                    .child(
                        Button::new("update-check")
                            .icon(Icon::new(IconName::RefreshCw))
                            .label(t!("appUpdate.check"))
                            .loading(check_busy)
                            .disabled(busy || check_busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |s, cx| s.check(false, cx))
                            })),
                    )
                    .child(
                        Button::new("update-action")
                            .primary()
                            .label(action_label)
                            .loading(busy)
                            .disabled(action_disabled && phase != Phase::Ready)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if phase == Phase::Ready {
                                    this.store.update(cx, |s, cx| s.restart_now(cx));
                                } else {
                                    this.store.update(cx, |s, cx| s.install(cx));
                                }
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{format_bytes, format_speed};

    #[test]
    fn sizes_and_speeds_use_one_decimal_below_100() {
        assert_eq!(format_bytes(0), "-");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(150 * 1024 * 1024), "150 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
        assert_eq!(format_speed(0), "");
        assert_eq!(format_speed(1536), "1.5 KB/s");
    }
}
