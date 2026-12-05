//! 多云管理一级页面模块：云账号配置、多区域实例同步、主机纳管、生命周期控制与操作审计。

pub mod account_dialog;
pub mod actions;
pub mod enroll_dialog;
pub mod instances_view;
pub mod metrics_dialog;
pub mod operations_view;
pub mod overview_view;
pub mod page;
pub mod scheduler;
pub mod security_view;
pub mod sidebar;
pub mod storage_view;
pub mod store;
pub mod ui;

use ops_cloud::{InstanceAction, InstanceKind, ProviderKind};
use ops_i18n::t;

/// 事件总线主题：云账号、实例缓存或临时规则变更后通知已打开的 `CloudPage` 刷新。
pub const CLOUD_ACCOUNTS_CHANGED_TOPIC: &str = "cloud:accounts_changed";
/// 事件总线主题：纳管主机与云实例关联状态（如环境/只读/失联/删除）变更后通知资产树刷新缓存。
pub const CLOUD_LINKS_CHANGED_TOPIC: &str = "cloud:links_changed";

/// 返回云厂商的本地化展示名称。
pub fn provider_label(provider: ProviderKind) -> String {
    match provider {
        ProviderKind::Aliyun => t!("cloud.provider.aliyun"),
        ProviderKind::Tencent => t!("cloud.provider.tencent"),
        ProviderKind::Aws => t!("cloud.provider.aws"),
        ProviderKind::Huawei => t!("cloud.provider.huawei"),
        ProviderKind::Volcengine => t!("cloud.provider.volcengine"),
        ProviderKind::Gcp => t!("cloud.provider.gcp"),
        ProviderKind::Azure => t!("cloud.provider.azure"),
        ProviderKind::DigitalOcean => t!("cloud.provider.digitalocean"),
        ProviderKind::Vultr => t!("cloud.provider.vultr"),
        ProviderKind::Linode => t!("cloud.provider.linode"),
    }
}

/// 判断云厂商是否归属中国内地云厂商分组（用于界面分组标签展示）。
pub fn is_domestic_provider(provider: ProviderKind) -> bool {
    matches!(
        provider,
        ProviderKind::Aliyun
            | ProviderKind::Tencent
            | ProviderKind::Huawei
            | ProviderKind::Volcengine
    )
}

/// 返回云厂商所属地区分类的本地化分组名称（国内云 / 海外云）。
pub fn provider_region_group_label(provider: ProviderKind) -> String {
    if is_domestic_provider(provider) {
        t!("cloud.providerGroup.domestic")
    } else {
        t!("cloud.providerGroup.global")
    }
}

/// 返回云实例产品类型的本地化展示名称。
pub fn kind_label(kind: InstanceKind) -> String {
    t!(match kind {
        InstanceKind::Vm => "cloud.kind.vm",
        InstanceKind::Lighthouse => "cloud.kind.lighthouse",
        InstanceKind::Swas => "cloud.kind.swas",
    })
}

/// 返回生命周期动作的本地化展示名称。
pub fn action_label(action: InstanceAction) -> String {
    t!(match action {
        InstanceAction::Start => "cloud.action.start",
        InstanceAction::Stop => "cloud.action.stop",
        InstanceAction::Reboot => "cloud.action.reboot",
    })
}

/// 返回环境标签的本地化展示名称（内置 `prod`/`test`/`dev` 走字典，其余保留自定义文本）。
pub fn env_label(env: &str) -> String {
    let trimmed = env.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "" => String::new(),
        "prod" => t!("cloud.env.prod"),
        "test" => t!("cloud.env.test"),
        "dev" => t!("cloud.env.dev"),
        _ => trimmed.to_string(),
    }
}

/// 判断账号环境标签是否属于生产环境（包含 `prod` 或 `生产`，忽略大小写）。
pub fn is_prod_env(env: &str) -> bool {
    let lower = env.trim().to_ascii_lowercase();
    lower.contains("prod") || env.contains("生产")
}

/// 判断实例状态是否属于运行中。
pub fn is_running_status(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("running")
}

/// 判断实例状态是否属于已停止。
pub fn is_stopped_status(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("stopped")
}

/// 归一化实例状态分类，用于过滤与颜色徽标展示。
pub fn status_category(status: &str, gone: bool) -> &'static str {
    if gone {
        "gone"
    } else if is_running_status(status) {
        "running"
    } else if is_stopped_status(status) {
        "stopped"
    } else {
        "other"
    }
}

