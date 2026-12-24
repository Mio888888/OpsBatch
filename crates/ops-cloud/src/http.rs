//! 共享阻塞 HTTP 客户端与敏感信息脱敏辅助。

use crate::model::CloudError;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, USER_AGENT};
use std::net::Ipv4Addr;
use std::sync::OnceLock;
use std::time::Duration;

/// 单次云 API 请求默认超时时间（30 秒）。
const CLOUD_HTTP_TIMEOUT_SECS: u64 = 30;
/// HTTP 连接建立超时时间（10 秒）。
const CLOUD_HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
/// 云 API 响应体最大允许字节数（16 MiB），防止异常超大响应引发 OOM。
pub(crate) const MAX_CLOUD_API_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// 本机公网 IP 检测响应体最大允许字节数（4 KiB）。
const MAX_PUBLIC_IP_RESPONSE_BYTES: usize = 4 * 1024;
/// 本机公网 IP 检测单次探测超时时间（6 秒）。
const PUBLIC_IP_PROBE_TIMEOUT_SECS: u64 = 6;
/// 本机公网 IP 检测默认探测端点列表（按优先级顺序）。
const PUBLIC_IP_PROBE_ENDPOINTS: [&str; 2] = ["https://api.ipify.org", "https://ifconfig.me/ip"];

/// 获取进程级共享阻塞式 HTTP 客户端（30 秒超时、10 秒连接超时、禁用自动重定向防 SSRF 降级）。
pub fn shared_blocking_client() -> Result<&'static reqwest::blocking::Client, CloudError> {
    static CLIENT: OnceLock<Result<reqwest::blocking::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(CLOUD_HTTP_TIMEOUT_SECS))
                .connect_timeout(Duration::from_secs(CLOUD_HTTP_CONNECT_TIMEOUT_SECS))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|msg| CloudError::Network(format!("初始化 HTTP 客户端失败: {}", msg)))
}

/// 按字符数安全截断 UTF-8 字符串，避免在多字节边界切分导致 panic。
pub fn truncate_utf8_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// 对文本中的密钥、URL 编码密钥、签名参数、Authorization 头及敏感凭据进行彻底脱敏。
///
/// 在写入日志文件、审计表或构造错误提示前均应调用此函数，绝不泄露任何 Secret。
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    use std::borrow::Cow;
    let mut masked: Cow<'_, str> = Cow::Borrowed(text);
    for secret in secrets {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            continue;
        }
        if masked.contains(trimmed) {
            masked = Cow::Owned(masked.replace(trimmed, "***"));
        }
        let encoded = crate::signer::percent_encode(trimmed);
        if !encoded.is_empty() && encoded != trimmed && masked.contains(&encoded) {
            masked = Cow::Owned(masked.replace(&encoded, "***"));
        }
    }
    // 清理 URL Query / 表单中可能携带的签名、密钥或临时凭据参数（大小写不敏感）
    let mut lower_cache: Option<String> = None;
    for key in [
        "signature=",
        "signature%3d",
        "securitytoken=",
        "accesskeysecret=",
        "accesskeyid=",
        "x-amz-signature=",
        "x-amz-security-token=",
        "client_secret=",
        "assertion=",
        "access_token=",
        "refresh_token=",
        "id_token=",
        "password=",
        "api_key=",
    ] {
        masked = mask_query_param_ci_cow(masked, key, &mut lower_cache);
    }
    // 清理 JSON 文本中的敏感键值（如 {"access_token":"..."}）
    let json_masked = mask_json_sensitive_keys(&masked);
    // 清理 HMAC Authorization 头（如 AWS4-HMAC-SHA256 / TC3-HMAC-SHA256 / SDK-HMAC-SHA256 / HMAC-SHA256）
    let hmac_masked = mask_hmac_authorization_headers(&json_masked);
    ops_core::log::sanitize_log_message(&hmac_masked)
}

