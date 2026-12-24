use aes_gcm::aead::{Aead, Generate, Nonce, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use argon2::{Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
#[cfg(any(not(target_os = "macos"), not(test)))]
use keyring::{Entry, Error as KeyringError};
use parking_lot::Mutex;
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
use std::sync::OnceLock;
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
const VAULT_FORMAT_VERSION_V2: u8 = 2;
const VAULT_KEY_CHECK_AAD: &[u8] = b"__opsbatch_vault_key_check_v2__";
const VAULT_KEY_CHECK_PLAINTEXT: &str = "opsbatch-vault-key-check-v2-ok";
const VAULT_KDF_ALGORITHM_ARGON2ID: &str = "argon2id";
const VAULT_KDF_SALT_MIN_LEN: usize = 16;
const VAULT_KDF_SALT_MAX_LEN: usize = 32;
const VAULT_KDF_DEFAULT_MEMORY_KIB: u32 = 19 * 1024;
const VAULT_KDF_DEFAULT_ITERATIONS: u32 = 2;
const VAULT_KDF_DEFAULT_PARALLELISM: u32 = 1;
const VAULT_KDF_MIN_MEMORY_KIB: u32 = 8;
const VAULT_KDF_MAX_MEMORY_KIB: u32 = 256 * 1024;
const VAULT_KDF_MAX_ITERATIONS: u32 = 20;
const VAULT_KDF_MAX_PARALLELISM: u32 = 16;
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

/// Argon2id KDF 参数（v2 格式持久化于 Vault 顶层，解析时强制做上下界校验以防恶意参数 OOM）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct VaultKdfParams {
    algorithm: String,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
}

impl VaultKdfParams {
    fn default_argon2id() -> Self {
        Self {
            algorithm: VAULT_KDF_ALGORITHM_ARGON2ID.to_string(),
            memory_kib: VAULT_KDF_DEFAULT_MEMORY_KIB,
            iterations: VAULT_KDF_DEFAULT_ITERATIONS,
            parallelism: VAULT_KDF_DEFAULT_PARALLELISM,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self.algorithm != VAULT_KDF_ALGORITHM_ARGON2ID {
            return Err(format!("不支持的 vault KDF 算法: {}", self.algorithm));
        }
        if self.parallelism == 0 || self.parallelism > VAULT_KDF_MAX_PARALLELISM {
            return Err("vault KDF parallelism 参数超出安全范围".to_string());
        }
        if self.iterations == 0 || self.iterations > VAULT_KDF_MAX_ITERATIONS {
            return Err("vault KDF iterations 参数超出安全范围".to_string());
        }
        let min_mem = VAULT_KDF_MIN_MEMORY_KIB.max(self.parallelism.saturating_mul(8));
        if self.memory_kib < min_mem || self.memory_kib > VAULT_KDF_MAX_MEMORY_KIB {
            return Err("vault KDF memory_kib 参数超出安全范围".to_string());
        }
        Ok(())
    }
}

/// On-disk encrypted secret vault format (version 2 with Argon2id + key_check; reads version 1).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultFile {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf_salt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf_params: Option<VaultKdfParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_check: Option<String>,
    entries: BTreeMap<String, VaultEntry>,
    #[serde(default)]
    deleted: BTreeSet<String>,
}

impl Default for VaultFile {
    fn default() -> Self {
        Self {
            version: VAULT_FORMAT_VERSION_V2,
            kdf_salt: None,
            kdf_params: None,
            key_check: None,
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
    *VAULT_CACHE.lock() = None;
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
        let _guard = VAULT_FILE_LOCK.lock();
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
        // 写入时确保透明升级至 v2 格式并补齐独立 key_check 校验块。
        if vault.version < VAULT_FORMAT_VERSION_V2 {
            vault.version = VAULT_FORMAT_VERSION_V2;
        }
        if vault.key_check.is_none() {
            vault.key_check = Some(encrypt_key_check(&key)?);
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
        let _guard = VAULT_FILE_LOCK.lock();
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
        let _guard = VAULT_FILE_LOCK.lock();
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
        let _guard = VAULT_FILE_LOCK.lock();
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
        let _guard = VAULT_FILE_LOCK.lock();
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
            let cache = VAULT_CACHE.lock();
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

        *VAULT_CACHE.lock() = Some(CachedVault {
            path: self.path.clone(),
            stamp,
            vault: vault.clone(),
        });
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
        let mut cache = VAULT_CACHE.lock();
        if stamp.is_some() {
            *cache = Some(CachedVault {
                path: self.path.clone(),
                stamp,
                vault: vault.clone(),
            });
        } else {
            *cache = None;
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
    let mut cached = VAULT_MASTER_KEY.lock();
    if let Some(mut key) = cached.take() {
        key.zeroize();
    }
}

pub(crate) fn init_local_vault_dir(app_data_dir: PathBuf) -> Result<(), String> {
    fs::create_dir_all(&app_data_dir).map_err(|e| format!("本地加密存储目录创建失败: {}", e))?;
    let _life = VAULT_LIFECYCLE_LOCK.lock();
    *LOCAL_VAULT_DIR.lock() = Some(app_data_dir);
    clear_vault_cache();
    Ok(())
}

pub fn lock_local_vault() {
    let _life = VAULT_LIFECYCLE_LOCK.lock();
    clear_cached_vault_master_key();
    clear_vault_cache();
}

pub fn is_local_vault_unlocked() -> bool {
    VAULT_MASTER_KEY.lock().is_some()
}

pub fn is_locked_error_message(message: &str) -> bool {
    message == SecretError::Locked.to_string()
}

pub fn is_local_vault_unlocked_command() -> bool {
    is_local_vault_unlocked()
}

pub fn unlock_local_vault(master_key: Option<String>) -> Result<(), String> {
    let master_key = master_key.map(Zeroizing::new);
    let _life = VAULT_LIFECYCLE_LOCK.lock();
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

/// Opens the vault with a startup password (v2 Argon2id key derivation with random salt and `key_check`;
/// transparently reads and upgrades v1 SHA-256 vaults). When the system keychain takes the key the next start
/// unlocks by itself; when it does not, the unlock still counts and the password is asked again next time.
fn unlock_with_passphrase(passphrase: Option<&str>, ask: &str) -> Result<(), String> {
    let provided = passphrase
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ask.to_string())?;
    let key = unlock_and_upgrade_with_passphrase_locked(provided)?;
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
    let key = validate_and_reencrypt_vault_locked(setup_key, provided)?;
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
        if let Some(path) = TEST_VAULT_DIR.lock().as_ref() {
            return path.clone();
        }
    }
    if let Some(path) = LOCAL_VAULT_DIR.lock().as_ref() {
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
    VAULT_MASTER_KEY.lock().ok_or(SecretError::Locked)
}

fn cache_vault_master_key(key: &[u8; 32]) -> Result<(), String> {
    let mut cached = VAULT_MASTER_KEY.lock();
    if let Some(mut old) = cached.replace(*key) {
        old.zeroize();
    }
    Ok(())
}

// Legacy v1 key derivation matching Tauri 0.x (`opsbatch-local-vault-master-key-v1` + SHA-256).
// Kept solely to read and transparently upgrade existing v1 vaults to v2 Argon2id.
fn derive_master_key_from_passphrase(passphrase: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"opsbatch-local-vault-master-key-v1");
    hasher.update(passphrase.as_bytes());
    hasher.finalize().into()
}

fn generate_kdf_salt() -> [u8; 32] {
    aes_gcm::aead::Key::<Aes256Gcm>::generate().into()
}

fn decode_kdf_salt(encoded: &str) -> Result<Vec<u8>, String> {
    let salt = BASE64
        .decode(encoded.trim())
        .map_err(|e| format!("vault KDF 盐值解码失败: {e}"))?;
    if !(VAULT_KDF_SALT_MIN_LEN..=VAULT_KDF_SALT_MAX_LEN).contains(&salt.len()) {
        return Err(format!(
            "vault KDF 盐值长度无效: {}（要求 {}-{} 字节）",
            salt.len(),
            VAULT_KDF_SALT_MIN_LEN,
            VAULT_KDF_SALT_MAX_LEN
        ));
    }
    Ok(salt)
}

fn derive_master_key_argon2id(
    passphrase: &str,
    salt: &[u8],
    params: &VaultKdfParams,
) -> Result<Zeroizing<[u8; 32]>, String> {
    params.validate()?;
    if !(VAULT_KDF_SALT_MIN_LEN..=VAULT_KDF_SALT_MAX_LEN).contains(&salt.len()) {
        return Err("vault KDF 盐值长度无效".to_string());
    }
    let argon_params = Argon2Params::new(
        params.memory_kib,
        params.iterations,
        params.parallelism,
        Some(32),
    )
    .map_err(|e| format!("vault Argon2id 参数无效: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Argon2Version::V0x13, argon_params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|e| format!("vault Argon2id 密钥派生失败: {e}"))?;
    Ok(key)
}

fn encrypt_key_check(key: &[u8; 32]) -> Result<String, String> {
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|e| format!("本地加密存储初始化失败: {}", e))?;
    let nonce_bytes = new_nonce();
    let nonce = Nonce::<Aes256Gcm>::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: VAULT_KEY_CHECK_PLAINTEXT.as_bytes(),
                aad: VAULT_KEY_CHECK_AAD,
            },
        )
        .map_err(|e| format!("vault key_check 加密失败: {}", e))?;
    let mut result = nonce_bytes.to_vec();
    result.extend_from_slice(&ciphertext);
    Ok(BASE64.encode(result))
}

fn verify_key_check(key_check: &str, key: &[u8; 32]) -> Result<(), String> {
    let data = BASE64
        .decode(key_check)
        .map_err(|e| format!("vault key_check 解码失败: {e}"))?;
    if data.len() < 12 {
        return Err("vault key_check 数据长度无效".to_string());
    }
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|e| format!("本地加密存储初始化失败: {e}"))?;
    let nonce = Nonce::<Aes256Gcm>::try_from(&data[..12])
        .map_err(|_| "vault key_check nonce 长度无效".to_string())?;
    let mut plaintext = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &data[12..],
                aad: VAULT_KEY_CHECK_AAD,
            },
        )
        .map_err(|_| "本地加密密钥无法解开现有 vault，请检查输入或系统钥匙串记录。".to_string())?;
    let ok = plaintext.as_slice() == VAULT_KEY_CHECK_PLAINTEXT.as_bytes();
    plaintext.zeroize();
    if !ok {
        return Err("本地加密密钥无法解开现有 vault，请检查输入或系统钥匙串记录。".to_string());
    }
    Ok(())
}

