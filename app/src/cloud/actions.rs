//! 云管理共享写操作弹窗、生产强确认、快照创建与 CSV 导出辅助。

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::Select;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{CloudDisk, CloudInstance, HostCloudLinkInfo, InstanceAction, InstanceKind};
use ops_i18n::t;

use crate::widgets::choice::{confirmed_value, new_select, Choice, ChoiceSelect};
use crate::widgets::form::{field, mix};
use crate::widgets::toast;

use super::ui::{banner, dialog_section, icon_badge, palette, status_pill, subtle_panel, Tone};
use super::{action_label, is_prod_env, CLOUD_ACCOUNTS_CHANGED_TOPIC, CLOUD_LINKS_CHANGED_TOPIC};

static IN_FLIGHT_INSTANCE_ACTIONS: OnceLock<
    parking_lot::Mutex<BTreeSet<(String, String, String)>>,
> = OnceLock::new();

fn in_flight_action_set() -> &'static parking_lot::Mutex<BTreeSet<(String, String, String)>> {
    IN_FLIGHT_INSTANCE_ACTIONS.get_or_init(|| parking_lot::Mutex::new(BTreeSet::new()))
}

/// 实例生命周期操作的并发互斥守卫：确保同一 `(account_id, region, instance_id)` 同一时间仅执行一个在途写操作。
pub struct InFlightActionGuard {
    keys: Vec<(String, String, String)>,
}

impl Drop for InFlightActionGuard {
    fn drop(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        let mut set = in_flight_action_set().lock();
        for k in &self.keys {
            set.remove(k);
        }
    }
}

/// 从目标列表尝试占锁，返回未在途的目标、RAII 守卫与被跳过数量。
pub fn acquire_in_flight_targets(
    targets: Vec<InstanceActionTarget>,
) -> (
    Vec<InstanceActionTarget>,
    Option<InFlightActionGuard>,
    usize,
) {
    let mut set = in_flight_action_set().lock();
    let mut acquired_targets = Vec::with_capacity(targets.len());
    let mut acquired_keys = Vec::with_capacity(targets.len());
    let mut skipped = 0usize;

    for target in targets {
        let key = (
            target.account_id.clone(),
            target.region.clone(),
            target.instance_id.clone(),
        );
        if set.contains(&key) {
            skipped += 1;
        } else {
            set.insert(key.clone());
            acquired_keys.push(key);
            acquired_targets.push(target);
        }
    }

    let guard = (!acquired_keys.is_empty()).then_some(InFlightActionGuard {
        keys: acquired_keys,
    });
    (acquired_targets, guard, skipped)
}

/// 生命周期操作目标摘要，统一兼容 `CloudInstance` 与资产树 `HostCloudLinkInfo`。
#[derive(Debug, Clone)]
pub struct InstanceActionTarget {
    pub account_id: String,
    pub account_name: String,
    pub env: String,
    pub read_only: bool,
    pub region: String,
    pub instance_id: String,
    pub instance_name: String,
    pub kind: InstanceKind,
    pub gone: bool,
}

impl InstanceActionTarget {
    /// 从缓存云实例与对应只读标志构造操作目标。
    pub fn from_instance(inst: &CloudInstance, account_env: &str, read_only: bool) -> Self {
        let env = if !account_env.trim().is_empty() {
            account_env.trim().to_string()
        } else {
            inst.env.trim().to_string()
        };
        Self {
            account_id: inst.account_id.clone(),
            account_name: inst.account_name.clone(),
            env,
            read_only,
            region: inst.region.clone(),
            instance_id: inst.instance_id.clone(),
            instance_name: inst.name.clone(),
            kind: inst.kind,
            gone: inst.gone,
        }
    }

    /// 从本地主机与云实例关联信息构造操作目标。
    pub fn from_host_link(link: &HostCloudLinkInfo) -> Self {
        Self {
            account_id: link.account_id.clone(),
            account_name: link.account_name.clone(),
            env: link.env.clone(),
            read_only: link.read_only,
            region: link.region.clone(),
            instance_id: link.instance_id.clone(),
            instance_name: link.instance_name.clone(),
            kind: link.kind,
            gone: link.gone,
        }
    }

