//! 云账号、密钥、实例缓存、主机纳管关联与操作审计持久化存储层。

use crate::http::redact_secrets;
use crate::model::{
    parse_cloud_datetime_utc, validate_cloud_region, AccountCredential, AccountInput,
    AuthFieldMode, CloudAccount, CloudError, CloudInstance, CloudOperation, EnrollOptions,
    EnrollReport, GroupStrategy, HostCloudLinkInfo, InstanceFilter, InstanceKind,
    NewCloudOperation, ProviderKind, TempSecurityRule,
};
use ops_core::db::Database;
use ops_core::keychain::SecretError;
use ops_core::security::SECRET_PLACEHOLDER;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_AUTO_SYNC_MINUTES: i64 = 43_200;
const PAUSED_RETRY_AT: &str = "9999-12-31T23:59:59Z";

fn validate_auto_sync_minutes(mins: i64) -> Result<i64, CloudError> {
    if !(0..=MAX_AUTO_SYNC_MINUTES).contains(&mins) {
        return Err(CloudError::Unsupported(format!(
            "自动同步周期必须处于 0..={} 分钟（最多 30 天）之间",
            MAX_AUTO_SYNC_MINUTES
        )));
    }
    Ok(mins)
}

fn validate_access_key_id_chars(ak: &str) -> Result<(), CloudError> {
    if ak.is_empty() {
        return Err(CloudError::Auth("AccessKey ID 不能为空".into()));
    }
    if !ak.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(CloudError::Auth(
            "AccessKey ID 仅允许包含可见 ASCII 字符，不能包含空白或控制字符".into(),
        ));
    }
    Ok(())
}

/// 构造云账号密钥在 `ops_core::keychain` 中的存储键。
pub fn cloud_account_secret_key(account_id: &str) -> String {
    format!("cloud_account:{}", account_id)
}

/// 构造旧版 `cloud_providers` 在 `ops_core::keychain` 中的存储键。
pub fn legacy_cloud_provider_secret_key(provider: &str) -> String {
    format!("cloud_provider:{}", provider)
}

fn ensure_vault_unlocked(vault_unlocked: bool) -> Result<(), CloudError> {
    if vault_unlocked {
        Ok(())
    } else {
        Err(CloudError::VaultLocked)
    }
}

fn map_secret_error(err: SecretError, missing_msg: &str) -> CloudError {
    match err {
        SecretError::Locked => CloudError::VaultLocked,
        SecretError::Missing => CloudError::Auth(missing_msg.to_string()),
        SecretError::Backend(msg) => CloudError::Storage(msg),
    }
}

fn normalize_and_validate_regions(regions: &[String]) -> Result<Vec<String>, CloudError> {
    let mut out = Vec::with_capacity(regions.len());
    let mut seen = HashSet::new();
    for region in regions {
        let trimmed = region.trim();
        if trimmed.is_empty() {
            continue;
        }
        validate_cloud_region(trimmed).map_err(CloudError::Unsupported)?;
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

const FORBIDDEN_EXTRA_SECRET_KEYS: &[&str] = &[
    "private_key",
    "client_secret",
    "access_key_secret",
    "secret_key",
    "secret_access_key",
    "secret",
    "bearer_token",
    "access_token",
    "refresh_token",
    "service_account_json",
    "password",
    "token",
    "api_key",
    "apikey",
];

fn check_extra_value_no_secrets(val: &serde_json::Value) -> Result<(), CloudError> {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let lower = k.trim().to_ascii_lowercase();
                if FORBIDDEN_EXTRA_SECRET_KEYS.contains(&lower.as_str()) {
                    return Err(CloudError::Auth(format!(
                        "敏感凭据字段 '{}' 禁止存放在 extra 中，请通过密钥字段写入加密 Keychain",
                        k
                    )));
                }
                check_extra_value_no_secrets(v)?;
            }
            Ok(())
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                check_extra_value_no_secrets(item)?;
            }
            Ok(())
        }
        serde_json::Value::String(s) => {
            if s.contains("-----BEGIN") && s.contains("PRIVATE KEY") {
                return Err(CloudError::Auth(
                    "私钥内容禁止存放在 extra 中，请通过密钥字段写入加密 Keychain".into(),
                ));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// 校验 `extra` 为合法 JSON 对象且不包含任何敏感凭据字段。
pub(crate) fn validate_extra_no_secrets(extra: &serde_json::Value) -> Result<(), CloudError> {
    if extra.is_null() {
        return Ok(());
    }
    if !extra.is_object() {
        return Err(CloudError::Storage(
            "账号扩展配置 extra 必须是 JSON 对象".into(),
        ));
    }
    check_extra_value_no_secrets(extra)
}

fn normalize_extra_json(extra: &serde_json::Value) -> Result<String, CloudError> {
    validate_extra_no_secrets(extra)?;
    if extra.is_null() {
        return Ok("{}".to_string());
    }
    serde_json::to_string(extra).map_err(|e| CloudError::Storage(e.to_string()))
}

/// 解析并校验必填密钥（拒绝空串及 `SECRET_PLACEHOLDER`）。
pub(crate) fn resolve_required_secret(
    provider: ProviderKind,
    secret_opt: &Option<crate::model::SecretString>,
) -> Result<String, CloudError> {
    let missing_msg = match provider.auth_field_mode() {
        AuthFieldMode::AkSk | AuthFieldMode::AkSkWithProject => "请提供有效的 AccessKey Secret",
        AuthFieldMode::GcpServiceAccount => "请提供有效的 GCP Service Account JSON 密钥",
        AuthFieldMode::AzureServicePrincipal => "请提供有效的 Azure Client Secret",
        AuthFieldMode::BearerToken => "请提供有效的 API Bearer Token",
    };
    secret_opt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != SECRET_PLACEHOLDER)
        .map(str::to_string)
        .ok_or_else(|| CloudError::Auth(missing_msg.to_string()))
}

/// 按各云厂商对应的 `AuthFieldMode` 校验账号必填参数与格式合法性。
pub(crate) fn validate_auth_fields_for_input(
    input: &AccountInput,
    resolved_secret: Option<&str>,
) -> Result<(), CloudError> {
    validate_extra_no_secrets(&input.extra)?;

    match input.provider.auth_field_mode() {
        AuthFieldMode::AkSk => {
            validate_access_key_id_chars(input.access_key_id.trim())?;
        }
        AuthFieldMode::AkSkWithProject => {
            validate_access_key_id_chars(input.access_key_id.trim())?;
            if let Some(pid) = input.extra_str("project_id") {
                crate::providers::validate_resource_segment("华为云 project_id", pid)?;
            }
        }
        AuthFieldMode::GcpServiceAccount => {
            if let Some(pid) = input.extra_str("project_id") {
                crate::providers::validate_resource_segment("GCP project_id", pid)?;
            }
            if let Some(sec) = resolved_secret {
                let sa = crate::signer::gcp::parse_service_account_json(sec)?;
                if input.extra_str("project_id").is_none() && sa.project_id.is_none() {
                    return Err(CloudError::Auth(
                        "GCP 账号需提供 project_id（可在扩展配置或 Service Account JSON 中指定）"
                            .into(),
                    ));
                }
            }
        }
        AuthFieldMode::AzureServicePrincipal => {
            let tid = input
                .extra_str("tenant_id")
                .ok_or_else(|| CloudError::Auth("Azure 账号必须提供 tenant_id".into()))?;
            if tid == "."
                || tid == ".."
                || tid.contains("..")
                || tid.starts_with('.')
                || tid.ends_with('.')
                || !tid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            {
                return Err(CloudError::Auth("Azure tenant_id 格式非法".into()));
            }
            let sub = input
                .extra_str("subscription_id")
                .ok_or_else(|| CloudError::Auth("Azure 账号必须提供 subscription_id".into()))?;
            crate::providers::validate_resource_segment("Azure subscription_id", sub)?;
            if input.extra_str("client_id").is_none() {
                return Err(CloudError::Auth("Azure 账号必须提供 client_id".into()));
            }
        }
        AuthFieldMode::BearerToken => {}
    }
    Ok(())
}

fn map_account_row(row: &rusqlite::Row<'_>, check_secret: bool) -> rusqlite::Result<CloudAccount> {
    let id: String = row.get(0)?;
    let provider_str: String = row.get(1)?;
    let provider = ProviderKind::parse(&provider_str).unwrap_or(ProviderKind::Aliyun);
    let extra_raw: String = row
        .get::<_, Option<String>>(4)?
        .unwrap_or_else(|| "{}".into());
    let regions_raw: String = row
        .get::<_, Option<String>>(5)?
        .unwrap_or_else(|| "[]".into());
    let extra = serde_json::from_str(&extra_raw)
        .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));
    let regions: Vec<String> = serde_json::from_str(&regions_raw).unwrap_or_default();
    let has_secret =
        check_secret && ops_core::keychain::has_api_key(&cloud_account_secret_key(&id));

    Ok(CloudAccount {
        id,
        provider,
        name: row.get(2)?,
        access_key_id: row.get(3)?,
        has_secret,
        extra,
        regions,
        env: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
        read_only: row.get::<_, i64>(7)? != 0,
        enabled: row.get::<_, i64>(8)? != 0,
        auto_sync_minutes: row.get::<_, i64>(9)?,
        last_sync_at: row.get(10)?,
        last_sync_error: row.get(11)?,
        created_at: row.get::<_, Option<String>>(12)?.unwrap_or_default(),
        updated_at: row.get::<_, Option<String>>(13)?.unwrap_or_default(),
    })
}

const ACCOUNT_SELECT_COLUMNS: &str = "id, provider, name, access_key_id, extra, regions, env, read_only, enabled, auto_sync_minutes, last_sync_at, last_sync_error, created_at, updated_at";

/// 列出所有云账号配置（不含明文 Secret）。
pub fn list_accounts(db: &Database) -> Result<Vec<CloudAccount>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let vault_unlocked = ops_core::keychain::is_local_vault_unlocked();
    let sql = format!(
        "SELECT {} FROM cloud_accounts ORDER BY created_at ASC, name ASC",
        ACCOUNT_SELECT_COLUMNS
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let accounts = stmt
        .query_map([], |row| map_account_row(row, vault_unlocked))
        .map_err(|e| CloudError::Storage(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    Ok(accounts)
}

/// 根据 ID 获取单个云账号信息（不含明文 Secret）。
pub fn get_account(db: &Database, id: &str) -> Result<CloudAccount, CloudError> {
    get_account_with_secret_probe(db, id, ops_core::keychain::is_local_vault_unlocked())
}

fn get_account_with_secret_probe(
    db: &Database,
    id: &str,
    check_secret: bool,
) -> Result<CloudAccount, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let sql = format!(
        "SELECT {} FROM cloud_accounts WHERE id = ?1",
        ACCOUNT_SELECT_COLUMNS
    );
    conn.query_row(&sql, params![id], |row| map_account_row(row, check_secret))
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                CloudError::Storage(format!("未找到云账号 {}", id))
            }
            other => CloudError::Storage(other.to_string()),
        })
}

/// 解析指定账号的完整驱动凭证（含 Keychain 中的明文 Secret）。
pub fn get_account_credential(db: &Database, id: &str) -> Result<AccountCredential, CloudError> {
    get_account_credential_with_vault(db, id, ops_core::keychain::is_local_vault_unlocked())
}

pub(crate) fn get_account_credential_with_vault(
    db: &Database,
    id: &str,
    vault_unlocked: bool,
) -> Result<AccountCredential, CloudError> {
    // 跳过冗余 has_api_key 索引探测，直接读取账号信息并在校验解锁态后单次解密凭证。
    let account = get_account_with_secret_probe(db, id, false)?;
    ensure_vault_unlocked(vault_unlocked)?;
    let key = cloud_account_secret_key(id);
    let secret = ops_core::keychain::get_api_key(&key).map_err(|err| {
        map_secret_error(
            err,
            &format!(
                "云账号 {} ({}) 的 AccessKey Secret 未在本地加密存储中找到，请重新编辑保存凭据",
                account.name, id
            ),
        )
    })?;
    Ok(AccountCredential {
        account_id: account.id,
        account_name: account.name,
        env: account.env,
        provider: account.provider,
        access_key_id: account.access_key_id,
        access_key_secret: secret,
        extra: account.extra,
    })
}

