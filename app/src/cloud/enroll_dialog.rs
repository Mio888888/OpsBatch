//! 批量纳管云实例到资产主机弹窗：配置分组策略、默认 SSH 连接参数与 IP 自动跟随策略。

use std::cell::Cell;
use std::rc::Rc;

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::Select;
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Icon, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudInstance, EnrollOptions, GroupStrategy};
use ops_i18n::t;
use ops_ssh::hosts::UpdateHost;

use crate::asset_tree::{group_choices, DEFAULT_GROUP_ID};
use crate::stores::assets::AssetsStore;
use crate::widgets::choice::{confirmed_value, new_select, Choice, ChoiceSelect};
use crate::widgets::form::{field, mix, switch_row};
use crate::widgets::toast;

use super::store::CloudStore;
use super::ui::{banner, dialog_section, palette, subtle_panel, Tone};
use super::{CLOUD_ACCOUNTS_CHANGED_TOPIC, CLOUD_LINKS_CHANGED_TOPIC};

/// 分组策略选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollStrategyKind {
    Existing,
    ByAccount,
    ByAccountRegion,
}

/// 批量纳管对话框。
pub struct EnrollDialog {
    store: Entity<CloudStore>,
    instances: Vec<CloudInstance>,
    on_enrolled: Rc<dyn Fn(&mut Window, &mut App)>,
    strategy: EnrollStrategyKind,
    group_select: Entity<ChoiceSelect>,
    selected_group_id: String,
    auth_select: Entity<ChoiceSelect>,
    auth_type: String,
    pub ssh_username_input: Entity<InputState>,
    pub ssh_port_input: Entity<InputState>,
    pub extra_tags_input: Entity<InputState>,
    pub prefer_private_ip: bool,
    pub follow_ip: bool,
    submitting: bool,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl EnrollDialog {
    /// 打开批量纳管弹窗。
    pub fn open(
        store: Entity<CloudStore>,
        assets: Entity<AssetsStore>,
        instances: Vec<CloudInstance>,
        on_enrolled: Rc<dyn Fn(&mut Window, &mut App)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let title: SharedString = t!("cloud.enroll.title").into();
        let view = cx.new(|cx| Self::new(store, assets, instances, on_enrolled, window, cx));
        let shown = view.clone();
        let first_focus = view.read(cx).ssh_username_input.clone();
        let need_focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if need_focus.replace(false) {
                first_focus.focus_handle(cx).focus(window, cx);
            }
            let is_submitting = shown.read(cx).submitting;
            dialog
                .title(title.clone())
                .w(px(580.))
                .overlay_closable(false)
                .keyboard(!is_submitting)
                .close_button(!is_submitting)
                .child(shown.clone())
        });
        view
    }

    fn new(
        store: Entity<CloudStore>,
        assets: Entity<AssetsStore>,
        instances: Vec<CloudInstance>,
        on_enrolled: Rc<dyn Fn(&mut Window, &mut App)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (groups, default_name) = {
            let s = assets.read(cx);
            let name = if s.default_group_name.trim().is_empty() {
                t!("assets.defaultGroup")
            } else {
                s.default_group_name.clone()
            };
            (s.groups.clone(), name)
        };
        let group_options: Vec<Choice> = group_choices(&groups, None)
            .into_iter()
            .map(|(id, depth)| {
                let name = if id == DEFAULT_GROUP_ID {
                    default_name.clone()
                } else {
                    groups
                        .iter()
                        .find(|g| g.id == id)
                        .map(|g| g.name.clone())
                        .unwrap_or_default()
                };
                let indent = "　".repeat(depth);
                Choice::new(id, format!("{indent}{name}"))
            })
            .collect();
        let group_select = cx.new(|cx| new_select(group_options, DEFAULT_GROUP_ID, window, cx));
        let auth_select = cx.new(|cx| {
            new_select(
                vec![
                    Choice::new("password", t!("assets.passwordAuth")),
                    Choice::new("key", t!("assets.keyAuth")),
                ],
                "password",
                window,
                cx,
            )
        });

        let ssh_username_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("root")
                .default_value("root")
        });
        let ssh_port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("22")
                .default_value("22")
        });
        let extra_tags_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("cloud.enroll.extraTagsPlaceholder"))
        });

        let subs = vec![
            cx.subscribe_in(&group_select, window, |this, _, ev, _, cx| {
                if let Some(val) = confirmed_value(ev) {
                    this.selected_group_id = val;
                    cx.notify();
                }
            }),
            cx.subscribe_in(&auth_select, window, |this, _, ev, _, cx| {
                if let Some(val) = confirmed_value(ev) {
                    this.auth_type = val;
                    cx.notify();
                }
            }),
        ];

        Self {
            store,
            instances,
            on_enrolled,
            strategy: EnrollStrategyKind::ByAccountRegion,
            group_select,
            selected_group_id: DEFAULT_GROUP_ID.to_string(),
            auth_select,
            auth_type: "password".to_string(),
            ssh_username_input,
            ssh_port_input,
            extra_tags_input,
            prefer_private_ip: false,
            follow_ip: true,
            submitting: false,
            error: None,
            _subs: subs,
        }
    }

    /// 切换分组策略（测试与按钮共用）。
    pub fn set_strategy(&mut self, strategy: EnrollStrategyKind, cx: &mut Context<Self>) {
        self.strategy = strategy;
        cx.notify();
    }

    /// 提交批量纳管到 `ops_cloud::service::enroll_instances`。
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitting || self.instances.is_empty() {
            return;
        }
        self.error = None;
        let port_str = self.ssh_port_input.read(cx).value().trim().to_string();
        let ssh_port: i32 = if port_str.is_empty() {
            22
        } else {
            match port_str.parse::<i32>() {
                Ok(p) if (1..=65535).contains(&p) => p,
                _ => {
                    self.error = Some(t!("cloud.enroll.invalidPort"));
                    cx.notify();
                    return;
                }
            }
        };
        let ssh_username = {
            let u = self.ssh_username_input.read(cx).value().trim().to_string();
            if u.is_empty() {
                "root".to_string()
            } else {
                u
            }
        };
        let extra_tags: Vec<String> = self
            .extra_tags_input
            .read(cx)
            .value()
            .split([',', '，'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();

        let group_strategy = match self.strategy {
            EnrollStrategyKind::Existing => {
                let gid = (self.selected_group_id != DEFAULT_GROUP_ID
                    && !self.selected_group_id.trim().is_empty())
                .then(|| self.selected_group_id.clone());
                GroupStrategy::Existing(gid)
            }
            EnrollStrategyKind::ByAccount => GroupStrategy::ByAccount,
            EnrollStrategyKind::ByAccountRegion => GroupStrategy::ByAccountRegion,
        };

        let opts = EnrollOptions {
            group_strategy,
            follow_ip: self.follow_ip,
            prefer_private_ip: self.prefer_private_ip,
            default_auth_type: Some(self.auth_type.clone()),
            extra_tags,
        };

        self.submitting = true;
        cx.notify();

        let ctx = crate::services::ctx(cx);
        let instances = self.instances.clone();
        let store = self.store.clone();
        let on_enrolled = self.on_enrolled.clone();
        let custom_ssh_defaults = ssh_username != "root" || ssh_port != 22;

        cx.spawn_in(window, async move |this, cx| {
            let core_for_enroll = ctx.core.clone();
            let enroll_res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::enroll_instances(&core_for_enroll.db, &instances, &opts)
            })
            .await;

            // 若用户自定义了 Linux 默认 SSH 用户名或端口，顺带更新新建的 Linux 主机并统计失败次数
            let mut ssh_failed_count = 0usize;
            if let Ok(Ok(ref report)) = enroll_res {
                if custom_ssh_defaults && !report.created_host_ids.is_empty() {
                    let created_ids = report.created_host_ids.clone();
                    let ctx_update = ctx.clone();
                    let uname = ssh_username.clone();
                    let failed = ops_core::rt::run(async move {
                        let mut fail_n = 0usize;
                        match ops_ssh::hosts::list_hosts(&ctx_update.db).await {
                            Ok(hosts) => {
                                for host in hosts {
                                    if created_ids.contains(&host.id)
                                        && host.os.eq_ignore_ascii_case("linux")
                                        && ops_ssh::hosts::update_host(
                                            ctx_update.core.clone(),
                                            ctx_update.registry.clone(),
                                            UpdateHost {
                                                id: host.id,
                                                name: host.name,
                                                ip: host.ip,
                                                port: ssh_port,
                                                auth_type: host.auth_type,
                                                username: uname.clone(),
                                                password: host.password,
                                                private_key: host.private_key,
                                                os: host.os,
                                                tags: host.tags,
                                                group_id: host.group_id,
                                                remark: Some(host.remark),
                                                jump_chain: Some(host.jump_chain),
                                                rdp_settings: Some(host.rdp_settings),
                                                proxy_settings: Some(host.proxy_settings),
                                            },
                                        )
                                        .await
                                        .is_err()
                                    {
                                        fail_n += 1;
                                    }
                                }
                            }
                            Err(_) => {
                                fail_n = created_ids.len();
                            }
                        }
                        fail_n
                    })
                    .await;
                    ssh_failed_count = failed.unwrap_or(report.created_host_ids.len());
                }
            }

            // 纳管完成后无条件刷新 Store、资产树与跨组件事件，不依赖弹窗 Entity 存活状态
            if let Ok(Ok(ref report)) = enroll_res {
                ctx.core
                    .events
                    .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                ctx.core
                    .events
                    .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));
                let created = report.created_count;
                let skipped = report.skipped_existing_link
                    + report.skipped_duplicate_ip
                    + report.skipped_no_ip;
                let _ = cx.update(|window, cx| {
                    if ssh_failed_count > 0 {
                        toast::warning(
                            window,
                            cx,
                            t!(
                                "cloud.enroll.sshConfigUpdateFailed",
                                created = created,
                                failed = ssh_failed_count
                            ),
                        );
                    } else {
                        toast::success(
                            window,
                            cx,
                            t!(
                                "cloud.enroll.successSummary",
                                created = created,
                                skipped = skipped
                            ),
                        );
                    }
                    store.update(cx, |s, cx| {
                        s.clear_selection(cx);
                        s.reload(cx);
                    });
                    on_enrolled(window, cx);
                    if let Some(assets) = crate::stores::assets::shared(cx) {
                        assets.update(cx, |s, cx| s.reload(cx));
                    }
                });
            }

            let _ = this.update_in(cx, |this, window, cx| {
                this.submitting = false;
                match enroll_res {
                    Ok(Ok(_report)) => {
                        window.close_dialog(cx);
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        this.error = Some(msg.clone());
                        toast::error(window, cx, t!("cloud.enroll.failed", error = msg));
                        cx.notify();
                    }
                    Err(err) => {
                        this.error = Some(err.clone());
                        toast::error(window, cx, t!("cloud.enroll.failed", error = err));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn strategy_card(
        &self,
        id: &'static str,
        kind: EnrollStrategyKind,
        title: String,
        desc: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = palette(cx);
        let active = self.strategy == kind;
        let active_fg = if ui.is_dark {
            mix(ui.primary, gpui_kit::white(), 0.28)
        } else {
            mix(ui.primary, gpui_kit::black(), 0.18)
        };
        let active_bg = ui.primary.opacity(if ui.is_dark { 0.18 } else { 0.08 });
        let idle_bg = p.surface;
        let idle_border = p.border;
        let hover_bg = p.hover;

        v_flex()
            .id(id)
            .test_support()
            .flex_1()
            .min_w_0()
            .p(px(10.))
            .gap(px(5.))
            .rounded(px(9.))
            .border_1()
            .cursor_pointer()
            .when(active, |d| d.border_color(ui.primary).bg(active_bg))
            .when(!active, |d| {
                d.border_color(idle_border)
                    .bg(idle_bg)
                    .hover(move |s| s.border_color(ui.primary.opacity(0.55)).bg(hover_bg))
            })
            .on_click(cx.listener(move |this, _, _, cx| this.set_strategy(kind, cx)))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active { active_fg } else { ui.text })
                            .child(title),
                    )
                    .when(active, |d| {
                        d.child(
                            Icon::new(IconName::CircleCheck)
                                .size(px(14.))
                                .text_color(ui.primary)
                                .flex_none(),
                        )
                    })
                    .when(!active, |d| {
                        d.child(
                            div()
                                .size(px(14.))
                                .rounded_full()
                                .border_1()
                                .border_color(p.border_strong)
                                .flex_none(),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(ui.text_muted)
                    .child(desc),
            )
    }
}

impl Render for EnrollDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let count = self.instances.len();

        v_flex()
            .id("cloud-enroll-dialog")
            .test_support()
            .gap(px(12.))
            // 顶部待纳管摘要横幅
            .child(banner(
                Tone::Primary,
                IconName::Server,
                None,
                t!("cloud.enroll.summary", count = count),
                cx,
            ))
            // 主机分组策略分节（含 3 张策略卡及按需展开的已有分组选择器）
            .child(
                dialog_section(
                    t!("cloud.enroll.sectionStrategy"),
                    Some(IconName::Folder),
                    cx,
                )
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_stretch()
                        .child(self.strategy_card(
                            "cloud-enroll-strategy-existing",
                            EnrollStrategyKind::Existing,
                            t!("cloud.enroll.strategyExisting"),
                            t!("cloud.enroll.strategyExistingDesc"),
                            cx,
                        ))
                        .child(self.strategy_card(
                            "cloud-enroll-strategy-account",
                            EnrollStrategyKind::ByAccount,
                            t!("cloud.enroll.strategyByAccount"),
                            t!("cloud.enroll.strategyByAccountDesc"),
                            cx,
                        ))
                        .child(self.strategy_card(
                            "cloud-enroll-strategy-region",
                            EnrollStrategyKind::ByAccountRegion,
                            t!("cloud.enroll.strategyByAccountRegion"),
                            t!("cloud.enroll.strategyByAccountRegionDesc"),
                            cx,
                        )),
                )
                .when(self.strategy == EnrollStrategyKind::Existing, |d| {
                    d.child(field(
                        t!("cloud.enroll.targetGroup"),
                        Select::new(&self.group_select),
                        None,
                        cx,
                    ))
                }),
            )
            // SSH 默认连接参数与附加标签分节
            .child(
                dialog_section(
                    t!("cloud.enroll.sectionConfig"),
                    Some(IconName::SquareTerminal),
                    cx,
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_start()
                        .child(
                            field(
                                t!("cloud.enroll.sshUsername"),
                                Input::new(&self.ssh_username_input),
                                None,
                                cx,
                            )
                            .flex_1(),
                        )
                        .child(
                            field(
                                t!("cloud.enroll.sshPort"),
                                Input::new(&self.ssh_port_input),
                                None,
                                cx,
                            )
                            .w(px(110.))
                            .flex_none(),
                        )
                        .child(
                            field(
                                t!("cloud.enroll.authType"),
                                Select::new(&self.auth_select),
                                None,
                                cx,
                            )
                            .w(px(150.))
                            .flex_none(),
                        ),
                )
                .child(field(
                    t!("cloud.enroll.extraTags"),
                    Input::new(&self.extra_tags_input),
                    None,
                    cx,
                )),
            )
            // IP 自动跟随与网络优先级开关卡片（中间带柔和水平分割线）
            .child({
                let weak_follow = cx.entity().downgrade();
                let weak_priv = cx.entity().downgrade();
                subtle_panel(cx)
                    .p(px(12.))
                    .gap(px(10.))
                    .child(switch_row(
                        "cloud-enroll-follow-ip",
                        self.follow_ip,
                        t!("cloud.enroll.followIp"),
                        t!("cloud.enroll.followIpHint"),
                        move |checked, _, cx| {
                            let _ = weak_follow.update(cx, |this, cx| {
                                this.follow_ip = checked;
                                cx.notify();
                            });
                        },
                        cx,
                    ))
                    .child(div().w_full().h(px(1.)).bg(p.border))
                    .child(switch_row(
                        "cloud-enroll-prefer-private",
                        self.prefer_private_ip,
                        t!("cloud.enroll.preferPrivateIp"),
                        t!("cloud.enroll.preferPrivateIpHint"),
                        move |checked, _, cx| {
                            let _ = weak_priv.update(cx, |this, cx| {
                                this.prefer_private_ip = checked;
                                cx.notify();
                            });
                        },
                        cx,
                    ))
            })
            .when_some(self.error.as_ref(), |d, err| {
                d.child(banner(
                    Tone::Danger,
                    IconName::CircleAlert,
                    None,
                    err.clone(),
                    cx,
                ))
            })
            // 底部带细顶边分隔的操作栏
            .child(
                h_flex()
                    .w_full()
                    .pt(px(12.))
                    .border_t_1()
                    .border_color(p.border)
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        Button::new("cloud-enroll-cancel")
                            .label(t!("common.cancel"))
                            .disabled(self.submitting)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("cloud-enroll-submit")
                            .primary()
                            .label(t!("cloud.enroll.confirmCount", count = count))
                            .loading(self.submitting)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}
