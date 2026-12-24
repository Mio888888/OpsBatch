//! 云管理「安全组」页签视图实现：目标实例选择、一键放行本机 IP、临时规则管理与入站规则列表。

use crate::scale::px;
use crate::widgets::form::mix;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::select::Select;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudInstance, SecurityGroup, SecurityGroupRule, TempSecurityRule};
use ops_i18n::t;

use super::metrics_dialog::MetricsDialog;
use super::page::{CloudPage, SgPortPreset};
use super::provider_label;
use super::ui::{self, Tone};

/// 计算当前主题下适合呈现警示前景色的文本颜色（与 `Tone::Warning` 保持一致）。
fn warning_foreground(cx: &App) -> Hsla {
    let ui_colors = crate::theme::ui(cx);
    let warning = cx.theme().warning;
    if ui_colors.is_dark {
        mix(warning, gpui_kit::white(), 0.28)
    } else {
        rgb(0xad6800).into()
    }
}

/// 渲染带上方小标签的表单控件单元，保证参数面板各字段对齐一致。
fn sg_field(label: impl Into<SharedString>, control: impl IntoElement, cx: &App) -> Div {
    let ui_colors = crate::theme::ui(cx);
    v_flex()
        .gap(px(5.))
        .min_w_0()
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ui_colors.text_secondary)
                .child(label.into()),
        )
        .child(h_flex().min_h(px(32.)).items_center().child(control))
}

