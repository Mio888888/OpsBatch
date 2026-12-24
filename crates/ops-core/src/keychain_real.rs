use aes_gcm::aead::{Aead, Generate, Nonce, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
#[cfg(any(not(target_os = "macos"), not(test)))]
use keyring::{Entry, Error as KeyringError};
#[cfg(target_os = "macos")]
use security_framework::os::macos::keychain::{SecKeychain, SecPreferencesDomain};
#[cfg(target_os = "macos")]
use security_framework::os::macos::passwords::find_generic_password;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use zeroize::{Zeroize, Zeroizing};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const SERVICE_NAME: &str = "com.opsbatch.app";
/// Setting this to another name points every system-keychain item at that service instead. The master-key item of
/// the default service is shared with the Tauri build, so a verification run must never use it.
pub const SERVICE_OVERRIDE_ENV: &str = "OPSBATCH_KEYCHAIN_SERVICE";
const KEY_API_KEY: &str = "ai_api_key";
const KEY_HOST_PASSWORD: &str = "host_password";
const KEY_HOST_PRIVATE_KEY: &str = "host_private_key";
const KEY_HOST_VNC_PASSWORD: &str = "host_vnc_password";
const KEY_HOST_PROXY_PASSWORD: &str = "host_proxy_password";
const KEY_GITHUB_TOKEN: &str = "github_token";
const KEY_SSH_HOST_KEY: &str = "ssh_host_key";
#[cfg(not(test))]
const KEY_LOCAL_VAULT_MASTER_KEY: &str = "local_vault_master_key";
const VAULT_FILE_NAME: &str = "opsbatch-secrets.vault.json";
const LEGACY_VAULT_KEY_EXTENSION: &str = "key";
const SYSTEM_VAULT_MASTER_KEY_PREFIX: &str = "opsbatch-vault-master-key-v1:";
/// The unlock message when the system keychain cannot be used at all (no Secret Service on a Linux desktop, a denied
/// or locked keychain): the startup password still opens the vault, it just is not remembered this time.
pub const KEYCHAIN_UNAVAILABLE: &str = "系统钥匙串不可用";

static LOCAL_VAULT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static SERVICE_NAME_RESOLVED: OnceLock<String> = OnceLock::new();
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// The keychain service every item lives under (`com.opsbatch.app` unless overridden for a verification run).
pub fn system_keychain_service() -> &'static str {
    SERVICE_NAME_RESOLVED.get_or_init(|| {
        std::env::var(SERVICE_OVERRIDE_ENV)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| SERVICE_NAME.to_string())
    })
}
static VAULT_FILE_LOCK: Mutex<()> = Mutex::new(());
static VAULT_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());
static VAULT_MASTER_KEY: Mutex<Option<[u8; 32]>> = Mutex::new(None);
/// 进程内仅缓存加密态 VaultFile 索引与密文（通过文件时间戳、长度及 inode 校验失效），绝不扩大明文留存面。
static VAULT_CACHE: Mutex<Option<CachedVault>> = Mutex::new(None);
#[cfg(test)]
static TEST_SYSTEM_KEYRING_VALUE: Mutex<Option<String>> = Mutex::new(None);
#[cfg(test)]
static TEST_SYSTEM_KEYRING_READS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static TEST_SYSTEM_KEYRING_MODE: Mutex<TestKeyringMode> = Mutex::new(TestKeyringMode::Working);
#[cfg(test)]
static TEST_VAULT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Why the master-key item of the system keychain could not be read.
#[derive(Debug)]
enum KeyringProblem {
    /// The keychain itself cannot be used (no Secret Service, access denied, locked).
    Unavailable(String),
    /// The item is there but is not a key this app wrote.
    BadItem(String),
    /// Anything else (the legacy key file could not be read).
    Failed(String),
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum TestKeyringMode {
    Working,
    /// Reads and writes fail like a Linux desktop without a Secret Service.
    Down(String),
    /// Reads work, writes are refused.
    ReadOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SystemVaultMasterKey {
    key: [u8; 32],
    needs_user_setup: bool,
}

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

/// On-disk encrypted secret vault format (version 1). Must stay readable by Tauri 0.x builds.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultFile {
    version: u8,
    entries: BTreeMap<String, VaultEntry>,
    #[serde(default)]
    deleted: BTreeSet<String>,
}

impl Default for VaultFile {
    fn default() -> Self {
        Self {
            version: 1,
            entries: BTreeMap::new(),
            deleted: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultEntry {
    encrypted: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VaultFileStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl VaultFileStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                modified: meta.modified().ok(),
                len: meta.len(),
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                modified: meta.modified().ok(),
                len: meta.len(),
            }
        }
    }
}

#[derive(Debug, Clone)]
struct CachedVault {
    path: PathBuf,
    stamp: Option<VaultFileStamp>,
    vault: VaultFile,
}

fn clear_vault_cache() {
    if let Ok(mut cache) = VAULT_CACHE.lock() {
        *cache = None;
    }
}

enum VaultLookup {
    Found(String),
    Deleted,
    Missing,
}

enum EntryState {
    Present,
    Deleted,
    Missing,
}

#[derive(Debug, Clone)]
struct LocalSecretVault {
    path: PathBuf,
}

impl LocalSecretVault {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn store(&self, kind: &str, id: &str, value: &str) -> Result<(), String> {
        let _guard = VAULT_FILE_LOCK
            .lock()
            .map_err(|_| "本地加密存储锁已损坏".to_string())?;
        let key = Zeroizing::new(self.read_or_create_key().map_err(String::from)?);
        let account = secret_account(kind, id);
        let mut vault = self.read_vault_locked().map_err(String::from)?;
        let encrypted = self.encrypt_value(&account, value, &key)?;
        let verified = Zeroizing::new(decrypt_with_key(&account, &encrypted, &key).map_err(
            |error| {
                format!(
                    "本地加密存储写入前校验失败 account={} error={}",
                    account, error
                )
            },
        )?);
        if *verified != value {
            return Err("本地加密存储写入前校验失败：校验内容不匹配".to_string());
        }
        vault
            .entries
            .insert(account.clone(), VaultEntry { encrypted });
        vault.deleted.remove(&account);
        self.write_vault_locked(&vault)
    }

    #[cfg(test)]
    fn get(&self, kind: &str, id: &str) -> Result<String, SecretError> {
        match self.lookup(kind, id)? {
            VaultLookup::Found(v) => Ok(v),
            VaultLookup::Deleted | VaultLookup::Missing => Err(SecretError::Missing),
        }
    }

    /// 单次加锁内完成缓存读盘与密文/删除标记查询，消除缺失路径双倍读盘解析开销。
    fn lookup(&self, kind: &str, id: &str) -> Result<VaultLookup, SecretError> {
        let _guard = VAULT_FILE_LOCK
            .lock()
            .map_err(|_| SecretError::Backend("本地加密存储锁已损坏".to_string()))?;
        let key = Zeroizing::new(self.read_or_create_key()?);
        let account = secret_account(kind, id);
        let vault = self.read_vault_locked()?;
        if let Some(entry) = vault.entries.get(&account) {
            return decrypt_with_key(&account, &entry.encrypted, &key).map(VaultLookup::Found);
        }
        if vault.deleted.contains(&account) {
            return Ok(VaultLookup::Deleted);
        }
        Ok(VaultLookup::Missing)
    }

