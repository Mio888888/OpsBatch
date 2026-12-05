//! 云管理「操作记录」页签视图实现：展示已脱敏的多云操作审计日志列表。

use std::collections::BTreeMap;

use crate::scale::px;
use crate::widgets::form::mix;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::CloudOperation;
use ops_i18n::t;

use super::page::CloudPage;
use super::ui::{self, CloudPalette, Tone};

const COL_TIME_W: f32 = 158.0;
const COL_ACCOUNT_W: f32 = 112.0;
const COL_REGION_W: f32 = 102.0;
const COL_RESOURCE_MIN_W: f32 = 110.0;
const COL_ACTION_W: f32 = 118.0;
const COL_SOURCE_W: f32 = 92.0;
const COL_STATUS_W: f32 = 88.0;
const COL_REQUEST_ID_W: f32 = 120.0;

/// 统计当前已加载操作审计记录的成功/拦截/失败数量（`"partial"` 计入异常/部分失败统计）。
fn count_operation_statuses(ops: &[CloudOperation]) -> (usize, usize, usize) {
    let mut success = 0usize;
    let mut blocked = 0usize;
    let mut failed = 0usize;
    for op in ops {
        match op.status.as_str() {
            "success" => success += 1,
            "blocked" => blocked += 1,
            _ => failed += 1,
        }
    }
    (success, blocked, failed)
}

/// 将操作审计时间戳规范为等宽可读形式（兼容 `YYYY-MM-DD HH:MM:SS` 与 RFC3339，切片前校验 ASCII 防止 UTF-8 越界）。
fn format_op_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "—".to_string();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 19 && bytes[..19].is_ascii() && (bytes[10] == b'T' || bytes[10] == b' ') {
        return format!("{} {}", &trimmed[..10], &trimmed[11..19]);
    }
    trimmed.to_string()
}

/// 返回审计动作本地化文本与语义色调。
fn resolve_action_badge(action: &str) -> (String, Tone) {
    let text = match action {
        "start" => t!("cloud.action.start"),
        "stop" => t!("cloud.action.stop"),
        "reboot" => t!("cloud.action.reboot"),
        "authorize_ingress" => t!("cloud.opAction.authorizeIngress"),
        "revoke_ingress" => t!("cloud.opAction.revokeIngress"),
        "create_snapshot" => t!("cloud.opAction.createSnapshot"),
        "sync" => t!("cloud.opAction.sync"),
        other => other.to_string(),
    };
    let tone = match action {
        "stop" | "revoke_ingress" => Tone::Warning,
        "authorize_ingress" => Tone::Primary,
        _ => Tone::Neutral,
    };
    (text, tone)
}

/// 返回审计来源本地化文本与语义色调。
fn resolve_source_badge(source: &str) -> (String, Tone) {
    let text = match source {
        "ui" => t!("cloud.opSource.ui"),
        "ai" => t!("cloud.opSource.ai"),
        "cli" => t!("cloud.opSource.cli"),
        "auto_expire" => t!("cloud.opSource.autoExpire"),
        "sync" => t!("cloud.opSource.sync"),
        other => other.to_string(),
    };
    let tone = match source {
        "ai" => Tone::Primary,
        "auto_expire" => Tone::Warning,
        _ => Tone::Neutral,
    };
    (text, tone)
}

/// 返回审计状态本地化文本与语义色调。
fn resolve_status_badge(status: &str) -> (String, Tone) {
    match status {
        "success" => (t!("cloud.opStatus.success"), Tone::Success),
        "blocked" => (t!("cloud.opStatus.blocked"), Tone::Warning),
        "partial" => (t!("cloud.opStatus.partial"), Tone::Warning),
        "failed" => (t!("cloud.opStatus.failed"), Tone::Danger),
        other => (other.to_string(), Tone::Danger),
    }
}

