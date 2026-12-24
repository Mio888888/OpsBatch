//! The workflow executor's window onto the app: commands and transfers go through the same services as the batch
//! window, confirmations are handed to the UI, sleeping uses the executor's timers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;
use futures::FutureExt as _;
use gpui_kit::BackgroundExecutor;
use ops_cloud::{
    validate_cloud_region, CloudAccount, CloudDisk, CloudError, HostCloudLinkInfo, InstanceAction,
    InstanceFilter, InstanceKind, NewCloudOperation, OpResult,
};
use ops_core::db::Database;
use ops_ssh::Ctx;
use ops_workflow::executor::{CommandOutput, CommandSpec, WorkflowRuntime, CONFIRM_TIMEOUT_SECS};
use ops_workflow::model::CloudActionConfig;

use crate::batch_exec::OutputEvent;
use crate::library::exec;
use crate::services::blocking;

pub struct ConfirmRequest {
    pub node_name: String,
    pub description: String,
    pub reply: oneshot::Sender<bool>,
}

pub struct AppRuntime {
    ctx: Arc<Ctx>,
    executor: BackgroundExecutor,
    confirm_tx: flume::Sender<ConfirmRequest>,
    cancelled: Arc<AtomicBool>,
}

impl AppRuntime {
    pub fn new(
        ctx: Arc<Ctx>,
        executor: BackgroundExecutor,
        confirm_tx: flume::Sender<ConfirmRequest>,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            ctx,
            executor,
            confirm_tx,
            cancelled,
        }
    }
}

/// Fold the per-host result events into the node output (`[host] text` lines; any failed/timeout host fails the node).
pub fn fold_outputs(events: impl IntoIterator<Item = OutputEvent>) -> CommandOutput {
    let mut output = String::new();
    let mut success = true;
    let mut exit_code = 0;
    for ev in events {
        if !ev.output.is_empty() {
            if !output.is_empty() {
                output.push('\n');
            }
            let who = if ev.host_name.is_empty() {
                &ev.host_id
            } else {
                &ev.host_name
            };
            output.push_str(&format!("[{who}] {}", ev.output));
        }
        if ev.status == "failed" || ev.status == "timeout" {
            success = false;
            exit_code = match ev.exit_code {
                Some(c) if c != 0 => c as i32,
                _ => 1,
            };
        }
    }
    CommandOutput {
        output,
        success,
        exit_code,
    }
}

impl WorkflowRuntime for AppRuntime {
    async fn run_command(
        &self,
        host_ids: &[String],
        command: &str,
        spec: CommandSpec,
    ) -> Result<CommandOutput, String> {
        let task_id = uuid::Uuid::new_v4().to_string();
        // Subscribe first so nothing emitted while the task starts is lost.
        let outputs = self.ctx.events.subscribe(format!("exec:{task_id}:output"));
        let done = self.ctx.events.subscribe(format!("exec:{task_id}:done"));
        exec::dispatch(
            self.ctx.clone(),
            task_id.clone(),
            host_ids.to_vec(),
            command.to_string(),
            10,
            spec.ssh_timeout_secs,
            None,
        )
        .await?;

        // 区分正常完成、超时与用户取消：超时或取消立即终止远端任务并强制返回失败（exit_code = 124），
        // 避免卡死主机超时被误判为 success: true。
        let mut done_fut = done.recv_async().fuse();
        let mut cap = self
            .executor
            .timer(Duration::from_secs(spec.wait_cap_secs))
            .fuse();
        let cancel_flag = self.cancelled.clone();
        let exec = self.executor.clone();
        let mut cancel_watch = Box::pin(async move {
            loop {
                if cancel_flag.load(Ordering::Acquire) {
                    break;
                }
                exec.timer(Duration::from_millis(100)).await;
            }
        })
        .fuse();

        let abort_reason: Option<&'static str> = futures::select! {
            res = done_fut => match res {
                Ok(_) => None,
                Err(_) => Some("命令执行通道意外关闭"),
            },
            _ = cap => Some("命令执行超时"),
            _ = cancel_watch => Some("用户取消"),
        };

        if let Some(reason) = abort_reason {
            let _ = ops_ssh::execution::cancel_execution(&self.ctx.db, task_id).await;
            let mut folded = fold_outputs(
                outputs
                    .try_iter()
                    .filter_map(|ev| ev.parse::<OutputEvent>()),
            );
            folded.success = false;
            folded.exit_code = 124;
            if folded.output.is_empty() {
                folded.output = reason.to_string();
            } else {
                folded.output.push('\n');
                folded.output.push_str(reason);
            }
            return Ok(folded);
        }

