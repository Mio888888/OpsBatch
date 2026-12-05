//! 多云厂商驱动实现与统一错误映射模块。

pub mod aliyun;
pub mod aws;
pub mod azure;
pub mod digitalocean;
pub mod gcp;
pub mod huawei;
pub mod linode;
pub mod tencent;
pub mod volcengine;
pub mod vultr;

use crate::driver::CloudDriver;
use crate::http::truncate_utf8_chars;
use crate::model::{CloudError, ProviderKind};

pub use aliyun::AliyunDriver;
pub use aws::AwsDriver;
pub use azure::AzureDriver;
pub use digitalocean::DigitalOceanDriver;
pub use gcp::GcpDriver;
pub use huawei::HuaweiDriver;
pub use linode::LinodeDriver;
pub use tencent::TencentDriver;
pub use volcengine::VolcengineDriver;
pub use vultr::VultrDriver;

/// 单次列表查询最大分页次数，防止异常分页响应引发死循环。
pub(crate) const MAX_CLOUD_PAGES: usize = 50;

/// 基于 `reqwest::Url` 执行严格同源校验并解析目标/分页 URL，防止前缀绕过、userinfo 欺骗与 SSRF。
pub(crate) fn resolve_same_origin_url(
    base_url: &str,
    path_or_next: &str,
) -> Result<String, CloudError> {
    let base_trimmed = base_url.trim();
    let target = path_or_next.trim();
    if target.is_empty() {
        return Err(CloudError::Unsupported("请求路径或分页链接不能为空".into()));
    }
    let base = reqwest::Url::parse(base_trimmed)
        .map_err(|_| CloudError::Unsupported("云服务基址 URL 格式非法".into()))?;
    let base_host = base
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .ok_or_else(|| CloudError::Unsupported("云服务基址缺少主机名".into()))?;

    let candidate_str = if target.contains("://") || target.starts_with("//") {
        target.to_string()
    } else if target.starts_with('/') {
        format!("{}{}", base_trimmed.trim_end_matches('/'), target)
    } else {
        format!("{}/{}", base_trimmed.trim_end_matches('/'), target)
    };

    let parsed = reqwest::Url::parse(&candidate_str).map_err(|_| {
        CloudError::Unsupported(format!(
            "非法的云平台请求 URL: {}",
            truncate_utf8_chars(target, 80)
        ))
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CloudError::Auth(
            "拒绝包含 userinfo 的云平台目标或分页链接".into(),
        ));
    }
    let parsed_host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_default();
    if parsed.scheme() != base.scheme()
        || parsed_host != base_host
        || parsed.port_or_known_default() != base.port_or_known_default()
    {
        return Err(CloudError::Auth(format!(
            "拒绝非同源的云平台请求或分页跳转 URL: {}",
            truncate_utf8_chars(target, 80)
        )));
    }
    let base_path = base.path().trim_end_matches('/');
    if !base_path.is_empty() {
        let p = parsed.path();
        if p != base_path && !p.starts_with(&format!("{}/", base_path)) {
            return Err(CloudError::Auth(format!(
                "分页链接路径越出基础 API 前缀: {}",
                truncate_utf8_chars(target, 80)
            )));
        }
    }
    Ok(parsed.to_string())
}

/// 校验单个云资源路径段，阻止 `.` / `..` 路径穿越、空段、百分比编码及查询/片段注入。
pub(crate) fn validate_resource_segment(label: &str, raw: &str) -> Result<String, CloudError> {
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 256
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.contains("..")
        && trimmed.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'(' | b')')
        });
    if !valid {
        return Err(CloudError::Unsupported(format!(
            "非法的{}参数（含非法字符或路径穿越特征）: {}",
            label,
            truncate_utf8_chars(trimmed, 48)
        )));
    }
    Ok(trimmed.to_string())
}

/// 构造分页超限错误，避免截断返回不完整列表触发同步误标 `gone`。
pub(crate) fn pagination_limit_error(provider: ProviderKind, resource: &str) -> CloudError {
    CloudError::Api {
        code: "PaginationLimitExceeded".into(),
        message: format!(
            "{} {} 分页数量超过上限（{} 页），为避免实例/规则列表不完整已中止操作",
            provider.as_str(),
            resource,
            MAX_CLOUD_PAGES
        ),
        request_id: None,
    }
}

/// 根据云厂商类型返回对应的默认驱动实例。
pub fn driver_for(provider: ProviderKind) -> Box<dyn CloudDriver> {
    match provider {
        ProviderKind::Aliyun => Box::new(AliyunDriver::new()),
        ProviderKind::Tencent => Box::new(TencentDriver::new()),
        ProviderKind::Aws => Box::new(AwsDriver::new()),
        ProviderKind::Huawei => Box::new(HuaweiDriver::new()),
        ProviderKind::Volcengine => Box::new(VolcengineDriver::new()),
        ProviderKind::Gcp => Box::new(GcpDriver::new()),
        ProviderKind::Azure => Box::new(AzureDriver::new()),
        ProviderKind::DigitalOcean => Box::new(DigitalOceanDriver::new()),
        ProviderKind::Vultr => Box::new(VultrDriver::new()),
        ProviderKind::Linode => Box::new(LinodeDriver::new()),
    }
}