const JSON_SENSITIVE_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "client_secret",
    "private_key",
    "secret_key",
    "access_key_secret",
    "security_token",
    "secret",
    "password",
    "api_key",
    "assertion",
    "signature",
];

fn mask_json_sensitive_keys(input: &str) -> String {
    if !input.contains(':') {
        return input.to_string();
    }
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    let bytes = input.as_bytes();
    while pos < input.len() {
        let Some(rel_colon) = input[pos..].find(':') else {
            out.push_str(&input[pos..]);
            break;
        };
        let colon = pos + rel_colon;
        // 向左查找紧邻冒号前的闭合引号与键名起始引号
        let before_colon = input[pos..colon].trim_end();
        let matched_sensitive = if let Some(key_end_rel) = before_colon.strip_suffix('"') {
            if let Some(q_idx) = key_end_rel.rfind('"') {
                let key_start = pos + q_idx + 1;
                let key_end = pos + key_end_rel.len();
                let key_lower = &lower[key_start..key_end];
                JSON_SENSITIVE_KEYS.contains(&key_lower)
            } else {
                false
            }
        } else {
            false
        };
        if !matched_sensitive {
            out.push_str(&input[pos..=colon]);
            pos = colon + 1;
            continue;
        }
        // 复制到冒号与空白之后
        let after_colon = colon + 1;
        let ws_len = input[after_colon..]
            .bytes()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        let val_start = after_colon + ws_len;
        if val_start < bytes.len() && bytes[val_start] == b'"' {
            out.push_str(&input[pos..=val_start]);
            out.push_str("***");
            let mut cur = val_start + 1;
            let mut escaped = false;
            while cur < bytes.len() {
                let b = bytes[cur];
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    break;
                }
                cur += 1;
            }
            if cur < bytes.len() {
                out.push('"');
                pos = cur + 1;
            } else {
                pos = bytes.len();
            }
        } else {
            out.push_str(&input[pos..=colon]);
            pos = colon + 1;
        }
    }
    out
}

const HMAC_AUTH_SCHEMES: &[&str] = &[
    "aws4-hmac-sha256",
    "tc3-hmac-sha256",
    "sdk-hmac-sha256",
    "hmac-sha256",
];

fn mask_hmac_authorization_headers(input: &str) -> String {
    if !input.is_ascii() && !input.to_ascii_lowercase().contains("hmac-sha256") {
        return input.to_string();
    }
    let lower = input.to_ascii_lowercase();
    if !lower.contains("hmac-sha256") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while cursor < input.len() {
        let next_match = HMAC_AUTH_SCHEMES
            .iter()
            .filter_map(|scheme| {
                lower[cursor..]
                    .find(scheme)
                    .map(|rel| (cursor + rel, scheme.len()))
            })
            .min_by_key(|(idx, _)| *idx);
        let Some((start, scheme_len)) = next_match else {
            out.push_str(&input[cursor..]);
            break;
        };
        let after_scheme = start + scheme_len;
        let tail = &input[after_scheme..];
        let trimmed_tail = tail.trim_start_matches([' ', '\t']);
        let looks_like_header = trimmed_tail.starts_with("Credential=")
            || trimmed_tail.starts_with("Access=")
            || trimmed_tail.starts_with("credential=")
            || trimmed_tail.starts_with("access=");
        if !looks_like_header {
            out.push_str(&input[cursor..after_scheme]);
            cursor = after_scheme;
            continue;
        }
        out.push_str(&input[cursor..after_scheme]);
        out.push_str(" ***");
        // 吞掉直到换行、双引号/单引号或右大括号前的认证头内容
        let end_rel = tail
            .find(['\n', '\r', '"', '\'', '}'])
            .unwrap_or(tail.len());
        cursor = after_scheme + end_rel;
    }
    out
}

