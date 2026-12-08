//! 云管理「概览」页签视图实现：两层统计态势、账号余额与费用、即将到期与异常账号行动中心。

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::select::Select;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudAccount, CloudInstance};
use ops_i18n::t;

use super::page::{format_billing_amount, CloudPage};
use super::store::{CloudOverviewStats, CloudTab, EnrolledFilter};
use super::ui::{self, Tone};
use super::{days_until_expire_from, format_expire_short, provider_label};

/// 概览统计卡片点击回调类型。
type StatClickHandler = Box<dyn Fn(&mut CloudPage, &mut Window, &mut Context<CloudPage>)>;

impl CloudPage {
    /// 渲染概览页中的「账号余额与费用」区块，严格按 `Capabilities::billing` 门控。
    pub(super) fn render_billing_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let theme_success = cx.theme().success;
        let store = self.store.read(cx);
        let selected_account_id = store.selected_account_id.clone();

        // 计算当前作用域下目标计费账号、不可计费提示厂商与是否完全不支持
        let mut show_account_selector = false;
        let mut unsupported_reason: Option<String> = None;
        let mut partial_unsupported_providers: Vec<String> = Vec::new();
        let target_account: Option<CloudAccount> = if let Some(ref aid) = selected_account_id {
            if let Some(acc) = store.account_for(aid) {
                if acc.provider.capabilities().billing {
                    Some(acc.clone())
                } else {
                    unsupported_reason = Some(t!(
                        "cloud.billing.unsupportedDesc",
                        provider = provider_label(acc.provider)
                    ));
                    None
                }
            } else {
                None
            }
        } else if store.accounts.is_empty() {
            None
        } else {
            let billable: Vec<&CloudAccount> = store.billable_accounts();
            for acc in &store.accounts {
                if !acc.provider.capabilities().billing {
                    let pname = provider_label(acc.provider);
                    if !partial_unsupported_providers.contains(&pname) {
                        partial_unsupported_providers.push(pname);
                    }
                }
            }
            if billable.is_empty() {
                unsupported_reason = Some(t!(
                    "cloud.billing.unsupportedAllDesc",
                    providers = partial_unsupported_providers.join(" / ")
                ));
                None
            } else {
                show_account_selector = true;
                let picked = self
                    .billing_selected_account_id
                    .as_ref()
                    .and_then(|id| billable.iter().find(|a| &a.id == id))
                    .copied()
                    .or_else(|| billable.first().copied());
                picked.cloned()
            }
        };

        let target_summary = target_account
            .as_ref()
            .and_then(|acc| store.billing_summary_for(&acc.id).cloned());
        let target_error = target_account
            .as_ref()
            .and_then(|acc| store.billing_error_for(&acc.id).map(str::to_string));
        let billing_loading = target_account
            .as_ref()
            .is_some_and(|acc| store.is_billing_loading(&acc.id));
        let no_accounts = store.accounts.is_empty();

        let target_account_id = target_account.as_ref().map(|a| a.id.clone());
        let target_subtitle: Option<SharedString> = target_account
            .as_ref()
            .map(|a| SharedString::from(format!("{} · {}", a.name, provider_label(a.provider))));
        let target_provider = target_account.as_ref().map(|a| a.provider);
        let target_account_name = target_account.as_ref().map(|a| a.name.clone());

