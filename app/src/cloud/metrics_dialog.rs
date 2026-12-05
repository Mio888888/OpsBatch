//! 云实例基础监控指标弹窗：支持 15 分钟 / 1 小时 / 6 小时时间窗口切换与异步拉取。

use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudInstance, InstanceMetrics};
use ops_i18n::t;

use super::store::CloudStore;
use super::ui::{
    banner, icon_badge, mini_progress, palette, provider_accent, provider_badge, segmented_bar,
    status_pill, Tone,
};
use super::{is_running_status, is_stopped_status, status_label};
use crate::scale::px;
use crate::widgets::form::mix;

/// 监控指标支持的时间窗口（分钟）。
const METRIC_WINDOWS: [(u32, &str, &str); 3] = [
    (15, "cloud-metrics-window-15", "cloud.metrics.window15"),
    (60, "cloud-metrics-window-60", "cloud.metrics.window60"),
    (360, "cloud-metrics-window-360", "cloud.metrics.window360"),
];

fn format_percent(val: Option<f64>) -> String {
    match val {
        Some(v) if v.is_finite() => format!("{v:.1}%"),
        _ => "—".to_string(),
    }
}

fn format_kbps(val: Option<f64>) -> String {
    match val {
        Some(v) if v.is_finite() => format!("{v:.1} kbps"),
        _ => "—".to_string(),
    }
}

/// 将已格式化指标字符串拆分为 `(主数值, 可选单位)`，便于渲染清晰的数值/单位层级。
fn split_metric_value(formatted: &str) -> (&str, Option<&str>) {
    if let Some(num) = formatted.strip_suffix('%') {
        (num, Some("%"))
    } else if let Some(num) = formatted.strip_suffix(" kbps") {
        (num, Some("kbps"))
    } else {
        (formatted, None)
    }
}

/// 根据 CPU 百分比阈值返回语义色（<60% Success、60-85% Warning、>=85% Danger）。
fn cpu_threshold_color(
    val: Option<f64>,
    ui: &crate::theme::UiColors,
    theme: &gpui_kit::component::Theme,
) -> Hsla {
    match val {
        Some(v) if v.is_finite() && v >= 85.0 => theme.danger,
        Some(v) if v.is_finite() && v >= 60.0 => theme.warning,
        Some(v) if v.is_finite() => theme.success,
        _ => ui.text_muted,
    }
}

/// 将强调色调整为在当前明暗主题下具备高对比度的数值前景色。
fn readable_accent_text(color: Hsla, ui: &crate::theme::UiColors) -> Hsla {
    if ui.is_dark {
        mix(color, gpui_kit::white(), 0.24)
    } else {
        mix(color, gpui_kit::black(), 0.16)
    }
}

/// 实例基础监控指标弹窗组件。
pub struct MetricsDialog {
    store: Entity<CloudStore>,
    instance: CloudInstance,
    window_minutes: u32,
    _sub: Subscription,
}

impl MetricsDialog {
    /// 打开实例基础监控指标弹窗，默认展示并拉取 15 分钟窗口数据。
    pub fn open(
        store: Entity<CloudStore>,
        instance: CloudInstance,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let title: SharedString = t!("cloud.metrics.dialogTitle").into();
        let view = cx.new(|cx| Self::new(store, instance, cx));
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(title.clone())
                .w(px(580.))
                .overlay_closable(true)
                .child(shown.clone())
        });
        view
    }

    fn new(store: Entity<CloudStore>, instance: CloudInstance, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        let acc_id = instance.account_id.clone();
        let region = instance.region.clone();
        let inst_id = instance.instance_id.clone();
        store.update(cx, |s, cx| {
            s.load_instance_metrics(acc_id, region, inst_id, 15, false, cx);
        });
        Self {
            store,
            instance,
            window_minutes: 15,
            _sub: sub,
        }
    }

    /// 切换统计时间窗口并按需异步拉取对应监控指标。
    pub fn select_window(&mut self, minutes: u32, cx: &mut Context<Self>) {
        self.window_minutes = minutes;
        let acc_id = self.instance.account_id.clone();
        let region = self.instance.region.clone();
        let inst_id = self.instance.instance_id.clone();
        self.store.update(cx, |s, cx| {
            s.load_instance_metrics(acc_id, region, inst_id, minutes, false, cx);
        });
        cx.notify();
    }

    /// 强制刷新当前时间窗口下的实例监控指标。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let acc_id = self.instance.account_id.clone();
        let region = self.instance.region.clone();
        let inst_id = self.instance.instance_id.clone();
        let win = self.window_minutes;
        self.store.update(cx, |s, cx| {
            s.load_instance_metrics(acc_id, region, inst_id, win, true, cx);
        });
        cx.notify();
    }
}