/// 校验给定主密钥是否可解开 `vault`（优先校验独立 `key_check` 块，其次校验首个条目）。
fn validate_vault_file_key(vault: &VaultFile, key: &[u8; 32]) -> Result<(), String> {
    if let Some(key_check) = vault.key_check.as_deref() {
        return verify_key_check(key_check, key);
    }
    let Some((account, entry)) = vault.entries.iter().next() else {
        return Ok(());
    };
    decrypt_with_key(account, &entry.encrypted, key)
        .map(|mut plaintext| plaintext.zeroize())
        .map_err(|_| "本地加密密钥无法解开现有 vault，请检查输入或系统钥匙串记录。".to_string())
}

fn read_vault_state_for_unlock(vault_path: &Path) -> Result<Option<VaultFile>, String> {
    if !vault_path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(vault_path).map_err(|e| format!("本地加密存储读取失败: {e}"))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let vault: VaultFile =
        serde_json::from_str(&text).map_err(|e| format!("本地加密存储格式无效: {e}"))?;
    Ok(Some(vault))
}

fn reencrypt_vault_to_v2_argon2id(
    vault: &LocalSecretVault,
    vault_file: &mut VaultFile,
    old_key: &[u8; 32],
    passphrase: &str,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let salt = generate_kdf_salt();
    let params = VaultKdfParams::default_argon2id();
    let new_key = derive_master_key_argon2id(passphrase, &salt, &params)?;

    for (account, entry) in vault_file.entries.iter_mut() {
        let plaintext = Zeroizing::new(
            decrypt_with_key(account, &entry.encrypted, old_key).map_err(|_| {
                "旧本地加密密钥无法解开现有 vault，请检查输入或系统钥匙串记录。".to_string()
            })?,
        );
        entry.encrypted = vault.encrypt_value(account, &plaintext, &new_key)?;
    }
    vault_file.version = VAULT_FORMAT_VERSION_V2;
    vault_file.kdf_salt = Some(BASE64.encode(salt));
    vault_file.kdf_params = Some(params);
    vault_file.key_check = Some(encrypt_key_check(&new_key)?);
    vault.write_vault_locked(vault_file)?;
    Ok(new_key)
}