    fn display_name(&self) -> &str {
        if self.instance_name.trim().is_empty() {
            self.instance_id.as_str()
        } else {
            self.instance_name.trim()
        }
    }
}

/// 生产环境危险操作（停止/重启）强确认弹窗。
///
/// 要求手动输入目标实例名称（单台）或 `CONFIRM`（批量）后才启用确认按钮。
pub struct ProdConfirmDialog {
    title: String,
    description: String,
    expected_text: String,
    targets: Vec<String>,
    pub input: Entity<InputState>,
    on_confirm: Rc<dyn Fn(&mut Window, &mut App)>,
    _sub: Subscription,
}

impl ProdConfirmDialog {
    /// 打开生产账号强确认弹窗。
    pub fn open(
        title: String,
        description: String,
        expected_text: String,
        targets: Vec<String>,
        on_confirm: Rc<dyn Fn(&mut Window, &mut App)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let dialog_title: SharedString = title.clone().into();
        let view = cx.new(|cx| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(expected_text.clone()));
            let sub = cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.try_confirm(window, cx),
                    _ => {}
                },
            );
            Self {
                title,
                description,
                expected_text,
                targets,
                input,
                on_confirm,
                _sub: sub,
            }
        });
        let shown = view.clone();
        let focus_input = view.read(cx).input.clone();
        let need_focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if need_focus.replace(false) {
                focus_input.focus_handle(cx).focus(window, cx);
            }
            dialog
                .title(dialog_title.clone())
                .w(px(520.))
                .overlay_closable(false)
                .child(shown.clone())
        });
        view
    }

    /// 返回当前强确认需要精确输入的口令（供测试校验）。
    pub fn expected_text(&self) -> &str {
        &self.expected_text
    }

    fn is_matched(&self, cx: &App) -> bool {
        self.input.read(cx).value().trim() == self.expected_text
    }

    fn try_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_matched(cx) {
            return;
        }
        window.close_dialog(cx);
        (self.on_confirm)(window, cx);
    }
}

impl Render for ProdConfirmDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let ui = crate::theme::ui(cx);
        let p = palette(cx);
        let matched = self.is_matched(cx);
        let badge_tone_color = if matched { theme.success } else { theme.danger };
        let badge_fg = if ui.is_dark {
            mix(badge_tone_color, gpui_kit::white(), 0.28)
        } else {
            mix(badge_tone_color, gpui_kit::black(), 0.18)
        };

        v_flex()
            .id("cloud-prod-confirm-dialog")
            .test_support()
            .gap(px(12.))
            // 生产环境高危警示横幅
            .child(banner(
                Tone::Danger,
                IconName::TriangleAlert,
                Some(self.title.clone().into()),
                self.description.clone(),
                cx,
            ))
            // 目标实例清单卡片
            .when(!self.targets.is_empty(), |d| {
                d.child(
                    v_flex()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface_subtle)
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .px(px(10.))
                                .py(px(7.))
                                .border_b_1()
                                .border_color(p.border)
                                .bg(p.surface)
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            Icon::new(IconName::Server)
                                                .size(px(13.))
                                                .text_color(theme.danger)
                                                .flex_none(),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(ui.text)
                                                .child(t!("cloud.tab.instances")),
                                        ),
                                )
                                .child(status_pill(
                                    format!("{}", self.targets.len()),
                                    Tone::Danger,
                                    true,
                                    cx,
                                )),
                        )
                        .child(
                            v_flex()
                                .id("cloud-prod-confirm-targets")
                                .max_h(px(128.))
                                .overflow_y_scroll()
                                .gap(px(4.))
                                .p(px(8.))
                                .children(self.targets.iter().map(|line| {
                                    h_flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .px(px(7.))
                                        .py(px(4.))
                                        .rounded(px(6.))
                                        .bg(p.surface)
                                        .child(
                                            div()
                                                .size(px(5.))
                                                .rounded_full()
                                                .bg(theme.danger)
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
                                                .child(line.clone()),
                                        )
                                })),
                        ),
                )
            })
            // 确认口令输入区块与高亮口令徽章
            .child(
                subtle_panel(cx)
                    .p(px(12.))
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .gap(px(8.))
                            .flex_wrap()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ui.text_secondary)
                                    .child(t!(
                                        "cloud.confirm.prodInputPrompt",
                                        target = self.expected_text
                                    )),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .items_center()
                                    .gap(px(4.))
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(badge_tone_color.opacity(0.35))
                                    .bg(badge_tone_color.opacity(0.12))
                                    .font_family(crate::theme::mono_font())
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(badge_fg)
                                    .when(matched, |d| {
                                        d.child(
                                            Icon::new(IconName::Check).size(px(11.)).flex_none(),
                                        )
                                    })
                                    .child(self.expected_text.clone()),
                            ),
                    )
                    .child(
                        div()
                            .id("cloud-confirm-input")
                            .test_support()
                            .child(Input::new(&self.input)),
                    ),
            )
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
                        Button::new("cloud-confirm-cancel")
                            .label(t!("common.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("cloud-confirm-ok")
                            .danger()
                            .label(t!("cloud.confirm.executeAction"))
                            .disabled(!matched)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.try_confirm(window, cx);
                            })),
                    ),
            )
    }
}

