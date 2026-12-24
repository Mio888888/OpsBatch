use ops_core::keychain::{get_ssh_host_key, store_ssh_host_key, SecretError};
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

const CHANGE_TTL: Duration = Duration::from_secs(300);
const MAX_CHANGES: usize = 64;
const STALE: &str = "SSH 主机密钥确认已失效，请重新连接并核实指纹。";
const SAVE_FAILED: &str = "SSH 主机密钥指纹保存失败，请检查本地安全存储。";

#[derive(Clone, PartialEq)]
enum SavedPin {
    Endpoint(String),
    Legacy(String),
}

/// 仅由本进程的直连校验产生；展示字段不是写入凭据。
#[derive(Clone, PartialEq)]
pub struct HostKeyChange {
    pub endpoint: String,
    pub fingerprint: String,
    host_id: String,
    previous: SavedPin,
    created: Instant,
    nonce: Uuid,
}

impl HostKeyChange {
    fn message(&self) -> String {
        format!(
            "{}（核验编号：{}）",
            fingerprint_mismatch(&self.fingerprint),
            self.nonce
        )
    }
}

// 不持有缓存锁做存储 I/O，展示层查询也不等待 verify_lock。
fn pending() -> MutexGuard<'static, VecDeque<HostKeyChange>> {
    static CHANGES: Mutex<VecDeque<HostKeyChange>> = Mutex::new(VecDeque::new());
    let mut entries = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    entries.retain(|c| c.created.elapsed() < CHANGE_TTL);
    entries
}

/// 只匹配本地生成的完整冲突消息（允许外层添加前缀），不从错误文本提取写入值。
pub fn pending_host_key_change(host_id: &str, error: &str) -> Option<HostKeyChange> {
    pending()
        .iter()
        .find(|c| c.host_id == host_id && error.ends_with(&c.message()))
        .cloned()
}

/// 上层通过可信渠道确认指纹后在阻塞线程调用。一次性消费，拒绝重放或修改展示字段。
pub fn confirm_host_key_change(change: HostKeyChange) -> Result<(), String> {
    let _guard = verify_lock().lock().unwrap_or_else(|e| e.into_inner());
    let original = {
        let mut entries = pending();
        let index = entries.iter().position(|c| c == &change).ok_or(STALE)?;
        entries.remove(index).ok_or(STALE)?
    };
    let verifier = HostKeyVerifier::direct(original.endpoint, &original.host_id);
    if verifier.saved_pin()?.as_ref() != Some(&original.previous)
        || original.created.elapsed() >= CHANGE_TTL
    {
        return Err(STALE.into());
    }
    store_ssh_host_key(&verifier.endpoint_key, &original.fingerprint)
        .map_err(|_| SAVE_FAILED.into())
}

fn fingerprint_mismatch(fingerprint: &str) -> String {
    format!(
        "SSH 主机密钥指纹不匹配，已拒绝连接。当前指纹：{fingerprint}。请通过可信渠道核实主机身份。"
    )
}

// 校验错误会展示给用户，不透传底层存储的原始错误或已保存的内容。
fn fingerprint_read_error(error: SecretError) -> String {
    match error {
        SecretError::Locked => SecretError::Locked.to_string(),
        SecretError::Backend(detail) => {
            log::warn!("SSH host key fingerprint read failed: {}", detail);
            "SSH 主机密钥指纹读取失败，请检查本地安全存储。".to_string()
        }
        SecretError::Missing => "SSH 主机密钥指纹读取失败，请检查本地安全存储。".to_string(),
    }
}

fn verify_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Canonical SSH host-key identifier (`host:port`, lowercased and trimmed) shared across direct connections.
pub fn endpoint_host_key_id(host: &str, port: u16) -> String {
    format!("{}:{}", host.trim().to_ascii_lowercase(), port)
}

/// 生成结合跳板链路作用域的 SSH 主机密钥标识：
/// - 直连保持 `host:port`（兼容既有键名与迁移）；
/// - 经跳板链路访问使用 `via:<jump1>,<jump2>->target:<host>:<port>`，防止多 VPC / 不同跳板背后相同内网 IP 指纹冲突。
pub fn scoped_host_key_id(jump_endpoints: &[(String, u16)], host: &str, port: u16) -> String {
    let target = endpoint_host_key_id(host, port);
    if jump_endpoints.is_empty() {
        return target;
    }
    let hops = jump_endpoints
        .iter()
        .map(|(h, p)| endpoint_host_key_id(h, *p))
        .collect::<Vec<_>>()
        .join(",");
    format!("via:{}->target:{}", hops, target)
}

#[derive(Clone)]
pub struct HostKeyVerifier {
    endpoint_key: String,
    legacy_host_id: Option<String>,
    direct: bool,
}

