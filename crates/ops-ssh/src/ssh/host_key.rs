use ops_core::keychain::{get_ssh_host_key, store_ssh_host_key, SecretError};
use russh::keys::ssh_key;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

const CHANGE_TTL: Duration = Duration::from_secs(300);
const MAX_CHANGES: usize = 64;
const STALE: &str = "SSH 主机密钥确认已失效，请重新连接并核实指纹。";
const SAVE_FAILED: &str = "SSH 主机密钥指纹保存失败，请检查本地安全存储。";

#[derive(Clone, PartialEq)]
enum SavedPin {
    /// Vault 尚未钉扎（例如由 `~/.ssh/known_hosts` 冲突触发的待确认项）。
    None,
    Endpoint(String),
    Legacy(String),
}

/// 仅由本进程校验产生；展示字段不是写入凭据。
#[derive(Clone, PartialEq)]
pub struct HostKeyChange {
    pub endpoint: String,
    pub fingerprint: String,
    host_id: String,
    /// 经跳板链路建连时附加的目标主机 ID，使上层无论按跳板 ID 还是目标机 ID 均可检索待确认令牌。
    context_host_id: Option<String>,
    legacy_host_id: Option<String>,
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

    fn matches_host_id(&self, host_id: &str) -> bool {
        self.host_id == host_id || self.context_host_id.as_deref() == Some(host_id)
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
        .find(|c| c.matches_host_id(host_id) && error.ends_with(&c.message()))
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
    let verifier = HostKeyVerifier::new(original.endpoint, original.legacy_host_id);
    let current_matches = match (&original.previous, verifier.saved_pin()?) {
        (SavedPin::None, None) => true,
        (SavedPin::None, Some(_)) => false,
        (prev, Some(curr)) => prev == &curr,
        (_, None) => false,
    };
    if !current_matches || original.created.elapsed() >= CHANGE_TTL {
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

fn known_hosts_mismatch(fingerprint: &str) -> String {
    format!(
        "SSH 主机密钥与 ~/.ssh/known_hosts 记录不匹配，已拒绝连接。当前指纹：{fingerprint}。请通过可信渠道核实主机身份。"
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownHostsStatus {
    NotFound,
    Matched,
    Mismatch,
}

/// 纯 Rust RFC 3174 SHA-1，供 OpenSSH `|1|` Hashed `known_hosts` HMAC 校验（不引入额外依赖）。
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in w[..16].iter_mut().enumerate() {
            *word = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1_digest(key);
        key_block[..20].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + message.len());
    for &b in &key_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(message);
    let inner_hash = sha1_digest(&inner);

    let mut outer = [0u8; 84];
    for i in 0..64 {
        outer[i] = key_block[i] ^ 0x5c;
    }
    outer[64..84].copy_from_slice(&inner_hash);
    sha1_digest(&outer)
}

fn constant_time_eq_20(a: &[u8; 20], b: &[u8; 20]) -> bool {
    let mut diff = 0u8;
    for i in 0..20 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn wildcard_match_ascii_icase(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn entry_matches_host(
    patterns: &ssh_key::known_hosts::HostPatterns,
    host: &str,
    port: u16,
) -> bool {
    let host_lower = host.trim().to_ascii_lowercase();
    let bracketed = format!("[{host_lower}]:{port}");
    match patterns {
        ssh_key::known_hosts::HostPatterns::Patterns(list) => {
            let mut matched = false;
            for raw in list {
                let (negated, pat) = match raw.strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, raw.as_str()),
                };
                let hit = if port == 22 {
                    wildcard_match_ascii_icase(pat, &host_lower)
                        || wildcard_match_ascii_icase(pat, &bracketed)
                } else {
                    wildcard_match_ascii_icase(pat, &bracketed)
                };
                if hit {
                    if negated {
                        return false;
                    }
                    matched = true;
                }
            }
            matched
        }
        ssh_key::known_hosts::HostPatterns::HashedName { salt, hash } => {
            let candidates: [&str; 2] = if port == 22 {
                [host_lower.as_str(), bracketed.as_str()]
            } else {
                [bracketed.as_str(), bracketed.as_str()]
            };
            candidates
                .iter()
                .any(|cand| constant_time_eq_20(&hmac_sha1(salt, cand.as_bytes()), hash))
        }
    }
}

/// 只读检索指定 `known_hosts` 文件（支持明文模式与 OpenSSH `|1|` Hashed 格式）。
fn check_known_hosts_file(
    host: &str,
    port: u16,
    pubkey: &ssh_key::PublicKey,
    path: &Path,
) -> KnownHostsStatus {
    let Ok(content) = std::fs::read_to_string(path) else {
        return KnownHostsStatus::NotFound;
    };
    let mut saw_entry = false;
    let mut matched = false;
    let mut revoked = false;
    let target_fp = pubkey.fingerprint(ssh_key::HashAlg::Sha256);

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Ok(entry) = line.parse::<ssh_key::known_hosts::Entry>() else {
            continue;
        };
        if !entry_matches_host(entry.host_patterns(), host, port) {
            continue;
        }
        match entry.marker() {
            Some(ssh_key::known_hosts::Marker::CertAuthority) => continue,
            Some(ssh_key::known_hosts::Marker::Revoked) => {
                if entry.public_key().fingerprint(ssh_key::HashAlg::Sha256) == target_fp {
                    revoked = true;
                }
                continue;
            }
            None => {}
        }
        saw_entry = true;
        if entry.public_key().fingerprint(ssh_key::HashAlg::Sha256) == target_fp {
            matched = true;
        }
    }

    if revoked {
        KnownHostsStatus::Mismatch
    } else if matched {
        KnownHostsStatus::Matched
    } else if saw_entry {
        KnownHostsStatus::Mismatch
    } else {
        KnownHostsStatus::NotFound
    }
}

fn default_known_hosts_path() -> Option<std::path::PathBuf> {
    ops_core::paths::home_dir().map(|h| h.join(".ssh").join("known_hosts"))
}

#[derive(Clone)]
pub struct HostKeyVerifier {
    endpoint_key: String,
    legacy_host_id: Option<String>,
    /// 是否在遇到密钥变更时生成 `HostKeyChange` 待确认令牌（`new()` 默认关闭以保持既有单测语义）。
    confirm_enabled: bool,
    /// 若通过跳板机为目标机建连，记录目标机 ID 以便上层用任一相关 ID 检索冲突令牌。
    context_host_id: Option<String>,
    /// 真实端点地址（用于 Vault 未钉扎时只读检索 `~/.ssh/known_hosts`）。
    known_hosts_lookup: Option<(String, u16)>,
}

impl HostKeyVerifier {
    pub fn new(endpoint_key: impl Into<String>, legacy_host_id: Option<String>) -> Self {
        let endpoint_key = endpoint_key.into();
        let legacy_host_id = legacy_host_id.filter(|id| !id.is_empty() && id != &endpoint_key);
        Self {
            endpoint_key,
            legacy_host_id,
            confirm_enabled: false,
            context_host_id: None,
            known_hosts_lookup: None,
        }
    }

    pub(super) fn direct(endpoint: String, host_id: &str) -> Self {
        let known_hosts_lookup = parse_endpoint_host_port(&endpoint);
        Self {
            endpoint_key: endpoint,
            legacy_host_id: (!host_id.is_empty()).then(|| host_id.to_owned()),
            confirm_enabled: true,
            context_host_id: None,
            known_hosts_lookup,
        }
    }

    /// 供跳板链路各跳（第一跳、中间跳、跳板后目标机）使用：保留完整作用域键，并允许生成密钥轮换确认令牌。
    pub(super) fn for_hop(
        scoped_endpoint_key: String,
        hop_host_id: Option<String>,
        context_target_host_id: Option<String>,
        hop_host: &str,
        hop_port: u16,
    ) -> Self {
        let legacy_host_id = hop_host_id.filter(|id| !id.is_empty() && id != &scoped_endpoint_key);
        let context_host_id = context_target_host_id
            .filter(|id| !id.is_empty() && Some(id) != legacy_host_id.as_ref());
        Self {
            endpoint_key: scoped_endpoint_key,
            legacy_host_id,
            confirm_enabled: true,
            context_host_id,
            known_hosts_lookup: Some((hop_host.trim().to_string(), hop_port)),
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

    fn record_pending_change(&self, fingerprint: &str, previous: SavedPin) -> Option<String> {
        if !self.confirm_enabled {
            return None;
        }
        let host_id = self
            .legacy_host_id
            .clone()
            .or_else(|| self.context_host_id.clone())?;
        let change = HostKeyChange {
            endpoint: self.endpoint_key.clone(),
            fingerprint: fingerprint.to_owned(),
            host_id,
            context_host_id: self.context_host_id.clone(),
            legacy_host_id: self.legacy_host_id.clone(),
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
        Some(message)
    }

    fn clear_stale_pending(&self) {
        pending().retain(|c| {
            c.endpoint != self.endpoint_key
                && !(self.confirm_enabled
                    && self
                        .legacy_host_id
                        .as_deref()
                        .is_some_and(|id| c.host_id == id && c.endpoint == self.endpoint_key))
                && !(self.confirm_enabled
                    && self
                        .legacy_host_id
                        .as_deref()
                        .is_some_and(|id| c.host_id == id && c.context_host_id.is_none()))
        });
    }

    #[allow(dead_code)]
    pub fn verify_fingerprint(&self, fingerprint: &str) -> Result<bool, String> {
        self.verify_inner(fingerprint, None, default_known_hosts_path().as_deref())
    }

    pub fn verify_public_key(&self, key: &ssh_key::PublicKey) -> Result<bool, String> {
        let fingerprint = key.fingerprint(ssh_key::HashAlg::Sha256).to_string();
        self.verify_inner(
            &fingerprint,
            Some(key),
            default_known_hosts_path().as_deref(),
        )
    }

    fn verify_inner(
        &self,
        fingerprint: &str,
        pubkey: Option<&ssh_key::PublicKey>,
        known_hosts_path: Option<&Path>,
    ) -> Result<bool, String> {
        // Serialize check-and-store to eliminate TOCTOU races on concurrent first connections.
        let _guard = verify_lock().lock().unwrap_or_else(|e| e.into_inner());

        // 新一次校验（包括成功）使同端点的旧确认失效。
        self.clear_stale_pending();
        match self.saved_pin()? {
            Some(SavedPin::Endpoint(pin)) if pin == fingerprint => Ok(true),
            Some(SavedPin::Legacy(pin)) if pin == fingerprint => {
                let _ = store_ssh_host_key(&self.endpoint_key, fingerprint);
                Ok(true)
            }
            None => {
                if let (Some(key), Some((host, port)), Some(kh_path)) =
                    (pubkey, self.known_hosts_lookup.as_ref(), known_hosts_path)
                {
                    match check_known_hosts_file(host, *port, key, kh_path) {
                        KnownHostsStatus::Matched => {
                            store_ssh_host_key(&self.endpoint_key, fingerprint)
                                .map_err(|_| SAVE_FAILED)?;
                            return Ok(true);
                        }
                        KnownHostsStatus::Mismatch => {
                            if let Some(msg) =
                                self.record_pending_change(fingerprint, SavedPin::None)
                            {
                                return Err(msg);
                            }
                            return Err(known_hosts_mismatch(fingerprint));
                        }
                        KnownHostsStatus::NotFound => {}
                    }
                }
                store_ssh_host_key(&self.endpoint_key, fingerprint).map_err(|_| SAVE_FAILED)?;
                Ok(true)
            }
            Some(previous) => {
                if let Some(msg) = self.record_pending_change(fingerprint, previous) {
                    return Err(msg);
                }
                Err(fingerprint_mismatch(fingerprint))
            }
        }
    }
}

fn parse_endpoint_host_port(endpoint: &str) -> Option<(String, u16)> {
    let (host, port_str) = endpoint.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    let clean_host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if clean_host.is_empty() {
        return None;
    }
    Some((clean_host, port))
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

    #[test]
    fn jump_hop_verifier_generates_and_confirms_scoped_host_key_change() {
        let jump_id = format!("jump-{}", Uuid::new_v4());
        let target_id = format!("target-{}", Uuid::new_v4());
        let scoped = scoped_host_key_id(&[("bastion.example.com".into(), 22)], "10.0.0.99", 22);
        store_ssh_host_key(&scoped, "SHA256:old-scoped").unwrap();

        let v = HostKeyVerifier::for_hop(
            scoped.clone(),
            Some(target_id.clone()),
            Some(jump_id.clone()),
            "10.0.0.99",
            22,
        );
        let err = v.verify_fingerprint("SHA256:new-scoped").unwrap_err();
        let change = pending_host_key_change(&target_id, &err).expect("target should match");
        assert_eq!(change.endpoint, scoped);
        assert!(pending_host_key_change(&jump_id, &err).is_some());

        confirm_host_key_change(change).unwrap();
        assert_eq!(get_ssh_host_key(&scoped).unwrap(), "SHA256:new-scoped");
        let _ = ops_core::keychain::delete_ssh_host_key(&scoped);
    }

    #[test]
    fn known_hosts_supports_plaintext_and_hashed_entries_and_blocks_tofu_on_mismatch() {
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};

        let key_good: ssh_key::PublicKey =
            ssh_key::PrivateKey::from(ssh_key::private::Ed25519Keypair::from_seed(&[1; 32]))
                .public_key()
                .clone();
        let key_bad: ssh_key::PublicKey =
            ssh_key::PrivateKey::from(ssh_key::private::Ed25519Keypair::from_seed(&[2; 32]))
                .public_key()
                .clone();
        let fp_good = key_good.fingerprint(ssh_key::HashAlg::Sha256).to_string();
        let fp_bad = key_bad.fingerprint(ssh_key::HashAlg::Sha256).to_string();

        // RFC 2202 HMAC-SHA1 向量 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = hmac_sha1(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac,
            [
                0xef, 0xfc, 0xdf, 0x6a, 0xe5, 0xeb, 0x2f, 0xa2, 0xd2, 0x74, 0x16, 0xd5, 0xf1, 0x84,
                0xdf, 0x9c, 0x25, 0x9a, 0x7c, 0x79
            ]
        );

        let salt = b"01234567890123456789";
        let host_hashed = "[hashed.example]:2222";
        let digest = hmac_sha1(salt, host_hashed.as_bytes());
        let kh_content = format!(
            "# comment\nplain.example {plain_key}\n|1|{salt_b64}|{hash_b64} {hashed_key}\n",
            plain_key = key_good.to_openssh().unwrap(),
            salt_b64 = BASE64.encode(salt),
            hash_b64 = BASE64.encode(digest),
            hashed_key = key_good.to_openssh().unwrap(),
        );
        let kh_path = std::env::temp_dir().join(format!("ops-kh-{}", Uuid::new_v4()));
        std::fs::write(&kh_path, kh_content).unwrap();

        // 明文匹配 & 不匹配
        assert_eq!(
            check_known_hosts_file("plain.example", 22, &key_good, &kh_path),
            KnownHostsStatus::Matched
        );
        assert_eq!(
            check_known_hosts_file("plain.example", 22, &key_bad, &kh_path),
            KnownHostsStatus::Mismatch
        );
        // Hashed 匹配 & 不匹配
        assert_eq!(
            check_known_hosts_file("hashed.example", 2222, &key_good, &kh_path),
            KnownHostsStatus::Matched
        );
        assert_eq!(
            check_known_hosts_file("hashed.example", 2222, &key_bad, &kh_path),
            KnownHostsStatus::Mismatch
        );
        // 未记录主机
        assert_eq!(
            check_known_hosts_file("unknown.example", 22, &key_good, &kh_path),
            KnownHostsStatus::NotFound
        );

        // Vault 未钉扎时：mismatch 拒绝盲目 TOFU 并生成确认令牌；matched 直接安全钉扎
        let host_id = format!("kh-host-{}", Uuid::new_v4());
        let ep = endpoint_host_key_id("hashed.example", 2222);
        let _ = ops_core::keychain::delete_ssh_host_key(&ep);
        let v = HostKeyVerifier::direct(ep.clone(), &host_id);
        let err = v
            .verify_inner(&fp_bad, Some(&key_bad), Some(&kh_path))
            .unwrap_err();
        assert!(ops_core::keychain::get_ssh_host_key(&ep).is_err());
        let change = pending_host_key_change(&host_id, &err).expect("must create token");
        assert_eq!(change.fingerprint, fp_bad);
        assert!(v
            .verify_inner(&fp_good, Some(&key_good), Some(&kh_path))
            .unwrap());
        assert_eq!(ops_core::keychain::get_ssh_host_key(&ep).unwrap(), fp_good);
        // 已有 Vault pin 后，之前由 known_hosts 触发的旧令牌自动失效
        assert!(confirm_host_key_change(change).is_err());

        let _ = ops_core::keychain::delete_ssh_host_key(&ep);
        let _ = std::fs::remove_file(&kh_path);
    }
}
