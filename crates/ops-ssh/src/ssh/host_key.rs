use std::sync::{Mutex, OnceLock};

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
}

impl HostKeyVerifier {
    pub fn new(endpoint_key: impl Into<String>, legacy_host_id: Option<String>) -> Self {
        let endpoint_key = endpoint_key.into();
        let legacy_host_id = legacy_host_id.filter(|id| !id.is_empty() && id != &endpoint_key);
        Self {
            endpoint_key,
            legacy_host_id,
        }
    }

    pub fn verify_fingerprint(&self, fingerprint: &str) -> Result<bool, String> {
        // Serialize check-and-store to eliminate TOCTOU races on concurrent first connections.
        let _guard = verify_lock().lock().unwrap_or_else(|e| e.into_inner());

        match ops_core::keychain::get_ssh_host_key(&self.endpoint_key) {
            Ok(stored) if stored == fingerprint => Ok(true),
            Ok(stored) => Err(format!(
                "SSH 主机密钥指纹不匹配：已保存 {}，当前 {}。如确认主机已更换密钥，请删除后重新添加主机。",
                stored, fingerprint
            )),
            Err(ops_core::keychain::SecretError::Missing) => {
                // Backward compatibility: check legacy host_id key and migrate to canonical endpoint key.
                if let Some(ref legacy) = self.legacy_host_id {
                    match ops_core::keychain::get_ssh_host_key(legacy) {
                        Ok(stored) if stored == fingerprint => {
                            let _ = ops_core::keychain::store_ssh_host_key(
                                &self.endpoint_key,
                                fingerprint,
                            );
                            return Ok(true);
                        }
                        Ok(stored) => {
                            return Err(format!(
                                "SSH 主机密钥指纹不匹配：已保存 {}，当前 {}。如确认主机已更换密钥，请删除后重新添加主机。",
                                stored, fingerprint
                            ));
                        }
                        Err(ops_core::keychain::SecretError::Missing) => {}
                        Err(error) => return Err(error.to_string()),
                    }
                }
                ops_core::keychain::store_ssh_host_key(&self.endpoint_key, fingerprint)?;
                Ok(true)
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
