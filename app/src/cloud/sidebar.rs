//! 云管理左侧账号导航栏与顶部页签栏视图实现。

use std::collections::BTreeMap;

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudAccount, ProviderKind};
use ops_i18n::t;

use super::page::CloudPage;
use super::store::{CloudTab, InstanceGroup};
use super::ui::{self, Tone};
use super::{env_label, is_prod_env, provider_label, provider_region_group_label};

impl CloudPage {
    /// 渲染左侧云账号导航栏（固定 256px 宽度，按云厂商分组并保持全局稳定索引）。
    pub(super) fn render_account_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let store = self.store.read(cx);
        let total_accounts = store.accounts.len();
        let total_active = store.instances.iter().filter(|i| !i.gone).count();
        let selected_id = store.selected_account_id.clone();
        let syncing = store.syncing;

        let mut account_counts: BTreeMap<String, usize> = BTreeMap::new();
        for inst in &store.instances {
            if !inst.gone {
                *account_counts.entry(inst.account_id.clone()).or_insert(0) += 1;
            }
        }

        // 严格按 ProviderKind::ALL 顺序分组，保证全局索引 ix 与测试定位一致
        let mut grouped: Vec<(ProviderKind, Vec<(usize, CloudAccount)>)> = Vec::new();
        let mut global_idx = 0usize;
        for provider in ProviderKind::ALL {
            let items: Vec<(usize, CloudAccount)> = store
                .accounts
                .iter()
                .filter(|a| a.provider == provider)
                .cloned()
                .map(|a| {
                    let ix = global_idx;
                    global_idx += 1;
                    (ix, a)
                })
                .collect();
            if !items.is_empty() {
                grouped.push((provider, items));
            }
        }

