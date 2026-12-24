//! 华为云 API `SDK-HMAC-SHA256` 签名实现（适用于 IAM、ECS、VPC、EVS）。

use super::{
    canonical_query_string, header_name, header_value, hex_encode, hex_sha256, hmac_sha256,
    percent_encode,
};
use crate::model::CloudError;
use reqwest::header::{HeaderMap, HeaderName};
use std::collections::BTreeMap;
use std::fmt;

/// 华为云 `SDK-HMAC-SHA256` 已签名请求结果（Debug 输出已脱敏）。
#[derive(Clone)]
pub struct HuaweiSignedRequest {
    pub url: String,
    pub authorization: String,
    pub canonical_request: String,
    pub string_to_sign: String,
    pub signature: String,
    pub headers: HeaderMap,
}

impl fmt::Debug for HuaweiSignedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HuaweiSignedRequest")
            .field("url", &crate::http::redact_secrets(&self.url, &[]))
            .field("authorization", &"[REDACTED]")
            .field("signature", &"[REDACTED]")
            .field("header_count", &self.headers.len())
            .finish()
    }
}

/// 按路径段执行 RFC 3986 编码并折叠重复 `/`，按原始路径保留首尾 `/` 语义。
fn encode_huawei_path_segments(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    let trailing = trimmed.ends_with('/');
    let mut encoded_segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            continue;
        }
        encoded_segments.push(percent_encode(seg));
    }
    if encoded_segments.is_empty() {
        return "/".to_string();
    }
    let mut uri = format!("/{}", encoded_segments.join("/"));
    if trailing && !uri.ends_with('/') {
        uri.push('/');
    }
    uri
}

/// 构造华为云规范化 URI（按路径段执行 RFC 3986 编码，并按规范保证以 `/` 结尾）。
pub fn canonicalize_huawei_uri(path: &str) -> String {
    let mut uri = encode_huawei_path_segments(path);
    if !uri.ends_with('/') {
        uri.push('/');
    }
    uri
}

/// 使用指定的 `X-Sdk-Date`（格式 `YYYYMMDDTHHMMSSZ`）生成华为云 `SDK-HMAC-SHA256` 签名请求。
#[allow(clippy::too_many_arguments)]
pub fn sign_huawei_hmac_sha256(
    method: &str,
    base_url: &str,
    host: &str,
    path: &str,
    query_params: &BTreeMap<String, String>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    access_key_id: &str,
    access_key_secret: &str,
    sdk_date: &str,
) -> Result<HuaweiSignedRequest, CloudError> {
    let method_upper = method.trim().to_ascii_uppercase();
    let canonical_uri = canonicalize_huawei_uri(path);
    let canonical_query = canonical_query_string(query_params);

    let mut header_map: BTreeMap<String, String> = BTreeMap::new();
    header_map.insert("host".to_string(), host.trim().to_ascii_lowercase());
    header_map.insert("x-sdk-date".to_string(), sdk_date.trim().to_string());
    for (k, v) in extra_headers {
        let key_lower = k.trim().to_ascii_lowercase();
        if !key_lower.is_empty() {
            header_map.insert(key_lower, v.trim().to_string());
        }
    }

    let mut canonical_headers = String::new();
    let mut signed_keys = Vec::with_capacity(header_map.len());
    for (k, v) in &header_map {
        canonical_headers.push_str(&format!("{}:{}\n", k, v));
        signed_keys.push(k.as_str());
    }
    let signed_headers = signed_keys.join(";");
    let payload_hash = hex_sha256(body);

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method_upper,
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let algorithm = "SDK-HMAC-SHA256";
    let string_to_sign = format!(
        "{}\n{}\n{}",
        algorithm,
        sdk_date.trim(),
        hex_sha256(canonical_request.as_bytes())
    );

    let signature = hex_encode(&hmac_sha256(
        access_key_secret.trim().as_bytes(),
        string_to_sign.as_bytes(),
    ));

    let authorization = format!(
        "{} Access={}, SignedHeaders={}, Signature={}",
        algorithm,
        access_key_id.trim(),
        signed_headers,
        signature
    );

    let mut headers = HeaderMap::new();
    for (k, v) in &header_map {
        let name = header_name(k)?;
        let val = header_value(k, v)?;
        headers.insert(name, val);
    }
    let auth_val = header_value("authorization", &authorization)?;
    headers.insert(HeaderName::from_static("authorization"), auth_val);

    let clean_base = base_url.trim_end_matches('/');
    // 复用逐段 RFC 3986 编码后的路径构造请求 URL，与 canonical_uri 保持完全一致
    let encoded_path = encode_huawei_path_segments(path);

    let url = if canonical_query.is_empty() {
        format!("{}{}", clean_base, encoded_path)
    } else {
        format!("{}{}?{}", clean_base, encoded_path, canonical_query)
    };

    Ok(HuaweiSignedRequest {
        url,
        authorization,
        canonical_request,
        string_to_sign,
        signature,
        headers,
    })
}

