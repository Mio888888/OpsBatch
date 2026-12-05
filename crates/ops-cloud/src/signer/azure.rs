//! Azure Service Principal OAuth2 Client Credentials Token 换取与进程内缓存模块。

use super::{hex_sha256, percent_encode};
use crate::http::{post_text, redact_secrets, truncate_utf8_chars};
use crate::model::{wipe_string, AccountCredential, CloudError};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, CONTENT_TYPE};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

/// Azure Resource Manager 默认授权 Scope。
pub const DEFAULT_AZURE_SCOPE: &str = "https://management.azure.com/.default";
/// Access Token 提前刷新缓冲窗口（秒）。
const TOKEN_REFRESH_MARGIN_SECS: i64 = 60;

/// 解析后的 Azure Service Principal 凭据（Debug 已脱敏且 Drop 时清零密钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct AzureServicePrincipal {
    /// Azure AD Tenant ID（来自 `extra.tenant_id`）
    pub tenant_id: String,
    /// Azure AD Application (Client) ID（来自 `extra.client_id`）
    pub client_id: String,
    /// Client Secret（来自 Keychain `access_key_secret`）
    pub client_secret: String,
}

impl fmt::Debug for AzureServicePrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureServicePrincipal")
            .field("tenant_id", &self.tenant_id)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .finish()
    }
}

impl Drop for AzureServicePrincipal {
    fn drop(&mut self) {
        wipe_string(&mut self.client_secret);
    }
}

#[derive(Clone)]
struct CachedToken {
    access_token: String,
    expires_at_unix: i64,
}

impl Drop for CachedToken {
    fn drop(&mut self) {
        wipe_string(&mut self.access_token);
    }
}

static AZURE_TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();
static AZURE_REFRESH_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

fn global_cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    AZURE_TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn refresh_lock_for(key: &str) -> Arc<Mutex<()>> {
    let locks = AZURE_REFRESH_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// 清除全局缓存中的全部 Azure OAuth2 Token（用于账号变更/删除或锁库）。
pub fn clear_token_cache() {
    if let Some(cache) = AZURE_TOKEN_CACHE.get() {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
    if let Some(locks) = AZURE_REFRESH_LOCKS.get() {
        let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
}

fn validate_tenant_id(tenant_id: &str) -> Result<(), CloudError> {
    let valid = !tenant_id.is_empty()
        && tenant_id.len() <= 128
        && tenant_id != "."
        && tenant_id != ".."
        && !tenant_id.contains("..")
        && !tenant_id.starts_with('.')
        && !tenant_id.ends_with('.')
        && tenant_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    if !valid {
        return Err(CloudError::Auth(format!(
            "Azure tenant_id 格式非法: {}",
            truncate_utf8_chars(tenant_id, 40)
        )));
    }
    Ok(())
}

/// 从 `AccountCredential` 提取并校验 Azure Service Principal 三元组配置。
pub fn parse_azure_service_principal(
    cred: &AccountCredential,
) -> Result<AzureServicePrincipal, CloudError> {
    let tenant_id = cred
        .extra
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::Auth("Azure 账号缺少 extra.tenant_id 配置".into()))?
        .to_string();
    validate_tenant_id(&tenant_id)?;

    let client_id = cred
        .extra
        .get("client_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::Auth("Azure 账号缺少 extra.client_id 配置".into()))?
        .to_string();

    let client_secret = cred.access_key_secret.trim().to_string();
    if client_secret.is_empty() {
        return Err(CloudError::Auth("Azure 账号缺少 client_secret 凭据".into()));
    }

    Ok(AzureServicePrincipal {
        tenant_id,
        client_id,
        client_secret,
    })
}

/// 构造 Azure AD OAuth2 `client_credentials` 表单请求体。
pub fn build_azure_token_form_body(sp: &AzureServicePrincipal, scope: &str) -> String {
    format!(
        "grant_type=client_credentials&client_id={}&client_secret={}&scope={}",
        percent_encode(&sp.client_id),
        percent_encode(&sp.client_secret),
        percent_encode(scope)
    )
}

/// 构造 Azure AD 默认 OAuth2 v2.0 Token URL。
pub fn default_azure_token_endpoint(tenant_id: &str) -> String {
    format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
        tenant_id
    )
}

/// 获取 Azure ARM `access_token`（带进程内过期缓存与提前 60 秒刷新）。
pub fn get_azure_access_token(cred: &AccountCredential) -> Result<String, CloudError> {
    get_azure_access_token_with_endpoint(cred, None)
}

/// 获取 Azure ARM `access_token`，支持覆盖 Token 请求端点（用于本地 Mock 测试）。
pub fn get_azure_access_token_with_endpoint(
    cred: &AccountCredential,
    token_endpoint_override: Option<&str>,
) -> Result<String, CloudError> {
    let sp = parse_azure_service_principal(cred)?;
    let default_endpoint = default_azure_token_endpoint(&sp.tenant_id);
    let endpoint = token_endpoint_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_endpoint);
    let now_unix = chrono::Utc::now().timestamp();

    fetch_access_token_with_cache(global_cache(), &sp, endpoint, DEFAULT_AZURE_SCOPE, now_unix)
}

fn cache_key_for(endpoint: &str, sp: &AzureServicePrincipal, scope: &str) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        endpoint,
        sp.tenant_id,
        sp.client_id,
        scope,
        hex_sha256(sp.client_secret.as_bytes())
    )
}