fn mask_query_param_ci_cow<'a>(
    input: std::borrow::Cow<'a, str>,
    param_prefix_lower: &str,
    lower_cache: &mut Option<String>,
) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    if !input.is_ascii() {
        return Cow::Owned(mask_query_param_ci_unicode(&input, param_prefix_lower));
    }
    let lower = lower_cache.get_or_insert_with(|| input.to_ascii_lowercase());
    let Some(first_rel) = lower.find(param_prefix_lower) else {
        return input;
    };
    let mut out = String::with_capacity(input.len());
    let mut search_from = 0usize;
    let mut cur_rel = first_rel;
    loop {
        let abs_pos = search_from + cur_rel;
        let after_prefix = abs_pos + param_prefix_lower.len();
        out.push_str(&input[search_from..after_prefix]);
        out.push_str("***");
        let tail = &input[after_prefix..];
        let next_delim = tail
            .find(['&', ' ', '"', '\'', '\n', '\r'])
            .unwrap_or(tail.len());
        search_from = after_prefix + next_delim;
        if search_from >= input.len() {
            break;
        }
        let Some(next_rel) = lower[search_from..].find(param_prefix_lower) else {
            break;
        };
        cur_rel = next_rel;
    }
    out.push_str(&input[search_from..]);
    // 输出长度可能变化，令后续参数按键重新按需生成小写视图。
    *lower_cache = None;
    Cow::Owned(out)
}

fn mask_query_param_ci_unicode(input: &str, param_prefix_lower: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let rest_lower = rest.to_ascii_lowercase();
        let Some(pos) = rest_lower.find(param_prefix_lower) else {
            break;
        };
        let after_prefix = pos + param_prefix_lower.len();
        if !rest.is_char_boundary(pos) || !rest.is_char_boundary(after_prefix) {
            break;
        }
        out.push_str(&rest[..after_prefix]);
        out.push_str("***");
        let tail = &rest[after_prefix..];
        let next_delim = tail
            .find(['&', ' ', '"', '\'', '\n', '\r'])
            .unwrap_or(tail.len());
        rest = &tail[next_delim..];
    }
    out.push_str(rest);
    out
}

/// 受字节上限约束地读取 HTTP 响应体文本，防止超大流式响应引发 OOM。
pub(crate) fn read_response_text_limited(
    resp: reqwest::blocking::Response,
    max_bytes: usize,
    secrets: &[&str],
) -> Result<String, CloudError> {
    use std::io::Read as _;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    resp.take(limit).read_to_end(&mut buf).map_err(|e| {
        CloudError::Network(format!(
            "读取响应体失败: {}",
            redact_secrets(&e.to_string(), secrets)
        ))
    })?;
    if buf.len() > max_bytes {
        return Err(CloudError::Network(format!(
            "云平台响应体超过大小上限 ({} 字节)",
            max_bytes
        )));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 原始 HTTP 响应状态码、可选请求追踪 ID 与限长响应文本。
pub(crate) struct RawHttpTextResponse {
    pub status: u16,
    pub request_id: Option<String>,
    pub body: String,
}

/// 发送脱敏保护的通用 HTTP 请求，可按候选请求追踪头提取 `request_id` 并限制响应体最大字节数。
pub(crate) fn send_text_with_request_id(
    method: reqwest::Method,
    url: &str,
    headers: HeaderMap,
    mut body: Option<Vec<u8>>,
    secrets: &[&str],
    request_id_headers: &[&str],
) -> Result<RawHttpTextResponse, CloudError> {
    let client = shared_blocking_client()?;
    let mut req = client.request(method, url).headers(headers);
    if let Some(payload) = body.take() {
        // 请求发出前拷贝至 reqwest 内部缓冲，并在发送完毕后原地清零临时敏感载荷
        req = req.body(payload.clone());
        let mut wipe_buf = payload;
        let send_res = req.send();
        crate::model::wipe_bytes(&mut wipe_buf);
        let resp =
            send_res.map_err(|e| CloudError::Network(redact_secrets(&e.to_string(), secrets)))?;
        let status = resp.status().as_u16();
        let request_id = request_id_headers
            .iter()
            .find_map(|hdr| resp.headers().get(*hdr))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let body = read_response_text_limited(resp, MAX_CLOUD_API_RESPONSE_BYTES, secrets)?;
        return Ok(RawHttpTextResponse {
            status,
            request_id,
            body,
        });
    }
    let resp = req
        .send()
        .map_err(|e| CloudError::Network(redact_secrets(&e.to_string(), secrets)))?;
    let status = resp.status().as_u16();
    let request_id = request_id_headers
        .iter()
        .find_map(|hdr| resp.headers().get(*hdr))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let body = read_response_text_limited(resp, MAX_CLOUD_API_RESPONSE_BYTES, secrets)?;
    Ok(RawHttpTextResponse {
        status,
        request_id,
        body,
    })
}

/// 驱动层单 Chunk 限流退避重试辅助（最多重试 3 次：200ms -> 400ms -> 800ms）。
pub(crate) fn retry_chunk_on_throttle<T, F>(mut op: F) -> Result<T, CloudError>
where
    F: FnMut() -> Result<T, CloudError>,
{
    let mut backoff = Duration::from_millis(200);
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if err.is_throttled() && attempt < 3 => {
                attempt += 1;
                std::thread::sleep(backoff);
                backoff = backoff.saturating_mul(2);
            }
            Err(err) => return Err(err),
        }
    }
}

