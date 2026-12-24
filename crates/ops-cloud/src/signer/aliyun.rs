//! 阿里云 OpenAPI RPC HMAC-SHA1 签名实现（适用于 STS、ECS、SWAS）。

use super::{canonical_query_string, hmac_sha1, percent_encode};
use base64::Engine;
use std::collections::BTreeMap;
use std::fmt;

/// 阿里云已签名请求结果（Debug 输出已脱敏）。
#[derive(Clone, PartialEq, Eq)]
pub struct AliyunSignedRequest {
    pub url: String,
    pub canonical_query: String,
    pub string_to_sign: String,
    pub signature: String,
}

impl fmt::Debug for AliyunSignedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AliyunSignedRequest")
            .field("url", &crate::http::redact_secrets(&self.url, &[]))
            .field("signature", &"[REDACTED]")
            .finish()
    }
}

/// 使用指定时间戳与随机串生成阿里云 RPC GET 签名 URL。
///
/// `base_url` 应包含协议与主机（例如 `"https://ecs.cn-hangzhou.aliyuncs.com"`）。
pub fn sign_aliyun_rpc_get(
    base_url: &str,
    access_key_id: &str,
    access_key_secret: &str,
    extra_params: BTreeMap<String, String>,
    timestamp: &str,
    nonce: &str,
) -> AliyunSignedRequest {
    let mut params = extra_params;
    params.insert("AccessKeyId".to_string(), access_key_id.trim().to_string());
    params.insert("SignatureMethod".to_string(), "HMAC-SHA1".to_string());
    params.insert("Timestamp".to_string(), timestamp.trim().to_string());
    params.insert("SignatureVersion".to_string(), "1.0".to_string());
    params.insert("SignatureNonce".to_string(), nonce.trim().to_string());
    params.insert("Format".to_string(), "JSON".to_string());

    let canonical_query = canonical_query_string(&params);

    let string_to_sign = format!("GET&%2F&{}", percent_encode(&canonical_query));
    let signing_key = format!("{}&", access_key_secret.trim());
    let signature = base64::engine::general_purpose::STANDARD
        .encode(hmac_sha1(signing_key.as_bytes(), string_to_sign.as_bytes()));

    let clean_base = base_url.trim_end_matches('/');
    let url = format!(
        "{}/?{}&Signature={}",
        clean_base,
        canonical_query,
        percent_encode(&signature)
    );

    AliyunSignedRequest {
        url,
        canonical_query,
        string_to_sign,
        signature,
    }
}

/// 使用当前 UTC 时间与随机 UUID 生成阿里云 RPC GET 签名 URL。
pub fn build_aliyun_rpc_get(
    base_url: &str,
    access_key_id: &str,
    access_key_secret: &str,
    extra_params: BTreeMap<String, String>,
) -> AliyunSignedRequest {
    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let nonce = uuid::Uuid::new_v4().to_string();
    sign_aliyun_rpc_get(
        base_url,
        access_key_id,
        access_key_secret,
        extra_params,
        &timestamp,
        &nonce,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliyun_rpc_signature_matches_known_vector() {
        // 固定输入参数，验证阿里云 RPC HMAC-SHA1 规范化排序、双重编码与签名结果
        let mut params = BTreeMap::new();
        params.insert("Action".to_string(), "DescribeRegions".to_string());
        params.insert("Version".to_string(), "2014-05-26".to_string());

        let signed = sign_aliyun_rpc_get(
            "https://ecs.aliyuncs.com",
            "testid",
            "testsecret",
            params,
            "2016-02-23T12:46:24Z",
            "3ee8c1b8-83d3-44af-a94f-4e0ad82fd6cf",
        );

        assert_eq!(
            signed.canonical_query,
            "AccessKeyId=testid&Action=DescribeRegions&Format=JSON&SignatureMethod=HMAC-SHA1&SignatureNonce=3ee8c1b8-83d3-44af-a94f-4e0ad82fd6cf&SignatureVersion=1.0&Timestamp=2016-02-23T12%3A46%3A24Z&Version=2014-05-26"
        );
        assert!(signed
            .string_to_sign
            .starts_with("GET&%2F&AccessKeyId%3Dtestid"));
        // 对照标准 HMAC-SHA1("testsecret&", string_to_sign) 验证签名值
        let expected_sig = base64::engine::general_purpose::STANDARD
            .encode(hmac_sha1(b"testsecret&", signed.string_to_sign.as_bytes()));
        assert_eq!(signed.signature, expected_sig);
        assert_eq!(signed.signature, "3jelCdBwsBF1FhNF5D/tsWfZFsY=");
        assert_eq!(signed.signature.len(), 28);
        assert!(signed
            .url
            .contains("Signature=3jelCdBwsBF1FhNF5D%2FtsWfZFsY%3D"));
    }

    #[test]
    fn aliyun_rpc_encodes_non_ascii_and_batch_instance_ids() {
        let mut params = BTreeMap::new();
        params.insert("Action".to_string(), "StartInstances".to_string());
        params.insert("InstanceId.1".to_string(), "i-1".to_string());
        params.insert("InstanceId.2".to_string(), "i-2".to_string());
        params.insert("Tag.1.Value".to_string(), "生产环境*~".to_string());

        let signed = sign_aliyun_rpc_get(
            "https://ecs.cn-hangzhou.aliyuncs.com",
            "testid",
            "testsecret",
            params,
            "2026-01-01T00:00:00Z",
            "nonce-1",
        );

        assert!(signed
            .canonical_query
            .contains("InstanceId.1=i-1&InstanceId.2=i-2"));
        assert!(signed
            .canonical_query
            .contains("Tag.1.Value=%E7%94%9F%E4%BA%A7%E7%8E%AF%E5%A2%83%2A~"));
        assert!(!signed.url.contains("testsecret"));
    }
}
