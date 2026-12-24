//! 云管理「实例」与「轻量服务器」列表页签视图实现：多维筛选工具栏、上下文批量操作条与实例表格。

use crate::scale::px;
use crate::widgets::form::mix;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::Input;
use gpui_kit::component::select::Select;
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudInstance, InstanceAction, ProviderKind};
use ops_i18n::t;

use super::metrics_dialog::MetricsDialog;
use super::page::{CloudPage, CloudPageEvent};
use super::store::{CloudStore, CloudTab, EnrolledFilter, InstanceGroup};
use super::ui::{self, Tone};
use super::{
    charge_type_label, format_expire_short, is_expiring_within_7_days_from, is_running_status,
    is_stopped_status, kind_label, provider_label, status_label,
};

/// 表格列宽常量（表头与数据行共用；文本列允许在窄视口下按比例同步收缩，保证右侧操作栏始终完整可视）。
const COL_CHECK: f32 = 24.;
const COL_NAME: f32 = 185.;
const COL_IP: f32 = 144.;
const COL_SPEC: f32 = 122.;
const COL_STATUS: f32 = 88.;
const COL_REGION: f32 = 106.;
const COL_BILLING: f32 = 112.;
const COL_ENROLLED: f32 = 80.;
const COL_ACTIONS_MIN: f32 = 204.;
const ROW_COL_GAP: f32 = 8.;

/// 细竖分隔线，用于区分批量操作分组与行内操作按钮分组。
fn vertical_divider(color: Hsla, height_px: f32) -> Div {
    div()
        .w(px(1.))
        .h(px(height_px))
        .mx(px(2.))
        .bg(color)
        .flex_none()
}