fn unlock_and_upgrade_with_passphrase_locked(
    passphrase: &str,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let _guard = VAULT_FILE_LOCK.lock();
    let vault = default_vault();
    unlock_and_upgrade_with_passphrase_with_guard(&vault, passphrase)
}

fn unlock_and_upgrade_with_passphrase_with_guard(
    vault: &LocalSecretVault,
    passphrase: &str,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let Some(mut vault_file) = read_vault_state_for_unlock(&vault.path)? else {
        // 全新 vault：立即生成随机盐、Argon2id 主密钥与独立 key_check 落盘，防止后续空库伪解锁。
        let salt = generate_kdf_salt();
        let params = VaultKdfParams::default_argon2id();
        let key = derive_master_key_argon2id(passphrase, &salt, &params)?;
        let fresh = VaultFile {
            version: VAULT_FORMAT_VERSION_V2,
            kdf_salt: Some(BASE64.encode(salt)),
            kdf_params: Some(params),
            key_check: Some(encrypt_key_check(&key)?),
            entries: BTreeMap::new(),
            deleted: BTreeSet::new(),
        };
        vault.write_vault_locked(&fresh)?;
        return Ok(key);
    };

    if vault_file.version >= VAULT_FORMAT_VERSION_V2 {
        if let (Some(salt_b64), Some(params)) =
            (vault_file.kdf_salt.clone(), vault_file.kdf_params.clone())
        {
            let salt = decode_kdf_salt(&salt_b64)?;
            let key = derive_master_key_argon2id(passphrase, &salt, &params)?;
            if vault_file.key_check.is_none() && vault_file.entries.is_empty() {
                return Err(
                    "本地加密存储为空且缺少 key_check 校验块，为防止错误口令覆盖钥匙串已拒绝解锁。"
                        .to_string(),
                );
            }
            validate_vault_file_key(&vault_file, &key)?;
            if vault_file.key_check.is_none() {
                vault_file.key_check = Some(encrypt_key_check(&key)?);
                vault.write_vault_locked(&vault_file)?;
            }
            return Ok(key);
        }
    }

    // 兼容旧版 v1（或缺少 kdf_salt 的 v2）SHA-256 派生，并在验证通过后透明升级至 v2 Argon2id。
    if vault_file.key_check.is_none() && vault_file.entries.is_empty() {
        return Err(
            "本地加密存储为空且缺少 key_check 校验块，为防止错误口令覆盖钥匙串已拒绝解锁。"
                .to_string(),
        );
    }
    let legacy_key = Zeroizing::new(derive_master_key_from_passphrase(passphrase));
    validate_vault_file_key(&vault_file, &legacy_key)?;
    reencrypt_vault_to_v2_argon2id(vault, &mut vault_file, &legacy_key, passphrase)
}