    /// 仅检查条目在索引中的状态而不触发 AES-GCM 解密。
    fn entry_state(&self, kind: &str, id: &str) -> Result<EntryState, SecretError> {
        let _guard = VAULT_FILE_LOCK
            .lock()
            .map_err(|_| SecretError::Backend("本地加密存储锁已损坏".to_string()))?;
        self.read_or_create_key()?;
        let account = secret_account(kind, id);
        let vault = self.read_vault_locked()?;
        if vault.entries.contains_key(&account) {
            Ok(EntryState::Present)
        } else if vault.deleted.contains(&account) {
            Ok(EntryState::Deleted)
        } else {
            Ok(EntryState::Missing)
        }
    }

    fn delete(&self, kind: &str, id: &str) -> Result<(), String> {
        self.delete_batch(&[(kind, id)])
    }

    /// 单次加锁、单次写盘与单次 fsync 批量删除多个条目。
    fn delete_batch(&self, items: &[(&str, &str)]) -> Result<(), String> {
        if items.is_empty() {
            return Ok(());
        }
        let _guard = VAULT_FILE_LOCK
            .lock()
            .map_err(|_| "本地加密存储锁已损坏".to_string())?;
        self.read_or_create_key().map_err(String::from)?;
        let mut vault = self.read_vault_locked().map_err(String::from)?;
        let mut changed = false;
        for &(kind, id) in items {
            let account = secret_account(kind, id);
            if vault.entries.remove(&account).is_some() {
                changed = true;
            }
            if vault.deleted.insert(account) {
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        self.write_vault_locked(&vault)
    }

    #[cfg(test)]
    fn has_delete_marker(&self, kind: &str, id: &str) -> Result<bool, SecretError> {
        let _guard = VAULT_FILE_LOCK
            .lock()
            .map_err(|_| SecretError::Backend("本地加密存储锁已损坏".to_string()))?;
        self.read_or_create_key()?;
        let account = secret_account(kind, id);
        let vault = self.read_vault_locked()?;
        Ok(vault.deleted.contains(&account))
    }

    fn read_vault_locked(&self) -> Result<VaultFile, SecretError> {
        let stamp = match fs::metadata(&self.path) {
            Ok(meta) => Some(VaultFileStamp::from_metadata(&meta)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(SecretError::Backend(format!(
                    "本地加密存储元数据读取失败: {}",
                    err
                )));
            }
        };

        {
            let cache = VAULT_CACHE
                .lock()
                .map_err(|_| SecretError::Backend("本地加密存储缓存锁已损坏".to_string()))?;
            if let Some(cached) = cache.as_ref() {
                if cached.path == self.path && cached.stamp == stamp {
                    return Ok(cached.vault.clone());
                }
            }
        }

        let vault = match stamp {
            None => VaultFile::default(),
            Some(_) => {
                let text = fs::read_to_string(&self.path)
                    .map_err(|e| SecretError::Backend(format!("本地加密存储读取失败: {}", e)))?;
                if text.trim().is_empty() {
                    VaultFile::default()
                } else {
                    serde_json::from_str(&text)
                        .map_err(|e| SecretError::Backend(format!("本地加密存储格式无效: {}", e)))?
                }
            }
        };

        if let Ok(mut cache) = VAULT_CACHE.lock() {
            *cache = Some(CachedVault {
                path: self.path.clone(),
                stamp,
                vault: vault.clone(),
            });
        }
        Ok(vault)
    }

    fn write_vault_locked(&self, vault: &VaultFile) -> Result<(), String> {
        let payload = serde_json::to_vec_pretty(vault)
            .map_err(|e| format!("本地加密存储序列化失败: {}", e))?;
        if let Err(err) = write_private_file(&self.path, &payload) {
            clear_vault_cache();
            return Err(err);
        }
        let stamp = fs::metadata(&self.path)
            .ok()
            .map(|m| VaultFileStamp::from_metadata(&m));
        if let Ok(mut cache) = VAULT_CACHE.lock() {
            if stamp.is_some() {
                *cache = Some(CachedVault {
                    path: self.path.clone(),
                    stamp,
                    vault: vault.clone(),
                });
            } else {
                *cache = None;
            }
        }
        Ok(())
    }

    fn encrypt_value(&self, account: &str, value: &str, key: &[u8; 32]) -> Result<String, String> {
        let cipher =
            Aes256Gcm::new_from_slice(key).map_err(|e| format!("本地加密存储初始化失败: {}", e))?;
        let nonce_bytes = new_nonce();
        let nonce = Nonce::<Aes256Gcm>::from(nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: value.as_bytes(),
                    aad: account.as_bytes(),
                },
            )
            .map_err(|e| format!("本地加密存储加密失败: {}", e))?;
        let mut result = nonce_bytes.to_vec();
        result.extend_from_slice(&ciphertext);
        Ok(BASE64.encode(result))
    }

    fn read_or_create_key(&self) -> Result<[u8; 32], SecretError> {
        current_vault_master_key()
    }
}

trait LegacySecretBackend {
    fn get(&self, kind: &str, id: &str) -> Result<String, SecretError>;
}

struct OsLegacySecretBackend;

impl LegacySecretBackend for OsLegacySecretBackend {
    fn get(&self, kind: &str, id: &str) -> Result<String, SecretError> {
        let account = secret_account(kind, id);
        legacy_get_secret(&account)
    }
}

fn clear_cached_vault_master_key() {
    let mut cached = VAULT_MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut key) = cached.take() {
        key.zeroize();
    }
}

pub(crate) fn init_local_vault_dir(app_data_dir: PathBuf) -> Result<(), String> {
    fs::create_dir_all(&app_data_dir).map_err(|e| format!("本地加密存储目录创建失败: {}", e))?;
    let _life = VAULT_LIFECYCLE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut dir = LOCAL_VAULT_DIR.lock().unwrap_or_else(|e| e.into_inner());
    *dir = Some(app_data_dir);
    clear_vault_cache();
    Ok(())
}

pub fn lock_local_vault() {
    let _life = VAULT_LIFECYCLE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    clear_cached_vault_master_key();
    clear_vault_cache();
}

pub fn is_local_vault_unlocked() -> bool {
    VAULT_MASTER_KEY
        .lock()
        .map(|key| key.is_some())
        .unwrap_or(false)
}

pub fn is_locked_error_message(message: &str) -> bool {
    message == SecretError::Locked.to_string()
}

pub fn is_local_vault_unlocked_command() -> bool {
    is_local_vault_unlocked()
}

pub fn unlock_local_vault(master_key: Option<String>) -> Result<(), String> {
    let master_key = master_key.map(Zeroizing::new);
    let _life = VAULT_LIFECYCLE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if is_local_vault_unlocked() {
        return Ok(());
    }

    match read_system_vault_master_key() {
        Ok(Some(mut system_key)) if !system_key.needs_user_setup => {
            let res = unlock_with_existing_or_provided_key(
                &system_key.key,
                master_key.as_deref().map(String::as_str),
            );
            system_key.key.zeroize();
            res
        }
        Ok(Some(mut system_key)) => {
            let res = unlock_with_setup_required_key(
                &system_key.key,
                master_key.as_deref().map(String::as_str),
            );
            system_key.key.zeroize();
            res
        }
        Ok(None) => unlock_with_passphrase(
            master_key.as_deref().map(String::as_str),
            "本地加密密钥不存在，请输入新的解锁密钥。",
        ),
        Err(KeyringProblem::Unavailable(detail)) => unlock_with_passphrase(
            master_key.as_deref().map(String::as_str),
            &format!(
                "{KEYCHAIN_UNAVAILABLE}，请输入启动密钥解锁，本次不会保存到钥匙串。详情: {detail}"
            ),
        ),
        Err(KeyringProblem::BadItem(detail)) => unlock_with_passphrase(
            master_key.as_deref().map(String::as_str),
            &format!(
                "系统钥匙串中的本地加密密钥无法解开现有 vault，请输入启动密钥。详情: {detail}"
            ),
        ),
        Err(KeyringProblem::Failed(message)) => Err(message),
    }
}

/// Opens the vault with a startup password (the key is derived from it). When the system keychain takes the key the
/// next start unlocks by itself; when it does not, the unlock still counts and the password is asked again next time.
fn unlock_with_passphrase(passphrase: Option<&str>, ask: &str) -> Result<(), String> {
    let provided = passphrase
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ask.to_string())?;
    let key = Zeroizing::new(derive_master_key_from_passphrase(provided));
    validate_vault_key(&key)?;
    remember_system_vault_master_key(&key);
    cache_vault_master_key(&key)
}

