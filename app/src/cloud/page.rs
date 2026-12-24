//! 多云管理一级工作区页面：左侧账号栏 + 右侧六页签（概览 / 实例 / 轻量服务器 / 安全组 / 云盘快照 / 操作记录）。

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, WindowExt as _};
use gpui_kit::*;
use ops_cloud::{
    CloudAccount, CloudDisk, CloudInstance, IngressRuleRequest, InstanceAction, InstanceKind,
    ProviderKind, SecurityGroup, TempSecurityRule,
};
use ops_i18n::t;

use crate::stores::assets::AssetsStore;
use crate::widgets::choice::{confirmed_value, new_select, Choice, ChoiceSelect};
use crate::widgets::toast;

use super::account_dialog::AccountDialog;
use super::actions::{
    acquire_in_flight_targets, export_instances_csv_file, request_lifecycle_targets,
    show_action_outcome_toast, InstanceActionTarget, SnapshotDialog, SnapshotDialogTarget,
};
use super::enroll_dialog::EnrollDialog;
use super::store::{
    CloudStore, CloudStoreEvent, CloudTab, EnrolledFilter, InstanceGroup, InstanceKey,
};
use super::{env_label, provider_label, CLOUD_ACCOUNTS_CHANGED_TOPIC, CLOUD_LINKS_CHANGED_TOPIC};

/// `CloudPage` 向 `Workbench` 发射的跨页面协同事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudPageEvent {
    /// 请求在终端或远程桌面窗口中打开已纳管主机。
    OpenHost(String),
    /// 纳管或 IP 跟随同步改变了主机或分组数据，通知资产树刷新。
    AssetsChanged,
}

/// 安全组一键放行端口快捷选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SgPortPreset {
    Port22,
    Port3389,
    Custom,
}

fn encode_instance_key(key: &InstanceKey) -> String {
    format!("{}\t{}\t{}", key.0, key.1, key.2)
}

fn decode_instance_key(raw: &str) -> Option<InstanceKey> {
    let mut parts = raw.splitn(3, '\t');
    let account_id = parts.next()?.to_string();
    let region = parts.next()?.to_string();
    let instance_id = parts.next()?.to_string();
    if account_id.is_empty() || region.is_empty() || instance_id.is_empty() {
        return None;
    }
    Some((account_id, region, instance_id))
}

fn target_instance_choices(instances: &[&CloudInstance]) -> Vec<Choice> {
    if instances.is_empty() {
        return vec![Choice::new("", t!("cloud.sg.selectInstancePlaceholder"))];
    }
    instances
        .iter()
        .map(|inst| {
            let key = encode_instance_key(&CloudStore::instance_key(inst));
            let name = if inst.name.trim().is_empty() {
                inst.instance_id.as_str()
            } else {
                inst.name.trim()
            };
            let label = format!("{} ({} · {})", name, inst.instance_id, inst.region);
            Choice::new(key, label)
        })
        .collect()
}

fn security_group_choices(groups: &[SecurityGroup]) -> Vec<Choice> {
    if groups.is_empty() {
        return vec![Choice::new("", t!("cloud.sg.noTargetGroup"))];
    }
    groups
        .iter()
        .map(|sg| {
            let label = if sg.name.trim().is_empty() || sg.name.trim() == sg.id {
                sg.id.clone()
            } else {
                format!("{} ({})", sg.name.trim(), sg.id)
            };
            Choice::new(sg.id.clone(), label)
        })
        .collect()
}

/// 构造支持余额查询的云账号下拉选项列表。
fn billable_account_choices(accounts: &[&CloudAccount]) -> Vec<Choice> {
    if accounts.is_empty() {
        return vec![Choice::new("", t!("cloud.billing.noAccounts"))];
    }
    accounts
        .iter()
        .map(|acc| {
            Choice::new(
                acc.id.clone(),
                format!("{} ({})", acc.name, provider_label(acc.provider)),
            )
        })
        .collect()
}

/// 格式化金额数值（保留两位小数；缺失时返回占位符）。
pub(super) fn format_billing_amount(val: Option<f64>) -> String {
    match val {
        Some(v) if v.is_finite() => format!("{v:.2}"),
        _ => "—".to_string(),
    }
}

/// 多云管理主视图组件。
pub struct CloudPage {
    pub(super) store: Entity<CloudStore>,
    assets: Entity<AssetsStore>,
    pub(super) search_input: Entity<InputState>,
    pub(super) region_select: Entity<ChoiceSelect>,
    pub(super) status_select: Entity<ChoiceSelect>,
    pub(super) env_select: Entity<ChoiceSelect>,
    pub(super) enrolled_select: Entity<ChoiceSelect>,
    pub(super) sg_instance_select: Entity<ChoiceSelect>,
    pub(super) storage_instance_select: Entity<ChoiceSelect>,
    pub(super) billing_account_select: Entity<ChoiceSelect>,
    pub(super) billing_selected_account_id: Option<String>,
    pub(super) sg_group_select: Entity<ChoiceSelect>,
    pub(super) sg_selected_group_id: Option<String>,
    pub(super) sg_port_preset: SgPortPreset,
    pub sg_port_input: Entity<InputState>,
    pub(super) sg_ttl_minutes: u32,
    pub sg_cidr_input: Entity<InputState>,
    pub sg_desc_input: Entity<InputState>,
    pub(super) sg_detecting_ip: bool,
    pub(super) sg_submitting: bool,
    pub(super) sg_revoking_id: Option<String>,
    pub(super) exporting_csv: bool,
    _subs: Vec<Subscription>,
    _events_task: Option<Task<()>>,
}