fn validate_vault_key_with_guard(key: &[u8; 32]) -> Result<(), String> {
    let Some(vault) = read_vault_state_for_unlock(&default_vault_path())? else {
        return Ok(());
    };
    validate_vault_file_key(&vault, key)
}

fn validate_vault_key(key: &[u8; 32]) -> Result<(), String> {
    let _guard = VAULT_FILE_LOCK.lock();
    validate_vault_key_with_guard(key)
}

/// 在单次 `VAULT_FILE_LOCK` 临界区内完成旧密钥校验与全量重加密至 v2 Argon2id，避免拆锁窗口下的并发写竞态。
fn validate_and_reencrypt_vault_locked(
    setup_key: &[u8; 32],
    passphrase: &str,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let _guard = VAULT_FILE_LOCK.lock();
    let vault = default_vault();
    if validate_vault_key_with_guard(setup_key).is_ok() {
        let mut vault_file = vault.read_vault_locked().map_err(String::from)?;
        return reencrypt_vault_to_v2_argon2id(&vault, &mut vault_file, setup_key, passphrase);
    }
    unlock_and_upgrade_with_passphrase_with_guard(&vault, passphrase)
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
    String::from_utf8(plaintext).map_err(|e| {
        let utf8_err = e.utf8_error();
        let mut bytes = e.into_bytes();
        bytes.zeroize();
        SecretError::Backend(format!("本地加密存储 UTF-8 解码失败: {}", utf8_err))
    })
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
            Ok(encoded) => {
                let encoded = Zeroizing::new(encoded);
                decode_system_vault_master_key(&encoded)
                    .map(Some)
                    .map_err(KeyringProblem::BadItem)
            }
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
    let value = TEST_SYSTEM_KEYRING_VALUE.lock().clone();
    if let Some(value) = value {
        let value = Zeroizing::new(value);
        return decode_system_vault_master_key(&value)
            .map(Some)
            .map_err(KeyringProblem::BadItem);
    }
    read_legacy_system_vault_master_key().map_err(KeyringProblem::Failed)
}