fn unlock_with_setup_required_key(
    setup_key: &[u8; 32],
    master_key: Option<&str>,
) -> Result<(), String> {
    let provided = master_key
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "本地加密密钥不存在，请输入新的解锁密钥。".to_string())?;
    let key = Zeroizing::new(derive_master_key_from_passphrase(provided));
    validate_and_reencrypt_vault_locked(setup_key, &key)?;
    remember_system_vault_master_key(&key);
    delete_legacy_vault_key_file()?;
    cache_vault_master_key(&key)
}

fn unlock_with_existing_or_provided_key(
    existing_key: &[u8; 32],
    master_key: Option<&str>,
) -> Result<(), String> {
    match validate_vault_key(existing_key) {
        Ok(()) => cache_vault_master_key(existing_key),
        Err(_) => unlock_with_passphrase(
            master_key,
            "系统钥匙串中的本地加密密钥无法解开现有 vault，请输入启动密钥。",
        ),
    }
}

fn store_secret(kind: &str, id: &str, value: &str) -> Result<(), String> {
    default_vault().store(kind, id, value)
}

fn get_secret(kind: &str, id: &str) -> Result<String, SecretError> {
    let vault = default_vault();
    let legacy = OsLegacySecretBackend;
    get_secret_with_backends(&vault, &legacy, kind, id)
}

fn delete_secret(kind: &str, id: &str) -> Result<(), String> {
    default_vault().delete(kind, id)
}

fn secret_account(kind: &str, id: &str) -> String {
    format!("{}:{}", kind, id)
}

fn get_secret_with_backends(
    vault: &LocalSecretVault,
    legacy: &impl LegacySecretBackend,
    kind: &str,
    id: &str,
) -> Result<String, SecretError> {
    match vault.lookup(kind, id)? {
        VaultLookup::Found(value) => Ok(value),
        VaultLookup::Deleted => Err(SecretError::Missing),
        VaultLookup::Missing => {
            let legacy_value = legacy.get(kind, id)?;
            vault.store(kind, id, &legacy_value).map_err(|e| {
                SecretError::Backend(format!("旧凭据迁移到本地加密存储失败: {}", e))
            })?;
            Ok(legacy_value)
        }
    }
}

fn default_vault() -> LocalSecretVault {
    LocalSecretVault::new(default_vault_dir().join(VAULT_FILE_NAME))
}

fn default_vault_path() -> PathBuf {
    default_vault_dir().join(VAULT_FILE_NAME)
}

fn legacy_vault_key_path() -> PathBuf {
    default_vault_path().with_extension(LEGACY_VAULT_KEY_EXTENSION)
}

fn default_vault_dir() -> PathBuf {
    #[cfg(test)]
    {
        if let Ok(dir) = TEST_VAULT_DIR.lock() {
            if let Some(path) = dir.as_ref() {
                return path.clone();
            }
        }
    }
    if let Some(path) = LOCAL_VAULT_DIR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        return path.clone();
    }
    if let Ok(path) = std::env::var("OPSBATCH_APP_DATA_DIR") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    crate::paths::run_data_dir()
}

fn current_vault_master_key() -> Result<[u8; 32], SecretError> {
    VAULT_MASTER_KEY
        .lock()
        .map_err(|_| SecretError::Backend("本地加密密钥缓存锁已损坏".to_string()))?
        .ok_or(SecretError::Locked)
}

fn cache_vault_master_key(key: &[u8; 32]) -> Result<(), String> {
    let mut cached = VAULT_MASTER_KEY
        .lock()
        .map_err(|_| "本地加密密钥缓存锁已损坏".to_string())?;
    if let Some(mut old) = cached.replace(*key) {
        old.zeroize();
    }
    Ok(())
}

// Key derivation matches Tauri 0.x (`opsbatch-local-vault-master-key-v1` + SHA-256) so
// vaults remain interchangeable across both builds.
fn derive_master_key_from_passphrase(passphrase: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"opsbatch-local-vault-master-key-v1");
    hasher.update(passphrase.as_bytes());
    hasher.finalize().into()
}

fn validate_vault_key_with_guard(key: &[u8; 32]) -> Result<(), String> {
    let vault_path = default_vault_path();
    if !vault_path.exists() {
        return Ok(());
    }

    let text =
        fs::read_to_string(&vault_path).map_err(|e| format!("本地加密存储读取失败: {}", e))?;
    if text.trim().is_empty() {
        return Ok(());
    }

    let vault: VaultFile =
        serde_json::from_str(&text).map_err(|e| format!("本地加密存储格式无效: {}", e))?;
    let Some((account, entry)) = vault.entries.iter().next() else {
        return Ok(());
    };

    decrypt_with_key(account, &entry.encrypted, key)
        .map(|mut plaintext| plaintext.zeroize())
        .map_err(|_| "本地加密密钥无法解开现有 vault，请检查输入或系统钥匙串记录。".to_string())
}

fn validate_vault_key(key: &[u8; 32]) -> Result<(), String> {
    let _guard = VAULT_FILE_LOCK
        .lock()
        .map_err(|_| "本地加密存储锁已损坏".to_string())?;
    validate_vault_key_with_guard(key)
}

