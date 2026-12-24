//! 云管理「云盘/快照」页签视图实现：实例挂载云盘列表与快照进度展示。

use crate::scale::px;
use crate::widgets::form::mix;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::select::Select;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudDisk, CloudInstance, CloudSnapshot, ProviderKind};
use ops_i18n::t;

use super::metrics_dialog::MetricsDialog;
use super::page::CloudPage;
use super::provider_label;
use super::ui::{self, Tone};

/// 渲染顶部上下文栏右侧的只读保护警示胶囊。
fn readonly_protection_pill(cx: &App) -> Div {
    let ui_colors = crate::theme::ui(cx);
    let warning = cx.theme().warning;
    let fg = if ui_colors.is_dark {
        mix(warning, gpui_kit::white(), 0.28)
    } else {
        rgb(0xad6800).into()
    };
    h_flex()
        .ml_auto()
        .min_w_0()
        .gap(px(6.))
        .px(px(10.))
        .py(px(4.))
        .rounded_full()
        .border_1()
        .border_color(warning.opacity(if ui_colors.is_dark { 0.36 } else { 0.30 }))
        .bg(warning.opacity(if ui_colors.is_dark { 0.16 } else { 0.12 }))
        .items_center()
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(Icon::new(IconName::ShieldAlert).size_3p5().flex_none())
        .child(
            div()
                .min_w_0()
                .truncate()
                .child(t!("cloud.action.readOnlyDisabledTip")),
        )
}

/// 将云盘挂载状态映射为语义色调。
fn disk_status_tone(status: &str) -> Tone {
    match status.trim().to_ascii_lowercase().as_str() {
        "in_use" | "in-use" | "attached" => Tone::Success,
        "available" => Tone::Primary,
        "creating" | "attaching" | "detaching" | "reiniting" => Tone::Warning,
        "error" | "deleting" => Tone::Danger,
        _ => Tone::Neutral,
    }
}

/// 将快照状态映射为语义色调。
fn snapshot_status_tone(status: &str) -> Tone {
    match status.trim().to_ascii_lowercase().as_str() {
        "accomplished" | "normal" | "completed" | "available" => Tone::Success,
        "failed" | "error" => Tone::Danger,
        _ => Tone::Warning,
    }
}

/// 解析快照进度字符串（如 `"100%"`、`"45.5%"`、`"80"`）为 `0.0..=1.0` 比例。
fn parse_progress_ratio(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let num_str = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
    let val = num_str.parse::<f32>().ok()?;
    if !val.is_finite() {
        return None;
    }
    Some((val / 100.0).clamp(0.0, 1.0))
}

impl CloudPage {
    /// 渲染「云盘/快照」页签：选中实例云盘列表（每块支持打快照）与快照列表/进度展示。
    pub(super) fn render_storage(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ui::palette(cx);
        let (target_inst, is_ro, loading, storage_error, disks, snapshots, selected_account_id): (
            Option<CloudInstance>,
            bool,
            bool,
            Option<String>,
            Vec<CloudDisk>,
            Vec<CloudSnapshot>,
            Option<String>,
        ) = {
            let s = self.store.read(cx);
            (
                s.current_target_instance().cloned(),
                s.is_target_read_only(),
                s.storage_loading,
                s.storage_error.clone(),
                s.disks.clone(),
                s.snapshots.clone(),
                s.selected_account_id.clone(),
            )
        };
        let effective_provider = self.effective_target_provider(
            target_inst.as_ref(),
            selected_account_id.as_deref(),
            cx,
        );
        let unsupported_snap_provider = effective_provider.filter(|p| {
            target_inst
                .as_ref()
                .map(|i| !p.capabilities_for_kind(i.kind).snapshots)
                .unwrap_or_else(|| !p.capabilities().snapshots)
        });
        let supports_snapshots = unsupported_snap_provider.is_none();

        v_flex()
            .id("cloud-storage")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .bg(palette.canvas)
            .p(px(16.))
            .gap(px(14.))
            // 顶部目标实例上下文栏
            .child(self.render_storage_context_bar(
                target_inst.as_ref(),
                is_ro,
                loading,
                supports_snapshots,
                cx,
            ))
            // 不支持快照能力提示横幅
            .when_some(unsupported_snap_provider, |d, prov| {
                d.child(
                    ui::banner(
                        Tone::Warning,
                        IconName::TriangleAlert,
                        Some(t!("cloud.capability.snapshotsUnsupportedBadge").into()),
                        t!(
                            "cloud.capability.snapshotsUnsupportedDesc",
                            provider = provider_label(prov)
                        ),
                        cx,
                    )
                    .id("cloud-storage-snapshots-unsupported")
                    .test_support(),
                )
            })
            // 存储加载错误信息横幅
            .when_some(storage_error, |d, err| {
                d.child(ui::banner(
                    Tone::Danger,
                    IconName::CircleAlert,
                    None,
                    err,
                    cx,
                ))
            })
            // 关联云盘列表区块
            .child(self.render_disks_section(
                target_inst.as_ref(),
                is_ro,
                supports_snapshots,
                disks,
                cx,
            ))
            // 区域快照列表区块
            .child(self.render_snapshots_section(unsupported_snap_provider, snapshots, cx))
    }

