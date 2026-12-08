//! The small always-on-top window at the top right of the screen that opens while an outside agent works through the
//! MCP bridge: the target host/session & live terminal preview on top, expandable operation records below, floating
//! approval cards, and the status/mode bar at the bottom.

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_ai::prefs::PermissionMode;
use ops_i18n::t;

use super::activity::{ActivityEvent, Decision, McpActivity, Status, Target};
use super::{activity as activity_of, bridge, BridgeStatus};
use crate::ai::prefs_store;
use crate::ai::settings::AiTab;
use crate::settings::window::SettingsWindow;
use crate::terminal::workspace::{workspace, ConnState};

pub const LABEL: &str = "mcp-activity";
const WIDTH: f32 = 380.;
/// Lines of the terminal shown in the header preview (10px text, 1.35 line height).
const PREVIEW_LINES: usize = 15;
const HEIGHT: f32 = 660.;
/// Fixed height of the top target/terminal preview container so record layout never shifts.
const HEADER_HEIGHT: f32 = 210.;
/// The floating approval cards sit this far above the bottom edge, clear of the footer line.
const APPROVALS_BOTTOM: f32 = 50.;

fn options(cx: &App) -> WindowOptions {
    // top right of the primary display, under the menu bar
    let bounds = cx
        .primary_display()
        .map(|d| {
            let b = d.bounds();
            Bounds {
                origin: point(
                    b.origin.x + b.size.width - px(WIDTH + 16.),
                    b.origin.y + px(44.),
                ),
                size: size(px(WIDTH), px(HEIGHT)),
            }
        })
        .unwrap_or_else(|| Bounds::centered(None, size(px(WIDTH), px(HEIGHT)), cx));
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(300.), px(320.))),
        titlebar: Some(TitlebarOptions {
            title: Some(t!("mcpwin.title").into()),
            ..gpui_kit::component::TitleBar::title_bar_options()
        }),
        kind: gpui_kit::WindowKind::PopUp,
        focus: false,
        is_minimizable: false,
        ..gpui_kit::component::TitleBar::window_options()
    }
}

/// Opens the window (without taking the focus unless `activate`), or raises the open one.
pub fn show(activate: bool, cx: &mut App) {
    let activity = activity_of(cx);
    crate::window::open_background(LABEL, options(cx), activate, cx, move |window, cx| {
        cx.new(|cx| McpActivityWindow::new(activity, window, cx))
    });
}

pub struct McpActivityWindow {
    activity: Entity<McpActivity>,
    expanded_id: Option<String>,
    copied_id: Option<String>,
    copy_seq: u64,
    last_preview: String,
    _subs: Vec<Subscription>,
    _refresh: Task<()>,
}

