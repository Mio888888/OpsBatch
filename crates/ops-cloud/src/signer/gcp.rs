//! GCP Service Account RS256 JWT 签发与 OAuth2 Access Token 缓存换取模块。

use super::{hex_sha256, percent_encode};
use crate::http::{post_text, redact_secrets, truncate_utf8_chars};
use crate::model::{wipe_bytes, wipe_string, AccountCredential, CloudError};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, CONTENT_TYPE};
use ring::rand::SystemRandom;
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

/// GCP OAuth2 默认 Token 换取端点。
pub const DEFAULT_GCP_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
/// 允许的生产 GCP OAuth2 `token_uri` 主机白名单（防止 SSRF 与 JWT 泄露）。
const ALLOWED_GCP_TOKEN_HOSTS: [&str; 3] = [
    "oauth2.googleapis.com",
    "www.googleapis.com",
    "accounts.google.com",
];
/// GCP Compute Engine / Cloud Platform 默认授权 Scope。
pub const DEFAULT_GCP_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// Access Token 提前刷新缓冲窗口（秒）。
const TOKEN_REFRESH_MARGIN_SECS: i64 = 60;

/// 解析后的 GCP Service Account 凭据结构（Debug 已脱敏且 Drop 时清零私钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct GcpServiceAccount {
    /// Service Account 邮箱（JWT `iss`）
    pub client_email: String,
    /// PKCS#8 格式 RSA 私钥 PEM 文本
    pub private_key: String,
    /// OAuth2 Token 端点（默认 `https://oauth2.googleapis.com/token`）
    pub token_uri: String,
    /// 可选默认 GCP Project ID
    pub project_id: Option<String>,
    /// 可选私钥 ID（JWT Header `kid`）
    pub private_key_id: Option<String>,
}

impl fmt::Debug for GcpServiceAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GcpServiceAccount")
            .field("client_email", &self.client_email)
            .field("private_key", &"[REDACTED]")
            .field("token_uri", &self.token_uri)
            .field("project_id", &self.project_id)
            .field("private_key_id", &self.private_key_id)
            .finish()
    }
}

impl Drop for GcpServiceAccount {
    fn drop(&mut self) {
        wipe_string(&mut self.private_key);
    }
}