/// 根据实例动作与生产环境规则决定直接执行、常规弹窗确认或生产强确认。
pub fn request_lifecycle_targets(
    targets: Vec<InstanceActionTarget>,
    action: InstanceAction,
    on_confirmed: Rc<dyn Fn(Vec<InstanceActionTarget>, InstanceAction, &mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let active: Vec<InstanceActionTarget> = targets.into_iter().filter(|t| !t.gone).collect();
    if active.is_empty() {
        toast::warning(window, cx, t!("cloud.action.noTargets"));
        return;
    }
    let ro_count = active.iter().filter(|t| t.read_only).count();
    let valid: Vec<InstanceActionTarget> = active.into_iter().filter(|t| !t.read_only).collect();
    if valid.is_empty() {
        toast::warning(window, cx, t!("cloud.action.readOnlyDisabledTip"));
        return;
    }
    if ro_count > 0 {
        toast::warning(
            window,
            cx,
            t!("cloud.action.skippedReadOnly", count = ro_count),
        );
    }
    if action == InstanceAction::Start {
        on_confirmed(valid, action, window, cx);
        return;
    }

    let is_prod = valid.iter().any(|t| is_prod_env(&t.env));
    let action_name = action_label(action);

    if is_prod {
        let expected_text = if valid.len() == 1 {
            valid[0].display_name().to_string()
        } else {
            "CONFIRM".to_string()
        };
        let summary_lines: Vec<String> = valid
            .iter()
            .map(|t| {
                let label = if t.instance_name.trim().is_empty() {
                    t.instance_id.clone()
                } else {
                    format!("{} ({})", t.instance_name.trim(), t.instance_id)
                };
                format!("{} · {} · {}", label, t.region, t.account_name)
            })
            .collect();
        let targets_for_ok = valid.clone();
        let title = t!("cloud.confirm.prodTitle", action = action_name.clone());
        let description = t!(
            "cloud.confirm.prodDescription",
            action = action_name,
            count = valid.len()
        );
        ProdConfirmDialog::open(
            title,
            description,
            expected_text,
            summary_lines,
            Rc::new(move |window, cx| {
                on_confirmed(targets_for_ok.clone(), action, window, cx);
            }),
            window,
            cx,
        );
    } else {
        let desc = if valid.len() == 1 {
            t!(
                "cloud.confirm.singleDescription",
                action = action_name.clone(),
                name = valid[0].display_name()
            )
        } else {
            t!(
                "cloud.confirm.batchDescription",
                action = action_name.clone(),
                count = valid.len()
            )
        };
        let targets_for_ok = valid;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let targets_inner = targets_for_ok.clone();
            let cb = on_confirmed.clone();
            alert
                .confirm()
                .title(t!("cloud.confirm.title", action = action_name.clone()))
                .description(desc.clone())
                .show_cancel(true)
                .ok_text(action_name.clone())
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, window, cx| {
                    cb(targets_inner.clone(), action, window, cx);
                    true
                })
        });
    }
}

