//! 多云账号并发实例同步引擎。
//!
//! - 若账号未指定区域列表，先调用驱动 `list_regions` 动态发现区域；
//! - 单账号内部按最多 4 个工作线程并发拉取各区域的标准 VM 与轻量应用实例；
//! - 单个区域同步失败会记录至汇总错误与账号同步状态，不阻塞其他区域同步。

use crate::driver::CloudDriver;
use crate::http::redact_secrets;
use crate::model::{
    validate_cloud_region, AccountCredential, AccountSyncError, CloudError, CloudInstance,
    InstanceKind, NewCloudOperation, ProviderKind, SyncSummary,
};
use crate::providers::driver_for;
use crate::store;
use ops_core::db::Database;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 单账号在途同步互斥守卫：阻止同一账号并发重入同步造成重复 API 请求与对账竞争。
struct InFlightSyncGuard(String);

impl Drop for InFlightSyncGuard {
    fn drop(&mut self) {
        let mut guard = in_flight_set().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.0);
    }
}

fn in_flight_set() -> &'static Mutex<HashSet<String>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

fn try_acquire_in_flight_sync(account_id: &str) -> Result<InFlightSyncGuard, CloudError> {
    let mut guard = in_flight_set().lock().unwrap_or_else(|e| e.into_inner());
    if guard.contains(account_id) {
        return Err(CloudError::Api {
            code: "SyncInProgress".into(),
            message: format!("云账号 {} 正在同步中，请稍后再试", account_id),
            request_id: None,
        });
    }
    guard.insert(account_id.to_string());
    Ok(InFlightSyncGuard(account_id.to_string()))
}

/// 单账号内部并行拉取区域的最大并发数。
const MAX_REGION_SYNC_CONCURRENCY: usize = 4;
/// 同步阶段限流退避最大重试次数。
const MAX_SYNC_THROTTLE_RETRIES: usize = 3;
/// 同步阶段限流退避初始等待时间。
const SYNC_INITIAL_BACKOFF_MS: u64 = 250;

fn retry_sync_on_throttle<T, F>(mut op: F) -> Result<T, CloudError>
where
    F: FnMut() -> Result<T, CloudError>,
{
    let mut backoff = Duration::from_millis(SYNC_INITIAL_BACKOFF_MS);
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if err.is_throttled() && attempt < MAX_SYNC_THROTTLE_RETRIES => {
                attempt += 1;
                std::thread::sleep(backoff);
                backoff = backoff.saturating_mul(2);
            }
            Err(err) => return Err(err),
        }
    }
}

type RegionFetchOutcome = (String, Result<(Vec<CloudInstance>, bool), CloudError>);

fn lightweight_kind_for(provider: ProviderKind) -> Option<InstanceKind> {
    match provider {
        ProviderKind::Aliyun => Some(InstanceKind::Swas),
        ProviderKind::Tencent => Some(InstanceKind::Lighthouse),
        _ => None,
    }
}

/// 同步指定单个账号的所有配置区域（若未配置区域则先拉取区域列表）。
pub fn sync_account(db: &Database, account_id: &str) -> Result<SyncSummary, CloudError> {
    let account = store::get_account(db, account_id)?;
    let driver = driver_for(account.provider);
    sync_account_with_driver(db, account_id, driver.as_ref())
}

/// 同步全部已启用（`enabled = true`）的云账号。
pub fn sync_all_accounts(db: &Database) -> Result<SyncSummary, CloudError> {
    let accounts = store::list_accounts(db)?;
    let enabled: Vec<_> = accounts.into_iter().filter(|a| a.enabled).collect();
    Ok(sync_accounts_batch(db, enabled))
}

/// 同步全部已到自动同步周期的云账号。
pub fn sync_due_accounts(db: &Database) -> Result<SyncSummary, CloudError> {
    let due_accounts = store::list_accounts_due_for_sync(db)?;
    Ok(sync_accounts_batch(db, due_accounts))
}

const MAX_ACCOUNT_SYNC_CONCURRENCY: usize = 4;