#[derive(Deserialize)]
struct RawServiceAccountJson {
    #[serde(default)]
    client_email: String,
    #[serde(default)]
    private_key: String,
    #[serde(default)]
    token_uri: String,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    private_key_id: Option<String>,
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

static GCP_TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();
static GCP_REFRESH_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

fn global_cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    GCP_TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn refresh_lock_for(key: &str) -> Arc<Mutex<()>> {
    let locks = GCP_REFRESH_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// 清除全局缓存中的全部 GCP OAuth2 Token（用于账号变更/删除或锁库）。
pub fn clear_token_cache() {
    if let Some(cache) = GCP_TOKEN_CACHE.get() {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
    if let Some(locks) = GCP_REFRESH_LOCKS.get() {
        let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
}

/// 严格校验 GCP Service Account 中的 `token_uri`，防止 SSRF 与签发 JWT 泄露到不受信任端点。
pub fn validate_gcp_token_uri(uri: &str) -> Result<(), CloudError> {
    let trimmed = uri.trim();
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
        CloudError::Auth(format!(
            "GCP Service Account token_uri 格式非法: {}",
            truncate_utf8_chars(trimmed, 80)
        ))
    })?;
    if parsed.scheme() != "https" {
        return Err(CloudError::Auth(
            "GCP Service Account token_uri 必须使用 HTTPS 协议".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CloudError::Auth(
            "GCP Service Account token_uri 不允许包含 userinfo".into(),
        ));
    }
    if parsed.port().is_some_and(|p| p != 443) {
        return Err(CloudError::Auth(
            "GCP Service Account token_uri 不允许指定非默认端口".into(),
        ));
    }
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_default();
    if !ALLOWED_GCP_TOKEN_HOSTS
        .iter()
        .any(|allowed| *allowed == host)
    {
        return Err(CloudError::Auth(format!(
            "GCP Service Account token_uri 主机不受信任: {}",
            truncate_utf8_chars(&host, 64)
        )));
    }
    Ok(())
}

/// 从 Keychain 存储的 Service Account JSON 文本解析凭据字段。
pub fn parse_service_account_json(raw_json: &str) -> Result<GcpServiceAccount, CloudError> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return Err(CloudError::Auth(
            "GCP Service Account JSON 凭据不能为空".into(),
        ));
    }

    let raw: RawServiceAccountJson = serde_json::from_str(trimmed).map_err(|e| {
        CloudError::Auth(format!(
            "解析 GCP Service Account JSON 失败，请确认粘贴了完整的 JSON 密钥文件: {}",
            redact_secrets(&e.to_string(), &[trimmed])
        ))
    })?;

    let client_email = raw.client_email.trim().to_string();
    if client_email.is_empty() {
        return Err(CloudError::Auth(
            "GCP Service Account JSON 缺少 client_email 字段".into(),
        ));
    }

    let private_key = raw.private_key.trim().to_string();
    if private_key.is_empty() {
        return Err(CloudError::Auth(
            "GCP Service Account JSON 缺少 private_key 字段".into(),
        ));
    }

    let token_uri = {
        let uri = raw.token_uri.trim();
        if uri.is_empty() {
            DEFAULT_GCP_TOKEN_URI.to_string()
        } else {
            validate_gcp_token_uri(uri)?;
            uri.to_string()
        }
    };

    let project_id = raw
        .project_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let private_key_id = raw
        .private_key_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(GcpServiceAccount {
        client_email,
        private_key,
        token_uri,
        project_id,
        private_key_id,
    })
}

/// 将 `-----BEGIN PRIVATE KEY-----` PKCS#8 PEM 私钥解析为 DER 字节切片。
pub fn pkcs8_pem_to_der(pem: &str) -> Result<Vec<u8>, CloudError> {
    let normalized = pem.replace("\\n", "\n");
    if normalized.contains("-----BEGIN RSA PRIVATE KEY-----") {
        return Err(CloudError::Auth(
            "GCP 私钥必须为 PKCS#8 格式（BEGIN PRIVATE KEY），暂不支持 PKCS#1（BEGIN RSA PRIVATE KEY）".into(),
        ));
    }

    const BEGIN_MARKER: &str = "-----BEGIN PRIVATE KEY-----";
    const END_MARKER: &str = "-----END PRIVATE KEY-----";

    let start_pos = normalized.find(BEGIN_MARKER).ok_or_else(|| {
        CloudError::Auth("GCP 私钥缺少 -----BEGIN PRIVATE KEY----- PKCS#8 PEM 头标识".into())
    })? + BEGIN_MARKER.len();

    let tail = &normalized[start_pos..];
    let end_pos = tail.find(END_MARKER).ok_or_else(|| {
        CloudError::Auth("GCP 私钥缺少 -----END PRIVATE KEY----- PKCS#8 PEM 尾标识".into())
    })?;

    let b64_clean: String = tail[..end_pos]
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if b64_clean.is_empty() {
        return Err(CloudError::Auth("GCP PKCS#8 私钥内容为空".into()));
    }

    let der = STANDARD
        .decode(b64_clean.as_bytes())
        .map_err(|e| CloudError::Auth(format!("解码 GCP PKCS#8 私钥 Base64 内容失败: {}", e)))?;
    if der.is_empty() {
        return Err(CloudError::Auth("解码后的 GCP PKCS#8 DER 密钥为空".into()));
    }
    Ok(der)
}

/// 使用 `ring::signature::RsaKeyPair` 与 `RSA_PKCS1_SHA256` 签发 RS256 JWT Assertion。
pub fn sign_gcp_jwt(
    sa: &GcpServiceAccount,
    scope: &str,
    now_unix: i64,
) -> Result<String, CloudError> {
    let mut der = pkcs8_pem_to_der(&sa.private_key)?;
    let key_pair_res = RsaKeyPair::from_pkcs8(&der);
    wipe_bytes(&mut der);
    let key_pair = key_pair_res.map_err(|_| {
        CloudError::Auth("GCP Service Account PKCS#8 RSA 私钥无效或受损，无法构造签名器".into())
    })?;

    let header = match &sa.private_key_id {
        Some(kid) => serde_json::json!({
            "alg": "RS256",
            "typ": "JWT",
            "kid": kid,
        }),
        None => serde_json::json!({
            "alg": "RS256",
            "typ": "JWT",
        }),
    };

    let claims = serde_json::json!({
        "iss": sa.client_email,
        "scope": scope,
        "aud": sa.token_uri,
        "iat": now_unix,
        "exp": now_unix + 3600,
    });

    let header_b64 = URL_SAFE_NO_PAD.encode(header.to_string().as_bytes());
    let claims_b64 = URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
    let signing_input = format!("{}.{}", header_b64, claims_b64);

    let rng = SystemRandom::new();
    let mut sig = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
        .map_err(|_| CloudError::Auth("签发 GCP RS256 JWT 失败".into()))?;

    let sig_b64 = URL_SAFE_NO_PAD.encode(&sig);
    Ok(format!("{}.{}", signing_input, sig_b64))
}

/// 获取 GCP OAuth2 `access_token`（带进程内按密钥缓存与提前 60 秒刷新）。
pub fn get_gcp_access_token(cred: &AccountCredential) -> Result<String, CloudError> {
    get_gcp_access_token_with_endpoint(cred, None)
}

/// 获取 GCP OAuth2 `access_token`，支持覆盖 Token 请求端点（用于本地 Mock 测试）。
pub fn get_gcp_access_token_with_endpoint(
    cred: &AccountCredential,
    token_endpoint_override: Option<&str>,
) -> Result<String, CloudError> {
    let sa = parse_service_account_json(&cred.access_key_secret)?;
    let endpoint = token_endpoint_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&sa.token_uri);
    let now_unix = chrono::Utc::now().timestamp();
    let secrets = [
        cred.access_key_secret.as_str(),
        sa.private_key.as_str(),
        cred.access_key_id.as_str(),
    ];

