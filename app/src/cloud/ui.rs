//! 云管理设计系统原语：统一明暗主题派生态板、容器卡片、语义状态胶囊、云厂商徽章与横幅提示。

use crate::scale::px;
use crate::widgets::form::mix;
use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::ProviderKind;

/// 云管理工作区在当前主题下派生的明暗自适应色彩与阴影板。
#[derive(Clone, Debug)]
pub struct CloudPalette {
    /// 主滚动工作区画布背景（退后一层以突出表面层次）。
    pub canvas: Hsla,
    /// 一级区块卡片表面背景。
    pub surface: Hsla,
    /// 二级内嵌面板、表头与分段控件槽背景。
    pub surface_subtle: Hsla,
    /// 基础分隔线与卡片边框。
    pub border: Hsla,
    /// 强调边框（高亮容器、次级描边）。
    pub border_strong: Hsla,
    /// 行悬停与可交互区块悬停底色。
    pub hover: Hsla,
    /// 卡片阴影集合（可直接传入 `.shadow(...)`）。
    pub card_shadow: Vec<BoxShadow>,
}

/// 生成适配当前明暗主题（Light & Dark）的云管理色彩板。
pub fn palette(cx: &App) -> CloudPalette {
    let ui = crate::theme::ui(cx);
    if ui.is_dark {
        CloudPalette {
            canvas: mix(ui.main, ui.page, 0.45),
            surface: ui.card,
            surface_subtle: mix(ui.card, ui.main, 0.42),
            border: ui.border,
            border_strong: ui.border_strong,
            hover: ui.nav_hover,
            card_shadow: vec![BoxShadow {
                color: gpui_kit::black().opacity(0.24),
                offset: point(px(0.), px(6.)),
                blur_radius: px(18.),
                spread_radius: px(0.),
                inset: false,
            }],
        }
    } else {
        CloudPalette {
            canvas: mix(ui.main, ui.page, 0.35),
            surface: ui.card,
            surface_subtle: mix(ui.main, ui.card, 0.45),
            border: ui.border,
            border_strong: ui.border_strong,
            hover: ui.nav_hover,
            card_shadow: vec![BoxShadow {
                color: gpui_kit::rgba(0x1f293712).into(),
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                inset: false,
            }],
        }
    }
}

/// 语义化视觉色调分类。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Neutral,
    Primary,
    Success,
    Warning,
    Danger,
}

/// 根据明暗主题与语义色调返回 `(前景色, 背景色, 边框色, 状态圆点色)`。
fn tone_tokens(tone: Tone, cx: &App) -> (Hsla, Hsla, Hsla, Hsla) {
    let ui = crate::theme::ui(cx);
    let theme = cx.theme();
    if ui.is_dark {
        match tone {
            Tone::Neutral => (
                ui.text_secondary,
                gpui_kit::white().opacity(0.06),
                gpui_kit::white().opacity(0.12),
                ui.text_muted,
            ),
            Tone::Primary => (
                mix(ui.primary, gpui_kit::white(), 0.28),
                ui.primary.opacity(0.16),
                ui.primary.opacity(0.32),
                ui.primary,
            ),
            Tone::Success => (
                mix(theme.success, gpui_kit::white(), 0.26),
                theme.success.opacity(0.15),
                theme.success.opacity(0.30),
                theme.success,
            ),
            Tone::Warning => (
                mix(theme.warning, gpui_kit::white(), 0.28),
                theme.warning.opacity(0.16),
                theme.warning.opacity(0.32),
                theme.warning,
            ),
            Tone::Danger => (
                mix(theme.danger, gpui_kit::white(), 0.28),
                theme.danger.opacity(0.16),
                theme.danger.opacity(0.32),
                theme.danger,
            ),
        }
    } else {
        match tone {
            Tone::Neutral => (
                ui.text_secondary,
                mix(ui.main, ui.card, 0.35),
                ui.border_strong,
                ui.text_muted,
            ),
            Tone::Primary => (
                mix(ui.primary, gpui_kit::black(), 0.18),
                ui.primary.opacity(0.10),
                ui.primary.opacity(0.24),
                ui.primary,
            ),
            Tone::Success => (
                rgb(0x237804).into(),
                theme.success.opacity(0.12),
                theme.success.opacity(0.28),
                theme.success,
            ),
            Tone::Warning => (
                rgb(0xad6800).into(),
                theme.warning.opacity(0.14),
                theme.warning.opacity(0.30),
                theme.warning,
            ),
            Tone::Danger => (
                rgb(0xa8071a).into(),
                theme.danger.opacity(0.11),
                theme.danger.opacity(0.26),
                theme.danger,
            ),
        }
    }
}