fn fetch_access_token_with_cache(
    cache: &Mutex<HashMap<String, CachedToken>>,
    sp: &AzureServicePrincipal,
    endpoint: &str,
    scope: &str,
    now_unix: i64,
) -> Result<String, CloudError> {
    let key = cache_key_for(endpoint, sp, scope);

    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&key) {
            if now_unix.saturating_add(TOKEN_REFRESH_MARGIN_SECS) < entry.expires_at_unix {
                return Ok(entry.access_token.clone());
            }
        }
    }

    // 同键串行刷新，避免多区域并发同步同时击穿触发多次 OAuth2 请求
    let key_lock = refresh_lock_for(&key);
    let _refresh_guard = key_lock.lock().unwrap_or_else(|e| e.into_inner());

    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&key) {
            if now_unix.saturating_add(TOKEN_REFRESH_MARGIN_SECS) < entry.expires_at_unix {
                return Ok(entry.access_token.clone());
            }
        }
    }

    let secrets = [sp.client_secret.as_str(), sp.client_id.as_str()];
    let mut form_body = build_azure_token_form_body(sp, scope);

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

    let post_res = post_text(endpoint, headers, form_body.clone(), &secrets);
    wipe_string(&mut form_body);
    let (status, text) = post_res?;
    let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| CloudError::Api {
        code: format!("HTTP_{}", status),
        message: format!(
            "解析 Azure AD OAuth2 响应 JSON 失败 ({}): {}",
            e,
            truncate_utf8_chars(&redact_secrets(&text, &secrets), 240)
        ),
        request_id: None,
    })?;

    let has_err = body
        .get("error")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    if status >= 400 || has_err {
        return Err(map_azure_oauth_error(status, &body, &secrets));
    }

    let access_token = body["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::Auth("Azure AD OAuth2 响应未返回 access_token".into()))?
        .to_string();

    let expires_in = body["expires_in"]
        .as_i64()
        .or_else(|| {
            body["expires_in"]
                .as_str()
                .and_then(|s| s.trim().parse::<i64>().ok())
        })
        .unwrap_or(3599)
        .clamp(1, 86_400);

    let cached = CachedToken {
        access_token: access_token.clone(),
        expires_at_unix: now_unix.saturating_add(expires_in),
    };

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, entry| now_unix < entry.expires_at_unix);
    guard.insert(key, cached);

    Ok(access_token)
}