/// 在单次 `VAULT_FILE_LOCK` 临界区内完成旧密钥校验与全量重加密，避免拆锁窗口下的并发写竞态。
fn validate_and_reencrypt_vault_locked(
    setup_key: &[u8; 32],
    new_key: &[u8; 32],
) -> Result<(), String> {
    let _guard = VAULT_FILE_LOCK
        .lock()
        .map_err(|_| "本地加密存储锁已损坏".to_string())?;
    if validate_vault_key_with_guard(setup_key).is_ok() {
        if setup_key == new_key {
            return Ok(());
        }
        let vault = default_vault();
        let mut vault_file = vault.read_vault_locked().map_err(String::from)?;
        if vault_file.entries.is_empty() {
            return Ok(());
        }
        for (account, entry) in vault_file.entries.iter_mut() {
            let plaintext = Zeroizing::new(
                decrypt_with_key(account, &entry.encrypted, setup_key).map_err(|_| {
                    "旧本地加密密钥无法解开现有 vault，请检查输入或系统钥匙串记录。".to_string()
                })?,
            );
            entry.encrypted = vault.encrypt_value(account, &plaintext, new_key)?;
        }
        vault.write_vault_locked(&vault_file)
    } else {
        validate_vault_key_with_guard(new_key)
    }
}

fn decrypt_with_key(account: &str, encrypted: &str, key: &[u8; 32]) -> Result<String, SecretError> {
    let data = BASE64
        .decode(encrypted)
        .map_err(|e| SecretError::Backend(format!("本地加密存储解码失败: {}", e)))?;
    if data.len() < 12 {
        return Err(SecretError::Backend("本地加密存储数据长度无效".to_string()));
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| SecretError::Backend(format!("本地加密存储初始化失败: {}", e)))?;
    let nonce = Nonce::<Aes256Gcm>::try_from(&data[..12])
        .map_err(|_| SecretError::Backend("本地加密存储 nonce 长度无效".to_string()))?;
    let plaintext = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &data[12..],
                aad: account.as_bytes(),
            },
        )
        .map_err(|e| SecretError::Backend(format!("本地加密存储解密失败: {}", e)))?;
    String::from_utf8(plaintext)
        .map_err(|e| SecretError::Backend(format!("本地加密存储 UTF-8 解码失败: {}", e)))
}

#[allow(clippy::needless_return)] // cfg(test)/cfg(not(test)) 分支下，test 构建去掉后半块后需显式 return 才不退化为单元值
fn read_system_vault_master_key() -> Result<Option<SystemVaultMasterKey>, KeyringProblem> {
    #[cfg(test)]
    {
        return test_system_keyring_get();
    }

    #[cfg(not(test))]
    {
        let account = secret_account(KEY_LOCAL_VAULT_MASTER_KEY, "default");
        let entry = Entry::new(system_keychain_service(), &account)
            .map_err(|e| KeyringProblem::Unavailable(format!("keyring 创建失败: {e}")))?;
        match entry.get_password() {
            Ok(encoded) => decode_system_vault_master_key(&encoded)
                .map(Some)
                .map_err(KeyringProblem::BadItem),
            Err(KeyringError::NoEntry) => {
                read_legacy_system_vault_master_key().map_err(KeyringProblem::Failed)
            }
            Err(e) => Err(KeyringProblem::Unavailable(e.to_string())),
        }
    }
}

#[allow(clippy::needless_return)] // 同 read_system_vault_master_key：cfg 分支需显式 return
fn write_system_vault_master_key(key: &[u8; 32]) -> Result<(), String> {
    #[cfg(test)]
    {
        return test_system_keyring_set(&encode_system_vault_master_key(key));
    }

    #[cfg(not(test))]
    {
        let account = secret_account(KEY_LOCAL_VAULT_MASTER_KEY, "default");
        let entry = Entry::new(system_keychain_service(), &account)
            .map_err(|e| format!("keyring 创建失败: {}", e))?;
        entry
            .set_password(&encode_system_vault_master_key(key))
            .map_err(|e| format!("系统钥匙串保存失败: {}", e))
    }
}

/// Puts the key into the system keychain so the next start unlocks by itself. Unlocking does not depend on it: a
/// keychain that refuses the write only means the startup password is asked again.
fn remember_system_vault_master_key(key: &[u8; 32]) {
    if let Err(err) = write_system_vault_master_key(key) {
        log::warn!("remember system vault master key failed: {err}");
    }
}

fn read_legacy_system_vault_master_key() -> Result<Option<SystemVaultMasterKey>, String> {
    if !legacy_vault_key_path().exists() {
        return Ok(None);
    }
    read_legacy_vault_key().map(|mut key| {
        let out = Some(SystemVaultMasterKey {
            key: *key,
            needs_user_setup: true,
        });
        key.zeroize();
        out
    })
}

fn read_legacy_vault_key() -> Result<Zeroizing<[u8; 32]>, String> {
    let encoded = Zeroizing::new(
        fs::read_to_string(legacy_vault_key_path())
            .map_err(|e| format!("旧本地加密密钥读取失败: {}", e))?,
    );
    decode_master_key(&encoded)
}

fn delete_legacy_vault_key_file() -> Result<(), String> {
    let path = legacy_vault_key_path();
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("旧本地加密密钥删除失败: {}", error)),
    }
}

fn encode_system_vault_master_key(key: &[u8; 32]) -> Zeroizing<String> {
    Zeroizing::new(format!(
        "{}{}",
        SYSTEM_VAULT_MASTER_KEY_PREFIX,
        BASE64.encode(key)
    ))
}

fn decode_system_vault_master_key(encoded: &str) -> Result<SystemVaultMasterKey, String> {
    let trimmed = encoded.trim();
    if let Some(value) = trimmed.strip_prefix(SYSTEM_VAULT_MASTER_KEY_PREFIX) {
        return decode_system_keyring_master_key(value);
    }
    decode_system_keyring_master_key(trimmed)
}

fn decode_system_keyring_master_key(encoded: &str) -> Result<SystemVaultMasterKey, String> {
    decode_master_key(encoded).map(|mut key| {
        let out = SystemVaultMasterKey {
            key: *key,
            needs_user_setup: false,
        };
        key.zeroize();
        out
    })
}

fn decode_master_key(encoded: &str) -> Result<Zeroizing<[u8; 32]>, String> {
    let bytes = Zeroizing::new(
        BASE64
            .decode(encoded.trim())
            .map_err(|e| format!("系统钥匙串密钥格式无效: {}", e))?,
    );
    let arr: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| "系统钥匙串密钥长度无效".to_string())?;
    Ok(Zeroizing::new(arr))
}

#[cfg(test)]
fn test_system_keyring_get() -> Result<Option<SystemVaultMasterKey>, KeyringProblem> {
    TEST_SYSTEM_KEYRING_READS.fetch_add(1, Ordering::SeqCst);
    if let TestKeyringMode::Down(detail) = test_keyring_mode() {
        return Err(KeyringProblem::Unavailable(detail));
    }
    let value = TEST_SYSTEM_KEYRING_VALUE
        .lock()
        .map_err(|_| KeyringProblem::Failed("测试系统钥匙串锁已损坏".to_string()))?
        .clone();
    if let Some(value) = value {
        return decode_system_vault_master_key(&value)
            .map(Some)
            .map_err(KeyringProblem::BadItem);
    }
    read_legacy_system_vault_master_key().map_err(KeyringProblem::Failed)
}

#[cfg(test)]
fn test_keyring_mode() -> TestKeyringMode {
    TEST_SYSTEM_KEYRING_MODE
        .lock()
        .map(|m| m.clone())
        .unwrap_or(TestKeyringMode::Working)
}

#[cfg(test)]
fn set_test_keyring_mode_for_tests(mode: TestKeyringMode) {
    if let Ok(mut current) = TEST_SYSTEM_KEYRING_MODE.lock() {
        *current = mode;
    }
}

