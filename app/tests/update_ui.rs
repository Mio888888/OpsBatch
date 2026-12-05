//! 更新按钮、弹窗、软件内安装准备、重启拉起与取消下载 UI 测试（本地镜像，安装器与重启器通过桩注入）。

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, TestAppContext};
use ops_core::update::{installer_asset_name, PreparedUpdate, UpdateSource};
use opsbatch_app::update::{update_store, Phase, UpdateEvent};

use common::mirror::{payload, start, TAG};
use common::{serial, wait_until};

type Installed = Arc<Mutex<Vec<std::path::PathBuf>>>;
type Restarted = Arc<Mutex<Vec<PreparedUpdate>>>;

enum InstallBehavior {
    InPlace,
    OnRestart,
    Manual(String),
}

fn configure_with(
    cx: &mut TestAppContext,
    base: &str,
    current: &str,
    platform: (&str, &str),
    dir: &std::path::Path,
    behavior: InstallBehavior,
    restart_err: Option<&str>,
) -> (Installed, Restarted) {
    let installed: Installed = Arc::default();
    let restarted: Restarted = Arc::default();
    let i_log = installed.clone();
    let r_log = restarted.clone();
    let (base, dir, current, os, arch) = (
        base.to_string(),
        dir.to_path_buf(),
        current.to_string(),
        platform.0.to_string(),
        platform.1.to_string(),
    );
    let restart_err = restart_err.map(str::to_string);
    cx.update(move |cx| {
        update_store(cx).update(cx, |s, _| {
            s.configure(
                // 测试本地镜像不携带 .sig 文件
                UpdateSource {
                    pubkey: None,
                    ..UpdateSource::with_base(&base)
                },
                &current,
                &os,
                &arch,
                dir,
                Arc::new(move |p, _| {
                    i_log.lock().unwrap().push(p.to_path_buf());
                    let prepared = match &behavior {
                        InstallBehavior::InPlace => PreparedUpdate::InstalledInPlace {
                            launch_target: p.parent().unwrap_or(p).join("OpsBatch.app"),
                            installer_path: p.to_path_buf(),
                        },
                        InstallBehavior::OnRestart => PreparedUpdate::InstallOnRestart {
                            installer_path: p.to_path_buf(),
                            launch_target: p.parent().unwrap_or(p).join("opsbatch.exe"),
                        },
                        InstallBehavior::Manual(reason) => PreparedUpdate::ManualInstall {
                            installer_path: p.to_path_buf(),
                            reason: reason.clone(),
                        },
                    };
                    Ok(prepared)
                }),
            );
            s.configure_restarter(Arc::new(move |prepared, _, _| {
                r_log.lock().unwrap().push(prepared.clone());
                match &restart_err {
                    Some(err) => Err(err.clone()),
                    None => Ok(()),
                }
            }));
        })
    });
    (installed, restarted)
}