    /// 渲染云盘/快照页签顶部目标实例上下文栏（与安全组页保持一致的规范与视觉层级）。
    fn render_storage_context_bar(
        &self,
        target_inst: Option<&CloudInstance>,
        is_ro: bool,
        loading: bool,
        supports_snapshots: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let ui_colors = crate::theme::ui(cx);
        let inst_metrics_target = target_inst
            .filter(|i| i.provider.capabilities_for_kind(i.kind).metrics)
            .cloned();

        ui::section_card(cx).p(px(12.)).child(
            h_flex()
                .w_full()
                .gap(px(10.))
                .items_center()
                .flex_wrap()
                .child(ui::icon_badge(IconName::HardDrive, ui_colors.primary, 30.0))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ui_colors.text_secondary)
                        .child(t!("cloud.sg.selectInstance")),
                )
                .child(
                    div()
                        .id("cloud-storage-instance-select")
                        .test_support()
                        .w(px(280.))
                        .child(Select::new(&self.storage_instance_select)),
                )
                .when_some(target_inst, |d, inst| {
                    let ip_opt = inst.effective_ip(false).map(str::to_string);
                    d.child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(ui::provider_badge(inst.provider, cx))
                            .child(
                                ui::status_pill(inst.region.clone(), Tone::Neutral, false, cx)
                                    .font_family(crate::theme::mono_font()),
                            )
                            .when_some(ip_opt, |d, ip| {
                                d.child(
                                    ui::status_pill(ip, Tone::Primary, false, cx)
                                        .font_family(crate::theme::mono_font()),
                                )
                            }),
                    )
                })
                .child(
                    Button::new("cloud-storage-refresh")
                        .small()
                        .icon(Icon::new(IconName::RefreshCw))
                        .label(t!("cloud.storage.refresh"))
                        .loading(loading)
                        .disabled(target_inst.is_none() || loading || !supports_snapshots)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| s.load_storage(cx));
                        })),
                )
                .when_some(inst_metrics_target, |d, inst_metrics| {
                    d.child(
                        Button::new("cloud-storage-metrics")
                            .small()
                            .icon(Icon::new(IconName::Activity))
                            .label(t!("cloud.metrics.action"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                MetricsDialog::open(
                                    this.store.clone(),
                                    inst_metrics.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    )
                })
                .when(is_ro, |d| d.child(readonly_protection_pill(cx))),
        )
    }

    /// 渲染「关联云盘」区块（含总容量汇总标签、云盘明细行与打快照操作）。
    fn render_disks_section(
        &self,
        target_inst: Option<&CloudInstance>,
        is_ro: bool,
        supports_snapshots: bool,
        disks: Vec<CloudDisk>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = ui::palette(cx);
        let ui_colors = crate::theme::ui(cx);
        let ro_tip = is_ro.then(|| t!("cloud.action.readOnlyDisabledTip"));
        let disk_count = disks.len();
        let total_gb: u64 = disks.iter().map(|d| d.size_gb).sum();
        let summary_pill = ui::status_pill(
            t!(
                "cloud.storage.disksSummary",
                count = disk_count,
                gb = total_gb
            ),
            if disk_count > 0 {
                Tone::Primary
            } else {
                Tone::Neutral
            },
            false,
            cx,
        );

        ui::section_card(cx)
            .id("cloud-disks-section")
            .test_support()
            .p(px(0.))
            .gap(px(0.))
            .overflow_hidden()
            .child(
                ui::section_header(
                    IconName::HardDrive,
                    ui_colors.primary,
                    t!("cloud.storage.disksTitle"),
                    Some(t!("cloud.storage.subtitle").into()),
                    Some(summary_pill.into_any_element()),
                    cx,
                )
                .px(px(14.))
                .py(px(12.))
                .border_b_1()
                .border_color(palette.border),
            )
            .child(
                ui::table_header_row(cx)
                    .child(div().w(px(160.)).child(t!("cloud.storage.diskId")))
                    .child(div().w(px(170.)).child(t!("cloud.storage.diskName")))
                    .child(div().w(px(150.)).child(t!("cloud.storage.category")))
                    .child(div().w(px(85.)).child(t!("cloud.storage.diskSize")))
                    .child(div().w(px(175.)).child(t!("cloud.storage.status")))
                    .child(div().flex_1().text_right().child(t!("cloud.table.actions"))),
            )
            .when(disks.is_empty(), |d| {
                d.child(
                    ui::empty_state(
                        IconName::HardDrive,
                        t!("cloud.storage.disksEmpty"),
                        None,
                        cx,
                    )
                    .id("cloud-disks-empty")
                    .test_support(),
                )
            })
            .children(disks.into_iter().enumerate().map(|(idx, disk)| {
                let is_system = disk.disk_type.eq_ignore_ascii_case("system");
                let type_label = if is_system {
                    t!("cloud.storage.diskTypeSystem")
                } else {
                    t!("cloud.storage.diskTypeData")
                };
                let type_tone = if is_system {
                    Tone::Primary
                } else {
                    Tone::Neutral
                };
                let zone_label = if disk.zone.trim().is_empty() {
                    disk.region.as_str()
                } else {
                    disk.zone.as_str()
                };
                let status_text = if disk.status.trim().is_empty() {
                    "—".to_string()
                } else {
                    disk.status.clone()
                };
                let disk_for_btn = disk.clone();
                let inst_for_btn = target_inst.cloned();
                let hover_bg = palette.hover;
                let is_last = idx + 1 == disk_count;

                h_flex()
                    .id(("cloud-disk-row", idx))
                    .test_support()
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(10.))
                    .items_center()
                    .when(!is_last, |d| d.border_b_1().border_color(palette.border))
                    .hover(move |d| d.bg(hover_bg))
                    .child(
                        div()
                            .w(px(160.))
                            .text_size(px(11.))
                            .font_family(crate::theme::mono_font())
                            .text_color(ui_colors.text)
                            .truncate()
                            .child(disk.disk_id.clone()),
                    )
                    .child(
                        h_flex()
                            .w(px(170.))
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ui_colors.text)
                                    .child(if disk.name.trim().is_empty() {
                                        "—".to_string()
                                    } else {
                                        disk.name.clone()
                                    }),
                            )
                            .when(disk.encrypted, |d| {
                                d.child(ui::status_pill(
                                    t!("cloud.storage.encrypted"),
                                    Tone::Success,
                                    false,
                                    cx,
                                ))
                            }),
                    )
                    .child(
                        h_flex()
                            .w(px(150.))
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(ui::status_pill(type_label, type_tone, false, cx))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(ui_colors.text_muted)
                                    .child(disk.category.clone()),
                            ),
                    )
                    .child(
                        div()
                            .w(px(85.))
                            .text_size(px(12.))
                            .font_family(crate::theme::mono_font())
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui_colors.text)
                            .child(format!("{} GiB", disk.size_gb)),
                    )
                    .child(
                        h_flex()
                            .w(px(175.))
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(ui::status_pill(
                                status_text,
                                disk_status_tone(&disk.status),
                                true,
                                cx,
                            ))
                            .when(!zone_label.trim().is_empty(), |d| {
                                d.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(ui_colors.text_muted)
                                        .child(zone_label.to_string()),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .justify_end()
                            .child(if supports_snapshots {
                                Button::new(("cloud-disk-snapshot", idx))
                                    .small()
                                    .icon(Icon::new(IconName::Camera))
                                    .label(t!("cloud.storage.takeSnapshot"))
                                    .disabled(is_ro || inst_for_btn.is_none())
                                    .when_some(ro_tip.clone(), |b, tip| b.tooltip(tip))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(ref inst) = inst_for_btn {
                                            this.open_disk_snapshot_dialog(
                                                inst,
                                                disk_for_btn.clone(),
                                                window,
                                                cx,
                                            );
                                        }
                                    }))
                                    .into_any_element()
                            } else {
                                ui::status_pill(
                                    t!("cloud.capability.snapshotsUnsupportedBadge"),
                                    Tone::Warning,
                                    false,
                                    cx,
                                )
                                .into_any_element()
                            }),
                    )
            }))
    }

    /// 渲染「区域快照」区块（含本地化表头与可视化迷你进度条）。
    fn render_snapshots_section(
        &self,
        unsupported_snap_provider: Option<ProviderKind>,
        snapshots: Vec<CloudSnapshot>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = ui::palette(cx);
        let ui_colors = crate::theme::ui(cx);
        let theme = cx.theme().clone();
        let snap_count = snapshots.len();
        let count_pill = ui::status_pill(
            t!("cloud.storage.snapshotsCount", count = snap_count),
            if snap_count > 0 {
                Tone::Primary
            } else {
                Tone::Neutral
            },
            false,
            cx,
        );

        ui::section_card(cx)
            .id("cloud-snapshots-section")
            .test_support()
            .p(px(0.))
            .gap(px(0.))
            .overflow_hidden()
            .child(
                ui::section_header(
                    IconName::Camera,
                    ui_colors.primary,
                    t!("cloud.storage.snapshotsTitle"),
                    None,
                    Some(count_pill.into_any_element()),
                    cx,
                )
                .px(px(14.))
                .py(px(12.))
                .border_b_1()
                .border_color(palette.border),
            )
            .child(
                ui::table_header_row(cx)
                    .child(div().w(px(160.)).child(t!("cloud.storage.snapshotId")))
                    .child(div().w(px(150.)).child(t!("cloud.storage.snapshotName")))
                    .child(div().w(px(150.)).child(t!("cloud.storage.diskId")))
                    .child(div().w(px(75.)).child(t!("cloud.storage.diskSize")))
                    .child(div().w(px(120.)).child(t!("cloud.storage.status")))
                    .child(div().w(px(130.)).child(t!("cloud.storage.progress")))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(t!("cloud.storage.createdAt")),
                    ),
            )
            .when(snapshots.is_empty(), |d| {
                let empty_msg = match unsupported_snap_provider {
                    Some(prov) => t!(
                        "cloud.capability.snapshotsUnsupportedDesc",
                        provider = provider_label(prov)
                    ),
                    None => t!("cloud.storage.snapshotsEmpty"),
                };
                d.child(
                    ui::empty_state(IconName::Camera, empty_msg, None, cx)
                        .id("cloud-snapshots-empty")
                        .test_support(),
                )
            })
            .children(snapshots.into_iter().enumerate().map(|(idx, snap)| {
                let status_tone = snapshot_status_tone(&snap.status);
                let status_text = if snap.status.trim().is_empty() {
                    "—".to_string()
                } else {
                    snap.status.clone()
                };
                let hover_bg = palette.hover;
                let progress_ratio = parse_progress_ratio(&snap.progress);
                let track_color = if ui_colors.is_dark {
                    gpui_kit::white().opacity(0.12)
                } else {
                    ui_colors.border
                };

                let progress_cell = match progress_ratio {
                    Some(ratio) => {
                        let bar_color = if status_tone == Tone::Danger {
                            theme.danger
                        } else if ratio >= 1.0 - f32::EPSILON || status_tone == Tone::Success {
                            theme.success
                        } else {
                            ui_colors.primary
                        };
                        h_flex()
                            .w(px(130.))
                            .gap(px(8.))
                            .items_center()
                            .child(div().flex_1().min_w(px(48.)).child(ui::mini_progress(
                                ratio,
                                bar_color,
                                track_color,
                            )))
                            .child(
                                div()
                                    .w(px(42.))
                                    .text_right()
                                    .text_size(px(11.))
                                    .font_family(crate::theme::mono_font())
                                    .text_color(ui_colors.text_secondary)
                                    .child(snap.progress.trim().to_string()),
                            )
                            .into_any_element()
                    }
                    None => div()
                        .w(px(130.))
                        .text_size(px(11.))
                        .font_family(crate::theme::mono_font())
                        .text_color(ui_colors.text_muted)
                        .child(if snap.progress.trim().is_empty() {
                            "—".to_string()
                        } else {
                            snap.progress.trim().to_string()
                        })
                        .into_any_element(),
                };

                h_flex()
                    .id(("cloud-snapshot-row", idx))
                    .test_support()
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(10.))
                    .items_center()
                    .when(idx + 1 < snap_count, |d| {
                        d.border_b_1().border_color(palette.border)
                    })
                    .hover(move |d| d.bg(hover_bg))
                    .child(
                        div()
                            .w(px(160.))
                            .text_size(px(11.))
                            .font_family(crate::theme::mono_font())
                            .text_color(ui_colors.text)
                            .truncate()
                            .child(snap.snapshot_id),
                    )
                    .child(
                        div()
                            .w(px(150.))
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ui_colors.text)
                            .truncate()
                            .child(if snap.name.trim().is_empty() {
                                "—".to_string()
                            } else {
                                snap.name
                            }),
                    )
                    .child(
                        div()
                            .w(px(150.))
                            .text_size(px(11.))
                            .font_family(crate::theme::mono_font())
                            .text_color(ui_colors.text_muted)
                            .truncate()
                            .child(snap.disk_id),
                    )
                    .child(
                        div()
                            .w(px(75.))
                            .text_size(px(12.))
                            .font_family(crate::theme::mono_font())
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui_colors.text)
                            .child(format!("{} GiB", snap.size_gb)),
                    )
                    .child(h_flex().w(px(120.)).items_center().child(ui::status_pill(
                        status_text,
                        status_tone,
                        true,
                        cx,
                    )))
                    .child(progress_cell)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .font_family(crate::theme::mono_font())
                            .text_color(ui_colors.text_muted)
                            .truncate()
                            .child(snap.created_at),
                    )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn parses_snapshot_progress_percentages() {
        assert_eq!(parse_progress_ratio("100%"), Some(1.0));
        assert_eq!(parse_progress_ratio(" 0% "), Some(0.0));
        assert!((parse_progress_ratio("45.5%").unwrap() - 0.455).abs() < 1e-5);
        assert_eq!(parse_progress_ratio("150%"), Some(1.0));
        assert_eq!(parse_progress_ratio("-10%"), Some(0.0));
        assert_eq!(parse_progress_ratio("75"), Some(0.75));
        assert_eq!(parse_progress_ratio(""), None);
        assert_eq!(parse_progress_ratio("N/A"), None);
    }

    #[::core::prelude::v1::test]
    fn maps_disk_and_snapshot_status_tones() {
        assert_eq!(disk_status_tone("In_use"), Tone::Success);
        assert_eq!(disk_status_tone("available"), Tone::Primary);
        assert_eq!(disk_status_tone("Creating"), Tone::Warning);
        assert_eq!(disk_status_tone("Error"), Tone::Danger);

        assert_eq!(snapshot_status_tone("accomplished"), Tone::Success);
        assert_eq!(snapshot_status_tone("NORMAL"), Tone::Success);
        assert_eq!(snapshot_status_tone("failed"), Tone::Danger);
        assert_eq!(snapshot_status_tone("progressing"), Tone::Warning);
    }
}
