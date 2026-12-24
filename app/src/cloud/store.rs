//! 多云管理状态存储（GPUI Entity）：维护云账号、实例缓存、操作审计与多维筛选条件。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use gpui_kit::{Context, EventEmitter};
use ops_cloud::{
    BillingSummary, CloudAccount, CloudDisk, CloudInstance, CloudOperation, CloudSnapshot,
    InstanceFilter, InstanceMetrics, ProviderKind, SecurityGroup, SyncSummary, TempSecurityRule,
};

use super::{is_expiring_within_7_days_from, is_prod_env, is_running_status, is_stopped_status};

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| {
        w.iter()
            .zip(n.iter())
            .all(|(&hc, &nc)| hc.to_ascii_lowercase() == nc)
    })
}

fn contains_ci(haystack: &str, needle_lower: &str, needle_ascii: bool) -> bool {
    if needle_ascii && haystack.is_ascii() {
        return contains_ascii_ci(haystack, needle_lower);
    }
    haystack.to_ascii_lowercase().contains(needle_lower)
}

/// 右侧工作区顶部页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloudTab {
    /// 概览统计页
    #[default]
    Overview,
    /// 标准云服务器列表（ECS / CVM / EC2）
    Instances,
    /// 轻量应用服务器列表（SWAS / Lighthouse）
    Lightweight,
    /// 安全组与临时入站放行
    SecurityGroups,
    /// 云盘与快照管理
    Storage,
    /// 操作审计记录页
    Operations,
}

/// 纳管状态筛选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnrolledFilter {
    #[default]
    All,
    Enrolled,
    Unenrolled,
}

/// 实例列表查询所属的产品线分组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceGroup {
    All,
    Vm,
    Lightweight,
}

/// 概览页汇总指标。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CloudOverviewStats {
    pub total_instances: usize,
    pub running_instances: usize,
    pub stopped_instances: usize,
    pub expiring_soon_instances: usize,
    pub unenrolled_instances: usize,
    pub gone_instances: usize,
    pub error_accounts: usize,
}

/// Store 变更事件，用于驱动页面和表单同步状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudStoreEvent {
    Reloaded,
}

/// 实例唯一键：`(account_id, region, instance_id)`。
pub type InstanceKey = (String, String, String);

/// 实例监控指标缓存键：`(account_id, region, instance_id, window_minutes)`。
pub type MetricsCacheKey = (String, String, String, u32);

/// 多云管理核心状态实体。
pub struct CloudStore {
    pub accounts: Vec<CloudAccount>,
    pub instances: Vec<CloudInstance>,
    pub operations: Vec<CloudOperation>,
    pub selected_account_id: Option<String>,
    pub provider_filter: Option<ProviderKind>,
    pub region_filter: Option<String>,
    pub status_filter: Option<String>,
    pub env_filter: Option<String>,
    pub enrolled_filter: EnrolledFilter,
    pub expiring_only: bool,
    pub query: String,
    pub active_tab: CloudTab,
    pub selected: BTreeSet<InstanceKey>,
    pub syncing: bool,
    pub busy_action: bool,
    pub loading: bool,
    pub last_error: Option<String>,
    pub last_sync_summary: Option<SyncSummary>,
    /// 安全组 / 存储页签当前选中的目标实例键
    pub target_instance_key: Option<InstanceKey>,
    /// 当前目标实例加载到的安全组及入站规则
    pub security_groups: Vec<SecurityGroup>,
    /// 生效中的临时安全组放行规则
    pub temp_rules: Vec<TempSecurityRule>,
    /// 当前目标实例加载到的云盘列表
    pub disks: Vec<CloudDisk>,
    /// 当前目标实例所在区域的快照列表
    pub snapshots: Vec<CloudSnapshot>,
    pub sg_loading: bool,
    pub sg_error: Option<String>,
    pub storage_loading: bool,
    pub storage_error: Option<String>,
    pub temp_rules_loading: bool,
    /// 最近一次 CSV 导出路径（便于界面提示与测试校验）
    pub last_exported_csv_path: Option<PathBuf>,
    /// 按账号 ID 缓存的余额与月度费用摘要
    pub billing_summaries: BTreeMap<String, BillingSummary>,
    /// 按账号 ID 记录的最近一次余额查询错误
    pub billing_errors: BTreeMap<String, String>,
    /// 当前正在查询余额的账号 ID
    pub billing_loading_account_id: Option<String>,
    /// 按 `(account_id, region, instance_id, window_minutes)` 缓存的实例监控指标
    pub metrics_cache: BTreeMap<MetricsCacheKey, InstanceMetrics>,
    /// 按监控缓存键记录的最近一次指标查询错误
    pub metrics_errors: BTreeMap<MetricsCacheKey, String>,
    /// 当前正在异步拉取监控指标的目标键
    pub metrics_loading_key: Option<MetricsCacheKey>,
    export_dir_override: Option<PathBuf>,
    migrated_once: bool,
    load_seq: u64,
    ops_seq: u64,
    sg_seq: u64,
    storage_seq: u64,
    temp_rules_seq: u64,
    billing_seq: u64,
    metrics_seq: u64,
    /// 记录通过测试辅助注入的 `(region, instance_id, window_minutes)`，避免自动打开时被真实拉取覆盖
    metrics_injected_keys: BTreeSet<(String, String, u32)>,
}

impl EventEmitter<CloudStoreEvent> for CloudStore {}