#[gpui_kit::test]
fn update_available_shows_dot_downloads_verifies_installs_in_place_and_restarts(
    cx: &mut TestAppContext,
) {
    let _s = serial();
    let fx = common::setup(cx, |_| {});
    let quit_called = Arc::new(AtomicBool::new(false));
    let q = quit_called.clone();
    cx.update(|cx| {
        cx.on_action(move |_: &opsbatch_app::app::Quit, _| {
            q.store(true, Ordering::SeqCst);
        });
    });

    let mirror = start(installer_asset_name(TAG, "macos", "aarch64").unwrap());
    let dir = std::env::temp_dir().join(format!("opsbatch-ui-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (installed, restarted) = configure_with(
        cx,
        &mirror.base,
        "0.1.0",
        ("macos", "aarch64"),
        &dir,
        InstallBehavior::InPlace,
        None,
    );
    let store = cx.update(|cx| update_store(cx));

    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("update-dot").is_none());
    })
    .unwrap();

    // 启动静默检查后显示更新红点，不弹提示事件
    let events: Arc<Mutex<Vec<String>>> = Arc::default();
    let e = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&store, move |_, ev: &UpdateEvent, _| {
            e.lock().unwrap().push(format!("{ev:?}"))
        })
    });
    cx.update(|cx| store.update(cx, |s, cx| s.check(true, cx)));
    wait_until(cx, "silent check", |cx| {
        cx.update(|cx| store.read(cx).has_update())
    });
    assert!(
        events.lock().unwrap().is_empty(),
        "silent checks do not announce themselves"
    );
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("update-dot").is_some());
    })
    .unwrap();

    // 打开更新弹窗核对版本和更新日志
    cx.update_window(fx.handle.into(), |_, w, cx| w.click("tool-update", cx))
        .unwrap();
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("update-modal").is_some() && w.try_find("update-action").is_some());
    })
    .unwrap();
    cx.update(|cx| {
        let info = store.read(cx).info.clone().unwrap();
        assert_eq!(
            (
                info.current_version.as_str(),
                info.latest_version.as_deref()
            ),
            ("0.1.0", Some(TAG))
        );
        assert!(info.release_notes.unwrap().contains("mirror notes"));
    });

    // 下载、校验并就地安装准备
    cx.update_window(fx.handle.into(), |_, w, cx| w.click("update-action", cx))
        .unwrap();
    wait_until(cx, "ready", |cx| {
        cx.update(|cx| store.read(cx).phase == Phase::Ready)
    });
    let path = cx.update(|cx| store.read(cx).installer.clone().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), payload());
    assert_eq!(
        installed.lock().unwrap().as_slice(),
        std::slice::from_ref(&path)
    );
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(
            (s.downloaded, s.total, s.percent()),
            (payload().len() as u64, Some(payload().len() as u64), 100)
        );
        assert!(matches!(
            s.prepared,
            Some(PreparedUpdate::InstalledInPlace { .. })
        ));
    });
    assert!(events.lock().unwrap().iter().any(|e| e.contains("Ready")));

    // 就地安装就绪后不显示「打开安装包」，点击主按钮「重启应用」触发重启并退出
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("update-open-installer").is_none());
        w.click("update-action", cx);
    })
    .unwrap();
    wait_until(cx, "restart dispatches quit", |_cx| {
        quit_called.load(Ordering::SeqCst)
    });
    assert_eq!(restarted.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn restart_failure_keeps_ready_state_and_does_not_quit(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = common::setup(cx, |_| {});
    let quit_called = Arc::new(AtomicBool::new(false));
    let q = quit_called.clone();
    cx.update(|cx| {
        cx.on_action(move |_: &opsbatch_app::app::Quit, _| {
            q.store(true, Ordering::SeqCst);
        });
    });

    let mirror = start(installer_asset_name(TAG, "macos", "aarch64").unwrap());
    let dir = std::env::temp_dir().join(format!("opsbatch-ui-restart-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (_installed, _restarted) = configure_with(
        cx,
        &mirror.base,
        "0.1.0",
        ("macos", "aarch64"),
        &dir,
        InstallBehavior::InPlace,
        Some("spawn helper failed"),
    );
    let store = cx.update(|cx| update_store(cx));
    let events: Arc<Mutex<Vec<String>>> = Arc::default();
    let e = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&store, move |_, ev: &UpdateEvent, _| {
            e.lock().unwrap().push(format!("{ev:?}"))
        })
    });

    cx.update(|cx| store.update(cx, |s, cx| s.check(true, cx)));
    wait_until(cx, "check", |cx| {
        cx.update(|cx| store.read(cx).has_update())
    });
    cx.update_window(fx.handle.into(), |_, w, cx| w.click("tool-update", cx))
        .unwrap();
    cx.update(|cx| store.update(cx, |s, cx| s.install(cx)));
    wait_until(cx, "ready", |cx| {
        cx.update(|cx| store.read(cx).phase == Phase::Ready)
    });

    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("update-action", cx);
    })
    .unwrap();
    wait_until(cx, "restart failed event", |_cx| {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| ev.contains("RestartFailed"))
    });
    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(s.phase, Phase::Ready);
        assert_eq!(s.error.as_deref(), Some("spawn helper failed"));
    });
    assert!(
        !quit_called.load(Ordering::SeqCst),
        "重启拉起失败时绝不退出当前应用"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn windows_install_on_restart_and_manual_fallback_behave_correctly(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = common::setup(cx, |_| {});
    let quit_called = Arc::new(AtomicBool::new(false));
    let q = quit_called.clone();
    cx.update(|cx| {
        cx.on_action(move |_: &opsbatch_app::app::Quit, _| {
            q.store(true, Ordering::SeqCst);
        });
    });

    // 1. Windows InstallOnRestart：点击重启会调度更新助手并退出
    let win_mirror = start(installer_asset_name(TAG, "windows", "x86_64").unwrap());
    let dir_win = std::env::temp_dir().join(format!("opsbatch-ui-win-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_win);
    let (_installed, restarted) = configure_with(
        cx,
        &win_mirror.base,
        "0.1.0",
        ("windows", "x86_64"),
        &dir_win,
        InstallBehavior::OnRestart,
        None,
    );
    let store = cx.update(|cx| update_store(cx));
    cx.update(|cx| store.update(cx, |s, cx| s.check(true, cx)));
    wait_until(cx, "win check", |cx| {
        cx.update(|cx| store.read(cx).has_update())
    });
    cx.update(|cx| store.update(cx, |s, cx| s.install(cx)));
    wait_until(cx, "win ready", |cx| {
        cx.update(|cx| store.read(cx).phase == Phase::Ready)
    });
    cx.update(|cx| store.update(cx, |s, cx| s.restart_now(cx)));
    wait_until(cx, "win quit", |_cx| quit_called.load(Ordering::SeqCst));
    assert!(matches!(
        restarted.lock().unwrap().as_slice(),
        [PreparedUpdate::InstallOnRestart { .. }]
    ));
    let _ = std::fs::remove_dir_all(&dir_win);

    // 2. ManualInstall 回退：显示「打开安装包」按钮，点击主按钮仅退出不调用 restarter
    quit_called.store(false, Ordering::SeqCst);
    let mac_mirror = start(installer_asset_name(TAG, "macos", "aarch64").unwrap());
    let dir_manual =
        std::env::temp_dir().join(format!("opsbatch-ui-manual-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_manual);
    let (_installed2, restarted2) = configure_with(
        cx,
        &mac_mirror.base,
        "0.1.0",
        ("macos", "aarch64"),
        &dir_manual,
        InstallBehavior::Manual("只读镜像".into()),
        None,
    );
    cx.update(|cx| {
        store.update(cx, |s, cx| {
            s.reset_install(cx);
            s.check(true, cx);
        })
    });
    wait_until(cx, "manual check", |cx| {
        cx.update(|cx| store.read(cx).has_update())
    });
    cx.update_window(fx.handle.into(), |_, w, cx| w.click("tool-update", cx))
        .unwrap();
    cx.update(|cx| store.update(cx, |s, cx| s.install(cx)));
    wait_until(cx, "manual ready", |cx| {
        cx.update(|cx| store.read(cx).phase == Phase::Ready)
    });
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find("update-open-installer").is_some(),
            "手动安装回退时应显示打开安装包按钮"
        );
        w.click("update-action", cx);
    })
    .unwrap();
    wait_until(cx, "manual quit", |_cx| quit_called.load(Ordering::SeqCst));
    assert!(
        restarted2.lock().unwrap().is_empty(),
        "手动安装回退模式不应调用自动重启器"
    );
    let _ = std::fs::remove_dir_all(&dir_manual);
}

#[gpui_kit::test]
fn cancelling_download_resets_to_idle_without_errors_or_leftovers(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = common::setup(cx, |_| {});
    let mirror = start(installer_asset_name(TAG, "macos", "aarch64").unwrap());
    mirror.hold_download.store(true, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("opsbatch-ui-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (_installed, _restarted) = configure_with(
        cx,
        &mirror.base,
        "0.1.0",
        ("macos", "aarch64"),
        &dir,
        InstallBehavior::InPlace,
        None,
    );
    let store = cx.update(|cx| update_store(cx));
    let events: Arc<Mutex<Vec<String>>> = Arc::default();
    let e = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&store, move |_, ev: &UpdateEvent, _| {
            e.lock().unwrap().push(format!("{ev:?}"))
        })
    });

    cx.update(|cx| store.update(cx, |s, cx| s.check(true, cx)));
    wait_until(cx, "check", |cx| {
        cx.update(|cx| store.read(cx).has_update())
    });
    cx.update_window(fx.handle.into(), |_, w, cx| w.click("tool-update", cx))
        .unwrap();
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("update-action", cx);
    })
    .unwrap();

    wait_until(cx, "downloading", |cx| {
        cx.update(|cx| store.read(cx).phase == Phase::Downloading)
    });
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("update-cancel").is_some());
        w.click("update-cancel", cx);
    })
    .unwrap();
    mirror.hold_download.store(false, Ordering::SeqCst);

    cx.update(|cx| {
        let s = store.read(cx);
        assert_eq!(s.phase, Phase::Idle);
        assert!(s.error.is_none());
    });
    wait_until(cx, "partial cleaned up", |_cx| {
        !dir.exists()
            || std::fs::read_dir(&dir)
                .map(|entries| entries.count() == 0)
                .unwrap_or(true)
    });
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| ev.contains("InstallFailed")),
        "主动取消不应上报安装失败事件"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn tampered_download_fails_without_opening_anything_and_can_be_reset(cx: &mut TestAppContext) {
    let _s = serial();
    let _fx = common::setup(cx, |_| {});
    let mirror = start(installer_asset_name(TAG, "macos", "aarch64").unwrap());
    mirror.corrupt.store(true, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("opsbatch-ui-update-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (installed, _restarted) = configure_with(
        cx,
        &mirror.base,
        "0.1.0",
        ("macos", "aarch64"),
        &dir,
        InstallBehavior::InPlace,
        None,
    );
    let store = cx.update(|cx| update_store(cx));

    cx.update(|cx| store.update(cx, |s, cx| s.check(true, cx)));
    wait_until(cx, "check", |cx| {
        cx.update(|cx| store.read(cx).has_update())
    });
    cx.update(|cx| store.update(cx, |s, cx| s.install(cx)));
    wait_until(cx, "error", |cx| {
        cx.update(|cx| store.read(cx).phase == Phase::Error)
    });
    cx.update(|cx| assert!(store.read(cx).error.clone().unwrap().contains("SHA-256")));
    assert!(
        installed.lock().unwrap().is_empty(),
        "an unverified installer is never handed to install"
    );
    if dir.exists() {
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "failed install must not leave artifacts behind"
        );
    }

    cx.update(|cx| store.update(cx, |s, cx| s.reset_install(cx)));
    cx.update(|cx| assert_eq!(store.read(cx).phase, Phase::Idle));

    mirror.corrupt.store(false, Ordering::SeqCst);
    cx.update(|cx| store.update(cx, |s, cx| s.install(cx)));
    wait_until(cx, "ready after retry", |cx| {
        cx.update(|cx| store.read(cx).phase == Phase::Ready)
    });
    assert_eq!(installed.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn up_to_date_and_failed_checks_report_to_the_user(cx: &mut TestAppContext) {
    let _s = serial();
    let fx = common::setup(cx, |_| {});
    let mirror = start(installer_asset_name(TAG, "macos", "aarch64").unwrap());
    let dir = std::env::temp_dir().join(format!("opsbatch-ui-update-none-{}", std::process::id()));
    let _ = configure_with(
        cx,
        &mirror.base,
        "99.0.0",
        ("macos", "aarch64"),
        &dir,
        InstallBehavior::InPlace,
        None,
    );
    let store = cx.update(|cx| update_store(cx));
    let events: Arc<Mutex<Vec<String>>> = Arc::default();
    let e = events.clone();
    let _sub = cx.update(|cx| {
        cx.subscribe(&store, move |_, ev: &UpdateEvent, _| {
            e.lock().unwrap().push(format!("{ev:?}"))
        })
    });

    cx.update(|cx| store.update(cx, |s, cx| s.check(false, cx)));
    wait_until(cx, "up to date", |cx| {
        cx.update(|cx| store.read(cx).info.is_some())
    });
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.contains("UpToDate")));
    cx.update(|cx| {
        assert!(!store.read(cx).has_update());
        store.update(cx, |s, cx| s.install(cx));
        assert_eq!(store.read(cx).phase, Phase::Idle);
    });
    cx.update_window(fx.handle.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("update-dot").is_none());
    })
    .unwrap();

    let _ = configure_with(
        cx,
        "http://127.0.0.1:9",
        "0.1.0",
        ("macos", "aarch64"),
        &dir,
        InstallBehavior::InPlace,
        None,
    );
    cx.update(|cx| store.update(cx, |s, cx| s.check(false, cx)));
    wait_until(cx, "check failed", |_cx| {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.contains("CheckFailed"))
    });
}
