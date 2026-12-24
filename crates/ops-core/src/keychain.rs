//! Secret storage facade used while the real encrypted vault is switched off (default build).
//!
//! The production implementation (local AES-GCM vault + OS keychain, `keychain_real.rs`) is behind the
//! `real-vault` cargo feature and is enabled last (TASKS M1-05): during development nothing here touches the
//! system keychain or asks for a master password. The API mirrors the real module 1:1 so callers do not change.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use parking_lot::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    Missing,
    Locked,
    Backend(String),
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "secure storage entry is missing"),
            Self::Locked => write!(f, "本地加密 vault 未解锁，请先完成启动解锁。"),
            Self::Backend(message) => write!(f, "{}", message),
        }
    }
}

impl std::error::Error for SecretError {}

impl From<SecretError> for String {
    fn from(value: SecretError) -> Self {
        value.to_string()
    }
}

static VAULT_UNLOCKED: AtomicBool = AtomicBool::new(true);

fn ensure_unlocked() -> Result<(), SecretError> {
    if is_local_vault_unlocked() {
        Ok(())
    } else {
        Err(SecretError::Locked)
    }
}

fn store() -> &'static Mutex<HashMap<String, String>> {
    static STORE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

fn put(kind: &str, id: &str, value: &str) -> Result<(), String> {
    ensure_unlocked().map_err(String::from)?;
    store().lock().insert(key(kind, id), value.to_string());
    Ok(())
}

fn get(kind: &str, id: &str) -> Result<String, SecretError> {
    ensure_unlocked()?;
    store()
        .lock()
        .get(&key(kind, id))
        .cloned()
        .ok_or(SecretError::Missing)
}

fn del(kind: &str, id: &str) -> Result<(), String> {
    ensure_unlocked().map_err(String::from)?;
    store().lock().remove(&key(kind, id));
    Ok(())
}

pub(crate) fn init_local_vault_dir(_app_data_dir: PathBuf) -> Result<(), String> {
    Ok(())
}

pub fn is_local_vault_unlocked() -> bool {
    VAULT_UNLOCKED.load(Ordering::Acquire)
}

pub fn is_locked_error_message(message: &str) -> bool {
    message.contains("本地加密 vault 未解锁")
}

pub fn is_local_vault_unlocked_command() -> bool {
    is_local_vault_unlocked()
}

pub fn unlock_local_vault(_master_key: Option<String>) -> Result<(), String> {
    VAULT_UNLOCKED.store(true, Ordering::Release);
    Ok(())
}

pub fn lock_local_vault() {
    VAULT_UNLOCKED.store(false, Ordering::Release);
}

pub fn store_api_key(provider: &str, api_key: &str) -> Result<(), String> {
    put("api_key", provider, api_key)
}
pub fn get_api_key(provider: &str) -> Result<String, SecretError> {
    get("api_key", provider)
}
pub fn has_api_key(provider: &str) -> bool {
    if !is_local_vault_unlocked() {
        return false;
    }
    store().lock().contains_key(&key("api_key", provider))
}
pub fn delete_api_key(provider: &str) -> Result<(), String> {
    del("api_key", provider)
}

pub fn store_host_password(host_id: &str, value: &str) -> Result<(), String> {
    put("host_password", host_id, value)
}
pub fn get_host_password(host_id: &str) -> Result<String, SecretError> {
    get("host_password", host_id)
}
pub fn host_password_debug_label(host_id: &str) -> String {
    format!("memory:host_password:{host_id}")
}
pub fn delete_host_password(host_id: &str) -> Result<(), String> {
    del("host_password", host_id)
}

pub fn store_host_private_key(host_id: &str, value: &str) -> Result<(), String> {
    put("host_private_key", host_id, value)
}
pub fn get_host_private_key(host_id: &str) -> Result<String, SecretError> {
    get("host_private_key", host_id)
}
pub fn delete_host_private_key(host_id: &str) -> Result<(), String> {
    del("host_private_key", host_id)
}

pub fn store_host_vnc_password(host_id: &str, value: &str) -> Result<(), String> {
    put("host_vnc_password", host_id, value)
}
pub fn get_host_vnc_password(host_id: &str) -> Result<String, SecretError> {
    get("host_vnc_password", host_id)
}
pub fn delete_host_vnc_password(host_id: &str) -> Result<(), String> {
    del("host_vnc_password", host_id)
}

pub fn store_host_proxy_password(host_id: &str, value: &str) -> Result<(), String> {
    put("host_proxy_password", host_id, value)
}
pub fn get_host_proxy_password(host_id: &str) -> Result<String, SecretError> {
    get("host_proxy_password", host_id)
}
pub fn delete_host_proxy_password(host_id: &str) -> Result<(), String> {
    del("host_proxy_password", host_id)
}

pub fn store_github_token(repo_id: &str, value: &str) -> Result<(), String> {
    put("github_token", repo_id, value)
}
pub fn get_github_token(repo_id: &str) -> Result<String, SecretError> {
    get("github_token", repo_id)
}
pub fn delete_github_token(repo_id: &str) -> Result<(), String> {
    del("github_token", repo_id)
}

pub fn store_ssh_host_key(host_id: &str, fingerprint: &str) -> Result<(), String> {
    put("ssh_host_key", host_id, fingerprint)
}
pub fn get_ssh_host_key(host_id: &str) -> Result<String, SecretError> {
    get("ssh_host_key", host_id)
}
pub fn delete_ssh_host_key(host_id: &str) -> Result<(), String> {
    del("ssh_host_key", host_id)
}

/// 批量删除指定主机关联的所有密钥条目（保持与 `keychain_real` 签名一致）。
pub fn delete_host_secrets(host_id: &str, endpoint_host_key: Option<&str>) -> Result<(), String> {
    ensure_unlocked().map_err(String::from)?;
    let mut map = store().lock();
    for kind in [
        "host_password",
        "host_private_key",
        "host_vnc_password",
        "host_proxy_password",
        "ssh_host_key",
    ] {
        map.remove(&key(kind, host_id));
    }
    if let Some(ep_key) = endpoint_host_key {
        map.remove(&key("ssh_host_key", ep_key));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_stub_respects_lock_and_unlock_state() {
        // 使用独立状态测试并确保结束时恢复解锁态，避免影响同进程其他单测。
        unlock_local_vault(None).unwrap();
        assert!(is_local_vault_unlocked());
        store_api_key("stub-lock-test", "secret-val").unwrap();
        assert!(has_api_key("stub-lock-test"));

        lock_local_vault();
        assert!(!is_local_vault_unlocked());
        assert!(!is_local_vault_unlocked_command());
        assert!(!has_api_key("stub-lock-test"));
        assert!(matches!(
            get_api_key("stub-lock-test"),
            Err(SecretError::Locked)
        ));
        assert!(is_locked_error_message(
            &store_api_key("stub-lock-test", "new").unwrap_err()
        ));
        assert!(is_locked_error_message(
            &delete_host_secrets("stub-lock-test", None).unwrap_err()
        ));

        unlock_local_vault(None).unwrap();
        assert_eq!(get_api_key("stub-lock-test").unwrap(), "secret-val");
        delete_api_key("stub-lock-test").unwrap();
    }
}