        let right_controls = h_flex()
            .gap(px(8.))
            .items_center()
            .flex_wrap()
            .when_some(
                target_provider.zip(target_account_name),
                |d, (prov, name)| {
                    d.child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .px(px(8.))
                            .py(px(3.))
                            .rounded_full()
                            .border_1()
                            .border_color(p.border)
                            .bg(p.surface_subtle)
                            .child(ui::provider_badge(prov, cx))
                            .child(
                                div()
                                    .max_w(px(140.))
                                    .truncate()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ui.text_secondary)
                                    .child(name),
                            ),
                    )
                },
            )
            .when(show_account_selector, |d| {
                d.child(
                    div()
                        .id("cloud-billing-account-select")
                        .test_support()
                        .w(px(220.))
                        .child(Select::new(&self.billing_account_select)),
                )
            })
            .when_some(target_account_id, |d, acc_id| {
                d.child(
                    Button::new("cloud-billing-query")
                        .small()
                        .primary()
                        .icon(Icon::new(IconName::RefreshCw))
                        .label(if billing_loading {
                            t!("cloud.billing.querying")
                        } else {
                            t!("cloud.billing.query")
                        })
                        .loading(billing_loading)
                        .disabled(billing_loading)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| {
                                s.load_billing_summary(acc_id.clone(), cx);
                            });
                        })),
                )
            });

        ui::section_card(cx)
            .id("cloud-billing-section")
            .test_support()
            .child(ui::section_header(
                IconName::Wallet,
                ui.primary,
                t!("cloud.billing.sectionTitle"),
                target_subtitle,
                Some(right_controls.into_any_element()),
                cx,
            ))
            // 不支持余额查询门控提示
            .when_some(unsupported_reason, |d, reason| {
                d.child(
                    ui::banner(
                        Tone::Warning,
                        IconName::Info,
                        Some(t!("cloud.billing.unsupportedTitle").into()),
                        reason.clone(),
                        cx,
                    )
                    .id("cloud-billing-unsupported")
                    .aria_label(reason)
                    .test_support(),
                )
            })
            // 错误状态提示
            .when_some(target_error, |d, err| {
                d.child(
                    ui::banner(Tone::Danger, IconName::CircleAlert, None, err.clone(), cx)
                        .id("cloud-billing-error")
                        .aria_label(err)
                        .test_support(),
                )
            })
            // 账单详情卡片：突出可用余额与本月已消费，协调展示币种、更新时间与备注
            .when_some(target_summary, |d, summary| {
                let currency = if summary.currency.trim().is_empty() {
                    "—".to_string()
                } else {
                    summary.currency.trim().to_string()
                };
                let balance_str = format_billing_amount(summary.available_balance);
                let spend_str = format_billing_amount(summary.month_spend);
                let updated_str = if summary.updated_at.trim().is_empty() {
                    "—".to_string()
                } else {
                    summary.updated_at.trim().to_string()
                };
                let note_str = summary.note.trim().to_string();

                let balance_bg = theme_success.opacity(if ui.is_dark { 0.08 } else { 0.05 });
                let spend_bg = ui.primary.opacity(if ui.is_dark { 0.08 } else { 0.04 });

                d.child(
                    v_flex()
                        .gap(px(10.))
                        // 两个主数据卡：可用余额 + 本月已消费
                        .child(
                            h_flex()
                                .gap(px(12.))
                                .flex_wrap()
                                .items_stretch()
                                .child(
                                    ui::subtle_panel(cx)
                                        .id("cloud-billing-balance")
                                        .aria_label(balance_str.clone())
                                        .test_support()
                                        .flex_1()
                                        .min_w(px(220.))
                                        .p(px(14.))
                                        .gap(px(8.))
                                        .border_color(theme_success.opacity(0.32))
                                        .bg(balance_bg)
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(ui.text_secondary)
                                                        .child(t!(
                                                            "cloud.billing.availableBalance"
                                                        )),
                                                )
                                                .child(ui::icon_badge(
                                                    IconName::Coins,
                                                    theme_success,
                                                    26.0,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(24.))
                                                .font_weight(FontWeight::BOLD)
                                                .font_family(crate::theme::mono_font())
                                                .text_color(theme_success)
                                                .child(balance_str),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(ui.text_muted)
                                                .child(t!("cloud.billing.balanceCardHint")),
                                        ),
                                )
                                .child(
                                    ui::subtle_panel(cx)
                                        .id("cloud-billing-spend")
                                        .aria_label(spend_str.clone())
                                        .test_support()
                                        .flex_1()
                                        .min_w(px(220.))
                                        .p(px(14.))
                                        .gap(px(8.))
                                        .border_color(ui.primary.opacity(0.30))
                                        .bg(spend_bg)
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(ui.text_secondary)
                                                        .child(t!("cloud.billing.monthSpend")),
                                                )
                                                .child(ui::icon_badge(
                                                    IconName::Receipt,
                                                    ui.primary,
                                                    26.0,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(24.))
                                                .font_weight(FontWeight::BOLD)
                                                .font_family(crate::theme::mono_font())
                                                .text_color(ui.primary)
                                                .child(spend_str),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(ui.text_muted)
                                                .child(t!("cloud.billing.spendCardHint")),
                                        ),
                                ),
                        )
                        // 协调搭配的辅助信息行：币种 + 更新时间
                        .child(
                            h_flex()
                                .gap(px(10.))
                                .flex_wrap()
                                .items_stretch()
                                .child(
                                    h_flex()
                                        .id("cloud-billing-currency")
                                        .aria_label(currency.clone())
                                        .test_support()
                                        .min_w(px(136.))
                                        .px(px(12.))
                                        .py(px(8.))
                                        .gap(px(8.))
                                        .items_center()
                                        .justify_between()
                                        .rounded(px(10.))
                                        .border_1()
                                        .border_color(p.border)
                                        .bg(p.surface_subtle)
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(ui.text_muted)
                                                .child(t!("cloud.billing.currency")),
                                        )
                                        .child(
                                            div()
                                                .px(px(7.))
                                                .py(px(1.))
                                                .rounded(px(5.))
                                                .border_1()
                                                .border_color(p.border)
                                                .bg(p.surface)
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::BOLD)
                                                .font_family(crate::theme::mono_font())
                                                .text_color(ui.text)
                                                .child(currency),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .id("cloud-billing-updated-at")
                                        .aria_label(updated_str.clone())
                                        .test_support()
                                        .flex_1()
                                        .min_w(px(220.))
                                        .px(px(12.))
                                        .py(px(8.))
                                        .gap(px(8.))
                                        .items_center()
                                        .rounded(px(10.))
                                        .border_1()
                                        .border_color(p.border)
                                        .bg(p.surface_subtle)
                                        .child(
                                            Icon::new(IconName::Clock)
                                                .size(px(13.))
                                                .text_color(ui.text_muted)
                                                .flex_none(),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(ui.text_muted)
                                                .flex_none()
                                                .child(t!("cloud.billing.updatedAt")),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .text_size(px(12.))
                                                .font_family(crate::theme::mono_font())
                                                .text_color(ui.text_secondary)
                                                .truncate()
                                                .child(updated_str),
                                        ),
                                ),
                        )
                        // 清爽账单备注条
                        .when(!note_str.is_empty(), |d| {
                            d.child(
                                h_flex()
                                    .id("cloud-billing-note")
                                    .aria_label(note_str.clone())
                                    .test_support()
                                    .w_full()
                                    .px(px(12.))
                                    .py(px(8.))
                                    .gap(px(8.))
                                    .items_center()
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.surface_subtle)
                                    .child(
                                        Icon::new(IconName::Info)
                                            .size(px(13.))
                                            .text_color(ui.primary)
                                            .flex_none(),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(ui.text_secondary)
                                            .flex_none()
                                            .child(format!("{}:", t!("cloud.billing.note"))),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_size(px(12.))
                                            .text_color(ui.text_secondary)
                                            .child(note_str),
                                    ),
                            )
                        }),
                )
            })
            // 尚未查询过余额时的空态提示（支持账号或未添加任何账号）
            .when(
                target_account.is_some()
                    && store
                        .billing_summary_for(&target_account.as_ref().expect("checked").id)
                        .is_none()
                    && store
                        .billing_error_for(&target_account.as_ref().expect("checked").id)
                        .is_none(),
                |d| {
                    d.child(
                        h_flex()
                            .id("cloud-billing-empty")
                            .test_support()
                            .w_full()
                            .px(px(12.))
                            .py(px(12.))
                            .gap(px(10.))
                            .items_center()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(p.border)
                            .bg(p.surface_subtle)
                            .child(ui::icon_badge(IconName::Wallet, ui.text_muted, 28.0))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_size(px(12.))
                                    .text_color(ui.text_muted)
                                    .child(t!("cloud.billing.emptyHint")),
                            ),
                    )
                },
            )
            .when(no_accounts, |d| {
                d.child(
                    h_flex()
                        .id("cloud-billing-empty")
                        .test_support()
                        .w_full()
                        .px(px(12.))
                        .py(px(12.))
                        .gap(px(10.))
                        .items_center()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface_subtle)
                        .child(ui::icon_badge(IconName::Wallet, ui.text_muted, 28.0))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(px(12.))
                                .text_color(ui.text_muted)
                                .child(t!("cloud.billing.noAccounts")),
                        ),
                )
            })
            // 全部账号视图下存在混合厂商时的补充说明
            .when(
                show_account_selector && !partial_unsupported_providers.is_empty(),
                |d| {
                    d.child(
                        h_flex()
                            .id("cloud-billing-partial-note")
                            .test_support()
                            .w_full()
                            .px(px(10.))
                            .py(px(7.))
                            .gap(px(6.))
                            .items_center()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(p.border)
                            .bg(p.surface_subtle)
                            .child(
                                Icon::new(IconName::Info)
                                    .size(px(13.))
                                    .text_color(ui.text_muted)
                                    .flex_none(),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_size(px(11.))
                                    .text_color(ui.text_muted)
                                    .child(t!(
                                        "cloud.billing.partialUnsupportedHint",
                                        providers = partial_unsupported_providers.join(" / ")
                                    )),
                            ),
                    )
                },
            )
    }

    /// 渲染概览页（两层态势统计矩阵 + 账号余额与费用 + 即将到期与异常账号行动中心）。
    pub(super) fn render_overview(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let _ = window;
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let (theme_success, theme_warning, theme_danger) = {
            let theme = cx.theme();
            (theme.success, theme.warning, theme.danger)
        };
        let store = self.store.read(cx);
        let stats: CloudOverviewStats = store.overview_stats();
        let expiring: Vec<CloudInstance> =
            store.expiring_instances().into_iter().cloned().collect();
        let errors: Vec<CloudAccount> = store.error_accounts().into_iter().cloned().collect();
        let syncing = store.syncing;

        let running_ratio = if stats.total_instances > 0 {
            stats.running_instances as f32 / stats.total_instances as f32
        } else {
            0.0
        };
        let enrolled_count = stats
            .total_instances
            .saturating_sub(stats.unenrolled_instances);
        let enrolled_ratio = if stats.total_instances > 0 {
            enrolled_count as f32 / stats.total_instances as f32
        } else {
            0.0
        };

        v_flex()
            .id("cloud-overview")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .bg(p.canvas)
            .p(px(18.))
            .gap(px(16.))
            // 顶部统计矩阵（两层分明：核心资产态势 4 卡 + 健康与风险关注 3 卡）
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap(px(10.))
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(ui.text)
                                            .child(t!("cloud.overview.assetPosture")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(ui.text_muted)
                                            .child(t!("cloud.overview.healthSubtitle")),
                                    ),
                            ),
                    )
                    // 第一排：核心资产态势（4 卡，一级 elevated section_card）
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .flex_wrap()
                            .items_stretch()
                            .child(self.render_hero_stat_card(
                                "cloud-stat-total",
                                t!("cloud.overview.totalInstances"),
                                stats.total_instances,
                                IconName::Server,
                                ui.primary,
                                ui.text,
                                None,
                                Box::new(|this, window, cx| {
                                    this.clear_filters(window, cx);
                                    this.store.update(cx, |s, cx| {
                                        s.set_active_tab(CloudTab::Instances, cx)
                                    });
                                }),
                                cx,
                            ))
                            .child(self.render_hero_stat_card(
                                "cloud-stat-running",
                                t!("cloud.overview.running"),
                                stats.running_instances,
                                IconName::CircleCheck,
                                theme_success,
                                theme_success,
                                Some((t!("cloud.overview.runningRate"), running_ratio)),
                                Box::new(|this, window, cx| {
                                    this.clear_filters(window, cx);
                                    this.status_select.update(cx, |s, cx| {
                                        s.set_selected_value(&"running".to_string(), window, cx)
                                    });
                                    this.store.update(cx, |s, cx| {
                                        s.set_status_filter(Some("running".into()), cx);
                                        s.set_active_tab(CloudTab::Instances, cx);
                                    });
                                }),
                                cx,
                            ))
                            .child(self.render_hero_stat_card(
                                "cloud-stat-stopped",
                                t!("cloud.overview.stopped"),
                                stats.stopped_instances,
                                IconName::CirclePause,
                                ui.text_secondary,
                                ui.text_secondary,
                                None,
                                Box::new(|this, window, cx| {
                                    this.clear_filters(window, cx);
                                    this.status_select.update(cx, |s, cx| {
                                        s.set_selected_value(&"stopped".to_string(), window, cx)
                                    });
                                    this.store.update(cx, |s, cx| {
                                        s.set_status_filter(Some("stopped".into()), cx);
                                        s.set_active_tab(CloudTab::Instances, cx);
                                    });
                                }),
                                cx,
                            ))
                            .child(self.render_hero_stat_card(
                                "cloud-stat-unenrolled",
                                t!("cloud.overview.unenrolled"),
                                stats.unenrolled_instances,
                                IconName::Unlink,
                                ui.primary,
                                ui.primary,
                                Some((t!("cloud.overview.enrolledRate"), enrolled_ratio)),
                                Box::new(|this, window, cx| {
                                    this.clear_filters(window, cx);
                                    this.enrolled_select.update(cx, |s, cx| {
                                        s.set_selected_value(&"unenrolled".to_string(), window, cx)
                                    });
                                    this.store.update(cx, |s, cx| {
                                        s.set_enrolled_filter(EnrolledFilter::Unenrolled, cx);
                                        s.set_active_tab(CloudTab::Instances, cx);
                                    });
                                }),
                                cx,
                            )),
                    )
                    // 第二排：健康与风险关注（3 卡，内嵌于 subtle_panel 层次槽中）
                    .child(
                        ui::subtle_panel(cx)
                            .p(px(12.))
                            .gap(px(10.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(
                                        Icon::new(IconName::Shield)
                                            .size(px(13.))
                                            .text_color(ui.text_secondary)
                                            .flex_none(),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(ui.text_secondary)
                                            .child(t!("cloud.overview.attentionSection")),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(10.))
                                    .flex_wrap()
                                    .items_stretch()
                                    .child(self.render_risk_stat_card(
                                        "cloud-stat-expiring",
                                        t!("cloud.overview.expiringSoon"),
                                        stats.expiring_soon_instances,
                                        IconName::ClockAlert,
                                        if stats.expiring_soon_instances > 0 {
                                            theme_warning
                                        } else {
                                            ui.text_muted
                                        },
                                        if stats.expiring_soon_instances > 0 {
                                            theme_warning
                                        } else {
                                            ui.text_secondary
                                        },
                                        stats.expiring_soon_instances > 0,
                                        None,
                                        Box::new(|this, window, cx| {
                                            this.clear_filters(window, cx);
                                            this.store.update(cx, |s, cx| {
                                                s.set_expiring_only(true, cx);
                                                s.set_active_tab(CloudTab::Instances, cx);
                                            });
                                        }),
                                        cx,
                                    ))
                                    .child(self.render_risk_stat_card(
                                        "cloud-stat-gone",
                                        t!("cloud.overview.gone"),
                                        stats.gone_instances,
                                        IconName::Unplug,
                                        if stats.gone_instances > 0 {
                                            theme_danger
                                        } else {
                                            ui.text_muted
                                        },
                                        if stats.gone_instances > 0 {
                                            theme_danger
                                        } else {
                                            ui.text_secondary
                                        },
                                        stats.gone_instances > 0,
                                        None,
                                        Box::new(|this, window, cx| {
                                            this.clear_filters(window, cx);
                                            this.status_select.update(cx, |s, cx| {
                                                s.set_selected_value(
                                                    &"gone".to_string(),
                                                    window,
                                                    cx,
                                                )
                                            });
                                            this.store.update(cx, |s, cx| {
                                                s.set_status_filter(Some("gone".into()), cx);
                                                s.set_active_tab(CloudTab::Instances, cx);
                                            });
                                        }),
                                        cx,
                                    ))
                                    .child(self.render_risk_stat_card(
                                        "cloud-stat-error-accounts",
                                        t!("cloud.overview.errorAccounts"),
                                        stats.error_accounts,
                                        if stats.error_accounts > 0 {
                                            IconName::CircleAlert
                                        } else {
                                            IconName::CircleCheck
                                        },
                                        if stats.error_accounts > 0 {
                                            theme_danger
                                        } else {
                                            theme_success
                                        },
                                        if stats.error_accounts > 0 {
                                            theme_danger
                                        } else {
                                            theme_success
                                        },
                                        stats.error_accounts > 0,
                                        Some(if stats.error_accounts > 0 {
                                            (t!("cloud.sidebar.errorStatus"), Tone::Danger)
                                        } else {
                                            (t!("cloud.sidebar.healthyStatus"), Tone::Success)
                                        }),
                                        Box::new(|_, _, _| {}),
                                        cx,
                                    )),
                            ),
                    ),
            )
            // 账号余额与月度费用区块
            .child(self.render_billing_section(cx))
            // 底部双栏行动中心：即将到期实例 + 同步异常账号
            .child(
                h_flex()
                    .gap(px(14.))
                    .items_stretch()
                    .child(self.render_expiring_card(expiring, cx))
                    .child(self.render_error_accounts_card(errors, syncing, cx)),
            )
    }

    /// 渲染第一排核心资产态势 KPI 卡片（带图标徽章、大号等宽数字与可选比例进度条）。
    #[allow(clippy::too_many_arguments)]
    fn render_hero_stat_card(
        &self,
        id: &'static str,
        title: String,
        value: usize,
        icon: IconName,
        badge_accent: Hsla,
        value_color: Hsla,
        progress: Option<(String, f32)>,
        on_click: StatClickHandler,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);

        ui::section_card(cx)
            .id(id)
            .test_support()
            .min_w(px(180.))
            .flex_1()
            .justify_between()
            .cursor_pointer()
            .hover(move |d| d.border_color(badge_accent.opacity(0.65)))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
            }))
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ui.text_secondary)
                                    .truncate()
                                    .child(title),
                            )
                            .child(ui::icon_badge(icon, badge_accent, 30.0)),
                    )
                    .child(
                        div()
                            .text_size(px(28.))
                            .font_weight(FontWeight::BOLD)
                            .font_family(crate::theme::mono_font())
                            .text_color(value_color)
                            .child(value.to_string()),
                    ),
            )
            .when_some(progress, |d, (label, ratio)| {
                let clamped = if ratio.is_finite() {
                    ratio.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                d.child(
                    v_flex()
                        .gap(px(4.))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(ui.text_muted)
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .font_family(crate::theme::mono_font())
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(badge_accent)
                                        .child(format!("{:.0}%", clamped * 100.0)),
                                ),
                        )
                        .child(ui::mini_progress(clamped, badge_accent, p.surface_subtle)),
                )
            })
    }

    /// 渲染第二排健康与风险关注卡片（支持有风险时柔和语义着色）。
    #[allow(clippy::too_many_arguments)]
    fn render_risk_stat_card(
        &self,
        id: &'static str,
        title: String,
        value: usize,
        icon: IconName,
        accent: Hsla,
        value_color: Hsla,
        alert_active: bool,
        badge: Option<(String, Tone)>,
        on_click: StatClickHandler,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let card_bg = if alert_active {
            accent.opacity(if ui.is_dark { 0.11 } else { 0.06 })
        } else {
            p.surface
        };
        let card_border = if alert_active {
            accent.opacity(0.36)
        } else {
            p.border
        };

        h_flex()
            .id(id)
            .test_support()
            .min_w(px(200.))
            .flex_1()
            .px(px(12.))
            .py(px(11.))
            .gap(px(10.))
            .items_center()
            .justify_between()
            .rounded(px(10.))
            .border_1()
            .border_color(card_border)
            .bg(card_bg)
            .cursor_pointer()
            .hover(move |d| d.border_color(accent.opacity(0.70)))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
            }))
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_center()
                    .min_w_0()
                    .flex_1()
                    .child(ui::icon_badge(icon, accent, 32.0))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ui.text_secondary)
                                    .truncate()
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(22.))
                                    .font_weight(FontWeight::BOLD)
                                    .font_family(crate::theme::mono_font())
                                    .text_color(value_color)
                                    .child(value.to_string()),
                            ),
                    ),
            )
            .when_some(badge, |d, (text, tone)| {
                d.child(ui::status_pill(text, tone, true, cx))
            })
    }

    /// 渲染左下栏「即将到期实例」行动中心卡片。
    fn render_expiring_card(
        &self,
        expiring: Vec<CloudInstance>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let theme_warning = cx.theme().warning;
        let expiring_count = expiring.len();

        ui::section_card(cx)
            .id("cloud-overview-expiring")
            .test_support()
            .flex_1()
            .min_w_0()
            .child(ui::section_header(
                IconName::ClockAlert,
                theme_warning,
                t!("cloud.overview.expiringSection"),
                None,
                Some(
                    ui::status_pill(
                        expiring_count.to_string(),
                        if expiring_count == 0 {
                            Tone::Neutral
                        } else {
                            Tone::Warning
                        },
                        false,
                        cx,
                    )
                    .into_any_element(),
                ),
                cx,
            ))
            .when(expiring.is_empty(), |d| {
                d.child(ui::empty_state(
                    IconName::ClockAlert,
                    t!("cloud.overview.noExpiring"),
                    Some(t!("cloud.overview.noExpiringDesc").into()),
                    cx,
                ))
            })
            .children(expiring.into_iter().take(12).map(|inst| {
                let title = if inst.name.trim().is_empty() {
                    inst.instance_id.clone()
                } else {
                    inst.name.clone()
                };
                let exp_short = format_expire_short(&inst.expire_at);
                let days = days_until_expire_from(&inst.expire_at, chrono::Utc::now());
                let badge_text = match days {
                    Some(d) if d < 0 => t!("cloud.expire.expired"),
                    Some(d) => t!("cloud.expire.daysLeft", days = d),
                    None => exp_short.clone(),
                };
                let target_tab = if inst.kind.is_lightweight() {
                    CloudTab::Lightweight
                } else {
                    CloudTab::Instances
                };

                h_flex()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface_subtle)
                    .hover(|d| d.bg(p.hover).border_color(p.border_strong))
                    .justify_between()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap(px(3.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .min_w_0()
                                    .child(ui::provider_badge(inst.provider, cx))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(ui.text)
                                            .truncate()
                                            .child(title),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(ui.text_muted)
                                    .truncate()
                                    .child(format!(
                                        "{} · {} · {}",
                                        inst.account_name, inst.region, exp_short
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .flex_none()
                            .child(ui::status_pill(badge_text, Tone::Danger, true, cx))
                            .child(
                                Button::new(ElementId::Name(
                                    format!(
                                        "exp-jump-{}-{}-{}",
                                        inst.account_id, inst.region, inst.instance_id
                                    )
                                    .into(),
                                ))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(IconName::ChevronRight))
                                .label(t!("cloud.overview.view"))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.clear_filters(window, cx);
                                        this.store.update(cx, |s, cx| {
                                            s.set_expiring_only(true, cx);
                                            s.set_active_tab(target_tab, cx);
                                        });
                                    },
                                )),
                            ),
                    )
            }))
    }

    /// 渲染右下栏「同步异常账号」行动中心卡片。
    fn render_error_accounts_card(
        &self,
        errors: Vec<CloudAccount>,
        syncing: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let (theme_success, theme_danger) = {
            let theme = cx.theme();
            (theme.success, theme.danger)
        };
        let error_count = errors.len();

        ui::section_card(cx)
            .id("cloud-overview-errors")
            .test_support()
            .flex_1()
            .min_w_0()
            .child(ui::section_header(
                IconName::CircleAlert,
                if error_count == 0 {
                    theme_success
                } else {
                    theme_danger
                },
                t!("cloud.overview.errorAccountsSection"),
                None,
                Some(
                    ui::status_pill(
                        error_count.to_string(),
                        if error_count == 0 {
                            Tone::Success
                        } else {
                            Tone::Danger
                        },
                        false,
                        cx,
                    )
                    .into_any_element(),
                ),
                cx,
            ))
            .when(errors.is_empty(), |d| {
                d.child(ui::empty_state(
                    IconName::CircleCheck,
                    t!("cloud.overview.noErrors"),
                    Some(t!("cloud.overview.noErrorsDesc").into()),
                    cx,
                ))
            })
            .children(errors.into_iter().map(|acc| {
                let err_text = acc.last_sync_error.clone().unwrap_or_default();
                let acc_id = acc.id.clone();
                let acc_edit = acc.clone();

                v_flex()
                    .p(px(10.))
                    .gap(px(8.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme_danger.opacity(0.32))
                    .bg(theme_danger.opacity(if ui.is_dark { 0.08 } else { 0.04 }))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .min_w_0()
                                    .flex_1()
                                    .child(ui::provider_badge(acc.provider, cx))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(ui.text)
                                            .truncate()
                                            .child(acc.name.clone()),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .flex_none()
                                    .child(
                                        Button::new(ElementId::Name(
                                            format!("err-sync-{}", acc.id).into(),
                                        ))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(IconName::RefreshCw))
                                        .label(t!("cloud.overview.retrySync"))
                                        .disabled(!acc.enabled || syncing)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.sync_scope(Some(acc_id.clone()), window, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(ElementId::Name(
                                            format!("err-edit-{}", acc.id).into(),
                                        ))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(IconName::SquarePen))
                                        .label(t!("common.edit"))
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.open_edit_account(
                                                    acc_edit.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .px(px(9.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme_danger.opacity(0.28))
                            .bg(p.surface)
                            .items_start()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(13.))
                                    .text_color(theme_danger)
                                    .mt(px(1.))
                                    .flex_none(),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_size(px(11.))
                                    .text_color(theme_danger)
                                    .child(err_text),
                            ),
                    )
            }))
    }
}