        Ok(fold_outputs(
            outputs
                .try_iter()
                .filter_map(|ev| ev.parse::<OutputEvent>()),
        ))
    }

    async fn transfer(
        &self,
        host_ids: &[String],
        direction: &str,
        local_path: &str,
        remote_path: &str,
        timeout_secs: u64,
    ) -> Result<(), String> {
        let ctx = self.ctx.clone();
        let request = ops_ssh::transfer::TransferRequest {
            task_id: None,
            direction: direction.to_string(),
            host_ids: host_ids.to_vec(),
            local_path: local_path.to_string(),
            remote_path: remote_path.to_string(),
            remote_paths: None,
            timeout: Some(timeout_secs),
            concurrency: None,
        };
        blocking(move || {
            ops_ssh::transfer::file_transfer(ctx.clone(), &ctx.db, request).map(|_| ())
        })
        .await
    }

    async fn cloud_action(
        &self,
        host_ids: &[String],
        config: &str,
    ) -> Result<CommandOutput, String> {
        let db = self.ctx.db.clone();
        let hosts = host_ids.to_vec();
        let raw_config = config.to_string();
        let cancelled = Arc::clone(&self.cancelled);
        blocking(move || {
            execute_cloud_action_sync_with_cancel(&db, &hosts, &raw_config, &cancelled)
        })
        .await
    }

    async fn confirm(&self, node_name: &str, description: &str) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let (reply, answer) = oneshot::channel();
        if self
            .confirm_tx
            .send(ConfirmRequest {
                node_name: node_name.into(),
                description: description.into(),
                reply,
            })
            .is_err()
        {
            return false;
        }
        // 支持取消抢占与最大等待超时，防止无人值守任务或取消后永久挂起。
        let mut answer_fut = answer.fuse();
        let mut timeout = self
            .executor
            .timer(Duration::from_secs(CONFIRM_TIMEOUT_SECS))
            .fuse();
        let cancel_flag = self.cancelled.clone();
        let exec = self.executor.clone();
        let mut cancel_watch = Box::pin(async move {
            loop {
                if cancel_flag.load(Ordering::Acquire) {
                    break;
                }
                exec.timer(Duration::from_millis(100)).await;
            }
        })
        .fuse();
        futures::select! {
            res = answer_fut => res.unwrap_or(false) && !self.cancelled.load(Ordering::Acquire),
            _ = timeout => false,
            _ = cancel_watch => false,
        }
    }

    async fn sleep(&self, duration: Duration) {
        let step = Duration::from_millis(50);
        let mut remaining = duration;
        while !remaining.is_zero() {
            if self.cancelled.load(Ordering::Acquire) {
                return;
            }
            let chunk = remaining.min(step);
            self.executor.timer(chunk).await;
            remaining = remaining.saturating_sub(chunk);
        }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// 编排执行云操作节点的内部抽象接口，便于生产走 `ops_cloud::service` 与单测注入 Mock。
trait CloudWorkflowOps {
    fn get_host_cloud_link(&self, host_id: &str) -> Result<Option<HostCloudLinkInfo>, CloudError>;
    fn get_account(&self, account_id: &str) -> Result<CloudAccount, CloudError>;
    fn resolve_instance_kind(
        &self,
        account_id: &str,
        region: &str,
        instance_id: &str,
    ) -> InstanceKind;
    /// 批量预加载同一账号/区域内实例类型映射，消除手动模式逐台查库的 N+1 问题。
    fn resolve_instance_kinds(
        &self,
        account_id: &str,
        region: &str,
        instance_ids: &[String],
    ) -> HashMap<String, InstanceKind> {
        instance_ids
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    self.resolve_instance_kind(account_id, region, id),
                )
            })
            .collect()
    }
    fn execute_instance_action(
        &self,
        account_id: &str,
        region: &str,
        kind: InstanceKind,
        instance_ids: &[String],
        action: InstanceAction,
        source: &str,
    ) -> Result<OpResult, CloudError>;
    fn list_disks(
        &self,
        account_id: &str,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError>;
    fn create_snapshot(
        &self,
        account_id: &str,
        region: &str,
        disk_id: &str,
        name: &str,
        source: &str,
    ) -> Result<OpResult, CloudError>;
    fn record_read_only_blocked(
        &self,
        account: &CloudAccount,
        region: &str,
        resource_id: &str,
        action_name: &str,
        params: serde_json::Value,
        source: &str,
    ) -> CloudError;
}

struct ServiceCloudOps<'a> {
    db: &'a Database,
}