impl Default for CloudStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudStore {
    /// 创建初始云管理 Store。
    pub fn new() -> Self {
        Self {
            accounts: Vec::new(),
            instances: Vec::new(),
            operations: Vec::new(),
            selected_account_id: None,
            provider_filter: None,
            region_filter: None,
            status_filter: None,
            env_filter: None,
            enrolled_filter: EnrolledFilter::All,
            expiring_only: false,
            query: String::new(),
            active_tab: CloudTab::Overview,
            selected: BTreeSet::new(),
            syncing: false,
            busy_action: false,
            loading: false,
            last_error: None,
            last_sync_summary: None,
            target_instance_key: None,
            security_groups: Vec::new(),
            temp_rules: Vec::new(),
            disks: Vec::new(),
            snapshots: Vec::new(),
            sg_loading: false,
            sg_error: None,
            storage_loading: false,
            storage_error: None,
            temp_rules_loading: false,
            last_exported_csv_path: None,
            billing_summaries: BTreeMap::new(),
            billing_errors: BTreeMap::new(),
            billing_loading_account_id: None,
            metrics_cache: BTreeMap::new(),
            metrics_errors: BTreeMap::new(),
            metrics_loading_key: None,
            export_dir_override: None,
            migrated_once: false,
            load_seq: 0,
            ops_seq: 0,
            sg_seq: 0,
            storage_seq: 0,
            temp_rules_seq: 0,
            billing_seq: 0,
            metrics_seq: 0,
            metrics_injected_keys: BTreeSet::new(),
        }
    }

    /// 构造实例的全局唯一选中键。
    pub fn instance_key(inst: &CloudInstance) -> InstanceKey {
        (
            inst.account_id.clone(),
            inst.region.clone(),
            inst.instance_id.clone(),
        )
    }

    /// 首次加载（或 Vault 解锁后）自动幂等迁移旧版 `cloud_providers`，并从数据库重载账号、实例与操作审计。
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let core = crate::services::core(cx);
        let should_migrate = !self.migrated_once;
        let selected_acc = self.selected_account_id.clone();
        self.load_seq += 1;
        let seq = self.load_seq;
        self.loading = true;
        self.last_error = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = ops_core::rt::run_blocking(move || {
                let mut migrated_ok = false;
                if should_migrate && ops_core::keychain::is_local_vault_unlocked() {
                    match ops_cloud::service::migrate_legacy_cloud_providers(&core.db) {
                        Ok(n) => {
                            if n > 0 {
                                log::info!("已从旧版 cloud_providers 自动迁移 {n} 个云账号");
                            }
                            migrated_ok = true;
                        }
                        Err(err) => {
                            log::warn!("旧版云账号自动迁移失败: {err}");
                        }
                    }
                }
                let accounts = ops_cloud::service::list_accounts(&core.db)?;
                let instances = ops_cloud::service::list_cached_instances(
                    &core.db,
                    &InstanceFilter {
                        include_gone: true,
                        ..Default::default()
                    },
                )?;
                let ops_filter = selected_acc
                    .as_deref()
                    .filter(|aid| accounts.iter().any(|a| a.id == *aid));
                let operations = ops_cloud::service::list_operations(&core.db, ops_filter, 200)?;
                let temp_rules = ops_cloud::service::list_temp_rules(&core.db, true)?;
                Ok::<_, ops_cloud::CloudError>((
                    migrated_ok,
                    accounts,
                    instances,
                    operations,
                    temp_rules,
                ))
            })
            .await;