impl EventEmitter<CloudPageEvent> for CloudPage {}

fn status_filter_choices() -> Vec<Choice> {
    vec![
        Choice::new("", t!("cloud.filter.allStatus")),
        Choice::new("running", t!("cloud.status.running")),
        Choice::new("stopped", t!("cloud.status.stopped")),
        Choice::new("gone", t!("cloud.status.gone")),
    ]
}

fn enrolled_filter_choices() -> Vec<Choice> {
    vec![
        Choice::new("all", t!("cloud.filter.allEnrolled")),
        Choice::new("enrolled", t!("cloud.enrolled.yes")),
        Choice::new("unenrolled", t!("cloud.enrolled.no")),
    ]
}

fn region_filter_choices(regions: &[String]) -> Vec<Choice> {
    let mut out = vec![Choice::new("", t!("cloud.filter.allRegions"))];
    for r in regions {
        out.push(Choice::new(r.clone(), r.clone()));
    }
    out
}

fn env_filter_choices(envs: &[String]) -> Vec<Choice> {
    let mut out = vec![Choice::new("", t!("cloud.filter.allEnvs"))];
    for e in envs {
        out.push(Choice::new(e.clone(), env_label(e)));
    }
    out
}

impl CloudPage {
    /// 构建 `CloudPage` 并立即触发 `CloudStore::reload`。
    pub fn new(assets: Entity<AssetsStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = cx.new(|cx| {
            let mut s = CloudStore::new();
            s.reload(cx);
            s
        });
        Self::with_store(store, assets, window, cx)
    }