#[cfg(test)]
fn test_keyring_mode() -> TestKeyringMode {
    TEST_SYSTEM_KEYRING_MODE.lock().clone()
}

#[cfg(test)]
fn set_test_keyring_mode_for_tests(mode: TestKeyringMode) {
    *TEST_SYSTEM_KEYRING_MODE.lock() = mode;
}

#[cfg(test)]
fn raw_test_system_keyring_get() -> Result<Option<String>, String> {
    Ok(TEST_SYSTEM_KEYRING_VALUE.lock().clone())
}

#[cfg(test)]
fn test_system_keyring_set(encoded: &str) -> Result<(), String> {
    if let TestKeyringMode::Down(_) | TestKeyringMode::ReadOnly = test_keyring_mode() {
        return Err("系统钥匙串保存失败: 测试钥匙串拒绝写入".to_string());
    }
    *TEST_SYSTEM_KEYRING_VALUE.lock() = Some(encoded.to_string());
    Ok(())
}

#[cfg(test)]
fn clear_cached_vault_key_for_tests() {
    clear_cached_vault_master_key();
    clear_vault_cache();
    *TEST_SYSTEM_KEYRING_VALUE.lock() = None;
    set_test_keyring_mode_for_tests(TestKeyringMode::Working);
    clear_mock_system_keyring_reads_for_tests();
}