impl Render for MetricsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = palette(cx);
        let theme = cx.theme().clone();
        let (metrics, loading, error): (Option<InstanceMetrics>, bool, Option<String>) = {
            let s = self.store.read(cx);
            (
                s.metrics_for(
                    &self.instance.account_id,
                    &self.instance.region,
                    &self.instance.instance_id,
                    self.window_minutes,
                )
                .cloned(),
                s.is_metrics_loading_for(
                    &self.instance.account_id,
                    &self.instance.region,
                    &self.instance.instance_id,
                    self.window_minutes,
                ),
                s.metrics_error_for(
                    &self.instance.account_id,
                    &self.instance.region,
                    &self.instance.instance_id,
                    self.window_minutes,
                )
                .map(str::to_string),
            )
        };

        let instance_name = if self.instance.name.trim().is_empty() {
            self.instance.instance_id.clone()
        } else {
            self.instance.name.trim().to_string()
        };

        let cpu_avg = metrics.as_ref().and_then(|m| m.cpu_avg_percent);
        let cpu_max = metrics.as_ref().and_then(|m| m.cpu_max_percent);
        let net_in = metrics.as_ref().and_then(|m| m.net_in_kbps);
        let net_out = metrics.as_ref().and_then(|m| m.net_out_kbps);
        let collected_at = metrics
            .as_ref()
            .map(|m| m.collected_at.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "—".to_string());

        let cpu_avg_str = format_percent(cpu_avg);
        let cpu_max_str = format_percent(cpu_max);
        let net_in_str = format_kbps(net_in);
        let net_out_str = format_kbps(net_out);

        let all_datapoints_empty = metrics.is_some()
            && cpu_avg.is_none()
            && cpu_max.is_none()
            && net_in.is_none()
            && net_out.is_none();

        let cpu_avg_color = cpu_threshold_color(cpu_avg, &ui, &theme);
        let cpu_max_color = cpu_threshold_color(cpu_max, &ui, &theme);
        let cpu_avg_ratio = cpu_avg
            .filter(|v| v.is_finite())
            .map(|v| (v.clamp(0.0, 100.0) / 100.0) as f32)
            .unwrap_or(0.0);
        let cpu_max_ratio = cpu_max
            .filter(|v| v.is_finite())
            .map(|v| (v.clamp(0.0, 100.0) / 100.0) as f32)
            .unwrap_or(0.0);

        // 计算公网入/出带宽相对最大值比例，用于绘制流量对比进度条
        let net_max = match (
            net_in.filter(|v| v.is_finite() && *v > 0.0),
            net_out.filter(|v| v.is_finite() && *v > 0.0),
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let net_in_ratio = match (net_in, net_max) {
            (Some(v), Some(max)) if v.is_finite() && v > 0.0 && max > 0.0 => (v / max) as f32,
            _ => 0.0,
        };
        let net_out_ratio = match (net_out, net_max) {
            (Some(v), Some(max)) if v.is_finite() && v > 0.0 && max > 0.0 => (v / max) as f32,
            _ => 0.0,
        };
        let net_in_color = if net_in.is_some_and(|v| v.is_finite()) {
            theme.success
        } else {
            ui.text_muted
        };
        let net_out_color = if net_out.is_some_and(|v| v.is_finite()) {
            ui.primary
        } else {
            ui.text_muted
        };

        let status_tone = if self.instance.gone {
            Tone::Danger
        } else if is_running_status(&self.instance.status) {
            Tone::Success
        } else if is_stopped_status(&self.instance.status) {
            Tone::Neutral
        } else {
            Tone::Warning
        };
        let status_text = status_label(&self.instance.status, self.instance.gone);

        let metric_card = |id: &'static str,
                           title: String,
                           value: String,
                           icon: IconName,
                           ratio: f32,
                           accent: Hsla| {
            let text_accent = readable_accent_text(accent, &ui);
            let (num_part, unit_part) = split_metric_value(&value);
            let num_owned = num_part.to_string();
            let unit_owned = unit_part.map(str::to_string);
            v_flex()
                .id(id)
                .aria_label(value.clone())
                .test_support()
                .flex_1()
                .min_w(px(220.))
                .p(px(12.))
                .gap(px(8.))
                .rounded(px(10.))
                .border_1()
                .border_color(p.border)
                .bg(p.surface_subtle)
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ui.text_secondary)
                                .child(title),
                        )
                        .child(icon_badge(icon, accent, 24.0)),
                )
                .child(
                    h_flex()
                        .items_baseline()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(22.))
                                .font_weight(FontWeight::BOLD)
                                .font_family(crate::theme::mono_font())
                                .text_color(text_accent)
                                .child(num_owned),
                        )
                        .when_some(unit_owned, |d, unit| {
                            d.child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(crate::theme::mono_font())
                                    .text_color(ui.text_muted)
                                    .child(unit),
                            )
                        }),
                )
                .child(mini_progress(ratio, accent, p.border))
        };

        v_flex()
            .id("cloud-metrics-dialog")
            .test_support()
            .gap(px(12.))
            // 实例上下文摘要头卡
            .child(
                h_flex()
                    .id("cloud-metrics-header")
                    .test_support()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(10.))
                    .p(px(12.))
                    .rounded(px(10.))
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .items_center()
                            .gap(px(10.))
                            .child(icon_badge(
                                IconName::Activity,
                                provider_accent(self.instance.provider),
                                34.0,
                            ))
                            .child(
                                v_flex()
                                    .gap(px(3.))
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(ui.text)
                                                    .truncate()
                                                    .child(instance_name),
                                            )
                                            .child(provider_badge(self.instance.provider, cx))
                                            .child(status_pill(status_text, status_tone, true, cx)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_family(crate::theme::mono_font())
                                            .text_color(ui.text_muted)
                                            .truncate()
                                            .child(format!(
                                                "{} · {} · {}",
                                                self.instance.account_name,
                                                self.instance.region,
                                                self.instance.instance_id
                                            )),
                                    ),
                            ),
                    ),
            )
            // 时间窗口分段切换器与刷新栏
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ui.text_secondary)
                                    .child(t!("cloud.metrics.windowLabel")),
                            )
                            .child(segmented_bar(cx).children(METRIC_WINDOWS.iter().map(
                                |(mins, id, key)| {
                                    let active = self.window_minutes == *mins;
                                    let win = *mins;
                                    Button::new(*id)
                                        .xsmall()
                                        .label(t!(*key))
                                        .when(active, |b| b.primary())
                                        .when(!active, |b| b.ghost())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_window(win, cx);
                                        }))
                                },
                            ))),
                    )
                    .child(
                        Button::new("cloud-metrics-refresh")
                            .outline()
                            .xsmall()
                            .icon(Icon::new(IconName::RefreshCw))
                            .label(t!("cloud.metrics.refresh"))
                            .loading(loading)
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh(cx);
                            })),
                    ),
            )
            // 加载中 / 错误反馈横幅
            .when(loading, |d| {
                d.child(
                    banner(
                        Tone::Primary,
                        IconName::Loader,
                        None,
                        t!("common.loading"),
                        cx,
                    )
                    .id("cloud-metrics-loading")
                    .test_support(),
                )
            })
            .when_some(error, |d, err| {
                let err_label = err.clone();
                d.child(
                    banner(Tone::Danger, IconName::CircleAlert, None, err, cx)
                        .id("cloud-metrics-error")
                        .aria_label(err_label)
                        .test_support(),
                )
            })
            // 2x2 核心监控指标卡片
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(ui.text_muted)
                            .child(t!("cloud.metrics.subtitle")),
                    )
                    .child(
                        v_flex()
                            .gap(px(10.))
                            .child(
                                h_flex()
                                    .gap(px(10.))
                                    .child(metric_card(
                                        "cloud-metrics-cpu-avg",
                                        t!("cloud.metrics.cpuAvg"),
                                        cpu_avg_str,
                                        IconName::Activity,
                                        cpu_avg_ratio,
                                        cpu_avg_color,
                                    ))
                                    .child(metric_card(
                                        "cloud-metrics-cpu-max",
                                        t!("cloud.metrics.cpuMax"),
                                        cpu_max_str,
                                        IconName::Zap,
                                        cpu_max_ratio,
                                        cpu_max_color,
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap(px(10.))
                                    .child(metric_card(
                                        "cloud-metrics-net-in",
                                        t!("cloud.metrics.netIn"),
                                        net_in_str,
                                        IconName::Download,
                                        net_in_ratio,
                                        net_in_color,
                                    ))
                                    .child(metric_card(
                                        "cloud-metrics-net-out",
                                        t!("cloud.metrics.netOut"),
                                        net_out_str,
                                        IconName::Upload,
                                        net_out_ratio,
                                        net_out_color,
                                    )),
                            ),
                    ),
            )
            .when(all_datapoints_empty, |d| {
                d.child(
                    banner(
                        Tone::Neutral,
                        IconName::Info,
                        None,
                        t!("cloud.metrics.emptyData"),
                        cx,
                    )
                    .id("cloud-metrics-empty")
                    .test_support(),
                )
            })
            // 采集时间戳与底部带细分隔的关闭按钮栏
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .pt(px(12.))
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .id("cloud-metrics-collected-at")
                            .aria_label(collected_at.clone())
                            .test_support()
                            .items_center()
                            .gap(px(5.))
                            .text_size(px(11.))
                            .font_family(crate::theme::mono_font())
                            .text_color(ui.text_muted)
                            .child(Icon::new(IconName::Clock).size(px(12.)).flex_none())
                            .child(format!(
                                "{}: {}",
                                t!("cloud.metrics.collectedAt"),
                                collected_at
                            )),
                    )
                    .child(
                        Button::new("cloud-metrics-close")
                            .label(t!("common.close"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    }
}
