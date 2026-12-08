//! System tray icon: "show main window" / "quit"; left click restores the main window (port of lib.rs tray setup).

use gpui_kit::{App, Global};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

enum TraySignal {
    Show,
    Quit,
}

struct TrayHolder {
    _tray: TrayIcon,
    last_tooltip: String,
}

impl Global for TrayHolder {}

fn icon() -> Option<Icon> {
    // 32x32 PNG shipped with the app (same artwork as the Tauri build's default window icon).
    let (rgba, w, h) = decode_png_rgba(include_bytes!("../../assets/32x32.png"))?;
    Icon::from_rgba(rgba, w, h).ok()
}

/// The shipped artwork as straight RGBA (`None` when the bytes are not a decodable image).
pub fn decode_png_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = image.dimensions();
    Some((image.into_raw(), w, h))
}

/// Must run on the main thread after GPUI's event loop exists.
pub fn init(cx: &mut App, show_main: fn(&mut App)) {
    let menu = Menu::new();
    let show = MenuItem::new(ops_i18n::t!("tray.show"), true, None);
    let quit = MenuItem::new(ops_i18n::t!("tray.quit"), true, None);
    if menu.append_items(&[&show, &quit]).is_err() {
        return;
    }
    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("OpsBatch");
    if let Some(icon) = icon() {
        builder = builder.with_icon(icon);
    }
    // On Linux the tray library loads libayatana-appindicator3 when the icon is built and panics when the system does
    // not have it; an app without a tray is better than an app that does not start.
    let tray = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| builder.build())) {
        Ok(Ok(tray)) => tray,
        Ok(Err(e)) => {
            log::warn!("system tray unavailable: {e}");
            return;
        }
        Err(_) => {
            log::warn!("system tray unavailable: its library could not be loaded");
            return;
        }
    };
    let show_id: MenuId = show.id().clone();
    let quit_id: MenuId = quit.id().clone();
    cx.set_global(TrayHolder {
        _tray: tray,
        last_tooltip: "OpsBatch".to_string(),
    });

    // 使用事件回调驱动通道通知，彻底消除空闲态定时轮询唤醒主线程
    let (tx, rx) = flume::unbounded::<TraySignal>();
    let menu_tx = tx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |ev: MenuEvent| {
        if ev.id == show_id {
            let _ = menu_tx.send(TraySignal::Show);
        } else if ev.id == quit_id {
            let _ = menu_tx.send(TraySignal::Quit);
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        let left_up = matches!(
            ev,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        );
        let double = matches!(
            ev,
            TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
        );
        if left_up || double {
            let _ = tx.send(TraySignal::Show);
        }
    }));

    cx.spawn(async move |cx| {
        while let Ok(sig) = rx.recv_async().await {
            cx.update(|cx| match sig {
                TraySignal::Show => show_main(cx),
                TraySignal::Quit => crate::app::graceful_quit(cx),
            });
        }
    })
    .detach();
}

/// 动态更新系统托盘悬停提示文案；无托盘环境（如无头测试或受限桌面）下安全忽略。
pub fn set_tooltip(text: &str, cx: &mut App) {
    if cx.try_global::<TrayHolder>().is_none() {
        return;
    }
    let holder = cx.global_mut::<TrayHolder>();
    if holder.last_tooltip == text {
        return;
    }
    if let Err(err) = holder._tray.set_tooltip(Some(text)) {
        log::debug!("更新系统托盘 tooltip 失败: {err}");
    } else {
        holder.last_tooltip.clear();
        holder.last_tooltip.push_str(text);
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_png_rgba, icon};

    #[test]
    fn the_tray_icon_is_the_real_artwork() {
        let (rgba, w, h) =
            decode_png_rgba(include_bytes!("../../assets/32x32.png")).expect("decodes");
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        // not the old flat blue disc: the artwork has more than two distinct pixels
        let distinct: std::collections::HashSet<[u8; 4]> =
            rgba.chunks(4).map(|p| [p[0], p[1], p[2], p[3]]).collect();
        assert!(distinct.len() > 8, "{} distinct colours", distinct.len());
        assert!(icon().is_some());
        assert!(decode_png_rgba(b"not an image").is_none());
    }
}
