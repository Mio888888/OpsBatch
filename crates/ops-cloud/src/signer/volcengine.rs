//! 火山引擎 OpenAPI `HMAC-SHA256`（类 SigV4）签名实现（适用于 STS、ECS、VPC、EBS）。

use super::{
    canonical_query_string, header_name, header_value, hex_encode, hex_sha256, hmac_sha256,
    percent_encode,
};
use crate::model::CloudError;
use reqwest::header::{HeaderMap, HeaderName};
use std::collections::BTreeMap;
use std::fmt;

/// 火山引擎 `HMAC-SHA256` 已签名请求结果（Debug 输出已脱敏）。
#[derive(Clone)]
pub struct VolcengineSignedRequest {
    pub url: String,
    pub authorization: String,
    pub canonical_request: String,
    pub string_to_sign: String,
    pub signature: String,
    pub headers: HeaderMap,
}

impl fmt::Debug for VolcengineSignedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VolcengineSignedRequest")
            .field("url", &crate::http::redact_secrets(&self.url, &[]))
            .field("authorization", &"[REDACTED]")
            .field("signature", &"[REDACTED]")
            .field("header_count", &self.headers.len())
            .finish()
    }
}

fn canonicalize_volcengine_uri(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    let with_slash = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{}", trimmed)
    };
    let trailing = with_slash.ends_with('/');
    let parts: Vec<String> = with_slash
        .split('/')
        .enumerate()
        .filter(|(idx, seg)| *idx == 0 || !seg.is_empty())
        .map(|(_, seg)| percent_encode(seg))
        .collect();
    if parts.is_empty() {
        return "/".to_string();
    }
    let mut out = parts.join("/");
    if out.is_empty() || (trailing && !out.ends_with('/')) {
        out.push('/');
    }
    out
}

/// 使用指定 UTC 日期时间（`x_date`: `YYYYMMDDTHHMMSSZ`、`short_date`: `YYYYMMDD`）生成火山引擎签名请求。
#[allow(clippy::too_many_arguments)]
pub fn sign_volcengine_request(
    method: &str,
    base_url: &str,
    host: &str,
    path: &str,
    region: &str,
    service: &str,
    query_params: &BTreeMap<String, String>,
    content_type: Option<&str>,
    body: &[u8],
    access_key_id: &str,
    access_key_secret: &str,
    x_date: &str,
    short_date: &str,
) -> Result<VolcengineSignedRequest, CloudError> {
    let method_upper = method.trim().to_ascii_uppercase();
    let canonical_uri = canonicalize_volcengine_uri(path);
    let canonical_query = canonical_query_string(query_params);

    let payload_hash = hex_sha256(body);

    let mut header_map: BTreeMap<String, String> = BTreeMap::new();
    if let Some(ct) = content_type.map(str::trim).filter(|s| !s.is_empty()) {
        header_map.insert("content-type".to_string(), ct.to_string());
    }
    header_map.insert("host".to_string(), host.trim().to_ascii_lowercase());
    header_map.insert("x-content-sha256".to_string(), payload_hash.clone());
    header_map.insert("x-date".to_string(), x_date.trim().to_string());

    let mut canonical_headers = String::new();
    let mut signed_keys = Vec::with_capacity(header_map.len());
    for (k, v) in &header_map {
        canonical_headers.push_str(&format!("{}:{}\n", k, v));
        signed_keys.push(k.as_str());
    }
    let signed_headers = signed_keys.join(";");

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method_upper,
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let algorithm = "HMAC-SHA256";
    let credential_scope = format!(
        "{}/{}/{}/request",
        short_date.trim(),
        region.trim(),
        service.trim()
    );
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        algorithm,
        x_date.trim(),
        credential_scope,
        hex_sha256(canonical_request.as_bytes())
    );

    // 火山引擎派生密钥以原始 SK 作为初始密钥，末尾阶段使用 "request"
    let k_date = hmac_sha256(
        access_key_secret.trim().as_bytes(),
        short_date.trim().as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.trim().as_bytes());
    let k_service = hmac_sha256(&k_region, service.trim().as_bytes());
    let k_signing = hmac_sha256(&k_service, b"request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "{} Credential={}/{}, SignedHeaders={}, Signature={}",
        algorithm,
        access_key_id.trim(),
        credential_scope,
        signed_headers,
        signature
    );

    let mut headers = HeaderMap::new();
    for (k, v) in &header_map {
        let name = header_name(k)?;
        let val = header_value(k, v)?;
        headers.insert(name, val);
    }
    headers.insert(
        HeaderName::from_static("authorization"),
        header_value("authorization", &authorization)?,
    );

    let clean_base = base_url.trim_end_matches('/');
    let url = if canonical_query.is_empty() {
        format!("{}{}", clean_base, canonical_uri)
    } else {
        format!("{}{}?{}", clean_base, canonical_uri, canonical_query)
    };

    Ok(VolcengineSignedRequest {
        url,
        authorization,
        canonical_request,
        string_to_sign,
        signature,
        headers,
    })
}