impl McpActivityWindow {
    pub fn new(
        activity: Entity<McpActivity>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prefs = prefs_store::shared(cx);
        let subs = vec![
            cx.observe(&activity, |_, _, cx| cx.notify()),
            cx.observe(&bridge(cx), |_, _, cx| cx.notify()),
            cx.observe(&prefs, |_, _, cx| cx.notify()),
            cx.observe(&workspace(cx), |_, _, cx| cx.notify()),
            cx.subscribe(&activity, |_, _, ev: &ActivityEvent, cx| {
                let ActivityEvent::ApprovalNeeded(_) = ev;
                cx.notify();
            }),
        ];
        // the terminal preview of the header follows the session while calls are running
        let refresh = cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(800))
                .await;
            if this
                .update(cx, |this, cx| {
                    let busy = this
                        .activity
                        .read(cx)
                        .records()
                        .iter()
                        .any(|r| matches!(r.status, Status::Running | Status::Pending));
                    if busy {
                        // 仅当终端预览文本确实发生改变时才触发重绘，避免终端静默期空转。
                        let next = this.current_preview(cx);
                        if next != this.last_preview {
                            this.last_preview = next;
                            cx.notify();
                        }
                    }
                })
                .is_err()
            {
                break;
            }
        });
        Self {
            activity,
            expanded_id: None,
            copied_id: None,
            copy_seq: 0,
            last_preview: String::new(),
            _subs: subs,
            _refresh: refresh,
        }
    }

    pub fn decide(&mut self, id: &str, decision: Decision, cx: &mut Context<Self>) {
        self.activity.update(cx, |a, cx| a.decide(id, decision, cx));
    }

    /// The last lines shown in the target's terminal (the "thumbnail" of the server).
    pub fn preview(&self, target: &Target, cx: &App) -> String {
        let ws = workspace(cx).read(cx);
        for tab in ws.tabs() {
            for pane in tab
                .pane
                .iter()
                .chain(tab.split.iter().filter_map(|s| s.pane.as_ref()))
            {
                if pane.read(cx).session_id == target.session_id {
                    return pane.read(cx).tail_text(PREVIEW_LINES);
                }
            }
        }
        String::new()
    }

    fn current_preview(&self, cx: &App) -> String {
        self.activity
            .read(cx)
            .target()
            .map(|tg| self.preview(tg, cx))
            .unwrap_or_default()
    }

    /// Looks up the connection state of `target` in the workspace.
    fn target_state(&self, target: &Target, cx: &App) -> Option<ConnState> {
        let ws = workspace(cx).read(cx);
        for tab in ws.tabs() {
            if let Some(pane) = &tab.pane {
                if pane.read(cx).session_id == target.session_id {
                    return Some(tab.state);
                }
            }
            if let Some(split) = &tab.split {
                if let Some(pane) = &split.pane {
                    if pane.read(cx).session_id == target.session_id {
                        return Some(split.state);
                    }
                }
            }
        }
        None
    }

    /// Activates the workspace tab owning `target` and brings the main window forward.
    fn focus_target(&self, target: &Target, cx: &mut App) {
        let key = {
            let ws = workspace(cx).read(cx);
            ws.tabs().iter().find_map(|tab| {
                let matched = tab
                    .pane
                    .iter()
                    .chain(tab.split.iter().filter_map(|s| s.pane.as_ref()))
                    .any(|p| p.read(cx).session_id == target.session_id);
                matched.then(|| tab.key.clone())
            })
        };
        if let Some(key) = key {
            workspace(cx).update(cx, |w, cx| w.set_active(&key, cx));
        }
        crate::app::open_main_window(cx);
    }

    fn toggle_expand(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.expanded_id.as_deref() == Some(id) {
            self.expanded_id = None;
        } else {
            self.expanded_id = Some(id.to_string());
        }
        cx.notify();
    }

    fn copy_record(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copy_seq = self.copy_seq.wrapping_add(1);
        let seq = self.copy_seq;
        self.copied_id = Some(id.to_string());
        cx.notify();
        let copied_target = id.to_string();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_id.as_deref() == Some(copied_target.as_str()) && this.copy_seq == seq
                {
                    this.copied_id = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

fn status_style(
    status: Status,
    ui: &crate::theme::UiColors,
    danger: Hsla,
) -> (&'static str, IconName, Hsla) {
    match status {
        Status::Running => ("mcpwin.status.running", IconName::Loader, ui.primary),
        Status::Pending => (
            "mcpwin.status.pending",
            IconName::Clock,
            crate::ai::settings::ui::amber(),
        ),
        Status::Done => (
            "mcpwin.status.done",
            IconName::Check,
            crate::ai::settings::ui::green(),
        ),
        Status::Failed => ("mcpwin.status.failed", IconName::X, danger),
        Status::Denied => ("mcpwin.status.denied", IconName::Ban, danger),
    }
}

impl Render for McpActivityWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::ActiveTheme as _;
        let ui = crate::theme::ui(cx);
        let danger = cx.theme().danger;
        let green = crate::ai::settings::ui::green();
        let amber = crate::ai::settings::ui::amber();
        let activity = self.activity.read(cx);
        let target = activity.target().cloned();
        let (preview_text, target_state) = match &target {
            Some(tg) => (self.preview(tg, cx), self.target_state(tg, cx)),
            None => (String::new(), None),
        };
        self.last_preview = preview_text.clone();
        let activity = self.activity.read(cx);
        let total_records = activity.records().len();
        let running_count = activity.running_count();
        let pending_recs = activity.pending();
        let pending_total = pending_recs.len();
        let weak = cx.entity().downgrade();

        // 顶部目标信息与实时终端预览（严格固定高度 HEADER_HEIGHT，不随审批状态变化）
        let header: AnyElement = match &target {
            Some(tg) => {
                let state_color = match target_state {
                    Some(ConnState::Connected) => green,
                    Some(ConnState::Connecting) => amber,
                    Some(ConnState::Error) => danger,
                    None => ui.text_muted,
                };
                let tg_for_click = tg.clone();
                let w_focus = weak.clone();
                v_flex()
                    .id("mcp-target")
                    .test_support()
                    .w_full()
                    .h(px(HEADER_HEIGHT))
                    .flex_none()
                    .overflow_hidden()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(ui.border)
                    .bg(ui.terminal_bg)
                    .child(
                        h_flex()
                            .h(px(30.))
                            .flex_none()
                            .px(px(10.))
                            .gap(px(6.))
                            .items_center()
                            .border_b_1()
                            .border_color(ui.border)
                            .bg(ui.card)
                            .child(
                                Icon::new(if tg.local {
                                    IconName::SquareTerminal
                                } else {
                                    IconName::Server
                                })
                                .size_3p5()
                                .text_color(ui.primary),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ui.text)
                                    .child(tg.name.clone()),
                            )
                            .when(!tg.local && !tg.ip.is_empty(), |d| {
                                d.child(
                                    div()
                                        .font_family(crate::theme::mono_font())
                                        .text_size(px(10.))
                                        .text_color(ui.text_muted)
                                        .child(tg.ip.clone()),
                                )
                            })
                            .child(crate::ai::settings::ui::pill(
                                if tg.local {
                                    t!("mcpwin.target.local")
                                } else {
                                    t!("mcpwin.target.ssh")
                                },
                                ui.primary,
                            ))
                            .child(div().size(px(7.)).rounded_full().bg(state_color))
                            .child(
                                Button::new("mcp-focus-target")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(IconName::ExternalLink))
                                    .tooltip(t!("mcpwin.focusSession"))
                                    .on_click(move |_, _, cx| {
                                        let _ = w_focus.update(cx, |this, cx| {
                                            this.focus_target(&tg_for_click, cx);
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("mcp-preview")
                            .test_support()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .px(px(10.))
                            .py(px(8.))
                            .text_color(if preview_text.is_empty() {
                                ui.text_muted
                            } else {
                                ui.term_fg
                            })
                            .font_family(crate::theme::mono_font())
                            .text_size(px(10.))
                            .line_height(relative(1.35))
                            .child(if preview_text.is_empty() {
                                "…".to_string()
                            } else {
                                preview_text
                            }),
                    )
                    .into_any_element()
            }
            None => v_flex()
                .id("mcp-target-empty")
                .test_support()
                .w_full()
                .h(px(HEADER_HEIGHT))
                .flex_none()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(ui.border)
                .bg(ui.terminal_bg)
                .text_size(px(12.))
                .text_color(ui.text_muted)
                .child(Icon::new(IconName::Bot).size_6().text_color(ui.text_muted))
                .child(t!("mcpwin.waiting"))
                .into_any_element(),
        };

        // 悬浮审批卡片（覆盖在操作记录下半部，不推动记录位置）
        let card_base = ui.main.blend(amber.opacity(0.08));
        let pending_cards: Vec<(usize, String, usize, Option<Div>, String, String)> = pending_recs
            .iter()
            .enumerate()
            .map(|(ix, r)| {
                let fade_key = {
                    use std::hash::{Hash as _, Hasher as _};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    r.id.hash(&mut h);
                    h.finish() as usize
                };
                let target_pill = r.target.as_ref().map(|tg| {
                    let label = if !tg.local && !tg.ip.is_empty() && tg.ip != tg.name {
                        format!("{} · {}", tg.name, tg.ip)
                    } else {
                        tg.name.clone()
                    };
                    crate::ai::settings::ui::pill(label, ui.primary)
                });
                (
                    ix,
                    r.id.clone(),
                    fade_key,
                    target_pill,
                    r.tool.clone(),
                    r.summary.clone(),
                )
            })
            .collect();

        // 操作记录列表（默认折叠态各行高度严格固定，点击可展开查看完整信息与复制）
        let rows: Vec<AnyElement> = activity
            .records()
            .iter()
            .rev()
            .enumerate()
            .map(|(ix, r)| {
                let (label, icon, color) = status_style(r.status, &ui, danger);
                let first = r
                    .detail
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .to_string();
                let expanded = self.expanded_id.as_deref() == Some(r.id.as_str());
                let is_copied = self.copied_id.as_deref() == Some(r.id.as_str());
                let is_error_status = matches!(r.status, Status::Failed | Status::Denied);
                let w_toggle = weak.clone();
                let id_toggle = r.id.clone();
                v_flex()
                    .id(SharedString::from(format!("mcp-record-{ix}")))
                    .test_support()
                    .gap(px(2.))
                    .px(px(4.))
                    .py(px(7.))
                    .rounded(px(6.))
                    .hover(move |d| d.bg(ui.card.opacity(0.6)))
                    .border_b_1()
                    .border_color(ui.border.opacity(0.6))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        let _ = w_toggle.update(cx, |this, cx| {
                            this.toggle_expand(&id_toggle, cx);
                        });
                    })
                    .child(
                        h_flex()
                            .h(px(20.))
                            .flex_none()
                            .gap(px(6.))
                            .items_center()
                            .child(Icon::new(icon).size_3p5().text_color(color))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t!(&format!("mcpwin.tool.{}", r.tool))),
                            )
                            .child(crate::ai::settings::ui::pill(t!(label), color))
                            .when_some(r.target.as_ref(), |d, tg| {
                                d.child(div().max_w(px(110.)).truncate().child(
                                    crate::ai::settings::ui::pill(tg.name.clone(), ui.text_muted),
                                ))
                            })
                            .child(div().flex_1())
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.))
                                    .text_color(ui.text_muted)
                                    .child(r.time.clone()),
                            )
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size_3()
                                .text_color(ui.text_muted),
                            ),
                    )
                    .when(!r.summary.is_empty(), |d| {
                        d.child(
                            div()
                                .h(px(16.))
                                .flex_none()
                                .font_family(crate::theme::mono_font())
                                .text_size(px(11.))
                                .text_color(ui.text_secondary)
                                .truncate()
                                .child(r.summary.clone()),
                        )
                    })
                    .child(
                        div()
                            .h(px(18.))
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(if is_error_status {
                                danger
                            } else {
                                ui.text_muted
                            })
                            .truncate()
                            .child(
                                if r.status == Status::Running || r.status == Status::Pending {
                                    String::new()
                                } else {
                                    first
                                },
                            ),
                    )
                    .when(expanded, |d| {
                        let w_copy = weak.clone();
                        let id_copy = r.id.clone();
                        let copy_text =
                            match (r.summary.trim().is_empty(), r.detail.trim().is_empty()) {
                                (false, false) => format!("{}\n{}", r.summary, r.detail),
                                (false, true) => r.summary.clone(),
                                (true, false) => r.detail.clone(),
                                (true, true) => t!(&format!("mcpwin.tool.{}", r.tool)),
                            };
                        d.child(
                            v_flex()
                                .id(SharedString::from(format!("mcp-record-detail-{ix}")))
                                .mt(px(4.))
                                .p(px(8.))
                                .max_h(px(180.))
                                .overflow_y_scroll()
                                .gap(px(6.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(ui.border)
                                .bg(ui.card)
                                .when(!r.summary.is_empty(), |box_div| {
                                    box_div.child(
                                        div()
                                            .font_family(crate::theme::mono_font())
                                            .text_size(px(11.))
                                            .line_height(relative(1.4))
                                            .text_color(ui.text)
                                            .child(r.summary.clone()),
                                    )
                                })
                                .when(!r.detail.is_empty(), |box_div| {
                                    box_div.child(
                                        div()
                                            .font_family(crate::theme::mono_font())
                                            .text_size(px(11.))
                                            .line_height(relative(1.4))
                                            .text_color(if is_error_status {
                                                danger
                                            } else {
                                                ui.text_secondary
                                            })
                                            .child(r.detail.clone()),
                                    )
                                })
                                .child(
                                    h_flex().justify_end().child(
                                        Button::new(SharedString::from(format!(
                                            "mcp-record-copy-{ix}"
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(if is_copied {
                                            IconName::Check
                                        } else {
                                            IconName::Copy
                                        }))
                                        .label(if is_copied {
                                            t!("ncai.externalMcp.copied")
                                        } else {
                                            t!("mcpwin.copyDetail")
                                        })
                                        .when(is_copied, |b| b.text_color(green))
                                        .on_click(
                                            move |_, _, cx| {
                                                let _ = w_copy.update(cx, |this, cx| {
                                                    this.copy_record(
                                                        &id_copy,
                                                        copy_text.clone(),
                                                        cx,
                                                    );
                                                });
                                            },
                                        ),
                                    ),
                                ),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        let approvals: Vec<AnyElement> = pending_cards
            .into_iter()
            .map(|(ix, rid, fade_key, target_pill, tool, summary)| {
                let (w1, w2, w3) = (weak.clone(), weak.clone(), weak.clone());
                let (id1, id2, id3) = (rid.clone(), rid.clone(), rid);
                let card = v_flex()
                    .id(SharedString::from(format!("mcp-approval-{ix}")))
                    .test_support()
                    .gap(px(8.))
                    .p(px(12.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(amber.opacity(0.7))
                    .bg(card_base)
                    .shadow_lg()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size_4()
                                    .text_color(amber),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("mcpwin.approvalTitle")),
                            )
                            .when(pending_total > 1, |d| {
                                d.child(crate::ai::settings::ui::pill(
                                    format!("{}/{}", ix + 1, pending_total),
                                    amber,
                                ))
                            })
                            .child(div().flex_1())
                            .when_some(target_pill, |d, pill| d.child(pill)),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(ui.text_muted)
                            .child(t!(&format!("mcpwin.tool.{tool}"))),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("mcp-approval-summary-{ix}")))
                            .max_h(px(88.))
                            .overflow_y_scroll()
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(ui.terminal_bg)
                            .text_color(ui.term_fg)
                            .font_family(crate::theme::mono_font())
                            .text_size(px(11.))
                            .line_height(relative(1.4))
                            .child(summary),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(
                                Button::new(SharedString::from(format!("mcp-approve-{ix}")))
                                    .small()
                                    .primary()
                                    .label(t!("mcpwin.approve"))
                                    .on_click(move |_, _, cx| {
                                        let _ = w1.update(cx, |this, cx| {
                                            this.decide(&id1, Decision::Approve, cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new(SharedString::from(format!("mcp-always-{ix}")))
                                    .small()
                                    .label(t!("mcpwin.alwaysAllow"))
                                    .tooltip(t!("mcpwin.alwaysAllowHint"))
                                    .on_click(move |_, _, cx| {
                                        let _ = w2.update(cx, |this, cx| {
                                            this.decide(&id2, Decision::AlwaysAllow, cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new(SharedString::from(format!("mcp-reject-{ix}")))
                                    .small()
                                    .danger()
                                    .label(t!("mcpwin.reject"))
                                    .on_click(move |_, _, cx| {
                                        let _ = w3.update(cx, |this, cx| {
                                            this.decide(&id3, Decision::Reject, cx)
                                        });
                                    }),
                            ),
                    );
                crate::workbench::motion::fade_in(card, ("mcp-approval-fade", fade_key), cx)
            })
            .collect();

        // 底部桥接状态与权限模式栏（固定高度 26px）
        let (http_enabled, perm_mode) = {
            let p = prefs_store::shared(cx).read(cx).prefs();
            (p.external_mcp.http.enabled, p.global_permission_mode)
        };
        let (bridge_dot_color, status_line) = match bridge(cx).read(cx).status() {
            BridgeStatus::Running(url) => (
                green,
                if http_enabled {
                    format!("{} · {url}", t!("mcpwin.bridge"))
                } else {
                    format!("{} · {}", t!("mcpwin.bridge"), t!("mcpwin.stdioReadyShort"))
                },
            ),
            BridgeStatus::Starting => (amber, t!("ncai.externalMcp.status.starting")),
            BridgeStatus::Error(e) => (
                danger,
                format!("{} · {e}", t!("ncai.externalMcp.status.error")),
            ),
            _ => (ui.text_muted, t!("ncai.externalMcp.status.disabled")),
        };

        let (perm_label, perm_color) = match perm_mode {
            PermissionMode::Observer => (t!("mcpwin.mode.observer"), ui.text_muted),
            PermissionMode::Confirm => (t!("mcpwin.mode.confirm"), amber),
            PermissionMode::Auto => (t!("mcpwin.mode.auto"), green),
        };

        v_flex()
            .id("mcp-window")
            .test_support()
            .relative()
            .size_full()
            .bg(ui.main)
            .text_color(ui.text)
            .gap(px(10.))
            .px(px(12.))
            .pb(px(12.))
            // clear of the window buttons
            .pt(px(38.))
            .child(header)
            .child(
                v_flex()
                    .id("mcp-records")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        h_flex()
                            .h(px(24.))
                            .flex_none()
                            .pb(px(4.))
                            .gap(px(6.))
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ui.text_muted)
                                    .child(if total_records == 0 {
                                        t!("mcpwin.records")
                                    } else {
                                        format!("{} ({total_records})", t!("mcpwin.records"))
                                    }),
                            )
                            .when(pending_total > 0, |d| {
                                d.child(crate::ai::settings::ui::pill(
                                    t!("mcpwin.pendingBadge", count = pending_total),
                                    amber,
                                ))
                            })
                            .when(pending_total == 0 && running_count > 0, |d| {
                                d.child(crate::ai::settings::ui::pill(
                                    t!("mcpwin.runningBadge", count = running_count),
                                    ui.primary,
                                ))
                            }),
                    )
                    .when(rows.is_empty(), |d| {
                        d.child(
                            div()
                                .py(px(12.))
                                .text_size(px(12.))
                                .text_color(ui.text_muted)
                                .child(t!("mcpwin.noRecords")),
                        )
                    })
                    .children(rows),
            )
            .child(
                h_flex()
                    .h(px(26.))
                    .flex_none()
                    .gap(px(6.))
                    .items_center()
                    .child(
                        div()
                            .size(px(6.))
                            .flex_none()
                            .rounded_full()
                            .bg(bridge_dot_color),
                    )
                    .child(
                        div()
                            .id("mcp-bridge-status")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(10.))
                            .font_family(crate::theme::mono_font())
                            .text_color(ui.text_muted)
                            .child(status_line),
                    )
                    .child(
                        div()
                            .id("mcp-mode-pill")
                            .test_support()
                            .flex_none()
                            .cursor_pointer()
                            .on_click(|_, _, cx| SettingsWindow::open_ai_tab(AiTab::Mcp, cx))
                            .child(crate::ai::settings::ui::pill(perm_label, perm_color)),
                    )
                    .child(
                        Button::new("mcp-open-settings")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Settings))
                            .tooltip(t!("mcpwin.openSettings"))
                            .on_click(|_, _, cx| SettingsWindow::open_ai_tab(AiTab::Mcp, cx)),
                    )
                    .child(
                        Button::new("mcp-clear")
                            .ghost()
                            .xsmall()
                            .label(t!("mcpwin.clear"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.expanded_id = None;
                                this.activity.update(cx, |a, cx| a.clear_finished(cx));
                            })),
                    ),
            )
            .when(!approvals.is_empty(), |d| {
                d.child(
                    div()
                        .id("mcp-approvals")
                        .test_support()
                        .absolute()
                        .left(px(12.))
                        .right(px(12.))
                        .bottom(px(APPROVALS_BOTTOM))
                        .max_h(px(260.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .children(approvals),
                )
            })
    }
}