/// 统一展示批量/单台生命周期动作的执行结果 toast。
pub fn show_action_outcome_toast(
    action: InstanceAction,
    outcome: Result<(usize, Vec<String>), String>,
    window: &mut Window,
    cx: &mut App,
) {
    match outcome {
        Ok((ok_count, errors)) if errors.is_empty() => {
            toast::success(
                window,
                cx,
                t!(
                    "cloud.action.successSummary",
                    action = action_label(action),
                    count = ok_count
                ),
            );
        }
        Ok((ok_count, errors)) => {
            let first_err = errors.first().cloned().unwrap_or_default();
            if ok_count > 0 {
                toast::warning(
                    window,
                    cx,
                    t!(
                        "cloud.action.partialSummary",
                        action = action_label(action),
                        ok = ok_count,
                        fail = errors.len(),
                        error = first_err
                    ),
                );
            } else {
                toast::error(
                    window,
                    cx,
                    t!(
                        "cloud.action.failed",
                        action = action_label(action),
                        error = first_err
                    ),
                );
            }
        }
        Err(err) => {
            toast::error(
                window,
                cx,
                t!(
                    "cloud.action.failed",
                    action = action_label(action),
                    error = err
                ),
            );
        }
    }
}

/// 异步执行目标实例列表的云生命周期动作，具备实例级在途去重，并在完成后通知界面刷新。
pub fn dispatch_instance_actions_async(
    targets: Vec<InstanceActionTarget>,
    action: InstanceAction,
    on_done: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    window: &mut Window,
    cx: &mut App,
) {
    let (targets, Some(guard), skipped) = acquire_in_flight_targets(targets) else {
        toast::warning(window, cx, t!("cloud.action.alreadyInFlight"));
        return;
    };
    if skipped > 0 {
        toast::warning(window, cx, t!("cloud.action.alreadyInFlight"));
    }

    let mut groups: BTreeMap<(String, String, InstanceKind), Vec<String>> = BTreeMap::new();
    for t in targets {
        groups
            .entry((t.account_id, t.region, t.kind))
            .or_default()
            .push(t.instance_id);
    }
    let core = crate::services::core(cx);
    window
        .spawn(cx, async move |cx| {
            let core_exec = core.clone();
            let outcome = ops_core::rt::run_blocking(move || {
                let _in_flight = guard;
                let mut ok_count = 0usize;
                let mut errors: Vec<String> = Vec::new();
                for ((account_id, region, kind), ids) in groups {
                    match ops_cloud::service::execute_instance_action(
                        &core_exec.db,
                        &account_id,
                        &region,
                        kind,
                        &ids,
                        action,
                        "ui",
                    ) {
                        Ok(res) => ok_count += res.instance_ids.len(),
                        Err(err) => errors.push(err.to_string()),
                    }
                }
                (ok_count, errors)
            })
            .await;

            core.events
                .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));

            let _ = cx.update(|window, cx| {
                show_action_outcome_toast(action, outcome, window, cx);
                if let Some(cb) = on_done {
                    cb(window, cx);
                }
            });
        })
        .detach();
}

/// 资产树右键菜单发起生命周期操作前的实时 DB 复检，防止缓存滞后绕过只读/失联或生产环境强确认。
pub fn request_host_link_action_async(
    host_id: String,
    action: InstanceAction,
    window: &mut Window,
    cx: &mut App,
) {
    let core = crate::services::core(cx);
    window
        .spawn(cx, async move |cx| {
            let core_q = core.clone();
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::get_host_cloud_link(&core_q.db, &host_id)
            })
            .await;

            let _ = cx.update(|window, cx| match res {
                Ok(Ok(Some(fresh))) => {
                    if fresh.gone {
                        core.events
                            .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                        toast::warning(window, cx, t!("cloud.action.goneDisabledTip"));
                        return;
                    }
                    if fresh.read_only {
                        core.events
                            .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                        toast::warning(window, cx, t!("cloud.action.readOnlyDisabledTip"));
                        return;
                    }
                    let target = InstanceActionTarget::from_host_link(&fresh);
                    request_lifecycle_targets(
                        vec![target],
                        action,
                        Rc::new(|targets, action, window, cx| {
                            dispatch_instance_actions_async(targets, action, None, window, cx);
                        }),
                        window,
                        cx,
                    );
                }
                Ok(Ok(None)) => {
                    core.events
                        .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                    toast::warning(window, cx, t!("cloud.action.goneDisabledTip"));
                }
                Ok(Err(err)) => {
                    toast::error(
                        window,
                        cx,
                        t!(
                            "cloud.action.failed",
                            action = action_label(action),
                            error = err.to_string()
                        ),
                    );
                }
                Err(err) => {
                    toast::error(
                        window,
                        cx,
                        t!(
                            "cloud.action.failed",
                            action = action_label(action),
                            error = err
                        ),
                    );
                }
            });
        })
        .detach();
}