/// 渲染顶部上下文栏右侧的只读保护警示胶囊。
fn readonly_protection_pill(cx: &App) -> Div {
    let ui_colors = crate::theme::ui(cx);
    let warning = cx.theme().warning;
    let fg = warning_foreground(cx);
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

/// 判断安全组规则是否为「入站允许」策略。
fn is_accept_policy(policy: &str) -> bool {
    let p = policy.trim();
    p.eq_ignore_ascii_case("accept") || p.eq_ignore_ascii_case("allow")
}

/// 判断安全组规则方向是否为入站。
fn is_ingress_direction(direction: &str) -> bool {
    let d = direction.trim();
    d.is_empty() || d.eq_ignore_ascii_case("ingress") || d.eq_ignore_ascii_case("in")
}

/// 判断安全组规则是否属于全网高危放行（入站允许 `0.0.0.0/0` 或 `::/0`）。
fn is_wide_open_ingress(rule: &SecurityGroupRule) -> bool {
    let cidr = rule.cidr.trim();
    is_ingress_direction(&rule.direction)
        && is_accept_policy(&rule.policy)
        && (cidr == "0.0.0.0/0" || cidr == "::/0")
}

impl CloudPage {
    /// 渲染「安全组」页签：实例选择、一键放行本机 IP、生效中临时规则撤销、安全组入站规则列表。
    pub(super) fn render_security_groups(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ui::palette(cx);
        let (target_inst, is_ro, sg_loading, sg_error, groups, temp_rules, selected_account_id) = {
            let s = self.store.read(cx);
            (
                s.current_target_instance().cloned(),
                s.is_target_read_only(),
                s.sg_loading,
                s.sg_error.clone(),
                s.security_groups.clone(),
                s.temp_rules.clone(),
                s.selected_account_id.clone(),
            )
        };

        let effective_provider = self.effective_target_provider(
            target_inst.as_ref(),
            selected_account_id.as_deref(),
            cx,
        );
        let unsupported_sg_provider = effective_provider.filter(|p| {
            target_inst
                .as_ref()
                .map(|i| !p.capabilities_for_kind(i.kind).security_groups)
                .unwrap_or_else(|| !p.capabilities().security_groups)
        });
        let supports_sg = unsupported_sg_provider.is_none();

        let visible_temp_rules: Vec<(TempSecurityRule, bool)> = temp_rules
            .into_iter()
            .filter(|r| {
                !r.revoked
                    && selected_account_id
                        .as_deref()
                        .is_none_or(|aid| r.account_id == aid)
            })
            .map(|r| {
                let s = self.store.read(cx);
                let ro = s.is_account_read_only(&r.account_id);
                let sg_unsupported = s
                    .account_for(&r.account_id)
                    .is_some_and(|a| !a.provider.capabilities().security_groups);
                (r, ro || sg_unsupported)
            })
            .collect();

        let quick_allow_card =
            supports_sg.then(|| self.render_sg_quick_allow_card(target_inst.as_ref(), is_ro, cx));

        v_flex()
            .id("cloud-security-groups")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .bg(palette.canvas)
            .p(px(16.))
            .gap(px(14.))
            // 顶部目标实例上下文栏
            .child(self.render_sg_context_bar(
                target_inst.as_ref(),
                is_ro,
                sg_loading,
                supports_sg,
                cx,
            ))
            // 不支持安全组能力提示横幅（如 Vultr）
            .when_some(unsupported_sg_provider, |d, prov| {
                let pname = provider_label(prov);
                d.child(
                    ui::banner(
                        Tone::Warning,
                        IconName::ShieldAlert,
                        Some(
                            t!(
                                "cloud.capability.securityGroupsUnsupportedTitle",
                                provider = pname.clone()
                            )
                            .into(),
                        ),
                        t!(
                            "cloud.capability.securityGroupsUnsupportedDesc",
                            provider = pname
                        ),
                        cx,
                    )
                    .id("cloud-sg-unsupported")
                    .test_support(),
                )
            })
            // 一键放行本机 IP 卡片（仅支持安全组的厂商展示）
            .when_some(quick_allow_card, |d, card| d.child(card))
            // 生效中的临时放行规则列表
            .child(self.render_temp_rules_section(visible_temp_rules, cx))
            // 安全组加载错误信息横幅
            .when_some(sg_error, |d, err| {
                d.child(ui::banner(
                    Tone::Danger,
                    IconName::CircleAlert,
                    None,
                    err,
                    cx,
                ))
            })
            // 关联安全组及入站规则详情
            .child(self.render_sg_list_section(supports_sg, groups, cx))
    }

    /// 渲染安全组页签顶部目标实例上下文栏（实例选择、厂商/区域/IP 徽标、刷新与监控操作、只读保护标识）。
    fn render_sg_context_bar(
        &self,
        target_inst: Option<&CloudInstance>,
        is_ro: bool,
        sg_loading: bool,
        supports_sg: bool,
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
                .child(ui::icon_badge(
                    IconName::ShieldCheck,
                    ui_colors.primary,
                    30.0,
                ))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ui_colors.text_secondary)
                        .child(t!("cloud.sg.selectInstance")),
                )
                .child(
                    div()
                        .id("cloud-sg-instance-select")
                        .test_support()
                        .w(px(280.))
                        .child(Select::new(&self.sg_instance_select)),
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
                    Button::new("cloud-sg-refresh")
                        .small()
                        .icon(Icon::new(IconName::RefreshCw))
                        .label(t!("cloud.sg.refresh"))
                        .loading(sg_loading)
                        .disabled(target_inst.is_none() || sg_loading || !supports_sg)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.store.update(cx, |s, cx| s.load_security_groups(cx));
                        })),
                )
                .when_some(inst_metrics_target, |d, inst_metrics| {
                    d.child(
                        Button::new("cloud-sg-metrics")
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

    /// 渲染「一键放行本机 IP」结构化参数卡片。
    fn render_sg_quick_allow_card(
        &self,
        target_inst: Option<&CloudInstance>,
        is_ro: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui_colors = crate::theme::ui(cx);
        let can_allow = !is_ro
            && !self.sg_submitting
            && target_inst.is_some()
            && self
                .sg_selected_group_id
                .as_deref()
                .is_some_and(|s| !s.is_empty());
        let ro_tip = is_ro.then(|| t!("cloud.action.readOnlyDisabledTip"));

        let preset_chip =
            |id: &'static str, preset: SgPortPreset, label: String, cx: &mut Context<Self>| {
                let active = self.sg_port_preset == preset;
                Button::new(id)
                    .xsmall()
                    .label(label)
                    .when(active, |b| b.primary())
                    .when(!active, |b| b.ghost())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_port_preset(preset, window, cx);
                    }))
            };

        let ttl_chip = |id: &'static str, mins: u32, label: String, cx: &mut Context<Self>| {
            let active = self.sg_ttl_minutes == mins;
            Button::new(id)
                .xsmall()
                .label(label)
                .when(active, |b| b.primary())
                .when(!active, |b| b.ghost())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sg_ttl_minutes = mins;
                    cx.notify();
                }))
        };

        let allow_btn = Button::new("cloud-sg-allow-btn")
            .primary()
            .small()
            .icon(Icon::new(IconName::Shield))
            .label(t!("cloud.sg.quickAllowBtn"))
            .loading(self.sg_submitting)
            .disabled(!can_allow)
            .when_some(ro_tip, |b, tip| b.tooltip(tip))
            .on_click(cx.listener(|this, _, window, cx| {
                this.submit_quick_allow(window, cx);
            }));

        let port_controls = h_flex()
            .gap(px(8.))
            .items_center()
            .child(
                ui::segmented_bar(cx)
                    .child(preset_chip(
                        "cloud-sg-port-22",
                        SgPortPreset::Port22,
                        t!("cloud.sg.port22"),
                        cx,
                    ))
                    .child(preset_chip(
                        "cloud-sg-port-3389",
                        SgPortPreset::Port3389,
                        t!("cloud.sg.port3389"),
                        cx,
                    ))
                    .child(preset_chip(
                        "cloud-sg-port-custom",
                        SgPortPreset::Custom,
                        t!("cloud.sg.customPort"),
                        cx,
                    )),
            )
            .child(
                div()
                    .id("cloud-sg-port-input")
                    .test_support()
                    .w(px(96.))
                    .child(Input::new(&self.sg_port_input)),
            );

        let ttl_controls = ui::segmented_bar(cx)
            .child(ttl_chip("cloud-sg-ttl-1h", 60, t!("cloud.sg.ttl1h"), cx))
            .child(ttl_chip("cloud-sg-ttl-4h", 240, t!("cloud.sg.ttl4h"), cx))
            .child(ttl_chip(
                "cloud-sg-ttl-24h",
                1440,
                t!("cloud.sg.ttl24h"),
                cx,
            ));

        let cidr_controls = h_flex()
            .gap(px(6.))
            .items_center()
            .child(
                div()
                    .id("cloud-sg-cidr-input")
                    .test_support()
                    .w(px(260.))
                    .child(Input::new(&self.sg_cidr_input)),
            )
            .child(
                Button::new("cloud-sg-detect-ip")
                    .small()
                    .icon(Icon::new(IconName::Globe))
                    .label(t!("cloud.sg.detectIp"))
                    .loading(self.sg_detecting_ip)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.detect_local_ip(window, cx);
                    })),
            );

        ui::section_card(cx)
            .id("cloud-sg-quick-allow")
            .test_support()
            .child(ui::section_header(
                IconName::ShieldCheck,
                ui_colors.primary,
                t!("cloud.sg.allowTitle"),
                Some(t!("cloud.sg.subtitle").into()),
                Some(allow_btn.into_any_element()),
                cx,
            ))
            .child(
                ui::subtle_panel(cx)
                    .p(px(12.))
                    .gap(px(12.))
                    // 上排：目标安全组 + 端口选择组 + 有效期组
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(14.))
                            .items_start()
                            .flex_wrap()
                            .child(sg_field(
                                t!("cloud.sg.targetGroup"),
                                div()
                                    .id("cloud-sg-group-select")
                                    .test_support()
                                    .w(px(250.))
                                    .child(Select::new(&self.sg_group_select)),
                                cx,
                            ))
                            .child(sg_field(t!("cloud.sg.port"), port_controls, cx))
                            .child(sg_field(t!("cloud.sg.ttl"), ttl_controls, cx)),
                    )
                    // 下排：源 CIDR（附带探测本机 IP）+ 规则备注
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(14.))
                            .items_start()
                            .flex_wrap()
                            .child(sg_field(t!("cloud.sg.cidr"), cidr_controls, cx))
                            .child(
                                sg_field(
                                    t!("cloud.sg.description"),
                                    div()
                                        .id("cloud-sg-desc-input")
                                        .test_support()
                                        .w_full()
                                        .child(Input::new(&self.sg_desc_input)),
                                    cx,
                                )
                                .flex_1()
                                .min_w(px(220.)),
                            ),
                    ),
            )
    }

    /// 渲染「生效中的临时放行规则」区块。
    fn render_temp_rules_section(
        &self,
        visible_temp_rules: Vec<(TempSecurityRule, bool)>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = ui::palette(cx);
        let ui_colors = crate::theme::ui(cx);
        let count = visible_temp_rules.len();
        let count_pill = ui::status_pill(
            count.to_string(),
            if count > 0 {
                Tone::Primary
            } else {
                Tone::Neutral
            },
            false,
            cx,
        );

        ui::section_card(cx)
            .id("cloud-temp-rules-section")
            .test_support()
            .child(ui::section_header(
                IconName::Clock,
                if count > 0 {
                    cx.theme().warning
                } else {
                    ui_colors.text_muted
                },
                t!("cloud.sg.tempRulesTitle"),
                None,
                Some(count_pill.into_any_element()),
                cx,
            ))
            .when(visible_temp_rules.is_empty(), |d| {
                d.child(
                    ui::subtle_panel(cx)
                        .id("cloud-temp-rules-empty")
                        .test_support()
                        .py(px(18.))
                        .items_center()
                        .justify_center()
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .items_center()
                                .child(ui::icon_badge(IconName::Clock, ui_colors.text_muted, 24.0))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(ui_colors.text_muted)
                                        .child(t!("cloud.sg.tempRulesEmpty")),
                                ),
                        ),
                )
            })
            .children(
                visible_temp_rules
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (rule, rule_ro))| {
                        let revoking_this =
                            self.sg_revoking_id.as_deref() == Some(rule.id.as_str());
                        let revoke_disabled = rule_ro || self.sg_revoking_id.is_some();
                        let has_expire = !rule.expires_at.trim().is_empty();
                        let exp_label = if has_expire {
                            rule.expires_at.clone()
                        } else {
                            t!("cloud.sg.neverExpires")
                        };
                        let rule_for_click = rule.clone();
                        let hover_bg = palette.hover;

                        ui::subtle_panel(cx)
                            .id(("cloud-temp-rule-row", idx))
                            .test_support()
                            .px(px(12.))
                            .py(px(9.))
                            .hover(move |d| d.bg(hover_bg))
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap(px(10.))
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .gap(px(10.))
                                            .items_center()
                                            .flex_1()
                                            .min_w_0()
                                            .flex_wrap()
                                            .child(
                                                ui::status_pill(
                                                    format!(
                                                        "{}:{}",
                                                        rule.protocol.to_uppercase(),
                                                        rule.port_range
                                                    ),
                                                    Tone::Primary,
                                                    false,
                                                    cx,
                                                )
                                                .font_family(crate::theme::mono_font()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .font_family(crate::theme::mono_font())
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(ui_colors.text)
                                                    .child(rule.cidr.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_family(crate::theme::mono_font())
                                                    .text_color(ui_colors.text_muted)
                                                    .truncate()
                                                    .child(format!(
                                                        "{} · {}",
                                                        rule.security_group_id, rule.region
                                                    )),
                                            )
                                            .child(ui::status_pill(
                                                format!(
                                                    "{}: {}",
                                                    t!("cloud.sg.expiresAt"),
                                                    exp_label
                                                ),
                                                if has_expire {
                                                    Tone::Warning
                                                } else {
                                                    Tone::Neutral
                                                },
                                                false,
                                                cx,
                                            ))
                                            .when(!rule.description.trim().is_empty(), |d| {
                                                d.child(
                                                    div()
                                                        .min_w_0()
                                                        .truncate()
                                                        .text_size(px(11.))
                                                        .text_color(ui_colors.text_secondary)
                                                        .child(rule.description.clone()),
                                                )
                                            }),
                                    )
                                    .child(
                                        Button::new(("cloud-temp-rule-revoke", idx))
                                            .danger()
                                            .xsmall()
                                            .icon(Icon::new(IconName::Undo2))
                                            .label(t!("cloud.sg.revokeNow"))
                                            .loading(revoking_this)
                                            .disabled(revoke_disabled)
                                            .when(rule_ro, |b| {
                                                b.tooltip(t!("cloud.action.readOnlyDisabledTip"))
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.revoke_temp_rule_by_id(
                                                    rule_for_click.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                    }),
            )
    }

    /// 渲染「关联安全组及入站规则」列表区块（含全网放行高危规则警示）。
    fn render_sg_list_section(
        &self,
        supports_sg: bool,
        groups: Vec<SecurityGroup>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = ui::palette(cx);
        let ui_colors = crate::theme::ui(cx);
        let warning = cx.theme().warning;
        let warn_fg = warning_foreground(cx);
        let mut flat_rule_idx = 0usize;

        v_flex()
            .id("cloud-sg-list")
            .test_support()
            .gap(px(12.))
            .when(supports_sg && groups.is_empty(), |d| {
                d.child(
                    ui::section_card(cx)
                        .id("cloud-sg-empty")
                        .test_support()
                        .child(ui::empty_state(
                            IconName::Shield,
                            t!("cloud.sg.empty"),
                            Some(t!("cloud.sg.rulesOverview").into()),
                            cx,
                        )),
                )
            })
            .children(groups.into_iter().enumerate().map(|(sg_idx, sg)| {
                let rules_len = sg.rules.len();
                let has_wide_open = sg.rules.iter().any(is_wide_open_ingress);
                let sg_title = if sg.name.trim().is_empty() {
                    sg.id.clone()
                } else {
                    sg.name
                };
                let sg_id_pill = ui::status_pill(sg.id.clone(), Tone::Neutral, false, cx)
                    .font_family(crate::theme::mono_font());
                let rules_count_pill = ui::status_pill(
                    t!("cloud.sg.rulesCount", count = rules_len),
                    if rules_len > 0 {
                        Tone::Primary
                    } else {
                        Tone::Neutral
                    },
                    false,
                    cx,
                );

                let rule_rows: Vec<AnyElement> = sg
                    .rules
                    .into_iter()
                    .enumerate()
                    .map(|(rule_pos, r)| {
                        let idx = flat_rule_idx;
                        flat_rule_idx += 1;
                        let is_last = rule_pos + 1 == rules_len;
                        let accept = is_accept_policy(&r.policy);
                        let ingress = is_ingress_direction(&r.direction);
                        let wide_open = is_wide_open_ingress(&r);
                        let hover_bg = palette.hover;

                        let dir_text = if r.direction.trim().is_empty() {
                            "—".to_string()
                        } else {
                            r.direction
                        };
                        let policy_tone = if accept { Tone::Success } else { Tone::Danger };
                        let dir_tone = if ingress {
                            Tone::Primary
                        } else {
                            Tone::Neutral
                        };

                        let cidr_cell = if wide_open {
                            h_flex()
                                .w(px(200.))
                                .items_center()
                                .child(
                                    h_flex()
                                        .gap(px(5.))
                                        .items_center()
                                        .px(px(7.))
                                        .py(px(2.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(warning.opacity(if ui_colors.is_dark {
                                            0.42
                                        } else {
                                            0.36
                                        }))
                                        .bg(warning.opacity(if ui_colors.is_dark {
                                            0.18
                                        } else {
                                            0.14
                                        }))
                                        .text_color(warn_fg)
                                        .child(
                                            Icon::new(IconName::TriangleAlert)
                                                .size_3p5()
                                                .flex_none(),
                                        )
                                        .child(
                                            div()
                                                .font_family(crate::theme::mono_font())
                                                .font_weight(FontWeight::BOLD)
                                                .child(r.cidr),
                                        ),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .w(px(200.))
                                .font_family(crate::theme::mono_font())
                                .text_color(ui_colors.text)
                                .truncate()
                                .child(r.cidr)
                                .into_any_element()
                        };

                        h_flex()
                            .id(("cloud-sg-rule", idx))
                            .test_support()
                            .px(px(12.))
                            .py(px(9.))
                            .gap(px(10.))
                            .items_center()
                            .when(!is_last, |d| d.border_b_1().border_color(palette.border))
                            .when(wide_open, |d| {
                                d.bg(warning.opacity(if ui_colors.is_dark { 0.07 } else { 0.05 }))
                            })
                            .hover(move |d| d.bg(hover_bg))
                            .text_size(px(11.))
                            .child(
                                h_flex()
                                    .w(px(96.))
                                    .items_center()
                                    .child(ui::status_pill(dir_text, dir_tone, false, cx)),
                            )
                            .child(
                                div()
                                    .w(px(72.))
                                    .font_family(crate::theme::mono_font())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ui_colors.text)
                                    .child(r.protocol.to_uppercase()),
                            )
                            .child(
                                div()
                                    .w(px(110.))
                                    .font_family(crate::theme::mono_font())
                                    .text_color(ui_colors.text)
                                    .child(r.port_range),
                            )
                            .child(cidr_cell)
                            .child(h_flex().w(px(92.)).items_center().child(ui::status_pill(
                                r.policy,
                                policy_tone,
                                true,
                                cx,
                            )))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(ui_colors.text_muted)
                                    .child(if r.description.trim().is_empty() {
                                        "—".to_string()
                                    } else {
                                        r.description
                                    }),
                            )
                            .into_any_element()
                    })
                    .collect();

                ui::section_card(cx)
                    .id(("cloud-sg-card", sg_idx))
                    .test_support()
                    .p(px(0.))
                    .gap(px(0.))
                    .overflow_hidden()
                    // 安全组卡片头部
                    .child(
                        h_flex()
                            .w_full()
                            .px(px(14.))
                            .py(px(12.))
                            .justify_between()
                            .items_center()
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(palette.border)
                            .child(
                                h_flex()
                                    .gap(px(10.))
                                    .items_center()
                                    .min_w_0()
                                    .flex_1()
                                    .child(ui::icon_badge(
                                        IconName::Shield,
                                        if has_wide_open {
                                            warning
                                        } else {
                                            ui_colors.primary
                                        },
                                        28.0,
                                    ))
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .gap(px(3.))
                                            .child(
                                                h_flex()
                                                    .gap(px(8.))
                                                    .items_center()
                                                    .flex_wrap()
                                                    .child(
                                                        div()
                                                            .text_size(px(13.))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(ui_colors.text)
                                                            .child(sg_title),
                                                    )
                                                    .child(sg_id_pill),
                                            )
                                            .when(!sg.description.trim().is_empty(), |d| {
                                                d.child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(ui_colors.text_muted)
                                                        .truncate()
                                                        .child(sg.description),
                                                )
                                            }),
                                    ),
                            )
                            .child(rules_count_pill),
                    )
                    // 存在全网放行规则（0.0.0.0/0 或 ::/0）时展示高危安全警示条
                    .when(has_wide_open, |d| {
                        d.child(
                            div()
                                .px(px(12.))
                                .py(px(8.))
                                .border_b_1()
                                .border_color(palette.border)
                                .child(ui::banner(
                                    Tone::Warning,
                                    IconName::TriangleAlert,
                                    None,
                                    t!("cloud.sg.wideOpenWarning"),
                                    cx,
                                )),
                        )
                    })
                    // 规则表格表头
                    .child(
                        ui::table_header_row(cx)
                            .child(div().w(px(96.)).child(t!("cloud.sg.direction")))
                            .child(div().w(px(72.)).child(t!("cloud.sg.protocol")))
                            .child(div().w(px(110.)).child(t!("cloud.sg.port")))
                            .child(div().w(px(200.)).child(t!("cloud.sg.cidr")))
                            .child(div().w(px(92.)).child(t!("cloud.sg.policy")))
                            .child(div().flex_1().min_w_0().child(t!("cloud.sg.description"))),
                    )
                    .when(rules_len == 0, |d| {
                        d.child(
                            div()
                                .py(px(18.))
                                .flex()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(ui_colors.text_muted)
                                .child(t!("cloud.sg.rulesCount", count = 0)),
                        )
                    })
                    .children(rule_rows)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_rule(direction: &str, policy: &str, cidr: &str) -> SecurityGroupRule {
        SecurityGroupRule {
            direction: direction.to_string(),
            protocol: "tcp".to_string(),
            port_range: "443/443".to_string(),
            cidr: cidr.to_string(),
            policy: policy.to_string(),
            description: String::new(),
        }
    }

    #[::core::prelude::v1::test]
    fn detects_wide_open_ingress_rules() {
        assert!(is_wide_open_ingress(&mk_rule(
            "ingress",
            "accept",
            "0.0.0.0/0"
        )));
        assert!(is_wide_open_ingress(&mk_rule("in", "ALLOW", "::/0")));
        assert!(!is_wide_open_ingress(&mk_rule(
            "ingress",
            "drop",
            "0.0.0.0/0"
        )));
        assert!(!is_wide_open_ingress(&mk_rule(
            "egress",
            "accept",
            "0.0.0.0/0"
        )));
        assert!(!is_wide_open_ingress(&mk_rule(
            "ingress",
            "accept",
            "203.0.113.1/32"
        )));
    }
}