/// 执行脱敏保护的通用 HTTP 请求，返回状态码与响应体文本。
pub fn request_text(
    method: reqwest::Method,
    url: &str,
    headers: HeaderMap,
    body: Option<String>,
    secrets: &[&str],
) -> Result<(u16, String), CloudError> {
    let res = send_text_with_request_id(
        method,
        url,
        headers,
        body.map(String::into_bytes),
        secrets,
        &[],
    )?;
    Ok((res.status, res.body))
}

/// 执行脱敏保护的 HTTP GET 请求，返回状态码与响应体文本。
pub fn get_text(
    url: &str,
    headers: HeaderMap,
    secrets: &[&str],
) -> Result<(u16, String), CloudError> {
    request_text(reqwest::Method::GET, url, headers, None, secrets)
}

/// 执行脱敏保护的 HTTP POST 请求，发送指定 JSON/文本载荷并返回状态码与响应体文本。
pub fn post_text(
    url: &str,
    headers: HeaderMap,
    body: String,
    secrets: &[&str],
) -> Result<(u16, String), CloudError> {
    request_text(reqwest::Method::POST, url, headers, Some(body), secrets)
}

/// 探测本机公网出口 IPv4 地址并返回 `/32` CIDR 可用形式（如 `"203.0.113.10/32"`）。
///
/// 依次尝试 `https://api.ipify.org` 与 `https://ifconfig.me/ip`，并对返回内容做严格 IPv4 校验。
pub fn detect_local_public_ip() -> Result<String, CloudError> {
    detect_local_public_ip_from_endpoints(&PUBLIC_IP_PROBE_ENDPOINTS)
}

