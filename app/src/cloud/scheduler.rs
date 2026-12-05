//! 云管理后台定时调度器：Vault 解锁后按 60 秒周期自动撤销过期临时安全组规则、
//! 同步到期云账号，并检测 7 天内即将到期实例以更新系统托盘提醒。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{App, Global, Task};
use ops_cloud::SyncSummary;
use ops_core::Core;
use ops_i18n::t;

use super::{CLOUD_ACCOUNTS_CHANGED_TOPIC, CLOUD_LINKS_CHANGED_TOPIC};

/// 后台调度轮询周期（60 秒）。
const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// 即将到期实例提前提醒天数窗口。
const EXPIRING_WITHIN_DAYS: i64 = 7;
/// 无即将到期实例时系统托盘恢复的默认提示文案。
pub const DEFAULT_TRAY_TOOLTIP: &str = "OpsBatch";

struct CloudSchedulerGlobal {
    tasks: Vec<Task<()>>,
    stop: Arc<AtomicBool>,
}

impl Global for CloudSchedulerGlobal {}

/// 单轮云调度执行结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudTickOutcome {
    pub revoked_temp_rules: usize,
    pub sync_summary: SyncSummary,
    pub expiring_count: usize,
    pub tooltip: String,
    pub logged_expiring: bool,
}

fn revoke_expired_rules_step(core: &Core) -> usize {
    match ops_cloud::service::revoke_expired_temp_rules(&core.db) {
        Ok(n) => {
            if n > 0 {
                ops_core::log::emit_log(
                    core,
                    "info",
                    "cloud",
                    &format!("云调度：已自动撤销 {n} 条过期临时安全组放行规则"),
                    "backend",
                );
            }
            n
        }
        Err(err) => {
            ops_core::log::emit_log(
                core,
                "warn",
                "cloud",
                &format!("云调度：自动撤销过期临时放行规则失败: {err}"),
                "backend",
            );
            0
        }
    }
}

fn sync_due_accounts_step(core: &Core) -> SyncSummary {
    match ops_cloud::service::sync_due_accounts(&core.db) {
        Ok(summary) => {
            if !summary.account_ids.is_empty() {
                let level = if summary.errors.is_empty() {
                    "info"
                } else {
                    "warn"
                };
                ops_core::log::emit_log(
                    core,
                    level,
                    "cloud",
                    &format!(
                        "云调度：定时同步完成 {} 个账号（{} 台实例，{} 个错误）",
                        summary.account_ids.len(),
                        summary.total_instances,
                        summary.errors.len()
                    ),
                    "backend",
                );
            }
            summary
        }
        Err(err) => {
            ops_core::log::emit_log(
                core,
                "warn",
                "cloud",
                &format!("云调度：自动同步到期账号失败: {err}"),
                "backend",
            );
            SyncSummary::default()
        }
    }
}

fn check_expiring_instances_step(
    core: &Core,
    last_expiring_sig: &mut Option<String>,
) -> (usize, String, bool) {
    match ops_cloud::service::list_expiring_instances(&core.db, EXPIRING_WITHIN_DAYS) {
        Ok(expiring) if !expiring.is_empty() => {
            let count = expiring.len();
            let sig = expiring
                .iter()
                .map(|i| {
                    format!(
                        "{}:{}:{}:{}",
                        i.account_id, i.region, i.instance_id, i.expire_at
                    )
                })
                .collect::<Vec<_>>()
                .join("|");
            let logged = if last_expiring_sig.as_deref() != Some(sig.as_str()) {
                *last_expiring_sig = Some(sig);
                let preview: Vec<String> = expiring
                    .iter()
                    .take(5)
                    .map(|i| {
                        if i.name.trim().is_empty() {
                            i.instance_id.clone()
                        } else {
                            format!("{}({})", i.name.trim(), i.instance_id)
                        }
                    })
                    .collect();
                ops_core::log::emit_log(
                    core,
                    "warn",
                    "cloud",
                    &format!(
                        "云实例到期提醒：{count} 台实例将在 7 天内到期 [{}]",
                        preview.join(", ")
                    ),
                    "backend",
                );
                true
            } else {
                false
            };
            (
                count,
                t!("cloud.tray.expiringTooltip", count = count),
                logged,
            )
        }
        Ok(_) => {
            *last_expiring_sig = None;
            (0, DEFAULT_TRAY_TOOLTIP.to_string(), false)
        }
        Err(err) => {
            ops_core::log::emit_log(
                core,
                "warn",
                "cloud",
                &format!("云调度：查询即将到期实例失败: {err}"),
                "backend",
            );
            (0, DEFAULT_TRAY_TOOLTIP.to_string(), false)
        }
    }
}

