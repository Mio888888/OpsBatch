//! 多云统一业务门面服务。
//!
//! 为上层 UI 及命令系统提供账号校验、区域发现、实例同步、只读保护拦截、
//! 限流指数退避重试与全链路审计记录。

use crate::driver::CloudDriver;
use crate::http::redact_secrets;
use crate::model::{
    format_port_range_slash, normalize_ingress_protocol, normalize_ipv4_cidr,
    parse_port_range_for_protocol, validate_cloud_region, AccountCredential, AccountIdentity,
    AccountInput, BillingSummary, CloudAccount, CloudDisk, CloudError, CloudSnapshot,
    IngressRuleRequest, InstanceAction, InstanceKind, InstanceMetrics, NewCloudOperation, OpResult,
    Region, SecurityGroup, SyncSummary, TempSecurityRule,
};
use crate::providers::driver_for;
use crate::store;
use crate::sync;
use ops_core::db::Database;
use std::time::Duration;

pub use crate::http::detect_local_public_ip;
pub use crate::signer::clear_all_token_caches;
pub use crate::store::{
    count_active_temp_rules_for_account, create_account, delete_account, enroll_instances,
    export_instances_csv, get_account, get_host_cloud_link, list_accounts, list_cached_instances,
    list_expiring_instances, list_host_cloud_links, list_operations, list_temp_rules,
    migrate_legacy_cloud_providers, update_account,
};

/// 限流最大重试次数（总计最多执行 1 + 3 = 4 次）。
const MAX_THROTTLE_RETRIES: usize = 3;
/// 限流指数退避初始等待时间（200ms -> 400ms -> 800ms）。
const INITIAL_RETRY_BACKOFF_MS: u64 = 200;

/// 使用账号表单输入即时校验凭据有效性（无需先保存到数据库）。
pub fn verify_account_input(input: &AccountInput) -> Result<AccountIdentity, CloudError> {
    let driver = driver_for(input.provider);
    verify_account_input_with_driver(input, driver.as_ref())
}

pub(crate) fn verify_account_input_with_driver(
    input: &AccountInput,
    driver: &dyn CloudDriver,
) -> Result<AccountIdentity, CloudError> {
    let cred = credential_from_input(input)?;
    let secret_owned = cred.credential_secrets();
    let secret_refs: Vec<&str> = secret_owned.iter().map(AsRef::as_ref).collect();
    driver
        .verify(&cred)
        .map_err(|err| redact_cloud_error(err, &secret_refs))
}

/// 测试已保存账号的云平台连通性与凭据有效性。
pub fn test_account_connection(
    db: &Database,
    account_id: &str,
) -> Result<AccountIdentity, CloudError> {
    let cred = store::get_account_credential(db, account_id)?;
    let secret_owned = cred.credential_secrets();
    let secret_refs: Vec<&str> = secret_owned.iter().map(AsRef::as_ref).collect();
    let driver = driver_for(cred.provider);
    driver
        .verify(&cred)
        .map_err(|err| redact_cloud_error(err, &secret_refs))
}

/// 发现指定已保存账号在云厂商中可用的区域列表。
pub fn discover_regions(db: &Database, account_id: &str) -> Result<Vec<Region>, CloudError> {
    let cred = store::get_account_credential(db, account_id)?;
    let secret_owned = cred.credential_secrets();
    let secret_refs: Vec<&str> = secret_owned.iter().map(AsRef::as_ref).collect();
    let driver = driver_for(cred.provider);
    driver
        .list_regions(&cred)
        .map_err(|err| redact_cloud_error(err, &secret_refs))
}

/// 使用账号表单输入即时查询云厂商可用区域列表（适用于保存前选择区域）。
pub fn discover_regions_with_input(input: &AccountInput) -> Result<Vec<Region>, CloudError> {
    let cred = credential_from_input(input)?;
    let secret_owned = cred.credential_secrets();
    let secret_refs: Vec<&str> = secret_owned.iter().map(AsRef::as_ref).collect();
    let driver = driver_for(cred.provider);
    driver
        .list_regions(&cred)
        .map_err(|err| redact_cloud_error(err, &secret_refs))
}

/// 同步指定单个账号的云实例缓存。
pub fn sync_account(db: &Database, account_id: &str) -> Result<SyncSummary, CloudError> {
    sync::sync_account(db, account_id)
}

/// 同步全部已启用云账号的实例缓存。
pub fn sync_all_accounts(db: &Database) -> Result<SyncSummary, CloudError> {
    sync::sync_all_accounts(db)
}

/// 同步全部满足自动同步周期（`enabled = 1 AND auto_sync_minutes > 0` 且已到时间）的云账号。
pub fn sync_due_accounts(db: &Database) -> Result<SyncSummary, CloudError> {
    sync::sync_due_accounts(db)
}

fn normalize_source(source: &str) -> String {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        "ui".to_string()
    } else {
        trimmed.to_string()
    }
}