/// 返回实例状态的本地化展示文本。
pub fn status_label(status: &str, gone: bool) -> String {
    if gone {
        return t!("cloud.status.gone");
    }
    let trimmed = status.trim();
    if is_running_status(trimmed) {
        t!("cloud.status.running")
    } else if is_stopped_status(trimmed) {
        t!("cloud.status.stopped")
    } else if trimmed.eq_ignore_ascii_case("pending") {
        t!("cloud.status.pending")
    } else if trimmed.eq_ignore_ascii_case("starting") {
        t!("cloud.status.starting")
    } else if trimmed.eq_ignore_ascii_case("stopping") {
        t!("cloud.status.stopping")
    } else if trimmed.eq_ignore_ascii_case("rebooting") {
        t!("cloud.status.rebooting")
    } else if trimmed.is_empty() {
        t!("cloud.status.unknown")
    } else {
        trimmed.to_string()
    }
}

/// 解析云实例到期时间字符串为 UTC 时间戳，统一复用 `ops_cloud` 的标准解析逻辑。
pub fn parse_expire_datetime(expire_at: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    ops_cloud::model::parse_cloud_datetime_utc(expire_at)
}

/// 计算距离到期还剩多少天（负数使用欧几里得整除表示已过期整天数），无法解析时返回 `None`。
pub fn days_until_expire_from(expire_at: &str, now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
    let dt = parse_expire_datetime(expire_at)?;
    let secs = (dt - now).num_seconds();
    Some(secs.div_euclid(86_400))
}

/// 严格判断实例是否将在给定基准时间起 7 天（`7 * 86_400` 秒）内到期（含已到期）。
pub fn is_expiring_within_7_days_from(expire_at: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    parse_expire_datetime(expire_at).is_some_and(|dt| (dt - now).num_seconds() <= 7 * 86_400)
}

/// 判断实例是否在 7 天内到期（含已到期），用于到期高亮与概览提醒。
pub fn is_expiring_within_7_days(expire_at: &str) -> bool {
    is_expiring_within_7_days_from(expire_at, chrono::Utc::now())
}

/// 格式化到期时间显示字符串，保留日期部分（或原串兜底）。
pub fn format_expire_short(expire_at: &str) -> String {
    let s = expire_at.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Some(dt) = parse_expire_datetime(s) {
        return dt.format("%Y-%m-%d").to_string();
    }
    s.to_string()
}

/// 返回计费类型的本地化简称。
pub fn charge_type_label(charge_type: &str) -> String {
    let lower = charge_type.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" => String::new(),
        "prepaid" => t!("cloud.charge.prepaid"),
        "postpaid" => t!("cloud.charge.postpaid"),
        "spotpaid" => t!("cloud.charge.spot"),
        _ => charge_type.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    #[test]
    fn detects_prod_environments_case_insensitively() {
        assert!(is_prod_env("prod"));
        assert!(is_prod_env("PROD-HK"));
        assert!(is_prod_env("production"));
        assert!(is_prod_env("生产环境"));
        assert!(!is_prod_env("test"));
        assert!(!is_prod_env("dev"));
        assert!(!is_prod_env(""));
    }

    #[test]
    fn parses_cloud_expire_formats_and_checks_7_day_window() {
        let now = chrono::Utc.with_ymd_and_hms(2026, 12, 4, 12, 0, 0).unwrap();
        assert_eq!(days_until_expire_from("2026-12-08T16:00Z", now), Some(4));
        assert_eq!(
            days_until_expire_from("2026-12-04T10:00:00Z", now),
            Some(-1)
        );
        assert_eq!(
            days_until_expire_from("2026-12-03T12:00:00Z", now),
            Some(-1),
            "恰好过期 86400 秒应归为 -1 天"
        );
        // 严格 7 天窗口边界校验：恰好 7 天包含，超出 1 秒排除
        assert!(is_expiring_within_7_days_from("2026-12-11T12:00:00Z", now));
        assert!(!is_expiring_within_7_days_from("2026-12-11T12:00:01Z", now));
        assert_eq!(days_until_expire_from("", now), None);
        assert_eq!(format_expire_short("2026-12-08T16:00Z"), "2026-12-08");
        assert_eq!(
            parse_expire_datetime("2026-12-20 00:00:00"),
            ops_cloud::model::parse_cloud_datetime_utc("2026-12-20 00:00:00")
        );
    }
}