/// 在阻塞线程执行一轮支持停止标记检查的云调度任务（撤销过期临时规则 -> 同步到期账号 -> 检查到期实例与去重日志）。
pub fn run_cloud_tick_with_stop(
    core: &Core,
    last_expiring_sig: &mut Option<String>,
    stop: &AtomicBool,
) -> CloudTickOutcome {
    if stop.load(Ordering::Acquire) {
        return CloudTickOutcome {
            revoked_temp_rules: 0,
            sync_summary: SyncSummary::default(),
            expiring_count: 0,
            tooltip: DEFAULT_TRAY_TOOLTIP.to_string(),
            logged_expiring: false,
        };
    }

    // 1. 自动撤销过期临时安全组放行规则
    let revoked_temp_rules = revoke_expired_rules_step(core);
    if stop.load(Ordering::Acquire) {
        return CloudTickOutcome {
            revoked_temp_rules,
            sync_summary: SyncSummary::default(),
            expiring_count: 0,
            tooltip: DEFAULT_TRAY_TOOLTIP.to_string(),
            logged_expiring: false,
        };
    }

    // 2. 自动同步满足周期条件的到期云账号
    let sync_summary = sync_due_accounts_step(core);
    if stop.load(Ordering::Acquire) {
        return CloudTickOutcome {
            revoked_temp_rules,
            sync_summary,
            expiring_count: 0,
            tooltip: DEFAULT_TRAY_TOOLTIP.to_string(),
            logged_expiring: false,
        };
    }

    // 3. 检测 7 天内即将到期实例，更新托盘提醒并按签名去重日志
    let (expiring_count, tooltip, logged_expiring) =
        check_expiring_instances_step(core, last_expiring_sig);

    CloudTickOutcome {
        revoked_temp_rules,
        sync_summary,
        expiring_count,
        tooltip,
        logged_expiring,
    }
}

/// 在阻塞线程执行一轮云调度任务（撤销过期临时规则 -> 同步到期账号 -> 检查到期实例与去重日志）。
pub fn run_cloud_tick(core: &Core, last_expiring_sig: &mut Option<String>) -> CloudTickOutcome {
    run_cloud_tick_with_stop(core, last_expiring_sig, &AtomicBool::new(false))
}

/// 异步执行同步与到期检测任务，并返回同步摘要、最新托盘提示与更新后的去重签名。
async fn tick_sync_and_expiring(
    core: Core,
    mut last_expiring_sig: Option<String>,
    stop: Arc<AtomicBool>,
) -> Result<(SyncSummary, String, Option<String>), String> {
    ops_core::rt::run_blocking(move || {
        if stop.load(Ordering::Acquire) {
            return (
                SyncSummary::default(),
                DEFAULT_TRAY_TOOLTIP.to_string(),
                last_expiring_sig,
            );
        }
        let sync_summary = sync_due_accounts_step(&core);
        if stop.load(Ordering::Acquire) {
            return (
                sync_summary,
                DEFAULT_TRAY_TOOLTIP.to_string(),
                last_expiring_sig,
            );
        }
        let (_count, tooltip, _logged) =
            check_expiring_instances_step(&core, &mut last_expiring_sig);
        (sync_summary, tooltip, last_expiring_sig)
    })
    .await
}