    /// 使用外部注入的 `CloudStore` 构造页面（方便无头集成测试共享 Store）。
    pub fn with_store(
        store: Entity<CloudStore>,
        assets: Entity<AssetsStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("cloud.filter.searchPlaceholder"))
        });

        let (
            init_regions,
            init_envs,
            init_targets,
            init_target_val,
            init_sgs,
            init_sg_id,
            init_billing_choices,
            init_billing_acc_id,
        ) = {
            let s = store.read(cx);
            let targets: Vec<Choice> = target_instance_choices(&s.available_target_instances());
            let target_val = s
                .current_target_instance()
                .map(|i| encode_instance_key(&CloudStore::instance_key(i)))
                .unwrap_or_default();
            let sg_choices = security_group_choices(&s.security_groups);
            let sg_id = s.security_groups.first().map(|g| g.id.clone());
            let billable = s.billable_accounts();
            let billing_choices = billable_account_choices(&billable);
            let billing_acc_id = billable.first().map(|a| a.id.clone());
            (
                s.available_regions(),
                s.available_envs(),
                targets,
                target_val,
                sg_choices,
                sg_id,
                billing_choices,
                billing_acc_id,
            )
        };
        let region_select =
            cx.new(|cx| new_select(region_filter_choices(&init_regions), "", window, cx));
        let status_select = cx.new(|cx| new_select(status_filter_choices(), "", window, cx));
        let env_select = cx.new(|cx| new_select(env_filter_choices(&init_envs), "", window, cx));
        let enrolled_select = cx.new(|cx| new_select(enrolled_filter_choices(), "all", window, cx));
        let sg_instance_select =
            cx.new(|cx| new_select(init_targets.clone(), &init_target_val, window, cx));
        let storage_instance_select =
            cx.new(|cx| new_select(init_targets, &init_target_val, window, cx));
        let billing_account_select = cx.new(|cx| {
            new_select(
                init_billing_choices,
                init_billing_acc_id.as_deref().unwrap_or(""),
                window,
                cx,
            )
        });
        let sg_group_select =
            cx.new(|cx| new_select(init_sgs, init_sg_id.as_deref().unwrap_or(""), window, cx));
        let sg_port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("22")
                .default_value("22")
        });
        let sg_cidr_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("cloud.sg.cidrPlaceholder")));
        let sg_desc_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("cloud.sg.descPlaceholder")));

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |_, _, cx| cx.notify()));
        subs.push(cx.subscribe_in(
            &store,
            window,
            |this, store, ev: &CloudStoreEvent, window, cx| match ev {
                CloudStoreEvent::Reloaded => {
                    this.sync_filter_select_options(store, window, cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &search_input,
            window,
            |this, input, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    let q = input.read(cx).value().to_string();
                    this.store.update(cx, |s, cx| s.set_query(q, cx));
                }
            },
        ));
        subs.push(
            cx.subscribe_in(&region_select, window, |this, _, ev, _, cx| {
                if let Some(v) = confirmed_value(ev) {
                    let next = (!v.is_empty()).then_some(v);
                    this.store.update(cx, |s, cx| s.set_region_filter(next, cx));
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&status_select, window, |this, _, ev, _, cx| {
                if let Some(v) = confirmed_value(ev) {
                    let next = (!v.is_empty()).then_some(v);
                    this.store.update(cx, |s, cx| s.set_status_filter(next, cx));
                }
            }),
        );
        subs.push(cx.subscribe_in(&env_select, window, |this, _, ev, _, cx| {
            if let Some(v) = confirmed_value(ev) {
                let next = (!v.is_empty()).then_some(v);
                this.store.update(cx, |s, cx| s.set_env_filter(next, cx));
            }
        }));
        subs.push(
            cx.subscribe_in(&enrolled_select, window, |this, _, ev, _, cx| {
                if let Some(v) = confirmed_value(ev) {
                    let mode = match v.as_str() {
                        "enrolled" => EnrolledFilter::Enrolled,
                        "unenrolled" => EnrolledFilter::Unenrolled,
                        _ => EnrolledFilter::All,
                    };
                    this.store
                        .update(cx, |s, cx| s.set_enrolled_filter(mode, cx));
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&sg_instance_select, window, |this, _, ev, _, cx| {
                if let Some(v) = confirmed_value(ev) {
                    let key = decode_instance_key(&v);
                    this.store.update(cx, |s, cx| {
                        s.select_target_instance(key, cx);
                        let supports_sg = s.current_target_instance().is_none_or(|inst| {
                            inst.provider
                                .capabilities_for_kind(inst.kind)
                                .security_groups
                        });
                        if supports_sg {
                            s.load_security_groups(cx);
                        }
                    });
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&storage_instance_select, window, |this, _, ev, _, cx| {
                if let Some(v) = confirmed_value(ev) {
                    let key = decode_instance_key(&v);
                    this.store.update(cx, |s, cx| {
                        s.select_target_instance(key, cx);
                        let supports_snap = s.current_target_instance().is_none_or(|inst| {
                            inst.provider.capabilities_for_kind(inst.kind).snapshots
                        });
                        if supports_snap {
                            s.load_storage(cx);
                        }
                    });
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&sg_group_select, window, |this, _, ev, _, cx| {
                if let Some(v) = confirmed_value(ev) {
                    this.sg_selected_group_id = (!v.is_empty()).then_some(v);
                    cx.notify();
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&billing_account_select, window, |this, _, ev, _, cx| {
                if let Some(v) = confirmed_value(ev) {
                    this.billing_selected_account_id = (!v.is_empty()).then_some(v);
                    cx.notify();
                }
            }),
        );
        subs.push(cx.subscribe_in(
            &sg_port_input,
            window,
            |this, input, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    let val = input.read(cx).value().trim().to_string();
                    this.sg_port_preset = match val.as_str() {
                        "22" => SgPortPreset::Port22,
                        "3389" => SgPortPreset::Port3389,
                        _ => SgPortPreset::Custom,
                    };
                    cx.notify();
                }
            },
        ));

        let _events_task = cx
            .try_global::<crate::services::Services>()
            .map(|services| {
                let rx = services.core.events.subscribe(CLOUD_ACCOUNTS_CHANGED_TOPIC);
                cx.spawn(async move |this, cx| {
                    while rx.recv_async().await.is_ok() {
                        if this
                            .update(cx, |this, cx| {
                                this.store.update(cx, |s, cx| s.reload(cx));
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
            });

        Self {
            store,
            assets,
            search_input,
            region_select,
            status_select,
            env_select,
            enrolled_select,
            sg_instance_select,
            storage_instance_select,
            billing_account_select,
            billing_selected_account_id: init_billing_acc_id,
            sg_group_select,
            sg_selected_group_id: init_sg_id,
            sg_port_preset: SgPortPreset::Port22,
            sg_port_input,
            sg_ttl_minutes: 240,
            sg_cidr_input,
            sg_desc_input,
            sg_detecting_ip: false,
            sg_submitting: false,
            sg_revoking_id: None,
            exporting_csv: false,
            _subs: subs,
            _events_task,
        }
    }

    /// 返回内部的 `CloudStore` 实体句柄（供测试与外部交互）。
    pub fn store(&self) -> &Entity<CloudStore> {
        &self.store
    }

    /// 返回搜索框实体句柄（供测试直接输入过滤词）。
    pub fn search_input(&self) -> &Entity<InputState> {
        &self.search_input
    }

    fn sync_filter_select_options(
        &mut self,
        store: &Entity<CloudStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (
            regions,
            envs,
            cur_region,
            cur_env,
            target_choices,
            target_val,
            sg_choices,
            sg_ids,
            billing_choices,
            billable_ids,
        ) = {
            let s = store.read(cx);
            let target_choices = target_instance_choices(&s.available_target_instances());
            let target_val = s
                .current_target_instance()
                .map(|i| encode_instance_key(&CloudStore::instance_key(i)))
                .unwrap_or_default();
            let sg_choices = security_group_choices(&s.security_groups);
            let sg_ids: Vec<String> = s.security_groups.iter().map(|g| g.id.clone()).collect();
            let billable = s.billable_accounts();
            let billing_choices = billable_account_choices(&billable);
            let billable_ids: Vec<String> = billable.iter().map(|a| a.id.clone()).collect();
            (
                s.available_regions(),
                s.available_envs(),
                s.region_filter.clone().unwrap_or_default(),
                s.env_filter.clone().unwrap_or_default(),
                target_choices,
                target_val,
                sg_choices,
                sg_ids,
                billing_choices,
                billable_ids,
            )
        };
        self.region_select.update(cx, |s, cx| {
            s.set_items(region_filter_choices(&regions), window, cx);
            s.set_selected_value(&cur_region, window, cx);
        });
        self.env_select.update(cx, |s, cx| {
            s.set_items(env_filter_choices(&envs), window, cx);
            s.set_selected_value(&cur_env, window, cx);
        });
        self.sg_instance_select.update(cx, |s, cx| {
            s.set_items(target_choices.clone(), window, cx);
            s.set_selected_value(&target_val, window, cx);
        });
        self.storage_instance_select.update(cx, |s, cx| {
            s.set_items(target_choices, window, cx);
            s.set_selected_value(&target_val, window, cx);
        });
        let next_billing_id = self
            .billing_selected_account_id
            .as_ref()
            .filter(|id| billable_ids.contains(id))
            .cloned()
            .or_else(|| billable_ids.first().cloned());
        self.billing_selected_account_id = next_billing_id.clone();
        let billing_sel_val = next_billing_id.unwrap_or_default();
        self.billing_account_select.update(cx, |s, cx| {
            s.set_items(billing_choices, window, cx);
            s.set_selected_value(&billing_sel_val, window, cx);
        });
        let next_sg_id = self
            .sg_selected_group_id
            .as_ref()
            .filter(|id| sg_ids.contains(id))
            .cloned()
            .or_else(|| sg_ids.first().cloned());
        self.sg_selected_group_id = next_sg_id.clone();
        let sg_sel_val = next_sg_id.unwrap_or_default();
        self.sg_group_select.update(cx, |s, cx| {
            s.set_items(sg_choices, window, cx);
            s.set_selected_value(&sg_sel_val, window, cx);
        });
    }

    pub(super) fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.clear_filters(cx));
        self.search_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.region_select
            .update(cx, |s, cx| s.set_selected_value(&String::new(), window, cx));
        self.status_select
            .update(cx, |s, cx| s.set_selected_value(&String::new(), window, cx));
        self.env_select
            .update(cx, |s, cx| s.set_selected_value(&String::new(), window, cx));
        self.enrolled_select.update(cx, |s, cx| {
            s.set_selected_value(&"all".to_string(), window, cx)
        });
    }

    pub(super) fn open_add_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        AccountDialog::open(self.store.clone(), None, window, cx);
    }

    pub(super) fn open_edit_account(
        &mut self,
        account: CloudAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        AccountDialog::open(self.store.clone(), Some(account), window, cx);
    }

    pub(super) fn open_enroll_dialog(
        &mut self,
        instances: Vec<CloudInstance>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<CloudInstance> = instances.into_iter().filter(|i| !i.gone).collect();
        if targets.is_empty() {
            toast::warning(window, cx, t!("cloud.enroll.noValidTargets"));
            return;
        }
        let weak = cx.entity().downgrade();
        let on_enrolled: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(move |_, cx| {
            let _ = weak.update(cx, |_, cx| cx.emit(CloudPageEvent::AssetsChanged));
        });
        EnrollDialog::open(
            self.store.clone(),
            self.assets.clone(),
            targets,
            on_enrolled,
            window,
            cx,
        );
    }

    /// 触发单账号或全局同步。
    pub fn sync_scope(
        &mut self,
        account_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        {
            let store = self.store.read(cx);
            if store.syncing {
                return;
            }
            if let Some(ref aid) = account_id {
                if store.account_for(aid).is_some_and(|a| !a.enabled) {
                    toast::warning(window, cx, t!("cloud.sync.disabledAccountTip"));
                    return;
                }
            } else if store.accounts.is_empty() || store.accounts.iter().all(|a| !a.enabled) {
                toast::warning(window, cx, t!("cloud.sync.disabledAccountTip"));
                return;
            }
        }
        self.store.update(cx, |s, cx| {
            s.syncing = true;
            cx.notify();
        });
        let core = crate::services::core(cx);
        let store = self.store.clone();
        let assets = self.assets.clone();
        cx.spawn_in(window, async move |this, cx| {
            let core_sync = core.clone();
            let res = ops_core::rt::run_blocking(move || match account_id {
                Some(id) => ops_cloud::service::sync_account(&core_sync.db, &id),
                None => ops_cloud::service::sync_all_accounts(&core_sync.db),
            })
            .await;

            // 先于页面存活检查发射全局通知并更新核心状态，确保最小化到托盘或切换页面也不漏刷新
            let mut assets_need_reload = false;
            if let Ok(Ok(ref summary)) = res {
                core.events
                    .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));
                if summary.updated_host_ips > 0 || summary.marked_gone > 0 {
                    assets_need_reload = true;
                    core.events
                        .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                }
            }

            let summary_opt = res.as_ref().ok().and_then(|r| r.as_ref().ok()).cloned();
            let _ = cx.update(|window, cx| {
                store.update(cx, |s, cx| {
                    s.syncing = false;
                    if let Some(ref summary) = summary_opt {
                        s.last_sync_summary = Some(summary.clone());
                    }
                    cx.notify();
                });

                match &res {
                    Ok(Ok(summary)) => {
                        if summary.errors.is_empty() {
                            toast::success(
                                window,
                                cx,
                                t!(
                                    "cloud.sync.successSummary",
                                    total = summary.total_instances,
                                    regions = summary.synced_regions
                                ),
                            );
                        } else {
                            let first_err = summary
                                .errors
                                .first()
                                .map(|e| e.message.clone())
                                .unwrap_or_default();
                            toast::warning(
                                window,
                                cx,
                                t!(
                                    "cloud.sync.partialSummary",
                                    total = summary.total_instances,
                                    errors = summary.errors.len(),
                                    detail = first_err
                                ),
                            );
                        }
                    }
                    Ok(Err(err)) => {
                        toast::error(window, cx, t!("cloud.sync.failed", error = err.to_string()));
                    }
                    Err(err) => {
                        toast::error(window, cx, t!("cloud.sync.failed", error = err));
                    }
                }
                store.update(cx, |s, cx| s.reload(cx));
            });

            if assets_need_reload {
                let emitted = this
                    .update_in(cx, |_, _, cx| cx.emit(CloudPageEvent::AssetsChanged))
                    .is_ok();
                if !emitted {
                    let _ = cx.update(|_, cx| {
                        assets.update(cx, |s, cx| s.reload(cx));
                    });
                }
            }
        })
        .detach();
    }

    pub(super) fn test_account(
        &mut self,
        account_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let core = crate::services::core(cx);
        cx.spawn_in(window, async move |_, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::test_account_connection(&core.db, &account_id)
            })
            .await;
            let _ = cx.update(|window, cx| match res {
                Ok(Ok(identity)) => toast::success(
                    window,
                    cx,
                    t!("cloud.account.testSuccess", accountId = identity.account_id),
                ),
                Ok(Err(err)) => {
                    toast::error(window, cx, t!("cloud.account.testFailed", error = err))
                }
                Err(err) => toast::error(window, cx, t!("cloud.account.testFailed", error = err)),
            });
        })
        .detach();
    }

    fn delete_account_by_id(
        &mut self,
        account_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let core = crate::services::core(cx);
        let store = self.store.clone();
        let assets = self.assets.clone();
        cx.spawn_in(window, async move |this, cx| {
            let core_del = core.clone();
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::delete_account(&core_del.db, &account_id)
            })
            .await;
            let deleted_ok = matches!(res, Ok(Ok(())));
            if deleted_ok {
                core.events
                    .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));
                core.events
                    .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
            }
            let _ = cx.update(|window, cx| match res {
                Ok(Ok(())) => {
                    toast::success(window, cx, t!("cloud.account.deleted"));
                    store.update(cx, |s, cx| s.reload(cx));
                }
                Ok(Err(err)) => toast::error(
                    window,
                    cx,
                    t!("common.deleteFailed", error = err.to_string()),
                ),
                Err(err) => {
                    toast::error(window, cx, t!("common.deleteFailed", error = err));
                }
            });
            if deleted_ok {
                let emitted = this
                    .update_in(cx, |_, _, cx| cx.emit(CloudPageEvent::AssetsChanged))
                    .is_ok();
                if !emitted {
                    let _ = cx.update(|_, cx| {
                        assets.update(cx, |s, cx| s.reload(cx));
                    });
                }
            }
        })
        .detach();
    }

    pub(super) fn confirm_delete_account(
        &mut self,
        account: CloudAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_rules = {
            let core = crate::services::core(cx);
            ops_cloud::service::count_active_temp_rules_for_account(&core.db, &account.id)
                .unwrap_or(0)
        };
        if active_rules > 0 {
            toast::warning(
                window,
                cx,
                format!(
                    "账号「{}」仍有 {} 条未撤销的临时安全组放行规则，请先在安全组页撤销后再删除账号以免云端规则失管",
                    account.name, active_rules
                ),
            );
            return;
        }
        let weak = cx.entity().downgrade();
        let name = account.name.clone();
        let id = account.id.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            let id = id.clone();
            alert
                .confirm()
                .title(t!("cloud.account.deleteTitle"))
                .description(t!("cloud.account.deleteConfirm", name = name.clone()))
                .show_cancel(true)
                .ok_text(t!("common.delete"))
                .cancel_text(t!("common.cancel"))
                .on_ok(move |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.delete_account_by_id(id.clone(), window, cx);
                    });
                    true
                })
        });
    }

    /// 发起实例生命周期操作（开机直接执行；停止/重启按是否涉及生产环境账号决定常规确认或强确认）。
    pub fn request_instance_action(
        &mut self,
        instances: Vec<CloudInstance>,
        action: InstanceAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<InstanceActionTarget> = {
            let s = self.store.read(cx);
            instances
                .iter()
                .filter(|i| !i.gone)
                .map(|i| {
                    let acc = s.account_for(&i.account_id);
                    let acc_env = acc.map(|a| a.env.as_str()).unwrap_or("");
                    let ro = acc.is_some_and(|a| a.read_only);
                    InstanceActionTarget::from_instance(i, acc_env, ro)
                })
                .collect()
        };
        let weak = cx.entity().downgrade();
        request_lifecycle_targets(
            targets,
            action,
            Rc::new(move |confirmed, action, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.execute_instance_action_targets(confirmed, action, window, cx);
                });
            }),
            window,
            cx,
        );
    }

    fn execute_instance_action_targets(
        &mut self,
        targets: Vec<InstanceActionTarget>,
        action: InstanceAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).busy_action {
            return;
        }
        let (targets, Some(guard), skipped) = acquire_in_flight_targets(targets) else {
            toast::warning(window, cx, t!("cloud.action.alreadyInFlight"));
            return;
        };
        if skipped > 0 {
            toast::warning(window, cx, t!("cloud.action.alreadyInFlight"));
        }

        let mut groups: BTreeMap<(String, String, InstanceKind), Vec<String>> = BTreeMap::new();
        let mut batch_caps: BTreeMap<String, bool> = BTreeMap::new();
        {
            let s = self.store.read(cx);
            for inst in targets {
                batch_caps
                    .entry(inst.account_id.clone())
                    .or_insert_with(|| {
                        s.account_for(&inst.account_id)
                            .is_none_or(|acc| acc.provider.capabilities().batch_action)
                    });
                groups
                    .entry((inst.account_id, inst.region, inst.kind))
                    .or_default()
                    .push(inst.instance_id);
            }
        }

        self.store.update(cx, |s, cx| {
            s.busy_action = true;
            cx.notify();
        });

        let core = crate::services::core(cx);
        let store = self.store.clone();
        cx.spawn_in(window, async move |_, cx| {
            let core_exec = core.clone();
            let outcome = ops_core::rt::run_blocking(move || {
                let _in_flight = guard;
                let mut ok_count = 0usize;
                let mut errors: Vec<String> = Vec::new();
                for ((account_id, region, kind), ids) in groups {
                    let supports_batch = batch_caps.get(&account_id).copied().unwrap_or(true);
                    if supports_batch || ids.len() <= 1 {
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
                    } else {
                        // 不支持原生批量接口的厂商（如 GCP / Azure / DigitalOcean / Linode）按单台顺序执行
                        for id in ids {
                            match ops_cloud::service::execute_instance_action(
                                &core_exec.db,
                                &account_id,
                                &region,
                                kind,
                                std::slice::from_ref(&id),
                                action,
                                "ui",
                            ) {
                                Ok(res) => ok_count += res.instance_ids.len(),
                                Err(err) => errors.push(err.to_string()),
                            }
                        }
                    }
                }
                (ok_count, errors)
            })
            .await;

            core.events
                .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));

            let _ = cx.update(|window, cx| {
                store.update(cx, |s, cx| {
                    s.busy_action = false;
                    cx.notify();
                });

                show_action_outcome_toast(action, outcome, window, cx);
                store.update(cx, |s, cx| s.reload(cx));
            });
        })
        .detach();
    }

    /// 导出当前页签可见实例列表到下载/文档目录的 CSV 文件。
    pub fn export_visible_csv(
        &mut self,
        group: InstanceGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.exporting_csv {
            return;
        }
        let (instances, preferred_dir): (Vec<CloudInstance>, Option<std::path::PathBuf>) = {
            let s = self.store.read(cx);
            (
                s.filtered_instances(group).into_iter().cloned().collect(),
                s.export_dir_override().cloned(),
            )
        };
        if instances.is_empty() {
            toast::warning(window, cx, t!("cloud.action.noTargets"));
            return;
        }
        self.exporting_csv = true;
        cx.notify();

        let store = self.store.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                export_instances_csv_file(&instances, preferred_dir.as_deref())
            })
            .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.exporting_csv = false;
                match res {
                    Ok(Ok(path)) => {
                        let path_str = path.display().to_string();
                        store.update(cx, |s, cx| {
                            s.last_exported_csv_path = Some(path);
                            cx.notify();
                        });
                        toast::success(
                            window,
                            cx,
                            t!("cloud.action.exportSuccess", path = path_str),
                        );
                    }
                    Ok(Err(err)) => {
                        toast::error(window, cx, t!("cloud.action.exportFailed", error = err));
                    }
                    Err(err) => {
                        toast::error(window, cx, t!("cloud.action.exportFailed", error = err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切换安全组快捷端口选项，并同步填充到端口输入框。
    pub(super) fn select_port_preset(
        &mut self,
        preset: SgPortPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sg_port_preset = preset;
        let next = match preset {
            SgPortPreset::Port22 => Some("22"),
            SgPortPreset::Port3389 => Some("3389"),
            SgPortPreset::Custom => None,
        };
        if let Some(val) = next {
            self.sg_port_input
                .update(cx, |s, cx| s.set_value(val.to_string(), window, cx));
        } else {
            self.sg_port_input.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// 探测本机出口公网 IPv4 并填充到 CIDR 输入框。
    pub(super) fn detect_local_ip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sg_detecting_ip {
            return;
        }
        self.sg_detecting_ip = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let res = ops_core::rt::run_blocking(ops_cloud::service::detect_local_public_ip).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sg_detecting_ip = false;
                match res {
                    Ok(Ok(cidr)) => {
                        this.sg_cidr_input
                            .update(cx, |s, cx| s.set_value(cidr.clone(), window, cx));
                        toast::success(window, cx, t!("cloud.sg.detectSuccess", cidr = cidr));
                    }
                    Ok(Err(err)) => {
                        toast::error(
                            window,
                            cx,
                            t!("cloud.sg.detectFailed", error = err.to_string()),
                        );
                    }
                    Err(err) => {
                        toast::error(window, cx, t!("cloud.sg.detectFailed", error = err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 一键放行本机 IP 入站安全组规则；若为宽网段（`0.0.0.0/0` / 前缀 `< 24`）或生产环境账号，强制弹出二次确认。
    pub(super) fn submit_quick_allow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sg_submitting {
            return;
        }
        let (target, is_ro, is_prod) = {
            let s = self.store.read(cx);
            let Some(target) = s.current_target_instance().cloned() else {
                toast::warning(window, cx, t!("cloud.action.noTargets"));
                return;
            };
            let is_ro = s.is_account_read_only(&target.account_id);
            let is_prod = s.has_any_prod_account(std::slice::from_ref(&target));
            (target, is_ro, is_prod)
        };
        if is_ro {
            toast::warning(window, cx, t!("cloud.action.readOnlyDisabledTip"));
            return;
        }
        let Some(sg_id) = self.sg_selected_group_id.clone().filter(|s| !s.is_empty()) else {
            toast::warning(window, cx, t!("cloud.sg.noTargetGroup"));
            return;
        };

        let port_raw = self.sg_port_input.read(cx).value().trim().to_string();
        if port_raw.is_empty() || ops_cloud::model::parse_port_range(&port_raw).is_err() {
            toast::warning(window, cx, t!("cloud.sg.invalidPort"));
            return;
        }
        let cidr_raw = self.sg_cidr_input.read(cx).value().trim().to_string();
        let (cidr_for_req, is_wide_cidr) = if cidr_raw.is_empty() {
            ("auto".to_string(), false)
        } else {
            match ops_cloud::model::normalize_ipv4_cidr(&cidr_raw) {
                Ok(norm) => {
                    let prefix_len = norm
                        .split('/')
                        .nth(1)
                        .and_then(|p| p.parse::<u8>().ok())
                        .unwrap_or(32);
                    let wide = norm == "0.0.0.0/0" || prefix_len < 24;
                    (norm, wide)
                }
                Err(err) => {
                    toast::error(
                        window,
                        cx,
                        t!("common.operationFailed", error = err.to_string()),
                    );
                    return;
                }
            }
        };
        let desc_raw = self.sg_desc_input.read(cx).value().trim().to_string();
        let req = IngressRuleRequest {
            security_group_id: sg_id.clone(),
            protocol: "tcp".to_string(),
            port_range: port_raw.clone(),
            cidr: cidr_for_req.clone(),
            description: desc_raw,
            ttl_minutes: Some(self.sg_ttl_minutes),
            instance_id: target.instance_id.clone(),
            remote_rule_id: None,
        };

        if is_wide_cidr || is_prod {
            let weak = cx.entity().downgrade();
            let account_id = target.account_id;
            let region = target.region;
            let instance_id = target.instance_id;
            let msg = if is_wide_cidr {
                t!(
                    "cloud.sg.confirmWideOpen",
                    cidr = cidr_for_req,
                    port = port_raw,
                    sgId = sg_id
                )
            } else {
                t!(
                    "cloud.sg.confirmProd",
                    cidr = cidr_for_req,
                    port = port_raw,
                    sgId = sg_id
                )
            };
            window.open_alert_dialog(cx, move |alert, _, _| {
                let weak = weak.clone();
                let req = req.clone();
                let account_id = account_id.clone();
                let region = region.clone();
                let instance_id = instance_id.clone();
                alert
                    .confirm()
                    .title(t!("cloud.sg.confirmTitle"))
                    .description(msg.clone())
                    .show_cancel(true)
                    .ok_text(t!("common.confirm"))
                    .cancel_text(t!("common.cancel"))
                    .on_ok(move |_, window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.dispatch_quick_allow(
                                account_id.clone(),
                                region.clone(),
                                instance_id.clone(),
                                req.clone(),
                                window,
                                cx,
                            );
                        });
                        true
                    })
            });
            return;
        }

        self.dispatch_quick_allow(
            target.account_id,
            target.region,
            target.instance_id,
            req,
            window,
            cx,
        );
    }

    fn dispatch_quick_allow(
        &mut self,
        account_id: String,
        region: String,
        instance_id: String,
        req: IngressRuleRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sg_submitting {
            return;
        }
        self.sg_submitting = true;
        cx.notify();
        let core = crate::services::core(cx);
        let store = self.store.clone();

        cx.spawn_in(window, async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::authorize_temp_ingress(
                    &core.db,
                    &account_id,
                    &region,
                    &instance_id,
                    &req,
                    "ui",
                )
            })
            .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.sg_submitting = false;
                match res {
                    Ok(Ok((_op, rule))) => {
                        toast::success(
                            window,
                            cx,
                            t!(
                                "cloud.sg.allowSuccess",
                                cidr = rule.cidr,
                                port = rule.port_range,
                                sgId = rule.security_group_id
                            ),
                        );
                        store.update(cx, |s, cx| {
                            s.reload_temp_rules(cx);
                            s.load_security_groups(cx);
                            s.reload_operations(cx);
                        });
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
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 立即撤销一条生效中的临时放行规则。
    pub(super) fn revoke_temp_rule_by_id(
        &mut self,
        rule: TempSecurityRule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sg_revoking_id.is_some() {
            return;
        }
        if self.store.read(cx).is_account_read_only(&rule.account_id) {
            toast::warning(window, cx, t!("cloud.action.readOnlyDisabledTip"));
            return;
        }
        self.sg_revoking_id = Some(rule.id.clone());
        cx.notify();
        let core = crate::services::core(cx);
        let store = self.store.clone();
        let rule_id = rule.id.clone();

        cx.spawn_in(window, async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::revoke_temp_rule(&core.db, &rule_id, "ui")
            })
            .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.sg_revoking_id = None;
                match res {
                    Ok(Ok(_)) => {
                        toast::success(
                            window,
                            cx,
                            t!(
                                "cloud.sg.revokeSuccess",
                                cidr = rule.cidr,
                                port = rule.port_range
                            ),
                        );
                        store.update(cx, |s, cx| {
                            s.reload_temp_rules(cx);
                            s.load_security_groups(cx);
                            s.reload_operations(cx);
                        });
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
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开指定云盘的打快照确认弹窗。
    pub(super) fn open_disk_snapshot_dialog(
        &mut self,
        inst: &CloudInstance,
        disk: CloudDisk,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_ro = self.store.read(cx).is_account_read_only(&inst.account_id);
        if is_ro {
            toast::warning(window, cx, t!("cloud.action.readOnlyDisabledTip"));
            return;
        }
        let store = self.store.clone();
        SnapshotDialog::open(
            SnapshotDialogTarget {
                account_id: inst.account_id.clone(),
                region: inst.region.clone(),
                instance_id: inst.instance_id.clone(),
                instance_name: inst.name.clone(),
                read_only: is_ro,
                preselected_disk: Some(disk),
            },
            Some(Rc::new(move |_, cx| {
                store.update(cx, |s, cx| {
                    s.load_storage(cx);
                    s.reload_operations(cx);
                });
            })),
            window,
            cx,
        );
    }

    pub(super) fn copy_instance_ip(
        &self,
        inst: &CloudInstance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ip) = inst.effective_ip(false) else {
            toast::warning(window, cx, t!("cloud.action.noIpToCopy"));
            return;
        };
        let ip = ip.to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(ip.clone()));
        toast::success(window, cx, t!("cloud.action.ipCopied", ip = ip));
    }

    pub(super) fn effective_target_provider(
        &self,
        target_inst: Option<&CloudInstance>,
        selected_account_id: Option<&str>,
        cx: &App,
    ) -> Option<ProviderKind> {
        target_inst.map(|i| i.provider).or_else(|| {
            let s = self.store.read(cx);
            selected_account_id
                .and_then(|aid| s.account_for(aid))
                .map(|a| a.provider)
        })
    }
}

impl Render for CloudPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let active_tab = self.store.read(cx).active_tab;

        let body: AnyElement = match active_tab {
            CloudTab::Overview => self.render_overview(window, cx).into_any_element(),
            CloudTab::Instances => self
                .render_instance_table(InstanceGroup::Vm, cx)
                .into_any_element(),
            CloudTab::Lightweight => self
                .render_instance_table(InstanceGroup::Lightweight, cx)
                .into_any_element(),
            CloudTab::SecurityGroups => self.render_security_groups(cx).into_any_element(),
            CloudTab::Storage => self.render_storage(cx).into_any_element(),
            CloudTab::Operations => self.render_operations(cx).into_any_element(),
        };

        h_flex()
            .id("cloud-page")
            .test_support()
            .size_full()
            .bg(ui.main)
            .text_color(ui.text)
            .child(self.render_account_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.render_top_tabs(cx))
                    .child(body),
            )
    }
}