/// 创建新的云账号并将 Secret 写入本地加密 Keychain。
pub fn create_account(db: &Database, input: AccountInput) -> Result<CloudAccount, CloudError> {
    create_account_with_vault(db, input, ops_core::keychain::is_local_vault_unlocked())
}

pub(crate) fn create_account_with_vault(
    db: &Database,
    input: AccountInput,
    vault_unlocked: bool,
) -> Result<CloudAccount, CloudError> {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err(CloudError::Storage("云账号名称不能为空".into()));
    }
    let ak = input.access_key_id.trim().to_string();
    let auto_sync_minutes = validate_auto_sync_minutes(input.auto_sync_minutes)?;
    let secret = resolve_required_secret(input.provider, &input.access_key_secret)?;
    validate_auth_fields_for_input(&input, Some(&secret))?;

    ensure_vault_unlocked(vault_unlocked)?;
    let regions = normalize_and_validate_regions(&input.regions)?;
    let regions_json =
        serde_json::to_string(&regions).map_err(|e| CloudError::Storage(e.to_string()))?;
    let extra_json = normalize_extra_json(&input.extra)?;

    let id = uuid::Uuid::new_v4().to_string();
    let secret_key = cloud_account_secret_key(&id);
    ops_core::keychain::store_api_key(&secret_key, &secret).map_err(CloudError::Storage)?;

    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    if let Err(err) = conn.execute(
        "INSERT INTO cloud_accounts (id, provider, name, access_key_id, extra, regions, env, read_only, enabled, auto_sync_minutes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            input.provider.as_str(),
            name,
            ak,
            extra_json,
            regions_json,
            input.env.trim(),
            if input.read_only { 1 } else { 0 },
            if input.enabled { 1 } else { 0 },
            auto_sync_minutes,
        ],
    ) {
        let _ = ops_core::keychain::delete_api_key(&secret_key);
        return Err(CloudError::Storage(err.to_string()));
    }
    drop(conn);
    get_account(db, &id)
}

/// 更新已有云账号；若 `access_key_secret` 为 `None`、空串或 `SECRET_PLACEHOLDER` 则保留原密钥。
pub fn update_account(
    db: &Database,
    id: &str,
    input: AccountInput,
) -> Result<CloudAccount, CloudError> {
    update_account_with_vault(db, id, input, ops_core::keychain::is_local_vault_unlocked())
}

pub(crate) fn update_account_with_vault(
    db: &Database,
    id: &str,
    input: AccountInput,
    vault_unlocked: bool,
) -> Result<CloudAccount, CloudError> {
    let existing = get_account(db, id)?;
    if input.provider != existing.provider {
        return Err(CloudError::Unsupported(format!(
            "不支持直接将账号云平台从 {} 修改为 {}，请新建账号",
            existing.provider.as_str(),
            input.provider.as_str()
        )));
    }
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err(CloudError::Storage("云账号名称不能为空".into()));
    }
    let auto_sync_minutes = validate_auto_sync_minutes(input.auto_sync_minutes)?;
    let ak = input.access_key_id.trim().to_string();

    let new_secret_opt = match input.access_key_secret.as_deref().map(str::trim) {
        None | Some("") | Some(SECRET_PLACEHOLDER) => None,
        Some(new_secret) => Some(new_secret.to_string()),
    };
    validate_auth_fields_for_input(&input, new_secret_opt.as_deref())?;

    ensure_vault_unlocked(vault_unlocked)?;
    let regions = normalize_and_validate_regions(&input.regions)?;
    let regions_json =
        serde_json::to_string(&regions).map_err(|e| CloudError::Storage(e.to_string()))?;
    let extra_json = normalize_extra_json(&input.extra)?;

    let secret_key = cloud_account_secret_key(id);
    let previous_secret = match ops_core::keychain::get_api_key(&secret_key) {
        Ok(s) => Some(s),
        Err(SecretError::Missing) => None,
        Err(err) => {
            return Err(map_secret_error(
                err,
                &format!("读取云账号 {} ({}) 原密钥失败", existing.name, id),
            ))
        }
    };

    match new_secret_opt {
        None => {
            let old_sec = previous_secret.as_deref().ok_or_else(|| {
                CloudError::Auth(format!(
                    "云账号 {} ({}) 的原密钥已缺失，请重新填写凭据密钥",
                    existing.name, id
                ))
            })?;
            // 编辑 GCP 账号且留空密钥同时未填写 extra.project_id 时，必须校验既有 JSON 含有效 project_id
            if input.provider == ProviderKind::Gcp && input.extra_str("project_id").is_none() {
                let sa = crate::signer::gcp::parse_service_account_json(old_sec)?;
                if sa.project_id.is_none() {
                    return Err(CloudError::Auth(
                        "GCP 账号需提供 project_id（可在扩展配置或 Service Account JSON 中指定）"
                            .into(),
                    ));
                }
            }
        }
        Some(ref new_secret) => {
            ops_core::keychain::store_api_key(&secret_key, new_secret)
                .map_err(CloudError::Storage)?;
        }
    }

    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    if let Err(err) = conn.execute(
        "UPDATE cloud_accounts
         SET provider = ?1, name = ?2, access_key_id = ?3, extra = ?4, regions = ?5, env = ?6,
             read_only = ?7, enabled = ?8, auto_sync_minutes = ?9, updated_at = datetime('now','localtime')
         WHERE id = ?10",
        params![
            input.provider.as_str(),
            name,
            ak,
            extra_json,
            regions_json,
            input.env.trim(),
            if input.read_only { 1 } else { 0 },
            if input.enabled { 1 } else { 0 },
            auto_sync_minutes,
            id,
        ],
    ) {
        // DB 更新失败时尽力回滚已覆写的 Keychain 密钥
        if new_secret_opt.is_some() {
            if let Some(prev) = previous_secret {
                let _ = ops_core::keychain::store_api_key(&secret_key, &prev);
            }
        }
        return Err(CloudError::Storage(err.to_string()));
    }
    if existing.read_only && !input.read_only {
        let _ = conn.execute(
            "UPDATE cloud_temp_rules
             SET revoke_attempts = 0, next_retry_at = NULL, revoke_last_error = ''
             WHERE account_id = ?1 AND revoked = 0",
            params![id],
        );
    }
    drop(conn);
    clear_provider_caches(existing.provider);
    get_account(db, id)
}

fn clear_provider_caches(provider: ProviderKind) {
    match provider {
        ProviderKind::Gcp => crate::signer::gcp::clear_token_cache(),
        ProviderKind::Azure => crate::signer::azure::clear_token_cache(),
        ProviderKind::Huawei => crate::providers::huawei::clear_project_cache(),
        _ => {}
    }
}

/// 查询指定云账号当前尚未撤销（`revoked = 0`）的临时安全组放行规则数量。
pub fn count_active_temp_rules_for_account(
    db: &Database,
    account_id: &str,
) -> Result<usize, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cloud_temp_rules WHERE account_id = ?1 AND revoked = 0",
            params![account_id],
            |row| row.get(0),
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    Ok(count.max(0) as usize)
}

/// 删除云账号，并同步清理 Keychain 密钥（关联缓存实例与纳管链路通过外键级联删除）。
///
/// 安全保护：若账号下仍存在未撤销（`revoked = 0`）的临时安全组放行规则则阻断删除，避免云端规则失管；
/// 且严格在 SQLite `tx.commit()` 成功后才调用 `keychain::delete_api_key`。
pub fn delete_account(db: &Database, id: &str) -> Result<(), CloudError> {
    ensure_vault_unlocked(ops_core::keychain::is_local_vault_unlocked())?;
    let secret_key = cloud_account_secret_key(id);
    let mut conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    let active_temp_rules: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM cloud_temp_rules WHERE account_id = ?1 AND revoked = 0",
            params![id],
            |row| row.get(0),
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    if active_temp_rules > 0 {
        return Err(CloudError::Unsupported(format!(
            "该账号仍有 {} 条未撤销的临时安全组放行规则，请先撤销后再删除账号以免云端规则失管",
            active_temp_rules
        )));
    }

    let deleted_provider: Option<String> = match tx.query_row(
        "DELETE FROM cloud_accounts WHERE id = ?1 RETURNING provider",
        params![id],
        |row| row.get(0),
    ) {
        Ok(provider) => Some(provider),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(err) => return Err(CloudError::Storage(err.to_string())),
    };
    tx.commit()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    if let Err(err) = ops_core::keychain::delete_api_key(&secret_key) {
        log::warn!(
            "[cloud-store] 账号 {} 数据库记录已删除，但清理本地 Keychain 密钥失败: {}",
            id,
            err
        );
        return Err(if ops_core::keychain::is_locked_error_message(&err) {
            CloudError::VaultLocked
        } else {
            CloudError::Storage(format!(
                "账号已从数据库删除，但清理本地 Keychain 密钥失败: {}",
                err
            ))
        });
    }
    if let Some(provider) = deleted_provider
        .as_deref()
        .and_then(|s| ProviderKind::parse(s).ok())
    {
        clear_provider_caches(provider);
    }
    Ok(())
}

/// 更新账号最近一次同步时间与错误信息。
pub fn update_account_sync_status(
    db: &Database,
    id: &str,
    last_sync_at: &str,
    last_sync_error: Option<&str>,
) -> Result<(), CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    conn.execute(
        "UPDATE cloud_accounts
         SET last_sync_at = ?1, last_sync_error = ?2, updated_at = datetime('now','localtime')
         WHERE id = ?3",
        params![last_sync_at, last_sync_error, id],
    )
    .map_err(|e| CloudError::Storage(e.to_string()))?;
    Ok(())
}

#[derive(Debug, Deserialize)]
struct LegacyCloudProvider {
    provider: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    access_key_id: String,
    #[serde(default)]
    access_key_secret: String,
    #[serde(default)]
    regions: Vec<String>,
}

/// 从旧版 `settings.cloud_providers` 幂等迁移云账号及 Keychain 密钥到 `cloud_accounts`。
///
/// - 若本地加密 Vault 未解锁，直接返回 `Ok(0)` 跳过迁移，等待后续解锁后执行；
/// - 迁移成功后将清理 `settings` 旧行与旧 Keychain `cloud_provider:{provider}`。
pub fn migrate_legacy_cloud_providers(db: &Database) -> Result<usize, CloudError> {
    migrate_legacy_cloud_providers_with_vault(db, ops_core::keychain::is_local_vault_unlocked())
}