/// 资产树右键菜单发起创建快照前的实时 DB 复检与能力门控。
pub fn open_snapshot_dialog_for_host_async(host_id: String, window: &mut Window, cx: &mut App) {
    let core = crate::services::core(cx);
    window
        .spawn(cx, async move |cx| {
            let core_q = core.clone();
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::get_host_cloud_link(&core_q.db, &host_id)
            })
            .await;

            let _ = cx.update(|window, cx| match res {
                Ok(Ok(Some(fresh))) => {
                    if fresh.gone {
                        core.events
                            .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                        toast::warning(window, cx, t!("cloud.action.goneDisabledTip"));
                        return;
                    }
                    if fresh.read_only {
                        core.events
                            .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                        toast::warning(window, cx, t!("cloud.action.readOnlyDisabledTip"));
                        return;
                    }
                    if !fresh.provider.capabilities_for_kind(fresh.kind).snapshots {
                        toast::warning(window, cx, t!("cloud.action.snapshotsUnsupported"));
                        return;
                    }
                    SnapshotDialog::open(
                        SnapshotDialogTarget {
                            account_id: fresh.account_id,
                            region: fresh.region,
                            instance_id: fresh.instance_id,
                            instance_name: fresh.instance_name,
                            read_only: fresh.read_only,
                            preselected_disk: None,
                        },
                        None,
                        window,
                        cx,
                    );
                }
                Ok(Ok(None)) => {
                    core.events
                        .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                    toast::warning(window, cx, t!("cloud.action.goneDisabledTip"));
                }
                Ok(Err(err)) => {
                    toast::error(
                        window,
                        cx,
                        t!("common.operationFailed", error = err.to_string()),
                    );
                }
                Err(err) => {
                    toast::error(window, cx, t!("common.operationFailed", error = err));
                }
            });
        })
        .detach();
}

/// 创建云盘快照的参数来源（指定单块云盘或指定实例由弹窗异步加载云盘列表）。
#[derive(Clone)]
pub struct SnapshotDialogTarget {
    pub account_id: String,
    pub region: String,
    pub instance_id: String,
    pub instance_name: String,
    pub read_only: bool,
    pub preselected_disk: Option<CloudDisk>,
}

fn disk_choices(disks: &[CloudDisk]) -> Vec<Choice> {
    disks
        .iter()
        .map(|d| {
            let name_part = if d.name.trim().is_empty() {
                d.disk_id.clone()
            } else {
                format!("{} ({})", d.name.trim(), d.disk_id)
            };
            let label = if d.size_gb > 0 {
                format!("{name_part} · {} GiB", d.size_gb)
            } else {
                name_part
            };
            Choice::new(d.disk_id.clone(), label)
        })
        .collect()
}

/// 创建云盘快照确认弹窗：支持输入备注名并在多云盘场景下选择目标云盘。
pub struct SnapshotDialog {
    target: SnapshotDialogTarget,
    disks: Vec<CloudDisk>,
    disk_select: Entity<ChoiceSelect>,
    selected_disk_id: Option<String>,
    pub name_input: Entity<InputState>,
    loading_disks: bool,
    submitting: bool,
    error: Option<String>,
    on_created: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    _sub: Subscription,
}