        v_flex()
            .id("cloud-account-sidebar")
            .test_support()
            .w(px(256.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(p.border)
            .bg(ui.sidebar)
            .child(self.render_sidebar_header(total_accounts, cx))
            .child(
                v_flex()
                    .id("cloud-account-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(10.))
                    .gap(px(8.))
                    .child(self.render_all_accounts_card(
                        selected_id.is_none(),
                        total_accounts,
                        total_active,
                        cx,
                    ))
                    .when(grouped.is_empty(), |d| {
                        d.child(
                            v_flex()
                                .id("cloud-accounts-empty")
                                .test_support()
                                .mt(px(8.))
                                .p(px(14.))
                                .gap(px(10.))
                                .items_center()
                                .rounded(px(12.))
                                .border_1()
                                .border_color(p.border)
                                .bg(p.surface)
                                .shadow(p.card_shadow)
                                .child(ui::icon_badge(IconName::Cloud, ui.primary, 36.0))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(ui.text_muted)
                                        .text_center()
                                        .child(t!("cloud.sidebar.emptyHint")),
                                ),
                        )
                    })
                    .children(grouped.into_iter().map(|(provider, items)| {
                        let provider_accent = ui::provider_accent(provider);
                        v_flex()
                            .gap(px(6.))
                            .mt(px(4.))
                            .child(
                                // 克制清晰的云厂商分组头：厂商色点 + 厂商名称 + 国内/海外微胶囊
                                h_flex()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .justify_between()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        h_flex()
                                            .gap(px(6.))
                                            .items_center()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .size(px(6.))
                                                    .rounded_full()
                                                    .bg(provider_accent)
                                                    .flex_none(),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(ui.text_secondary)
                                                    .truncate()
                                                    .child(provider_label(provider)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(p.border)
                                            .bg(p.surface_subtle)
                                            .text_size(px(10.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(ui.text_muted)
                                            .child(provider_region_group_label(provider)),
                                    ),
                            )
                            .children(items.into_iter().map(|(ix, acc)| {
                                let is_selected = selected_id.as_deref() == Some(acc.id.as_str());
                                let inst_count = account_counts.get(&acc.id).copied().unwrap_or(0);
                                self.render_account_card(
                                    ix,
                                    acc,
                                    inst_count,
                                    is_selected,
                                    syncing,
                                    cx,
                                )
                            }))
                    })),
            )
    }

    /// 渲染侧栏顶部标题行（标题 + 账号数胶囊 + 添加按钮）。
    fn render_sidebar_header(
        &self,
        total_accounts: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);

        h_flex()
            .flex_none()
            .px(px(12.))
            .py(px(10.))
            .justify_between()
            .items_center()
            .gap(px(8.))
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui.text)
                            .truncate()
                            .child(t!("cloud.sidebar.accountsTitle")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(7.))
                            .py(px(1.))
                            .rounded_full()
                            .border_1()
                            .border_color(p.border)
                            .bg(p.surface_subtle)
                            .text_size(px(10.))
                            .font_family(crate::theme::mono_font())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ui.text_secondary)
                            .child(total_accounts.to_string()),
                    ),
            )
            .child(
                Button::new("cloud-add-account")
                    .primary()
                    .xsmall()
                    .icon(Icon::new(IconName::Plus))
                    .label(t!("cloud.sidebar.addAccount"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_add_account(window, cx);
                    })),
            )
    }

    /// 渲染「全部账号」聚合高亮导航卡片。
    fn render_all_accounts_card(
        &self,
        active: bool,
        total_accounts: usize,
        total_active: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let active_bg = ui.primary.opacity(if ui.is_dark { 0.16 } else { 0.10 });
        let count_summary = t!(
            "cloud.sidebar.accountsCount",
            accounts = total_accounts,
            instances = total_active
        );

        h_flex()
            .id("cloud-account-all")
            .test_support()
            .relative()
            .overflow_hidden()
            .px(px(10.))
            .py(px(9.))
            .gap(px(9.))
            .rounded(px(10.))
            .cursor_pointer()
            .items_center()
            .justify_between()
            .border_1()
            .border_color(if active {
                ui.primary.opacity(0.48)
            } else {
                p.border
            })
            .bg(if active { active_bg } else { p.surface })
            .when(!active, |d| {
                d.hover(|d| d.bg(p.hover).border_color(p.border_strong))
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.store.update(cx, |s, cx| s.select_account(None, cx));
            }))
            .child(
                h_flex()
                    .gap(px(9.))
                    .items_center()
                    .min_w_0()
                    .flex_1()
                    .child(ui::icon_badge(
                        IconName::Cloud,
                        if active {
                            ui.primary
                        } else {
                            ui.text_secondary
                        },
                        28.0,
                    ))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(if active { ui.primary } else { ui.text })
                                    .truncate()
                                    .child(t!("cloud.sidebar.allAccounts")),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(if active {
                                        ui.primary.opacity(0.85)
                                    } else {
                                        ui.text_muted
                                    })
                                    .truncate()
                                    .child(count_summary),
                            ),
                    ),
            )
            .child(ui::status_pill(
                total_active.to_string(),
                if active { Tone::Primary } else { Tone::Neutral },
                false,
                cx,
            ))
    }

    /// 渲染单个云账号卡片，保留状态圆点、语义标签、同步摘要及防冒泡操作按钮条。
    fn render_account_card(
        &self,
        ix: usize,
        acc: CloudAccount,
        inst_count: usize,
        is_selected: bool,
        syncing: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);

        let err_msg = acc
            .last_sync_error
            .as_deref()
            .filter(|e| !e.trim().is_empty())
            .map(ToString::to_string);
        let (dot_color, dot_tip) = if !acc.enabled {
            (ui.text_muted, t!("cloud.account.statusDisabled"))
        } else if let Some(ref err) = err_msg {
            (theme.danger, err.clone())
        } else if let Some(ref ts) = acc.last_sync_at {
            (theme.success, t!("cloud.account.lastSyncAt", time = ts))
        } else {
            (ui.primary, t!("cloud.account.statusReady"))
        };

        let acc_id_sel = acc.id.clone();
        let acc_id_sync = acc.id.clone();
        let acc_id_test = acc.id.clone();
        let acc_for_edit = acc.clone();
        let acc_for_del = acc.clone();

        let sub_line = if let Some(ref err) = err_msg {
            err.clone()
        } else if let Some(ref ts) = acc.last_sync_at {
            ts.clone()
        } else {
            t!("cloud.account.neverSynced")
        };
        let env_text = env_label(&acc.env);
        let is_prod = is_prod_env(&acc.env);
        let selected_bg = ui.primary.opacity(if ui.is_dark { 0.14 } else { 0.08 });

        v_flex()
            .id(("cloud-account-item", ix))
            .test_support()
            .relative()
            .overflow_hidden()
            .pt(px(9.))
            .pb(px(6.))
            .pr(px(9.))
            .pl(if is_selected { px(12.) } else { px(9.) })
            .gap(px(6.))
            .rounded(px(10.))
            .cursor_pointer()
            .border_1()
            .border_color(if is_selected {
                ui.primary.opacity(0.65)
            } else {
                p.border
            })
            .bg(if is_selected { selected_bg } else { p.surface })
            .when(!is_selected, |d| {
                d.hover(|d| d.bg(p.hover).border_color(p.border_strong))
            })
            .when(!acc.enabled, |d| d.opacity(0.68))
            // 选中态左侧 3px 主题色指示条
            .when(is_selected, |d| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.))
                        .bg(ui.primary),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.store.update(cx, |s, cx| {
                    s.select_account(Some(acc_id_sel.clone()), cx);
                });
            }))
            // 头部：状态圆点 + 加粗账号名 + 实例数胶囊
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .id(("cloud-account-dot", ix))
                                    .test_support()
                                    .size(px(8.))
                                    .flex_none()
                                    .rounded_full()
                                    .bg(dot_color)
                                    .tooltip(move |window, cx| {
                                        gpui_kit::component::tooltip::Tooltip::new(dot_tip.clone())
                                            .build(window, cx)
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(ui.text)
                                    .child(acc.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_full()
                            .border_1()
                            .border_color(if is_selected {
                                ui.primary.opacity(0.32)
                            } else {
                                p.border
                            })
                            .bg(if is_selected {
                                ui.primary.opacity(0.14)
                            } else {
                                p.surface_subtle
                            })
                            .text_size(px(10.))
                            .font_family(crate::theme::mono_font())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if is_selected {
                                ui.primary
                            } else {
                                ui.text_secondary
                            })
                            .child(inst_count.to_string()),
                    ),
            )
            // 标签行：厂商短码徽章 + 环境标签 + 只读/禁用胶囊
            .child(
                h_flex()
                    .gap(px(4.))
                    .flex_wrap()
                    .items_center()
                    .child(ui::provider_badge(acc.provider, cx))
                    .when(!env_text.is_empty(), |d| {
                        d.child(ui::status_pill(
                            env_text,
                            if is_prod { Tone::Danger } else { Tone::Primary },
                            false,
                            cx,
                        ))
                    })
                    .when(acc.read_only, |d| {
                        d.child(ui::status_pill(
                            t!("cloud.account.readOnlyBadge"),
                            Tone::Warning,
                            false,
                            cx,
                        ))
                    })
                    .when(!acc.enabled, |d| {
                        d.child(ui::status_pill(
                            t!("cloud.sidebar.disabledStatus"),
                            Tone::Neutral,
                            false,
                            cx,
                        ))
                    }),
            )
            // 同步状态或错误摘要行
            .child(
                h_flex()
                    .gap(px(4.))
                    .items_center()
                    .min_w_0()
                    .child(
                        Icon::new(if err_msg.is_some() {
                            IconName::CircleAlert
                        } else {
                            IconName::Clock
                        })
                        .size(px(11.))
                        .flex_none()
                        .text_color(if err_msg.is_some() {
                            theme.danger
                        } else {
                            ui.text_muted
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(10.))
                            .truncate()
                            .text_color(if err_msg.is_some() {
                                theme.danger
                            } else {
                                ui.text_muted
                            })
                            .child(sub_line),
                    ),
            )
            // 底部轻量操作按钮条（拦截冒泡避免误触切换账号）
            .child(
                h_flex()
                    .pt(px(4.))
                    .border_t_1()
                    .border_color(p.border.opacity(0.6))
                    .gap(px(2.))
                    .justify_end()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        Button::new(("cloud-account-sync", ix))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::RefreshCw))
                            .tooltip(t!("cloud.sidebar.syncAccount"))
                            .disabled(!acc.enabled || syncing)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.sync_scope(Some(acc_id_sync.clone()), window, cx);
                            })),
                    )
                    .child(
                        Button::new(("cloud-account-test", ix))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Plug))
                            .tooltip(t!("cloud.account.testConnection"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.test_account(acc_id_test.clone(), window, cx);
                            })),
                    )
                    .child(
                        Button::new(("cloud-account-edit", ix))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::SquarePen))
                            .tooltip(t!("common.edit"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_edit_account(acc_for_edit.clone(), window, cx);
                            })),
                    )
                    .child(
                        Button::new(("cloud-account-delete", ix))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Trash))
                            .tooltip(t!("common.delete"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.confirm_delete_account(acc_for_del.clone(), window, cx);
                            })),
                    ),
            )
    }

    /// 渲染右侧工作区顶部控制台导航栏（语义图标页签 + 计数胶囊 + 当前作用域徽标 + 同步按钮）。
    pub(super) fn render_top_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = ui::palette(cx);
        let (
            active_tab,
            syncing,
            selected_account_id,
            selected_account_info,
            sync_disabled,
            sync_disabled_tip,
            vm_count,
            lw_count,
            ops_count,
        ) = {
            let store = self.store.read(cx);
            let selected_acc = store
                .selected_account_id
                .as_deref()
                .and_then(|aid| store.account_for(aid));
            let acc_info = selected_acc.map(|acc| (acc.provider, acc.name.clone()));
            let disabled = if store.accounts.is_empty() {
                true
            } else if let Some(acc) = selected_acc {
                !acc.enabled
            } else {
                store.accounts.iter().all(|a| !a.enabled)
            };
            let disabled_tip = (disabled && !store.accounts.is_empty())
                .then(|| t!("cloud.sync.disabledAccountTip"));
            (
                store.active_tab,
                store.syncing,
                store.selected_account_id.clone(),
                acc_info,
                disabled,
                disabled_tip,
                store.filtered_instances(InstanceGroup::Vm).len(),
                store.filtered_instances(InstanceGroup::Lightweight).len(),
                store.operations.len(),
            )
        };

        let tab_btn = |id: &'static str,
                       tab: CloudTab,
                       icon: IconName,
                       label: String,
                       count: Option<usize>,
                       cx: &mut Context<Self>| {
            let active = active_tab == tab;
            h_flex()
                .id(id)
                .test_support()
                .h(px(32.))
                .px(px(11.))
                .gap(px(6.))
                .items_center()
                .rounded(px(8.))
                .cursor_pointer()
                .border_1()
                .border_color(if active {
                    ui.primary.opacity(0.32)
                } else {
                    gpui_kit::transparent_black()
                })
                .bg(if active {
                    ui.primary.opacity(if ui.is_dark { 0.16 } else { 0.10 })
                } else {
                    gpui_kit::transparent_black()
                })
                .text_size(px(12.))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active {
                    ui.primary
                } else {
                    ui.text_secondary
                })
                .when(!active, |d| d.hover(|d| d.bg(p.hover).text_color(ui.text)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.store.update(cx, |s, cx| s.set_active_tab(tab, cx));
                }))
                .child(
                    Icon::new(icon)
                        .size(px(14.))
                        .flex_none()
                        .text_color(if active { ui.primary } else { ui.text_muted }),
                )
                .child(label)
                .when_some(count, |d, n| {
                    d.child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_full()
                            .bg(if active {
                                ui.primary.opacity(0.18)
                            } else {
                                p.surface_subtle
                            })
                            .border_1()
                            .border_color(if active {
                                ui.primary.opacity(0.28)
                            } else {
                                p.border
                            })
                            .text_size(px(10.))
                            .font_family(crate::theme::mono_font())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active {
                                ui.primary
                            } else {
                                ui.text_secondary
                            })
                            .child(n.to_string()),
                    )
                })
        };

        let sync_label = if selected_account_id.is_some() {
            t!("cloud.sync.currentAccount")
        } else {
            t!("cloud.sync.allAccounts")
        };

        let scope_badge: AnyElement = if let Some((provider, name)) = selected_account_info {
            h_flex()
                .flex_none()
                .h(px(28.))
                .px(px(8.))
                .gap(px(6.))
                .items_center()
                .rounded_full()
                .border_1()
                .border_color(ui.primary.opacity(0.28))
                .bg(ui.primary.opacity(if ui.is_dark { 0.12 } else { 0.07 }))
                .child(ui::provider_badge(provider, cx))
                .child(
                    div()
                        .max_w(px(140.))
                        .truncate()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ui.text)
                        .child(name),
                )
                .into_any_element()
        } else if selected_account_id.is_some() {
            ui::status_pill(t!("cloud.sidebar.scopeAccount"), Tone::Primary, true, cx)
                .into_any_element()
        } else {
            ui::status_pill(t!("cloud.sidebar.scopeAll"), Tone::Neutral, true, cx)
                .into_any_element()
        };

        h_flex()
            .flex_none()
            .px(px(16.))
            .py(px(10.))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_b_1()
            .border_color(p.border)
            .bg(ui.header)
            .child(
                h_flex()
                    .gap(px(4.))
                    .items_center()
                    .flex_wrap()
                    .child(tab_btn(
                        "cloud-tab-overview",
                        CloudTab::Overview,
                        IconName::LayoutDashboard,
                        t!("cloud.tab.overview"),
                        None,
                        cx,
                    ))
                    .child(tab_btn(
                        "cloud-tab-instances",
                        CloudTab::Instances,
                        IconName::Server,
                        t!("cloud.tab.instances"),
                        Some(vm_count),
                        cx,
                    ))
                    .child(tab_btn(
                        "cloud-tab-lightweight",
                        CloudTab::Lightweight,
                        IconName::Zap,
                        t!("cloud.tab.lightweight"),
                        Some(lw_count),
                        cx,
                    ))
                    .child(tab_btn(
                        "cloud-tab-security-groups",
                        CloudTab::SecurityGroups,
                        IconName::Shield,
                        t!("cloud.tab.securityGroups"),
                        None,
                        cx,
                    ))
                    .child(tab_btn(
                        "cloud-tab-storage",
                        CloudTab::Storage,
                        IconName::HardDrive,
                        t!("cloud.tab.storage"),
                        None,
                        cx,
                    ))
                    .child(tab_btn(
                        "cloud-tab-operations",
                        CloudTab::Operations,
                        IconName::ScrollText,
                        t!("cloud.tab.operations"),
                        Some(ops_count),
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap(px(8.))
                    .items_center()
                    .child(scope_badge)
                    .child(
                        Button::new("cloud-sync")
                            .primary()
                            .small()
                            .icon(Icon::new(IconName::RefreshCw))
                            .label(sync_label)
                            .loading(syncing)
                            .disabled(sync_disabled)
                            .when_some(sync_disabled_tip, |b, tip| b.tooltip(tip))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.sync_scope(selected_account_id.clone(), window, cx);
                            })),
                    ),
            )
    }
}