#[cfg(test)]
fn raw_test_system_keyring_get() -> Result<Option<String>, String> {
    TEST_SYSTEM_KEYRING_VALUE
        .lock()
        .map_err(|_| "测试系统钥匙串锁已损坏".to_string())
        .map(|value| value.clone())
}

#[cfg(test)]
fn test_system_keyring_set(encoded: &str) -> Result<(), String> {
    if let TestKeyringMode::Down(_) | TestKeyringMode::ReadOnly = test_keyring_mode() {
        return Err("系统钥匙串保存失败: 测试钥匙串拒绝写入".to_string());
    }
    let mut value = TEST_SYSTEM_KEYRING_VALUE
        .lock()
        .map_err(|_| "测试系统钥匙串锁已损坏".to_string())?;
    *value = Some(encoded.to_string());
    Ok(())
}

#[cfg(test)]
fn clear_cached_vault_key_for_tests() {
    if let Ok(mut key) = VAULT_MASTER_KEY.lock() {
        if let Some(mut old) = key.take() {
            old.zeroize();
        }
    }
    clear_vault_cache();
    if let Ok(mut value) = TEST_SYSTEM_KEYRING_VALUE.lock() {
        *value = None;
    }
    set_test_keyring_mode_for_tests(TestKeyringMode::Working);
    clear_mock_system_keyring_reads_for_tests();
}

#[cfg(test)]
fn set_test_vault_dir_for_tests(path: Option<PathBuf>) {
    if let Ok(mut dir) = TEST_VAULT_DIR.lock() {
        *dir = path;
    }
    clear_vault_cache();
}

#[cfg(test)]
fn unlock_local_vault_for_tests(key: [u8; 32]) {
    cache_vault_master_key(&key).expect("cache test vault key");
}

#[cfg(test)]
fn store_mock_system_keyring_key_for_tests(key: [u8; 32]) {
    test_system_keyring_set(&encode_system_vault_master_key(&key)).expect("store test keyring key");
}

#[cfg(test)]
fn store_mock_legacy_system_keyring_key_for_tests(key: [u8; 32]) {
    test_system_keyring_set(&BASE64.encode(key)).expect("store test keyring key");
}

#[cfg(test)]
fn clear_mock_system_keyring_reads_for_tests() {
    TEST_SYSTEM_KEYRING_READS.store(0, Ordering::SeqCst);
}

#[cfg(test)]
fn mock_system_keyring_read_count_for_tests() -> usize {
    TEST_SYSTEM_KEYRING_READS.load(Ordering::SeqCst)
}

fn new_nonce() -> [u8; 12] {
    Nonce::<Aes256Gcm>::generate().into()
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("目录创建失败: {}", e))?;
    }

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("vault");
    let temp_path = path.with_file_name(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);

    let write_res = (|| -> Result<(), String> {
        let mut file = options
            .open(&temp_path)
            .map_err(|e| format!("文件写入失败: {}", e))?;
        file.write_all(bytes)
            .map_err(|e| format!("文件写入失败: {}", e))?;
        file.sync_all()
            .map_err(|e| format!("文件同步失败: {}", e))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("文件替换失败: {}", err));
    }
    Ok(())
}

fn legacy_get_secret(account: &str) -> Result<String, SecretError> {
    #[cfg(target_os = "macos")]
    {
        macos_get_secret(account)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let entry = Entry::new(system_keychain_service(), account)
            .map_err(|e| SecretError::Backend(format!("keyring 创建失败: {}", e)))?;
        entry.get_password().map_err(|e| match e {
            KeyringError::NoEntry => SecretError::Missing,
            KeyringError::NoStorageAccess(_) => {
                SecretError::Backend(format!("keyring 读取失败（安全存储不可访问）: {}", e))
            }
            _ => SecretError::Backend(format!("keyring 读取失败: {}", e)),
        })
    }
}

#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

#[cfg(target_os = "macos")]
fn map_macos_keychain_error(error: security_framework::base::Error) -> SecretError {
    // 直接比较 OSStatus，避免依赖受系统语言影响的本地化错误文案（例如中文系统返回“在钥匙串中找不到指定的项。”）。
    if error.code() == ERR_SEC_ITEM_NOT_FOUND {
        SecretError::Missing
    } else {
        SecretError::Backend(format!(
            "macOS keychain 读取失败 (code={}): {}",
            error.code(),
            error
        ))
    }
}

#[cfg(target_os = "macos")]
fn macos_keychain() -> Result<SecKeychain, String> {
    SecKeychain::default_for_domain(SecPreferencesDomain::User)
        .map_err(|e| format!("macOS keychain 打开失败 (code={}): {}", e.code(), e))
}

#[cfg(target_os = "macos")]
fn macos_get_secret(account: &str) -> Result<String, SecretError> {
    let keychain = macos_keychain().map_err(SecretError::Backend)?;
    let (password, _) =
        find_generic_password(Some(&[keychain]), system_keychain_service(), account)
            .map_err(map_macos_keychain_error)?;
    String::from_utf8(password.to_vec())
        .map_err(|e| SecretError::Backend(format!("macOS keychain UTF-8 解码失败: {}", e)))
}

pub fn store_api_key(provider: &str, api_key: &str) -> Result<(), String> {
    store_secret(KEY_API_KEY, provider, api_key)
}

pub fn get_api_key(provider: &str) -> Result<String, SecretError> {
    get_secret(KEY_API_KEY, provider)
}

/// 检查指定键是否存在于本地加密 Vault（仅检索索引，不触发 AES-GCM 解密；未命中时回退检查旧系统钥匙串）。
pub fn has_api_key(provider: &str) -> bool {
    match default_vault().entry_state(KEY_API_KEY, provider) {
        Ok(EntryState::Present) => true,
        Ok(EntryState::Deleted) => false,
        Ok(EntryState::Missing) => get_api_key(provider).is_ok(),
        Err(_) => false,
    }
}

pub fn delete_api_key(provider: &str) -> Result<(), String> {
    delete_secret(KEY_API_KEY, provider)
}

pub fn store_host_password(host_id: &str, value: &str) -> Result<(), String> {
    store_secret(KEY_HOST_PASSWORD, host_id, value)
}

pub fn get_host_password(host_id: &str) -> Result<String, SecretError> {
    get_secret(KEY_HOST_PASSWORD, host_id)
}

pub fn host_password_debug_label(host_id: &str) -> String {
    format!(
        "service={} account={}",
        system_keychain_service(),
        secret_account(KEY_HOST_PASSWORD, host_id)
    )
}

pub fn delete_host_password(host_id: &str) -> Result<(), String> {
    delete_secret(KEY_HOST_PASSWORD, host_id)
}

pub fn store_host_private_key(host_id: &str, value: &str) -> Result<(), String> {
    store_secret(KEY_HOST_PRIVATE_KEY, host_id, value)
}

pub fn get_host_private_key(host_id: &str) -> Result<String, SecretError> {
    get_secret(KEY_HOST_PRIVATE_KEY, host_id)
}

pub fn delete_host_private_key(host_id: &str) -> Result<(), String> {
    delete_secret(KEY_HOST_PRIVATE_KEY, host_id)
}