impl HostKeyVerifier {
    pub fn new(endpoint_key: impl Into<String>, legacy_host_id: Option<String>) -> Self {
        let endpoint_key = endpoint_key.into();
        let legacy_host_id = legacy_host_id.filter(|id| !id.is_empty() && id != &endpoint_key);
        Self {
            endpoint_key,
            legacy_host_id,
            direct: false,
        }
    }

    pub(super) fn direct(endpoint: String, host_id: &str) -> Self {
        Self {
            endpoint_key: endpoint,
            legacy_host_id: (!host_id.is_empty()).then(|| host_id.to_owned()),
            direct: true,
        }
    }

    // 校验和确认必须使用相同的查找顺序；即使值相同，来源变化也使确认失效。
    fn saved_pin(&self) -> Result<Option<SavedPin>, String> {
        match get_ssh_host_key(&self.endpoint_key) {
            Ok(pin) => return Ok(Some(SavedPin::Endpoint(pin))),
            Err(SecretError::Missing) => {}
            Err(error) => return Err(fingerprint_read_error(error)),
        }
        if let Some(id) = self
            .legacy_host_id
            .as_ref()
            .filter(|id| *id != &self.endpoint_key)
        {
            match get_ssh_host_key(id) {
                Ok(pin) => return Ok(Some(SavedPin::Legacy(pin))),
                Err(SecretError::Missing) => {}
                Err(error) => return Err(fingerprint_read_error(error)),
            }
        }
        Ok(None)
    }