impl SnapshotDialog {
    /// 打开创建快照弹窗；若未预选云盘则自动异步加载实例关联云盘列表。
    pub fn open(
        target: SnapshotDialogTarget,
        on_created: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let title: SharedString = t!("cloud.storage.snapshotDialogTitle").into();
        let view = cx.new(|cx| Self::new(target, on_created, window, cx));
        let shown = view.clone();
        let focus_input = view.read(cx).name_input.clone();
        let need_focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if need_focus.replace(false) {
                focus_input.focus_handle(cx).focus(window, cx);
            }
            let is_submitting = shown.read(cx).submitting;
            dialog
                .title(title.clone())
                .w(px(520.))
                .overlay_closable(false)
                .keyboard(!is_submitting)
                .close_button(!is_submitting)
                .child(shown.clone())
        });
        view
    }

    fn new(
        target: SnapshotDialogTarget,
        on_created: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_disks = target
            .preselected_disk
            .clone()
            .into_iter()
            .collect::<Vec<_>>();
        let selected_disk_id = initial_disks.first().map(|d| d.disk_id.clone());
        let selected_str = selected_disk_id.clone().unwrap_or_default();
        let disk_select =
            cx.new(|cx| new_select(disk_choices(&initial_disks), &selected_str, window, cx));
        let name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("cloud.storage.snapshotNamePlaceholder"))
        });

        let sub = cx.subscribe_in(&disk_select, window, |this, _, ev, _, cx| {
            if let Some(val) = confirmed_value(ev) {
                this.selected_disk_id = (!val.is_empty()).then_some(val);
                cx.notify();
            }
        });

        let need_load = initial_disks.is_empty();
        let mut this = Self {
            target,
            disks: initial_disks,
            disk_select,
            selected_disk_id,
            name_input,
            loading_disks: need_load,
            submitting: false,
            error: None,
            on_created,
            _sub: sub,
        };
        if need_load {
            this.load_instance_disks(window, cx);
        }
        this
    }

    fn load_instance_disks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let core = crate::services::core(cx);
        let account_id = self.target.account_id.clone();
        let region = self.target.region.clone();
        let instance_id = self.target.instance_id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::list_disks(&core.db, &account_id, &region, &instance_id)
            })
            .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.loading_disks = false;
                match res {
                    Ok(Ok(disks)) => {
                        this.selected_disk_id = disks.first().map(|d| d.disk_id.clone());
                        let sel = this.selected_disk_id.clone().unwrap_or_default();
                        let choices = disk_choices(&disks);
                        this.disk_select.update(cx, |s, cx| {
                            s.set_items(choices, window, cx);
                            s.set_selected_value(&sel, window, cx);
                        });
                        if disks.is_empty() {
                            this.error = Some(t!("cloud.storage.noDisksFound"));
                        } else {
                            this.error = None;
                        }
                        this.disks = disks;
                    }
                    Ok(Err(err)) => {
                        this.error = Some(err.to_string());
                    }
                    Err(err) => {
                        this.error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 提交创建快照请求到后端服务。
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitting || self.loading_disks {
            return;
        }
        if self.target.read_only {
            self.error = Some(t!("cloud.action.readOnlyDisabledTip"));
            cx.notify();
            return;
        }
        let Some(disk_id) = self.selected_disk_id.clone().filter(|s| !s.is_empty()) else {
            self.error = Some(t!("cloud.storage.noDisksFound"));
            cx.notify();
            return;
        };

        let raw_name = self.name_input.read(cx).value().trim().to_string();
        let snapshot_name = if raw_name.is_empty() {
            format!("manual-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"))
        } else {
            raw_name
        };

        self.error = None;
        self.submitting = true;
        cx.notify();

        let core = crate::services::core(cx);
        let account_id = self.target.account_id.clone();
        let region = self.target.region.clone();
        let disk_id_for_call = disk_id.clone();
        let on_created = self.on_created.clone();

        cx.spawn_in(window, async move |this, cx| {
            let core_call = core.clone();
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::create_snapshot(
                    &core_call.db,
                    &account_id,
                    &region,
                    &disk_id_for_call,
                    &snapshot_name,
                    "ui",
                )
            })
            .await;

            // 快照提交成功后直接刷新业务状态与事件通知，不依赖弹窗 Entity 是否仍存活
            if matches!(res, Ok(Ok(_))) {
                core.events
                    .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));
                let _ = cx.update(|window, cx| {
                    toast::success(
                        window,
                        cx,
                        t!("cloud.storage.snapshotCreated", diskId = disk_id),
                    );
                    if let Some(ref cb) = on_created {
                        cb(window, cx);
                    }
                });
            }

            let _ = this.update_in(cx, |this, window, cx| {
                this.submitting = false;
                match res {
                    Ok(Ok(_op)) => {
                        window.close_dialog(cx);
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        this.error = Some(msg.clone());
                        toast::error(window, cx, t!("common.operationFailed", error = msg));
                        cx.notify();
                    }
                    Err(err) => {
                        this.error = Some(err.clone());
                        toast::error(window, cx, t!("common.operationFailed", error = err));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

impl Render for SnapshotDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = palette(cx);
        let instance_name = if self.target.instance_name.trim().is_empty() {
            self.target.instance_id.clone()
        } else {
            self.target.instance_name.trim().to_string()
        };
        let can_submit = !self.submitting
            && !self.loading_disks
            && !self.target.read_only
            && self
                .selected_disk_id
                .as_deref()
                .is_some_and(|s| !s.is_empty());

        v_flex()
            .id("cloud-snapshot-dialog")
            .test_support()
            .gap(px(12.))
            // 目标实例摘要头卡（带快照图标徽章与区域标签）
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(10.))
                    .p(px(12.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface_subtle)
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .items_center()
                            .gap(px(10.))
                            .child(icon_badge(IconName::Camera, ui.primary, 32.0))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(ui.text)
                                            .truncate()
                                            .child(instance_name),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_family(crate::theme::mono_font())
                                            .text_color(ui.text_muted)
                                            .truncate()
                                            .child(self.target.instance_id.clone()),
                                    ),
                            ),
                    )
                    .child(status_pill(
                        self.target.region.clone(),
                        Tone::Neutral,
                        false,
                        cx,
                    )),
            )
            // 只读账号保护提示
            .when(self.target.read_only, |d| {
                d.child(banner(
                    Tone::Warning,
                    IconName::ShieldAlert,
                    None,
                    t!("cloud.action.readOnlyDisabledTip"),
                    cx,
                ))
            })
            // 云盘选择与快照名称表单区块
            .child(
                dialog_section(
                    t!("cloud.storage.snapshotTargetDisk"),
                    Some(IconName::HardDrive),
                    cx,
                )
                .child(
                    field(
                        t!("cloud.storage.selectDisk"),
                        div()
                            .id("cloud-snapshot-disk-select")
                            .test_support()
                            .child(Select::new(&self.disk_select)),
                        None,
                        cx,
                    )
                    .when(self.loading_disks, |d| {
                        d.child(
                            h_flex()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(11.))
                                .text_color(ui.text_muted)
                                .child(Icon::new(IconName::Loader).size(px(12.)).flex_none())
                                .child(t!("common.loading")),
                        )
                    }),
                )
                .child(field(
                    t!("cloud.storage.snapshotName"),
                    div()
                        .id("cloud-snapshot-name-input")
                        .test_support()
                        .child(Input::new(&self.name_input)),
                    None,
                    cx,
                )),
            )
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
                        Button::new("cloud-snapshot-cancel")
                            .label(t!("common.cancel"))
                            .disabled(self.submitting)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("cloud-snapshot-submit")
                            .primary()
                            .label(t!("cloud.storage.snapshotSubmit"))
                            .loading(self.submitting)
                            .disabled(!can_submit)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit(window, cx);
                            })),
                    ),
            )
    }
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let var = "USERPROFILE";
    #[cfg(not(windows))]
    let var = "HOME";
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// 返回云实例 CSV 导出的候选目录列表（优先下载目录，其次文档目录，最后系统临时目录）。
pub fn candidate_csv_export_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = user_home_dir() {
        dirs.push(home.join("Downloads"));
        dirs.push(home.join("Documents"));
    }
    let tmp = std::env::temp_dir();
    if !dirs.iter().any(|d| d == &tmp) {
        dirs.push(tmp);
    }
    dirs
}