/// 一级区块容器卡片：圆角表面、细边框与柔和阴影。
pub fn section_card(cx: &App) -> Div {
    let p = palette(cx);
    v_flex()
        .p(px(14.))
        .gap(px(12.))
        .rounded(px(12.))
        .border_1()
        .border_color(p.border)
        .bg(p.surface)
        .shadow(p.card_shadow)
}

/// 次级内嵌面板：柔和底色与轻量边框，适合嵌套在主卡片内部或工具区块中。
pub fn subtle_panel(cx: &App) -> Div {
    let p = palette(cx);
    v_flex()
        .p(px(10.))
        .gap(px(8.))
        .rounded(px(10.))
        .border_1()
        .border_color(p.border)
        .bg(p.surface_subtle)
}

/// 带柔和色调底板的圆角方形图标徽章。
pub fn icon_badge(icon: IconName, color: Hsla, size_px: f32) -> Div {
    let icon_px = (size_px * 0.54).max(10.0);
    let radius_px = (size_px * 0.28).clamp(5.0, 10.0);
    div()
        .size(px(size_px))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(radius_px))
        .border_1()
        .border_color(color.opacity(0.24))
        .bg(color.opacity(0.12))
        .child(Icon::new(icon).size(px(icon_px)).text_color(color))
}

/// 区块头部行：左侧图标徽章 + 标题/可选副标题，右侧可选操作插槽。
pub fn section_header(
    icon: IconName,
    accent: Hsla,
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    right: Option<AnyElement>,
    cx: &App,
) -> Div {
    let ui = crate::theme::ui(cx);
    h_flex()
        .w_full()
        .justify_between()
        .items_center()
        .gap(px(10.))
        .child(
            h_flex()
                .gap(px(10.))
                .items_center()
                .min_w_0()
                .child(icon_badge(icon, accent, 28.0))
                .child(
                    v_flex()
                        .min_w_0()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(ui.text)
                                .truncate()
                                .child(title.into()),
                        )
                        .when_some(subtitle, |d, sub| {
                            d.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(ui.text_muted)
                                    .truncate()
                                    .child(sub),
                            )
                        }),
                ),
        )
        .when_some(right, |d, el| d.child(el))
}

/// 语义化状态胶囊标签（支持明暗双主题柔和底色与可选前置圆点）。
pub fn status_pill(text: impl Into<SharedString>, tone: Tone, with_dot: bool, cx: &App) -> Div {
    let (fg, bg, border, dot) = tone_tokens(tone, cx);
    h_flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .px(px(8.))
        .py(px(2.))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_size(px(11.))
        .line_height(relative(1.3))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .when(with_dot, |d| {
            d.child(div().size(px(6.)).rounded_full().bg(dot).flex_none())
        })
        .child(text.into())
}

/// 返回云厂商对应的品牌强调色（在明暗背景下均具备良好辨识度）。
pub fn provider_accent(provider: ProviderKind) -> Hsla {
    match provider {
        ProviderKind::Aliyun => rgb(0xff6a00).into(),
        ProviderKind::Tencent => rgb(0x006eff).into(),
        ProviderKind::Aws => rgb(0xf59e0b).into(),
        ProviderKind::Huawei => rgb(0xe11d48).into(),
        ProviderKind::Volcengine => rgb(0x3b82f6).into(),
        ProviderKind::Gcp => rgb(0x10b981).into(),
        ProviderKind::Azure => rgb(0x0284c7).into(),
        ProviderKind::DigitalOcean => rgb(0x0080ff).into(),
        ProviderKind::Vultr => rgb(0x6366f1).into(),
        ProviderKind::Linode => rgb(0x02b159).into(),
    }
}

/// 返回云厂商的紧凑英文短码标识（如 `ALI`、`AWS`、`GCP`）。
pub fn provider_short_code(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Aliyun => "ALI",
        ProviderKind::Tencent => "TX",
        ProviderKind::Aws => "AWS",
        ProviderKind::Huawei => "HW",
        ProviderKind::Volcengine => "VOLC",
        ProviderKind::Gcp => "GCP",
        ProviderKind::Azure => "AZ",
        ProviderKind::DigitalOcean => "DO",
        ProviderKind::Vultr => "VTR",
        ProviderKind::Linode => "LND",
    }
}