fn retry_on_throttle<T, F>(
    account_id: &str,
    region: &str,
    action_name: &str,
    initial_backoff: Duration,
    mut op: F,
) -> Result<T, CloudError>
where
    F: FnMut() -> Result<T, CloudError>,
{
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(res) => return Ok(res),
            Err(err) if err.is_throttled() && attempt < MAX_THROTTLE_RETRIES => {
                let wait = initial_backoff.saturating_mul(1u32 << attempt);
                attempt += 1;
                log::warn!(
                    "[cloud-retry] 触发限流，准备第 {} 次重试 (account={}, region={}, action={}, wait_ms={})",
                    attempt,
                    account_id,
                    region,
                    action_name,
                    wait.as_millis()
                );
                if !wait.is_zero() {
                    std::thread::sleep(wait);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// 对 `CloudError` 内部文本字段执行敏感凭据脱敏，确保不向上层暴露密钥明文。
fn redact_cloud_error(err: CloudError, secrets: &[&str]) -> CloudError {
    match err {
        CloudError::Auth(msg) => CloudError::Auth(redact_secrets(&msg, secrets)),
        CloudError::Permission { hint, raw } => CloudError::Permission {
            hint: redact_secrets(&hint, secrets),
            raw: redact_secrets(&raw, secrets),
        },
        CloudError::Throttled(msg) => CloudError::Throttled(redact_secrets(&msg, secrets)),
        CloudError::Network(msg) => CloudError::Network(redact_secrets(&msg, secrets)),
        CloudError::Unsupported(msg) => CloudError::Unsupported(redact_secrets(&msg, secrets)),
        CloudError::ReadOnlyBlocked(msg) => {
            CloudError::ReadOnlyBlocked(redact_secrets(&msg, secrets))
        }
        CloudError::VaultLocked => CloudError::VaultLocked,
        CloudError::Api {
            code,
            message,
            request_id,
        } => CloudError::Api {
            code: redact_secrets(&code, secrets),
            message: redact_secrets(&message, secrets),
            request_id: request_id.map(|r| redact_secrets(&r, secrets)),
        },
        CloudError::Storage(msg) => CloudError::Storage(redact_secrets(&msg, secrets)),
    }
}

fn temp_rule_revoke_locks() -> &'static crate::signer::KeyedMutexMap {
    static LOCKS: crate::signer::KeyedMutexMap = crate::signer::KeyedMutexMap::new();
    &LOCKS
}

fn retry_read_with_redaction<T, F>(
    cred: &AccountCredential,
    region: &str,
    action_name: &str,
    initial_backoff: Duration,
    op: F,
) -> Result<T, CloudError>
where
    F: FnMut() -> Result<T, CloudError>,
{
    let secret_owned = cred.credential_secrets();
    let secret_refs: Vec<&str> = secret_owned.iter().map(AsRef::as_ref).collect();
    retry_on_throttle(&cred.account_id, region, action_name, initial_backoff, op)
        .map_err(|err| redact_cloud_error(err, &secret_refs))
}

#[allow(clippy::too_many_arguments)]
fn execute_guarded_write_for_account<F>(
    db: &Database,
    account: &CloudAccount,
    region: &str,
    resource_id: &str,
    action_name: &str,
    op_params: serde_json::Value,
    source: &str,
    initial_backoff: Duration,
    mut driver_call: F,
) -> Result<OpResult, CloudError>
where
    F: FnMut(&AccountCredential) -> Result<OpResult, CloudError>,
{
    let clean_source = normalize_source(source);

    // 1. 只读账号强制拦截所有写操作
    if account.read_only {
        let msg = format!(
            "账号 {} ({}) 已开启只读保护，拦截 {} 操作",
            account.name, account.id, action_name
        );
        let _ = store::record_operation(
            db,
            NewCloudOperation {
                account_id: account.id.clone(),
                region: region.to_string(),
                resource_id: resource_id.to_string(),
                action: action_name.to_string(),
                params: op_params,
                status: "blocked".to_string(),
                request_id: String::new(),
                error: msg.clone(),
                source: clean_source,
            },
        );
        log::warn!("[cloud-audit] {}", redact_secrets(&msg, &[]));
        return Err(CloudError::ReadOnlyBlocked(msg));
    }

    // 2. 获取账号密钥凭证（若失败也写审计）
    let cred = match store::get_account_credential(db, &account.id) {
        Ok(c) => c,
        Err(err) => {
            let clean_err = redact_secrets(&err.to_string(), &[]);
            let _ = store::record_operation(
                db,
                NewCloudOperation {
                    account_id: account.id.clone(),
                    region: region.to_string(),
                    resource_id: resource_id.to_string(),
                    action: action_name.to_string(),
                    params: op_params,
                    status: "failed".to_string(),
                    request_id: String::new(),
                    error: clean_err.clone(),
                    source: clean_source,
                },
            );
            log::error!("[cloud-audit] 凭据解析失败: {}", clean_err);
            return Err(err);
        }
    };

    let secret_owned = cred.credential_secrets();
    let secrets: Vec<&str> = secret_owned.iter().map(AsRef::as_ref).collect();

    // 3. 调用驱动执行写动作（限流最多重试 3 次）
    let outcome = retry_on_throttle(&account.id, region, action_name, initial_backoff, || {
        driver_call(&cred)
    });

    // 4. 记录完整操作审计与脱敏日志
    match outcome {
        Ok(res) => {
            let _ = store::record_operation(
                db,
                NewCloudOperation {
                    account_id: account.id.clone(),
                    region: region.to_string(),
                    resource_id: resource_id.to_string(),
                    action: action_name.to_string(),
                    params: op_params,
                    status: "success".to_string(),
                    request_id: res.request_id.clone(),
                    error: String::new(),
                    source: clean_source,
                },
            );
            log::info!(
                "[cloud-audit] 操作成功 account={} region={} action={} resources={} request_id={}",
                account.id,
                region,
                action_name,
                resource_id,
                res.request_id
            );
            Ok(res)
        }
        Err(err) => {
            let clean_err = redact_secrets(&err.to_string(), &secrets);
            let req_id = match &err {
                CloudError::Api { request_id, .. } => request_id.clone().unwrap_or_default(),
                _ => String::new(),
            };
            let _ = store::record_operation(
                db,
                NewCloudOperation {
                    account_id: account.id.clone(),
                    region: region.to_string(),
                    resource_id: resource_id.to_string(),
                    action: action_name.to_string(),
                    params: op_params,
                    status: "failed".to_string(),
                    request_id: req_id,
                    error: clean_err.clone(),
                    source: clean_source,
                },
            );
            log::error!(
                "[cloud-audit] 操作失败 account={} region={} action={} resources={} error={}",
                account.id,
                region,
                action_name,
                resource_id,
                clean_err
            );
            Err(redact_cloud_error(err, &secrets))
        }
    }
}

/// 对指定云账号下的实例执行生命周期操作（开机、关机、重启）。
///
/// - 若账号处于 `read_only` 模式，强制拦截写操作并记录 `blocked` 审计；
/// - 若遭遇 `CloudError::Throttled`，执行最多 3 次指数退避重试；
/// - 无论成功、被拦截或失败，均写入 `cloud_operations` 表并记录脱敏日志。
pub fn execute_instance_action(
    db: &Database,
    account_id: &str,
    region: &str,
    kind: InstanceKind,
    instance_ids: &[String],
    action: InstanceAction,
    source: &str,
) -> Result<OpResult, CloudError> {
    let account = store::get_account(db, account_id)?;
    let driver = driver_for(account.provider);
    execute_instance_action_with_driver(
        db,
        account_id,
        region,
        kind,
        instance_ids,
        action,
        source,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_instance_action_with_driver(
    db: &Database,
    account_id: &str,
    region: &str,
    kind: InstanceKind,
    instance_ids: &[String],
    action: InstanceAction,
    source: &str,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<OpResult, CloudError> {
    validate_cloud_region(region).map_err(CloudError::Unsupported)?;
    if instance_ids.is_empty() {
        return Err(CloudError::Unsupported("至少需要选择一个云实例".into()));
    }

    let account = store::get_account(db, account_id)?;
    let resource_id = instance_ids.join(",");
    let op_params = serde_json::json!({
        "kind": kind.as_str(),
        "instance_ids": instance_ids,
    });

    execute_guarded_write_for_account(
        db,
        &account,
        region,
        &resource_id,
        action.as_str(),
        op_params,
        source,
        initial_backoff,
        |cred| driver.instance_action(cred, region, kind, instance_ids, action),
    )
}

/// 查询指定实例关联的安全组及规则列表（支持限流退避重试）。
pub fn list_security_groups(
    db: &Database,
    account_id: &str,
    region: &str,
    instance_id: &str,
) -> Result<Vec<SecurityGroup>, CloudError> {
    let cred = store::get_account_credential(db, account_id)?;
    let driver = driver_for(cred.provider);
    list_security_groups_with_driver(
        &cred,
        region,
        instance_id,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

pub(crate) fn list_security_groups_with_driver(
    cred: &AccountCredential,
    region: &str,
    instance_id: &str,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<Vec<SecurityGroup>, CloudError> {
    validate_cloud_region(region).map_err(CloudError::Unsupported)?;
    retry_read_with_redaction(
        cred,
        region,
        "list_security_groups",
        initial_backoff,
        || driver.list_security_groups(cred, region, instance_id),
    )
}

/// 放行安全组入站规则并持久化临时规则到 `cloud_temp_rules`。
///
/// - 当 `req.cidr` 为空或 `"auto"` 时，自动检测本机公网 IPv4 并转换为 `/32` CIDR；
/// - 受账号 `read_only` 保护拦截、限流指数退避重试与 `cloud_operations` 审计约束；
/// - 若 `req.ttl_minutes` 为 `Some(m)` 且 `m > 0`，自动计算过期时间；为 `None` 或 `0` 则不设自动过期。
pub fn authorize_temp_ingress(
    db: &Database,
    account_id: &str,
    region: &str,
    instance_id: &str,
    req: &IngressRuleRequest,
    source: &str,
) -> Result<(OpResult, TempSecurityRule), CloudError> {
    let account = store::get_account(db, account_id)?;
    let driver = driver_for(account.provider);
    authorize_temp_ingress_with_driver(
        db,
        account_id,
        region,
        instance_id,
        req,
        source,
        driver.as_ref(),
        detect_local_public_ip,
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn authorize_temp_ingress_with_driver<F>(
    db: &Database,
    account_id: &str,
    region: &str,
    instance_id: &str,
    req: &IngressRuleRequest,
    source: &str,
    driver: &dyn CloudDriver,
    ip_detector: F,
    initial_backoff: Duration,
) -> Result<(OpResult, TempSecurityRule), CloudError>
where
    F: FnOnce() -> Result<String, CloudError>,
{
    validate_cloud_region(region).map_err(CloudError::Unsupported)?;
    let sg_id = req.security_group_id.trim();
    if sg_id.is_empty() {
        return Err(CloudError::Unsupported("安全组 ID 不能为空".into()));
    }
    let proto = normalize_ingress_protocol(&req.protocol)?;
    let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
    let normalized_port_range = format_port_range_slash(proto, ports);

    let account = store::get_account(db, account_id)?;
    let clean_source = normalize_source(source);

    // 只读账号必须在外部公网 IP 探测前提前拦截，并记录 blocked 审计
    if account.read_only {
        let params = serde_json::json!({
            "instance_id": instance_id.trim(),
            "security_group_id": sg_id,
            "protocol": proto,
            "port_range": normalized_port_range,
            "cidr": req.cidr.trim(),
            "ttl_minutes": req.ttl_minutes,
        });
        return execute_guarded_write_for_account(
            db,
            &account,
            region,
            sg_id,
            "authorize_ingress",
            params,
            &clean_source,
            initial_backoff,
            |_| unreachable!(),
        )
        .map(|_| unreachable!());
    }

    let raw_cidr = req.cidr.trim();
    let resolved_cidr = if raw_cidr.is_empty() || raw_cidr.eq_ignore_ascii_case("auto") {
        match ip_detector() {
            Ok(detected) => normalize_ipv4_cidr(&detected)?,
            Err(err) => {
                let clean_err = redact_secrets(&err.to_string(), &[]);
                let _ = store::record_operation(
                    db,
                    NewCloudOperation {
                        account_id: account.id.clone(),
                        region: region.to_string(),
                        resource_id: sg_id.to_string(),
                        action: "authorize_ingress".to_string(),
                        params: serde_json::json!({
                            "instance_id": instance_id.trim(),
                            "security_group_id": sg_id,
                            "protocol": proto,
                            "port_range": normalized_port_range,
                            "cidr": "auto",
                        }),
                        status: "failed".to_string(),
                        request_id: String::new(),
                        error: clean_err,
                        source: clean_source,
                    },
                );
                return Err(err);
            }
        }
    } else {
        normalize_ipv4_cidr(raw_cidr)?
    };

    let resolved_req = IngressRuleRequest {
        security_group_id: sg_id.to_string(),
        protocol: proto.to_string(),
        port_range: normalized_port_range,
        cidr: resolved_cidr.clone(),
        description: req.description.trim().to_string(),
        ttl_minutes: req.ttl_minutes,
        instance_id: instance_id.trim().to_string(),
        remote_rule_id: None,
    };

    let op_params = serde_json::json!({
        "instance_id": resolved_req.instance_id,
        "security_group_id": resolved_req.security_group_id,
        "protocol": resolved_req.protocol,
        "port_range": resolved_req.port_range,
        "cidr": resolved_req.cidr,
        "ttl_minutes": resolved_req.ttl_minutes,
    });

    let captured_rule_id = std::cell::RefCell::new(None::<String>);
    let op_res = execute_guarded_write_for_account(
        db,
        &account,
        region,
        sg_id,
        "authorize_ingress",
        op_params,
        &clean_source,
        initial_backoff,
        |cred| {
            let (op, rule_id) =
                driver.authorize_ingress_with_rule_id(cred, region, &resolved_req)?;
            *captured_rule_id.borrow_mut() = rule_id;
            Ok(op)
        },
    )?;

    let expires_at = match req.ttl_minutes {
        Some(mins) if mins > 0 => (chrono::Utc::now()
            + chrono::TimeDelta::minutes(i64::from(mins)))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        _ => String::new(),
    };

    let remote_rule_id = captured_rule_id
        .into_inner()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if matches!(
                account.provider,
                crate::model::ProviderKind::Gcp | crate::model::ProviderKind::Azure
            ) {
                op_res
                    .instance_ids
                    .first()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != &resolved_req.security_group_id)
            } else {
                None
            }
        })
        .unwrap_or_default();

    let saved = match store::insert_temp_rule_with_remote_id(
        db,
        &TempSecurityRule {
            id: String::new(),
            account_id: account.id.clone(),
            region: region.to_string(),
            instance_id: resolved_req.instance_id.clone(),
            security_group_id: resolved_req.security_group_id.clone(),
            direction: "ingress".to_string(),
            protocol: resolved_req.protocol.clone(),
            port_range: resolved_req.port_range.clone(),
            cidr: resolved_req.cidr.clone(),
            description: resolved_req.description.clone(),
            expires_at,
            revoked: false,
            revoked_at: None,
            created_at: String::new(),
        },
        &remote_rule_id,
    ) {
        Ok(rule) => rule,
        Err(db_err) => {
            // 落库失败时立即执行补偿撤销，避免云端残留无人跟踪的临时放行规则
            if let Ok(cred) = store::get_account_credential(db, &account.id) {
                let comp_sg = if account.provider == crate::model::ProviderKind::Gcp
                    && remote_rule_id.starts_with("opsbatch-")
                {
                    remote_rule_id.clone()
                } else {
                    resolved_req.security_group_id.clone()
                };
                let comp_req = IngressRuleRequest {
                    security_group_id: comp_sg,
                    remote_rule_id: (!remote_rule_id.is_empty()).then_some(remote_rule_id),
                    ..resolved_req.clone()
                };
                if let Err(comp_err) = driver.revoke_ingress(&cred, region, &comp_req) {
                    let secrets_owned = cred.credential_secrets();
                    let secret_refs: Vec<&str> = secrets_owned.iter().map(AsRef::as_ref).collect();
                    log::error!(
                        "[cloud-temp-rule] 临时规则落库失败后补偿撤销也失败 account={} region={} sg={} error={}",
                        account.id,
                        region,
                        comp_req.security_group_id,
                        redact_secrets(&comp_err.to_string(), &secret_refs)
                    );
                } else {
                    log::warn!(
                        "[cloud-temp-rule] 临时规则落库失败，已成功补偿撤销云端规则 account={} region={} sg={}",
                        account.id,
                        region,
                        comp_req.security_group_id
                    );
                }
            }
            return Err(db_err);
        }
    };

    Ok((op_res, saved))
}

/// 撤销指定的临时安全组放行规则，并在云端撤销成功后更新本地状态。
pub fn revoke_temp_rule(
    db: &Database,
    rule_id: &str,
    source: &str,
) -> Result<OpResult, CloudError> {
    let rule = store::get_temp_rule(db, rule_id)?
        .ok_or_else(|| CloudError::Storage(format!("未找到临时放行规则 {}", rule_id)))?;
    let account = store::get_account(db, &rule.account_id)?;
    let driver = driver_for(account.provider);
    revoke_temp_rule_with_driver(
        db,
        &rule,
        source,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

pub(crate) fn revoke_temp_rule_with_driver(
    db: &Database,
    rule: &TempSecurityRule,
    source: &str,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<OpResult, CloudError> {
    let _guard = temp_rule_revoke_locks().lock(&rule.id);

    let latest = store::get_temp_rule(db, &rule.id)?.unwrap_or_else(|| rule.clone());
    if latest.revoked {
        return Err(CloudError::Unsupported(format!(
            "临时放行规则 {} 已处于撤销状态",
            latest.id
        )));
    }
    validate_cloud_region(&latest.region).map_err(CloudError::Unsupported)?;
    let account = store::get_account(db, &latest.account_id)?;
    let remote_rule_id = store::get_temp_rule_remote_id(db, &latest.id).unwrap_or_default();
    let target_sg_id = if account.provider == crate::model::ProviderKind::Gcp
        && remote_rule_id.starts_with("opsbatch-")
    {
        remote_rule_id.clone()
    } else {
        latest.security_group_id.clone()
    };
    let req = IngressRuleRequest {
        security_group_id: target_sg_id.clone(),
        protocol: latest.protocol.clone(),
        port_range: latest.port_range.clone(),
        cidr: latest.cidr.clone(),
        description: latest.description.clone(),
        ttl_minutes: None,
        instance_id: latest.instance_id.clone(),
        remote_rule_id: (!remote_rule_id.is_empty()).then_some(remote_rule_id),
    };
    let op_params = serde_json::json!({
        "temp_rule_id": latest.id,
        "instance_id": latest.instance_id,
        "security_group_id": latest.security_group_id,
        "remote_rule_id": target_sg_id,
        "protocol": latest.protocol,
        "port_range": latest.port_range,
        "cidr": latest.cidr,
    });

    let op_res = execute_guarded_write_for_account(
        db,
        &account,
        &latest.region,
        &latest.security_group_id,
        "revoke_ingress",
        op_params,
        source,
        initial_backoff,
        |cred| driver.revoke_ingress(cred, &latest.region, &req),
    )?;

    store::mark_temp_rule_revoked(db, &latest.id)?;
    Ok(op_res)
}

/// 批量扫描并撤销所有已到期的临时安全组放行规则，返回成功撤销的数量。
///
/// 单条规则撤销失败（例如账号已切换只读或网络失败）不会中断其余到期规则的处理。
pub fn revoke_expired_temp_rules(db: &Database) -> Result<usize, CloudError> {
    revoke_expired_temp_rules_with(db, Duration::from_millis(INITIAL_RETRY_BACKOFF_MS), |acc| {
        driver_for(acc.provider)
    })
}

pub(crate) fn revoke_expired_temp_rules_with<F>(
    db: &Database,
    initial_backoff: Duration,
    mut make_driver: F,
) -> Result<usize, CloudError>
where
    F: FnMut(&CloudAccount) -> Box<dyn CloudDriver>,
{
    let due_rules = store::list_due_temp_rules(db)?;
    let mut revoked_count = 0usize;

    for rule in due_rules {
        let account = match store::get_account(db, &rule.account_id) {
            Ok(a) => a,
            Err(err) => {
                log::warn!(
                    "[cloud-temp-rule] 查询到期规则 {} 所属账号失败: {}",
                    rule.id,
                    redact_secrets(&err.to_string(), &[])
                );
                let _ = store::record_temp_rule_revoke_failure_at(
                    db,
                    &rule.id,
                    &err,
                    chrono::Utc::now(),
                );
                continue;
            }
        };
        let driver = make_driver(&account);
        match revoke_temp_rule_with_driver(
            db,
            &rule,
            "auto_expire",
            driver.as_ref(),
            initial_backoff,
        ) {
            Ok(_) => revoked_count += 1,
            Err(err) => {
                let _ = store::record_temp_rule_revoke_failure_at(
                    db,
                    &rule.id,
                    &err,
                    chrono::Utc::now(),
                );
                log::warn!(
                    "[cloud-temp-rule] 自动撤销到期规则 {} 失败: {}",
                    rule.id,
                    redact_secrets(&err.to_string(), &[])
                );
            }
        }
    }

    Ok(revoked_count)
}

/// 查询指定实例挂载的云盘列表（`instance_id` 为空时查询区域内云盘）。
pub fn list_disks(
    db: &Database,
    account_id: &str,
    region: &str,
    instance_id: &str,
) -> Result<Vec<CloudDisk>, CloudError> {
    let cred = store::get_account_credential(db, account_id)?;
    let driver = driver_for(cred.provider);
    list_disks_with_driver(
        &cred,
        region,
        instance_id,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

pub(crate) fn list_disks_with_driver(
    cred: &AccountCredential,
    region: &str,
    instance_id: &str,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<Vec<CloudDisk>, CloudError> {
    validate_cloud_region(region).map_err(CloudError::Unsupported)?;
    retry_read_with_redaction(cred, region, "list_disks", initial_backoff, || {
        driver.list_disks(cred, region, instance_id)
    })
}

/// 为指定云盘创建快照（执行 `read_only` 保护拦截、限流退避与操作审计）。
pub fn create_snapshot(
    db: &Database,
    account_id: &str,
    region: &str,
    disk_id: &str,
    name: &str,
    source: &str,
) -> Result<OpResult, CloudError> {
    let account = store::get_account(db, account_id)?;
    let driver = driver_for(account.provider);
    create_snapshot_with_driver(
        db,
        account_id,
        region,
        disk_id,
        name,
        source,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn create_snapshot_with_driver(
    db: &Database,
    account_id: &str,
    region: &str,
    disk_id: &str,
    name: &str,
    source: &str,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<OpResult, CloudError> {
    validate_cloud_region(region).map_err(CloudError::Unsupported)?;
    let did = disk_id.trim();
    if did.is_empty() {
        return Err(CloudError::Unsupported("云盘 ID 不能为空".into()));
    }
    let account = store::get_account(db, account_id)?;
    let clean_name = name.trim();
    let op_params = serde_json::json!({
        "disk_id": did,
        "name": clean_name,
    });

    execute_guarded_write_for_account(
        db,
        &account,
        region,
        did,
        "create_snapshot",
        op_params,
        source,
        initial_backoff,
        |cred| driver.create_snapshot(cred, region, did, clean_name),
    )
}

/// 查询区域内的云盘快照列表（支持按 `disk_id` 过滤）。
pub fn list_snapshots(
    db: &Database,
    account_id: &str,
    region: &str,
    disk_id: Option<&str>,
) -> Result<Vec<CloudSnapshot>, CloudError> {
    let cred = store::get_account_credential(db, account_id)?;
    let driver = driver_for(cred.provider);
    list_snapshots_with_driver(
        &cred,
        region,
        disk_id,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

pub(crate) fn list_snapshots_with_driver(
    cred: &AccountCredential,
    region: &str,
    disk_id: Option<&str>,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<Vec<CloudSnapshot>, CloudError> {
    validate_cloud_region(region).map_err(CloudError::Unsupported)?;
    retry_read_with_redaction(cred, region, "list_snapshots", initial_backoff, || {
        driver.list_snapshots(cred, region, disk_id)
    })
}

/// 查询指定云账号的可用余额与月度费用摘要（支持限流指数退避重试与脱敏报错）。
pub fn get_billing_summary(db: &Database, account_id: &str) -> Result<BillingSummary, CloudError> {
    let cred = store::get_account_credential(db, account_id)?;
    let driver = driver_for(cred.provider);
    get_billing_summary_with_driver(
        &cred,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

pub(crate) fn get_billing_summary_with_driver(
    cred: &AccountCredential,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<BillingSummary, CloudError> {
    retry_read_with_redaction(
        cred,
        "global",
        "get_billing_summary",
        initial_backoff,
        || driver.get_billing_summary(cred),
    )
}

/// 查询指定云实例在给定时间窗口内的基础监控指标（支持限流指数退避重试与脱敏报错）。
pub fn get_instance_metrics(
    db: &Database,
    account_id: &str,
    region: &str,
    instance_id: &str,
    window_minutes: u32,
) -> Result<InstanceMetrics, CloudError> {
    let cred = store::get_account_credential(db, account_id)?;
    let driver = driver_for(cred.provider);
    get_instance_metrics_with_driver(
        &cred,
        region,
        instance_id,
        window_minutes,
        driver.as_ref(),
        Duration::from_millis(INITIAL_RETRY_BACKOFF_MS),
    )
}

pub(crate) fn get_instance_metrics_with_driver(
    cred: &AccountCredential,
    region: &str,
    instance_id: &str,
    window_minutes: u32,
    driver: &dyn CloudDriver,
    initial_backoff: Duration,
) -> Result<InstanceMetrics, CloudError> {
    validate_cloud_region(region).map_err(CloudError::Unsupported)?;
    let inst_id = instance_id.trim();
    if inst_id.is_empty() {
        return Err(CloudError::Unsupported("实例 ID 不能为空".into()));
    }
    let effective_window = if window_minutes == 0 {
        15
    } else {
        window_minutes.min(1440)
    };
    retry_read_with_redaction(
        cred,
        region,
        "get_instance_metrics",
        initial_backoff,
        || driver.get_instance_metrics(cred, region, inst_id, effective_window),
    )
}

fn credential_from_input(input: &AccountInput) -> Result<AccountCredential, CloudError> {
    let secret = crate::store::resolve_required_secret(input.provider, &input.access_key_secret)?;
    crate::store::validate_auth_fields_for_input(input, Some(&secret))?;

    Ok(AccountCredential {
        account_id: String::new(),
        account_name: input.name.trim().to_string(),
        env: input.env.trim().to_string(),
        provider: input.provider,
        access_key_id: input.access_key_id.trim().to_string(),
        access_key_secret: secret,
        extra: input.extra.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Capabilities, CloudInstance, ProviderKind};
    use ops_core::security::SECRET_PLACEHOLDER;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FlakyActionDriver {
        attempts: AtomicUsize,
        throttled_before_success: usize,
    }

    impl CloudDriver for FlakyActionDriver {
        fn provider(&self) -> ProviderKind {
            ProviderKind::Aws
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: false,
                lifecycle_vm: true,
                lifecycle_lightweight: false,
                batch_action: true,
                security_groups: true,
                snapshots: true,
                billing: true,
                metrics: true,
            }
        }

        fn verify(&self, _cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
            Ok(AccountIdentity {
                account_id: "123456".into(),
                display_name: "mock".into(),
            })
        }

        fn list_regions(&self, _cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
            Ok(vec![Region::new("us-east-1", "us-east-1")])
        }

        fn list_instances(
            &self,
            _cred: &AccountCredential,
            _region: &str,
        ) -> Result<Vec<CloudInstance>, CloudError> {
            Ok(Vec::new())
        }

        fn list_lightweight_instances(
            &self,
            _cred: &AccountCredential,
            _region: &str,
        ) -> Result<Vec<CloudInstance>, CloudError> {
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
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled("rate limit".into()));
            }
            Ok(OpResult {
                action,
                region: region.to_string(),
                instance_ids: instance_ids.to_vec(),
                request_id: format!("req-ok-{}", n + 1),
                message: "done".into(),
            })
        }

        fn authorize_ingress(
            &self,
            _cred: &AccountCredential,
            region: &str,
            req: &IngressRuleRequest,
        ) -> Result<OpResult, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled("rate limit".into()));
            }
            Ok(OpResult {
                action: InstanceAction::Start,
                region: region.to_string(),
                instance_ids: vec![req.security_group_id.clone()],
                request_id: format!("req-sg-auth-{}", n + 1),
                message: format!("authorized {}", req.cidr),
            })
        }

        fn revoke_ingress(
            &self,
            _cred: &AccountCredential,
            region: &str,
            req: &IngressRuleRequest,
        ) -> Result<OpResult, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled("rate limit".into()));
            }
            Ok(OpResult {
                action: InstanceAction::Stop,
                region: region.to_string(),
                instance_ids: vec![req.security_group_id.clone()],
                request_id: format!("req-sg-rev-{}", n + 1),
                message: format!("revoked {}", req.cidr),
            })
        }

        fn create_snapshot(
            &self,
            _cred: &AccountCredential,
            region: &str,
            disk_id: &str,
            _name: &str,
        ) -> Result<OpResult, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled("rate limit".into()));
            }
            Ok(OpResult {
                action: InstanceAction::Start,
                region: region.to_string(),
                instance_ids: vec![format!("snap-for-{}", disk_id)],
                request_id: format!("req-snap-{}", n + 1),
                message: "snapshot created".into(),
            })
        }

        fn list_security_groups(
            &self,
            _cred: &AccountCredential,
            _region: &str,
            _instance_id: &str,
        ) -> Result<Vec<SecurityGroup>, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled("rate limit".into()));
            }
            Ok(vec![SecurityGroup {
                id: "sg-mock".into(),
                name: "default".into(),
                description: String::new(),
                rules: Vec::new(),
            }])
        }

        fn list_disks(
            &self,
            _cred: &AccountCredential,
            region: &str,
            instance_id: &str,
        ) -> Result<Vec<CloudDisk>, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled("rate limit".into()));
            }
            Ok(vec![CloudDisk {
                disk_id: "vol-mock".into(),
                name: "boot".into(),
                size_gb: 40,
                category: "gp3".into(),
                disk_type: "system".into(),
                status: "in-use".into(),
                instance_id: instance_id.to_string(),
                region: region.to_string(),
                zone: "us-east-1a".into(),
                encrypted: true,
            }])
        }

        fn list_snapshots(
            &self,
            _cred: &AccountCredential,
            region: &str,
            disk_id: Option<&str>,
        ) -> Result<Vec<CloudSnapshot>, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled("rate limit".into()));
            }
            Ok(vec![CloudSnapshot {
                snapshot_id: "snap-mock".into(),
                name: "daily".into(),
                disk_id: disk_id.unwrap_or("vol-mock").to_string(),
                size_gb: 40,
                status: "completed".into(),
                progress: "100%".into(),
                created_at: "2026-12-04T12:00:00Z".into(),
                region: region.to_string(),
            }])
        }

        fn get_billing_summary(
            &self,
            cred: &AccountCredential,
        ) -> Result<BillingSummary, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled(format!(
                    "rate limit with {}",
                    cred.access_key_secret
                )));
            }
            Ok(BillingSummary {
                account_id: cred.account_id.clone(),
                currency: "USD".into(),
                available_balance: Some(88.5),
                month_spend: Some(12.3),
                updated_at: "2026-12-04 12:00:00".into(),
                note: "mock".into(),
            })
        }

        fn get_instance_metrics(
            &self,
            cred: &AccountCredential,
            region: &str,
            instance_id: &str,
            window_minutes: u32,
        ) -> Result<InstanceMetrics, CloudError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.throttled_before_success {
                return Err(CloudError::Throttled(format!(
                    "rate limit with {}",
                    cred.access_key_secret
                )));
            }
            Ok(InstanceMetrics {
                instance_id: instance_id.to_string(),
                region: region.to_string(),
                window_minutes,
                cpu_avg_percent: Some(22.5),
                cpu_max_percent: Some(48.0),
                net_in_kbps: Some(128.0),
                net_out_kbps: Some(256.0),
                collected_at: "2026-12-04 12:00:00".into(),
            })
        }
    }

    #[test]
    fn read_only_account_blocks_action_and_writes_blocked_audit() {
        let core = ops_core::Core::open_temp("cloud-service-ro").unwrap();
        let acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aws,
                name: "ro-aws".into(),
                access_key_id: "AK_RO".into(),
                access_key_secret: Some("SK_RO_SECRET".into()),
                read_only: true,
                ..Default::default()
            },
        )
        .unwrap();

        let driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 0,
        };
        let err = execute_instance_action_with_driver(
            &core.db,
            &acc.id,
            "us-east-1",
            InstanceKind::Vm,
            &["i-1".into()],
            InstanceAction::Stop,
            "ui",
            &driver,
            Duration::from_millis(1),
        )
        .unwrap_err();

        assert!(matches!(err, CloudError::ReadOnlyBlocked(_)));
        assert_eq!(driver.attempts.load(Ordering::SeqCst), 0);

        let ops = list_operations(&core.db, Some(&acc.id), 10).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].status, "blocked");
        assert_eq!(ops[0].action, "stop");
    }

    #[test]
    fn throttled_action_retries_up_to_3_times_and_logs_audit() {
        let core = ops_core::Core::open_temp("cloud-service-retry").unwrap();
        let acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aws,
                name: "rw-aws".into(),
                access_key_id: "AK_RW".into(),
                access_key_secret: Some("SK_RW_SECRET".into()),
                read_only: false,
                ..Default::default()
            },
        )
        .unwrap();

        // 前 3 次均限流，第 4 次（第 3 次重试）成功
        let driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 3,
        };
        let res = execute_instance_action_with_driver(
            &core.db,
            &acc.id,
            "us-east-1",
            InstanceKind::Vm,
            &["i-1".into()],
            InstanceAction::Reboot,
            "ai",
            &driver,
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(driver.attempts.load(Ordering::SeqCst), 4);
        assert_eq!(res.request_id, "req-ok-4");

        // 超过 3 次重试仍然限流则报错，并记一条 failed 审计
        let always_throttled = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 10,
        };
        let err = execute_instance_action_with_driver(
            &core.db,
            &acc.id,
            "us-east-1",
            InstanceKind::Vm,
            &["i-1".into()],
            InstanceAction::Start,
            "ui",
            &always_throttled,
            Duration::from_millis(1),
        )
        .unwrap_err();
        assert!(err.is_throttled());
        assert_eq!(always_throttled.attempts.load(Ordering::SeqCst), 4);

        let ops = list_operations(&core.db, Some(&acc.id), 10).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].status, "failed");
        assert_eq!(ops[1].status, "success");
    }

    #[test]
    fn verify_account_input_requires_secret_and_calls_driver() {
        let driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 0,
        };
        let missing = verify_account_input_with_driver(
            &AccountInput {
                access_key_id: "AK".into(),
                access_key_secret: Some(SECRET_PLACEHOLDER.into()),
                ..Default::default()
            },
            &driver,
        );
        assert!(matches!(missing, Err(CloudError::Auth(_))));

        let ok = verify_account_input_with_driver(
            &AccountInput {
                access_key_id: "AK".into(),
                access_key_secret: Some("REAL_SK".into()),
                ..Default::default()
            },
            &driver,
        )
        .unwrap();
        assert_eq!(ok.account_id, "123456");

        // Volcengine (AkSk)：要求 AK + SK
        assert!(matches!(
            verify_account_input_with_driver(
                &AccountInput {
                    provider: ProviderKind::Volcengine,
                    access_key_id: String::new(),
                    access_key_secret: Some("VOLC_SK".into()),
                    ..Default::default()
                },
                &driver,
            ),
            Err(CloudError::Auth(_))
        ));

        // Huawei (AkSkWithProject)：要求 AK + SK，project_id 可选但不能含非法路径字符
        assert!(verify_account_input_with_driver(
            &AccountInput {
                provider: ProviderKind::Huawei,
                access_key_id: "HW_AK".into(),
                access_key_secret: Some("HW_SK".into()),
                extra: serde_json::json!({}),
                ..Default::default()
            },
            &driver,
        )
        .is_ok());
        assert!(matches!(
            verify_account_input_with_driver(
                &AccountInput {
                    provider: ProviderKind::Huawei,
                    access_key_id: "HW_AK".into(),
                    access_key_secret: Some("HW_SK".into()),
                    extra: serde_json::json!({"project_id": "bad/pid"}),
                    ..Default::default()
                },
                &driver,
            ),
            Err(CloudError::Unsupported(_))
        ));

        // GcpServiceAccount：校验 JSON 格式、client_email、private_key 与 project_id
        assert!(matches!(
            verify_account_input_with_driver(
                &AccountInput {
                    provider: ProviderKind::Gcp,
                    access_key_secret: Some("not-json".into()),
                    ..Default::default()
                },
                &driver,
            ),
            Err(CloudError::Auth(_))
        ));
        let valid_sa = serde_json::json!({
            "project_id": "gcp-proj-1",
            "client_email": "ops@gcp-proj-1.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\nABC\n-----END PRIVATE KEY-----\n"
        })
        .to_string();
        assert!(verify_account_input_with_driver(
            &AccountInput {
                provider: ProviderKind::Gcp,
                access_key_secret: Some(valid_sa.into()),
                ..Default::default()
            },
            &driver,
        )
        .is_ok());

        // AzureServicePrincipal：校验 tenant_id / subscription_id / client_id / client_secret
        assert!(matches!(
            verify_account_input_with_driver(
                &AccountInput {
                    provider: ProviderKind::Azure,
                    access_key_secret: Some("az-secret".into()),
                    extra: serde_json::json!({"tenant_id": "t1", "client_id": "c1"}),
                    ..Default::default()
                },
                &driver,
            ),
            Err(CloudError::Auth(_))
        ));
        assert!(verify_account_input_with_driver(
            &AccountInput {
                provider: ProviderKind::Azure,
                access_key_secret: Some("az-secret".into()),
                extra: serde_json::json!({
                    "tenant_id": "t1",
                    "subscription_id": "s1",
                    "client_id": "c1"
                }),
                ..Default::default()
            },
            &driver,
        )
        .is_ok());

        // BearerToken：无需 access_key_id，仅需有效 Token
        assert!(verify_account_input_with_driver(
            &AccountInput {
                provider: ProviderKind::DigitalOcean,
                access_key_secret: Some("dop_v1_token".into()),
                ..Default::default()
            },
            &driver,
        )
        .is_ok());
    }

    #[test]
    fn authorize_revoke_temp_ingress_and_read_only_guards_work() {
        let core = ops_core::Core::open_temp("cloud-service-temp-sg").unwrap();
        let ro_acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aliyun,
                name: "ro-ali".into(),
                access_key_id: "AK_RO".into(),
                access_key_secret: Some("SK_RO".into()),
                read_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        let rw_acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aws,
                name: "rw-aws".into(),
                access_key_id: "AK_RW".into(),
                access_key_secret: Some("SK_RW".into()),
                read_only: false,
                ..Default::default()
            },
        )
        .unwrap();

        let driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 0,
        };
        let req = IngressRuleRequest {
            security_group_id: "sg-1".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: String::new(),
            description: "ops temp ssh".into(),
            ttl_minutes: Some(30),
            instance_id: String::new(),
            remote_rule_id: None,
        };

        // 1. 只读账号拦截安全组放行与快照创建，且记录 blocked 审计
        let ro_err = authorize_temp_ingress_with_driver(
            &core.db,
            &ro_acc.id,
            "cn-hangzhou",
            "i-1",
            &req,
            "ui",
            &driver,
            || panic!("只读拦截前不应发起公网 IP 检测"),
            Duration::from_millis(1),
        )
        .unwrap_err();
        assert!(matches!(ro_err, CloudError::ReadOnlyBlocked(_)));

        let snap_ro_err = create_snapshot_with_driver(
            &core.db,
            &ro_acc.id,
            "cn-hangzhou",
            "d-1",
            "bk-1",
            "ui",
            &driver,
            Duration::from_millis(1),
        )
        .unwrap_err();
        assert!(matches!(snap_ro_err, CloudError::ReadOnlyBlocked(_)));
        assert_eq!(driver.attempts.load(Ordering::SeqCst), 0);

        let ro_ops = list_operations(&core.db, Some(&ro_acc.id), 10).unwrap();
        assert_eq!(ro_ops.len(), 2);
        assert!(ro_ops.iter().all(|op| op.status == "blocked"));

        // 2. 可写账号自动检测公网 IP -> /32 CIDR 并持久化 cloud_temp_rules
        let (op_res, saved) = authorize_temp_ingress_with_driver(
            &core.db,
            &rw_acc.id,
            "us-east-1",
            "i-aws-1",
            &req,
            "ui",
            &driver,
            || Ok("203.0.113.88/32".into()),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(op_res.request_id, "req-sg-auth-1");
        assert_eq!(saved.cidr, "203.0.113.88/32");
        assert_eq!(saved.port_range, "22/22");
        assert!(!saved.expires_at.is_empty());
        assert!(!saved.revoked);

        // 2b. all/icmp 协议即使输入 port_range="22" 也应统一存库为 "-1/-1" 且撤销一致
        let (_, saved_all) = authorize_temp_ingress_with_driver(
            &core.db,
            &rw_acc.id,
            "us-east-1",
            "i-aws-1",
            &IngressRuleRequest {
                security_group_id: "sg-1".into(),
                protocol: "ALL".into(),
                port_range: "22".into(),
                cidr: "203.0.113.88".into(),
                description: "all proto".into(),
                ttl_minutes: None,
                instance_id: String::new(),
                remote_rule_id: None,
            },
            "ui",
            &driver,
            || Ok("203.0.113.88/32".into()),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(saved_all.protocol, "all");
        assert_eq!(saved_all.port_range, "-1/-1");
        revoke_temp_rule_with_driver(
            &core.db,
            &saved_all,
            "ui",
            &driver,
            Duration::from_millis(1),
        )
        .unwrap();

        // 3. 插入一条已过期规则，验证 revoke_expired_temp_rules 自动撤销并标记 revoked
        let expired = store::insert_temp_rule(
            &core.db,
            &TempSecurityRule {
                id: String::new(),
                account_id: rw_acc.id.clone(),
                region: "us-east-1".into(),
                instance_id: "i-aws-1".into(),
                security_group_id: "sg-1".into(),
                direction: "ingress".into(),
                protocol: "tcp".into(),
                port_range: "3389".into(),
                cidr: "203.0.113.88/32".into(),
                description: "expired".into(),
                expires_at: "2020-01-01 00:00:00".into(),
                revoked: false,
                revoked_at: None,
                created_at: String::new(),
            },
        )
        .unwrap();

        let revoked_count =
            revoke_expired_temp_rules_with(&core.db, Duration::from_millis(1), |_| {
                Box::new(FlakyActionDriver {
                    attempts: AtomicUsize::new(0),
                    throttled_before_success: 0,
                })
            })
            .unwrap();
        assert_eq!(revoked_count, 1);

        let active_after = list_temp_rules(&core.db, true).unwrap();
        assert_eq!(active_after.len(), 1);
        assert_eq!(active_after[0].id, saved.id);
        assert!(
            store::get_temp_rule(&core.db, &expired.id)
                .unwrap()
                .unwrap()
                .revoked
        );

        // 4. 手动撤销剩余临时规则并创建快照（带限流重试）
        let rev_op =
            revoke_temp_rule_with_driver(&core.db, &saved, "ui", &driver, Duration::from_millis(1))
                .unwrap();
        assert_eq!(rev_op.request_id, "req-sg-rev-4");
        assert!(list_temp_rules(&core.db, true).unwrap().is_empty());

        let flaky_snap_driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 2,
        };
        let snap_res = create_snapshot_with_driver(
            &core.db,
            &rw_acc.id,
            "us-east-1",
            "vol-1",
            "pre-upgrade",
            "ui",
            &flaky_snap_driver,
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(snap_res.instance_ids, vec!["snap-for-vol-1"]);
        assert_eq!(flaky_snap_driver.attempts.load(Ordering::SeqCst), 3);

        // 5. 只读账号切换后撤销临时规则应被拦截，且 revoke_expired_temp_rules 不因单条失败阻断其余规则
        let ro_expired = store::insert_temp_rule(
            &core.db,
            &TempSecurityRule {
                id: String::new(),
                account_id: ro_acc.id.clone(),
                region: "cn-hangzhou".into(),
                instance_id: "i-1".into(),
                security_group_id: "sg-ro".into(),
                direction: "ingress".into(),
                protocol: "tcp".into(),
                port_range: "22/22".into(),
                cidr: "203.0.113.88/32".into(),
                description: "ro expired".into(),
                expires_at: "2020-01-01 00:00:00".into(),
                revoked: false,
                revoked_at: None,
                created_at: String::new(),
            },
        )
        .unwrap();
        let rw_expired = store::insert_temp_rule(
            &core.db,
            &TempSecurityRule {
                id: String::new(),
                account_id: rw_acc.id.clone(),
                region: "us-east-1".into(),
                instance_id: "i-aws-1".into(),
                security_group_id: "sg-1".into(),
                direction: "ingress".into(),
                protocol: "tcp".into(),
                port_range: "80/80".into(),
                cidr: "203.0.113.88/32".into(),
                description: "rw expired".into(),
                expires_at: "2020-01-01 00:00:00".into(),
                revoked: false,
                revoked_at: None,
                created_at: String::new(),
            },
        )
        .unwrap();

        let partial_revoked =
            revoke_expired_temp_rules_with(&core.db, Duration::from_millis(1), |_| {
                Box::new(FlakyActionDriver {
                    attempts: AtomicUsize::new(0),
                    throttled_before_success: 0,
                })
            })
            .unwrap();
        assert_eq!(partial_revoked, 1);
        assert!(
            !store::get_temp_rule(&core.db, &ro_expired.id)
                .unwrap()
                .unwrap()
                .revoked
        );
        assert!(
            store::get_temp_rule(&core.db, &rw_expired.id)
                .unwrap()
                .unwrap()
                .revoked
        );

        // 6. 读查询（安全组、云盘、快照）均支持限流重试，且无到期账号时 sync_due_accounts 正常返回空汇总
        let cred = store::get_account_credential(&core.db, &rw_acc.id).unwrap();
        let read_driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 1,
        };
        assert_eq!(
            list_security_groups_with_driver(
                &cred,
                "us-east-1",
                "i-1",
                &read_driver,
                Duration::from_millis(1)
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(
            list_disks_with_driver(
                &cred,
                "us-east-1",
                "i-1",
                &read_driver,
                Duration::from_millis(1)
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(
            list_snapshots_with_driver(
                &cred,
                "us-east-1",
                Some("vol-mock"),
                &read_driver,
                Duration::from_millis(1)
            )
            .unwrap()
            .len(),
            1
        );
        assert!(sync_due_accounts(&core.db).unwrap().account_ids.is_empty());
    }

    #[test]
    fn billing_and_metrics_service_support_retry_redaction_and_validation() {
        let core = ops_core::Core::open_temp("cloud-service-billing-metrics").unwrap();
        let acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Aliyun,
                name: "ali-metrics".into(),
                access_key_id: "AK_METRICS_TEST".into(),
                access_key_secret: Some("SK_METRICS_SECRET_XYZ".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let cred = store::get_account_credential(&core.db, &acc.id).unwrap();

        // 1. 限流退避重试后成功返回余额与监控指标
        let flaky_driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 2,
        };
        let billing =
            get_billing_summary_with_driver(&cred, &flaky_driver, Duration::from_millis(1))
                .unwrap();
        assert_eq!(billing.available_balance, Some(88.5));
        assert_eq!(flaky_driver.attempts.load(Ordering::SeqCst), 3);

        let flaky_metrics_driver = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 1,
        };
        let metrics = get_instance_metrics_with_driver(
            &cred,
            "cn-hangzhou",
            "i-ecs1",
            0,
            &flaky_metrics_driver,
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(metrics.window_minutes, 15);
        assert_eq!(metrics.cpu_avg_percent, Some(22.5));
        assert_eq!(flaky_metrics_driver.attempts.load(Ordering::SeqCst), 2);

        // 2. 失败报错应经过严格脱敏（不得泄露 AK/SK）
        let always_throttled = FlakyActionDriver {
            attempts: AtomicUsize::new(0),
            throttled_before_success: 10,
        };
        let bill_err =
            get_billing_summary_with_driver(&cred, &always_throttled, Duration::from_millis(1))
                .unwrap_err();
        assert!(bill_err.is_throttled());
        assert!(!bill_err.to_string().contains("SK_METRICS_SECRET_XYZ"));

        // 3. 参数校验（非法区域或空实例 ID）
        assert!(matches!(
            get_instance_metrics_with_driver(
                &cred,
                "invalid/region",
                "i-1",
                15,
                &flaky_metrics_driver,
                Duration::from_millis(1)
            )
            .unwrap_err(),
            CloudError::Unsupported(_)
        ));
        assert!(matches!(
            get_instance_metrics_with_driver(
                &cred,
                "cn-hangzhou",
                "   ",
                15,
                &flaky_metrics_driver,
                Duration::from_millis(1)
            )
            .unwrap_err(),
            CloudError::Unsupported(_)
        ));

        // 4. 未支持的云厂商能力返回 CloudError::Unsupported
        let huawei_acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Huawei,
                name: "hw-ro".into(),
                access_key_id: "AK_HW".into(),
                access_key_secret: Some("SK_HW".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(
            get_billing_summary(&core.db, &huawei_acc.id).unwrap_err(),
            CloudError::Unsupported(_)
        ));
        assert!(matches!(
            get_instance_metrics(&core.db, &huawei_acc.id, "cn-north-4", "ecs-1", 15).unwrap_err(),
            CloudError::Unsupported(_)
        ));
    }
}