/// 使用当前系统 UTC 时间生成火山引擎 `HMAC-SHA256` 签名请求。
#[allow(clippy::too_many_arguments)]
pub fn build_volcengine_request(
    method: &str,
    base_url: &str,
    host: &str,
    path: &str,
    region: &str,
    service: &str,
    query_params: &BTreeMap<String, String>,
    content_type: Option<&str>,
    body: &[u8],
    access_key_id: &str,
    access_key_secret: &str,
) -> Result<VolcengineSignedRequest, CloudError> {
    let now = chrono::Utc::now();
    let x_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let short_date = now.format("%Y%m%d").to_string();
    sign_volcengine_request(
        method,
        base_url,
        host,
        path,
        region,
        service,
        query_params,
        content_type,
        body,
        access_key_id,
        access_key_secret,
        &x_date,
        &short_date,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volcengine_hmac_sha256_matches_deterministic_vectors() {
        let mut params = BTreeMap::new();
        params.insert("Action".to_string(), "DescribeInstances".to_string());
        params.insert("Version".to_string(), "2020-04-01".to_string());

        let signed = sign_volcengine_request(
            "GET",
            "https://open.volcengineapi.com",
            "open.volcengineapi.com",
            "/",
            "cn-beijing",
            "ecs",
            &params,
            None,
            b"",
            "AKLT_VOLC_TEST",
            "SK_VOLC_SECRET_TEST",
            "20261204T120000Z",
            "20261204",
        )
        .unwrap();

        let expected_canonical = concat!(
            "GET\n",
            "/\n",
            "Action=DescribeInstances&Version=2020-04-01\n",
            "host:open.volcengineapi.com\n",
            "x-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n",
            "x-date:20261204T120000Z\n",
            "\n",
            "host;x-content-sha256;x-date\n",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(signed.canonical_request, expected_canonical);

        let expected_sts = format!(
            "HMAC-SHA256\n20261204T120000Z\n20261204/cn-beijing/ecs/request\n{}",
            hex_sha256(expected_canonical.as_bytes())
        );
        assert_eq!(signed.string_to_sign, expected_sts);

        let k_date = hmac_sha256(b"SK_VOLC_SECRET_TEST", b"20261204");
        let k_region = hmac_sha256(&k_date, b"cn-beijing");
        let k_service = hmac_sha256(&k_region, b"ecs");
        let k_signing = hmac_sha256(&k_service, b"request");
        let expected_sig = hex_encode(&hmac_sha256(&k_signing, expected_sts.as_bytes()));

        assert_eq!(signed.signature, expected_sig);
        assert_eq!(
            signed.authorization,
            format!(
                "HMAC-SHA256 Credential=AKLT_VOLC_TEST/20261204/cn-beijing/ecs/request, SignedHeaders=host;x-content-sha256;x-date, Signature={}",
                expected_sig
            )
        );
        assert_eq!(
            signed.url,
            "https://open.volcengineapi.com/?Action=DescribeInstances&Version=2020-04-01"
        );

        // 验证带 JSON Body 的 POST 签名包含 content-type 签名头
        let post_signed = sign_volcengine_request(
            "POST",
            "https://open.volcengineapi.com",
            "open.volcengineapi.com",
            "/",
            "cn-beijing",
            "vpc",
            &BTreeMap::from([
                (
                    "Action".to_string(),
                    "AuthorizeSecurityGroupIngress".to_string(),
                ),
                ("Version".to_string(), "2020-04-01".to_string()),
            ]),
            Some("application/json"),
            br#"{"SecurityGroupId":"sg-1"}"#,
            "AKLT_VOLC_TEST",
            "SK_VOLC_SECRET_TEST",
            "20261204T120000Z",
            "20261204",
        )
        .unwrap();
        assert!(post_signed
            .canonical_request
            .contains("content-type:application/json\nhost:open.volcengineapi.com\n"));
        assert!(post_signed
            .authorization
            .contains("SignedHeaders=content-type;host;x-content-sha256;x-date"));
    }
}