pub(crate) fn migrate_legacy_cloud_providers_with_vault(
    db: &Database,
    vault_unlocked: bool,
) -> Result<usize, CloudError> {
    if !vault_unlocked {
        return Ok(0);
    }

    let mut conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    let raw_json: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'cloud_providers'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    let Some(raw_json) = raw_json else {
        return Ok(0);
    };

    let legacy_list: Vec<LegacyCloudProvider> = match serde_json::from_str(&raw_json) {
        Ok(list) => list,
        Err(err) => {
            log::warn!("旧版 settings.cloud_providers 解析失败，跳过迁移: {}", err);
            return Ok(0);
        }
    };

    if legacy_list.is_empty() {
        conn.execute("DELETE FROM settings WHERE key = 'cloud_providers'", [])
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        return Ok(0);
    }

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    let mut migrated = 0usize;
    let mut legacy_keys_to_cleanup = Vec::new();
    let mut newly_stored_keys = SecretRollbackGuard::default();

    for item in &legacy_list {
        let Ok(provider) = ProviderKind::parse(&item.provider) else {
            log::warn!("跳过未知旧版云平台配置: {}", item.provider);
            continue;
        };
        let legacy_key = legacy_cloud_provider_secret_key(provider.as_str());
        legacy_keys_to_cleanup.push(legacy_key.clone());

        let resolved_secret = if !item.access_key_secret.trim().is_empty()
            && item.access_key_secret.trim() != SECRET_PLACEHOLDER
        {
            Some(item.access_key_secret.trim().to_string())
        } else {
            match ops_core::keychain::get_api_key(&legacy_key) {
                Ok(s) if !s.trim().is_empty() => Some(s),
                Ok(_) | Err(SecretError::Missing) => None,
                Err(SecretError::Locked) => return Err(CloudError::VaultLocked),
                Err(SecretError::Backend(msg)) => return Err(CloudError::Storage(msg)),
            }
        };

        let ak = item.access_key_id.trim();
        let existing_id: Option<String> = tx
            .query_row(
                "SELECT id FROM cloud_accounts WHERE provider = ?1 AND access_key_id = ?2 LIMIT 1",
                params![provider.as_str(), ak],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| CloudError::Storage(e.to_string()))?;

        if let Some(id) = existing_id {
            // 账号已存在时保证密钥也在新版键中，确保幂等
            let new_key = cloud_account_secret_key(&id);
            if ops_core::keychain::get_api_key(&new_key).is_err() {
                if let Some(ref secret) = resolved_secret {
                    ops_core::keychain::store_api_key(&new_key, secret)
                        .map_err(CloudError::Storage)?;
                    newly_stored_keys.push(new_key);
                }
            }
            continue;
        }

        let new_id = uuid::Uuid::new_v4().to_string();
        if let Some(ref secret) = resolved_secret {
            let new_key = cloud_account_secret_key(&new_id);
            ops_core::keychain::store_api_key(&new_key, secret).map_err(CloudError::Storage)?;
            newly_stored_keys.push(new_key);
        }

        let clean_regions: Vec<String> = item
            .regions
            .iter()
            .map(|r| r.trim().to_string())
            .filter(|r| validate_cloud_region(r).is_ok())
            .collect();
        let regions_json = serde_json::to_string(&clean_regions).unwrap_or_else(|_| "[]".into());
        let display_name = if item.name.trim().is_empty() {
            provider.as_str().to_string()
        } else {
            item.name.trim().to_string()
        };

        tx.execute(
            "INSERT INTO cloud_accounts (id, provider, name, access_key_id, extra, regions, env, read_only, enabled, auto_sync_minutes)
             VALUES (?1, ?2, ?3, ?4, '{}', ?5, '', 0, 1, 0)",
            params![new_id, provider.as_str(), display_name, ak, regions_json],
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;

        migrated += 1;
    }

    tx.execute("DELETE FROM settings WHERE key = 'cloud_providers'", [])
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    tx.commit()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    newly_stored_keys.commit();

    for old_key in legacy_keys_to_cleanup {
        let _ = ops_core::keychain::delete_api_key(&old_key);
    }

    Ok(migrated)
}

/// 迁移事务失败时自动回滚本轮新写入 Keychain 密钥的 RAII 守卫。
#[derive(Default)]
struct SecretRollbackGuard(Vec<String>);

impl SecretRollbackGuard {
    fn push(&mut self, key: String) {
        self.0.push(key);
    }

    fn commit(mut self) {
        self.0.clear();
    }
}

impl Drop for SecretRollbackGuard {
    fn drop(&mut self) {
        for key in &self.0 {
            let _ = ops_core::keychain::delete_api_key(key);
        }
    }
}

/// 校验主机 IP 是否为合法的非保留 IPv4/IPv6 地址。
///
/// 拒绝 `0.0.0.0`/`::`、回环、链路本地（`169.254.0.0/16` / `fe80::/10`）、多播与广播地址。
pub fn is_valid_host_ip(raw: &str) -> Option<std::net::IpAddr> {
    use std::net::IpAddr;
    let ip: IpAddr = raw.trim().parse().ok()?;
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return None;
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_link_local() || v4.is_broadcast() {
                return None;
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_unicast_link_local() {
                return None;
            }
        }
    }
    Some(ip)
}

/// 判断合法主机 IP 是否为公网可路由地址（用于防止 `follow_ip` 公网 IP 被私网退化覆写）。
fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_unspecified()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && !v4.is_documentation()
        }
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !v6.is_unicast_link_local()
                && !v6.is_unique_local()
        }
    }
}

/// 写入或更新同步到的云实例缓存，标记 `synced_regions` 内消失的实例为 `gone = 1`，
/// 并对开启 `follow_ip = 1` 的关联主机自动同步更新 `hosts.ip`。
///
/// 返回 `(marked_gone_count, updated_host_ips_count)`。
pub fn upsert_instances_and_reconcile(
    db: &Database,
    account_id: &str,
    synced_regions: &[String],
    instances: &[CloudInstance],
) -> Result<(usize, usize), CloudError> {
    upsert_instances_and_reconcile_with_skips(db, account_id, synced_regions, instances, &[])
}

/// 与 [`upsert_instances_and_reconcile`] 相同，但跳过 `skipped_kinds` 所列 `(region, kind)` 的 `gone` 标记
/// （用于 SWAS / Lighthouse 403 降级跳过时避免误标既有实例失联）。
pub fn upsert_instances_and_reconcile_with_skips(
    db: &Database,
    account_id: &str,
    synced_regions: &[String],
    instances: &[CloudInstance],
    skipped_kinds: &[(String, InstanceKind)],
) -> Result<(usize, usize), CloudError> {
    let skipped_set: HashSet<(&str, InstanceKind)> = skipped_kinds
        .iter()
        .map(|(r, k)| (r.as_str(), *k))
        .collect();
    let mut conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    let mut seen_by_region: HashMap<&str, HashSet<&str>> = HashMap::new();
    for region in synced_regions {
        seen_by_region.entry(region.as_str()).or_default();
    }

    {
        let mut upsert_stmt = tx
            .prepare(
                "INSERT INTO cloud_instances (
                    account_id, region, instance_id, kind, name, public_ip, private_ip,
                    os, status, instance_type, zone, charge_type, expire_at, tags, gone, synced_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 0, ?15)
                ON CONFLICT(account_id, region, instance_id) DO UPDATE SET
                    kind = excluded.kind,
                    name = excluded.name,
                    public_ip = excluded.public_ip,
                    private_ip = excluded.private_ip,
                    os = excluded.os,
                    status = excluded.status,
                    instance_type = excluded.instance_type,
                    zone = excluded.zone,
                    charge_type = excluded.charge_type,
                    expire_at = excluded.expire_at,
                    tags = excluded.tags,
                    gone = 0,
                    synced_at = excluded.synced_at",
            )
            .map_err(|e| CloudError::Storage(e.to_string()))?;

        for inst in instances {
            let tags_json = serde_json::to_string(&inst.tags).unwrap_or_else(|_| "{}".to_string());
            upsert_stmt
                .execute(params![
                    account_id,
                    inst.region,
                    inst.instance_id,
                    inst.kind.as_str(),
                    inst.name,
                    inst.public_ip,
                    inst.private_ip,
                    inst.os,
                    inst.status,
                    inst.instance_type,
                    inst.zone,
                    inst.charge_type,
                    inst.expire_at,
                    tags_json,
                    inst.synced_at,
                ])
                .map_err(|e| CloudError::Storage(e.to_string()))?;

            seen_by_region
                .entry(inst.region.as_str())
                .or_default()
                .insert(inst.instance_id.as_str());
        }
    }

    // 对本次成功同步的每一个区域，将其中未再出现且未被降级跳过的实例标记为 gone = 1
    let mut marked_gone = 0usize;
    {
        let mut select_existing_stmt = tx
            .prepare(
                "SELECT instance_id, kind FROM cloud_instances
                 WHERE account_id = ?1 AND region = ?2 AND gone = 0",
            )
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let mut mark_gone_stmt = tx
            .prepare(
                "UPDATE cloud_instances SET gone = 1
                 WHERE account_id = ?1 AND region = ?2 AND instance_id = ?3 AND gone = 0",
            )
            .map_err(|e| CloudError::Storage(e.to_string()))?;

        for (region, active_ids) in &seen_by_region {
            let existing_rows: Vec<(String, String)> = select_existing_stmt
                .query_map(params![account_id, *region], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| CloudError::Storage(e.to_string()))?
                .collect::<Result<Vec<(String, String)>, _>>()
                .map_err(|e| CloudError::Storage(e.to_string()))?;

            for (existing_id, kind_str) in existing_rows {
                if !active_ids.contains(existing_id.as_str()) {
                    let kind = InstanceKind::parse(&kind_str).unwrap_or(InstanceKind::Vm);
                    if skipped_set.contains(&(*region, kind)) {
                        continue;
                    }
                    let updated = mark_gone_stmt
                        .execute(params![account_id, *region, existing_id])
                        .map_err(|e| CloudError::Storage(e.to_string()))?;
                    marked_gone += updated;
                }
            }
        }
    }

    // 对开启 follow_ip = 1 的主机关联，若对应本次同步区域内的活跃实例有效 IP 发生变更则同步更新 hosts.ip
    let links_to_check: Vec<(String, String, String, String, String, bool, String)> = {
        let mut stmt = tx
            .prepare(
                "SELECT l.host_id, h.ip, ci.public_ip, ci.private_ip, ci.gone, l.prefer_private_ip, l.region
                 FROM cloud_host_links l
                 JOIN hosts h ON h.id = l.host_id
                 JOIN cloud_instances ci
                   ON ci.account_id = l.account_id
                  AND ci.region = l.region
                  AND ci.instance_id = l.instance_id
                 WHERE l.account_id = ?1 AND l.follow_ip = 1",
            )
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![account_id], |r| {
                let gone_int: i64 = r.get(4)?;
                let prefer_priv_int: i64 = r.get(5)?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    if gone_int != 0 {
                        "1".to_string()
                    } else {
                        "0".to_string()
                    },
                    prefer_priv_int != 0,
                    r.get::<_, String>(6)?,
                ))
            })
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        rows
    };

    // 预加载当前所有主机 IP 占用集合，防止 follow_ip 更新造成 IP 冲突
    let mut host_ip_owners: HashMap<String, String> = {
        let mut stmt = tx
            .prepare("SELECT id, ip FROM hosts")
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        rows.into_iter()
            .map(|(id, ip)| (ip.trim().to_string(), id))
            .collect()
    };

    let mut updated_host_ips = 0usize;
    {
        let mut update_host_ip_stmt = tx
            .prepare(
                "UPDATE hosts SET ip = ?1, updated_at = datetime('now','localtime') WHERE id = ?2",
            )
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        for (host_id, host_ip, public_ip, private_ip, gone_flag, prefer_private, link_region) in
            links_to_check
        {
            if gone_flag == "1" || !seen_by_region.contains_key(link_region.as_str()) {
                continue;
            }
            let valid_pub = is_valid_host_ip(&public_ip);
            let valid_priv = is_valid_host_ip(&private_ip);
            let current_ip_str = host_ip.trim();
            let current_is_public = is_valid_host_ip(current_ip_str).is_some_and(is_public_ip);

            let effective_ip = if prefer_private {
                valid_priv.or(valid_pub)
            } else if valid_pub.is_some() {
                valid_pub
            } else if current_is_public {
                // 偏好公网且本地当前为公网 IP 时，禁止退化覆写为私网 IP
                if valid_priv.is_some() {
                    log::warn!(
                        "[cloud-follow-ip] 跳过主机 {} 公网 IP 退化覆写（本地当前={}, 同步仅剩私网={}）",
                        host_id,
                        current_ip_str,
                        private_ip.trim()
                    );
                }
                None
            } else {
                valid_priv
            };

            let Some(next_ip_addr) = effective_ip else {
                continue;
            };
            let next_ip = next_ip_addr.to_string();
            if next_ip == current_ip_str {
                continue;
            }
            if let Some(owner_id) = host_ip_owners.get(&next_ip) {
                if owner_id != &host_id {
                    log::warn!(
                        "[cloud-follow-ip] 跳过主机 {} IP 更新，目标 IP {} 已被主机 {} 占用",
                        host_id,
                        next_ip,
                        owner_id
                    );
                    continue;
                }
            }
            update_host_ip_stmt
                .execute(params![next_ip, host_id])
                .map_err(|e| CloudError::Storage(e.to_string()))?;
            if host_ip_owners
                .get(current_ip_str)
                .is_some_and(|id| id == &host_id)
            {
                host_ip_owners.remove(current_ip_str);
            }
            host_ip_owners.insert(next_ip, host_id);
            updated_host_ips += 1;
        }
    }

    tx.commit()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    Ok((marked_gone, updated_host_ips))
}