fn sync_accounts_batch(db: &Database, accounts: Vec<crate::model::CloudAccount>) -> SyncSummary {
    let mut combined = SyncSummary::default();
    if accounts.len() <= 1 {
        for account in accounts {
            merge_account_sync_outcome(
                &mut combined,
                account.id.clone(),
                sync_account(db, &account.id),
            );
        }
        return combined;
    }

    type AccountSyncOutcome = (usize, String, Result<SyncSummary, CloudError>);
    let worker_count = accounts.len().clamp(1, MAX_ACCOUNT_SYNC_CONCURRENCY);
    let queue = Mutex::new(accounts.into_iter().enumerate().collect::<VecDeque<_>>());
    let results: Mutex<Vec<AccountSyncOutcome>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let next = {
                    let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                    guard.pop_front()
                };
                let Some((idx, account)) = next else {
                    break;
                };
                let outcome = sync_account(db, &account.id);
                let mut res_guard = results.lock().unwrap_or_else(|e| e.into_inner());
                res_guard.push((idx, account.id, outcome));
            });
        }
    });

    let mut outcomes = results.into_inner().unwrap_or_else(|e| e.into_inner());
    outcomes.sort_by_key(|(idx, _, _)| *idx);
    for (_, account_id, outcome) in outcomes {
        merge_account_sync_outcome(&mut combined, account_id, outcome);
    }

    combined
}

fn merge_account_sync_outcome(
    combined: &mut SyncSummary,
    account_id: String,
    outcome: Result<SyncSummary, CloudError>,
) {
    match outcome {
        Ok(summary) => {
            combined.account_ids.extend(summary.account_ids);
            combined.synced_regions += summary.synced_regions;
            combined.total_instances += summary.total_instances;
            combined.active_instances += summary.active_instances;
            combined.marked_gone += summary.marked_gone;
            combined.updated_host_ips += summary.updated_host_ips;
            combined.errors.extend(summary.errors);
        }
        Err(err) => {
            combined.account_ids.push(account_id.clone());
            combined.errors.push(AccountSyncError {
                account_id,
                region: None,
                message: err.to_string(),
            });
        }
    }
}