/// 云厂商视觉徽章：品牌色小圆点 + 等宽短码胶囊。
pub fn provider_badge(provider: ProviderKind, cx: &App) -> Div {
    let ui = crate::theme::ui(cx);
    let accent = provider_accent(provider);
    let (fg, bg, border) = if ui.is_dark {
        (
            mix(accent, gpui_kit::white(), 0.30),
            accent.opacity(0.16),
            accent.opacity(0.32),
        )
    } else {
        (
            mix(accent, gpui_kit::black(), 0.22),
            accent.opacity(0.10),
            accent.opacity(0.26),
        )
    };
    h_flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .px(px(6.))
        .py(px(2.))
        .rounded(px(5.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_size(px(10.))
        .font_family(crate::theme::mono_font())
        .font_weight(FontWeight::BOLD)
        .text_color(fg)
        .child(div().size(px(5.)).rounded_full().bg(accent).flex_none())
        .child(provider_short_code(provider))
}

/// 语义化横幅提示条（用于不支持门控提示、风险警告、错误展示等）。
pub fn banner(
    tone: Tone,
    icon: IconName,
    title: Option<SharedString>,
    body: impl Into<SharedString>,
    cx: &App,
) -> Div {
    let ui = crate::theme::ui(cx);
    let (fg, bg, border, _) = tone_tokens(tone, cx);
    h_flex()
        .w_full()
        .gap(px(10.))
        .px(px(12.))
        .py(px(10.))
        .rounded(px(10.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .items_start()
        .child(
            Icon::new(icon)
                .size(px(16.))
                .text_color(fg)
                .mt(px(1.))
                .flex_none(),
        )
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .gap(px(2.))
                .when_some(title, |d, t| {
                    d.child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(t),
                    )
                })
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(ui.text_secondary)
                        .child(body.into()),
                ),
        )
}

/// 居中空状态占位组件（带柔和图标徽章、标题与可选辅助说明）。
pub fn empty_state(
    icon: IconName,
    title: impl Into<SharedString>,
    desc: Option<SharedString>,
    cx: &App,
) -> Div {
    let ui = crate::theme::ui(cx);
    v_flex()
        .w_full()
        .py(px(32.))
        .px(px(16.))
        .gap(px(8.))
        .items_center()
        .justify_center()
        .child(icon_badge(icon, ui.text_muted, 38.0))
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ui.text_secondary)
                .text_center()
                .child(title.into()),
        )
        .when_some(desc, |d, text| {
            d.child(
                div()
                    .max_w(px(440.))
                    .text_size(px(11.))
                    .text_color(ui.text_muted)
                    .text_center()
                    .child(text),
            )
        })
}

/// 迷你横向比例进度条（自动限制比例在 `0.0..=1.0`）。
pub fn mini_progress(ratio: f32, color: Hsla, track: Hsla) -> Div {
    let clamped = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    div()
        .w_full()
        .h(px(5.))
        .rounded_full()
        .bg(track)
        .overflow_hidden()
        .child(div().h_full().w(relative(clamped)).rounded_full().bg(color))
}

/// 分段控制条外框容器（用于端口预设、有效期或视图切换按钮组）。
pub fn segmented_bar(cx: &App) -> Div {
    let p = palette(cx);
    h_flex()
        .flex_none()
        .p(px(2.))
        .gap(px(2.))
        .items_center()
        .rounded(px(8.))
        .border_1()
        .border_color(p.border)
        .bg(p.surface_subtle)
}

/// 统一风格的数据表格表头行。
pub fn table_header_row(cx: &App) -> Div {
    let p = palette(cx);
    let ui = crate::theme::ui(cx);
    h_flex()
        .flex_none()
        .w_full()
        .px(px(12.))
        .py(px(8.))
        .gap(px(10.))
        .items_center()
        .bg(p.surface_subtle)
        .border_b_1()
        .border_color(p.border)
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(ui.text_secondary)
}

/// 弹窗内部表单分区容器（带顶部图标与区块标题）。
pub fn dialog_section(title: impl Into<SharedString>, icon: Option<IconName>, cx: &App) -> Div {
    let p = palette(cx);
    let ui = crate::theme::ui(cx);
    v_flex()
        .p(px(12.))
        .gap(px(10.))
        .rounded(px(10.))
        .border_1()
        .border_color(p.border)
        .bg(p.surface_subtle)
        .child(
            h_flex()
                .gap(px(6.))
                .items_center()
                .when_some(icon, |d, ic| {
                    d.child(
                        Icon::new(ic)
                            .size(px(14.))
                            .text_color(ui.primary)
                            .flex_none(),
                    )
                })
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ui.text)
                        .child(title.into()),
                ),
        )
}