const CLOUD_INSTANCE_SELECT_FROM: &str = "SELECT
    ci.account_id,
    ca.provider,
    ca.name,
    ca.env,
    ci.region,
    ci.instance_id,
    ci.kind,
    ci.name,
    ci.public_ip,
    ci.private_ip,
    ci.os,
    ci.status,
    ci.instance_type,
    ci.zone,
    ci.charge_type,
    ci.expire_at,
    ci.tags,
    ci.gone,
    ci.synced_at,
    (
        SELECT l.host_id
        FROM cloud_host_links l
        WHERE l.account_id = ci.account_id
          AND l.region = ci.region
          AND l.instance_id = ci.instance_id
        LIMIT 1
    ) AS linked_host_id
 FROM cloud_instances ci
 JOIN cloud_accounts ca ON ca.id = ci.account_id";

fn map_cloud_instance_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudInstance> {
    let provider_str: String = row.get(1)?;
    let kind_str: String = row.get(6)?;
    let tags_raw: String = row
        .get::<_, Option<String>>(16)?
        .unwrap_or_else(|| "{}".into());
    let tags: BTreeMap<String, String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    Ok(CloudInstance {
        account_id: row.get(0)?,
        provider: ProviderKind::parse(&provider_str).unwrap_or(ProviderKind::Aliyun),
        account_name: row.get(2)?,
        env: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        region: row.get(4)?,
        instance_id: row.get(5)?,
        kind: InstanceKind::parse(&kind_str).unwrap_or(InstanceKind::Vm),
        name: row.get(7)?,
        public_ip: row.get(8)?,
        private_ip: row.get(9)?,
        os: row.get(10)?,
        status: row.get(11)?,
        instance_type: row.get(12)?,
        zone: row.get(13)?,
        charge_type: row.get(14)?,
        expire_at: row.get(15)?,
        tags,
        gone: row.get::<_, i64>(17)? != 0,
        synced_at: row.get(18)?,
        linked_host_id: row.get(19)?,
    })
}

/// 按筛选条件查询缓存中的云实例列表（关联账号元数据与已纳管 `linked_host_id`）。
pub fn list_cached_instances(
    db: &Database,
    filter: &InstanceFilter,
) -> Result<Vec<CloudInstance>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let mut sql = format!("{} WHERE 1 = 1", CLOUD_INSTANCE_SELECT_FROM);

    let mut bind_values: Vec<String> = Vec::new();
    if let Some(ref account_id) = filter.account_id {
        bind_values.push(account_id.clone());
        sql.push_str(&format!(" AND ci.account_id = ?{}", bind_values.len()));
    }
    if let Some(provider) = filter.provider {
        bind_values.push(provider.as_str().to_string());
        sql.push_str(&format!(" AND ca.provider = ?{}", bind_values.len()));
    }
    if let Some(ref region) = filter.region {
        bind_values.push(region.clone());
        sql.push_str(&format!(" AND ci.region = ?{}", bind_values.len()));
    }
    if let Some(kind) = filter.kind {
        bind_values.push(kind.as_str().to_string());
        sql.push_str(&format!(" AND ci.kind = ?{}", bind_values.len()));
    }
    if let Some(ref env) = filter.env {
        bind_values.push(env.clone());
        sql.push_str(&format!(" AND ca.env = ?{}", bind_values.len()));
    }
    if let Some(ref status) = filter.status {
        bind_values.push(status.to_ascii_lowercase());
        sql.push_str(&format!(" AND LOWER(ci.status) = ?{}", bind_values.len()));
    }
    if !filter.include_gone {
        sql.push_str(" AND ci.gone = 0");
    }
    if filter.only_unlinked {
        sql.push_str(
            " AND NOT EXISTS (
                SELECT 1 FROM cloud_host_links l
                WHERE l.account_id = ci.account_id
                  AND l.region = ci.region
                  AND l.instance_id = ci.instance_id
            )",
        );
    }

    sql.push_str(
        " ORDER BY ci.gone ASC, ca.provider ASC, ca.name ASC, ci.region ASC, ci.name ASC, ci.instance_id ASC",
    );

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(bind_values.iter()),
            map_cloud_instance_row,
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    if let Some(ref search) = filter.search {
        let needle = search.trim().to_ascii_lowercase();
        if !needle.is_empty() {
            return Ok(rows
                .into_iter()
                .filter(|inst| {
                    inst.name.to_ascii_lowercase().contains(&needle)
                        || inst.instance_id.to_ascii_lowercase().contains(&needle)
                        || inst.public_ip.to_ascii_lowercase().contains(&needle)
                        || inst.private_ip.to_ascii_lowercase().contains(&needle)
                        || inst.account_name.to_ascii_lowercase().contains(&needle)
                        || inst.region.to_ascii_lowercase().contains(&needle)
                })
                .collect());
        }
    }

    Ok(rows)
}

/// 将选中的云实例纳管为本地主机并建立 `cloud_host_links` 关联。
pub fn enroll_instances(
    db: &Database,
    instances: &[CloudInstance],
    opts: &EnrollOptions,
) -> Result<EnrollReport, CloudError> {
    let mut conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    let mut existing_ips: HashSet<String> = {
        let mut stmt = tx
            .prepare("SELECT ip FROM hosts")
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let ips = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .filter_map(|r| r.ok())
            .collect();
        ips
    };

    let mut existing_links: HashSet<(String, String, String)> = {
        let mut stmt = tx
            .prepare("SELECT account_id, region, instance_id FROM cloud_host_links")
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let links = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .filter_map(|r| r.ok())
            .collect();
        links
    };

    // 预加载现有分组以支持 ByAccount / ByAccountRegion 幂等建组
    let mut group_map: HashMap<(Option<String>, String), String> = {
        let mut stmt = tx
            .prepare("SELECT id, name, parent_id FROM host_groups")
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let items = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .filter_map(|r| r.ok())
            .map(|(id, name, parent)| ((parent, name), id))
            .collect();
        items
    };

    let mut max_sort_order: i32 = tx
        .query_row(
            "SELECT COALESCE(MAX(sort_order), 0) FROM host_groups",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let custom_ssh_port = match opts.ssh_port {
        Some(p) if (1..=65535).contains(&p) => Some(p),
        Some(bad) => {
            return Err(CloudError::Unsupported(format!(
                "无效的 SSH 端口 {}（必须在 1..=65535 之间）",
                bad
            )));
        }
        None => None,
    };
    let custom_ssh_username = opts
        .ssh_username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut report = EnrollReport::default();
    let auth_type = opts
        .default_auth_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("password")
        .to_string();

    for inst in instances {
        let link_key = (
            inst.account_id.clone(),
            inst.region.clone(),
            inst.instance_id.clone(),
        );
        if existing_links.contains(&link_key) {
            report.skipped_existing_link += 1;
            continue;
        }

        let Some(ip_addr) = inst
            .effective_ip(opts.prefer_private_ip)
            .and_then(is_valid_host_ip)
        else {
            report.skipped_no_ip += 1;
            continue;
        };
        let ip = ip_addr.to_string();

        if existing_ips.contains(&ip) {
            report.skipped_duplicate_ip += 1;
            continue;
        }

        let group_id = resolve_group_id_for_instance(
            &tx,
            inst,
            &opts.group_strategy,
            &mut group_map,
            &mut max_sort_order,
            &mut report.created_groups,
        )?;

        let is_windows = inst.os.to_ascii_lowercase().contains("windows");
        let (os, port, username) = if is_windows {
            ("windows", 3389, "Administrator")
        } else {
            (
                "linux",
                custom_ssh_port.unwrap_or(22),
                custom_ssh_username.as_deref().unwrap_or("root"),
            )
        };

        let host_name = if inst.name.trim().is_empty() {
            format!("{}-{}", inst.region, inst.instance_id)
        } else {
            inst.name.trim().to_string()
        };

        let mut tags_vec: Vec<String> = Vec::new();
        for tag in [inst.provider.as_str(), inst.region.as_str()]
            .into_iter()
            .chain(opts.extra_tags.iter().map(String::as_str))
        {
            let t = tag.trim();
            if !t.is_empty() && !tags_vec.iter().any(|x| x == t) {
                tags_vec.push(t.to_string());
            }
        }
        let tags_json = serde_json::to_string(&tags_vec).unwrap_or_else(|_| "[]".to_string());
        let remark = format!(
            "{} {} {}",
            inst.region, inst.instance_type, inst.instance_id
        )
        .trim()
        .to_string();

        let host_id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO hosts (id, name, ip, port, auth_type, username, password, private_key, os, tags, group_id, remark)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7, ?8, ?9, ?10)",
            params![
                host_id,
                host_name,
                ip,
                port,
                auth_type,
                username,
                os,
                tags_json,
                group_id,
                remark,
            ],
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;

        tx.execute(
            "INSERT INTO cloud_host_links (host_id, account_id, region, instance_id, follow_ip, prefer_private_ip)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                host_id,
                inst.account_id,
                inst.region,
                inst.instance_id,
                if opts.follow_ip { 1 } else { 0 },
                if opts.prefer_private_ip { 1 } else { 0 },
            ],
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;

        existing_ips.insert(ip);
        existing_links.insert(link_key);
        report.created_host_ids.push(host_id);
        report.created_count += 1;
    }

    tx.commit()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    Ok(report)
}

fn ensure_group(
    tx: &rusqlite::Transaction<'_>,
    parent_id: Option<String>,
    name: &str,
    group_map: &mut HashMap<(Option<String>, String), String>,
    max_sort_order: &mut i32,
    created_groups: &mut Vec<String>,
) -> Result<String, CloudError> {
    let key = (parent_id.clone(), name.to_string());
    if let Some(id) = group_map.get(&key) {
        return Ok(id.clone());
    }
    let id = uuid::Uuid::new_v4().to_string();
    *max_sort_order += 1;
    tx.execute(
        "INSERT INTO host_groups (id, name, parent_id, sort_order) VALUES (?1, ?2, ?3, ?4)",
        params![id, name, parent_id, *max_sort_order],
    )
    .map_err(|e| CloudError::Storage(e.to_string()))?;
    group_map.insert(key, id.clone());
    created_groups.push(id.clone());
    Ok(id)
}

fn resolve_group_id_for_instance(
    tx: &rusqlite::Transaction<'_>,
    inst: &CloudInstance,
    strategy: &GroupStrategy,
    group_map: &mut HashMap<(Option<String>, String), String>,
    max_sort_order: &mut i32,
    created_groups: &mut Vec<String>,
) -> Result<Option<String>, CloudError> {
    match strategy {
        GroupStrategy::Existing(gid) => Ok(gid.clone()),
        GroupStrategy::ByAccount => {
            let acc_group_name = if inst.account_name.trim().is_empty() {
                format!("{}-{}", inst.provider.as_str(), inst.account_id)
            } else {
                inst.account_name.trim().to_string()
            };
            let id = ensure_group(
                tx,
                None,
                &acc_group_name,
                group_map,
                max_sort_order,
                created_groups,
            )?;
            Ok(Some(id))
        }
        GroupStrategy::ByAccountRegion => {
            let acc_group_name = if inst.account_name.trim().is_empty() {
                format!("{}-{}", inst.provider.as_str(), inst.account_id)
            } else {
                inst.account_name.trim().to_string()
            };
            let parent_id = ensure_group(
                tx,
                None,
                &acc_group_name,
                group_map,
                max_sort_order,
                created_groups,
            )?;
            let region_id = ensure_group(
                tx,
                Some(parent_id),
                inst.region.trim(),
                group_map,
                max_sort_order,
                created_groups,
            )?;
            Ok(Some(region_id))
        }
    }
}