impl CloudWorkflowOps for ServiceCloudOps<'_> {
    fn get_host_cloud_link(&self, host_id: &str) -> Result<Option<HostCloudLinkInfo>, CloudError> {
        ops_cloud::service::get_host_cloud_link(self.db, host_id)
    }

    fn get_account(&self, account_id: &str) -> Result<CloudAccount, CloudError> {
        ops_cloud::service::get_account(self.db, account_id)
    }

    fn resolve_instance_kind(
        &self,
        account_id: &str,
        region: &str,
        instance_id: &str,
    ) -> InstanceKind {
        self.resolve_instance_kinds(
            account_id,
            region,
            std::slice::from_ref(&instance_id.to_string()),
        )
        .get(instance_id)
        .copied()
        .unwrap_or(InstanceKind::Vm)
    }

    fn resolve_instance_kinds(
        &self,
        account_id: &str,
        region: &str,
        _instance_ids: &[String],
    ) -> HashMap<String, InstanceKind> {
        let filter = InstanceFilter {
            account_id: Some(account_id.to_string()),
            region: Some(region.to_string()),
            include_gone: true,
            ..Default::default()
        };
        ops_cloud::service::list_cached_instances(self.db, &filter)
            .ok()
            .into_iter()
            .flatten()
            .map(|inst| (inst.instance_id, inst.kind))
            .collect()
    }

    fn execute_instance_action(
        &self,
        account_id: &str,
        region: &str,
        kind: InstanceKind,
        instance_ids: &[String],
        action: InstanceAction,
        source: &str,
    ) -> Result<OpResult, CloudError> {
        ops_cloud::service::execute_instance_action(
            self.db,
            account_id,
            region,
            kind,
            instance_ids,
            action,
            source,
        )
    }

    fn list_disks(
        &self,
        account_id: &str,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError> {
        ops_cloud::service::list_disks(self.db, account_id, region, instance_id)
    }

    fn create_snapshot(
        &self,
        account_id: &str,
        region: &str,
        disk_id: &str,
        name: &str,
        source: &str,
    ) -> Result<OpResult, CloudError> {
        ops_cloud::service::create_snapshot(self.db, account_id, region, disk_id, name, source)
    }

    fn record_read_only_blocked(
        &self,
        account: &CloudAccount,
        region: &str,
        resource_id: &str,
        action_name: &str,
        params: serde_json::Value,
        source: &str,
    ) -> CloudError {
        let msg = format!(
            "账号 {} ({}) 已开启只读保护，拦截 {} 操作",
            account.name, account.id, action_name
        );
        let _ = ops_cloud::store::record_operation(
            self.db,
            NewCloudOperation {
                account_id: account.id.clone(),
                region: region.to_string(),
                resource_id: resource_id.to_string(),
                action: action_name.to_string(),
                params,
                status: "blocked".to_string(),
                request_id: String::new(),
                error: msg.clone(),
                source: source.to_string(),
            },
        );
        CloudError::ReadOnlyBlocked(msg)
    }
}

#[derive(Debug, Clone)]
enum ParsedCloudAction {
    Lifecycle(InstanceAction),
    Snapshot,
}

#[derive(Debug, Clone)]
struct ResolvedTarget {
    label: String,
    account_id: String,
    region: String,
    instance_id: String,
    kind: InstanceKind,
}

fn parse_cloud_action_kind(raw: &str) -> Result<ParsedCloudAction, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "snapshot" => Ok(ParsedCloudAction::Snapshot),
        other => InstanceAction::parse(other)
            .map(ParsedCloudAction::Lifecycle)
            .map_err(|_| format!("不支持的云操作类型: {raw}")),
    }
}

/// 优先选取系统盘（`system`/`root`），不存在时退回首块云盘。
fn pick_target_disk(disks: &[CloudDisk]) -> Option<&CloudDisk> {
    disks
        .iter()
        .find(|d| {
            d.disk_type.eq_ignore_ascii_case("system") || d.disk_type.eq_ignore_ascii_case("root")
        })
        .or_else(|| disks.first())
}

fn format_instance_op_summary(
    action: InstanceAction,
    region: &str,
    instance_ids: &[String],
    res: &OpResult,
) -> String {
    let req_part = if res.request_id.trim().is_empty() {
        String::new()
    } else {
        format!(" (RequestId: {})", res.request_id.trim())
    };
    let summary = if res.message.trim().is_empty() {
        format!("已对 {} 执行 {}", instance_ids.join(","), action.as_str())
    } else {
        res.message.trim().to_string()
    };
    format!(
        "[{region} · {}] {summary}{req_part}",
        instance_ids.join(",")
    )
}

fn format_snapshot_summary(region: &str, disk_id: &str, snap_name: &str, res: &OpResult) -> String {
    let snap_id = res
        .instance_ids
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let req_part = if res.request_id.trim().is_empty() {
        String::new()
    } else {
        format!(" (RequestId: {})", res.request_id.trim())
    };
    let msg_part = if res.message.trim().is_empty() {
        format!("快照名称 {snap_name}")
    } else {
        res.message.trim().to_string()
    };
    format!("[{region} · {disk_id}] 快照 {snap_id}: {msg_part}{req_part}")
}

/// 在后台线程中执行单次工作流 `cloudAction` 节点逻辑，返回标准化 `CommandOutput`。
fn snapshot_name_for_target(base_name: &str, target_id: &str, idx: usize, total: usize) -> String {
    if total <= 1 {
        return base_name.to_string();
    }
    let clean_suffix: String = target_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let tail: String = clean_suffix
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let suffix = tail.trim_matches('-');
    if suffix.is_empty() {
        format!("{base_name}-{}", idx + 1)
    } else {
        format!("{base_name}-{suffix}-{}", idx + 1)
    }
}

pub fn execute_cloud_action_sync(
    db: &Database,
    host_ids: &[String],
    raw_config: &str,
) -> Result<CommandOutput, String> {
    let never_cancelled = AtomicBool::new(false);
    execute_cloud_action_sync_with_cancel(db, host_ids, raw_config, &never_cancelled)
}

