//! 腾讯云 API 3.0 TC3-HMAC-SHA256 签名实现（适用于 STS、CVM、Lighthouse）。

use super::{header_value, hex_encode, hex_sha256, hmac_sha256};
use crate::model::CloudError;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::fmt;

/// 构造腾讯云 TC3 Credential Scope：`<date>/<service>/tc3_request`。
pub fn tencent_credential_scope(date: &str, service: &str) -> String {
    format!("{}/{}/tc3_request", date, service)
}

/// 腾讯云已签名请求结果（Debug 输出已脱敏）。
#[derive(Clone)]
pub struct TencentSignedRequest {
    pub url: String,
    pub authorization: String,
    pub string_to_sign: String,
    pub canonical_request: String,
    pub signature: String,
    pub headers: HeaderMap,
}

impl fmt::Debug for TencentSignedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TencentSignedRequest")
            .field("url", &crate::http::redact_secrets(&self.url, &[]))
            .field("authorization", &"[REDACTED]")
            .field("signature", &"[REDACTED]")
            .field("header_count", &self.headers.len())
            .finish()
    }
}

/// 生成腾讯云 TC3-HMAC-SHA256 POST 请求签名（使用指定 UTC 日期与 Unix 时间戳）。
#[allow(clippy::too_many_arguments)]
pub fn sign_tc3_post(
    base_url: &str,
    host: &str,
    service: &str,
    action: &str,
    version: &str,
    region: Option<&str>,
    access_key_id: &str,
    access_key_secret: &str,
    payload: &str,
    timestamp: i64,
    date: &str,
) -> Result<TencentSignedRequest, CloudError> {
    let clean_host = host.trim().to_ascii_lowercase();
    let clean_service = service.trim();
    let clean_ak = access_key_id.trim();
    let clean_sk = access_key_secret.trim();
    let clean_date = date.trim();
    let ct = "application/json; charset=utf-8";
    let http_method = "POST";
    let canonical_uri = "/";
    let canonical_qs = "";
    let canonical_headers = format!("content-type:{}\nhost:{}\n", ct, clean_host);
    let signed_headers = "content-type;host";
    let hashed_payload = hex_sha256(payload.as_bytes());

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        http_method, canonical_uri, canonical_qs, canonical_headers, signed_headers, hashed_payload
    );

    let algorithm = "TC3-HMAC-SHA256";
    let credential_scope = tencent_credential_scope(clean_date, clean_service);
    let ts_str = timestamp.to_string();
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        algorithm,
        ts_str,
        credential_scope,
        hex_sha256(canonical_request.as_bytes())
    );

    let secret_date = hmac_sha256(format!("TC3{}", clean_sk).as_bytes(), clean_date.as_bytes());
    let secret_service = hmac_sha256(&secret_date, clean_service.as_bytes());
    let secret_signing = hmac_sha256(&secret_service, b"tc3_request");
    let signature = hex_encode(&hmac_sha256(&secret_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "{} Credential={}/{}, SignedHeaders={}, Signature={}",
        algorithm, clean_ak, credential_scope, signed_headers, signature
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static(ct),
    );
    headers.insert(
        HeaderName::from_static("host"),
        header_value("host", &clean_host)?,
    );
    headers.insert(
        HeaderName::from_static("x-tc-action"),
        header_value("x-tc-action", action)?,
    );
    headers.insert(
        HeaderName::from_static("x-tc-version"),
        header_value("x-tc-version", version)?,
    );
    headers.insert(
        HeaderName::from_static("x-tc-timestamp"),
        header_value("x-tc-timestamp", &ts_str)?,
    );
    if let Some(r) = region.filter(|r| !r.trim().is_empty()) {
        headers.insert(
            HeaderName::from_static("x-tc-region"),
            header_value("x-tc-region", r)?,
        );
    }
    headers.insert(
        HeaderName::from_static("authorization"),
        header_value("authorization", &authorization)?,
    );

    let url = base_url.trim_end_matches('/').to_string();
    Ok(TencentSignedRequest {
        url,
        authorization,
        string_to_sign,
        canonical_request,
        signature,
        headers,
    })
}

/// 使用当前系统 UTC 时间生成腾讯云 TC3 POST 签名请求。
#[allow(clippy::too_many_arguments)]
pub fn build_tc3_post(
    base_url: &str,
    host: &str,
    service: &str,
    action: &str,
    version: &str,
    region: Option<&str>,
    access_key_id: &str,
    access_key_secret: &str,
    payload: &str,
) -> Result<TencentSignedRequest, CloudError> {
    let now = chrono::Utc::now();
    let timestamp = now.timestamp();
    let date = now.format("%Y-%m-%d").to_string();
    sign_tc3_post(
        base_url,
        host,
        service,
        action,
        version,
        region,
        access_key_id,
        access_key_secret,
        payload,
        timestamp,
        &date,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tencent_credential_scope_and_tc3_signature_match_official_vector() {
        assert_eq!(
            tencent_credential_scope("2026-06-01", "cvm"),
            "2026-06-01/cvm/tc3_request"
        );

        // 对照腾讯云 TC3-HMAC-SHA256 算法（content-type;host 签名头）验证完整签名串与 Authorization
        let payload = r#"{"Limit": 1, "Filters": [{"Values": ["\u672a\u547d\u540d"], "Name": "instance-name"}]}"#;
        let signed = sign_tc3_post(
            "https://cvm.tencentcloudapi.com",
            "cvm.tencentcloudapi.com",
            "cvm",
            "DescribeInstances",
            "2017-03-12",
            Some("ap-guangzhou"),
            "AKIDz8krbsJ5yKBZQpn74WFkmLPx3*******",
            "Gu5t9xGARNpq86cd98joQYCN3*******",
            payload,
            1551113065,
            "2019-02-25",
        )
        .unwrap();

        assert_eq!(
            signed.signature,
            "2230eefd229f582d8b1b891af7107b91597240707d778ab3738f756258d7652c"
        );
        assert_eq!(
            signed.authorization,
            "TC3-HMAC-SHA256 Credential=AKIDz8krbsJ5yKBZQpn74WFkmLPx3*******/2019-02-25/cvm/tc3_request, SignedHeaders=content-type;host, Signature=2230eefd229f582d8b1b891af7107b91597240707d778ab3738f756258d7652c"
        );
        assert_eq!(
            signed
                .headers
                .get("x-tc-region")
                .and_then(|v| v.to_str().ok()),
            Some("ap-guangzhou")
        );
    }
}