pub fn store_host_vnc_password(host_id: &str, value: &str) -> Result<(), String> {
    store_secret(KEY_HOST_VNC_PASSWORD, host_id, value)
}

pub fn get_host_vnc_password(host_id: &str) -> Result<String, SecretError> {
    get_secret(KEY_HOST_VNC_PASSWORD, host_id)
}

pub fn delete_host_vnc_password(host_id: &str) -> Result<(), String> {
    delete_secret(KEY_HOST_VNC_PASSWORD, host_id)
}

pub fn store_host_proxy_password(host_id: &str, value: &str) -> Result<(), String> {
    store_secret(KEY_HOST_PROXY_PASSWORD, host_id, value)
}

pub fn get_host_proxy_password(host_id: &str) -> Result<String, SecretError> {
    get_secret(KEY_HOST_PROXY_PASSWORD, host_id)
}

pub fn delete_host_proxy_password(host_id: &str) -> Result<(), String> {
    delete_secret(KEY_HOST_PROXY_PASSWORD, host_id)
}

pub fn store_github_token(repo_id: &str, value: &str) -> Result<(), String> {
    store_secret(KEY_GITHUB_TOKEN, repo_id, value)
}

pub fn get_github_token(repo_id: &str) -> Result<String, SecretError> {
    get_secret(KEY_GITHUB_TOKEN, repo_id)
}

pub fn delete_github_token(repo_id: &str) -> Result<(), String> {
    delete_secret(KEY_GITHUB_TOKEN, repo_id)
}

pub fn store_ssh_host_key(host_id: &str, fingerprint: &str) -> Result<(), String> {
    store_secret(KEY_SSH_HOST_KEY, host_id, fingerprint)
}

pub fn get_ssh_host_key(host_id: &str) -> Result<String, SecretError> {
    get_secret(KEY_SSH_HOST_KEY, host_id)
}

pub fn delete_ssh_host_key(host_id: &str) -> Result<(), String> {
    delete_secret(KEY_SSH_HOST_KEY, host_id)
}