/// 写入一条脱敏后的云操作审计日志到 `cloud_operations` 表。
pub fn record_operation(
    db: &Database,
    op: NewCloudOperation,
) -> Result<CloudOperation, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let id = uuid::Uuid::new_v4().to_string();
    let params_raw = serde_json::to_string(&op.params).unwrap_or_else(|_| "{}".to_string());
    let params_clean = redact_secrets(&params_raw, &[]);
    let error_clean = redact_secrets(&op.error, &[]);

    conn.execute(
        "INSERT INTO cloud_operations (id, account_id, region, resource_id, action, params, status, request_id, error, source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            op.account_id,
            op.region,
            op.resource_id,
            op.action,
            params_clean,
            op.status,
            op.request_id,
            error_clean,
            op.source,
        ],
    )
    .map_err(|e| CloudError::Storage(e.to_string()))?;

    conn.query_row(
        "SELECT id, account_id, region, resource_id, action, params, status, request_id, error, source, created_at
         FROM cloud_operations WHERE id = ?1",
        params![id],
        map_operation_row,
    )
    .map_err(|e| CloudError::Storage(e.to_string()))
}

fn map_operation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudOperation> {
    let params_raw: String = row
        .get::<_, Option<String>>(5)?
        .unwrap_or_else(|| "{}".into());
    let params = serde_json::from_str(&params_raw)
        .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));
    Ok(CloudOperation {
        id: row.get(0)?,
        account_id: row.get(1)?,
        region: row.get(2)?,
        resource_id: row.get(3)?,
        action: row.get(4)?,
        params,
        status: row.get(6)?,
        request_id: row.get(7)?,
        error: row.get(8)?,
        source: row.get(9)?,
        created_at: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
    })
}

/// 查询云操作审计日志（按时间倒序，支持按账号过滤）。
pub fn list_operations(
    db: &Database,
    account_id: Option<&str>,
    limit: usize,
) -> Result<Vec<CloudOperation>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let clamped_limit = limit.clamp(1, 500) as i64;
    if let Some(aid) = account_id.filter(|s| !s.trim().is_empty()) {
        let mut stmt = conn
            .prepare(
                "SELECT id, account_id, region, resource_id, action, params, status, request_id, error, source, created_at
                 FROM cloud_operations
                 WHERE account_id = ?1
                 ORDER BY created_at DESC, rowid DESC
                 LIMIT ?2",
            )
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![aid, clamped_limit], map_operation_row)
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        Ok(rows)
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT id, account_id, region, resource_id, action, params, status, request_id, error, source, created_at
                 FROM cloud_operations
                 ORDER BY created_at DESC, rowid DESC
                 LIMIT ?1",
            )
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![clamped_limit], map_operation_row)
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        Ok(rows)
    }
}

const TEMP_RULE_SELECT_COLUMNS: &str = "id, account_id, region, instance_id, security_group_id, direction, protocol, port_range, cidr, description, expires_at, revoked, revoked_at, created_at";

fn map_temp_rule_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TempSecurityRule> {
    Ok(TempSecurityRule {
        id: row.get(0)?,
        account_id: row.get(1)?,
        region: row.get(2)?,
        instance_id: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        security_group_id: row.get(4)?,
        direction: row
            .get::<_, Option<String>>(5)?
            .unwrap_or_else(|| "ingress".into()),
        protocol: row
            .get::<_, Option<String>>(6)?
            .unwrap_or_else(|| "tcp".into()),
        port_range: row.get(7)?,
        cidr: row.get(8)?,
        description: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
        expires_at: row.get(10)?,
        revoked: row.get::<_, i64>(11)? != 0,
        revoked_at: row.get(12)?,
        created_at: row.get::<_, Option<String>>(13)?.unwrap_or_default(),
    })
}

/// 写入一条临时安全组放行规则到 `cloud_temp_rules` 表。
pub fn insert_temp_rule(
    db: &Database,
    rule: &TempSecurityRule,
) -> Result<TempSecurityRule, CloudError> {
    insert_temp_rule_with_remote_id(db, rule, "")
}

/// 在单条 SQLite `INSERT` 语句内原子写入临时安全组放行规则及其云端 `remote_rule_id`。
pub(crate) fn insert_temp_rule_with_remote_id(
    db: &Database,
    rule: &TempSecurityRule,
    remote_rule_id: &str,
) -> Result<TempSecurityRule, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let id = if rule.id.trim().is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        rule.id.trim().to_string()
    };
    let direction = if rule.direction.trim().is_empty() {
        "ingress"
    } else {
        rule.direction.trim()
    };
    let protocol = if rule.protocol.trim().is_empty() {
        "tcp"
    } else {
        rule.protocol.trim()
    };
    let clean_remote_id = remote_rule_id.trim();

    if rule.created_at.trim().is_empty() {
        conn.execute(
            "INSERT INTO cloud_temp_rules (
                id, account_id, region, instance_id, security_group_id,
                direction, protocol, port_range, cidr, description,
                expires_at, revoked, revoked_at, remote_rule_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                id,
                rule.account_id,
                rule.region,
                rule.instance_id,
                rule.security_group_id,
                direction,
                protocol,
                rule.port_range,
                rule.cidr,
                rule.description,
                rule.expires_at,
                if rule.revoked { 1 } else { 0 },
                rule.revoked_at,
                clean_remote_id,
            ],
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    } else {
        conn.execute(
            "INSERT INTO cloud_temp_rules (
                id, account_id, region, instance_id, security_group_id,
                direction, protocol, port_range, cidr, description,
                expires_at, revoked, revoked_at, created_at, remote_rule_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                id,
                rule.account_id,
                rule.region,
                rule.instance_id,
                rule.security_group_id,
                direction,
                protocol,
                rule.port_range,
                rule.cidr,
                rule.description,
                rule.expires_at,
                if rule.revoked { 1 } else { 0 },
                rule.revoked_at,
                rule.created_at,
                clean_remote_id,
            ],
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    }

    drop(conn);
    get_temp_rule(db, &id)?
        .ok_or_else(|| CloudError::Storage(format!("写入临时放行规则 {} 后读取失败", id)))
}

/// 根据 ID 查询单条临时安全组放行规则。
pub fn get_temp_rule(db: &Database, rule_id: &str) -> Result<Option<TempSecurityRule>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let sql = format!(
        "SELECT {} FROM cloud_temp_rules WHERE id = ?1",
        TEMP_RULE_SELECT_COLUMNS
    );
    conn.query_row(&sql, params![rule_id], map_temp_rule_row)
        .optional()
        .map_err(|e| CloudError::Storage(e.to_string()))
}