/// 使用当前系统 UTC 时间生成华为云 `SDK-HMAC-SHA256` 签名请求。
#[allow(clippy::too_many_arguments)]
pub fn build_huawei_signed_request(
    method: &str,
    base_url: &str,
    host: &str,
    path: &str,
    query_params: &BTreeMap<String, String>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    access_key_id: &str,
    access_key_secret: &str,
) -> Result<HuaweiSignedRequest, CloudError> {
    let sdk_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    sign_huawei_hmac_sha256(
        method,
        base_url,
        host,
        path,
        query_params,
        extra_headers,
        body,
        access_key_id,
        access_key_secret,
        &sdk_date,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huawei_canonical_uri_appends_trailing_slash() {
        assert_eq!(canonicalize_huawei_uri("/"), "/");
        assert_eq!(canonicalize_huawei_uri(""), "/");
        assert_eq!(
            canonicalize_huawei_uri("/v1/proj-1/cloudservers/detail"),
            "/v1/proj-1/cloudservers/detail/"
        );
        assert_eq!(canonicalize_huawei_uri("/v3/projects/"), "/v3/projects/");
    }

    #[test]
    fn huawei_sdk_hmac_sha256_matches_deterministic_vectors() {
        let mut query = BTreeMap::new();
        query.insert("limit".to_string(), "100".to_string());
        query.insert("offset".to_string(), "1".to_string());

        let signed_get = sign_huawei_hmac_sha256(
            "GET",
            "https://ecs.cn-north-4.myhuaweicloud.com",
            "ecs.cn-north-4.myhuaweicloud.com",
            "/v1/proj-001/cloudservers/detail",
            &query,
            &[],
            b"",
            "HW_AK_TEST",
            "HW_SK_SECRET_TEST",
            "20261204T120000Z",
        )
        .unwrap();

        let expected_canonical_get = concat!(
            "GET\n",
            "/v1/proj-001/cloudservers/detail/\n",
            "limit=100&offset=1\n",
            "host:ecs.cn-north-4.myhuaweicloud.com\n",
            "x-sdk-date:20261204T120000Z\n",
            "\n",
            "host;x-sdk-date\n",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(signed_get.canonical_request, expected_canonical_get);

        let expected_sts_get = format!(
            "SDK-HMAC-SHA256\n20261204T120000Z\n{}",
            hex_sha256(expected_canonical_get.as_bytes())
        );
        assert_eq!(signed_get.string_to_sign, expected_sts_get);
        let expected_sig_get = hex_encode(&hmac_sha256(
            b"HW_SK_SECRET_TEST",
            expected_sts_get.as_bytes(),
        ));
        assert_eq!(signed_get.signature, expected_sig_get);
        assert_eq!(
            signed_get.authorization,
            format!(
                "SDK-HMAC-SHA256 Access=HW_AK_TEST, SignedHeaders=host;x-sdk-date, Signature={}",
                expected_sig_get
            )
        );
        assert_eq!(
            signed_get.url,
            "https://ecs.cn-north-4.myhuaweicloud.com/v1/proj-001/cloudservers/detail?limit=100&offset=1"
        );
        assert_eq!(
            signed_get
                .headers
                .get("x-sdk-date")
                .and_then(|v| v.to_str().ok()),
            Some("20261204T120000Z")
        );

        // 验证带 JSON 载荷的 POST 签名
        let body = br#"{"os-start":{"servers":[{"id":"srv-1"}]}}"#;
        let signed_post = sign_huawei_hmac_sha256(
            "POST",
            "https://ecs.cn-north-4.myhuaweicloud.com",
            "ecs.cn-north-4.myhuaweicloud.com",
            "/v1/proj-001/cloudservers/action",
            &BTreeMap::new(),
            &[("Content-Type", "application/json")],
            body,
            "HW_AK_TEST",
            "HW_SK_SECRET_TEST",
            "20261204T120000Z",
        )
        .unwrap();
        assert!(signed_post
            .canonical_request
            .contains("content-type:application/json\nhost:ecs.cn-north-4.myhuaweicloud.com\nx-sdk-date:20261204T120000Z\n\ncontent-type;host;x-sdk-date\n"));
        assert!(signed_post
            .authorization
            .starts_with("SDK-HMAC-SHA256 Access=HW_AK_TEST, SignedHeaders=content-type;host;x-sdk-date, Signature="));
        assert_eq!(signed_post.signature.len(), 64);

        // 含特殊字符路径应与 canonical_request 同步进行 percent_encode
        let encoded_req = sign_huawei_hmac_sha256(
            "GET",
            "https://ecs.cn-north-4.myhuaweicloud.com",
            "ecs.cn-north-4.myhuaweicloud.com",
            "/v1/proj 001/cloudservers",
            &BTreeMap::new(),
            &[],
            b"",
            "HW_AK_TEST",
            "HW_SK_SECRET_TEST",
            "20261204T120000Z",
        )
        .unwrap();
        assert!(encoded_req.url.ends_with("/v1/proj%20001/cloudservers"));

        // AK 含换行控制符应明确报错而不是发出无 Authorization 请求
        assert!(matches!(
            sign_huawei_hmac_sha256(
                "GET",
                "https://ecs.cn-north-4.myhuaweicloud.com",
                "ecs.cn-north-4.myhuaweicloud.com",
                "/v1/proj-001",
                &BTreeMap::new(),
                &[],
                b"",
                "BAD\nAK",
                "SK",
                "20261204T120000Z",
            ),
            Err(CloudError::Auth(_))
        ));
    }
}