/// 渲染操作审计表格表头行，与数据行保持严格列对齐。
fn render_operations_table_header(cx: &App) -> Div {
    ui::table_header_row(cx)
        .child(
            div()
                .w(px(COL_TIME_W))
                .flex_none()
                .child(t!("cloud.ops.time")),
        )
        .child(
            div()
                .w(px(COL_ACCOUNT_W))
                .flex_none()
                .child(t!("cloud.ops.account")),
        )
        .child(
            div()
                .w(px(COL_REGION_W))
                .flex_none()
                .child(t!("cloud.ops.region")),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(COL_RESOURCE_MIN_W))
                .child(t!("cloud.ops.resource")),
        )
        .child(
            div()
                .w(px(COL_ACTION_W))
                .flex_none()
                .child(t!("cloud.ops.action")),
        )
        .child(
            div()
                .w(px(COL_SOURCE_W))
                .flex_none()
                .child(t!("cloud.ops.source")),
        )
        .child(
            div()
                .w(px(COL_STATUS_W))
                .flex_none()
                .child(t!("cloud.ops.status")),
        )
        .child(
            div()
                .w(px(COL_REQUEST_ID_W))
                .flex_none()
                .child(t!("cloud.ops.requestId")),
        )
}

/// 渲染嵌入在数据行下方的危险错误提示条（带左侧 3px 危险竖条与 `CircleAlert` 图标）。
fn render_operation_error_banner(error: &str, cx: &App) -> Div {
    let ui = crate::theme::ui(cx);
    let danger = cx.theme().danger;
    let (fg, bg, border) = if ui.is_dark {
        (
            mix(danger, gpui_kit::white(), 0.28),
            danger.opacity(0.14),
            danger.opacity(0.30),
        )
    } else {
        (
            rgb(0xa8071a).into(),
            danger.opacity(0.08),
            danger.opacity(0.22),
        )
    };

    h_flex()
        .w_full()
        .items_stretch()
        .rounded(px(6.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .overflow_hidden()
        .child(div().w(px(3.)).flex_none().bg(danger))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_start()
                .gap(px(8.))
                .px(px(10.))
                .py(px(7.))
                .child(
                    Icon::new(IconName::CircleAlert)
                        .size(px(14.))
                        .text_color(fg)
                        .mt(px(1.))
                        .flex_none(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.))
                        .line_height(relative(1.45))
                        .text_color(fg)
                        .child(error.to_string()),
                ),
        )
}