    fetch_access_token_with_cache(
        global_cache(),
        &sa,
        endpoint,
        DEFAULT_GCP_SCOPE,
        now_unix,
        &secrets,
    )
}

fn cache_key_for(endpoint: &str, sa: &GcpServiceAccount, scope: &str) -> String {
    format!(
        "{}|{}|{}|{}",
        endpoint,
        sa.client_email,
        scope,
        hex_sha256(sa.private_key.as_bytes())
    )
}

fn fetch_access_token_with_cache(
    cache: &Mutex<HashMap<String, CachedToken>>,
    sa: &GcpServiceAccount,
    endpoint: &str,
    scope: &str,
    now_unix: i64,
    secrets: &[&str],
) -> Result<String, CloudError> {
    let key = cache_key_for(endpoint, sa, scope);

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

    let mut jwt = sign_gcp_jwt(sa, scope, now_unix)?;
    let form_body = format!(
        "grant_type={}&assertion={}",
        percent_encode("urn:ietf:params:oauth:grant-type:jwt-bearer"),
        percent_encode(&jwt)
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

    let res = {
        let mut extended_secrets: Vec<&str> = secrets.to_vec();
        extended_secrets.push(jwt.as_str());

        let (status, text) = post_text(endpoint, headers, form_body, &extended_secrets)?;
        let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| CloudError::Api {
            code: format!("HTTP_{}", status),
            message: format!(
                "解析 GCP OAuth2 Token 响应 JSON 失败 ({}): {}",
                e,
                truncate_utf8_chars(&redact_secrets(&text, &extended_secrets), 240)
            ),
            request_id: None,
        })?;

        let has_err = body
            .get("error")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
        if status >= 400 || has_err {
            Err(map_gcp_oauth_error(status, &body, &extended_secrets))
        } else {
            Ok(body)
        }
    };
    wipe_string(&mut jwt);
    let body = res?;

    let access_token = body["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::Auth("GCP OAuth2 响应未返回 access_token".into()))?
        .to_string();

    let expires_in = body["expires_in"]
        .as_i64()
        .or_else(|| {
            body["expires_in"]
                .as_str()
                .and_then(|s| s.trim().parse::<i64>().ok())
        })
        .unwrap_or(3600)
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

fn map_gcp_oauth_error(status: u16, body: &serde_json::Value, secrets: &[&str]) -> CloudError {
    let err_code = body["error"].as_str().unwrap_or("").trim();
    let err_desc = body["error_description"]
        .as_str()
        .or_else(|| body["error"]["message"].as_str())
        .unwrap_or("")
        .trim();
    let clean_desc = truncate_utf8_chars(&redact_secrets(err_desc, secrets), 320);
    let err_lower = err_code.to_ascii_lowercase();

    if status == 429 || err_lower.contains("rate_limit") {
        return CloudError::Throttled(if clean_desc.is_empty() {
            "GCP OAuth2 请求频率超限".into()
        } else {
            format!("[{}] {}", err_code, clean_desc)
        });
    }

    if status == 403 && err_lower.is_empty() {
        return CloudError::Permission {
            hint: "请检查 GCP Service Account 权限与 IAM 角色绑定".into(),
            raw: clean_desc,
        };
    }

    if status == 401
        || matches!(
            err_lower.as_str(),
            "invalid_grant"
                | "invalid_client"
                | "unauthorized_client"
                | "invalid_request"
                | "invalid_scope"
        )
    {
        return CloudError::Auth(if clean_desc.is_empty() {
            format!("GCP OAuth2 鉴权失败 ({})", err_code)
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
            "GCP OAuth2 返回未知错误".to_string()
        } else {
            clean_desc
        },
        request_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // 仅用于单元测试的离线随机生成 RSA-2048 PKCS#8 私钥（非真实账号凭据）
    const TEST_RSA_PKCS8_PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC2jNLRLl//0V1f\n\
b4T4hpYNNQzC+OVgBes/IFA0B3SqJJPuw/L/vRrV8YneaZHbCEB7LKgLNxFL9pXV\n\
Az9r9uUSUyCaSkBUbfHptlHclP9gIL95kCsH2U7JESk+YYoLVjTbTF3ADbRfp8I9\n\
hLim8AlYse/yNqgUBjBE27RB5DQCV9cvJBF4SqinTXVXy/dgsRUYpEAjFqTWwYbH\n\
XLUugu+SrB7swHq2VmBG7M2xTMEbMiS3axsRymFYDBur+kT+lOoSPyRJL1o+NWmS\n\
wqIp+IFCgtlrLLVEQgPdbYLfcYYFjUSeT980J2gatIG9Xv/ystZqZJM0LMIpV0zb\n\
PqrZI1TZAgMBAAECggEBAKJbBtiSRUExRLkvZvTeRjAC4ZG6ac6IFRy0sYBErUbx\n\
dzxgvAsldeuXgcX04IsMgMTMB7zJwjFsYv/rfomYMU2l7xYqOaKdkg0JYS8suSAW\n\
oBUO2qaFZ+O9xo+7klnY1vO/rJW12plEi6XJF60pSTbAMqaaY8xDYMStHlmIC5WU\n\
Z20Kk3C87vyguEMX6/cLiquerQOzeDt+0LudoD+3Xnueh1hG13urQDxjKclXttL+\n\
ZvveM5Fd9+LAzygLMlO90fyxjhBcYO43GeQZi9ANxpcz+rDli55tXQZ/kmLPR2rY\n\
gCmOacJFe03GZirls++qMtWo4SSYpeEZKBeWRBE67h0CgYEA4SNbtQ4fi5DHOZ8z\n\
vf6qBTKiz4wOVuT8SwwtQW7hIW+W9yT3HidhfCm2GsV0tr8QNoJo6qzyi6whu8BE\n\
IecijwuERBMb97FCAW8XpxUjhwSlQ+Rvd+rwzI1q8AE3D2QOSRQkOvWsaLQ70LQ8\n\
7FSpQB/U0Z59HdtCtzIdbMXnsdsCgYEAz5Lyw6PSQ3IeHrd7jXJ0wCsu9fHGUGZU\n\
w8y5xZoU5NXThUZpyXhxrt7qOT3NS/hCr8OS8e1zjdTzro6MyMGHUM//hlh9bhKf\n\
fdtwRKMP1AokZLIpmAlJA5wc8JNNIg+plMUI4+Uqt5EnoKbo3ut26FuGYmgcUR25\n\
QnnmhIxGFFsCgYEArCRa9J8t44r5qcdeysEzwvGqp0MRm8NOXRucZtGe9e/a4HG1\n\
Oasm0Mcb5HBiA3EntmYUTouakM02pdYmwj12oSVPJrXtxoAUVgBZd3mkRpJ4wuah\n\
jHFpWR4wS/7B2NTKT3pFEYfTIePdcIC/rHw3RT6RfQ3P4MpLwsNg2FCiDc0CgYBJ\n\
J5fpPT4oSPq2hqHDmvfslguJ4DitMzNigi9ipcgBUh6m1McJmyotoCBaJh7JTGhs\n\
O3f5TV8xOEDdXx3czt/aqkN63IrwFR4ipAiwF+vHJf/ngSbJj1QtMoK8gp1niK+S\n\
X9KfRq/EXCLkKo7dqYyRnVgCLID2UYxuEjocsrcsCwKBgH8E1MmSFSQ+5kQh0yv9\n\
l54zQRxtE4ktrIyS63uEc0c92FNEoFTCD0ANjNXxmAt8C7gY1lcEBKrQ43UcVhhU\n\
AqqogxWAUiYsJ2uPqWgME+ZC8GdRb1eMiVbigqHP0d0fh7elPAUfqlbAtuHI7QTt\n\
R3ar7+fjqNexvaMOua8FuuIu\n\
-----END PRIVATE KEY-----";

    fn build_test_sa_json(token_uri: &str) -> String {
        serde_json::json!({
            "type": "service_account",
            "project_id": "demo-project-123",
            "private_key_id": "key-id-001",
            "private_key": TEST_RSA_PKCS8_PEM,
            "client_email": "ops-sync@demo-project-123.iam.gserviceaccount.com",
            "token_uri": token_uri
        })
        .to_string()
    }

    #[test]
    fn parse_sa_and_sign_rs256_jwt_verifiable_by_ring() {
        let sa_json = build_test_sa_json("");
        let sa = parse_service_account_json(&sa_json).unwrap();
        assert_eq!(sa.token_uri, DEFAULT_GCP_TOKEN_URI);
        assert_eq!(sa.project_id.as_deref(), Some("demo-project-123"));

        let now = 1_760_000_000i64;
        let jwt = sign_gcp_jwt(&sa, DEFAULT_GCP_SCOPE, now).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert!(!parts[2].is_empty());

        let header_bytes = URL_SAFE_NO_PAD.decode(parts[0]).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&header_bytes).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["typ"], "JWT");
        assert_eq!(header["kid"], "key-id-001");

        let claims_bytes = URL_SAFE_NO_PAD.decode(parts[1]).unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&claims_bytes).unwrap();
        assert_eq!(claims["iss"], sa.client_email);
        assert_eq!(claims["scope"], DEFAULT_GCP_SCOPE);
        assert_eq!(claims["aud"], DEFAULT_GCP_TOKEN_URI);
        assert_eq!(claims["iat"], now);
        assert_eq!(claims["exp"], now + 3600);

        // 使用从同份 PKCS#8 DER 解析的公钥验证 RS256 签名真实有效
        let der = pkcs8_pem_to_der(&sa.private_key).unwrap();
        let key_pair = RsaKeyPair::from_pkcs8(&der).unwrap();
        let public_key =
            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key_pair.public().as_ref());
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert!(public_key
            .verify(signing_input.as_bytes(), &sig_bytes)
            .is_ok());
    }

    #[test]
    fn pkcs8_pem_rejects_pkcs1_or_missing_markers() {
        let pkcs1 = "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----";
        assert!(matches!(pkcs8_pem_to_der(pkcs1), Err(CloudError::Auth(_))));
        assert!(matches!(
            pkcs8_pem_to_der("not a pem"),
            Err(CloudError::Auth(_))
        ));
    }

    #[test]
    fn token_cache_reuses_valid_token_and_refreshes_within_60s() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hit_count = Arc::new(AtomicUsize::new(0));
        let hit_count_srv = Arc::clone(&hit_count);

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req
                    .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer"));
                assert!(req.contains("assertion="));
                let seq = hit_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let body = serde_json::json!({
                    "access_token": format!("ya29.mock-token-{}", seq),
                    "expires_in": 3600,
                    "token_type": "Bearer"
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
        let sa = parse_service_account_json(&build_test_sa_json(DEFAULT_GCP_TOKEN_URI)).unwrap();
        let cache = Mutex::new(HashMap::new());

        // t=1000 首次获取，expires_at = 4600
        let t1 =
            fetch_access_token_with_cache(&cache, &sa, &endpoint, DEFAULT_GCP_SCOPE, 1000, &[])
                .unwrap();
        assert_eq!(t1, "ya29.mock-token-1");
        assert_eq!(hit_count.load(Ordering::SeqCst), 1);

        // t=4500（距过期 100s > 60s），应直接复用缓存
        let t2 =
            fetch_access_token_with_cache(&cache, &sa, &endpoint, DEFAULT_GCP_SCOPE, 4500, &[])
                .unwrap();
        assert_eq!(t2, "ya29.mock-token-1");
        assert_eq!(hit_count.load(Ordering::SeqCst), 1);

        // t=4545（距过期 55s <= 60s），触发提前刷新
        let t3 =
            fetch_access_token_with_cache(&cache, &sa, &endpoint, DEFAULT_GCP_SCOPE, 4545, &[])
                .unwrap();
        assert_eq!(t3, "ya29.mock-token-2");
        assert_eq!(hit_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn maps_oauth_error_and_redacts_secrets() {
        let body = serde_json::json!({
            "error": "invalid_grant",
            "error_description": "Invalid JWT Signature with secret-leak-xyz"
        });
        let err = map_gcp_oauth_error(400, &body, &["secret-leak-xyz"]);
        assert!(matches!(err, CloudError::Auth(_)));
        assert!(!err.to_string().contains("secret-leak-xyz"));
    }

    #[test]
    fn rejects_untrusted_token_uri_and_redacts_debug() {
        for bad_uri in [
            "http://oauth2.googleapis.com/token",
            "http://127.0.0.1:8080/token",
            "https://evil.example/collect",
            "https://user:pass@oauth2.googleapis.com/token",
            "https://oauth2.googleapis.com:8443/token",
        ] {
            let err = parse_service_account_json(&build_test_sa_json(bad_uri));
            assert!(matches!(err, Err(CloudError::Auth(_))), "uri={bad_uri}");
        }

        let sa = parse_service_account_json(&build_test_sa_json(DEFAULT_GCP_TOKEN_URI)).unwrap();
        let dbg = format!("{sa:?}");
        assert!(!dbg.contains("MIIEvgIBADANBg"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