/// 单次写盘与单次 fsync 批量删除指定主机的全部关联密钥条目。
pub fn delete_host_secrets(host_id: &str, endpoint_host_key: Option<&str>) -> Result<(), String> {
    let mut items = Vec::with_capacity(6);
    items.push((KEY_HOST_PASSWORD, host_id));
    items.push((KEY_HOST_PRIVATE_KEY, host_id));
    items.push((KEY_HOST_VNC_PASSWORD, host_id));
    items.push((KEY_HOST_PROXY_PASSWORD, host_id));
    items.push((KEY_SSH_HOST_KEY, host_id));
    if let Some(ep_key) = endpoint_host_key {
        items.push((KEY_SSH_HOST_KEY, ep_key));
    }
    default_vault().delete_batch(&items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    static TEST_GUARD: Mutex<()> = Mutex::new(());

    fn temp_vault_path(name: &str) -> std::path::PathBuf {
        let unique = format!(
            "opsbatch-vault-{}-{}.json",
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    fn temp_vault_dir(name: &str) -> std::path::PathBuf {
        let unique = format!(
            "opsbatch-vault-dir-{}-{}",
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_keychain_error_uses_osstatus_code_instead_of_localized_text() {
        let missing = map_macos_keychain_error(security_framework::base::Error::from_code(
            ERR_SEC_ITEM_NOT_FOUND,
        ));
        assert_eq!(missing, SecretError::Missing);

        for code in [-25293, -128] {
            let err = map_macos_keychain_error(security_framework::base::Error::from_code(code));
            match err {
                SecretError::Backend(msg) => {
                    assert!(
                        msg.contains(&format!("code={code}")),
                        "expected error code in message: {msg}"
                    );
                }
                other => panic!("expected SecretError::Backend for code {code}, got {other:?}"),
            }
        }
    }

    #[test]
    fn local_vault_round_trips_without_storing_plaintext() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        unlock_local_vault_for_tests([3; 32]);
        let path = temp_vault_path("round-trip");
        let vault = LocalSecretVault::new(path.clone());

        vault
            .store("host_password", "host-a", "sensitive-password")
            .expect("store");

        let stored = std::fs::read_to_string(&path).expect("vault file");
        assert!(!stored.contains("sensitive-password"));
        assert_eq!(
            "sensitive-password",
            vault.get("host_password", "host-a").expect("get")
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn local_vault_reports_missing_secret() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        unlock_local_vault_for_tests([4; 32]);
        let path = temp_vault_path("missing");
        let vault = LocalSecretVault::new(path.clone());

        assert_eq!(
            SecretError::Missing,
            vault.get("host_password", "missing").unwrap_err()
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fallback_secret_is_migrated_into_local_vault() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        unlock_local_vault_for_tests([5; 32]);
        let path = temp_vault_path("fallback");
        let vault = LocalSecretVault::new(path.clone());
        let legacy = MemoryLegacySecretBackend::new();
        legacy.store("host_password", "host-a", "legacy-password");

        let first = get_secret_with_backends(&vault, &legacy, "host_password", "host-a")
            .expect("fallback get");
        assert_eq!("legacy-password", first);
        assert_eq!(
            "legacy-password",
            vault.get("host_password", "host-a").expect("migrated")
        );

        legacy.clear();
        let second = get_secret_with_backends(&vault, &legacy, "host_password", "host-a")
            .expect("local get");
        assert_eq!("legacy-password", second);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn local_vault_requires_unlock_before_use() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let path = temp_vault_path("locked");
        let vault = LocalSecretVault::new(path.clone());

        assert!(vault.store("host_password", "host-a", "secret").is_err());
        assert!(matches!(
            vault.get("host_password", "host-a"),
            Err(SecretError::Locked)
        ));
        assert!(matches!(
            vault.delete("host_password", "host-a"),
            Err(message) if is_locked_error_message(&message)
        ));
        assert!(matches!(
            vault.has_delete_marker("host_password", "host-a"),
            Err(SecretError::Locked)
        ));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn local_vault_uses_cached_key_after_unlock() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let path = temp_vault_path("unlocked");
        let vault = LocalSecretVault::new(path.clone());

        unlock_local_vault_for_tests([7; 32]);
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");
        clear_mock_system_keyring_reads_for_tests();

        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));
        assert_eq!(0, mock_system_keyring_read_count_for_tests());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn vault_cache_invalidates_when_file_replaced_externally() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("cache-invalidation");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests([15; 32]);

        let vault = default_vault();
        vault
            .store("ai_api_key", "acc-1", "secret-v1")
            .expect("store v1");
        assert!(has_api_key("acc-1"));
        assert!(!has_api_key("acc-missing"));

        // 删除文件模拟外部变更，确认缓存能立即感知失效
        std::fs::remove_file(dir.join(VAULT_FILE_NAME)).expect("remove vault file");
        assert_eq!(
            SecretError::Missing,
            vault.get("ai_api_key", "acc-1").unwrap_err()
        );
        assert!(!has_api_key("acc-1"));

        let _ = std::fs::remove_dir_all(dir);
        set_test_vault_dir_for_tests(None);
    }

    #[test]
    fn delete_host_secrets_removes_all_entries_in_one_batch() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("delete-batch");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests([17; 32]);

        store_host_password("h1", "pw").expect("pw");
        store_host_private_key("h1", "key").expect("key");
        store_host_vnc_password("h1", "vnc").expect("vnc");
        store_host_proxy_password("h1", "proxy").expect("proxy");
        store_ssh_host_key("h1", "fp1").expect("fp1");
        store_ssh_host_key("ep-h1", "fp2").expect("fp2");

        delete_host_secrets("h1", Some("ep-h1")).expect("batch delete");

        assert!(matches!(get_host_password("h1"), Err(SecretError::Missing)));
        assert!(matches!(
            get_host_private_key("h1"),
            Err(SecretError::Missing)
        ));
        assert!(matches!(
            get_host_vnc_password("h1"),
            Err(SecretError::Missing)
        ));
        assert!(matches!(
            get_host_proxy_password("h1"),
            Err(SecretError::Missing)
        ));
        assert!(matches!(get_ssh_host_key("h1"), Err(SecretError::Missing)));
        assert!(matches!(
            get_ssh_host_key("ep-h1"),
            Err(SecretError::Missing)
        ));

        let _ = std::fs::remove_dir_all(dir);
        set_test_vault_dir_for_tests(None);
    }

    #[test]
    fn host_vnc_and_proxy_passwords_round_trip_through_local_vault() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("embedded-host-secrets");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests([9; 32]);

        store_host_vnc_password("host-a", "vnc-secret").expect("store vnc");
        store_host_proxy_password("host-a", "proxy-secret").expect("store proxy");

        assert_eq!(
            "vnc-secret",
            get_host_vnc_password("host-a").expect("get vnc")
        );
        assert_eq!(
            "proxy-secret",
            get_host_proxy_password("host-a").expect("get proxy")
        );

        let _ = std::fs::remove_dir_all(dir);
        set_test_vault_dir_for_tests(None);
    }

    #[test]
    fn unlock_local_vault_reads_system_keyring_once_when_present() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        store_mock_system_keyring_key_for_tests([11; 32]);

        unlock_local_vault(None).expect("unlock");
        assert!(is_local_vault_unlocked());
        assert_eq!(1, mock_system_keyring_read_count_for_tests());

        let path = temp_vault_path("system-keyring");
        let vault = LocalSecretVault::new(path.clone());
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");
        clear_mock_system_keyring_reads_for_tests();
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));
        assert_eq!(0, mock_system_keyring_read_count_for_tests());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unlock_local_vault_requires_passphrase_when_system_keyring_missing() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();

        let error = unlock_local_vault(None).unwrap_err();
        assert!(error.contains("本地加密密钥不存在"));

        unlock_local_vault(Some("startup-secret".to_string())).expect("unlock");
        assert!(is_local_vault_unlocked());

        let path = temp_vault_path("passphrase");
        let vault = LocalSecretVault::new(path.clone());
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unlock_local_vault_requires_passphrase_when_only_legacy_key_file_exists() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("legacy-key-only");
        let path = dir.join(VAULT_FILE_NAME);
        let vault = LocalSecretVault::new(path.clone());
        let legacy_key_path = dir
            .join(VAULT_FILE_NAME)
            .with_extension(LEGACY_VAULT_KEY_EXTENSION);
        let legacy_key = [42; 32];

        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests(legacy_key);
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");
        clear_cached_vault_key_for_tests();
        std::fs::write(&legacy_key_path, BASE64.encode(legacy_key)).expect("legacy key");

        let error = unlock_local_vault(None).unwrap_err();
        assert!(error.contains("本地加密密钥不存在"));
        assert!(!is_local_vault_unlocked());
        assert_eq!(None, raw_test_system_keyring_get().expect("test keyring"));

        unlock_local_vault(Some("startup-secret".to_string())).expect("unlock");
        assert!(is_local_vault_unlocked());
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));
        assert!(raw_test_system_keyring_get()
            .expect("raw test keyring")
            .expect("stored key")
            .starts_with(SYSTEM_VAULT_MASTER_KEY_PREFIX));
        assert!(!legacy_key_path.exists());

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(legacy_key_path);
        let _ = std::fs::remove_dir(dir);
        set_test_vault_dir_for_tests(None);
    }

    #[test]
    fn unlock_local_vault_falls_back_to_passphrase_when_legacy_key_file_is_stale() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("stale-legacy-key");
        let path = dir.join(VAULT_FILE_NAME);
        let vault = LocalSecretVault::new(path.clone());
        let passphrase = "startup-secret";
        let correct_key = derive_master_key_from_passphrase(passphrase);
        let stale_legacy_key = [88; 32];
        let legacy_key_path = dir
            .join(VAULT_FILE_NAME)
            .with_extension(LEGACY_VAULT_KEY_EXTENSION);

        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests(correct_key);
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");

        clear_cached_vault_key_for_tests();
        std::fs::write(&legacy_key_path, BASE64.encode(stale_legacy_key)).expect("legacy key");

        let error = unlock_local_vault(None).unwrap_err();
        assert!(error.contains("本地加密密钥不存在"));
        assert!(!is_local_vault_unlocked());

        unlock_local_vault(Some(passphrase.to_string())).expect("unlock");
        assert!(is_local_vault_unlocked());
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));
        assert!(raw_test_system_keyring_get()
            .expect("raw test keyring")
            .expect("stored key")
            .starts_with(SYSTEM_VAULT_MASTER_KEY_PREFIX));
        assert!(!legacy_key_path.exists());

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(legacy_key_path);
        let _ = std::fs::remove_dir(dir);
        set_test_vault_dir_for_tests(None);
    }

    #[test]
    fn unlock_local_vault_uses_legacy_raw_key_when_system_keyring_has_one() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("legacy-keyring");
        let path = dir.join(VAULT_FILE_NAME);
        let vault = LocalSecretVault::new(path.clone());
        let legacy_key = [77; 32];

        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests(legacy_key);
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");

        clear_cached_vault_key_for_tests();
        store_mock_legacy_system_keyring_key_for_tests(legacy_key);

        unlock_local_vault(None).expect("unlock");
        assert!(is_local_vault_unlocked());
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));
        assert_eq!(1, mock_system_keyring_read_count_for_tests());

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir(dir);
        set_test_vault_dir_for_tests(None);
    }

    #[test]
    fn unlock_local_vault_allows_passphrase_recovery_when_system_keyring_key_is_stale() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("stale-keyring");
        let path = dir.join(VAULT_FILE_NAME);
        let vault = LocalSecretVault::new(path.clone());
        let passphrase = "startup-secret";
        let correct_key = derive_master_key_from_passphrase(passphrase);

        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests(correct_key);
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");

        clear_cached_vault_key_for_tests();
        store_mock_system_keyring_key_for_tests([99; 32]);

        let error = unlock_local_vault(None).unwrap_err();
        assert!(error.contains("系统钥匙串中的本地加密密钥无法解开现有 vault"));

        unlock_local_vault(Some(passphrase.to_string())).expect("recover unlock");
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir(dir);
        set_test_vault_dir_for_tests(None);
    }

    /// A vault directory with one secret in it, encrypted under `passphrase`, and nothing cached or in the keychain.
    fn vault_dir_with_secret(name: &str, passphrase: &str) -> std::path::PathBuf {
        let dir = temp_vault_dir(name);
        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        unlock_local_vault_for_tests(derive_master_key_from_passphrase(passphrase));
        default_vault()
            .store("host_password", "host-a", "secret")
            .expect("store");
        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        dir
    }

    fn remove_vault_dir(dir: std::path::PathBuf) {
        let _ = std::fs::remove_dir_all(dir);
        set_test_vault_dir_for_tests(None);
    }

    #[test]
    fn a_missing_keychain_asks_for_the_startup_password_and_still_unlocks() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = vault_dir_with_secret("keychain-down", "startup-secret");
        set_test_keyring_mode_for_tests(TestKeyringMode::Down("no Secret Service".to_string()));

        // asked for the password, with the reason (the dialog turns this into the password form)
        let error = unlock_local_vault(None).unwrap_err();
        assert!(
            error.contains(KEYCHAIN_UNAVAILABLE) && error.contains("no Secret Service"),
            "{error}"
        );
        assert!(!is_local_vault_unlocked());
        // a wrong password does not open the vault
        let error = unlock_local_vault(Some("wrong".to_string())).unwrap_err();
        assert!(error.contains("无法解开现有 vault"), "{error}");
        assert!(!is_local_vault_unlocked());
        // the right one does, although nothing can be stored in the keychain
        unlock_local_vault(Some("startup-secret".to_string())).expect("unlock without a keychain");
        assert!(is_local_vault_unlocked());
        assert_eq!(
            "secret",
            get_secret("host_password", "host-a").expect("the vault opens")
        );
        assert_eq!(
            None,
            raw_test_system_keyring_get().unwrap(),
            "nothing was written to the keychain"
        );
        // and the next start asks again
        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        set_test_keyring_mode_for_tests(TestKeyringMode::Down("no Secret Service".to_string()));
        assert!(unlock_local_vault(None)
            .unwrap_err()
            .contains(KEYCHAIN_UNAVAILABLE));

        remove_vault_dir(dir);
    }

    #[test]
    fn a_new_vault_can_be_set_up_without_a_keychain() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("keychain-down-new");
        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        set_test_keyring_mode_for_tests(TestKeyringMode::Down("denied".to_string()));

        unlock_local_vault(Some("first-password".to_string())).expect("set up and unlock");
        store_secret("host_password", "host-a", "kept").expect("store");
        assert_eq!("kept", get_secret("host_password", "host-a").unwrap());
        // the next start, with the same password, reads it back
        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        set_test_keyring_mode_for_tests(TestKeyringMode::Down("denied".to_string()));
        assert!(unlock_local_vault(Some("other".to_string())).is_err());
        unlock_local_vault(Some("first-password".to_string())).expect("unlock again");
        assert_eq!("kept", get_secret("host_password", "host-a").unwrap());

        remove_vault_dir(dir);
    }

    #[test]
    fn a_keychain_that_refuses_writes_does_not_stop_the_first_unlock() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("keychain-read-only");
        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        set_test_keyring_mode_for_tests(TestKeyringMode::ReadOnly);

        assert!(unlock_local_vault(None)
            .unwrap_err()
            .contains("本地加密密钥不存在"));
        unlock_local_vault(Some("pw".to_string()))
            .expect("unlock although the key cannot be remembered");
        assert!(is_local_vault_unlocked());
        assert_eq!(None, raw_test_system_keyring_get().unwrap());

        remove_vault_dir(dir);
    }

    #[test]
    fn a_working_keychain_remembers_the_key_after_a_password_unlock() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = vault_dir_with_secret("keychain-remembers", "startup-secret");
        // the keychain was down at the first start, it works now: the password unlock stores the key ...
        unlock_local_vault(Some("startup-secret".to_string())).expect("unlock");
        assert!(raw_test_system_keyring_get().unwrap().is_some());
        // ... and the start after that needs no password
        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        store_mock_system_keyring_key_for_tests(derive_master_key_from_passphrase(
            "startup-secret",
        ));
        unlock_local_vault(None).expect("unlock by itself");
        assert_eq!("secret", get_secret("host_password", "host-a").unwrap());

        remove_vault_dir(dir);
    }

    #[test]
    fn a_garbled_keychain_item_is_replaced_after_the_password() {
        let _guard = TEST_GUARD.lock().expect("test guard");
        clear_cached_vault_key_for_tests();
        let dir = vault_dir_with_secret("keychain-garbled", "startup-secret");
        test_system_keyring_set("not a key at all").expect("plant a bad item");

        let error = unlock_local_vault(None).unwrap_err();
        assert!(
            error.contains("系统钥匙串中的本地加密密钥无法解开现有 vault"),
            "{error}"
        );
        unlock_local_vault(Some("startup-secret".to_string())).expect("recover");
        assert_eq!("secret", get_secret("host_password", "host-a").unwrap());
        let stored = raw_test_system_keyring_get().unwrap().unwrap();
        assert!(
            stored.starts_with(SYSTEM_VAULT_MASTER_KEY_PREFIX),
            "the bad item was overwritten: {stored}"
        );

        remove_vault_dir(dir);
    }

    #[derive(Clone, Default)]
    struct MemoryLegacySecretBackend {
        values: Arc<Mutex<HashMap<String, String>>>,
    }

    impl MemoryLegacySecretBackend {
        fn new() -> Self {
            Self::default()
        }

        fn store(&self, kind: &str, id: &str, value: &str) {
            self.values
                .lock()
                .expect("lock")
                .insert(secret_account(kind, id), value.to_string());
        }

        fn clear(&self) {
            self.values.lock().expect("lock").clear();
        }
    }

    impl LegacySecretBackend for MemoryLegacySecretBackend {
        fn get(&self, kind: &str, id: &str) -> Result<String, SecretError> {
            self.values
                .lock()
                .expect("lock")
                .get(&secret_account(kind, id))
                .cloned()
                .ok_or(SecretError::Missing)
        }
    }
}