pub(crate) fn detect_local_public_ip_from_endpoints(
    endpoints: &[&str],
) -> Result<String, CloudError> {
    let client = shared_blocking_client()?;
    let mut errors = Vec::new();

    for endpoint in endpoints {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("text/plain"));
        headers.insert(USER_AGENT, HeaderValue::from_static("OpsBatch/1.0"));

        let resp = match client
            .get(*endpoint)
            .headers(headers)
            .timeout(Duration::from_secs(PUBLIC_IP_PROBE_TIMEOUT_SECS))
            .send()
        {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!(
                    "{}: {}",
                    endpoint,
                    redact_secrets(&e.to_string(), &[])
                ));
                continue;
            }
        };

        let status = resp.status();
        let body = match read_response_text_limited(resp, MAX_PUBLIC_IP_RESPONSE_BYTES, &[]) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{}: {}", endpoint, e));
                continue;
            }
        };

        if !status.is_success() {
            errors.push(format!("{}: HTTP {}", endpoint, status.as_u16()));
            continue;
        }

        let candidate = body.trim();
        if candidate.is_empty() {
            errors.push(format!("{}: 返回空响应", endpoint));
            continue;
        }

        match candidate.parse::<Ipv4Addr>() {
            Ok(ip)
                if !ip.is_unspecified()
                    && !ip.is_broadcast()
                    && !ip.is_multicast()
                    && !ip.is_loopback()
                    && !ip.is_link_local()
                    && !ip.is_private() =>
            {
                return Ok(format!("{}/32", ip));
            }
            Ok(ip) => {
                errors.push(format!("{}: 拒绝特殊保留 IPv4 地址 {}", endpoint, ip));
            }
            Err(_) => {
                errors.push(format!(
                    "{}: 返回非合法 IPv4 格式 ({})",
                    endpoint,
                    truncate_utf8_chars(candidate, 40)
                ));
            }
        }
    }

    Err(CloudError::Network(format!(
        "自动检测本机公网 IP 失败：{}",
        errors.join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_hides_ak_sk_and_signatures() {
        let raw = "GET https://ecs.aliyuncs.com/?AccessKeyId=ak123&Signature=abc%2B123%3D&RegionId=cn-hangzhou failed with secret=my-super-sk Bearer tok123";
        let cleaned = redact_secrets(raw, &["my-super-sk", "ak123"]);
        assert!(!cleaned.contains("my-super-sk"));
        assert!(!cleaned.contains("ak123"));
        assert!(!cleaned.contains("abc%2B123%3D"));
        assert!(!cleaned.contains("tok123"));
        assert!(cleaned.contains("RegionId=cn-hangzhou"));
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        let s = "阿里云实例一二三";
        assert_eq!(truncate_utf8_chars(s, 3), "阿里云");
    }

    #[test]
    fn detect_local_public_ip_falls_back_and_validates_strict_ipv4() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn spawn_ip_server(status: u16, body: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 {} OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            format!("http://{}", addr)
        }

        let bad_html = spawn_ip_server(200, "<html>error</html>");
        let good_ip = spawn_ip_server(200, "203.0.113.45\n");
        let cidr = detect_local_public_ip_from_endpoints(&[&bad_html, &good_ip]).unwrap();
        assert_eq!(cidr, "203.0.113.45/32");

        let zero_ip = spawn_ip_server(200, "0.0.0.0");
        let private_ip = spawn_ip_server(200, "192.168.1.10");
        let loopback_ip = spawn_ip_server(200, "127.0.0.1");
        let link_local_ip = spawn_ip_server(200, "169.254.1.1");
        let ipv6 = spawn_ip_server(200, "2001:db8::1");
        let err = detect_local_public_ip_from_endpoints(&[
            &zero_ip,
            &private_ip,
            &loopback_ip,
            &link_local_ip,
            &ipv6,
        ])
        .unwrap_err();
        assert!(matches!(err, CloudError::Network(_)));
    }

    #[test]
    fn redact_secrets_masks_json_keys_and_hmac_authorization_headers() {
        let json_raw =
            r#"{"access_token":"ya29.super-secret","client_secret":"az\"esc","ok":"keep-me"}"#;
        let json_cleaned = redact_secrets(json_raw, &[]);
        assert!(!json_cleaned.contains("ya29.super-secret"));
        assert!(!json_cleaned.contains("az\\\"esc"));
        assert!(json_cleaned.contains("\"ok\":\"keep-me\""));

        let hdr_raw = "Authorization: AWS4-HMAC-SHA256 Credential=AKIA123/20261201/us-east-1/ec2/aws4_request, SignedHeaders=host, Signature=deadbeef1234";
        let hdr_cleaned = redact_secrets(hdr_raw, &[]);
        assert!(!hdr_cleaned.contains("AKIA123"));
        assert!(!hdr_cleaned.contains("deadbeef1234"));
        assert!(hdr_cleaned.contains("AWS4-HMAC-SHA256 ***"));
    }
}