            let _ = this.update(cx, |this, cx| {
                if seq != this.load_seq {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(Ok((migrated_ok, accounts, instances, operations, temp_rules))) => {
                        if migrated_ok {
                            this.migrated_once = true;
                        }
                        if let Some(ref aid) = this.selected_account_id {
                            if !accounts.iter().any(|a| &a.id == aid) {
                                this.selected_account_id = None;
                            }
                        }
                        let live_keys: BTreeSet<InstanceKey> =
                            instances.iter().map(Self::instance_key).collect();
                        this.selected.retain(|k| live_keys.contains(k));
                        let prev_target_key =
                            this.current_target_instance().map(Self::instance_key);
                        if let Some(ref target) = this.target_instance_key {
                            let still_active = instances
                                .iter()
                                .any(|i| !i.gone && &Self::instance_key(i) == target);
                            if !still_active {
                                this.target_instance_key = None;
                            }
                        }
                        this.billing_summaries
                            .retain(|aid, _| accounts.iter().any(|a| &a.id == aid));
                        this.billing_errors
                            .retain(|aid, _| accounts.iter().any(|a| &a.id == aid));
                        this.accounts = accounts;
                        this.instances = instances;
                        let next_target_key =
                            this.current_target_instance().map(Self::instance_key);
                        if prev_target_key != next_target_key {
                            this.security_groups.clear();
                            this.disks.clear();
                            this.snapshots.clear();
                            this.sg_error = None;
                            this.storage_error = None;
                            this.sg_seq += 1;
                            this.storage_seq += 1;
                            this.sg_loading = false;
                            this.storage_loading = false;
                        }
                        this.operations = operations;
                        this.temp_rules = temp_rules;
                        this.last_error = None;
                    }
                    Ok(Err(err)) => {
                        this.last_error = Some(err.to_string());
                    }
                    Err(err) => {
                        this.last_error = Some(err);
                    }
                }
                cx.emit(CloudStoreEvent::Reloaded);
                cx.notify();
            });
        })
        .detach();
    }

    /// 仅刷新操作审计列表。
    pub fn reload_operations(&mut self, cx: &mut Context<Self>) {
        let core = crate::services::core(cx);
        let account_id = self.selected_account_id.clone();
        self.ops_seq += 1;
        let seq = self.ops_seq;
        cx.spawn(async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::list_operations(&core.db, account_id.as_deref(), 200)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if seq != this.ops_seq {
                    return;
                }
                if let Ok(Ok(ops)) = res {
                    this.operations = ops;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 切换顶部功能页签，并清空多选集合以免隐藏勾选跨页签误操作。
    pub fn set_active_tab(&mut self, tab: CloudTab, cx: &mut Context<Self>) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.selected.clear();
            cx.notify();
        }
    }

    /// 选择左侧账号筛选（`None` 表示全部账号），并刷新对应操作记录。
    pub fn select_account(&mut self, account_id: Option<String>, cx: &mut Context<Self>) {
        if self.selected_account_id != account_id {
            let prev_target_key = self.current_target_instance().map(Self::instance_key);
            self.selected_account_id = account_id;
            self.selected.clear();
            if let Some(ref key) = self.target_instance_key {
                if self
                    .selected_account_id
                    .as_deref()
                    .is_some_and(|aid| key.0 != aid)
                {
                    self.target_instance_key = None;
                }
            }
            let next_target_key = self.current_target_instance().map(Self::instance_key);
            if prev_target_key != next_target_key {
                self.security_groups.clear();
                self.disks.clear();
                self.snapshots.clear();
                self.sg_error = None;
                self.storage_error = None;
                self.sg_seq += 1;
                self.storage_seq += 1;
                self.sg_loading = false;
                self.storage_loading = false;
            }
            cx.emit(CloudStoreEvent::Reloaded);
            cx.notify();
            self.reload_operations(cx);
        }
    }

    /// 返回当前账号筛选范围内的所有未失联云实例，供安全组与存储页签选择。
    pub fn available_target_instances(&self) -> Vec<&CloudInstance> {
        self.instances
            .iter()
            .filter(|inst| {
                !inst.gone
                    && self
                        .selected_account_id
                        .as_ref()
                        .is_none_or(|aid| &inst.account_id == aid)
            })
            .collect()
    }

    /// 返回当前安全组/存储页签关联的目标实例（若未显式选择则回退首台可用实例）。
    pub fn current_target_instance(&self) -> Option<&CloudInstance> {
        let candidates = self.available_target_instances();
        if let Some(ref key) = self.target_instance_key {
            if let Some(found) = candidates
                .iter()
                .copied()
                .find(|inst| &Self::instance_key(inst) == key)
            {
                return Some(found);
            }
        }
        candidates.into_iter().next()
    }

    /// 判断当前目标实例所属云账号是否开启了只读保护。
    pub fn is_target_read_only(&self) -> bool {
        self.current_target_instance()
            .is_some_and(|inst| self.is_account_read_only(&inst.account_id))
    }

    /// 切换安全组与云盘/快照页签的目标实例。
    pub fn select_target_instance(&mut self, key: Option<InstanceKey>, cx: &mut Context<Self>) {
        if self.target_instance_key != key {
            self.target_instance_key = key;
            self.security_groups.clear();
            self.disks.clear();
            self.snapshots.clear();
            self.sg_error = None;
            self.storage_error = None;
            self.sg_seq += 1;
            self.storage_seq += 1;
            self.sg_loading = false;
            self.storage_loading = false;
            cx.emit(CloudStoreEvent::Reloaded);
            cx.notify();
        }
    }

    /// 异步刷新生效中的临时安全组放行规则。
    pub fn reload_temp_rules(&mut self, cx: &mut Context<Self>) {
        let core = crate::services::core(cx);
        self.temp_rules_seq += 1;
        let seq = self.temp_rules_seq;
        self.temp_rules_loading = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::list_temp_rules(&core.db, true)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if seq != this.temp_rules_seq {
                    return;
                }
                this.temp_rules_loading = false;
                if let Ok(Ok(rules)) = res {
                    this.temp_rules = rules;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 异步加载当前目标实例关联的安全组及入站规则，并刷新临时放行规则。
    pub fn load_security_groups(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.current_target_instance().cloned() else {
            self.security_groups.clear();
            self.sg_error = None;
            cx.notify();
            return;
        };
        let core = crate::services::core(cx);
        self.sg_seq += 1;
        let seq = self.sg_seq;
        self.sg_loading = true;
        self.sg_error = None;
        cx.notify();

        let account_id = target.account_id;
        let region = target.region;
        let instance_id = target.instance_id;

        cx.spawn(async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                let groups = ops_cloud::service::list_security_groups(
                    &core.db,
                    &account_id,
                    &region,
                    &instance_id,
                )?;
                let rules = ops_cloud::service::list_temp_rules(&core.db, true)?;
                Ok::<_, ops_cloud::CloudError>((groups, rules))
            })
            .await;

            let _ = this.update(cx, |this, cx| {
                if seq != this.sg_seq {
                    return;
                }
                this.sg_loading = false;
                match res {
                    Ok(Ok((groups, rules))) => {
                        this.security_groups = groups;
                        this.temp_rules = rules;
                        this.sg_error = None;
                        cx.emit(CloudStoreEvent::Reloaded);
                    }
                    Ok(Err(err)) => {
                        this.sg_error = Some(err.to_string());
                    }
                    Err(err) => {
                        this.sg_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 异步加载当前目标实例的云盘列表与所在区域的快照列表。
    pub fn load_storage(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.current_target_instance().cloned() else {
            self.disks.clear();
            self.snapshots.clear();
            self.storage_error = None;
            cx.notify();
            return;
        };
        let core = crate::services::core(cx);
        self.storage_seq += 1;
        let seq = self.storage_seq;
        self.storage_loading = true;
        self.storage_error = None;
        cx.notify();

        let account_id = target.account_id;
        let region = target.region;
        let instance_id = target.instance_id;

        cx.spawn(async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                let disks =
                    ops_cloud::service::list_disks(&core.db, &account_id, &region, &instance_id)?;
                let snapshots =
                    ops_cloud::service::list_snapshots(&core.db, &account_id, &region, None)?;
                Ok::<_, ops_cloud::CloudError>((disks, snapshots))
            })
            .await;

            let _ = this.update(cx, |this, cx| {
                if seq != this.storage_seq {
                    return;
                }
                this.storage_loading = false;
                match res {
                    Ok(Ok((disks, snapshots))) => {
                        this.disks = disks;
                        this.snapshots = snapshots;
                        this.storage_error = None;
                    }
                    Ok(Err(err)) => {
                        this.storage_error = Some(err.to_string());
                    }
                    Err(err) => {
                        this.storage_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 返回所有支持账号余额与月度费用查询的云账号列表。
    pub fn billable_accounts(&self) -> Vec<&CloudAccount> {
        self.accounts
            .iter()
            .filter(|acc| acc.provider.capabilities().billing)
            .collect()
    }

    /// 返回指定云账号缓存的余额与费用摘要。
    pub fn billing_summary_for(&self, account_id: &str) -> Option<&BillingSummary> {
        self.billing_summaries.get(account_id)
    }

    /// 返回指定云账号最近一次余额查询错误信息。
    pub fn billing_error_for(&self, account_id: &str) -> Option<&str> {
        self.billing_errors.get(account_id).map(String::as_str)
    }

    /// 判断指定云账号是否正在异步查询余额。
    pub fn is_billing_loading(&self, account_id: &str) -> bool {
        self.billing_loading_account_id.as_deref() == Some(account_id)
    }

    /// 异步查询指定云账号的可用余额与本月消费摘要（受 `Capabilities::billing` 门控）。
    pub fn load_billing_summary(&mut self, account_id: String, cx: &mut Context<Self>) {
        let Some(acc) = self.account_for(&account_id).cloned() else {
            return;
        };
        if !acc.provider.capabilities().billing {
            self.billing_errors.insert(
                account_id,
                ops_i18n::t!(
                    "cloud.billing.unsupportedDesc",
                    provider = super::provider_label(acc.provider)
                ),
            );
            cx.notify();
            return;
        }

        let core = crate::services::core(cx);
        self.billing_seq += 1;
        let seq = self.billing_seq;
        self.billing_loading_account_id = Some(account_id.clone());
        self.billing_errors.remove(&account_id);
        cx.notify();

        let acc_id_req = account_id.clone();
        cx.spawn(async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::get_billing_summary(&core.db, &acc_id_req)
            })
            .await;

            let _ = this.update(cx, |this, cx| {
                if seq != this.billing_seq {
                    return;
                }
                if this.billing_loading_account_id.as_deref() == Some(account_id.as_str()) {
                    this.billing_loading_account_id = None;
                }
                match res {
                    Ok(Ok(summary)) => {
                        this.billing_errors.remove(&account_id);
                        this.billing_summaries.insert(account_id, summary);
                    }
                    Ok(Err(err)) => {
                        this.billing_errors.insert(account_id, err.to_string());
                    }
                    Err(err) => {
                        this.billing_errors.insert(account_id, err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 读取指定实例及统计窗口缓存的监控指标（优先精确匹配账号，未命中时回退至测试注入兜底键）。
    pub fn metrics_for(
        &self,
        account_id: &str,
        region: &str,
        instance_id: &str,
        window_minutes: u32,
    ) -> Option<&InstanceMetrics> {
        let exact = (
            account_id.to_string(),
            region.to_string(),
            instance_id.to_string(),
            window_minutes,
        );
        self.metrics_cache.get(&exact).or_else(|| {
            let fallback = (
                String::new(),
                region.to_string(),
                instance_id.to_string(),
                window_minutes,
            );
            self.metrics_cache.get(&fallback)
        })
    }

    /// 读取指定实例及统计窗口最近一次监控查询错误信息。
    pub fn metrics_error_for(
        &self,
        account_id: &str,
        region: &str,
        instance_id: &str,
        window_minutes: u32,
    ) -> Option<&str> {
        let key = (
            account_id.to_string(),
            region.to_string(),
            instance_id.to_string(),
            window_minutes,
        );
        self.metrics_errors.get(&key).map(String::as_str)
    }

    /// 判断指定实例及统计窗口是否正在异步拉取监控指标。
    pub fn is_metrics_loading_for(
        &self,
        account_id: &str,
        region: &str,
        instance_id: &str,
        window_minutes: u32,
    ) -> bool {
        self.metrics_loading_key.as_ref().is_some_and(|k| {
            k.0 == account_id && k.1 == region && k.2 == instance_id && k.3 == window_minutes
        })
    }

    /// 异步拉取指定实例在给定时间窗口内的监控指标；若已通过测试辅助注入且 `force == false` 则直接复用缓存。
    pub fn load_instance_metrics(
        &mut self,
        account_id: String,
        region: String,
        instance_id: String,
        window_minutes: u32,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let injected_key = (region.clone(), instance_id.clone(), window_minutes);
        if !force && self.metrics_injected_keys.contains(&injected_key) {
            self.metrics_errors
                .remove(&(account_id, region, instance_id, window_minutes));
            cx.notify();
            return;
        }
        if force {
            self.metrics_injected_keys.remove(&injected_key);
        }

        let key = (
            account_id.clone(),
            region.clone(),
            instance_id.clone(),
            window_minutes,
        );
        let target_kind = self
            .instances
            .iter()
            .find(|i| {
                i.account_id == account_id && i.region == region && i.instance_id == instance_id
            })
            .map(|i| i.kind)
            .unwrap_or(ops_cloud::InstanceKind::Vm);
        if let Some(acc) = self.account_for(&account_id) {
            if !acc.provider.capabilities_for_kind(target_kind).metrics {
                self.metrics_errors
                    .insert(key, ops_i18n::t!("cloud.metrics.unsupportedTip"));
                cx.notify();
                return;
            }
        }

        let core = crate::services::core(cx);
        self.metrics_seq += 1;
        let seq = self.metrics_seq;
        self.metrics_loading_key = Some(key.clone());
        self.metrics_errors.remove(&key);
        cx.notify();

        cx.spawn(async move |this, cx| {
            let acc_id = account_id.clone();
            let reg = region.clone();
            let inst_id = instance_id.clone();
            let res = ops_core::rt::run_blocking(move || {
                ops_cloud::service::get_instance_metrics(
                    &core.db,
                    &acc_id,
                    &reg,
                    &inst_id,
                    window_minutes,
                )
            })
            .await;

            let _ = this.update(cx, |this, cx| {
                if seq != this.metrics_seq {
                    return;
                }
                if this.metrics_loading_key.as_ref() == Some(&key) {
                    this.metrics_loading_key = None;
                }
                match res {
                    Ok(Ok(metrics)) => {
                        this.metrics_errors.remove(&key);
                        this.metrics_cache.insert(key, metrics);
                    }
                    Ok(Err(err)) => {
                        this.metrics_errors.insert(key, err.to_string());
                    }
                    Err(err) => {
                        this.metrics_errors.insert(key, err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 返回测试覆盖的 CSV 导出目录（若有）。
    pub fn export_dir_override(&self) -> Option<&PathBuf> {
        self.export_dir_override.as_ref()
    }

    pub fn set_region_filter(&mut self, region: Option<String>, cx: &mut Context<Self>) {
        self.region_filter = region.filter(|s| !s.trim().is_empty());
        cx.notify();
    }

    pub fn set_status_filter(&mut self, status: Option<String>, cx: &mut Context<Self>) {
        self.status_filter = status.filter(|s| !s.trim().is_empty());
        cx.notify();
    }

    pub fn set_env_filter(&mut self, env: Option<String>, cx: &mut Context<Self>) {
        self.env_filter = env.filter(|s| !s.trim().is_empty());
        cx.notify();
    }

    pub fn set_enrolled_filter(&mut self, enrolled: EnrolledFilter, cx: &mut Context<Self>) {
        self.enrolled_filter = enrolled;
        cx.notify();
    }

    pub fn set_expiring_only(&mut self, expiring_only: bool, cx: &mut Context<Self>) {
        self.expiring_only = expiring_only;
        cx.notify();
    }

    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query = query;
        cx.notify();
    }

    /// 重置除账号选择外的所有列表筛选条件。
    pub fn clear_filters(&mut self, cx: &mut Context<Self>) {
        self.provider_filter = None;
        self.region_filter = None;
        self.status_filter = None;
        self.env_filter = None;
        self.enrolled_filter = EnrolledFilter::All;
        self.expiring_only = false;
        self.query.clear();
        cx.notify();
    }

    /// 对当前可见列表执行全选或取消全选。
    pub fn select_all_filtered(
        &mut self,
        group: InstanceGroup,
        select: bool,
        cx: &mut Context<Self>,
    ) {
        let keys: Vec<InstanceKey> = self
            .filtered_instances(group)
            .into_iter()
            .map(Self::instance_key)
            .collect();
        if select {
            self.selected.extend(keys);
        } else {
            for k in keys {
                self.selected.remove(&k);
            }
        }
        cx.notify();
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if !self.selected.is_empty() {
            self.selected.clear();
            cx.notify();
        }
    }

    fn matches_instance_filter(
        &self,
        inst: &CloudInstance,
        group: InstanceGroup,
        needle_lower: &str,
        needle_ascii: bool,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let group_ok = match group {
            InstanceGroup::All => true,
            InstanceGroup::Vm => !inst.kind.is_lightweight(),
            InstanceGroup::Lightweight => inst.kind.is_lightweight(),
        };
        if !group_ok {
            return false;
        }
        if !self
            .selected_account_id
            .as_ref()
            .is_none_or(|aid| &inst.account_id == aid)
        {
            return false;
        }
        if !self.provider_filter.is_none_or(|p| inst.provider == p) {
            return false;
        }
        if !self
            .region_filter
            .as_ref()
            .is_none_or(|r| &inst.region == r)
        {
            return false;
        }
        let status_ok = match self.status_filter.as_deref() {
            None => true,
            Some("running") => !inst.gone && is_running_status(&inst.status),
            Some("stopped") => !inst.gone && is_stopped_status(&inst.status),
            Some("gone") => inst.gone,
            Some(other) => !inst.gone && inst.status.eq_ignore_ascii_case(other),
        };
        if !status_ok {
            return false;
        }
        if !self
            .env_filter
            .as_ref()
            .is_none_or(|e| inst.env.eq_ignore_ascii_case(e))
        {
            return false;
        }
        let enrolled_ok = match self.enrolled_filter {
            EnrolledFilter::All => true,
            EnrolledFilter::Enrolled => inst.linked_host_id.is_some(),
            EnrolledFilter::Unenrolled => inst.linked_host_id.is_none(),
        };
        if !enrolled_ok {
            return false;
        }
        if self.expiring_only
            && (inst.gone || !is_expiring_within_7_days_from(&inst.expire_at, now))
        {
            return false;
        }
        if needle_lower.is_empty() {
            return true;
        }
        contains_ci(&inst.name, needle_lower, needle_ascii)
            || contains_ci(&inst.instance_id, needle_lower, needle_ascii)
            || contains_ci(&inst.public_ip, needle_lower, needle_ascii)
            || contains_ci(&inst.private_ip, needle_lower, needle_ascii)
            || contains_ci(&inst.region, needle_lower, needle_ascii)
            || contains_ci(&inst.account_name, needle_lower, needle_ascii)
            || contains_ci(&inst.os, needle_lower, needle_ascii)
            || contains_ci(&inst.instance_type, needle_lower, needle_ascii)
    }

    /// 按产品线分组与当前所有筛选条件返回匹配的实例引用列表。
    pub fn filtered_instances(&self, group: InstanceGroup) -> Vec<&CloudInstance> {
        let needle_lower = self.query.trim().to_ascii_lowercase();
        let needle_ascii = needle_lower.is_ascii();
        let now = chrono::Utc::now();
        self.instances
            .iter()
            .filter(|inst| {
                self.matches_instance_filter(inst, group, &needle_lower, needle_ascii, now)
            })
            .collect()
    }

    /// 统计满足当前筛选条件和产品线分组的实例数量（零 `Vec` 分配）。
    pub fn filtered_instance_count(&self, group: InstanceGroup) -> usize {
        let needle_lower = self.query.trim().to_ascii_lowercase();
        let needle_ascii = needle_lower.is_ascii();
        let now = chrono::Utc::now();
        self.instances
            .iter()
            .filter(|inst| {
                self.matches_instance_filter(inst, group, &needle_lower, needle_ascii, now)
            })
            .count()
    }

    /// 单趟统计侧边栏所需的 `(标准云主机数量, 轻量应用服务器数量)`。
    pub fn visible_group_counts(&self) -> (usize, usize) {
        let needle_lower = self.query.trim().to_ascii_lowercase();
        let needle_ascii = needle_lower.is_ascii();
        let now = chrono::Utc::now();
        let mut vm = 0usize;
        let mut lightweight = 0usize;
        for inst in &self.instances {
            if self.matches_instance_filter(
                inst,
                InstanceGroup::All,
                &needle_lower,
                needle_ascii,
                now,
            ) {
                if inst.kind.is_lightweight() {
                    lightweight += 1;
                } else {
                    vm += 1;
                }
            }
        }
        (vm, lightweight)
    }

    /// 计算当前页签可见的非失联已选实例摘要：`(数量, 是否全部为只读账号, 不支持批量操作的厂商列表)`。
    pub fn selected_visible_active_summary(
        &self,
        group: InstanceGroup,
    ) -> (usize, bool, Vec<ProviderKind>) {
        if self.selected.is_empty() {
            return (0, false, Vec::new());
        }
        let needle_lower = self.query.trim().to_ascii_lowercase();
        let needle_ascii = needle_lower.is_ascii();
        let now = chrono::Utc::now();
        let mut count = 0usize;
        let mut all_ro = true;
        let mut non_batch = Vec::new();
        for inst in &self.instances {
            if inst.gone
                || !self.selected.contains(&Self::instance_key(inst))
                || !self.matches_instance_filter(inst, group, &needle_lower, needle_ascii, now)
            {
                continue;
            }
            count += 1;
            if all_ro && !self.is_account_read_only(&inst.account_id) {
                all_ro = false;
            }
            if !inst.provider.capabilities().batch_action && !non_batch.contains(&inst.provider) {
                non_batch.push(inst.provider);
            }
        }
        if count == 0 {
            all_ro = false;
        }
        let ordered_non_batch = if count > 1 && !non_batch.is_empty() {
            ProviderKind::ALL
                .iter()
                .copied()
                .filter(|p| non_batch.contains(p))
                .collect()
        } else {
            Vec::new()
        };
        (count, all_ro, ordered_non_batch)
    }

    /// 返回当前已选中的实例列表（保留稳定展示顺序）。
    pub fn selected_instances(&self) -> Vec<CloudInstance> {
        self.instances
            .iter()
            .filter(|inst| self.selected.contains(&Self::instance_key(inst)))
            .cloned()
            .collect()
    }

    /// 仅返回当前分组页签及当前筛选条件下可见且已被勾选的实例列表。
    pub fn selected_visible_instances(&self, group: InstanceGroup) -> Vec<CloudInstance> {
        self.filtered_instances(group)
            .into_iter()
            .filter(|inst| self.selected.contains(&Self::instance_key(inst)))
            .cloned()
            .collect()
    }

    /// 查找实例所属账号对象。
    pub fn account_for(&self, account_id: &str) -> Option<&CloudAccount> {
        self.accounts.iter().find(|a| a.id == account_id)
    }

    /// 判断指定账号是否开启只读保护。
    pub fn is_account_read_only(&self, account_id: &str) -> bool {
        self.account_for(account_id).is_some_and(|a| a.read_only)
    }

    /// 当选中的非失联实例非空，且它们关联的账号**全部**为只读时返回 `true`（忽略 `gone == true` 的已失联实例）。
    pub fn all_selected_read_only(&self) -> bool {
        let mut any = false;
        for inst in &self.instances {
            if !inst.gone && self.selected.contains(&Self::instance_key(inst)) {
                any = true;
                if !self.is_account_read_only(&inst.account_id) {
                    return false;
                }
            }
        }
        any
    }

    /// 当当前页签可见的非失联已选实例非空且关联账号**全部**为只读时返回 `true`。
    pub fn all_selected_visible_read_only(&self, group: InstanceGroup) -> bool {
        let (count, all_ro, _) = self.selected_visible_active_summary(group);
        count > 0 && all_ro
    }

    /// 判断给定实例集合中是否存在生产环境账号（`env` 含 `prod` 或 `生产`）。
    pub fn has_any_prod_account(&self, instances: &[CloudInstance]) -> bool {
        instances.iter().any(|inst| {
            let acc_env = self
                .account_for(&inst.account_id)
                .map(|a| a.env.as_str())
                .unwrap_or(inst.env.as_str());
            is_prod_env(acc_env) || is_prod_env(&inst.env)
        })
    }

    /// 汇总概览页所需的 7 项核心统计数字（按当前选中账号或全局统计）。
    pub fn overview_stats(&self) -> CloudOverviewStats {
        let now = chrono::Utc::now();
        let mut stats = CloudOverviewStats::default();
        for inst in self.instances.iter().filter(|inst| {
            self.selected_account_id
                .as_ref()
                .is_none_or(|aid| &inst.account_id == aid)
        }) {
            if inst.gone {
                stats.gone_instances += 1;
                continue;
            }
            stats.total_instances += 1;
            if is_running_status(&inst.status) {
                stats.running_instances += 1;
            } else if is_stopped_status(&inst.status) {
                stats.stopped_instances += 1;
            }
            if is_expiring_within_7_days_from(&inst.expire_at, now) {
                stats.expiring_soon_instances += 1;
            }
            if inst.linked_host_id.is_none() {
                stats.unenrolled_instances += 1;
            }
        }
        stats.error_accounts = self
            .accounts
            .iter()
            .filter(|acc| {
                self.selected_account_id
                    .as_ref()
                    .is_none_or(|aid| &acc.id == aid)
                    && acc
                        .last_sync_error
                        .as_deref()
                        .is_some_and(|e| !e.trim().is_empty())
            })
            .count();
        stats
    }

    /// 返回 7 天内到期的非失联实例列表（供概览快捷区展示）。
    pub fn expiring_instances(&self) -> Vec<&CloudInstance> {
        let now = chrono::Utc::now();
        self.instances
            .iter()
            .filter(|inst| {
                !inst.gone
                    && self
                        .selected_account_id
                        .as_ref()
                        .is_none_or(|aid| &inst.account_id == aid)
                    && is_expiring_within_7_days_from(&inst.expire_at, now)
            })
            .collect()
    }

    /// 返回最近同步存在错误的账号列表（供概览快捷区展示）。
    pub fn error_accounts(&self) -> Vec<&CloudAccount> {
        self.accounts
            .iter()
            .filter(|acc| {
                self.selected_account_id
                    .as_ref()
                    .is_none_or(|aid| &acc.id == aid)
                    && acc
                        .last_sync_error
                        .as_deref()
                        .is_some_and(|e| !e.trim().is_empty())
            })
            .collect()
    }

    /// 汇总当前缓存实例与账号中出现过的所有区域 ID（去重排序）。
    pub fn available_regions(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for inst in &self.instances {
            if self
                .selected_account_id
                .as_ref()
                .is_none_or(|aid| &inst.account_id == aid)
                && !inst.region.trim().is_empty()
            {
                set.insert(inst.region.clone());
            }
        }
        for acc in &self.accounts {
            if self
                .selected_account_id
                .as_ref()
                .is_none_or(|aid| &acc.id == aid)
            {
                for r in &acc.regions {
                    if !r.trim().is_empty() {
                        set.insert(r.clone());
                    }
                }
            }
        }
        set.into_iter().collect()
    }

    /// 汇总当前账号和实例中出现过的所有环境标签（去重排序）。
    pub fn available_envs(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for acc in &self.accounts {
            if !acc.env.trim().is_empty() {
                set.insert(acc.env.trim().to_string());
            }
        }
        for inst in &self.instances {
            if !inst.env.trim().is_empty() {
                set.insert(inst.env.trim().to_string());
            }
        }
        set.into_iter().collect()
    }

    // ---- 无头测试注入辅助方法 ----

    /// 无头测试辅助：直接注入云账号列表。
    pub fn set_accounts_for_test(&mut self, accounts: Vec<CloudAccount>, cx: &mut Context<Self>) {
        self.accounts = accounts;
        cx.emit(CloudStoreEvent::Reloaded);
        cx.notify();
    }

    /// 无头测试辅助：直接注入云实例列表并清理无效勾选。
    pub fn set_instances_for_test(
        &mut self,
        instances: Vec<CloudInstance>,
        cx: &mut Context<Self>,
    ) {
        let live: BTreeSet<InstanceKey> = instances.iter().map(Self::instance_key).collect();
        self.selected.retain(|k| live.contains(k));
        self.instances = instances;
        cx.emit(CloudStoreEvent::Reloaded);
        cx.notify();
    }

    /// 无头测试辅助：直接注入安全组与入站规则数据。
    pub fn set_security_groups_for_test(
        &mut self,
        groups: Vec<SecurityGroup>,
        cx: &mut Context<Self>,
    ) {
        self.security_groups = groups;
        self.sg_error = None;
        cx.emit(CloudStoreEvent::Reloaded);
        cx.notify();
    }

    /// 无头测试辅助：直接注入临时安全组放行规则列表。
    pub fn set_temp_rules_for_test(
        &mut self,
        rules: Vec<TempSecurityRule>,
        cx: &mut Context<Self>,
    ) {
        self.temp_rules = rules;
        cx.notify();
    }

    /// 无头测试辅助：直接注入云盘列表。
    pub fn set_disks_for_test(&mut self, disks: Vec<CloudDisk>, cx: &mut Context<Self>) {
        self.disks = disks;
        self.storage_error = None;
        cx.notify();
    }

    /// 无头测试辅助：直接注入云盘快照列表。
    pub fn set_snapshots_for_test(
        &mut self,
        snapshots: Vec<CloudSnapshot>,
        cx: &mut Context<Self>,
    ) {
        self.snapshots = snapshots;
        cx.notify();
    }

    /// 无头测试辅助：直接设置安全组与存储页签的目标实例键。
    pub fn set_target_instance_for_test(
        &mut self,
        key: Option<InstanceKey>,
        cx: &mut Context<Self>,
    ) {
        self.target_instance_key = key;
        cx.emit(CloudStoreEvent::Reloaded);
        cx.notify();
    }

    /// 无头测试辅助：覆盖 CSV 导出输出目录（避免污染用户下载目录）。
    pub fn set_export_dir_for_test(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        self.export_dir_override = dir;
        cx.notify();
    }

    /// 无头测试辅助：直接设置当前选中的账号 ID。
    pub fn set_selected_account_for_test(
        &mut self,
        account_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.selected_account_id = account_id;
        cx.notify();
    }

    /// 无头测试辅助：直接注入指定云账号的余额与费用摘要。
    pub fn set_billing_for_test(&mut self, summary: BillingSummary, cx: &mut Context<Self>) {
        let account_id = summary.account_id.clone();
        self.billing_errors.remove(&account_id);
        if self.billing_loading_account_id.as_deref() == Some(account_id.as_str()) {
            self.billing_loading_account_id = None;
        }
        self.billing_summaries.insert(account_id, summary);
        cx.notify();
    }

    /// 无头测试辅助：直接注入指定云实例在对应时间窗口的监控指标数据。
    pub fn set_metrics_for_test(&mut self, metrics: InstanceMetrics, cx: &mut Context<Self>) {
        let injected_key = (
            metrics.region.clone(),
            metrics.instance_id.clone(),
            metrics.window_minutes,
        );
        self.metrics_injected_keys.insert(injected_key);

        let matched_accounts: Vec<String> = self
            .instances
            .iter()
            .filter(|i| i.region == metrics.region && i.instance_id == metrics.instance_id)
            .map(|i| i.account_id.clone())
            .collect();
        for aid in matched_accounts {
            let key = (
                aid,
                metrics.region.clone(),
                metrics.instance_id.clone(),
                metrics.window_minutes,
            );
            self.metrics_errors.remove(&key);
            self.metrics_cache.insert(key, metrics.clone());
        }
        let fallback = (
            String::new(),
            metrics.region.clone(),
            metrics.instance_id.clone(),
            metrics.window_minutes,
        );
        self.metrics_errors.remove(&fallback);
        self.metrics_cache.insert(fallback, metrics);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ops_cloud::InstanceKind;
    use std::collections::BTreeMap;

    fn make_account(id: &str, read_only: bool) -> CloudAccount {
        CloudAccount {
            id: id.into(),
            provider: ProviderKind::Aliyun,
            name: id.into(),
            access_key_id: "AK".into(),
            has_secret: true,
            extra: serde_json::json!({}),
            regions: vec!["cn-hangzhou".into()],
            env: "test".into(),
            read_only,
            enabled: true,
            auto_sync_minutes: 0,
            last_sync_at: None,
            last_sync_error: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn make_instance(account_id: &str, instance_id: &str, gone: bool) -> CloudInstance {
        CloudInstance {
            account_id: account_id.into(),
            provider: ProviderKind::Aliyun,
            account_name: account_id.into(),
            env: "test".into(),
            region: "cn-hangzhou".into(),
            instance_id: instance_id.into(),
            kind: InstanceKind::Vm,
            name: instance_id.into(),
            public_ip: "1.1.1.1".into(),
            private_ip: "10.0.0.1".into(),
            os: "Linux".into(),
            status: "Running".into(),
            instance_type: "ecs.c6.large".into(),
            zone: "cn-hangzhou-a".into(),
            charge_type: "PostPaid".into(),
            expire_at: String::new(),
            tags: BTreeMap::new(),
            gone,
            synced_at: String::new(),
            linked_host_id: None,
        }
    }

    #[test]
    fn all_selected_read_only_ignores_gone_writable_instances() {
        let mut store = CloudStore::new();
        store.accounts = vec![make_account("acc-rw", false), make_account("acc-ro", true)];
        let gone_rw = make_instance("acc-rw", "i-gone-rw", true);
        let active_ro = make_instance("acc-ro", "i-active-ro", false);
        let active_rw = make_instance("acc-rw", "i-active-rw", false);
        store.instances = vec![gone_rw.clone(), active_ro.clone(), active_rw.clone()];

        // 仅勾选已失联可写实例与在线只读实例时，活跃实例全为只读，应返回 true
        store.selected = [
            CloudStore::instance_key(&gone_rw),
            CloudStore::instance_key(&active_ro),
        ]
        .into_iter()
        .collect();
        assert!(store.all_selected_read_only());

        // 仅勾选已失联实例时无有效可执行目标，返回 false
        store.selected = [CloudStore::instance_key(&gone_rw)].into_iter().collect();
        assert!(!store.all_selected_read_only());

        // 同时勾选在线可写与在线只读实例时，不全为只读，返回 false
        store.selected = [
            CloudStore::instance_key(&active_ro),
            CloudStore::instance_key(&active_rw),
        ]
        .into_iter()
        .collect();
        assert!(!store.all_selected_read_only());
    }

    #[test]
    fn billable_accounts_respects_capabilities_matrix() {
        let mut store = CloudStore::new();
        let mut ali = make_account("ali", false);
        ali.provider = ProviderKind::Aliyun;
        let mut tencent = make_account("tx", false);
        tencent.provider = ProviderKind::Tencent;
        let mut aws = make_account("aws", false);
        aws.provider = ProviderKind::Aws;
        let mut do_acc = make_account("do", false);
        do_acc.provider = ProviderKind::DigitalOcean;
        let mut vultr = make_account("vultr", false);
        vultr.provider = ProviderKind::Vultr;

        store.accounts = vec![ali, tencent, aws, do_acc, vultr];
        let ids: Vec<&str> = store
            .billable_accounts()
            .into_iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, vec!["ali", "tx", "do"]);
    }
}