/// Verification helpers (`examples/vault_check.rs`): they only work while the keychain service is overridden, so they can
/// never touch the item the Tauri build shares.
#[doc(hidden)]
#[cfg(not(test))]
pub mod verification {
    use super::*;

    fn guard() -> Result<(), String> {
        if system_keychain_service() == SERVICE_NAME {
            return Err(format!("refusing to touch the shared keychain item: set {SERVICE_OVERRIDE_ENV} to a throw-away service name"));
        }
        Ok(())
    }

    /// Overwrites the system master-key item with a random key, which no longer opens the vault ("stale" key).
    pub fn replace_system_master_key_with_random() -> Result<(), String> {
        guard()?;
        let key: Zeroizing<[u8; 32]> =
            Zeroizing::new(aes_gcm::aead::Key::<Aes256Gcm>::generate().into());
        write_system_vault_master_key(&key)
    }

    /// Removes the master-key item of the throw-away service.
    pub fn delete_system_master_key() -> Result<(), String> {
        guard()?;
        let account = secret_account(KEY_LOCAL_VAULT_MASTER_KEY, "default");
        let entry = Entry::new(system_keychain_service(), &account).map_err(|e| e.to_string())?;
        match entry.delete_credential() {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn master_key_account() -> String {
        secret_account(KEY_LOCAL_VAULT_MASTER_KEY, "default")
    }
}