/// 使用指定驱动执行单账号同步（支持测试注入模拟驱动）。
pub(crate) fn sync_account_with_driver(
    db: &Database,
    account_id: &str,
    driver: &dyn CloudDriver,
) -> Result<SyncSummary, CloudError> {
    let _in_flight_guard = try_acquire_in_flight_sync(account_id)?;
    let account = store::get_account(db, account_id)?;
    let cred = store::get_account_credential(db, account_id)?;
    let secret_owned = cred.credential_secrets();
    let secrets: Vec<&str> = secret_owned.iter().map(AsRef::as_ref).collect();
    let sync_ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    let regions = resolve_target_regions(&account.regions, &cred, driver).map_err(|err| {
        let msg = redact_secrets(&err.to_string(), &secrets);
        let _ = store::update_account_sync_status(db, account_id, &sync_ts, Some(&msg));
        let _ = store::record_operation(
            db,
            NewCloudOperation {
                account_id: account_id.to_string(),
                region: String::new(),
                resource_id: account_id.to_string(),
                action: "sync".to_string(),
                params: serde_json::json!({ "phase": "list_regions" }),
                status: "failed".to_string(),
                request_id: String::new(),
                error: msg.clone(),
                source: "sync".to_string(),
            },
        );
        crate::model::CloudError::Network(msg)
    })?;

    if regions.is_empty() {
        let _ = store::update_account_sync_status(db, account_id, &sync_ts, None);
        return Ok(SyncSummary {
            account_ids: vec![account_id.to_string()],
            ..Default::default()
        });
    }

    // 对内部按全局资源拉取的驱动（GCP/Azure/DigitalOcean）先单次拉取并分发至目标区域，避免 N 倍重复请求
    let global_prefetched: Option<Result<HashMap<String, Vec<CloudInstance>>, CloudError>> =
        if driver.is_global_instance_list() {
            Some(retry_sync_on_throttle(|| {
                driver.list_instances_for_regions(&cred, &regions)
            }))
        } else {
            None
        };

    let region_results: Vec<RegionFetchOutcome> = match global_prefetched {
        Some(Ok(mut grouped)) => {
            let needs_lightweight = driver.capabilities().list_lightweight;
            let mut outcomes = Vec::with_capacity(regions.len());
            for region in &regions {
                let mut vms = grouped.remove(region).unwrap_or_default();
                let mut lightweight_skipped = false;
                if needs_lightweight {
                    match retry_sync_on_throttle(|| {
                        driver.list_lightweight_instances_checked(&cred, region)
                    }) {
                        Ok(Some(light)) => vms.extend(light),
                        Ok(None) => lightweight_skipped = true,
                        Err(err) => {
                            outcomes.push((region.clone(), Err(err)));
                            continue;
                        }
                    }
                }
                outcomes.push((region.clone(), Ok((vms, lightweight_skipped))));
            }
            outcomes
        }
        Some(Err(err)) => {
            let sanitized = redact_secrets(&err.to_string(), &secrets);
            regions
                .iter()
                .map(|r| {
                    (
                        r.clone(),
                        Err(CloudError::Api {
                            code: "GlobalSyncFailed".into(),
                            message: sanitized.clone(),
                            request_id: None,
                        }),
                    )
                })
                .collect()
        }
        None => {
            let queue = Mutex::new(VecDeque::from(regions.clone()));
            let results: Mutex<Vec<RegionFetchOutcome>> =
                Mutex::new(Vec::with_capacity(regions.len()));

            let worker_count = regions.len().clamp(1, MAX_REGION_SYNC_CONCURRENCY);
            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(|| loop {
                        let next_region = {
                            let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                            guard.pop_front()
                        };
                        let Some(region) = next_region else {
                            break;
                        };
                        let fetched = fetch_region_instances(driver, &cred, &region);
                        let mut res_guard = results.lock().unwrap_or_else(|e| e.into_inner());
                        res_guard.push((region, fetched));
                    });
                }
            });

            results.into_inner().unwrap_or_else(|e| e.into_inner())
        }
    };
    let mut synced_regions = Vec::new();
    let mut skipped_kinds: Vec<(String, InstanceKind)> = Vec::new();
    let mut all_instances = Vec::new();
    let mut errors = Vec::new();
    let light_kind = lightweight_kind_for(account.provider);

    for (region, outcome) in region_results {
        match outcome {
            Ok((insts, lightweight_skipped)) => {
                if lightweight_skipped {
                    if let Some(kind) = light_kind {
                        skipped_kinds.push((region.clone(), kind));
                    }
                }
                synced_regions.push(region);
                all_instances.extend(insts);
            }
            Err(err) => {
                let sanitized = redact_secrets(&err.to_string(), &secrets);
                log::warn!(
                    "同步云账号 {} 区域 {} 失败: {}",
                    account_id,
                    region,
                    sanitized
                );
                errors.push(AccountSyncError {
                    account_id: account_id.to_string(),
                    region: Some(region),
                    message: sanitized,
                });
            }
        }
    }

    let (marked_gone, updated_host_ips) = if !synced_regions.is_empty() {
        store::upsert_instances_and_reconcile_with_skips(
            db,
            account_id,
            &synced_regions,
            &all_instances,
            &skipped_kinds,
        )?
    } else {
        (0, 0)
    };

    let error_summary = if errors.is_empty() {
        None
    } else {
        Some(
            errors
                .iter()
                .map(|e| match &e.region {
                    Some(r) => format!("{}: {}", r, e.message),
                    None => e.message.clone(),
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
    };
    store::update_account_sync_status(db, account_id, &sync_ts, error_summary.as_deref())?;

    let op_status = if errors.is_empty() {
        "success"
    } else if synced_regions.is_empty() {
        "failed"
    } else {
        "partial"
    };
    let _ = store::record_operation(
        db,
        NewCloudOperation {
            account_id: account_id.to_string(),
            region: synced_regions.join(","),
            resource_id: account_id.to_string(),
            action: "sync".to_string(),
            params: serde_json::json!({
                "regions_requested": regions,
                "synced_regions": synced_regions.len(),
                "instances": all_instances.len(),
                "marked_gone": marked_gone,
                "updated_host_ips": updated_host_ips,
            }),
            status: op_status.to_string(),
            request_id: String::new(),
            error: error_summary.unwrap_or_default(),
            source: "sync".to_string(),
        },
    );

    Ok(SyncSummary {
        account_ids: vec![account_id.to_string()],
        synced_regions: synced_regions.len(),
        total_instances: all_instances.len(),
        active_instances: all_instances.len(),
        marked_gone,
        updated_host_ips,
        errors,
    })
}

fn resolve_target_regions(
    configured: &[String],
    cred: &AccountCredential,
    driver: &dyn CloudDriver,
) -> Result<Vec<String>, CloudError> {
    let mut regions: Vec<String> = configured
        .iter()
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .collect();

    if regions.is_empty() {
        regions = retry_sync_on_throttle(|| driver.list_regions(cred))?
            .into_iter()
            .map(|r| r.id)
            .filter(|id| validate_cloud_region(id).is_ok())
            .collect();
    } else {
        for r in &regions {
            validate_cloud_region(r).map_err(CloudError::Unsupported)?;
        }
    }

    Ok(regions)
}

fn fetch_region_instances(
    driver: &dyn CloudDriver,
    cred: &AccountCredential,
    region: &str,
) -> Result<(Vec<CloudInstance>, bool), CloudError> {
    if !driver.capabilities().list_lightweight {
        return retry_sync_on_throttle(|| driver.list_instances(cred, region))
            .map(|vms| (vms, false));
    }
    // 标准 VM 与轻量实例分别请求独立端点/产品接口，单区域内并发拉取可减半端到端延迟。
    let (vm_res, light_res) = std::thread::scope(|s| {
        let vm_h = s.spawn(|| retry_sync_on_throttle(|| driver.list_instances(cred, region)));
        let light_h = s.spawn(|| {
            retry_sync_on_throttle(|| driver.list_lightweight_instances_checked(cred, region))
        });
        (
            vm_h.join()
                .unwrap_or_else(|_| Err(CloudError::Network("VM 拉取线程异常".into()))),
            light_h
                .join()
                .unwrap_or_else(|_| Err(CloudError::Network("轻量实例拉取线程异常".into()))),
        )
    });
    let mut combined = vm_res?;
    match light_res? {
        Some(light) => {
            combined.extend(light);
            Ok((combined, false))
        }
        None => Ok((combined, true)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        AccountIdentity, AccountInput, Capabilities, InstanceAction, InstanceFilter, InstanceKind,
        OpResult, ProviderKind, Region,
    };
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct MockSyncDriver {
        current_concurrency: AtomicUsize,
        max_concurrency: AtomicUsize,
        fail_region: Option<String>,
    }

    impl CloudDriver for MockSyncDriver {
        fn provider(&self) -> ProviderKind {
            ProviderKind::Aliyun
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: true,
                lifecycle_vm: true,
                lifecycle_lightweight: true,
                batch_action: true,
                security_groups: false,
                snapshots: false,
                billing: false,
                metrics: false,
            }
        }

        fn verify(&self, _cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
            Ok(AccountIdentity {
                account_id: "123".into(),
                display_name: "mock".into(),
            })
        }

        fn list_regions(&self, _cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
            Ok(vec![
                Region::new("cn-hangzhou", "hz"),
                Region::new("cn-shanghai", "sh"),
                Region::new("cn-beijing", "bj"),
                Region::new("cn-shenzhen", "sz"),
                Region::new("cn-chengdu", "cd"),
                Region::new("cn-hongkong", "hk"),
            ])
        }

        fn list_instances(
            &self,
            cred: &AccountCredential,
            region: &str,
        ) -> Result<Vec<CloudInstance>, CloudError> {
            let active = self.current_concurrency.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrency.fetch_max(active, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(25));
            self.current_concurrency.fetch_sub(1, Ordering::SeqCst);

            if self.fail_region.as_deref() == Some(region) {
                return Err(CloudError::Network("模拟单区域超时".into()));
            }

            Ok(vec![CloudInstance {
                account_id: cred.account_id.clone(),
                provider: cred.provider,
                account_name: cred.account_name.clone(),
                env: cred.env.clone(),
                region: region.to_string(),
                instance_id: format!("i-{}", region),
                kind: InstanceKind::Vm,
                name: format!("vm-{}", region),
                public_ip: "1.1.1.1".into(),
                private_ip: "10.0.0.1".into(),
                os: "linux".into(),
                status: "Running".into(),
                instance_type: "ecs.c6.large".into(),
                zone: format!("{}-a", region),
                charge_type: "PostPaid".into(),
                expire_at: String::new(),
                tags: BTreeMap::new(),
                gone: false,
                synced_at: "2026-12-04 12:00:00".into(),
                linked_host_id: None,
            }])
        }

        fn list_lightweight_instances(
            &self,
            cred: &AccountCredential,
            region: &str,
        ) -> Result<Vec<CloudInstance>, CloudError> {
            if region == "cn-hangzhou" {
                return Ok(vec![CloudInstance {
                    account_id: cred.account_id.clone(),
                    provider: cred.provider,
                    account_name: cred.account_name.clone(),
                    env: cred.env.clone(),
                    region: region.to_string(),
                    instance_id: "swas-hz-1".into(),
                    kind: InstanceKind::Swas,
                    name: "swas-hz".into(),
                    public_ip: "2.2.2.2".into(),
                    private_ip: "10.0.0.2".into(),
                    os: "linux".into(),
                    status: "Running".into(),
                    instance_type: "swas.s.c2m2s40".into(),
                    zone: "cn-hangzhou-a".into(),
                    charge_type: "PrePaid".into(),
                    expire_at: String::new(),
                    tags: BTreeMap::new(),
                    gone: false,
                    synced_at: "2026-12-04 12:00:00".into(),
                    linked_host_id: None,
                }]);
            }
            Ok(Vec::new())
        }

        fn instance_action(
            &self,
            _cred: &AccountCredential,
            region: &str,
            _kind: InstanceKind,
            instance_ids: &[String],
            action: InstanceAction,
        ) -> Result<OpResult, CloudError> {
            Ok(OpResult {
                action,
                region: region.to_string(),
                instance_ids: instance_ids.to_vec(),
                request_id: "req".into(),
                message: "ok".into(),
            })
        }
    }

    #[test]
    fn sync_discovers_regions_bounds_concurrency_to_4_and_isolates_region_errors() {
        let core = ops_core::Core::open_temp("cloud-sync-engine").unwrap();
        // 未指定 regions 时将先调用 list_regions 发现 6 个区域
        let acc = store::create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aliyun,
                name: "sync-test".into(),
                access_key_id: "AK_SYNC".into(),
                access_key_secret: Some("SK_SYNC".into()),
                regions: Vec::new(),
                ..Default::default()
            },
        )
        .unwrap();

        let driver = MockSyncDriver {
            current_concurrency: AtomicUsize::new(0),
            max_concurrency: AtomicUsize::new(0),
            fail_region: Some("cn-beijing".into()),
        };

        let summary = sync_account_with_driver(&core.db, &acc.id, &driver).unwrap();
        let peak = driver.max_concurrency.load(Ordering::SeqCst);
        assert!(
            (1..=4).contains(&peak),
            "并发峰值应限制在 1..=4，实际: {peak}"
        );
        assert_eq!(summary.synced_regions, 5);
        assert_eq!(summary.errors.len(), 1);
        assert_eq!(summary.errors[0].region.as_deref(), Some("cn-beijing"));
        // 5 个成功区域各 1 台 ECS + 杭州 1 台 SWAS = 6 台
        assert_eq!(summary.total_instances, 6);

        let cached = store::list_cached_instances(&core.db, &InstanceFilter::default()).unwrap();
        assert_eq!(cached.len(), 6);

        let updated_acc = store::get_account(&core.db, &acc.id).unwrap();
        assert!(updated_acc.last_sync_at.is_some());
        assert!(updated_acc
            .last_sync_error
            .as_deref()
            .unwrap_or("")
            .contains("cn-beijing"));
    }

    #[test]
    fn in_flight_sync_guard_blocks_concurrent_reentry_for_same_account() {
        let g1 = try_acquire_in_flight_sync("acc-1").expect("首次获取在途锁应成功");
        let err = try_acquire_in_flight_sync("acc-1")
            .err()
            .expect("同账号并发重入必须被互斥阻断");
        assert!(matches!(err, CloudError::Api { ref code, .. } if code == "SyncInProgress"));

        // 不同账号不受互斥影响
        let _other = try_acquire_in_flight_sync("acc-2").expect("其他账号应可并发同步");
        drop(g1);

        // 释放后应允许再次同步
        let _g2 = try_acquire_in_flight_sync("acc-1").expect("释放后应可重新获取在途锁");
    }
}