fn map_azure_oauth_error(status: u16, body: &serde_json::Value, secrets: &[&str]) -> CloudError {
    let err_code = body["error"].as_str().unwrap_or("").trim();
    let err_desc = body["error_description"].as_str().unwrap_or("").trim();
    let clean_desc = truncate_utf8_chars(&redact_secrets(err_desc, secrets), 360);
    let correlation_id = body["correlation_id"]
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let err_lower = err_code.to_ascii_lowercase();

    if status == 429 {
        return CloudError::Throttled(if clean_desc.is_empty() {
            "Azure AD 令牌换取请求频率超限".into()
        } else {
            format!("[{}] {}", err_code, clean_desc)
        });
    }

    if status == 403 && err_lower.is_empty() {
        return CloudError::Permission {
            hint: "请检查 Azure Service Principal 权限与角色分配（RBAC）".into(),
            raw: clean_desc,
        };
    }

    if status == 401
        || matches!(
            err_lower.as_str(),
            "invalid_client" | "unauthorized_client" | "invalid_request" | "invalid_grant"
        )
        || clean_desc.contains("AADSTS7000215")
        || clean_desc.contains("AADSTS700016")
        || clean_desc.contains("AADSTS90002")
    {
        return CloudError::Auth(if clean_desc.is_empty() {
            format!("Azure AD 鉴权失败 ({})", err_code)
        } else if err_code.is_empty() {
            clean_desc
        } else {
            format!("[{}] {}", err_code, clean_desc)
        });
    }

    CloudError::Api {
        code: if err_code.is_empty() {
            format!("HTTP_{}", status)
        } else {
            err_code.to_string()
        },
        message: if clean_desc.is_empty() {
            "Azure AD OAuth2 返回未知错误".to_string()
        } else {
            clean_desc
        },
        request_id: correlation_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProviderKind;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn test_azure_cred() -> AccountCredential {
        AccountCredential {
            account_id: "acc-azure".into(),
            account_name: "azure-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::default(),
            access_key_id: "sub-0001".into(),
            access_key_secret: "secret-azure-value-!@#".into(),
            extra: serde_json::json!({
                "tenant_id": "11111111-2222-3333-4444-555555555555",
                "client_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "subscription_id": "sub-0001"
            }),
        }
    }

    #[test]
    fn parses_service_principal_and_rejects_bad_tenant() {
        let cred = test_azure_cred();
        let sp = parse_azure_service_principal(&cred).unwrap();
        assert_eq!(sp.tenant_id, "11111111-2222-3333-4444-555555555555");
        assert_eq!(sp.client_id, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
        assert_eq!(sp.client_secret, "secret-azure-value-!@#");

        let body = build_azure_token_form_body(&sp, DEFAULT_AZURE_SCOPE);
        assert!(body.contains("grant_type=client_credentials"));
        assert!(body.contains("client_id=aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(body.contains("client_secret=secret-azure-value-%21%40%23"));
        assert!(body.contains("scope=https%3A%2F%2Fmanagement.azure.com%2F.default"));

        let mut bad = cred.clone();
        bad.extra = serde_json::json!({
            "tenant_id": "evil.com/path?x=1",
            "client_id": "cid"
        });
        assert!(matches!(
            parse_azure_service_principal(&bad),
            Err(CloudError::Auth(_))
        ));
    }

    #[test]
    fn token_cache_reuses_and_refreshes_before_expiry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.contains("grant_type=client_credentials"));
                assert!(req.contains("scope=https%3A%2F%2Fmanagement.azure.com%2F.default"));
                let seq = hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let body = serde_json::json!({
                    "token_type": "Bearer",
                    "expires_in": "3600",
                    "access_token": format!("eyJ-azure-token-{}", seq)
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let endpoint = format!("http://{}", addr);
        let sp = parse_azure_service_principal(&test_azure_cred()).unwrap();
        let cache = Mutex::new(HashMap::new());

        let t1 = fetch_access_token_with_cache(&cache, &sp, &endpoint, DEFAULT_AZURE_SCOPE, 2000)
            .unwrap();
        assert_eq!(t1, "eyJ-azure-token-1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let t2 = fetch_access_token_with_cache(&cache, &sp, &endpoint, DEFAULT_AZURE_SCOPE, 5500)
            .unwrap();
        assert_eq!(t2, "eyJ-azure-token-1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let t3 = fetch_access_token_with_cache(&cache, &sp, &endpoint, DEFAULT_AZURE_SCOPE, 5550)
            .unwrap();
        assert_eq!(t3, "eyJ-azure-token-2");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn maps_aad_error_and_redacts_client_secret() {
        let body = serde_json::json!({
            "error": "invalid_client",
            "error_description": "AADSTS7000215: Invalid client secret provided: secret-azure-value-!@#",
            "correlation_id": "corr-1"
        });
        let err = map_azure_oauth_error(401, &body, &["secret-azure-value-!@#", "cid"]);
        assert!(matches!(err, CloudError::Auth(_)));
        assert!(!err.to_string().contains("secret-azure-value-!@#"));
    }

    #[test]
    fn rejects_dot_tenant_ids_and_redacts_debug() {
        for bad_tid in [".", "..", "a..b", ".leading", "trailing."] {
            let mut bad = test_azure_cred();
            bad.extra = serde_json::json!({
                "tenant_id": bad_tid,
                "client_id": "cid"
            });
            assert!(
                matches!(
                    parse_azure_service_principal(&bad),
                    Err(CloudError::Auth(_))
                ),
                "tenant_id={bad_tid}"
            );
        }
        let sp = parse_azure_service_principal(&test_azure_cred()).unwrap();
        let dbg = format!("{sp:?}");
        assert!(!dbg.contains("secret-azure-value-!@#"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