/// 幂等启动 60 秒周期云调度任务（临时规则到期撤销与定期账号同步解耦独立运行），并注册应用退出取消钩子。
pub fn start(core: Core, cx: &mut App) {
    if cx.try_global::<CloudSchedulerGlobal>().is_some() {
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let hook_stop = stop.clone();
    let _ = crate::app::register_quit_hook(
        move |cx| {
            hook_stop.store(true, Ordering::SeqCst);
            if cx.try_global::<CloudSchedulerGlobal>().is_some() {
                let sched = cx.global_mut::<CloudSchedulerGlobal>();
                sched.stop.store(true, Ordering::SeqCst);
                sched.tasks.clear();
            }
        },
        cx,
    );

    // 独立任务 A：仅负责按 60 秒周期撤销过期临时安全组规则，不被慢同步阻塞
    let revoke_core = core.clone();
    let revoke_stop = stop.clone();
    let revoke_task = cx.spawn(async move |cx| loop {
        if revoke_stop.load(Ordering::Acquire) {
            break;
        }
        let c = revoke_core.clone();
        match ops_core::rt::run_blocking(move || revoke_expired_rules_step(&c)).await {
            Ok(revoked_count) => {
                if !revoke_stop.load(Ordering::Acquire) && revoked_count > 0 {
                    revoke_core
                        .events
                        .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));
                }
            }
            Err(err) => {
                ops_core::log::emit_log(
                    &revoke_core,
                    "warn",
                    "cloud",
                    &format!("云调度：临时安全组撤销后台任务异常: {err}"),
                    "backend",
                );
            }
        }
        if revoke_stop.load(Ordering::Acquire) {
            break;
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    });

    // 独立任务 B：负责定期云账号同步与 7 天到期实例提醒检查
    let sync_core = core;
    let sync_stop = stop.clone();
    let sync_task = cx.spawn(async move |cx| {
        let mut last_expiring_sig: Option<String> = None;
        loop {
            if sync_stop.load(Ordering::Acquire) {
                break;
            }
            match tick_sync_and_expiring(
                sync_core.clone(),
                last_expiring_sig.clone(),
                sync_stop.clone(),
            )
            .await
            {
                Ok((summary, tooltip, next_sig)) => {
                    last_expiring_sig = next_sig;
                    if sync_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let has_sync = !summary.account_ids.is_empty();
                    let links_changed = summary.updated_host_ips > 0 || summary.marked_gone > 0;
                    if has_sync {
                        sync_core
                            .events
                            .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));
                    }
                    if links_changed {
                        sync_core
                            .events
                            .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                    }
                    cx.update(|cx| {
                        crate::tray::set_tooltip(&tooltip, cx);
                        if links_changed {
                            if let Some(assets) = crate::stores::assets::shared(cx) {
                                assets.update(cx, |s, cx| s.reload(cx));
                            }
                        }
                    });
                }
                Err(err) => {
                    ops_core::log::emit_log(
                        &sync_core,
                        "warn",
                        "cloud",
                        &format!("云调度：同步与到期检查后台任务异常: {err}"),
                        "backend",
                    );
                }
            }
            if sync_stop.load(Ordering::Acquire) {
                break;
            }
            cx.background_executor().timer(POLL_INTERVAL).await;
        }
    });

    cx.set_global(CloudSchedulerGlobal {
        tasks: vec![revoke_task, sync_task],
        stop,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ops_cloud::{AccountInput, CloudInstance, InstanceKind, ProviderKind};
    use std::collections::BTreeMap;

    fn make_instance(account_id: &str, id: &str, expire_at: String) -> CloudInstance {
        CloudInstance {
            account_id: account_id.into(),
            provider: ProviderKind::Aliyun,
            account_name: "prod".into(),
            env: "prod".into(),
            region: "cn-hangzhou".into(),
            instance_id: id.into(),
            kind: InstanceKind::Vm,
            name: format!("node-{id}"),
            public_ip: "47.1.1.1".into(),
            private_ip: "10.0.0.1".into(),
            os: "Linux".into(),
            status: "Running".into(),
            instance_type: "ecs.c6.large".into(),
            zone: "cn-hangzhou-a".into(),
            charge_type: "PrePaid".into(),
            expire_at,
            tags: BTreeMap::new(),
            gone: false,
            synced_at: "2026-12-04 12:00:00".into(),
            linked_host_id: None,
        }
    }

    #[test]
    fn tick_updates_expiring_tooltip_dedups_logs_and_restores_default() {
        let core = ops_core::Core::open_temp("cloud-sched").unwrap();
        let acc = ops_cloud::service::create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aliyun,
                name: "test-acc".into(),
                access_key_id: "AK".into(),
                access_key_secret: Some("SK".into()),
                regions: vec!["cn-hangzhou".into()],
                ..Default::default()
            },
        )
        .unwrap();

        let soon = (chrono::Utc::now() + chrono::Duration::days(2))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let inst = make_instance(&acc.id, "i-soon-1", soon);
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[inst],
        )
        .unwrap();

        let mut sig = None;
        let first = run_cloud_tick(&core, &mut sig);
        assert_eq!(first.expiring_count, 1);
        assert!(first.logged_expiring);
        assert_ne!(first.tooltip, DEFAULT_TRAY_TOOLTIP);
        assert!(sig.is_some());

        // 相同即将到期实例集合在第二轮不应重复记录日志
        let second = run_cloud_tick(&core, &mut sig);
        assert_eq!(second.expiring_count, 1);
        assert!(!second.logged_expiring);

        let logs = ops_core::log::get_log_history(&core, Some(50)).unwrap();
        let expiring_logs = logs
            .iter()
            .filter(|l| l.source == "cloud" && l.message.contains("云实例到期提醒"))
            .count();
        assert_eq!(expiring_logs, 1, "连续多轮相同到期实例只能写一条去重日志");

        // 续费后不再 7 天内到期：应恢复默认托盘文案并重置签名
        let far = (chrono::Utc::now() + chrono::Duration::days(30))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let renewed = make_instance(&acc.id, "i-soon-1", far);
        ops_cloud::store::upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[renewed],
        )
        .unwrap();
        let third = run_cloud_tick(&core, &mut sig);
        assert_eq!(third.expiring_count, 0);
        assert_eq!(third.tooltip, DEFAULT_TRAY_TOOLTIP);
        assert!(sig.is_none());
    }
}