#[cfg(test)]
fn set_test_vault_dir_for_tests(path: Option<PathBuf>) {
    *TEST_VAULT_DIR.lock() = path;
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
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;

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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("system-keyring-read-once");
        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));
        store_mock_system_keyring_key_for_tests([11; 32]);

        unlock_local_vault(None).expect("unlock");
        assert!(is_local_vault_unlocked());
        assert_eq!(1, mock_system_keyring_read_count_for_tests());

        let vault = default_vault();
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");
        clear_mock_system_keyring_reads_for_tests();
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));
        assert_eq!(0, mock_system_keyring_read_count_for_tests());

        remove_vault_dir(dir);
    }

    #[test]
    fn unlock_local_vault_requires_passphrase_when_system_keyring_missing() {
        let _guard = TEST_GUARD.lock();
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("passphrase-missing-keyring");
        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));

        let error = unlock_local_vault(None).unwrap_err();
        assert!(error.contains("本地加密密钥不存在"));

        unlock_local_vault(Some("startup-secret".to_string())).expect("unlock");
        assert!(is_local_vault_unlocked());

        let vault = default_vault();
        vault
            .store("host_password", "host-a", "secret")
            .expect("store");
        assert_eq!("secret", vault.get("host_password", "host-a").expect("get"));

        remove_vault_dir(dir);
    }

    #[test]
    fn unlock_local_vault_requires_passphrase_when_only_legacy_key_file_exists() {
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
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
        let _guard = TEST_GUARD.lock();
        clear_cached_vault_key_for_tests();
        let dir = vault_dir_with_secret("keychain-remembers", "startup-secret");
        // the keychain was down at the first start, it works now: the password unlock upgrades to v2 and stores the key ...
        unlock_local_vault(Some("startup-secret".to_string())).expect("unlock");
        let remembered = raw_test_system_keyring_get()
            .unwrap()
            .expect("remembered key");
        // ... and the start after that needs no password
        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        test_system_keyring_set(&remembered).expect("restore remembered v2 key");
        unlock_local_vault(None).expect("unlock by itself");
        assert_eq!("secret", get_secret("host_password", "host-a").unwrap());

        remove_vault_dir(dir);
    }

    #[test]
    fn a_garbled_keychain_item_is_replaced_after_the_password() {
        let _guard = TEST_GUARD.lock();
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
                .insert(secret_account(kind, id), value.to_string());
        }

        fn clear(&self) {
            self.values.lock().clear();
        }
    }

    impl LegacySecretBackend for MemoryLegacySecretBackend {
        fn get(&self, kind: &str, id: &str) -> Result<String, SecretError> {
            self.values
                .lock()
                .get(&secret_account(kind, id))
                .cloned()
                .ok_or(SecretError::Missing)
        }
    }

    #[test]
    fn empty_v2_vault_with_key_check_rejects_wrong_passphrase_and_preserves_keychain() {
        let _guard = TEST_GUARD.lock();
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("v2-empty-key-check");
        std::fs::create_dir_all(&dir).expect("vault dir");
        set_test_vault_dir_for_tests(Some(dir.clone()));

        unlock_local_vault(Some("right-password".to_string())).expect("initial v2 setup");
        let saved_key = raw_test_system_keyring_get().unwrap().expect("saved key");
        let on_disk: VaultFile =
            serde_json::from_str(&fs::read_to_string(dir.join(VAULT_FILE_NAME)).unwrap()).unwrap();
        assert_eq!(on_disk.version, VAULT_FORMAT_VERSION_V2);
        assert!(on_disk.kdf_salt.is_some());
        assert_eq!(
            on_disk.kdf_params.as_ref().map(|p| p.algorithm.as_str()),
            Some(VAULT_KDF_ALGORITHM_ARGON2ID)
        );
        assert!(on_disk.key_check.is_some());
        assert!(on_disk.entries.is_empty());

        // 模拟钥匙串损坏或缺失，输入错误口令不得伪解锁成功且不得覆盖原钥匙串记录
        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        let orig_key = [44; 32];
        store_mock_system_keyring_key_for_tests(orig_key);
        let err = unlock_local_vault(Some("wrong-password".to_string())).unwrap_err();
        assert!(err.contains("无法解开现有 vault"), "{err}");
        assert!(!is_local_vault_unlocked());
        assert_eq!(
            raw_test_system_keyring_get().unwrap().as_deref(),
            Some(encode_system_vault_master_key(&orig_key).as_str())
        );

        // 正确口令可正常解锁
        unlock_local_vault(Some("right-password".to_string())).expect("unlock with right pw");
        assert!(is_local_vault_unlocked());
        assert_eq!(
            raw_test_system_keyring_get().unwrap().as_deref(),
            Some(saved_key.as_str())
        );

        remove_vault_dir(dir);
    }

    #[test]
    fn empty_v1_vault_without_key_check_refuses_passphrase_overwrite() {
        let _guard = TEST_GUARD.lock();
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("v1-empty-refuse");
        std::fs::create_dir_all(&dir).expect("vault dir");
        fs::write(
            dir.join(VAULT_FILE_NAME),
            r#"{"version":1,"entries":{},"deleted":[]}"#,
        )
        .unwrap();
        set_test_vault_dir_for_tests(Some(dir.clone()));

        // 模拟钥匙串缺失或损坏，此时进入口令解锁路径，必须拒绝空库伪解锁并保留原钥匙串内容
        test_system_keyring_set("corrupted-item").expect("plant bad item");
        let err = unlock_local_vault(Some("any-wrong-pw".to_string())).unwrap_err();
        assert!(err.contains("缺少 key_check"), "{err}");
        assert!(!is_local_vault_unlocked());
        assert_eq!(
            raw_test_system_keyring_get().unwrap().as_deref(),
            Some("corrupted-item")
        );

        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        let err = unlock_local_vault(Some("any-wrong-pw".to_string())).unwrap_err();
        assert!(err.contains("缺少 key_check"), "{err}");
        assert!(!is_local_vault_unlocked());
        assert_eq!(raw_test_system_keyring_get().unwrap(), None);

        remove_vault_dir(dir);
    }

    #[test]
    fn v1_vault_with_entries_transparently_upgrades_to_v2_argon2id() {
        let _guard = TEST_GUARD.lock();
        clear_cached_vault_key_for_tests();
        let dir = temp_vault_dir("v1-to-v2-upgrade");
        std::fs::create_dir_all(&dir).expect("vault dir");
        let vault_path = dir.join(VAULT_FILE_NAME);
        let legacy_key = derive_master_key_from_passphrase("legacy-pw");
        let vault = LocalSecretVault::new(vault_path.clone());
        let encrypted = vault
            .encrypt_value("host_password:h1", "top-secret", &legacy_key)
            .unwrap();
        let mut entries = BTreeMap::new();
        entries.insert("host_password:h1".to_string(), VaultEntry { encrypted });
        let v1_json = serde_json::json!({
            "version": 1,
            "entries": entries,
            "deleted": []
        });
        fs::write(&vault_path, serde_json::to_vec_pretty(&v1_json).unwrap()).unwrap();
        set_test_vault_dir_for_tests(Some(dir.clone()));

        unlock_local_vault(Some("legacy-pw".to_string())).expect("upgrade unlock");
        assert_eq!(get_secret("host_password", "h1").unwrap(), "top-secret");

        let upgraded: VaultFile =
            serde_json::from_str(&fs::read_to_string(&vault_path).unwrap()).unwrap();
        assert_eq!(upgraded.version, VAULT_FORMAT_VERSION_V2);
        assert!(upgraded.kdf_salt.is_some());
        assert!(upgraded.key_check.is_some());
        assert_eq!(
            upgraded.kdf_params.as_ref().map(|p| p.algorithm.as_str()),
            Some(VAULT_KDF_ALGORITHM_ARGON2ID)
        );

        // 重锁后错误口令被拒绝，正确口令通过 Argon2id 解锁成功
        clear_cached_vault_key_for_tests();
        set_test_vault_dir_for_tests(Some(dir.clone()));
        assert!(unlock_local_vault(Some("wrong-pw".to_string())).is_err());
        unlock_local_vault(Some("legacy-pw".to_string())).expect("v2 unlock");
        assert_eq!(get_secret("host_password", "h1").unwrap(), "top-secret");

        remove_vault_dir(dir);
    }

    #[test]
    fn kdf_params_validate_rejects_unsafe_values() {
        let mut bad = VaultKdfParams::default_argon2id();
        bad.algorithm = "sha256".to_string();
        assert!(bad.validate().is_err());

        let mut bad = VaultKdfParams::default_argon2id();
        bad.memory_kib = VAULT_KDF_MAX_MEMORY_KIB + 1;
        assert!(bad.validate().is_err());

        let mut bad = VaultKdfParams::default_argon2id();
        bad.iterations = 0;
        assert!(bad.validate().is_err());

        let mut bad = VaultKdfParams::default_argon2id();
        bad.parallelism = 0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn decrypt_with_key_handles_invalid_utf8_without_exposing_bytes() {
        let key = [66; 32];
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce_bytes = new_nonce();
        let nonce = Nonce::<Aes256Gcm>::from(nonce_bytes);
        let invalid_utf8 = [0xffu8, 0xfe, 0xfd];
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &invalid_utf8,
                    aad: b"host_password:bad",
                },
            )
            .unwrap();
        let mut raw = nonce_bytes.to_vec();
        raw.extend_from_slice(&ciphertext);
        let err = decrypt_with_key("host_password:bad", &BASE64.encode(raw), &key).unwrap_err();
        assert!(matches!(err, SecretError::Backend(msg) if msg.contains("UTF-8")));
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