/// 返回本地时间格式化的同步时间戳字符串。
pub(crate) fn current_synced_at() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 从 JSON 数字或字符串（兼容千分位逗号与首尾空白）中解析有限浮点数。
pub(crate) fn parse_json_f64(val: &serde_json::Value) -> Option<f64> {
    let num = match val {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => {
            let cleaned = s.trim().replace(',', "");
            if cleaned.is_empty() {
                None
            } else {
                cleaned.parse::<f64>().ok()
            }
        }
        _ => None,
    }?;
    if num.is_finite() {
        Some(num)
    } else {
        None
    }
}

/// 计算有限浮点数样本集的 `(平均值, 最大值)`；无有效样本时返回 `(None, None)`。
pub(crate) fn summarize_samples(values: &[f64]) -> (Option<f64>, Option<f64>) {
    let mut count = 0usize;
    let mut sum = 0.0f64;
    let mut max_val = f64::NEG_INFINITY;
    for &v in values {
        if v.is_finite() {
            sum += v;
            if v > max_val {
                max_val = v;
            }
            count += 1;
        }
    }
    if count == 0 {
        (None, None)
    } else {
        (Some(sum / count as f64), Some(max_val))
    }
}

/// 将各云厂商 HTTP 状态码与业务错误码统一映射为 `CloudError`。
pub(crate) fn map_provider_error(
    provider: ProviderKind,
    status: u16,
    code: &str,
    message: &str,
    request_id: Option<String>,
    action_hint: &str,
) -> CloudError {
    let code_trimmed = code.trim();
    let code_lower = code_trimmed.to_ascii_lowercase();
    let msg_trimmed = truncate_utf8_chars(message.trim(), 400);

    // 1. 限流识别（优先于通用错误码）
    if status == 429
        || code_lower.contains("throttl")
        || code_lower.contains("limitexceeded")
        || code_lower.contains("requestlimitexceeded")
        || code_lower.contains("toomanyrequests")
        || code_lower.contains("flowcontrol")
    {
        return CloudError::Throttled(if msg_trimmed.is_empty() {
            format!("[{}] 请求频率超限", code_trimmed)
        } else {
            format!("[{}] {}", code_trimmed, msg_trimmed)
        });
    }

    // 2. 鉴权错误识别
    if status == 401
        || code_lower.contains("invalidaccesskeyid")
        || code_lower.contains("signaturedoesnotmatch")
        || code_lower.contains("incompletesignature")
        || code_lower.contains("invalidclienttokenid")
        || code_lower.contains("missingauthenticationtoken")
        || code_lower.contains("invalidsignature")
        || code_lower.contains("expiredtoken")
        || code_lower == "authfailure"
        || code_lower.starts_with("authfailure.signature")
        || code_lower.starts_with("authfailure.secretid")
        || code_lower.starts_with("authfailure.invalidsecretid")
        || code_lower.starts_with("authfailure.token")
    {
        return CloudError::Auth(if msg_trimmed.is_empty() {
            format!("错误码 {}", code_trimmed)
        } else {
            format!("[{}] {}", code_trimmed, msg_trimmed)
        });
    }

    // 3. 权限不足识别（附带可执行的策略排查提示）
    if status == 403
        || code_lower.contains("forbidden")
        || code_lower.contains("nopermission")
        || code_lower.contains("unauthorized")
        || code_lower.contains("accessdenied")
    {
        let hint = match provider {
            ProviderKind::Aliyun => format!(
                "请检查阿里云 RAM 账号或角色是否已授予 {} 权限（可参照最小权限策略模板）",
                action_hint
            ),
            ProviderKind::Tencent => format!(
                "请检查腾讯云 CAM 子账号是否已授予 {} 权限（可参照最小权限策略模板）",
                action_hint
            ),
            ProviderKind::Aws => format!(
                "请检查 AWS IAM 用户或角色是否已授予 {} 权限（可参照最小权限策略模板）",
                action_hint
            ),
            ProviderKind::Huawei => format!(
                "请检查华为云 IAM 账号或委托是否已授予 {} 权限（可参照最小权限策略模板）",
                action_hint
            ),
            ProviderKind::Volcengine => format!(
                "请检查火山引擎 IAM 子用户或角色是否已授予 {} 权限（可参照最小权限策略模板）",
                action_hint
            ),
            ProviderKind::Gcp => format!(
                "请检查 GCP Service Account 是否已授予 {} 所需 IAM 角色权限",
                action_hint
            ),
            ProviderKind::Azure => format!(
                "请检查 Azure 服务主体（Service Principal）在目标订阅下是否已授予 {} 所需 RBAC 权限",
                action_hint
            ),
            ProviderKind::DigitalOcean => format!(
                "请检查 DigitalOcean Personal Access Token 是否具备 {} 所需读写作用域（Scopes）",
                action_hint
            ),
            ProviderKind::Vultr => format!(
                "请检查 Vultr API Key 是否启用了 {} 所需 ACL 权限",
                action_hint
            ),
            ProviderKind::Linode => format!(
                "请检查 Linode Personal Access Token 是否具备 {} 所需 Scopes 权限",
                action_hint
            ),
        };
        let raw = if code_trimmed.is_empty() {
            msg_trimmed
        } else if msg_trimmed.is_empty() {
            code_trimmed.to_string()
        } else {
            format!("[{}] {}", code_trimmed, msg_trimmed)
        };
        return CloudError::Permission { hint, raw };
    }

    // 4. 不支持的区域或操作识别
    if code_lower.contains("invalidregion")
        || code_lower.contains("unsupportedregion")
        || code_lower.contains("unsupportedoperation")
        || code_lower.contains("invalidaction")
        || code_lower.contains("optinrequired")
    {
        return CloudError::Unsupported(if msg_trimmed.is_empty() {
            code_trimmed.to_string()
        } else {
            format!("[{}] {}", code_trimmed, msg_trimmed)
        });
    }

    // 5. 其他云平台 API 错误
    CloudError::Api {
        code: if code_trimmed.is_empty() {
            format!("HTTP_{}", status)
        } else {
            code_trimmed.to_string()
        },
        message: if msg_trimmed.is_empty() {
            "云平台返回未知错误".to_string()
        } else {
            msg_trimmed
        },
        request_id: request_id.filter(|s| !s.trim().is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_provider_errors_uniformly() {
        let auth = map_provider_error(
            ProviderKind::Aliyun,
            400,
            "InvalidAccessKeyId.NotFound",
            "Specified access key is not found.",
            Some("req-1".into()),
            "ecs:DescribeInstances",
        );
        assert!(matches!(auth, CloudError::Auth(_)));

        let perm = map_provider_error(
            ProviderKind::Tencent,
            200,
            "AuthFailure.UnauthorizedOperation",
            "CAM not authorized",
            Some("req-2".into()),
            "cvm:DescribeInstances",
        );
        match perm {
            CloudError::Permission { hint, raw } => {
                assert!(hint.contains("CAM"));
                assert!(hint.contains("cvm:DescribeInstances"));
                assert!(raw.contains("AuthFailure.UnauthorizedOperation"));
            }
            other => panic!("期望 Permission，实际: {other:?}"),
        }

        let throttled = map_provider_error(
            ProviderKind::Aws,
            429,
            "RequestLimitExceeded",
            "Too many requests",
            Some("req-3".into()),
            "ec2:DescribeInstances",
        );
        assert!(throttled.is_throttled());

        let api = map_provider_error(
            ProviderKind::Aliyun,
            400,
            "IncorrectInstanceStatus",
            "Instance status invalid",
            Some("req-4".into()),
            "ecs:StartInstances",
        );
        assert!(matches!(
            api,
            CloudError::Api {
                ref code,
                ref request_id,
                ..
            } if code == "IncorrectInstanceStatus" && request_id.as_deref() == Some("req-4")
        ));
    }

    #[test]
    fn driver_for_covers_all_10_providers_and_matches_capabilities() {
        for kind in ProviderKind::ALL {
            let driver = driver_for(kind);
            assert_eq!(driver.provider(), kind);
            assert_eq!(
                driver.capabilities(),
                kind.capabilities(),
                "{kind:?} 驱动能力矩阵应与 ProviderKind::capabilities 一致"
            );
        }
    }

    #[test]
    fn json_f64_and_sample_summary_handle_edge_cases() {
        assert_eq!(
            parse_json_f64(&serde_json::json!(" 1,234.50 ")),
            Some(1234.5)
        );
        assert_eq!(parse_json_f64(&serde_json::json!(42.25)), Some(42.25));
        assert_eq!(parse_json_f64(&serde_json::json!("NaN")), None);
        assert_eq!(parse_json_f64(&serde_json::json!("")), None);
        assert_eq!(parse_json_f64(&serde_json::Value::Null), None);

        assert_eq!(summarize_samples(&[]), (None, None));
        assert_eq!(summarize_samples(&[f64::NAN, f64::INFINITY]), (None, None));
        assert_eq!(
            summarize_samples(&[10.0, 20.0, 30.0]),
            (Some(20.0), Some(30.0))
        );
    }
}