/// 创建用户私有临时子目录（Unix `0o700` 随机名称），避免在共享 `/tmp` 遭遇预置目录或符号链接攻击。
fn create_private_temp_export_dir(base_tmp: &Path) -> Result<PathBuf, String> {
    let builder = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut b = fs::DirBuilder::new();
            b.mode(0o700);
            b
        }
        #[cfg(not(unix))]
        {
            fs::DirBuilder::new()
        }
    };
    for _ in 0..16 {
        let sub = base_tmp.join(format!("opsbatch-export-{}", uuid::Uuid::new_v4().simple()));
        match builder.create(&sub) {
            Ok(()) => return Ok(sub),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(t!(
                    "cloud.action.exportCreateDirFailed",
                    path = sub.display().to_string(),
                    error = e.to_string()
                ));
            }
        }
    }
    Err(t!(
        "cloud.action.exportCreateDirFailed",
        path = base_tmp.display().to_string(),
        error = "无法创建唯一私有导出子目录"
    ))
}

/// 将云实例列表写入指定目录的唯一 CSV 文件（使用 `create_new(true)` + Unix `0o600` 防止符号链接与 TOCTOU 覆写）。
pub fn write_instances_csv_to_dir(
    instances: &[CloudInstance],
    dir: &Path,
) -> Result<PathBuf, String> {
    let sys_tmp = std::env::temp_dir();
    let effective_dir = if dir == sys_tmp {
        create_private_temp_export_dir(&sys_tmp)?
    } else {
        if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(t!(
                "cloud.action.exportCreateDirFailed",
                path = dir.display().to_string(),
                error = "拒绝向符号链接目录写入导出文件"
            ));
        }
        fs::create_dir_all(dir).map_err(|e| {
            t!(
                "cloud.action.exportCreateDirFailed",
                path = dir.display().to_string(),
                error = e.to_string()
            )
        })?;
        dir.to_path_buf()
    };

    let content = ops_cloud::service::export_instances_csv(instances);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();

    for attempt in 0usize..128 {
        let candidate = if attempt == 0 {
            effective_dir.join(format!("opsbatch-cloud-instances-{stamp}.csv"))
        } else {
            effective_dir.join(format!("opsbatch-cloud-instances-{stamp}-{attempt}.csv"))
        };
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);

        match opts.open(&candidate) {
            Ok(mut file) => {
                if let Err(e) = file
                    .write_all(content.as_bytes())
                    .and_then(|()| file.sync_all())
                {
                    let _ = fs::remove_file(&candidate);
                    return Err(t!(
                        "cloud.action.exportWriteFailed",
                        path = candidate.display().to_string(),
                        error = e.to_string()
                    ));
                }
                let meta = fs::symlink_metadata(&candidate).map_err(|e| {
                    t!(
                        "cloud.action.exportVerifyFailed",
                        path = candidate.display().to_string(),
                        error = e.to_string()
                    )
                })?;
                if !meta.is_file() {
                    return Err(t!(
                        "cloud.action.exportNotFile",
                        path = candidate.display().to_string()
                    ));
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(t!(
                    "cloud.action.exportWriteFailed",
                    path = candidate.display().to_string(),
                    error = e.to_string()
                ));
            }
        }
    }

    Err(t!(
        "cloud.action.exportWriteFailed",
        path = effective_dir.display().to_string(),
        error = "重试生成唯一 CSV 文件名次数已达上限"
    ))
}

/// 将云实例列表导出为 CSV 文件：优先使用显式目录，否则依次探测下载/文档/临时目录中的首个可写目录。
pub fn export_instances_csv_file(
    instances: &[CloudInstance],
    preferred_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(dir) = preferred_dir {
        return write_instances_csv_to_dir(instances, dir);
    }
    let mut last_err = String::new();
    for dir in candidate_csv_export_dirs() {
        match write_instances_csv_to_dir(instances, &dir) {
            Ok(path) => return Ok(path),
            Err(err) => last_err = err,
        }
    }
    Err(if last_err.is_empty() {
        t!("cloud.action.exportNoWritableDir")
    } else {
        last_err
    })
}