/// 渲染单条操作审计记录行（包含悬停反馈与可选的内嵌错误提示条）。
fn render_operation_row(
    idx: usize,
    op: &CloudOperation,
    account_name: String,
    palette: &CloudPalette,
    cx: &App,
) -> AnyElement {
    let ui = crate::theme::ui(cx);
    let (action_text, action_tone) = resolve_action_badge(&op.action);
    let (source_text, source_tone) = resolve_source_badge(&op.source);
    let (status_text, status_tone) = resolve_status_badge(&op.status);
    let timestamp = format_op_timestamp(&op.created_at);
    let resource_id = if op.resource_id.trim().is_empty() {
        "—".to_string()
    } else {
        op.resource_id.clone()
    };
    let request_id = if op.request_id.trim().is_empty() {
        "—".to_string()
    } else {
        op.request_id.clone()
    };
    let region_text = if op.region.trim().is_empty() {
        "—".to_string()
    } else {
        op.region.clone()
    };

    v_flex()
        .id(("cloud-op-row", idx))
        .test_support()
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .gap(px(8.))
        .border_b_1()
        .border_color(palette.border)
        .hover(|d| d.bg(palette.hover))
        .child(
            h_flex()
                .w_full()
                .gap(px(10.))
                .items_center()
                .child(
                    h_flex()
                        .w(px(COL_TIME_W))
                        .flex_none()
                        .items_center()
                        .gap(px(5.))
                        .min_w_0()
                        .child(
                            Icon::new(IconName::Clock)
                                .size(px(12.))
                                .text_color(ui.text_muted)
                                .flex_none(),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(px(11.))
                                .font_family(crate::theme::mono_font())
                                .text_color(ui.text_secondary)
                                .truncate()
                                .child(timestamp),
                        ),
                )
                .child(
                    div()
                        .w(px(COL_ACCOUNT_W))
                        .flex_none()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ui.text)
                        .truncate()
                        .child(account_name),
                )
                .child(
                    div()
                        .w(px(COL_REGION_W))
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(ui.text_secondary)
                        .truncate()
                        .child(region_text),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_w(px(COL_RESOURCE_MIN_W))
                        .items_center()
                        .overflow_hidden()
                        .child(
                            div()
                                .min_w_0()
                                .max_w_full()
                                .px(px(7.))
                                .py(px(2.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(palette.border)
                                .bg(palette.surface_subtle)
                                .text_size(px(11.))
                                .font_family(crate::theme::mono_font())
                                .text_color(ui.text)
                                .truncate()
                                .child(resource_id),
                        ),
                )
                .child(
                    h_flex()
                        .w(px(COL_ACTION_W))
                        .flex_none()
                        .items_center()
                        .child(ui::status_pill(action_text, action_tone, false, cx)),
                )
                .child(
                    h_flex()
                        .w(px(COL_SOURCE_W))
                        .flex_none()
                        .items_center()
                        .child(ui::status_pill(source_text, source_tone, false, cx)),
                )
                .child(
                    h_flex()
                        .w(px(COL_STATUS_W))
                        .flex_none()
                        .items_center()
                        .child(ui::status_pill(status_text, status_tone, true, cx)),
                )
                .child(
                    div()
                        .w(px(COL_REQUEST_ID_W))
                        .flex_none()
                        .text_size(px(10.))
                        .font_family(crate::theme::mono_font())
                        .text_color(ui.text_muted)
                        .truncate()
                        .child(request_id),
                ),
        )
        .when(!op.error.trim().is_empty(), |d| {
            d.child(render_operation_error_banner(&op.error, cx))
        })
        .into_any_element()
}

/// 渲染操作审计空态卡片。
fn render_operations_empty(cx: &App) -> impl IntoElement {
    div()
        .id("cloud-ops-empty")
        .test_support()
        .w_full()
        .py(px(44.))
        .px(px(20.))
        .flex()
        .items_center()
        .justify_center()
        .child(
            ui::subtle_panel(cx)
                .w_full()
                .max_w(px(440.))
                .items_center()
                .child(ui::empty_state(
                    IconName::ScrollText,
                    t!("cloud.ops.empty"),
                    None,
                    cx,
                )),
        )
}

impl CloudPage {
    /// 渲染顶部操作审计概览栏卡片：图标徽章与副标题 + 三态统计摘要胶囊 + 刷新按钮。
    fn render_operations_header_card(
        &self,
        total_count: usize,
        counts: (usize, usize, usize),
        palette: &CloudPalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let ui = crate::theme::ui(cx);
        let (success_count, blocked_count, failed_count) = counts;

        ui::section_card(cx).child(
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap(px(12.))
                .flex_wrap()
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_center()
                        .min_w_0()
                        .child(ui::icon_badge(IconName::ScrollText, ui.primary, 32.0))
                        .child(
                            v_flex()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(ui.text)
                                        .truncate()
                                        .child(t!("cloud.tab.operations")),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(ui.text_muted)
                                        .truncate()
                                        .child(t!("cloud.ops.subtitle", count = total_count)),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .flex_wrap()
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(6.))
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(10.))
                                .border_1()
                                .border_color(palette.border)
                                .bg(palette.surface_subtle)
                                .child(ui::status_pill(
                                    format!("{} {}", t!("cloud.ops.successCount"), success_count),
                                    Tone::Success,
                                    true,
                                    cx,
                                ))
                                .child(ui::status_pill(
                                    format!("{} {}", t!("cloud.ops.blockedCount"), blocked_count),
                                    Tone::Warning,
                                    true,
                                    cx,
                                ))
                                .child(ui::status_pill(
                                    format!("{} {}", t!("cloud.ops.failedCount"), failed_count),
                                    Tone::Danger,
                                    true,
                                    cx,
                                )),
                        )
                        .child(
                            Button::new("cloud-ops-refresh")
                                .small()
                                .icon(Icon::new(IconName::RefreshCw))
                                .label(t!("cloud.ops.refresh"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.reload_operations(cx));
                                })),
                        ),
                ),
        )
    }

    /// 渲染操作审计记录页。
    pub(super) fn render_operations(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ui::palette(cx);
        let (ops, account_names) = {
            let store = self.store.read(cx);
            let ops = store.operations.clone();
            let account_names: BTreeMap<String, String> = store
                .accounts
                .iter()
                .map(|a| (a.id.clone(), a.name.clone()))
                .collect();
            (ops, account_names)
        };

        let counts = count_operation_statuses(&ops);
        let rows: Vec<AnyElement> = ops
            .iter()
            .enumerate()
            .map(|(idx, op)| {
                let acc_name = account_names
                    .get(&op.account_id)
                    .cloned()
                    .unwrap_or_else(|| op.account_id.clone());
                render_operation_row(idx, op, acc_name, &palette, cx)
            })
            .collect();

        v_flex()
            .id("cloud-operations-list")
            .test_support()
            .flex_1()
            .min_h_0()
            .bg(palette.canvas)
            .p(px(16.))
            .gap(px(12.))
            .child(self.render_operations_header_card(ops.len(), counts, &palette, cx))
            .child(
                ui::section_card(cx)
                    .p(px(0.))
                    .gap(px(0.))
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(render_operations_table_header(cx))
                    .child(
                        div()
                            .id("cloud-operations-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .when(rows.is_empty(), |d| d.child(render_operations_empty(cx)))
                            .children(rows),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_op(action: &str, source: &str, status: &str, created_at: &str) -> CloudOperation {
        CloudOperation {
            id: "op-1".into(),
            account_id: "acc-1".into(),
            region: "cn-hangzhou".into(),
            resource_id: "i-123".into(),
            action: action.into(),
            params: serde_json::json!({}),
            status: status.into(),
            request_id: "req-1".into(),
            error: String::new(),
            source: source.into(),
            created_at: created_at.into(),
        }
    }

    #[::core::prelude::v1::test]
    fn count_operation_statuses_tallies_three_states() {
        let ops = vec![
            sample_op("start", "ui", "success", "2026-12-04 10:00:00"),
            sample_op("stop", "ai", "blocked", "2026-12-04 10:01:00"),
            sample_op("reboot", "cli", "failed", "2026-12-04 10:02:00"),
            sample_op("sync", "sync", "unknown", "2026-12-04 10:03:00"),
            sample_op("start", "ui", "success", "2026-12-04 10:04:00"),
        ];
        assert_eq!(count_operation_statuses(&ops), (2, 1, 2));
        assert_eq!(count_operation_statuses(&[]), (0, 0, 0));
    }

    #[::core::prelude::v1::test]
    fn format_op_timestamp_normalizes_iso_and_blank() {
        assert_eq!(format_op_timestamp(""), "—");
        assert_eq!(format_op_timestamp("   "), "—");
        assert_eq!(
            format_op_timestamp("2026-12-04 12:34:56"),
            "2026-12-04 12:34:56"
        );
        assert_eq!(
            format_op_timestamp("2026-12-04T12:34:56Z"),
            "2026-12-04 12:34:56"
        );
        assert_eq!(
            format_op_timestamp("2026-12-04T12:34:56.789+08:00"),
            "2026-12-04 12:34:56"
        );
    }

    #[::core::prelude::v1::test]
    fn badges_map_expected_semantic_tones() {
        assert_eq!(resolve_source_badge("ai").1, Tone::Primary);
        assert_eq!(resolve_source_badge("auto_expire").1, Tone::Warning);
        assert_eq!(resolve_source_badge("ui").1, Tone::Neutral);
        assert_eq!(resolve_source_badge("cli").1, Tone::Neutral);

        assert_eq!(resolve_action_badge("stop").1, Tone::Warning);
        assert_eq!(resolve_action_badge("revoke_ingress").1, Tone::Warning);
        assert_eq!(resolve_action_badge("authorize_ingress").1, Tone::Primary);
        assert_eq!(resolve_action_badge("start").1, Tone::Neutral);

        assert_eq!(resolve_status_badge("success").1, Tone::Success);
        assert_eq!(resolve_status_badge("blocked").1, Tone::Warning);
        assert_eq!(resolve_status_badge("failed").1, Tone::Danger);
    }
}