    pub fn verify_fingerprint(&self, fingerprint: &str) -> Result<bool, String> {
        // Serialize check-and-store to eliminate TOCTOU races on concurrent first connections.
        let _guard = verify_lock().lock().unwrap_or_else(|e| e.into_inner());

        // 新一次校验（包括成功）使同端点或同直连主机的旧确认失效。
        pending().retain(|c| {
            c.endpoint != self.endpoint_key
                && !(self.direct && Some(&c.host_id) == self.legacy_host_id.as_ref())
        });
        match self.saved_pin()? {
            Some(SavedPin::Endpoint(pin)) if pin == fingerprint => Ok(true),
            Some(SavedPin::Legacy(pin)) if pin == fingerprint => {
                let _ = store_ssh_host_key(&self.endpoint_key, fingerprint);
                Ok(true)
            }
            None => {
                store_ssh_host_key(&self.endpoint_key, fingerprint).map_err(|_| SAVE_FAILED)?;
                Ok(true)
            }
            Some(previous) => {
                let Some(host_id) = self.legacy_host_id.as_ref().filter(|_| self.direct) else {
                    return Err(fingerprint_mismatch(fingerprint));
                };
                let change = HostKeyChange {
                    endpoint: self.endpoint_key.clone(),
                    fingerprint: fingerprint.to_owned(),
                    host_id: host_id.clone(),
                    previous,
                    created: Instant::now(),
                    nonce: Uuid::new_v4(),
                };
                let message = change.message();
                let mut entries = pending();
                if entries.len() >= MAX_CHANGES {
                    entries.pop_front();
                }
                entries.push_back(change);
                Err(message)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflict(v: &HostKeyVerifier, id: &str) -> HostKeyChange {
        let error = v.verify_fingerprint("SHA256:new").unwrap_err();
        pending_host_key_change(id, &error).unwrap()
    }

    #[test]
    fn legacy_change_writes_only_endpoint_and_rejects_new_source() {
        let id = Uuid::new_v4().to_string();
        let endpoint = format!("{id}.invalid:22");
        let v = HostKeyVerifier::direct(endpoint.clone(), &id);
        store_ssh_host_key(&id, "SHA256:old").unwrap();
        let change = conflict(&v, &id);
        store_ssh_host_key(&endpoint, "SHA256:old").unwrap();
        assert!(confirm_host_key_change(change).is_err());
        assert_eq!(get_ssh_host_key(&endpoint).unwrap(), "SHA256:old");
        ops_core::keychain::delete_ssh_host_key(&endpoint).unwrap();
        confirm_host_key_change(conflict(&v, &id)).unwrap();
        assert!(v.verify_fingerprint("SHA256:new").unwrap());
        assert_eq!(get_ssh_host_key(&id).unwrap(), "SHA256:old");
        ops_core::keychain::delete_ssh_host_key(&endpoint).unwrap();
        ops_core::keychain::delete_ssh_host_key(&id).unwrap();
    }

    #[test]
    fn change_requires_current_unexpired_conflict_and_unchanged_pin() {
        let id = Uuid::new_v4().to_string();
        let endpoint = format!("{id}.invalid:22");
        let v = HostKeyVerifier::direct(endpoint.clone(), &id);
        store_ssh_host_key(&endpoint, "SHA256:old").unwrap();
        let jump = HostKeyVerifier::new(endpoint.clone(), Some(id.clone()));
        let error = jump.verify_fingerprint("SHA256:new").unwrap_err();
        assert!(pending_host_key_change(&id, &error).is_none());
        let first = conflict(&v, &id);
        let second = conflict(&v, &id);
        assert!(pending_host_key_change(&id, &first.message()).is_none());
        assert!(confirm_host_key_change(first).is_err());
        store_ssh_host_key(&endpoint, "SHA256:other").unwrap();
        assert!(confirm_host_key_change(second).is_err());
        let expired = conflict(&v, &id);
        pending()
            .iter_mut()
            .find(|c| **c == expired)
            .unwrap()
            .created -= CHANGE_TTL;
        assert!(pending_host_key_change(&id, &expired.message()).is_none());
        assert!(confirm_host_key_change(expired).is_err());
        assert_eq!(get_ssh_host_key(&endpoint).unwrap(), "SHA256:other");
        let current = conflict(&v, &id);
        let clone = current.clone();
        let other = std::thread::spawn(move || confirm_host_key_change(clone));
        let result = confirm_host_key_change(current);
        assert_ne!(result.is_ok(), other.join().unwrap().is_ok());
        assert_eq!(get_ssh_host_key(&endpoint).unwrap(), "SHA256:new");
        ops_core::keychain::delete_ssh_host_key(&endpoint).unwrap();
    }

    #[test]
    fn fingerprint_errors_distinguish_locked_storage_and_hide_backend_details() {
        let locked = fingerprint_read_error(SecretError::Locked);
        assert!(ops_core::keychain::is_locked_error_message(&locked));
        let backend = fingerprint_read_error(SecretError::Backend("internal detail".into()));
        assert!(backend.contains("指纹读取失败"));
        assert!(!backend.contains("internal detail"));
    }

    #[test]
    fn verifier_unifies_endpoint_key_and_rejects_mismatch() {
        let ep = endpoint_host_key_id("Test.Example.COM", 2222);
        assert_eq!(ep, "test.example.com:2222");
        let _ = ops_core::keychain::delete_ssh_host_key(&ep);

        let v = HostKeyVerifier::new(ep.clone(), None);
        assert!(v.verify_fingerprint("SHA256:aaa").unwrap());
        assert!(v.verify_fingerprint("SHA256:aaa").unwrap());
        assert!(v.verify_fingerprint("SHA256:bbb").is_err());

        let _ = ops_core::keychain::delete_ssh_host_key(&ep);
    }

    #[test]
    fn verifier_migrates_legacy_host_id_key() {
        let legacy = format!("legacy-{}", uuid::Uuid::new_v4());
        let ep = endpoint_host_key_id(&format!("host-{}.local", uuid::Uuid::new_v4()), 22);
        ops_core::keychain::store_ssh_host_key(&legacy, "SHA256:legacyfp").unwrap();

        let v = HostKeyVerifier::new(ep.clone(), Some(legacy.clone()));
        assert!(v.verify_fingerprint("SHA256:other").is_err());
        assert!(v.verify_fingerprint("SHA256:legacyfp").unwrap());
        assert_eq!(
            ops_core::keychain::get_ssh_host_key(&ep).unwrap(),
            "SHA256:legacyfp"
        );

        let _ = ops_core::keychain::delete_ssh_host_key(&legacy);
        let _ = ops_core::keychain::delete_ssh_host_key(&ep);
    }

    #[test]
    fn scoped_host_key_id_separates_jump_routes_for_same_private_ip() {
        let direct = scoped_host_key_id(&[], "10.0.0.10", 22);
        let via_a = scoped_host_key_id(&[("bastion-a.example.com".into(), 22)], "10.0.0.10", 22);
        let via_b = scoped_host_key_id(&[("bastion-b.example.com".into(), 22)], "10.0.0.10", 22);

        assert_eq!(direct, "10.0.0.10:22");
        assert_ne!(direct, via_a);
        assert_ne!(via_a, via_b);

        let _ = ops_core::keychain::delete_ssh_host_key(&via_a);
        let _ = ops_core::keychain::delete_ssh_host_key(&via_b);
        let va = HostKeyVerifier::new(via_a.clone(), None);
        let vb = HostKeyVerifier::new(via_b.clone(), None);
        assert!(va.verify_fingerprint("SHA256:fp-a").unwrap());
        assert!(vb.verify_fingerprint("SHA256:fp-b").unwrap());
        let _ = ops_core::keychain::delete_ssh_host_key(&via_a);
        let _ = ops_core::keychain::delete_ssh_host_key(&via_b);
    }
}