/// 列出临时安全组放行规则；`active_only = true` 仅返回未撤销规则。
pub fn list_temp_rules(
    db: &Database,
    active_only: bool,
) -> Result<Vec<TempSecurityRule>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let sql = if active_only {
        format!(
            "SELECT {} FROM cloud_temp_rules WHERE revoked = 0 ORDER BY created_at DESC, rowid DESC",
            TEMP_RULE_SELECT_COLUMNS
        )
    } else {
        format!(
            "SELECT {} FROM cloud_temp_rules ORDER BY created_at DESC, rowid DESC",
            TEMP_RULE_SELECT_COLUMNS
        )
    };
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map([], map_temp_rule_row)
        .map_err(|e| CloudError::Storage(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    Ok(rows)
}

/// 将指定临时安全组放行规则标记为已撤销，并记录 UTC 撤销时间。
pub fn mark_temp_rule_revoked(db: &Database, rule_id: &str) -> Result<(), CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let revoked_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let changed = conn
        .execute(
            "UPDATE cloud_temp_rules
             SET revoked = 1,
                 revoked_at = COALESCE(revoked_at, ?2),
                 next_retry_at = NULL,
                 revoke_last_error = ''
             WHERE id = ?1",
            params![rule_id, revoked_at],
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    if changed == 0 {
        return Err(CloudError::Storage(format!(
            "未找到临时放行规则 {}",
            rule_id
        )));
    }
    Ok(())
}

/// 读取临时安全组放行规则对应的云端真实规则 ID（未持久化时返回空串）。
pub(crate) fn get_temp_rule_remote_id(db: &Database, rule_id: &str) -> Result<String, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let id: Option<String> = conn
        .query_row(
            "SELECT remote_rule_id FROM cloud_temp_rules WHERE id = ?1",
            params![rule_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    Ok(id.unwrap_or_default().trim().to_string())
}

/// 判定到期临时规则撤销失败的终态策略：`(是否直接标为已撤销, 是否暂停自动重试)`。
fn classify_temp_rule_revoke_error(err: &CloudError) -> (bool, bool) {
    match err {
        CloudError::ReadOnlyBlocked(_) => (false, true),
        CloudError::Api { code, message, .. } => {
            let code_l = code.to_ascii_lowercase();
            let msg_l = message.to_ascii_lowercase();
            let not_found = matches!(
                code_l.as_str(),
                "firewallnotfound"
                    | "rulenotfound"
                    | "securitygrouprulenotfound"
                    | "resourcenotfound"
                    | "notfound"
                    | "http_404"
                    | "invalidgroup.notfound"
                    | "invalidsecuritygroup.notfound"
                    | "invalidsecuritygroupid.notfound"
            ) || msg_l.contains("not found")
                || msg_l.contains("does not exist")
                || message.contains("未找到")
                || message.contains("不存在");
            (not_found, not_found)
        }
        _ => (false, false),
    }
}

/// 记录到期临时安全组规则的撤销失败状态并计算下次指数退避时间（`1m -> 5m -> 15m -> 1h`），
/// 对只读拦截或规则已不存在等永久错误终止 60s 高频重试以保护审计表与云 API 配额。
pub(crate) fn record_temp_rule_revoke_failure_at(
    db: &Database,
    rule_id: &str,
    err: &CloudError,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> Result<(), CloudError> {
    let (mark_revoked, pause_retry) = classify_temp_rule_revoke_error(err);
    let clean_err = crate::http::truncate_utf8_chars(&redact_secrets(&err.to_string(), &[]), 320);
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    if mark_revoked {
        let now_str = now_utc.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        conn.execute(
            "UPDATE cloud_temp_rules
             SET revoked = 1,
                 revoked_at = COALESCE(revoked_at, ?2),
                 revoke_attempts = revoke_attempts + 1,
                 next_retry_at = NULL,
                 revoke_last_error = ?3
             WHERE id = ?1",
            params![rule_id, now_str, clean_err],
        )
        .map_err(|e| CloudError::Storage(e.to_string()))?;
        return Ok(());
    }

    let attempts: i64 = conn
        .query_row(
            "SELECT revoke_attempts FROM cloud_temp_rules WHERE id = ?1",
            params![rule_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| CloudError::Storage(e.to_string()))?
        .unwrap_or(0);
    let next_attempt = attempts.saturating_add(1);
    let next_retry_at = if pause_retry {
        PAUSED_RETRY_AT.to_string()
    } else {
        let backoff_secs = match next_attempt {
            1 => 60,
            2 => 300,
            3 => 900,
            _ => 3600,
        };
        (now_utc + chrono::TimeDelta::seconds(backoff_secs))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    conn.execute(
        "UPDATE cloud_temp_rules
         SET revoke_attempts = ?2,
             next_retry_at = ?3,
             revoke_last_error = ?4
         WHERE id = ?1",
        params![rule_id, next_attempt, next_retry_at, clean_err],
    )
    .map_err(|e| CloudError::Storage(e.to_string()))?;
    Ok(())
}

/// 查询所有未撤销且已到期（并已过退避等待窗）的临时安全组放行规则。
pub fn list_due_temp_rules(db: &Database) -> Result<Vec<TempSecurityRule>, CloudError> {
    list_due_temp_rules_at(db, chrono::Utc::now())
}

pub(crate) fn list_due_temp_rules_at(
    db: &Database,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<TempSecurityRule>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let sql = format!(
        "SELECT {}, next_retry_at FROM cloud_temp_rules WHERE revoked = 0 ORDER BY created_at DESC, rowid DESC",
        TEMP_RULE_SELECT_COLUMNS
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map([], |row| {
            let rule = map_temp_rule_row(row)?;
            let next_retry_at: Option<String> = row.get(14)?;
            Ok((rule, next_retry_at))
        })
        .map_err(|e| CloudError::Storage(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    Ok(rows
        .into_iter()
        .filter(|(rule, next_retry_at)| {
            let exp = rule.expires_at.trim();
            if exp.is_empty() || !parse_cloud_datetime_utc(exp).is_some_and(|dt| dt <= now_utc) {
                return false;
            }
            if let Some(retry_str) = next_retry_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if parse_cloud_datetime_utc(retry_str).is_some_and(|retry_dt| retry_dt > now_utc) {
                    return false;
                }
            }
            true
        })
        .map(|(rule, _)| rule)
        .collect())
}

const HOST_LINK_SELECT: &str = "
    SELECT
        l.host_id,
        l.account_id,
        ca.name,
        ca.provider,
        ca.env,
        ca.read_only,
        l.region,
        l.instance_id,
        COALESCE(ci.name, ''),
        COALESCE(ci.kind, 'vm'),
        COALESCE(ci.gone, 0),
        l.follow_ip
    FROM cloud_host_links l
    JOIN cloud_accounts ca ON ca.id = l.account_id
    LEFT JOIN cloud_instances ci
      ON ci.account_id = l.account_id
     AND ci.region = l.region
     AND ci.instance_id = l.instance_id";

fn map_host_link_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostCloudLinkInfo> {
    let provider_str: String = row.get(3)?;
    let kind_str: String = row.get(9)?;
    Ok(HostCloudLinkInfo {
        host_id: row.get(0)?,
        account_id: row.get(1)?,
        account_name: row.get(2)?,
        provider: ProviderKind::parse(&provider_str).unwrap_or(ProviderKind::Aliyun),
        env: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        read_only: row.get::<_, i64>(5)? != 0,
        region: row.get(6)?,
        instance_id: row.get(7)?,
        instance_name: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
        kind: InstanceKind::parse(&kind_str).unwrap_or(InstanceKind::Vm),
        gone: row.get::<_, i64>(10)? != 0,
        follow_ip: row.get::<_, i64>(11)? != 0,
    })
}

/// 列出全部本地主机与云实例的关联详情。
pub fn list_host_cloud_links(db: &Database) -> Result<Vec<HostCloudLinkInfo>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let sql = format!(
        "{} ORDER BY ca.name ASC, l.region ASC, l.instance_id ASC",
        HOST_LINK_SELECT
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map([], map_host_link_row)
        .map_err(|e| CloudError::Storage(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    Ok(rows)
}

/// 查询指定本地主机 `host_id` 对应的云实例关联详情。
pub fn get_host_cloud_link(
    db: &Database,
    host_id: &str,
) -> Result<Option<HostCloudLinkInfo>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let sql = format!("{} WHERE l.host_id = ?1 LIMIT 1", HOST_LINK_SELECT);
    conn.query_row(&sql, params![host_id], map_host_link_row)
        .optional()
        .map_err(|e| CloudError::Storage(e.to_string()))
}

/// 查询将在 `within_days` 天内到期（含已到期且未失联）的缓存云实例列表，按到期时间升序排列。
pub fn list_expiring_instances(
    db: &Database,
    within_days: i64,
) -> Result<Vec<CloudInstance>, CloudError> {
    list_expiring_instances_at(db, within_days, chrono::Utc::now())
}

pub(crate) fn list_expiring_instances_at(
    db: &Database,
    within_days: i64,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<CloudInstance>, CloudError> {
    // 仅从 SQLite 读取仍活跃且填有到期时间的实例行，避免拉取全量缓存实例后丢弃无到期字段的记录。
    let instances: Vec<CloudInstance> = {
        let conn = db
            .pool
            .get()
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let sql = format!(
            "{} WHERE ci.gone = 0 AND ci.expire_at IS NOT NULL AND TRIM(ci.expire_at) != ''",
            CLOUD_INSTANCE_SELECT_FROM
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        let collected = stmt
            .query_map([], map_cloud_instance_row)
            .map_err(|e| CloudError::Storage(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CloudError::Storage(e.to_string()))?;
        collected
    };
    let deadline = now_utc + chrono::Duration::days(within_days);
    let mut matched: Vec<(chrono::DateTime<chrono::Utc>, CloudInstance)> = instances
        .into_iter()
        .filter_map(|inst| {
            let dt = parse_cloud_datetime_utc(&inst.expire_at)?;
            if dt <= deadline {
                Some((dt, inst))
            } else {
                None
            }
        })
        .collect();
    matched.sort_by(|(a_dt, a), (b_dt, b)| {
        a_dt.cmp(b_dt)
            .then_with(|| a.instance_id.cmp(&b.instance_id))
    });
    Ok(matched.into_iter().map(|(_, inst)| inst).collect())
}

/// 查询满足自动同步条件（`enabled = 1 AND auto_sync_minutes > 0` 且从未同步或已超周期）的云账号。
pub fn list_accounts_due_for_sync(db: &Database) -> Result<Vec<CloudAccount>, CloudError> {
    list_accounts_due_for_sync_at(db, chrono::Utc::now())
}

pub(crate) fn list_accounts_due_for_sync_at(
    db: &Database,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<CloudAccount>, CloudError> {
    let conn = db
        .pool
        .get()
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let vault_unlocked = ops_core::keychain::is_local_vault_unlocked();
    let sql = format!(
        "SELECT {} FROM cloud_accounts
         WHERE enabled = 1 AND auto_sync_minutes > 0
         ORDER BY created_at ASC, name ASC",
        ACCOUNT_SELECT_COLUMNS
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CloudError::Storage(e.to_string()))?;
    let accounts = stmt
        .query_map([], |row| map_account_row(row, vault_unlocked))
        .map_err(|e| CloudError::Storage(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CloudError::Storage(e.to_string()))?;

    Ok(accounts
        .into_iter()
        .filter(|acc| is_account_due_for_sync_at(acc, now_utc))
        .collect())
}

fn is_account_due_for_sync_at(acc: &CloudAccount, now_utc: chrono::DateTime<chrono::Utc>) -> bool {
    if !acc.enabled || acc.auto_sync_minutes <= 0 {
        return false;
    }
    let Some(ref last) = acc.last_sync_at else {
        return true;
    };
    let trimmed = last.trim();
    if trimmed.is_empty() {
        return true;
    }
    match parse_cloud_datetime_utc(trimmed) {
        Some(last_dt) => chrono::TimeDelta::try_minutes(acc.auto_sync_minutes)
            .is_some_and(|delta| now_utc - last_dt >= delta),
        None => true,
    }
}

fn csv_escape_field(value: &str) -> String {
    let neutralized = if let Some(first) = value.chars().next() {
        if matches!(first, '=' | '+' | '-' | '@' | '\t' | '\r')
            && value.trim().parse::<f64>().is_err()
        {
            format!("'{}", value)
        } else {
            value.to_string()
        }
    } else {
        String::new()
    };
    if neutralized.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", neutralized.replace('"', "\"\""))
    } else {
        neutralized
    }
}

/// 将云实例列表导出为带 UTF-8 BOM 的 RFC 4180 标准 CSV 文本。
pub fn export_instances_csv(instances: &[CloudInstance]) -> String {
    let mut out = String::from(
        "\u{FEFF}account_id,account_name,provider,env,region,instance_id,kind,name,public_ip,private_ip,os,status,instance_type,zone,charge_type,expire_at,gone,linked_host_id,synced_at,tags\n",
    );
    for inst in instances {
        let tags_json = serde_json::to_string(&inst.tags).unwrap_or_else(|_| "{}".to_string());
        let fields = [
            csv_escape_field(&inst.account_id),
            csv_escape_field(&inst.account_name),
            csv_escape_field(inst.provider.as_str()),
            csv_escape_field(&inst.env),
            csv_escape_field(&inst.region),
            csv_escape_field(&inst.instance_id),
            csv_escape_field(inst.kind.as_str()),
            csv_escape_field(&inst.name),
            csv_escape_field(&inst.public_ip),
            csv_escape_field(&inst.private_ip),
            csv_escape_field(&inst.os),
            csv_escape_field(&inst.status),
            csv_escape_field(&inst.instance_type),
            csv_escape_field(&inst.zone),
            csv_escape_field(&inst.charge_type),
            csv_escape_field(&inst.expire_at),
            csv_escape_field(if inst.gone { "true" } else { "false" }),
            csv_escape_field(inst.linked_host_id.as_deref().unwrap_or("")),
            csv_escape_field(&inst.synced_at),
            csv_escape_field(&tags_json),
        ];
        out.push_str(&fields.join(","));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(secret: Option<&str>) -> AccountInput {
        AccountInput {
            provider: ProviderKind::Aliyun,
            name: "ali-prod".into(),
            access_key_id: "AKID_STORE_TEST".into(),
            access_key_secret: secret.map(crate::model::SecretString::from),
            extra: serde_json::json!({"note": "prod"}),
            regions: vec!["cn-hangzhou".into(), "cn-shanghai".into()],
            env: "prod".into(),
            read_only: false,
            enabled: true,
            auto_sync_minutes: 15,
        }
    }

    fn sample_inst(
        account: &CloudAccount,
        region: &str,
        id: &str,
        name: &str,
        pub_ip: &str,
        priv_ip: &str,
        os: &str,
    ) -> CloudInstance {
        CloudInstance {
            account_id: account.id.clone(),
            provider: account.provider,
            account_name: account.name.clone(),
            env: account.env.clone(),
            region: region.into(),
            instance_id: id.into(),
            kind: InstanceKind::Vm,
            name: name.into(),
            public_ip: pub_ip.into(),
            private_ip: priv_ip.into(),
            os: os.into(),
            status: "Running".into(),
            instance_type: "ecs.c6.large".into(),
            zone: format!("{}-a", region),
            charge_type: "PostPaid".into(),
            expire_at: String::new(),
            tags: BTreeMap::from([("env".into(), "prod".into())]),
            gone: false,
            synced_at: "2026-12-04 12:00:00".into(),
            linked_host_id: None,
        }
    }

    #[test]
    fn account_crud_and_vault_lock_guards() {
        let core = ops_core::Core::open_temp("cloud-store-crud").unwrap();

        // Vault 未解锁时创建/读取凭据必须返回 VaultLocked
        let locked = create_account_with_vault(&core.db, sample_input(Some("sk-1")), false);
        assert!(matches!(locked, Err(CloudError::VaultLocked)));

        let acc = create_account(&core.db, sample_input(Some("sk-secret-1"))).unwrap();
        assert!(acc.has_secret);
        assert_eq!(acc.regions, vec!["cn-hangzhou", "cn-shanghai"]);
        assert_eq!(
            ops_core::keychain::get_api_key(&cloud_account_secret_key(&acc.id)).unwrap(),
            "sk-secret-1"
        );

        let list = list_accounts(&core.db).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, acc.id);

        // 编辑时传 SECRET_PLACEHOLDER 应保留原密钥
        let mut edit = sample_input(Some(SECRET_PLACEHOLDER));
        edit.name = "ali-prod-renamed".into();
        edit.read_only = true;
        let updated = update_account(&core.db, &acc.id, edit).unwrap();
        assert_eq!(updated.name, "ali-prod-renamed");
        assert!(updated.read_only);
        assert_eq!(
            get_account_credential(&core.db, &acc.id)
                .unwrap()
                .access_key_secret,
            "sk-secret-1"
        );

        // 编辑传入新密钥时应覆盖更新
        let edit_new = sample_input(Some("sk-secret-2"));
        update_account(&core.db, &acc.id, edit_new).unwrap();
        assert_eq!(
            get_account_credential(&core.db, &acc.id)
                .unwrap()
                .access_key_secret,
            "sk-secret-2"
        );

        // 删除账号应级联清理 Keychain
        delete_account(&core.db, &acc.id).unwrap();
        assert!(list_accounts(&core.db).unwrap().is_empty());
        assert!(ops_core::keychain::get_api_key(&cloud_account_secret_key(&acc.id)).is_err());
    }

    #[test]
    fn migrate_legacy_cloud_providers_is_idempotent_and_respects_vault_lock() {
        let core = ops_core::Core::open_temp("cloud-store-migrate").unwrap();
        let legacy_key = legacy_cloud_provider_secret_key("aliyun");
        ops_core::keychain::store_api_key(&legacy_key, "LEGACY_SECRET_ALI").unwrap();
        {
            let conn = core.db.pool.get().unwrap();
            let payload = serde_json::json!([
                {
                    "provider": "aliyun",
                    "name": "legacy-ali",
                    "access_key_id": "AK_LEGACY_1",
                    "access_key_secret": SECRET_PLACEHOLDER,
                    "regions": ["cn-hangzhou", "bad@region"]
                },
                {
                    "provider": "tencent",
                    "name": "legacy-tc",
                    "access_key_id": "AK_LEGACY_2",
                    "access_key_secret": "PLAIN_SECRET_TC",
                    "regions": ["ap-guangzhou"]
                }
            ])
            .to_string();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('cloud_providers', ?1)",
                params![payload],
            )
            .unwrap();
        }

        // Vault 未解锁时返回 Ok(0) 且不删除旧配置
        assert_eq!(
            migrate_legacy_cloud_providers_with_vault(&core.db, false).unwrap(),
            0
        );
        assert_eq!(list_accounts(&core.db).unwrap().len(), 0);

        // 解锁后完成迁移并清理旧 settings 与旧 keychain
        let migrated = migrate_legacy_cloud_providers(&core.db).unwrap();
        assert_eq!(migrated, 2);

        let accounts = list_accounts(&core.db).unwrap();
        assert_eq!(accounts.len(), 2);
        let ali = accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Aliyun)
            .unwrap();
        assert_eq!(ali.regions, vec!["cn-hangzhou"]);
        assert_eq!(
            get_account_credential(&core.db, &ali.id)
                .unwrap()
                .access_key_secret,
            "LEGACY_SECRET_ALI"
        );
        let tc = accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Tencent)
            .unwrap();
        assert_eq!(
            get_account_credential(&core.db, &tc.id)
                .unwrap()
                .access_key_secret,
            "PLAIN_SECRET_TC"
        );

        assert!(ops_core::keychain::get_api_key(&legacy_key).is_err());
        {
            let conn = core.db.pool.get().unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM settings WHERE key = 'cloud_providers'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0);
        }

        // 再次调用应保持幂等
        assert_eq!(migrate_legacy_cloud_providers(&core.db).unwrap(), 0);

        // 验证 SecretRollbackGuard 在未 commit Drop 时自动清理已写入的新密钥
        let guard_key = cloud_account_secret_key("rollback-guard-test");
        ops_core::keychain::store_api_key(&guard_key, "TEMP_SECRET").unwrap();
        {
            let mut guard = SecretRollbackGuard::default();
            guard.push(guard_key.clone());
        }
        assert!(
            ops_core::keychain::get_api_key(&guard_key).is_err(),
            "守卫 Drop 后应自动清理未提交的新密钥"
        );
    }

    #[test]
    fn enroll_instances_creates_groups_links_and_reconciles_gone_and_follow_ip() {
        let core = ops_core::Core::open_temp("cloud-store-enroll").unwrap();
        let acc = create_account(&core.db, sample_input(Some("sk-1"))).unwrap();

        let i1 = sample_inst(
            &acc,
            "cn-hangzhou",
            "i-1",
            "web-1",
            "1.1.1.1",
            "10.0.0.1",
            "Ubuntu 22.04",
        );
        let i2 = sample_inst(
            &acc,
            "cn-hangzhou",
            "i-2",
            "",
            "",
            "10.0.0.2",
            "Windows Server 2022",
        );
        let i3 = sample_inst(&acc, "cn-shanghai", "i-3", "no-ip", "", "", "linux");
        let i4 = sample_inst(&acc, "cn-shanghai", "i-4", "dup-ip", "1.1.1.1", "", "linux");

        let (gone1, ip_up1) = upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into(), "cn-shanghai".into()],
            &[i1.clone(), i2.clone(), i3.clone(), i4.clone()],
        )
        .unwrap();
        assert_eq!((gone1, ip_up1), (0, 0));

        // 测试 ByAccountRegion 分组纳管
        let report = enroll_instances(
            &core.db,
            &[i1.clone(), i2.clone(), i3.clone(), i4.clone()],
            &EnrollOptions {
                group_strategy: GroupStrategy::ByAccountRegion,
                follow_ip: true,
                prefer_private_ip: false,
                default_auth_type: None,
                extra_tags: vec!["ops".into()],
                ssh_username: None,
                ssh_port: None,
            },
        )
        .unwrap();

        assert_eq!(report.created_count, 2);
        assert_eq!(report.skipped_no_ip, 1);
        assert_eq!(report.skipped_duplicate_ip, 1);

        // 再次纳管 i1 应因已有 cloud_host_links 而跳过
        let report2 = enroll_instances(
            &core.db,
            std::slice::from_ref(&i1),
            &EnrollOptions::default(),
        )
        .unwrap();
        assert_eq!(report2.skipped_existing_link, 1);
        assert_eq!(report2.created_count, 0);

        // 校验 Linux (22/root) 与 Windows (3389/Administrator) 及层级分组
        {
            let conn = core.db.pool.get().unwrap();
            let (port1, user1, os1): (i32, String, String) = conn
                .query_row(
                    "SELECT port, username, os FROM hosts WHERE ip = '1.1.1.1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((port1, user1.as_str(), os1.as_str()), (22, "root", "linux"));

            let (port2, user2, os2, name2): (i32, String, String, String) = conn
                .query_row(
                    "SELECT port, username, os, name FROM hosts WHERE ip = '10.0.0.2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(
                (port2, user2.as_str(), os2.as_str(), name2.as_str()),
                (3389, "Administrator", "windows", "cn-hangzhou-i-2")
            );
        }

        // 模拟新一轮仅同步 cn-hangzhou：i-1 换公网 IP，i-2 消失，cn-shanghai 的 i-3 不应被误标 gone
        let mut i1_new_ip = i1.clone();
        i1_new_ip.public_ip = "2.2.2.2".into();
        let (gone2, ip_up2) = upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[i1_new_ip],
        )
        .unwrap();
        assert_eq!(gone2, 1, "i-2 应在 cn-hangzhou 标记为 gone");
        assert_eq!(ip_up2, 1, "i-1 关联主机的 IP 应跟随更新为 2.2.2.2");

        {
            let conn = core.db.pool.get().unwrap();
            let updated_ip: String = conn
                .query_row(
                    "SELECT ip FROM hosts WHERE id = ?1",
                    params![report.created_host_ids[0]],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(updated_ip, "2.2.2.2");
        }

        // 筛选器测试：默认不含 gone，only_unlinked 过滤已纳管实例
        let active = list_cached_instances(&core.db, &InstanceFilter::default()).unwrap();
        assert_eq!(active.len(), 3);
        let unlinked = list_cached_instances(
            &core.db,
            &InstanceFilter {
                only_unlinked: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(unlinked.len(), 2);
        assert!(unlinked.iter().all(|x| x.linked_host_id.is_none()));

        // include_gone 与 search 过滤应能准确命中已消失实例 i-2
        let gone_search = list_cached_instances(
            &core.db,
            &InstanceFilter {
                include_gone: true,
                search: Some("10.0.0.2".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(gone_search.len(), 1);
        assert!(gone_search[0].gone);

        // 审计日志写入应对敏感参数自动脱敏
        let op = record_operation(
            &core.db,
            NewCloudOperation {
                account_id: acc.id.clone(),
                region: "cn-hangzhou".into(),
                resource_id: "i-1".into(),
                action: "start".into(),
                params: serde_json::json!({"token": "secret-tok", "instance": "i-1"}),
                status: "failed".into(),
                request_id: "req-x".into(),
                error: "Bearer secret-bearer failed".into(),
                source: "ui".into(),
            },
        )
        .unwrap();
        assert!(!op.error.contains("secret-bearer"));
        assert_eq!(op.params["token"], "***");
    }

    #[test]
    fn temp_rules_lifecycle_due_check_and_cascade_work() {
        use chrono::TimeZone as _;
        let core = ops_core::Core::open_temp("cloud-store-temp-rules").unwrap();
        let acc = create_account(&core.db, sample_input(Some("sk-1"))).unwrap();

        let due_rule = insert_temp_rule(
            &core.db,
            &TempSecurityRule {
                id: String::new(),
                account_id: acc.id.clone(),
                region: "cn-hangzhou".into(),
                instance_id: "i-1".into(),
                security_group_id: "sg-1".into(),
                direction: "ingress".into(),
                protocol: "tcp".into(),
                port_range: "22/22".into(),
                cidr: "203.0.113.10/32".into(),
                description: "expired rule".into(),
                expires_at: "2026-12-04T10:00:00Z".into(),
                revoked: false,
                revoked_at: None,
                created_at: String::new(),
            },
        )
        .unwrap();

        let future_rule = insert_temp_rule(
            &core.db,
            &TempSecurityRule {
                id: String::new(),
                account_id: acc.id.clone(),
                region: "cn-hangzhou".into(),
                instance_id: "i-1".into(),
                security_group_id: "sg-1".into(),
                direction: "ingress".into(),
                protocol: "tcp".into(),
                port_range: "3389/3389".into(),
                cidr: "203.0.113.10/32".into(),
                description: "active rule".into(),
                expires_at: "2026-12-04T14:00:00Z".into(),
                revoked: false,
                revoked_at: None,
                created_at: String::new(),
            },
        )
        .unwrap();

        let perm_rule = insert_temp_rule(
            &core.db,
            &TempSecurityRule {
                id: String::new(),
                account_id: acc.id.clone(),
                region: "cn-hangzhou".into(),
                instance_id: "".into(),
                security_group_id: "sg-1".into(),
                direction: "ingress".into(),
                protocol: "tcp".into(),
                port_range: "443/443".into(),
                cidr: "203.0.113.10/32".into(),
                description: "no ttl".into(),
                expires_at: String::new(),
                revoked: false,
                revoked_at: None,
                created_at: String::new(),
            },
        )
        .unwrap();

        assert_eq!(list_temp_rules(&core.db, true).unwrap().len(), 3);

        let now = chrono::Utc.with_ymd_and_hms(2026, 12, 4, 12, 0, 0).unwrap();
        let due = list_due_temp_rules_at(&core.db, now).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, due_rule.id);

        mark_temp_rule_revoked(&core.db, &due_rule.id).unwrap();
        assert_eq!(list_temp_rules(&core.db, true).unwrap().len(), 2);
        assert_eq!(list_temp_rules(&core.db, false).unwrap().len(), 3);
        assert!(list_due_temp_rules_at(&core.db, now).unwrap().is_empty());

        let reloaded = get_temp_rule(&core.db, &due_rule.id).unwrap().unwrap();
        assert!(reloaded.revoked);
        assert!(reloaded.revoked_at.is_some());
        assert_ne!(future_rule.id, perm_rule.id);
    }

    #[test]
    fn host_links_expiring_instances_due_sync_and_csv_export_work() {
        use chrono::TimeZone as _;
        let core = ops_core::Core::open_temp("cloud-store-phase3").unwrap();

        let acc_due_never = create_account(&core.db, sample_input(Some("sk-1"))).unwrap();
        let mut acc_due_old_in = sample_input(Some("sk-2"));
        acc_due_old_in.name = "ali-old-sync".into();
        acc_due_old_in.auto_sync_minutes = 15;
        let acc_due_old = create_account(&core.db, acc_due_old_in).unwrap();

        let mut acc_recent_in = sample_input(Some("sk-3"));
        acc_recent_in.name = "ali-recent".into();
        acc_recent_in.auto_sync_minutes = 30;
        let acc_recent = create_account(&core.db, acc_recent_in).unwrap();

        let mut acc_disabled_in = sample_input(Some("sk-4"));
        acc_disabled_in.name = "ali-disabled".into();
        acc_disabled_in.enabled = false;
        acc_disabled_in.auto_sync_minutes = 5;
        let _acc_disabled = create_account(&core.db, acc_disabled_in).unwrap();

        let mut acc_manual_in = sample_input(Some("sk-5"));
        acc_manual_in.name = "ali-manual".into();
        acc_manual_in.auto_sync_minutes = 0;
        let _acc_manual = create_account(&core.db, acc_manual_in).unwrap();

        update_account_sync_status(&core.db, &acc_due_old.id, "2026-12-04T11:30:00Z", None)
            .unwrap();
        update_account_sync_status(&core.db, &acc_recent.id, "2026-12-04T11:50:00Z", None).unwrap();

        let now = chrono::Utc.with_ymd_and_hms(2026, 12, 4, 12, 0, 0).unwrap();
        let due_accounts = list_accounts_due_for_sync_at(&core.db, now).unwrap();
        let due_ids: Vec<&str> = due_accounts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(due_ids.len(), 2);
        assert!(due_ids.contains(&acc_due_never.id.as_str()));
        assert!(due_ids.contains(&acc_due_old.id.as_str()));

        let mut i1 = sample_inst(
            &acc_due_never,
            "cn-hangzhou",
            "i-exp-soon",
            "web, \"main\"\nnode",
            "1.1.1.1",
            "10.0.0.1",
            "Ubuntu 22.04",
        );
        i1.expire_at = "2026-12-08T00:00:00Z".into();

        let mut i2 = sample_inst(
            &acc_due_never,
            "cn-hangzhou",
            "i-exp-later",
            "db-1",
            "1.1.1.2",
            "10.0.0.2",
            "linux",
        );
        i2.expire_at = "2027-01-20T00:00:00Z".into();

        let mut i3 = sample_inst(
            &acc_due_never,
            "cn-hangzhou",
            "i-exp-gone",
            "gone-node",
            "1.1.1.3",
            "10.0.0.3",
            "linux",
        );
        i3.expire_at = "2026-12-05T00:00:00Z".into();

        upsert_instances_and_reconcile(
            &core.db,
            &acc_due_never.id,
            &["cn-hangzhou".into()],
            &[i1.clone(), i2.clone(), i3],
        )
        .unwrap();
        // 再次同步仅保留 i1, i2 以将 i3 标为 gone
        upsert_instances_and_reconcile(
            &core.db,
            &acc_due_never.id,
            &["cn-hangzhou".into()],
            &[i1.clone(), i2.clone()],
        )
        .unwrap();

        let expiring = list_expiring_instances_at(&core.db, 7, now).unwrap();
        assert_eq!(expiring.len(), 1);
        assert_eq!(expiring[0].instance_id, "i-exp-soon");

        let report = enroll_instances(&core.db, &[i1.clone()], &EnrollOptions::default()).unwrap();
        assert_eq!(report.created_count, 1);
        let host_id = &report.created_host_ids[0];

        let links = list_host_cloud_links(&core.db).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].host_id, *host_id);
        assert_eq!(links[0].account_name, acc_due_never.name);
        assert_eq!(links[0].instance_id, "i-exp-soon");
        assert!(links[0].follow_ip);
        assert!(!links[0].gone);

        let one_link = get_host_cloud_link(&core.db, host_id).unwrap().unwrap();
        assert_eq!(one_link, links[0]);
        assert!(get_host_cloud_link(&core.db, "non-existent")
            .unwrap()
            .is_none());

        let csv = export_instances_csv(&[i1]);
        assert!(csv.starts_with('\u{FEFF}'));
        assert!(csv.contains("\"web, \"\"main\"\"\nnode\""));
        assert!(csv.contains("\"{\"\"env\"\":\"\"prod\"\"}\""));
    }

    #[test]
    fn extra_rejects_secrets_and_stores_all_auth_modes_in_keychain() {
        let core = ops_core::Core::open_temp("cloud-store-auth-modes").unwrap();

        // 1. 任何敏感字段禁止写入 extra（防止落入明文 DB）
        for bad_extra in [
            serde_json::json!({"client_secret": "leak"}),
            serde_json::json!({"private_key": "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----"}),
            serde_json::json!({"bearer_token": "do_pat_123"}),
            serde_json::json!({"nested": {"token": "abc"}}),
            serde_json::json!({"project_id": "-----BEGIN RSA PRIVATE KEY-----"}),
        ] {
            let err = create_account(
                &core.db,
                AccountInput {
                    provider: ProviderKind::Azure,
                    name: "bad-extra".into(),
                    access_key_id: String::new(),
                    access_key_secret: Some("azure-sec".into()),
                    extra: bad_extra,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(matches!(err, CloudError::Auth(_)));
        }

        // 2. BearerToken（无需 access_key_id，Token 存入 Keychain）
        let do_acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::DigitalOcean,
                name: "do-prod".into(),
                access_key_id: String::new(),
                access_key_secret: Some("dop_v1_secret_token".into()),
                regions: vec!["sgp1".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(do_acc.has_secret);
        assert_eq!(do_acc.provider, ProviderKind::DigitalOcean);
        assert_eq!(
            get_account_credential(&core.db, &do_acc.id)
                .unwrap()
                .access_key_secret,
            "dop_v1_secret_token"
        );

        // 3. AzureServicePrincipal（仅非敏感 ID 存 extra，client_secret 存 Keychain）
        let az_acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Azure,
                name: "az-prod".into(),
                access_key_id: String::new(),
                access_key_secret: Some("az-client-secret-value".into()),
                extra: serde_json::json!({
                    "tenant_id": "t-1",
                    "subscription_id": "sub-1",
                    "client_id": "c-1"
                }),
                regions: vec!["eastasia".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(az_acc.extra["tenant_id"], "t-1");
        assert_eq!(az_acc.extra["subscription_id"], "sub-1");
        assert_eq!(az_acc.extra["client_id"], "c-1");
        assert_eq!(
            get_account_credential(&core.db, &az_acc.id)
                .unwrap()
                .access_key_secret,
            "az-client-secret-value"
        );

        // 4. GcpServiceAccount（完整 JSON 存入 Keychain，不入库 DB extra）
        let sa_json = serde_json::json!({
            "type": "service_account",
            "project_id": "my-gcp-proj",
            "client_email": "sa@my-gcp-proj.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\nMIIE...\n-----END PRIVATE KEY-----\n"
        })
        .to_string();
        let gcp_acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Gcp,
                name: "gcp-prod".into(),
                access_key_id: String::new(),
                access_key_secret: Some(sa_json.clone().into()),
                extra: serde_json::json!({ "project_id": "my-gcp-proj" }),
                regions: vec!["asia-east1".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(gcp_acc.extra["project_id"], "my-gcp-proj");
        assert_eq!(
            get_account_credential(&core.db, &gcp_acc.id)
                .unwrap()
                .access_key_secret,
            sa_json
        );

        // 验证 SQLite cloud_accounts 表中没有任何明文敏感凭据
        {
            let conn = core.db.pool.get().unwrap();
            let extra_dump: String = conn
                .query_row(
                    "SELECT GROUP_CONCAT(extra, '|') FROM cloud_accounts",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!extra_dump.contains("dop_v1_secret_token"));
            assert!(!extra_dump.contains("az-client-secret-value"));
            assert!(!extra_dump.contains("PRIVATE KEY"));
        }

        // 5. Huawei AkSkWithProject（可选 project_id）
        let hw_acc = create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Huawei,
                name: "hw-prod".into(),
                access_key_id: "HW_AK".into(),
                access_key_secret: Some("HW_SK".into()),
                extra: serde_json::json!({ "project_id": "proj-123" }),
                regions: vec!["cn-north-4".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hw_acc.extra["project_id"], "proj-123");
    }

    #[test]
    fn delete_account_blocks_active_temp_rules_and_follow_ip_guards_public_and_conflicts() {
        let core = ops_core::Core::open_temp("cloud-store-safety-regressions").unwrap();
        let acc = create_account(&core.db, sample_input(Some("sk-safe"))).unwrap();

        // 1. 活跃临时规则阻断 delete_account
        let rule = insert_temp_rule_with_remote_id(
            &core.db,
            &TempSecurityRule {
                id: String::new(),
                account_id: acc.id.clone(),
                region: "cn-hangzhou".into(),
                instance_id: "i-1".into(),
                security_group_id: "sg-1".into(),
                direction: "ingress".into(),
                protocol: "tcp".into(),
                port_range: "22/22".into(),
                cidr: "203.0.113.10/32".into(),
                description: "active rule".into(),
                expires_at: String::new(),
                revoked: false,
                revoked_at: None,
                created_at: String::new(),
            },
            "opsbatch-tcp-22-test",
        )
        .unwrap();
        assert_eq!(
            count_active_temp_rules_for_account(&core.db, &acc.id).unwrap(),
            1
        );
        assert_eq!(
            get_temp_rule_remote_id(&core.db, &rule.id).unwrap(),
            "opsbatch-tcp-22-test"
        );
        assert!(delete_account(&core.db, &acc.id).is_err());

        // 2. is_valid_host_ip 拒绝保留/非法地址
        for bad in [
            "0.0.0.0",
            "127.0.0.1",
            "169.254.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "not-an-ip",
        ] {
            assert!(is_valid_host_ip(bad).is_none(), "应拒绝保留/非法 IP: {bad}");
        }
        assert!(is_valid_host_ip("203.0.113.9").is_some());
        assert!(is_valid_host_ip("10.0.0.5").is_some());

        // 3. enroll_instances 原子写入自定义 SSH 用户名/端口并跳过非法保留 IP
        // 注意：避开 RFC 5737 文档保留网段（如 198.51.100.0/24），使用真实可路由公网 IP 形态样本
        let i_pub = sample_inst(
            &acc,
            "cn-hangzhou",
            "i-pub",
            "pub-vm",
            "8.8.8.10",
            "10.0.0.10",
            "Ubuntu 22.04",
        );
        let i_bad_ip = sample_inst(
            &acc,
            "cn-hangzhou",
            "i-bad",
            "bad-vm",
            "169.254.1.2",
            "",
            "linux",
        );
        let i_other = sample_inst(
            &acc,
            "cn-hangzhou",
            "i-other",
            "other-vm",
            "8.8.8.20",
            "10.0.0.20",
            "linux",
        );
        upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[i_pub.clone(), i_bad_ip.clone(), i_other.clone()],
        )
        .unwrap();

        let report = enroll_instances(
            &core.db,
            &[i_pub.clone(), i_bad_ip, i_other.clone()],
            &EnrollOptions {
                ssh_username: Some("opsadmin".into()),
                ssh_port: Some(2222),
                prefer_private_ip: false,
                follow_ip: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.created_count, 2);
        assert_eq!(report.skipped_no_ip, 1);
        {
            let conn = core.db.pool.get().unwrap();
            let (port, user): (i32, String) = conn
                .query_row(
                    "SELECT port, username FROM hosts WHERE ip = '8.8.8.10'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((port, user.as_str()), (2222, "opsadmin"));
        }

        // 4. follow_ip：公网 IP 禁止退化覆写为私网 IP，且禁止冲突覆写其他主机 IP
        let mut i_pub_lost_public = i_pub.clone();
        i_pub_lost_public.public_ip = String::new();
        let (_, updated_downgrade) = upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[i_pub_lost_public, i_other.clone()],
        )
        .unwrap();
        assert_eq!(updated_downgrade, 0);

        let mut i_pub_conflict = i_pub;
        i_pub_conflict.public_ip = "8.8.8.20".into();
        let (_, updated_conflict) = upsert_instances_and_reconcile(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[i_pub_conflict, i_other],
        )
        .unwrap();
        assert_eq!(updated_conflict, 0);

        // 5. 轻量降级跳过时不误标既有 SWAS 实例 gone = 1
        let mut swas = sample_inst(
            &acc,
            "cn-hangzhou",
            "swas-1",
            "swas-vm",
            "203.0.113.55",
            "10.0.1.5",
            "linux",
        );
        swas.kind = InstanceKind::Swas;
        upsert_instances_and_reconcile(&core.db, &acc.id, &["cn-hangzhou".into()], &[swas])
            .unwrap();
        let (gone_skip, _) = upsert_instances_and_reconcile_with_skips(
            &core.db,
            &acc.id,
            &["cn-hangzhou".into()],
            &[],
            &[("cn-hangzhou".into(), InstanceKind::Swas)],
        )
        .unwrap();
        assert_eq!(gone_skip, 0);

        // 撤销临时规则后应允许删除账号并同步清理 Keychain
        mark_temp_rule_revoked(&core.db, &rule.id).unwrap();
        delete_account(&core.db, &acc.id).unwrap();
        assert!(ops_core::keychain::get_api_key(&cloud_account_secret_key(&acc.id)).is_err());
    }
}