/// 渲染单行 IP 展示单元（带紧凑色标微徽标与等宽地址）。
fn render_ip_cell_line(tag: String, ip: &str, primary: bool, cx: &App) -> Div {
    let ui = crate::theme::ui(cx);
    let palette = ui::palette(cx);
    let empty = ip.trim().is_empty();
    let (badge_fg, badge_bg, badge_border) = if primary && !empty {
        if ui.is_dark {
            (
                mix(ui.primary, gpui_kit::white(), 0.28),
                ui.primary.opacity(0.16),
                ui.primary.opacity(0.32),
            )
        } else {
            (
                mix(ui.primary, gpui_kit::black(), 0.18),
                ui.primary.opacity(0.10),
                ui.primary.opacity(0.24),
            )
        }
    } else {
        (ui.text_muted, palette.surface_subtle, palette.border_strong)
    };

    h_flex()
        .min_w_0()
        .gap(px(5.))
        .items_center()
        .child(
            div()
                .flex_none()
                .min_w(px(20.))
                .px(px(4.))
                .py(px(1.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .border_1()
                .border_color(badge_border)
                .bg(badge_bg)
                .text_size(px(9.))
                .line_height(relative(1.2))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(badge_fg)
                .child(tag),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(if primary { px(11.) } else { px(10.) })
                .font_family(crate::theme::mono_font())
                .when(primary && !empty, |d| d.font_weight(FontWeight::MEDIUM))
                .text_color(if empty {
                    ui.text_muted
                } else if primary {
                    ui.text
                } else {
                    ui.text_secondary
                })
                .child(if empty {
                    "—".to_string()
                } else {
                    ip.trim().to_string()
                }),
        )
}

impl CloudPage {
    /// 渲染筛选与上下文感知批量操作工具栏（用于「实例」与「轻量服务器」页签）。
    pub(super) fn render_instance_toolbar(
        &self,
        group: InstanceGroup,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let palette = ui::palette(cx);
        let store = self.store.read(cx);
        let (selected_count, all_ro, non_batch_kind_list) =
            store.selected_visible_active_summary(group);
        let busy_action = store.busy_action;
        let has_filters = !store.query.trim().is_empty()
            || store.region_filter.is_some()
            || store.status_filter.is_some()
            || store.env_filter.is_some()
            || store.enrolled_filter != EnrolledFilter::All
            || store.expiring_only;
        let visible_count = store.filtered_instance_count(group);

        let action_disabled = selected_count == 0 || all_ro || busy_action;
        let ro_tip = all_ro.then(|| t!("cloud.action.readOnlyDisabledTip"));
        let non_batch_providers: Vec<String> = non_batch_kind_list
            .into_iter()
            .map(provider_label)
            .collect();

        // 选中实例时叠加柔和主题底色与边框，增强上下文操作提示
        let batch_bg = if selected_count > 0 {
            mix(
                palette.surface_subtle,
                ui.primary,
                if ui.is_dark { 0.16 } else { 0.08 },
            )
        } else {
            palette.surface_subtle
        };
        let batch_border = if selected_count > 0 {
            ui.primary.opacity(if ui.is_dark { 0.36 } else { 0.28 })
        } else {
            palette.border
        };

        ui::section_card(cx)
            .flex_none()
            .p(px(12.))
            .gap(px(10.))
            // 上区：多维筛选行 + 右侧可见数量胶囊
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .flex_wrap()
                    .child(
                        div().id("cloud-search").test_support().w(px(220.)).child(
                            Input::new(&self.search_input)
                                .prefix(Icon::new(IconName::Search).size_3p5())
                                .cleanable(true),
                        ),
                    )
                    .child(
                        div()
                            .id("cloud-filter-region")
                            .test_support()
                            .w(px(148.))
                            .child(Select::new(&self.region_select)),
                    )
                    .child(
                        div()
                            .id("cloud-filter-status")
                            .test_support()
                            .w(px(118.))
                            .child(Select::new(&self.status_select)),
                    )
                    .child(
                        div()
                            .id("cloud-filter-env")
                            .test_support()
                            .w(px(118.))
                            .child(Select::new(&self.env_select)),
                    )
                    .child(
                        div()
                            .id("cloud-filter-enrolled")
                            .test_support()
                            .w(px(124.))
                            .child(Select::new(&self.enrolled_select)),
                    )
                    .when(store.expiring_only, |d| {
                        d.child(ui::status_pill(
                            t!("cloud.filter.expiringOnly"),
                            Tone::Warning,
                            true,
                            cx,
                        ))
                    })
                    .when(has_filters, |d| {
                        d.child(
                            Button::new("cloud-clear-filters")
                                .ghost()
                                .small()
                                .icon(Icon::new(IconName::X))
                                .label(t!("cloud.filter.clear"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_filters(window, cx);
                                })),
                        )
                    })
                    .child(div().ml_auto().child(ui::status_pill(
                        t!("cloud.table.visibleCount", count = visible_count),
                        Tone::Neutral,
                        false,
                        cx,
                    ))),
            )
            // 下区：上下文感知批量操作条
            .child(
                h_flex()
                    .w_full()
                    .px(px(10.))
                    .py(px(7.))
                    .gap(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(batch_border)
                    .bg(batch_bg)
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .flex_wrap()
                            .when(selected_count > 0, |d| {
                                d.child(ui::status_pill(
                                    t!("cloud.instances.selectedSummary", count = selected_count),
                                    Tone::Primary,
                                    true,
                                    cx,
                                ))
                            })
                            .child(
                                Button::new("cloud-enroll")
                                    .primary()
                                    .small()
                                    .icon(Icon::new(IconName::Plus))
                                    .label(if selected_count > 0 {
                                        t!(
                                            "cloud.action.enrollSelectedCount",
                                            count = selected_count
                                        )
                                    } else {
                                        t!("cloud.action.enrollToAssets")
                                    })
                                    .disabled(selected_count == 0)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let targets: Vec<CloudInstance> = this
                                            .store
                                            .read(cx)
                                            .selected_visible_instances(group)
                                            .into_iter()
                                            .filter(|i| !i.gone)
                                            .collect();
                                        this.open_enroll_dialog(targets, window, cx);
                                    })),
                            )
                            .child(vertical_divider(palette.border_strong, 18.))
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .child(
                                        Button::new("cloud-batch-start")
                                            .small()
                                            .icon(Icon::new(IconName::Play))
                                            .label(t!("cloud.action.start"))
                                            .disabled(action_disabled)
                                            .when_some(ro_tip.clone(), |b, tip| b.tooltip(tip))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let targets: Vec<CloudInstance> = this
                                                    .store
                                                    .read(cx)
                                                    .selected_visible_instances(group)
                                                    .into_iter()
                                                    .filter(|i| !i.gone)
                                                    .collect();
                                                this.request_instance_action(
                                                    targets,
                                                    InstanceAction::Start,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("cloud-batch-stop")
                                            .small()
                                            .icon(Icon::new(IconName::Square))
                                            .label(t!("cloud.action.stop"))
                                            .disabled(action_disabled)
                                            .when_some(ro_tip.clone(), |b, tip| b.tooltip(tip))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let targets: Vec<CloudInstance> = this
                                                    .store
                                                    .read(cx)
                                                    .selected_visible_instances(group)
                                                    .into_iter()
                                                    .filter(|i| !i.gone)
                                                    .collect();
                                                this.request_instance_action(
                                                    targets,
                                                    InstanceAction::Stop,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("cloud-batch-reboot")
                                            .small()
                                            .icon(Icon::new(IconName::RotateCw))
                                            .label(t!("cloud.action.reboot"))
                                            .disabled(action_disabled)
                                            .when_some(ro_tip, |b, tip| b.tooltip(tip))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let targets: Vec<CloudInstance> = this
                                                    .store
                                                    .read(cx)
                                                    .selected_visible_instances(group)
                                                    .into_iter()
                                                    .filter(|i| !i.gone)
                                                    .collect();
                                                this.request_instance_action(
                                                    targets,
                                                    InstanceAction::Reboot,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                            .child(vertical_divider(palette.border_strong, 18.))
                            .child(
                                Button::new("cloud-export-csv")
                                    .small()
                                    .icon(Icon::new(IconName::Download))
                                    .label(t!("cloud.action.exportCsv"))
                                    .loading(self.exporting_csv)
                                    .disabled(visible_count == 0 || self.exporting_csv)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.export_visible_csv(group, window, cx);
                                    })),
                            ),
                    )
                    .when(all_ro && selected_count > 0, |d| {
                        d.child(ui::status_pill(
                            t!("cloud.action.readOnlyDisabledTip"),
                            Tone::Warning,
                            true,
                            cx,
                        ))
                    })
                    .when(!all_ro && !non_batch_providers.is_empty(), |d| {
                        d.child(
                            ui::status_pill(
                                t!(
                                    "cloud.capability.batchActionSequentialTip",
                                    providers = non_batch_providers.join(" / ")
                                ),
                                Tone::Primary,
                                true,
                                cx,
                            )
                            .id("cloud-batch-sequential-tip")
                            .test_support(),
                        )
                    }),
            )
    }

    /// 渲染实例表格的表头行（与数据行严格共享列宽定义）。
    fn render_instance_table_header(
        &self,
        all_selected: bool,
        group: InstanceGroup,
        cx: &mut Context<Self>,
    ) -> Div {
        ui::table_header_row(cx)
            .gap(px(ROW_COL_GAP))
            .child(
                div().w(px(COL_CHECK)).flex_none().child(
                    Checkbox::new("cloud-select-all")
                        .checked(all_selected)
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.select_all_filtered(group, *on, cx);
                            });
                        })),
                ),
            )
            .child(
                div()
                    .w(px(COL_NAME))
                    .min_w_0()
                    .truncate()
                    .child(t!("cloud.table.nameAndId")),
            )
            .child(
                div()
                    .w(px(COL_IP))
                    .min_w_0()
                    .truncate()
                    .child(t!("cloud.table.ip")),
            )
            .child(
                div()
                    .w(px(COL_SPEC))
                    .min_w_0()
                    .truncate()
                    .child(t!("cloud.table.specAndOs")),
            )
            .child(
                div()
                    .w(px(COL_STATUS))
                    .flex_none()
                    .child(t!("cloud.table.status")),
            )
            .child(
                div()
                    .w(px(COL_REGION))
                    .min_w_0()
                    .truncate()
                    .child(t!("cloud.table.regionZone")),
            )
            .child(
                div()
                    .w(px(COL_BILLING))
                    .min_w_0()
                    .truncate()
                    .child(t!("cloud.table.billingExpire")),
            )
            .child(
                div()
                    .w(px(COL_ENROLLED))
                    .flex_none()
                    .child(t!("cloud.table.enrolled")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(COL_ACTIONS_MIN))
                    .text_right()
                    .child(t!("cloud.table.actions")),
            )
    }

    /// 渲染单条云实例（或轻量服务器）数据行。
    #[allow(clippy::too_many_arguments)]
    fn render_instance_row(
        &self,
        idx: usize,
        inst: std::sync::Arc<CloudInstance>,
        checked: bool,
        is_ro: bool,
        busy_action: bool,
        now: chrono::DateTime<chrono::Utc>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ui = crate::theme::ui(cx);
        let palette = ui::palette(cx);
        let key = CloudStore::instance_key(&inst);
        let running = !inst.gone && is_running_status(&inst.status);
        let stopped = !inst.gone && is_stopped_status(&inst.status);
        let expiring_soon = !inst.gone && is_expiring_within_7_days_from(&inst.expire_at, now);
        let display_name = if inst.name.trim().is_empty() {
            inst.instance_id.clone()
        } else {
            inst.name.clone()
        };
        let status_tone = if inst.gone {
            Tone::Danger
        } else if running {
            Tone::Success
        } else if stopped {
            Tone::Neutral
        } else {
            Tone::Warning
        };
        let expire_text = format_expire_short(&inst.expire_at);
        let charge_text = charge_type_label(&inst.charge_type);
        let linked_host = inst.linked_host_id.clone();

        let inst_for_connect = linked_host.clone();
        let inst_for_enroll = std::sync::Arc::clone(&inst);
        let inst_for_metrics = std::sync::Arc::clone(&inst);
        let inst_for_start = std::sync::Arc::clone(&inst);
        let inst_for_stop = std::sync::Arc::clone(&inst);
        let inst_for_reboot = std::sync::Arc::clone(&inst);
        let inst_for_copy = std::sync::Arc::clone(&inst);
        let supports_metrics = inst.provider.capabilities_for_kind(inst.kind).metrics;
        let key_toggle = key.clone();
        let ro_tip = is_ro.then(|| t!("cloud.action.readOnlyDisabledTip"));

        h_flex()
            .id(("cloud-row", idx))
            .test_support()
            .w_full()
            .min_h(px(58.))
            .px(px(12.))
            .py(px(8.))
            .gap(px(ROW_COL_GAP))
            .items_center()
            .border_b_1()
            .border_color(palette.border)
            .when(checked, |d| d.bg(ui.primary.opacity(0.06)))
            .when(inst.gone, |d| d.opacity(0.58))
            .hover(|d| {
                d.bg(if checked {
                    ui.primary.opacity(0.09)
                } else {
                    palette.hover
                })
            })
            // 复选框
            .child(
                div().w(px(COL_CHECK)).flex_none().child(
                    Checkbox::new(("cloud-check", idx))
                        .checked(checked)
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            this.store.update(cx, |s, cx| {
                                if *on {
                                    s.selected.insert(key_toggle.clone());
                                } else {
                                    s.selected.remove(&key_toggle);
                                }
                                cx.notify();
                            });
                        })),
                ),
            )
            // 名称 / 轻量胶囊 / 云厂商徽章 + 实例 ID + 账号名
            .child(
                v_flex()
                    .w(px(COL_NAME))
                    .min_w_0()
                    .overflow_hidden()
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .gap(px(5.))
                            .items_center()
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(ui.text)
                                    .child(display_name),
                            )
                            .when(inst.kind.is_lightweight(), |d| {
                                d.child(ui::status_pill(
                                    kind_label(inst.kind),
                                    Tone::Primary,
                                    false,
                                    cx,
                                ))
                            }),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(ui::provider_badge(inst.provider, cx))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(10.))
                                    .font_family(crate::theme::mono_font())
                                    .text_color(ui.text_muted)
                                    .child(format!("{} · {}", inst.instance_id, inst.account_name)),
                            ),
                    ),
            )
            // 公网 / 内网 IP
            .child(
                v_flex()
                    .w(px(COL_IP))
                    .min_w_0()
                    .overflow_hidden()
                    .gap(px(4.))
                    .child(render_ip_cell_line(
                        t!("cloud.table.pubShort"),
                        &inst.public_ip,
                        true,
                        cx,
                    ))
                    .child(render_ip_cell_line(
                        t!("cloud.table.privShort"),
                        &inst.private_ip,
                        false,
                        cx,
                    )),
            )
            // 规格 / 系统
            .child(
                v_flex()
                    .w(px(COL_SPEC))
                    .min_w_0()
                    .overflow_hidden()
                    .gap(px(3.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ui.text)
                            .child(if inst.instance_type.trim().is_empty() {
                                "—".to_string()
                            } else {
                                inst.instance_type.clone()
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(10.))
                            .text_color(ui.text_muted)
                            .child(if inst.os.trim().is_empty() {
                                "—".to_string()
                            } else {
                                inst.os.clone()
                            }),
                    ),
            )
            // 运行状态胶囊
            .child(
                h_flex()
                    .w(px(COL_STATUS))
                    .flex_none()
                    .items_center()
                    .child(ui::status_pill(
                        status_label(&inst.status, inst.gone),
                        status_tone,
                        true,
                        cx,
                    )),
            )
            // 区域 / 可用区
            .child(
                v_flex()
                    .w(px(COL_REGION))
                    .min_w_0()
                    .overflow_hidden()
                    .gap(px(3.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ui.text)
                            .child(if inst.region.trim().is_empty() {
                                "—".to_string()
                            } else {
                                inst.region.clone()
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(10.))
                            .text_color(ui.text_muted)
                            .child(if inst.zone.trim().is_empty() {
                                "—".to_string()
                            } else {
                                inst.zone.clone()
                            }),
                    ),
            )
            // 计费与到期时间
            .child(
                v_flex()
                    .w(px(COL_BILLING))
                    .min_w_0()
                    .overflow_hidden()
                    .gap(px(3.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(ui.text_secondary)
                            .child(if charge_text.is_empty() {
                                "—".to_string()
                            } else {
                                charge_text
                            }),
                    )
                    .child(if expire_text.is_empty() {
                        div()
                            .id(("cloud-expire-cell", idx))
                            .test_support()
                            .text_size(px(10.))
                            .text_color(ui.text_muted)
                            .child("—")
                            .into_any_element()
                    } else if expiring_soon {
                        h_flex()
                            .items_center()
                            .child(ui::status_pill(expire_text, Tone::Danger, false, cx))
                            .into_any_element()
                    } else {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(10.))
                            .font_family(crate::theme::mono_font())
                            .text_color(ui.text_muted)
                            .child(expire_text)
                            .into_any_element()
                    }),
            )
            // 纳管状态胶囊
            .child(
                h_flex()
                    .w(px(COL_ENROLLED))
                    .flex_none()
                    .items_center()
                    .child(if linked_host.is_some() {
                        ui::status_pill(t!("cloud.enrolled.yes"), Tone::Success, false, cx)
                    } else {
                        ui::status_pill(t!("cloud.enrolled.no"), Tone::Neutral, false, cx)
                    }),
            )
            // 行内操作栏（连接/纳管/监控 | 启/停/重启 | 复制 IP）
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(COL_ACTIONS_MIN))
                    .gap(px(2.))
                    .justify_end()
                    .items_center()
                    .child(
                        Button::new(("cloud-connect", idx))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::SquareTerminal))
                            .label(t!("cloud.action.connect"))
                            .disabled(inst_for_connect.is_none() || inst.gone)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if let Some(ref host_id) = inst_for_connect {
                                    cx.emit(CloudPageEvent::OpenHost(host_id.clone()));
                                }
                            })),
                    )
                    .when(linked_host.is_none(), |d| {
                        d.child(
                            Button::new(("cloud-row-enroll", idx))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(IconName::Plus))
                                .tooltip(t!("cloud.action.enroll"))
                                .disabled(inst.gone)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_enroll_dialog(
                                        vec![(*inst_for_enroll).clone()],
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .when(supports_metrics, |d| {
                        d.child(
                            Button::new(("cloud-row-metrics", idx))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(IconName::Activity))
                                .tooltip(if inst.gone {
                                    t!("cloud.action.goneDisabledTip")
                                } else {
                                    t!("cloud.metrics.action")
                                })
                                .disabled(inst.gone)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    MetricsDialog::open(
                                        this.store.clone(),
                                        (*inst_for_metrics).clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .child(vertical_divider(palette.border_strong, 14.))
                    .child(
                        Button::new(("cloud-row-start", idx))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Play))
                            .tooltip(ro_tip.clone().unwrap_or_else(|| t!("cloud.action.start")))
                            .disabled(is_ro || inst.gone || running || busy_action)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.request_instance_action(
                                    vec![(*inst_for_start).clone()],
                                    InstanceAction::Start,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new(("cloud-row-stop", idx))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Square))
                            .tooltip(ro_tip.clone().unwrap_or_else(|| t!("cloud.action.stop")))
                            .disabled(is_ro || inst.gone || stopped || busy_action)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.request_instance_action(
                                    vec![(*inst_for_stop).clone()],
                                    InstanceAction::Stop,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new(("cloud-row-reboot", idx))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::RotateCw))
                            .tooltip(ro_tip.unwrap_or_else(|| t!("cloud.action.reboot")))
                            .disabled(is_ro || inst.gone || busy_action)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.request_instance_action(
                                    vec![(*inst_for_reboot).clone()],
                                    InstanceAction::Reboot,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(vertical_divider(palette.border_strong, 14.))
                    .child(
                        Button::new(("cloud-copy-ip", idx))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Copy))
                            .tooltip(t!("cloud.action.copyIp"))
                            .disabled(inst.effective_ip(false).is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.copy_instance_ip(&inst_for_copy, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 渲染实例或轻量服务器列表页。
    pub(super) fn render_instance_table(
        &self,
        group: InstanceGroup,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let palette = ui::palette(cx);
        let (
            visible,
            all_selected,
            busy_action,
            no_accounts,
            selected_keys,
            ro_account_ids,
            lw_unsupported_providers,
        ) = {
            let store = self.store.read(cx);
            let visible: Vec<std::sync::Arc<CloudInstance>> = store
                .filtered_instances(group)
                .into_iter()
                .map(|inst| std::sync::Arc::new(inst.clone()))
                .collect();
            let all_selected = !visible.is_empty()
                && visible
                    .iter()
                    .all(|i| store.selected.contains(&CloudStore::instance_key(i)));
            let ro_account_ids: std::collections::BTreeSet<String> = store
                .accounts
                .iter()
                .filter(|a| a.read_only)
                .map(|a| a.id.clone())
                .collect();
            let lw_unsupported_providers: Vec<ProviderKind> = if group == InstanceGroup::Lightweight
            {
                if let Some(ref aid) = store.selected_account_id {
                    store
                        .account_for(aid)
                        .map(|a| a.provider)
                        .filter(|p| !p.capabilities().list_lightweight)
                        .into_iter()
                        .collect()
                } else if !store.accounts.is_empty()
                    && store
                        .accounts
                        .iter()
                        .all(|a| !a.provider.capabilities().list_lightweight)
                {
                    ProviderKind::ALL
                        .iter()
                        .copied()
                        .filter(|p| {
                            !p.capabilities().list_lightweight
                                && store.accounts.iter().any(|a| a.provider == *p)
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            (
                visible,
                all_selected,
                store.busy_action,
                store.accounts.is_empty(),
                store.selected.clone(),
                ro_account_ids,
                lw_unsupported_providers,
            )
        };

        let now = chrono::Utc::now();
        let rows: Vec<AnyElement> = visible
            .into_iter()
            .enumerate()
            .map(|(idx, inst)| {
                let key = CloudStore::instance_key(&inst);
                let checked = selected_keys.contains(&key);
                let is_ro = ro_account_ids.contains(&inst.account_id);
                self.render_instance_row(idx, inst, checked, is_ro, busy_action, now, cx)
            })
            .collect();

        v_flex()
            .id("cloud-instances-table")
            .test_support()
            .flex_1()
            .min_h_0()
            .p(px(16.))
            .gap(px(12.))
            .bg(palette.canvas)
            .child(self.render_instance_toolbar(group, cx))
            .child(
                ui::section_card(cx)
                    .p(px(0.))
                    .gap(px(0.))
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(self.render_instance_table_header(all_selected, group, cx))
                    .child(
                        div()
                            .id("cloud-instances-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .when(rows.is_empty() && !lw_unsupported_providers.is_empty(), |d| {
                                let provider_names: String = lw_unsupported_providers
                                    .iter()
                                    .copied()
                                    .map(provider_label)
                                    .collect::<Vec<_>>()
                                    .join(" / ");
                                d.child(
                                    div().p(px(20.)).child(
                                        ui::section_card(cx)
                                            .id("cloud-lightweight-unsupported")
                                            .test_support()
                                            .p(px(28.))
                                            .gap(px(12.))
                                            .items_center()
                                            .justify_center()
                                            .bg(palette.surface_subtle)
                                            .child(
                                                ui::icon_badge(IconName::Cloud, ui.primary, 48.0)
                                                    .rounded_full(),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(14.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(ui.text)
                                                    .child(t!(
                                                        "cloud.capability.lightweightUnsupportedTitle"
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .max_w(px(520.))
                                                    .text_center()
                                                    .text_size(px(12.))
                                                    .text_color(ui.text_secondary)
                                                    .child(t!(
                                                        "cloud.capability.lightweightUnsupportedDesc",
                                                        provider = provider_names
                                                    )),
                                            )
                                            .child(
                                                Button::new("cloud-lw-goto-instances")
                                                    .primary()
                                                    .small()
                                                    .icon(Icon::new(IconName::Server))
                                                    .label(t!("cloud.capability.gotoInstancesTab"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.store.update(cx, |s, cx| {
                                                            s.set_active_tab(
                                                                CloudTab::Instances,
                                                                cx,
                                                            );
                                                        });
                                                    })),
                                            ),
                                    ),
                                )
                            })
                            .when(rows.is_empty() && lw_unsupported_providers.is_empty(), |d| {
                                d.child(
                                    ui::empty_state(
                                        IconName::Server,
                                        if no_accounts {
                                            t!("cloud.table.emptyNoAccounts")
                                        } else {
                                            t!("cloud.table.emptyNoInstances")
                                        },
                                        None,
                                        cx,
                                    )
                                    .id("cloud-instances-empty")
                                    .test_support()
                                    .py(px(56.)),
                                )
                            })
                            .children(rows),
                    ),
            )
    }
}