pub fn execute_cloud_action_sync_with_cancel(
    db: &Database,
    host_ids: &[String],
    raw_config: &str,
    cancelled: &AtomicBool,
) -> Result<CommandOutput, String> {
    execute_cloud_action_with(&ServiceCloudOps { db }, host_ids, raw_config, cancelled)
}

fn execute_cloud_action_with<O: CloudWorkflowOps>(
    ops: &O,
    host_ids: &[String],
    raw_config: &str,
    cancelled: &AtomicBool,
) -> Result<CommandOutput, String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("用户取消".to_string());
    }
    let cfg =
        CloudActionConfig::parse(raw_config).map_err(|e| format!("云操作配置解析失败: {e}"))?;
    let action = parse_cloud_action_kind(&cfg.action)?;

    let explicit_account = cfg.account_id.trim();
    let explicit_region = cfg.region.trim();
    let use_host_links = cfg.use_selected_hosts;
    // 开启使用选中主机时忽略手填 diskId，避免把单一云盘 ID 跨账号/跨区域广播
    let explicit_disk = if use_host_links {
        ""
    } else {
        cfg.disk_id.trim()
    };
    let explicit_instances: Vec<String> = cfg
        .instance_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut targets: Vec<ResolvedTarget> = Vec::new();
    let mut output_lines: Vec<String> = Vec::new();
    let mut error_lines: Vec<String> = Vec::new();
    let mut success_count = 0usize;

    if use_host_links {
        let mut unique_hosts: Vec<String> = Vec::new();
        for id in host_ids {
            let clean = id.trim();
            if !clean.is_empty() && !unique_hosts.iter().any(|x| x == clean) {
                unique_hosts.push(clean.to_string());
            }
        }
        if unique_hosts.is_empty() {
            return Err("未选择目标主机，无法解析云实例关联信息".to_string());
        }
        for host_id in &unique_hosts {
            match ops.get_host_cloud_link(host_id) {
                Ok(Some(link)) => {
                    let label = if link.instance_name.trim().is_empty() {
                        link.instance_id.clone()
                    } else {
                        format!("{} ({})", link.instance_name.trim(), link.instance_id)
                    };
                    if link.gone {
                        error_lines.push(format!(
                            "[{label}] 云实例 {} ({}) 已在云端失联",
                            link.instance_id, link.region
                        ));
                    } else {
                        targets.push(ResolvedTarget {
                            label,
                            account_id: link.account_id,
                            region: link.region,
                            instance_id: link.instance_id,
                            kind: link.kind,
                        });
                    }
                }
                Ok(None) => {
                    error_lines.push(format!("[{host_id}] 未关联云实例"));
                }
                Err(err) => {
                    error_lines.push(format!("[{host_id}] 查询云实例关联失败: {err}"));
                }
            }
        }
    } else {
        if explicit_account.is_empty() {
            return Err("手动模式下云账号 ID 不能为空".to_string());
        }
        if explicit_region.is_empty() {
            return Err("手动模式下目标区域不能为空".to_string());
        }
        validate_cloud_region(explicit_region).map_err(|e| e.to_string())?;
        // 预先校验账号存在，给出明确提示
        ops.get_account(explicit_account)
            .map_err(|e| e.to_string())?;

        match action {
            ParsedCloudAction::Lifecycle(_) => {
                if explicit_instances.is_empty() {
                    return Err("手动模式下至少需要指定一个云实例 ID".to_string());
                }
                let kind_map = ops.resolve_instance_kinds(
                    explicit_account,
                    explicit_region,
                    &explicit_instances,
                );
                for inst_id in &explicit_instances {
                    let kind = kind_map.get(inst_id).copied().unwrap_or(InstanceKind::Vm);
                    targets.push(ResolvedTarget {
                        label: inst_id.clone(),
                        account_id: explicit_account.to_string(),
                        region: explicit_region.to_string(),
                        instance_id: inst_id.clone(),
                        kind,
                    });
                }
            }
            ParsedCloudAction::Snapshot => {
                if explicit_disk.is_empty() && explicit_instances.is_empty() {
                    return Err("快照操作需指定云盘 ID 或目标实例 ID".to_string());
                }
                if !explicit_disk.is_empty() {
                    targets.push(ResolvedTarget {
                        label: explicit_disk.to_string(),
                        account_id: explicit_account.to_string(),
                        region: explicit_region.to_string(),
                        instance_id: explicit_instances.first().cloned().unwrap_or_default(),
                        kind: InstanceKind::Vm,
                    });
                } else {
                    for inst_id in &explicit_instances {
                        targets.push(ResolvedTarget {
                            label: inst_id.clone(),
                            account_id: explicit_account.to_string(),
                            region: explicit_region.to_string(),
                            instance_id: inst_id.clone(),
                            kind: InstanceKind::Vm,
                        });
                    }
                }
            }
        }
    }

    match action {
        ParsedCloudAction::Lifecycle(inst_action) => {
            let mut groups: BTreeMap<(String, String, InstanceKind), Vec<String>> = BTreeMap::new();
            for target in targets {
                let list = groups
                    .entry((target.account_id, target.region, target.kind))
                    .or_default();
                if !list.iter().any(|x| x == &target.instance_id) {
                    list.push(target.instance_id);
                }
            }
            for ((account_id, region, kind), instance_ids) in groups {
                if cancelled.load(Ordering::Acquire) {
                    return Err("用户取消".to_string());
                }
                match ops.execute_instance_action(
                    &account_id,
                    &region,
                    kind,
                    &instance_ids,
                    inst_action,
                    "workflow",
                ) {
                    Ok(res) => {
                        success_count += 1;
                        output_lines.push(format_instance_op_summary(
                            inst_action,
                            &region,
                            &instance_ids,
                            &res,
                        ));
                    }
                    Err(err) => {
                        error_lines.push(format!("[{region} · {}] {err}", instance_ids.join(",")));
                    }
                }
            }
        }
        ParsedCloudAction::Snapshot => {
            let base_snap_name = {
                let trimmed = cfg.snapshot_name.trim();
                if trimmed.is_empty() {
                    format!("wf-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"))
                } else {
                    trimmed.to_string()
                }
            };

            if !explicit_disk.is_empty() {
                let mut seen_disks: HashSet<(String, String, String)> = HashSet::new();
                let mut unique_targets = Vec::new();
                for target in targets {
                    let key = (
                        target.account_id.clone(),
                        target.region.clone(),
                        explicit_disk.to_string(),
                    );
                    if seen_disks.insert(key) {
                        unique_targets.push(target);
                    }
                }
                let total = unique_targets.len();
                for (idx, target) in unique_targets.into_iter().enumerate() {
                    if cancelled.load(Ordering::Acquire) {
                        return Err("用户取消".to_string());
                    }
                    let snap_name =
                        snapshot_name_for_target(&base_snap_name, explicit_disk, idx, total);
                    match ops.create_snapshot(
                        &target.account_id,
                        &target.region,
                        explicit_disk,
                        &snap_name,
                        "workflow",
                    ) {
                        Ok(res) => {
                            success_count += 1;
                            output_lines.push(format_snapshot_summary(
                                &target.region,
                                explicit_disk,
                                &snap_name,
                                &res,
                            ));
                        }
                        Err(err) => {
                            error_lines
                                .push(format!("[{} · {}] {err}", target.region, explicit_disk));
                        }
                    }
                }
            } else {
                let mut seen_instances: HashSet<(String, String, String)> = HashSet::new();
                let mut unique_targets = Vec::new();
                for target in targets {
                    let key = (
                        target.account_id.clone(),
                        target.region.clone(),
                        target.instance_id.clone(),
                    );
                    if seen_instances.insert(key) {
                        unique_targets.push(target);
                    }
                }
                let total = unique_targets.len();
                for (idx, target) in unique_targets.into_iter().enumerate() {
                    if cancelled.load(Ordering::Acquire) {
                        return Err("用户取消".to_string());
                    }
                    let snap_name =
                        snapshot_name_for_target(&base_snap_name, &target.instance_id, idx, total);

                    // 提前校验区域并拦截至少一次只读账号（避免在拦截前向外发起 list_disks 查询）
                    if let Err(err) = validate_cloud_region(&target.region) {
                        error_lines.push(format!("[{}] {err}", target.label));
                        continue;
                    }
                    match ops.get_account(&target.account_id) {
                        Ok(account) if account.read_only => {
                            let err = ops.record_read_only_blocked(
                                &account,
                                &target.region,
                                &target.instance_id,
                                "create_snapshot",
                                serde_json::json!({
                                    "instance_id": target.instance_id,
                                    "name": snap_name,
                                }),
                                "workflow",
                            );
                            error_lines.push(format!("[{}] {err}", target.label));
                            continue;
                        }
                        Err(err) => {
                            error_lines.push(format!("[{}] {err}", target.label));
                            continue;
                        }
                        Ok(_) => {}
                    }

                    let disks = match ops.list_disks(
                        &target.account_id,
                        &target.region,
                        &target.instance_id,
                    ) {
                        Ok(d) => d,
                        Err(err) => {
                            error_lines.push(format!("[{}] 查询云盘失败: {err}", target.label));
                            continue;
                        }
                    };
                    if cancelled.load(Ordering::Acquire) {
                        return Err("用户取消".to_string());
                    }
                    let Some(disk) = pick_target_disk(&disks) else {
                        error_lines.push(format!(
                            "[{}] 实例 {} 未查询到可快照的云盘",
                            target.label, target.instance_id
                        ));
                        continue;
                    };

                    match ops.create_snapshot(
                        &target.account_id,
                        &target.region,
                        &disk.disk_id,
                        &snap_name,
                        "workflow",
                    ) {
                        Ok(res) => {
                            success_count += 1;
                            output_lines.push(format_snapshot_summary(
                                &target.region,
                                &disk.disk_id,
                                &snap_name,
                                &res,
                            ));
                        }
                        Err(err) => {
                            error_lines
                                .push(format!("[{} · {}] {err}", target.region, disk.disk_id));
                        }
                    }
                }
            }
        }
    }

    if error_lines.is_empty() {
        Ok(CommandOutput {
            output: output_lines.join("\n"),
            success: true,
            exit_code: 0,
        })
    } else if success_count == 0 {
        Err(error_lines.join("\n"))
    } else {
        output_lines.extend(error_lines);
        Ok(CommandOutput {
            output: output_lines.join("\n"),
            success: false,
            exit_code: 1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(host: &str, name: &str, status: &str, output: &str, code: Option<i64>) -> OutputEvent {
        OutputEvent {
            host_id: host.into(),
            host_name: name.into(),
            status: status.into(),
            output: output.into(),
            exit_code: code,
            duration: None,
        }
    }

    #[test]
    fn outputs_are_labelled_per_host_and_failures_win() {
        let ok = fold_outputs([
            ev("h1", "web", "success", "up", Some(0)),
            ev("h2", "", "success", "also up", Some(0)),
        ]);
        assert_eq!(
            ok,
            CommandOutput {
                output: "[web] up\n[h2] also up".into(),
                success: true,
                exit_code: 0
            }
        );
        let bad = fold_outputs([
            ev("h1", "web", "success", "up", Some(0)),
            ev("h2", "db", "failed", "no", Some(5)),
            ev("h3", "x", "timeout", "", None),
        ]);
        assert_eq!(
            (bad.success, bad.exit_code),
            (false, 1),
            "the last failing host decides the exit code; 0/None become 1"
        );
        assert!(bad.output.contains("[db] no"));
        assert_eq!(
            fold_outputs([]),
            CommandOutput {
                output: String::new(),
                success: true,
                exit_code: 0
            }
        );
    }

    #[derive(Default)]
    struct MockCloudOps {
        links: std::collections::HashMap<String, HostCloudLinkInfo>,
        accounts: std::collections::HashMap<String, CloudAccount>,
        disks: std::collections::HashMap<String, Vec<CloudDisk>>,
        action_calls: std::cell::RefCell<
            Vec<(
                String,
                String,
                InstanceKind,
                Vec<String>,
                InstanceAction,
                String,
            )>,
        >,
        snapshot_calls: std::cell::RefCell<Vec<(String, String, String, String, String)>>,
    }

    impl CloudWorkflowOps for MockCloudOps {
        fn get_host_cloud_link(
            &self,
            host_id: &str,
        ) -> Result<Option<HostCloudLinkInfo>, CloudError> {
            Ok(self.links.get(host_id).cloned())
        }

        fn get_account(&self, account_id: &str) -> Result<CloudAccount, CloudError> {
            self.accounts
                .get(account_id)
                .cloned()
                .ok_or_else(|| CloudError::Storage(format!("account {account_id} missing")))
        }

        fn resolve_instance_kind(
            &self,
            _account_id: &str,
            _region: &str,
            _instance_id: &str,
        ) -> InstanceKind {
            InstanceKind::Vm
        }

        fn execute_instance_action(
            &self,
            account_id: &str,
            region: &str,
            kind: InstanceKind,
            instance_ids: &[String],
            action: InstanceAction,
            source: &str,
        ) -> Result<OpResult, CloudError> {
            self.action_calls.borrow_mut().push((
                account_id.to_string(),
                region.to_string(),
                kind,
                instance_ids.to_vec(),
                action,
                source.to_string(),
            ));
            Ok(OpResult {
                action,
                region: region.to_string(),
                instance_ids: instance_ids.to_vec(),
                request_id: "req-inst-100".to_string(),
                message: format!("已对 {} 执行 {}", instance_ids.join(","), action.as_str()),
            })
        }

        fn list_disks(
            &self,
            _account_id: &str,
            _region: &str,
            instance_id: &str,
        ) -> Result<Vec<CloudDisk>, CloudError> {
            Ok(self.disks.get(instance_id).cloned().unwrap_or_default())
        }

        fn create_snapshot(
            &self,
            account_id: &str,
            region: &str,
            disk_id: &str,
            name: &str,
            source: &str,
        ) -> Result<OpResult, CloudError> {
            self.snapshot_calls.borrow_mut().push((
                account_id.to_string(),
                region.to_string(),
                disk_id.to_string(),
                name.to_string(),
                source.to_string(),
            ));
            Ok(OpResult {
                action: InstanceAction::Start,
                region: region.to_string(),
                instance_ids: vec![format!("snap-for-{disk_id}")],
                request_id: "req-snap-200".to_string(),
                message: format!("已为云盘 {disk_id} 创建快照"),
            })
        }

        fn record_read_only_blocked(
            &self,
            account: &CloudAccount,
            _region: &str,
            _resource_id: &str,
            action_name: &str,
            _params: serde_json::Value,
            _source: &str,
        ) -> CloudError {
            CloudError::ReadOnlyBlocked(format!("blocked {} {}", account.id, action_name))
        }
    }

    fn mock_account(id: &str, read_only: bool) -> CloudAccount {
        CloudAccount {
            id: id.into(),
            provider: ops_cloud::ProviderKind::Aliyun,
            name: "测试账号".into(),
            access_key_id: "ak".into(),
            has_secret: true,
            extra: serde_json::json!({}),
            regions: vec!["cn-hangzhou".into()],
            env: "prod".into(),
            read_only,
            enabled: true,
            auto_sync_minutes: 0,
            last_sync_at: None,
            last_sync_error: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn mock_link(
        host_id: &str,
        account_id: &str,
        region: &str,
        inst_id: &str,
    ) -> HostCloudLinkInfo {
        HostCloudLinkInfo {
            host_id: host_id.into(),
            account_id: account_id.into(),
            account_name: "测试账号".into(),
            provider: ops_cloud::ProviderKind::Aliyun,
            env: "prod".into(),
            read_only: false,
            region: region.into(),
            instance_id: inst_id.into(),
            instance_name: format!("node-{inst_id}"),
            kind: InstanceKind::Vm,
            gone: false,
            follow_ip: true,
        }
    }

    fn mock_disk(disk_id: &str, disk_type: &str, inst_id: &str) -> CloudDisk {
        CloudDisk {
            disk_id: disk_id.into(),
            name: disk_id.into(),
            size_gb: 40,
            category: "cloud_essd".into(),
            disk_type: disk_type.into(),
            status: "In_use".into(),
            instance_id: inst_id.into(),
            region: "cn-hangzhou".into(),
            zone: "cn-hangzhou-a".into(),
            encrypted: false,
        }
    }

    #[test]
    fn cloud_action_resolves_selected_hosts_and_picks_system_disk_for_snapshot() {
        let mut ops = MockCloudOps::default();
        ops.accounts
            .insert("acc-1".into(), mock_account("acc-1", false));
        ops.links
            .insert("h1".into(), mock_link("h1", "acc-1", "cn-hangzhou", "i-1"));
        ops.links
            .insert("h2".into(), mock_link("h2", "acc-1", "cn-hangzhou", "i-2"));
        ops.disks.insert(
            "i-1".into(),
            vec![
                mock_disk("d-data", "data", "i-1"),
                mock_disk("d-sys", "system", "i-1"),
            ],
        );

        // 1. 生命周期操作：按账号+区域+类型分组批量下发且 source="workflow"
        let out = execute_cloud_action_with(
            &ops,
            &["h1".into(), "h2".into(), "h1".into()],
            r#"{"action":"reboot","useSelectedHosts":true}"#,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(out.success);
        assert_eq!(out.exit_code, 0);
        assert!(out.output.contains("RequestId: req-inst-100"));
        assert!(out.output.contains("i-1,i-2"));
        {
            let calls = ops.action_calls.borrow();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].3, vec!["i-1".to_string(), "i-2".to_string()]);
            assert_eq!(calls[0].4, InstanceAction::Reboot);
            assert_eq!(calls[0].5, "workflow");
        }

        // 2. 快照操作：未填 diskId 时自动选择系统盘（优先于 data 盘）
        let snap_out = execute_cloud_action_with(
            &ops,
            &["h1".into()],
            r#"{"action":"snapshot","useSelectedHosts":true,"snapshotName":"pre-upgrade"}"#,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(snap_out.success);
        assert!(snap_out.output.contains("snap-for-d-sys"));
        assert!(snap_out.output.contains("RequestId: req-snap-200"));
        {
            let snap_calls = ops.snapshot_calls.borrow();
            assert_eq!(snap_calls.len(), 1);
            assert_eq!(
                snap_calls[0],
                (
                    "acc-1".into(),
                    "cn-hangzhou".into(),
                    "d-sys".into(),
                    "pre-upgrade".into(),
                    "workflow".into(),
                )
            );
        }

        // 3. 手动模式：关闭 useSelectedHosts 并显式填账号/区域/实例
        let manual_out = execute_cloud_action_with(
            &ops,
            &["h1".into()],
            r#"{"action":"stop","useSelectedHosts":false,"accountId":"acc-1","region":"ap-guangzhou","instanceIds":["i-manual"]}"#,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(manual_out.success);
        assert!(manual_out.output.contains("ap-guangzhou"));
        assert!(manual_out.output.contains("i-manual"));
        {
            let calls = ops.action_calls.borrow();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1].1, "ap-guangzhou");
            assert_eq!(calls[1].3, vec!["i-manual".to_string()]);
            assert_eq!(calls[1].4, InstanceAction::Stop);
        }

        // 4. 快照显式指定 diskId 时可直接打快照，且部分主机未关联云实例时返回部分失败摘要
        let explicit_snap = execute_cloud_action_with(
            &ops,
            &[],
            r#"{"action":"snapshot","useSelectedHosts":false,"accountId":"acc-1","region":"cn-hangzhou","diskId":"d-explicit","snapshotName":"manual-snap"}"#,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(explicit_snap.success);
        assert!(explicit_snap.output.contains("snap-for-d-explicit"));

        let partial = execute_cloud_action_with(
            &ops,
            &["h1".into(), "h-unlinked".into()],
            r#"{"action":"start","useSelectedHosts":true}"#,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!partial.success);
        assert_eq!(partial.exit_code, 1);
        assert!(partial.output.contains("i-1"));
        assert!(partial.output.contains("h-unlinked"));
    }

    #[test]
    fn cloud_action_read_only_account_blocks_and_writes_workflow_audit() {
        let core = ops_core::Core::open_temp("wf-cloud-ro").unwrap();
        let acc = ops_cloud::service::create_account(
            &core.db,
            ops_cloud::AccountInput {
                provider: ops_cloud::ProviderKind::Aliyun,
                name: "只读生产账号".into(),
                access_key_id: "ak-test".into(),
                access_key_secret: Some("sk-test".into()),
                read_only: true,
                ..Default::default()
            },
        )
        .unwrap();

        let inst = ops_cloud::CloudInstance {
            account_id: acc.id.clone(),
            provider: ops_cloud::ProviderKind::Aliyun,
            account_name: acc.name.clone(),
            env: "prod".into(),
            region: "cn-hangzhou".into(),
            instance_id: "i-ro-1".into(),
            kind: InstanceKind::Vm,
            name: "prod-web".into(),
            public_ip: "198.51.100.10".into(),
            private_ip: "10.0.0.10".into(),
            os: "Linux".into(),
            status: "running".into(),
            instance_type: "ecs.g6.large".into(),
            zone: "cn-hangzhou-a".into(),
            charge_type: "PrePaid".into(),
            expire_at: String::new(),
            tags: BTreeMap::new(),
            gone: false,
            synced_at: String::new(),
            linked_host_id: None,
        };
        let report = ops_cloud::service::enroll_instances(
            &core.db,
            &[inst],
            &ops_cloud::EnrollOptions::default(),
        )
        .unwrap();
        let host_id = &report.created_host_ids[0];

        // 1. 生命周期操作被 read_only 强制拦截并写 source="workflow", status="blocked" 审计
        let err = execute_cloud_action_sync(
            &core.db,
            std::slice::from_ref(host_id),
            r#"{"action":"reboot","useSelectedHosts":true}"#,
        )
        .unwrap_err();
        assert!(err.contains("只读"), "unexpected err: {err}");

        // 2. 快照操作（含未指定 disk_id 场景）同样被 read_only 提前拦截并写审计
        let snap_err = execute_cloud_action_sync(
            &core.db,
            std::slice::from_ref(host_id),
            r#"{"action":"snapshot","useSelectedHosts":true,"snapshotName":"blocked-snap"}"#,
        )
        .unwrap_err();
        assert!(snap_err.contains("只读"), "unexpected err: {snap_err}");

        let ops = ops_cloud::service::list_operations(&core.db, Some(&acc.id), 10).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(ops
            .iter()
            .all(|o| o.status == "blocked" && o.source == "workflow"));
        assert!(ops.iter().any(|o| o.action == "reboot"));
        assert!(ops.iter().any(|o| o.action == "create_snapshot"));
    }

    #[test]
    fn cloud_action_manual_empty_never_falls_back_multi_snap_unique_and_respects_cancel() {
        let mut ops = MockCloudOps::default();
        ops.accounts
            .insert("acc-1".into(), mock_account("acc-1", false));
        ops.links.insert(
            "h1".into(),
            mock_link("h1", "acc-1", "cn-hangzhou", "i-1111"),
        );
        ops.links.insert(
            "h2".into(),
            mock_link("h2", "acc-1", "cn-hangzhou", "i-2222"),
        );
        ops.disks.insert(
            "i-1111".into(),
            vec![mock_disk("d-sys-1", "system", "i-1111")],
        );
        ops.disks.insert(
            "i-2222".into(),
            vec![mock_disk("d-sys-2", "system", "i-2222")],
        );

        // 关闭 useSelectedHosts 且账号为空时必须报错，严禁回退操作 h1/h2
        let err = execute_cloud_action_with(
            &ops,
            &["h1".into(), "h2".into()],
            r#"{"action":"stop","useSelectedHosts":false}"#,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("云账号 ID 不能为空"), "{err}");
        assert!(ops.action_calls.borrow().is_empty());

        // useSelectedHosts=true 时忽略手填 diskId，按多台主机批量快照且快照名互异
        let batch_snap = execute_cloud_action_with(
            &ops,
            &["h1".into(), "h2".into()],
            r#"{"action":"snapshot","useSelectedHosts":true,"diskId":"d-should-ignore","snapshotName":"batch"}"#,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(batch_snap.success);
        let calls = ops.snapshot_calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_ne!(calls[0].2, "d-should-ignore");
        assert_ne!(calls[1].2, "d-should-ignore");
        assert_ne!(calls[0].3, calls[1].3);

        // 取消信号生效时拒绝执行
        let cancel_err = execute_cloud_action_with(
            &ops,
            &["h1".into()],
            r#"{"action":"start","useSelectedHosts":true}"#,
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert_eq!(cancel_err, "用户取消");
    }
}
