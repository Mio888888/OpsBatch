//! 多云管理领域模型、错误定义与地区标识校验。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use thiserror::Error;

/// 云账号鉴权表单字段模式（供上层 UI 渲染及服务层必填校验使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFieldMode {
    /// 标准 AK/SK（AccessKey ID + AccessKey Secret）
    AkSk,
    /// AK/SK + 可选项目 ID（华为云 `extra.project_id`）
    AkSkWithProject,
    /// GCP Service Account JSON 密钥（敏感 JSON 存 Keychain，可选 `extra.project_id`）
    GcpServiceAccount,
    /// Azure 服务主体（`extra.{tenant_id, subscription_id, client_id}` + Keychain `client_secret`）
    AzureServicePrincipal,
    /// 单一 Bearer Token / API Key（存入 Keychain）
    BearerToken,
}

impl AuthFieldMode {
    /// 返回小写蛇形标识字符串。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AkSk => "ak_sk",
            Self::AkSkWithProject => "ak_sk_with_project",
            Self::GcpServiceAccount => "gcp_service_account",
            Self::AzureServicePrincipal => "azure_service_principal",
            Self::BearerToken => "bearer_token",
        }
    }
}

impl fmt::Display for AuthFieldMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 支持的云厂商类型。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// 阿里云
    #[default]
    Aliyun,
    /// 腾讯云
    Tencent,
    /// Amazon Web Services
    Aws,
    /// 华为云
    Huawei,
    /// 火山引擎
    Volcengine,
    /// Google Cloud Platform
    Gcp,
    /// Microsoft Azure
    Azure,
    /// DigitalOcean
    DigitalOcean,
    /// Vultr
    Vultr,
    /// Linode (Akamai)
    Linode,
}

impl ProviderKind {
    /// 所有受支持的云厂商枚举列表（共 10 家）。
    pub const ALL: [Self; 10] = [
        Self::Aliyun,
        Self::Tencent,
        Self::Aws,
        Self::Huawei,
        Self::Volcengine,
        Self::Gcp,
        Self::Azure,
        Self::DigitalOcean,
        Self::Vultr,
        Self::Linode,
    ];

    /// 返回小写字符串标识。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Aliyun => "aliyun",
            Self::Tencent => "tencent",
            Self::Aws => "aws",
            Self::Huawei => "huawei",
            Self::Volcengine => "volcengine",
            Self::Gcp => "gcp",
            Self::Azure => "azure",
            Self::DigitalOcean => "digitalocean",
            Self::Vultr => "vultr",
            Self::Linode => "linode",
        }
    }

    /// 从字符串解析云厂商（大小写不敏感）。
    pub fn parse(value: &str) -> Result<Self, CloudError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "aliyun" => Ok(Self::Aliyun),
            "tencent" => Ok(Self::Tencent),
            "aws" => Ok(Self::Aws),
            "huawei" | "huaweicloud" => Ok(Self::Huawei),
            "volcengine" | "volc" => Ok(Self::Volcengine),
            "gcp" | "google" => Ok(Self::Gcp),
            "azure" => Ok(Self::Azure),
            "digitalocean" | "digital_ocean" | "digital-ocean" => Ok(Self::DigitalOcean),
            "vultr" => Ok(Self::Vultr),
            "linode" | "akamai" => Ok(Self::Linode),
            other => Err(CloudError::Unsupported(format!(
                "不支持的云平台: {}",
                other
            ))),
        }
    }

    /// 返回该云厂商对应的鉴权表单字段模式。
    pub fn auth_field_mode(&self) -> AuthFieldMode {
        match self {
            Self::Aliyun | Self::Tencent | Self::Aws | Self::Volcengine => AuthFieldMode::AkSk,
            Self::Huawei => AuthFieldMode::AkSkWithProject,
            Self::Gcp => AuthFieldMode::GcpServiceAccount,
            Self::Azure => AuthFieldMode::AzureServicePrincipal,
            Self::DigitalOcean | Self::Vultr | Self::Linode => AuthFieldMode::BearerToken,
        }
    }

    /// 返回对应 `ops-i18n` 字典中的显示名称键。
    pub fn label_key(&self) -> &'static str {
        match self {
            Self::Aliyun => "cloud.provider.aliyun",
            Self::Tencent => "cloud.provider.tencent",
            Self::Aws => "cloud.provider.aws",
            Self::Huawei => "cloud.provider.huawei",
            Self::Volcengine => "cloud.provider.volcengine",
            Self::Gcp => "cloud.provider.gcp",
            Self::Azure => "cloud.provider.azure",
            Self::DigitalOcean => "cloud.provider.digitalocean",
            Self::Vultr => "cloud.provider.vultr",
            Self::Linode => "cloud.provider.linode",
        }
    }

    /// 返回该云厂商驱动的能力矩阵。
    pub fn capabilities(&self) -> Capabilities {
        match self {
            Self::Aliyun | Self::Tencent => Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: true,
                lifecycle_vm: true,
                lifecycle_lightweight: true,
                batch_action: true,
                security_groups: true,
                snapshots: true,
                billing: true,
                metrics: true,
            },
            Self::Aws => Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: false,
                lifecycle_vm: true,
                lifecycle_lightweight: false,
                batch_action: true,
                security_groups: true,
                snapshots: true,
                billing: false,
                metrics: true,
            },
            Self::Huawei | Self::Volcengine => Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: false,
                lifecycle_vm: true,
                lifecycle_lightweight: false,
                batch_action: true,
                security_groups: true,
                snapshots: true,
                billing: false,
                metrics: false,
            },
            Self::DigitalOcean => Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: false,
                lifecycle_vm: true,
                lifecycle_lightweight: false,
                batch_action: false,
                security_groups: true,
                snapshots: true,
                billing: true,
                metrics: false,
            },
            Self::Gcp | Self::Azure => Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: false,
                lifecycle_vm: true,
                lifecycle_lightweight: false,
                batch_action: false,
                security_groups: true,
                snapshots: true,
                billing: false,
                metrics: false,
            },
            Self::Vultr => Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: false,
                lifecycle_vm: true,
                lifecycle_lightweight: false,
                batch_action: true,
                security_groups: false,
                snapshots: true,
                billing: false,
                metrics: false,
            },
            Self::Linode => Capabilities {
                list_regions: true,
                list_vm: true,
                list_lightweight: false,
                lifecycle_vm: true,
                lifecycle_lightweight: false,
                batch_action: false,
                security_groups: true,
                snapshots: false,
                billing: false,
                metrics: false,
            },
        }
    }

    /// 返回该云厂商指定实例产品线的能力矩阵。
    ///
    /// 轻量应用服务器（SWAS / Lighthouse）与标准云服务器（ECS / CVM）接口体系不同，
    /// 当前不具备标准安全组、云盘快照与监控指标入口。
    pub fn capabilities_for_kind(&self, kind: InstanceKind) -> Capabilities {
        let mut caps = self.capabilities();
        if kind.is_lightweight() {
            caps.security_groups = false;
            caps.snapshots = false;
            caps.metrics = false;
        }
        caps
    }

    /// 返回各云厂商常用默认区域列表。
    pub fn default_regions(&self) -> Vec<Region> {
        match self {
            Self::Aliyun => vec![
                Region::new("cn-hangzhou", "华东1（杭州）"),
                Region::new("cn-shanghai", "华东2（上海）"),
                Region::new("cn-beijing", "华北2（北京）"),
                Region::new("cn-shenzhen", "华南1（深圳）"),
                Region::new("cn-chengdu", "西南1（成都）"),
                Region::new("cn-hongkong", "中国香港"),
                Region::new("ap-southeast-1", "新加坡"),
            ],
            Self::Tencent => vec![
                Region::new("ap-guangzhou", "华南地区（广州）"),
                Region::new("ap-shanghai", "华东地区（上海）"),
                Region::new("ap-beijing", "华北地区（北京）"),
                Region::new("ap-chengdu", "西南地区（成都）"),
                Region::new("ap-hongkong", "港澳台地区（中国香港）"),
                Region::new("ap-singapore", "亚太东南（新加坡）"),
            ],
            Self::Aws => vec![
                Region::new("us-east-1", "US East (N. Virginia)"),
                Region::new("us-west-2", "US West (Oregon)"),
                Region::new("ap-southeast-1", "Asia Pacific (Singapore)"),
                Region::new("ap-northeast-1", "Asia Pacific (Tokyo)"),
                Region::new("eu-west-1", "Europe (Ireland)"),
                Region::new("eu-central-1", "Europe (Frankfurt)"),
            ],
            Self::Huawei => vec![
                Region::new("cn-north-4", "华北-北京四"),
                Region::new("cn-north-1", "华北-北京一"),
                Region::new("cn-east-3", "华东-上海一"),
                Region::new("cn-east-2", "华东-上海二"),
                Region::new("cn-south-1", "华南-广州"),
                Region::new("cn-southwest-2", "西南-贵阳一"),
                Region::new("ap-southeast-1", "中国-香港"),
                Region::new("ap-southeast-3", "亚太-新加坡"),
            ],
            Self::Volcengine => vec![
                Region::new("cn-beijing", "华北2（北京）"),
                Region::new("cn-shanghai", "华东2（上海）"),
                Region::new("cn-guangzhou", "华南1（广州）"),
                Region::new("ap-southeast-1", "亚太东南（柔佛）"),
                Region::new("cn-hongkong", "中国香港"),
            ],
            Self::Gcp => vec![
                Region::new("us-central1", "US Central (Iowa)"),
                Region::new("us-east1", "US East (South Carolina)"),
                Region::new("us-west1", "US West (Oregon)"),
                Region::new("asia-east1", "Asia East (Taiwan)"),
                Region::new("asia-east2", "Asia East 2 (Hong Kong)"),
                Region::new("asia-southeast1", "Asia Southeast (Singapore)"),
                Region::new("asia-northeast1", "Asia Northeast (Tokyo)"),
                Region::new("europe-west1", "Europe West (Belgium)"),
            ],
            Self::Azure => vec![
                Region::new("eastus", "East US"),
                Region::new("westus2", "West US 2"),
                Region::new("eastasia", "East Asia (Hong Kong)"),
                Region::new("southeastasia", "Southeast Asia (Singapore)"),
                Region::new("japaneast", "Japan East"),
                Region::new("westeurope", "West Europe"),
            ],
            Self::DigitalOcean => vec![
                Region::new("nyc1", "New York 1"),
                Region::new("nyc3", "New York 3"),
                Region::new("sfo3", "San Francisco 3"),
                Region::new("sgp1", "Singapore 1"),
                Region::new("lon1", "London 1"),
                Region::new("fra1", "Frankfurt 1"),
                Region::new("ams3", "Amsterdam 3"),
                Region::new("tor1", "Toronto 1"),
            ],
            Self::Vultr => vec![
                Region::new("ewr", "New Jersey (EWR)"),
                Region::new("ord", "Chicago (ORD)"),
                Region::new("lax", "Los Angeles (LAX)"),
                Region::new("nrt", "Tokyo (NRT)"),
                Region::new("sgp", "Singapore (SGP)"),
                Region::new("icn", "Seoul (ICN)"),
                Region::new("lhr", "London (LHR)"),
                Region::new("fra", "Frankfurt (FRA)"),
            ],
            Self::Linode => vec![
                Region::new("us-east", "Newark, NJ"),
                Region::new("us-west", "Fremont, CA"),
                Region::new("us-central", "Dallas, TX"),
                Region::new("ap-south", "Singapore"),
                Region::new("ap-northeast", "Tokyo"),
                Region::new("eu-west", "London"),
                Region::new("eu-central", "Frankfurt"),
            ],
        }
    }

    /// 返回该云厂商推荐的最小权限策略 JSON 模板（覆盖身份校验、区域查询、实例同步与启停重启）。
    pub fn least_privilege_policy(&self) -> &'static str {
        match self {
            Self::Aliyun => {
                r#"{
  "Version": "1",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "sts:GetCallerIdentity",
        "ecs:DescribeRegions",
        "ecs:DescribeInstances",
        "ecs:DescribeInstanceAttribute",
        "ecs:StartInstances",
        "ecs:StopInstances",
        "ecs:RebootInstances",
        "ecs:DescribeSecurityGroupAttribute",
        "ecs:AuthorizeSecurityGroup",
        "ecs:RevokeSecurityGroup",
        "ecs:DescribeDisks",
        "ecs:CreateSnapshot",
        "ecs:DescribeSnapshots",
        "swas:ListInstances",
        "swas:StartInstance",
        "swas:StartInstances",
        "swas:StopInstance",
        "swas:StopInstances",
        "swas:RebootInstance",
        "swas:RebootInstances",
        "bssopenapi:QueryAccountBalance",
        "cms:DescribeMetricList"
      ],
      "Resource": "*"
    }
  ]
}"#
            }
            Self::Tencent => {
                r#"{
  "version": "2.0",
  "statement": [
    {
      "effect": "allow",
      "action": [
        "sts:GetCallerIdentity",
        "cvm:DescribeRegions",
        "cvm:DescribeInstances",
        "cvm:StartInstances",
        "cvm:StopInstances",
        "cvm:RebootInstances",
        "vpc:DescribeSecurityGroups",
        "vpc:DescribeSecurityGroupPolicies",
        "vpc:CreateSecurityGroupPolicies",
        "vpc:DeleteSecurityGroupPolicies",
        "cbs:DescribeDisks",
        "cbs:CreateSnapshot",
        "cbs:DescribeSnapshots",
        "lighthouse:DescribeInstances",
        "lighthouse:StartInstances",
        "lighthouse:StopInstances",
        "lighthouse:RebootInstances",
        "finance:DescribeAccountBalance",
        "monitor:GetMonitorData"
      ],
      "resource": "*"
    }
  ]
}"#
            }
            Self::Aws => {
                r#"{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "OpsBatchCloudLeastPrivilege",
      "Effect": "Allow",
      "Action": [
        "sts:GetCallerIdentity",
        "ec2:DescribeRegions",
        "ec2:DescribeInstances",
        "ec2:StartInstances",
        "ec2:StopInstances",
        "ec2:RebootInstances",
        "ec2:DescribeSecurityGroups",
        "ec2:AuthorizeSecurityGroupIngress",
        "ec2:RevokeSecurityGroupIngress",
        "ec2:DescribeVolumes",
        "ec2:CreateSnapshot",
        "ec2:CreateTags",
        "ec2:DescribeSnapshots",
        "cloudwatch:GetMetricStatistics"
      ],
      "Resource": "*"
    }
  ]
}"#
            }
            Self::Huawei => {
                r#"{
  "Version": "1.1",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "iam:projects:listProjects",
        "ecs:cloudServers:list",
        "ecs:cloudServers:get",
        "ecs:cloudServers:start",
        "ecs:cloudServers:stop",
        "ecs:cloudServers:reboot",
        "vpc:securityGroups:list",
        "vpc:securityGroupRules:list",
        "vpc:securityGroupRules:create",
        "vpc:securityGroupRules:delete",
        "evs:volumes:list",
        "evs:snapshots:create",
        "evs:snapshots:list"
      ]
    }
  ]
}"#
            }
            Self::Volcengine => {
                r#"{
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "sts:GetCallerIdentity",
        "ecs:DescribeRegions",
        "ecs:DescribeInstances",
        "ecs:StartInstances",
        "ecs:StopInstances",
        "ecs:RebootInstances",
        "vpc:DescribeSecurityGroups",
        "vpc:DescribeSecurityGroupAttributes",
        "vpc:AuthorizeSecurityGroupIngress",
        "vpc:RevokeSecurityGroupIngress",
        "storage_ebs:DescribeVolumes",
        "storage_ebs:CreateSnapshot",
        "storage_ebs:DescribeSnapshots"
      ],
      "Resource": [
        "*"
      ]
    }
  ]
}"#
            }
            Self::Gcp => {
                r#"{
  "title": "OpsBatch GCE Least Privilege Role",
  "stage": "GA",
  "includedPermissions": [
    "resourcemanager.projects.get",
    "compute.regions.list",
    "compute.instances.list",
    "compute.instances.get",
    "compute.instances.start",
    "compute.instances.stop",
    "compute.instances.reset",
    "compute.firewalls.list",
    "compute.firewalls.get",
    "compute.firewalls.create",
    "compute.firewalls.update",
    "compute.firewalls.delete",
    "compute.disks.list",
    "compute.disks.createSnapshot",
    "compute.snapshots.list",
    "compute.snapshots.create",
    "compute.zoneOperations.get",
    "compute.globalOperations.get"
  ]
}"#
            }
            Self::Azure => {
                r#"{
  "Name": "OpsBatch Azure Compute Operator",
  "IsCustom": true,
  "Actions": [
    "Microsoft.Resources/subscriptions/read",
    "Microsoft.Resources/subscriptions/locations/read",
    "Microsoft.Compute/virtualMachines/read",
    "Microsoft.Compute/virtualMachines/start/action",
    "Microsoft.Compute/virtualMachines/deallocate/action",
    "Microsoft.Compute/virtualMachines/restart/action",
    "Microsoft.Network/networkInterfaces/read",
    "Microsoft.Network/networkSecurityGroups/read",
    "Microsoft.Network/networkSecurityGroups/securityRules/read",
    "Microsoft.Network/networkSecurityGroups/securityRules/write",
    "Microsoft.Network/networkSecurityGroups/securityRules/delete",
    "Microsoft.Compute/disks/read",
    "Microsoft.Compute/snapshots/read",
    "Microsoft.Compute/snapshots/write"
  ],
  "NotActions": [],
  "AssignableScopes": [
    "/subscriptions/<SUBSCRIPTION_ID>"
  ]
}"#
            }
            Self::DigitalOcean => {
                r#"{
  "token_type": "Personal Access Token (Scoped)",
  "required_scopes": [
    "account:read",
    "region:read",
    "droplet:read",
    "droplet:update",
    "firewall:read",
    "firewall:update",
    "volume:read",
    "snapshot:read",
    "snapshot:create",
    "billing:read"
  ]
}"#
            }
            Self::Vultr => {
                r#"{
  "token_type": "Vultr API v2 Personal Access Token",
  "required_acls": [
    "account:read",
    "regions:read",
    "instances:read",
    "instances:power",
    "snapshots:read",
    "snapshots:create"
  ]
}"#
            }
            Self::Linode => {
                r#"{
  "token_type": "Linode API v4 Personal Access Token",
  "required_scopes": [
    "account:read_only",
    "linodes:read_write",
    "firewall:read_write",
    "volumes:read_only"
  ]
}"#
            }
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 云实例产品类型。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum InstanceKind {
    /// 标准云服务器（ECS / CVM / EC2）
    #[default]
    Vm,
    /// 腾讯云轻量应用服务器（Lighthouse）
    Lighthouse,
    /// 阿里云轻量应用服务器（SWAS）
    Swas,
}

impl InstanceKind {
    /// 返回小写字符串标识。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Vm => "vm",
            Self::Lighthouse => "lighthouse",
            Self::Swas => "swas",
        }
    }

    /// 从字符串解析实例类型。
    pub fn parse(value: &str) -> Result<Self, CloudError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "vm" | "" => Ok(Self::Vm),
            "lighthouse" => Ok(Self::Lighthouse),
            "swas" => Ok(Self::Swas),
            other => Err(CloudError::Unsupported(format!(
                "不支持的实例类型: {}",
                other
            ))),
        }
    }

    /// 是否属于轻量应用服务器产品线。
    pub fn is_lightweight(&self) -> bool {
        matches!(self, Self::Lighthouse | Self::Swas)
    }
}

impl fmt::Display for InstanceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 区域信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    /// 区域 ID（例如 `cn-hangzhou`、`ap-guangzhou`、`us-east-1`）
    pub id: String,
    /// 区域展示名称
    pub name: String,
}

impl Region {
    /// 构造区域信息。
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
        }
    }
}

/// 凭证连通性校验返回的身份信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountIdentity {
    /// 云账号唯一标识（主账号 ID / UIN / AWS Account）
    pub account_id: String,
    /// 展示名称（如 ARN、IdentityType 等）
    pub display_name: String,
}

/// 云账号持久化实体（不含明文 Secret）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloudAccount {
    pub id: String,
    pub provider: ProviderKind,
    pub name: String,
    pub access_key_id: String,
    /// 是否已在本地加密 Vault 中保存密钥
    pub has_secret: bool,
    pub extra: serde_json::Value,
    pub regions: Vec<String>,
    pub env: String,
    pub read_only: bool,
    pub enabled: bool,
    pub auto_sync_minutes: i64,
    pub last_sync_at: Option<String>,
    pub last_sync_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn default_enabled_true() -> bool {
    true
}

fn default_extra_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// 创建或更新云账号的输入参数。
#[derive(Clone, Serialize, Deserialize)]
pub struct AccountInput {
    pub provider: ProviderKind,
    pub name: String,
    pub access_key_id: String,
    /// 密钥；编辑时若为 `None`、空串或 `SECRET_PLACEHOLDER` 则保留原密钥。
    ///
    /// 使用 [`SecretString`] 承载，随 `AccountInput` 析构自动清零内存且不阻碍 `..Default::default()` 语法。
    pub access_key_secret: Option<SecretString>,
    #[serde(default = "default_extra_object")]
    pub extra: serde_json::Value,
    #[serde(default)]
    pub regions: Vec<String>,
    #[serde(default)]
    pub env: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    #[serde(default)]
    pub auto_sync_minutes: i64,
}

impl Default for AccountInput {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Aliyun,
            name: String::new(),
            access_key_id: String::new(),
            access_key_secret: None,
            extra: default_extra_object(),
            regions: Vec::new(),
            env: String::new(),
            read_only: false,
            enabled: true,
            auto_sync_minutes: 0,
        }
    }
}

impl fmt::Debug for AccountInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountInput")
            .field("provider", &self.provider)
            .field("name", &self.name)
            .field("access_key_id", &self.access_key_id)
            .field(
                "access_key_secret",
                &self.access_key_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("extra", &self.extra)
            .field("regions", &self.regions)
            .field("env", &self.env)
            .field("read_only", &self.read_only)
            .field("enabled", &self.enabled)
            .field("auto_sync_minutes", &self.auto_sync_minutes)
            .finish()
    }
}

impl AccountInput {
    /// 从 `extra` JSON 对象中读取非空字符串字段（自动去除首尾空白）。
    pub fn extra_str(&self, key: &str) -> Option<&str> {
        self.extra
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// 驱动层使用的已解析云账号凭证（Debug 输出已脱敏）。
#[derive(Clone)]
pub struct AccountCredential {
    pub account_id: String,
    pub account_name: String,
    pub env: String,
    pub provider: ProviderKind,
    pub access_key_id: String,
    pub access_key_secret: String,
    pub extra: serde_json::Value,
}

/// 进程内敏感字符串安全载体：`Debug` 自动脱敏，离开作用域时通过 `write_volatile` 原地清零。
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// 从明文 `String` 接管构造安全载体（不额外拷贝）。
    pub fn new(inner: String) -> Self {
        Self(inner)
    }

    /// 以只读字符串切片视图访问内部内容。
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::ops::Deref for SecretString {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.0.as_str()
    }
}

impl AsRef<str> for SecretString {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        wipe_string(&mut self.0);
    }
}

impl AccountCredential {
    /// 从 `extra` JSON 对象中读取非空字符串字段（自动去除首尾空白）。
    pub fn extra_str(&self, key: &str) -> Option<&str> {
        self.extra
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// 提取供脱敏器使用的敏感凭据片段（包含原始密钥与 GCP Service Account 内部私钥）。
    ///
    /// 返回值以 [`SecretString`] 承载，离开作用域时自动原地清零底层缓冲。
    pub fn credential_secrets(&self) -> Vec<SecretString> {
        let mut out = Vec::new();
        let secret = self.access_key_secret.trim();
        if !secret.is_empty() {
            out.push(SecretString::new(secret.to_string()));
        }
        let key_id = self.access_key_id.trim();
        if !key_id.is_empty() {
            out.push(SecretString::new(key_id.to_string()));
        }
        if self.provider == ProviderKind::Gcp && !secret.is_empty() {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(secret) {
                if let Some(pk) = val
                    .get("private_key")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let normalized = SecretString::new(pk.replace("\\n", "\n"));
                    let changed = normalized.as_str() != pk;
                    out.push(SecretString::new(pk.to_string()));
                    if changed {
                        out.push(normalized);
                    }
                }
            }
        }
        out
    }
}

impl Drop for AccountCredential {
    fn drop(&mut self) {
        wipe_string(&mut self.access_key_secret);
    }
}

/// 使用 `write_volatile` 原地清零敏感字节切片并附加编译器屏障，防止敏感材料被优化器消除。
pub(crate) fn wipe_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        // SAFETY: `byte` 来自独占可变切片，逐字节归零不会越界或产生未对齐。
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// 原地清零敏感 `String` 的底层缓冲并重置长度。
pub(crate) fn wipe_string(s: &mut String) {
    // SAFETY: 仅将当前有效 UTF-8 字节覆写为全 `0x00`（ASCII NUL 仍为合法 UTF-8），随后立即 `clear()`。
    unsafe {
        wipe_bytes(s.as_bytes_mut());
    }
    s.clear();
}

impl fmt::Debug for AccountCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountCredential")
            .field("account_id", &self.account_id)
            .field("account_name", &self.account_name)
            .field("env", &self.env)
            .field("provider", &self.provider)
            .field("access_key_id", &self.access_key_id)
            .field("access_key_secret", &"[REDACTED]")
            .field("extra", &self.extra)
            .finish()
    }
}

/// 统一的多云实例模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudInstance {
    pub account_id: String,
    pub provider: ProviderKind,
    pub account_name: String,
    pub env: String,
    pub region: String,
    pub instance_id: String,
    pub kind: InstanceKind,
    pub name: String,
    pub public_ip: String,
    pub private_ip: String,
    pub os: String,
    pub status: String,
    pub instance_type: String,
    pub zone: String,
    pub charge_type: String,
    pub expire_at: String,
    pub tags: BTreeMap<String, String>,
    pub gone: bool,
    pub synced_at: String,
    pub linked_host_id: Option<String>,
}

impl CloudInstance {
    /// 根据偏好选择用于纳管或连接的有效 IP；若公网与内网均为空则返回 `None`。
    pub fn effective_ip(&self, prefer_private: bool) -> Option<&str> {
        let public = self.public_ip.trim();
        let private = self.private_ip.trim();
        if prefer_private {
            if !private.is_empty() {
                Some(private)
            } else if !public.is_empty() {
                Some(public)
            } else {
                None
            }
        } else if !public.is_empty() {
            Some(public)
        } else if !private.is_empty() {
            Some(private)
        } else {
            None
        }
    }
}

/// 云实例生命周期操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstanceAction {
    Start,
    Stop,
    Reboot,
}

impl InstanceAction {
    /// 返回小写动作名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Reboot => "reboot",
        }
    }

    /// 从字符串解析动作名称。
    pub fn parse(value: &str) -> Result<Self, CloudError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "start" => Ok(Self::Start),
            "stop" => Ok(Self::Stop),
            "reboot" | "restart" => Ok(Self::Reboot),
            other => Err(CloudError::Unsupported(format!(
                "不支持的实例操作: {}",
                other
            ))),
        }
    }
}

impl fmt::Display for InstanceAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 驱动能力声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub list_regions: bool,
    pub list_vm: bool,
    pub list_lightweight: bool,
    pub lifecycle_vm: bool,
    pub lifecycle_lightweight: bool,
    pub batch_action: bool,
    /// 是否支持安全组查询与入站规则放行/撤销
    #[serde(default)]
    pub security_groups: bool,
    /// 是否支持云盘列表与快照创建/查询
    #[serde(default)]
    pub snapshots: bool,
    /// 是否支持账号余额与月度费用摘要查询
    #[serde(default)]
    pub billing: bool,
    /// 是否支持实例基础监控指标查询
    #[serde(default)]
    pub metrics: bool,
}

/// 云账号余额与月度费用摘要模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BillingSummary {
    /// 云账号 ID
    pub account_id: String,
    /// 币种代码（如 `CNY`、`USD`）
    pub currency: String,
    /// 当前可用余额（若接口未返回则为 `None`）
    pub available_balance: Option<f64>,
    /// 当月累计消费金额（若接口未返回则为 `None`）
    pub month_spend: Option<f64>,
    /// 余额或账单数据更新时间戳字符串
    pub updated_at: String,
    /// 补充说明信息（如信用额度、欠费/冻结或账期说明）
    pub note: String,
}

/// 云实例基础监控指标汇总模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceMetrics {
    /// 云实例 ID
    pub instance_id: String,
    /// 实例所属区域 ID
    pub region: String,
    /// 统计时间窗口（单位：分钟）
    pub window_minutes: u32,
    /// CPU 平均使用率（百分比 `0.0..=100.0`）
    pub cpu_avg_percent: Option<f64>,
    /// CPU 最大使用率（百分比 `0.0..=100.0`）
    pub cpu_max_percent: Option<f64>,
    /// 公网入方向平均速率（单位：kbps）
    pub net_in_kbps: Option<f64>,
    /// 公网出方向平均速率（单位：kbps）
    pub net_out_kbps: Option<f64>,
    /// 监控指标采集时间戳字符串
    pub collected_at: String,
}

/// 安全组单条规则详情。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityGroupRule {
    /// 规则方向（`ingress` 入站 / `egress` 出站）
    pub direction: String,
    /// 传输协议（如 `tcp`、`udp`、`icmp`、`all`）
    pub protocol: String,
    /// 端口范围（如 `22/22`、`80/443`、`-1/-1`）
    pub port_range: String,
    /// 源或目的网段 CIDR（如 `1.2.3.4/32`、`0.0.0.0/0`）
    pub cidr: String,
    /// 授权策略（如 `accept`、`drop`）
    pub policy: String,
    /// 规则备注说明
    pub description: String,
}

/// 云安全组及其规则集合。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityGroup {
    /// 安全组唯一 ID
    pub id: String,
    /// 安全组名称
    pub name: String,
    /// 安全组描述
    pub description: String,
    /// 规则明细列表
    pub rules: Vec<SecurityGroupRule>,
}

/// 入方向安全组放行或撤销请求参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressRuleRequest {
    /// 目标安全组 ID
    pub security_group_id: String,
    /// 传输协议（如 `tcp`、`udp`、`icmp`、`all`）
    pub protocol: String,
    /// 端口或端口范围（如 `22`、`22/22`、`8000-8010`、`all`）
    pub port_range: String,
    /// 源 IPv4 CIDR（如 `1.2.3.4/32`；在 `authorize_temp_ingress` 中留空或 `"auto"` 可自动检测本机公网 IP）
    #[serde(default)]
    pub cidr: String,
    /// 规则描述备注
    #[serde(default)]
    pub description: String,
    /// 临时放行有效时长（分钟）；为 `None` 或 `0` 表示不自动过期（需手动撤销）
    #[serde(default)]
    pub ttl_minutes: Option<u32>,
    /// 关联的目标云实例 ID（供 GCP 等按实例标签或服务账号限定防火墙作用域）
    #[serde(default)]
    pub instance_id: String,
    /// 云端创建时返回的精确规则 ID 或规则名称（撤销时优先按此字段精准删除）
    #[serde(default)]
    pub remote_rule_id: Option<String>,
}

/// 临时安全组放行规则记录（映射 `cloud_temp_rules` 表）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TempSecurityRule {
    /// 规则记录唯一 ID
    pub id: String,
    /// 所属云账号 ID
    pub account_id: String,
    /// 所属区域 ID
    pub region: String,
    /// 关联实例 ID（可选，未关联时为空串）
    pub instance_id: String,
    /// 目标安全组 ID
    pub security_group_id: String,
    /// 规则方向（默认 `ingress`）
    pub direction: String,
    /// 传输协议
    pub protocol: String,
    /// 规范化后的端口范围
    pub port_range: String,
    /// 规范化后的源 IPv4 CIDR
    pub cidr: String,
    /// 规则备注
    pub description: String,
    /// 自动过期时间（本地时间 `YYYY-MM-DD HH:MM:SS`；空串表示无自动过期）
    pub expires_at: String,
    /// 是否已被撤销
    pub revoked: bool,
    /// 撤销时间
    pub revoked_at: Option<String>,
    /// 创建时间
    pub created_at: String,
}

/// 云盘实体模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudDisk {
    /// 云盘 ID
    pub disk_id: String,
    /// 云盘名称
    pub name: String,
    /// 云盘容量（GiB）
    pub size_gb: u64,
    /// 存储介质类型（如 `cloud_essd`、`CLOUD_PREMIUM`、`gp3`）
    pub category: String,
    /// 挂载用途类型（如 `system`、`data`）
    pub disk_type: String,
    /// 云盘状态（如 `In_use`、`Available`、`in-use`）
    pub status: String,
    /// 挂载实例 ID（未挂载时为空串）
    pub instance_id: String,
    /// 所属区域 ID
    pub region: String,
    /// 所属可用区
    pub zone: String,
    /// 是否开启加密
    pub encrypted: bool,
}

/// 云盘快照实体模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSnapshot {
    /// 快照 ID
    pub snapshot_id: String,
    /// 快照名称
    pub name: String,
    /// 源云盘 ID
    pub disk_id: String,
    /// 源云盘容量（GiB）
    pub size_gb: u64,
    /// 快照状态（如 `accomplished`、`NORMAL`、`completed`）
    pub status: String,
    /// 快照创建进度（如 `100%`）
    pub progress: String,
    /// 创建时间字符串
    pub created_at: String,
    /// 所属区域 ID
    pub region: String,
}

/// 本地纳管主机与云端实例的关联视图模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCloudLinkInfo {
    /// 本地主机 ID（`hosts.id`）
    pub host_id: String,
    /// 关联云账号 ID
    pub account_id: String,
    /// 关联云账号名称
    pub account_name: String,
    /// 云厂商类型
    pub provider: ProviderKind,
    /// 账号环境标签
    pub env: String,
    /// 账号是否处于只读保护模式
    pub read_only: bool,
    /// 实例所属区域
    pub region: String,
    /// 云实例 ID
    pub instance_id: String,
    /// 云实例名称（若缓存中已不存在则为空串）
    pub instance_name: String,
    /// 实例产品类型
    pub kind: InstanceKind,
    /// 实例是否已在云端失联
    pub gone: bool,
    /// 同步时是否自动跟随云端 IP 更新本地主机 IP
    pub follow_ip: bool,
}

/// 单次云操作执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpResult {
    pub action: InstanceAction,
    pub region: String,
    pub instance_ids: Vec<String>,
    pub request_id: String,
    pub message: String,
}

/// 持久化操作审计记录（对应 `cloud_operations` 表）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloudOperation {
    pub id: String,
    pub account_id: String,
    pub region: String,
    pub resource_id: String,
    pub action: String,
    pub params: serde_json::Value,
    pub status: String,
    pub request_id: String,
    pub error: String,
    pub source: String,
    pub created_at: String,
}

/// 写入新操作审计记录的输入结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewCloudOperation {
    pub account_id: String,
    pub region: String,
    pub resource_id: String,
    pub action: String,
    pub params: serde_json::Value,
    pub status: String,
    pub request_id: String,
    pub error: String,
    pub source: String,
}

/// 纳管主机分组策略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "group_id", rename_all = "snake_case")]
pub enum GroupStrategy {
    /// 纳入指定既有分组（`None` 表示未分组）
    Existing(Option<String>),
    /// 按云账号名称自动归组（不存在则自动创建）
    ByAccount,
    /// 按“云账号 / 区域”两级自动建组
    ByAccountRegion,
}

impl Default for GroupStrategy {
    fn default() -> Self {
        Self::Existing(None)
    }
}

/// 纳管云实例到主机的选项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollOptions {
    pub group_strategy: GroupStrategy,
    /// 同步时若关联云实例 IP 变更，是否自动跟随更新 hosts.ip
    pub follow_ip: bool,
    /// 是否优先使用内网 IP 作为主机连接地址
    pub prefer_private_ip: bool,
    /// 默认认证方式（默认 `password`）
    pub default_auth_type: Option<String>,
    /// 追加的自定义标签
    pub extra_tags: Vec<String>,
    /// 自定义 Linux SSH 登录用户名（为空时默认 `root`；Windows 实例保持 `Administrator`）
    #[serde(default)]
    pub ssh_username: Option<String>,
    /// 自定义 Linux SSH 端口（为 `None` 时默认 `22`；Windows 实例保持 `3389`）
    #[serde(default)]
    pub ssh_port: Option<i32>,
}

impl Default for EnrollOptions {
    fn default() -> Self {
        Self {
            group_strategy: GroupStrategy::Existing(None),
            follow_ip: true,
            prefer_private_ip: false,
            default_auth_type: None,
            extra_tags: Vec::new(),
            ssh_username: None,
            ssh_port: None,
        }
    }
}

/// 实例纳管结果汇报。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollReport {
    pub created_host_ids: Vec<String>,
    pub created_count: usize,
    pub skipped_existing_link: usize,
    pub skipped_duplicate_ip: usize,
    pub skipped_no_ip: usize,
    pub created_groups: Vec<String>,
}

/// 同步过程中记录的单区域/单账号错误信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSyncError {
    pub account_id: String,
    pub region: Option<String>,
    pub message: String,
}

/// 同步执行结果汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSummary {
    pub account_ids: Vec<String>,
    pub synced_regions: usize,
    pub total_instances: usize,
    pub active_instances: usize,
    pub marked_gone: usize,
    pub updated_host_ips: usize,
    pub errors: Vec<AccountSyncError>,
}

/// 缓存实例筛选条件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstanceFilter {
    pub account_id: Option<String>,
    pub provider: Option<ProviderKind>,
    pub region: Option<String>,
    pub kind: Option<InstanceKind>,
    pub env: Option<String>,
    pub status: Option<String>,
    pub search: Option<String>,
    pub include_gone: bool,
    pub only_unlinked: bool,
}

fn format_request_id(request_id: &Option<String>) -> String {
    match request_id {
        Some(id) if !id.trim().is_empty() => format!(" (RequestId: {})", id.trim()),
        _ => String::new(),
    }
}

/// 多云模块统一错误类型（提供中文友好展示文案）。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum CloudError {
    #[error("云平台鉴权失败，请检查 AccessKey 与密钥配置是否正确：{0}")]
    Auth(String),

    #[error("云平台权限不足：{hint}（原始错误：{raw}）")]
    Permission { hint: String, raw: String },

    #[error("云平台 API 请求被限流，请稍后重试：{0}")]
    Throttled(String),

    #[error("请求云平台网络失败：{0}")]
    Network(String),

    #[error("不支持的云平台、区域或操作：{0}")]
    Unsupported(String),

    #[error("当前云账号处于只读保护模式，已拦截写操作：{0}")]
    ReadOnlyBlocked(String),

    #[error("本地加密 Vault 未解锁，请先解锁后再读写云凭据")]
    VaultLocked,

    #[error("云平台 API 错误 [{code}] {message}{}", format_request_id(request_id))]
    Api {
        code: String,
        message: String,
        request_id: Option<String>,
    },

    #[error("本地数据存储错误：{0}")]
    Storage(String),
}

impl CloudError {
    /// 是否属于限流错误（用于服务层指数退避重试判断）。
    pub fn is_throttled(&self) -> bool {
        matches!(self, Self::Throttled(_))
    }
}

impl From<CloudError> for String {
    fn from(value: CloudError) -> Self {
        value.to_string()
    }
}

/// 严格校验云区域标识符，防止 URL/Host 注入与 SSRF。
pub fn validate_cloud_region(region: &str) -> Result<(), String> {
    let trimmed = region.trim();
    if trimmed.len() < 2 || trimmed.len() > 32 {
        return Err(format!("无效的区域标识: {}", region));
    }
    let bytes = trimmed.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return Err(format!("无效的区域标识: {}", region));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(format!("无效的区域标识: {}", region));
    }
    Ok(())
}

/// 校验并规范化安全组入站协议（支持 `tcp`、`udp`、`icmp`、`all`/`-1`）。
pub fn normalize_ingress_protocol(raw: &str) -> Result<&'static str, CloudError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tcp" => Ok("tcp"),
        "udp" => Ok("udp"),
        "icmp" => Ok("icmp"),
        "all" | "-1" | "any" => Ok("all"),
        other => Err(CloudError::Unsupported(format!(
            "不支持的安全组协议: {}",
            other
        ))),
    }
}

/// 解析端口范围输入（支持 `"22"`、`"22/22"`、`"8000-8010"`、`"-1/-1"`、`"all"`），
/// 返回 `None` 表示全部端口，`Some((from, to))` 表示闭区间端口范围。
pub fn parse_port_range(raw: &str) -> Result<Option<(u16, u16)>, CloudError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "-1"
        || trimmed == "-1/-1"
        || trimmed.eq_ignore_ascii_case("all")
        || trimmed == "*"
    {
        return Ok(None);
    }
    let sep = if trimmed.contains('/') {
        Some('/')
    } else if trimmed.contains('-') {
        Some('-')
    } else {
        None
    };
    if let Some(ch) = sep {
        let mut parts = trimmed.splitn(2, ch);
        let start_str = parts.next().unwrap_or("").trim();
        let end_str = parts.next().unwrap_or("").trim();
        let start: u16 = start_str
            .parse()
            .map_err(|_| CloudError::Unsupported(format!("无效的起始端口: {}", raw)))?;
        let end: u16 = end_str
            .parse()
            .map_err(|_| CloudError::Unsupported(format!("无效的结束端口: {}", raw)))?;
        if start == 0 || end == 0 || start > end {
            return Err(CloudError::Unsupported(format!("无效的端口范围: {}", raw)));
        }
        Ok(Some((start, end)))
    } else {
        let port: u16 = trimmed
            .parse()
            .map_err(|_| CloudError::Unsupported(format!("无效的端口号: {}", raw)))?;
        if port == 0 {
            return Err(CloudError::Unsupported(format!("无效的端口号: {}", raw)));
        }
        Ok(Some((port, port)))
    }
}

/// 解析指定协议下的端口范围；当协议为 `all` 或 `icmp` 时忽略端口输入并统一返回 `None`。
pub fn parse_port_range_for_protocol(
    protocol: &str,
    raw: &str,
) -> Result<Option<(u16, u16)>, CloudError> {
    if protocol == "all" || protocol == "icmp" {
        return Ok(None);
    }
    parse_port_range(raw)
}

/// 将端口范围格式化为统一的 `from/to` 或 `-1/-1` 表示。
pub fn format_port_range_slash(protocol: &str, ports: Option<(u16, u16)>) -> String {
    if protocol == "all" || protocol == "icmp" {
        return "-1/-1".to_string();
    }
    match ports {
        Some((s, e)) => format!("{}/{}", s, e),
        None => "1/65535".to_string(),
    }
}

/// 校验并规范化 IPv4 或 IPv4 CIDR 字符串；单个 IPv4 地址自动补全 `/32`。
pub fn normalize_ipv4_cidr(raw: &str) -> Result<String, CloudError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CloudError::Unsupported("CIDR 网段不能为空".into()));
    }
    if let Some((ip_part, prefix_part)) = trimmed.split_once('/') {
        let ip: std::net::Ipv4Addr = ip_part
            .trim()
            .parse()
            .map_err(|_| CloudError::Unsupported(format!("无效的 IPv4 地址: {}", raw)))?;
        let prefix: u8 = prefix_part
            .trim()
            .parse()
            .map_err(|_| CloudError::Unsupported(format!("无效的 CIDR 前缀: {}", raw)))?;
        if prefix > 32 {
            return Err(CloudError::Unsupported(format!(
                "CIDR 前缀超出 0..=32: {}",
                raw
            )));
        }
        Ok(format!("{}/{}", ip, prefix))
    } else {
        let ip: std::net::Ipv4Addr = trimmed
            .parse()
            .map_err(|_| CloudError::Unsupported(format!("无效的 IPv4 地址: {}", raw)))?;
        Ok(format!("{}/32", ip))
    }
}

/// 弹性解析云端或本地存储的日期时间字符串为 UTC 时间戳。
///
/// 支持 RFC3339（含 `Z` / 时区偏移）、ISO 无秒格式以及本地时间 `YYYY-MM-DD HH:MM:SS`。
pub fn parse_cloud_datetime_utc(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::TimeZone as _;
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    for fmt in ["%Y-%m-%dT%H:%MZ", "%Y-%m-%dT%H:%M:%SZ"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(chrono::DateTime::from_naive_utc_and_offset(
                naive,
                chrono::Utc,
            ));
        }
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(local_dt) = chrono::Local.from_local_datetime(&naive).earliest() {
                return Some(local_dt.with_timezone(&chrono::Utc));
            }
            return Some(chrono::DateTime::from_naive_utc_and_offset(
                naive,
                chrono::Utc,
            ));
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        if let Some(naive) = date.and_hms_opt(23, 59, 59) {
            return Some(chrono::DateTime::from_naive_utc_and_offset(
                naive,
                chrono::Utc,
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_cloud_region_format() {
        assert!(validate_cloud_region("cn-hangzhou").is_ok());
        assert!(validate_cloud_region("us-east-1").is_ok());
        assert!(validate_cloud_region("ap-guangzhou").is_ok());
        for bad in [
            "",
            "x",
            "cn-hangzhou@evil.com#",
            "a/b",
            "CN-EAST",
            "-bad",
            "bad-",
            "a".repeat(33).as_str(),
        ] {
            assert!(validate_cloud_region(bad).is_err(), "应拒绝区域 {bad:?}");
        }
    }

    #[test]
    fn provider_metadata_and_policies_are_valid() {
        assert_eq!(ProviderKind::ALL.len(), 10);
        for kind in ProviderKind::ALL {
            assert_eq!(ProviderKind::parse(kind.as_str()).unwrap(), kind);
            assert_eq!(
                ProviderKind::parse(&kind.as_str().to_ascii_uppercase()).unwrap(),
                kind
            );
            let regions = kind.default_regions();
            assert!(!regions.is_empty(), "{kind:?} 默认区域列表不应为空");
            for r in &regions {
                assert!(
                    validate_cloud_region(&r.id).is_ok(),
                    "{kind:?} 默认区域 {} 未通过格式校验",
                    r.id
                );
            }
            assert_eq!(
                kind.label_key(),
                format!("cloud.provider.{}", kind.as_str())
            );
            assert!(kind.label_key().starts_with("cloud.provider."));
            // 原有 3 家保留字典键存在性校验；其余 7 家将在后续 UI 阶段补全 locales
            if matches!(
                kind,
                ProviderKind::Aliyun | ProviderKind::Tencent | ProviderKind::Aws
            ) {
                assert!(ops_i18n::has_key(
                    ops_i18n::Language::ZhCn,
                    kind.label_key()
                ));
                assert!(ops_i18n::has_key(
                    ops_i18n::Language::EnUs,
                    kind.label_key()
                ));
            }
            let policy: serde_json::Value = serde_json::from_str(kind.least_privilege_policy())
                .expect("最小权限策略模板应为合法 JSON");
            assert!(policy.is_object());
            let caps = kind.capabilities();
            assert!(caps.list_regions && caps.list_vm && caps.lifecycle_vm);
        }
        assert_eq!(ProviderKind::Aliyun.auth_field_mode(), AuthFieldMode::AkSk);
        assert_eq!(
            ProviderKind::Volcengine.auth_field_mode(),
            AuthFieldMode::AkSk
        );
        assert_eq!(
            ProviderKind::Huawei.auth_field_mode(),
            AuthFieldMode::AkSkWithProject
        );
        assert_eq!(
            ProviderKind::Gcp.auth_field_mode(),
            AuthFieldMode::GcpServiceAccount
        );
        assert_eq!(
            ProviderKind::Azure.auth_field_mode(),
            AuthFieldMode::AzureServicePrincipal
        );
        for kind in [
            ProviderKind::DigitalOcean,
            ProviderKind::Vultr,
            ProviderKind::Linode,
        ] {
            assert_eq!(kind.auth_field_mode(), AuthFieldMode::BearerToken);
        }
        assert!(ProviderKind::parse("unknown_cloud").is_err());
    }

    #[test]
    fn credential_debug_never_exposes_secret() {
        let cred = AccountCredential {
            account_id: "acc-1".into(),
            account_name: "prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Aliyun,
            access_key_id: "AKID123".into(),
            access_key_secret: "SUPER_SECRET_KEY_VALUE".into(),
            extra: serde_json::json!({}),
        };
        let dbg = format!("{cred:?}");
        assert!(!dbg.contains("SUPER_SECRET_KEY_VALUE"));
        assert!(dbg.contains("[REDACTED]"));

        let input = AccountInput {
            access_key_secret: Some("ANOTHER_SECRET".into()),
            ..Default::default()
        };
        let input_dbg = format!("{input:?}");
        assert!(!input_dbg.contains("ANOTHER_SECRET"));
        assert!(input_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn cloud_error_formats_chinese_messages() {
        let err = CloudError::Permission {
            hint: "请添加 ecs:DescribeInstances 权限".into(),
            raw: "Forbidden.RAM".into(),
        };
        assert!(err.to_string().contains("权限不足"));
        assert!(err.to_string().contains("ecs:DescribeInstances"));

        let api = CloudError::Api {
            code: "InvalidParameter".into(),
            message: "参数无效".into(),
            request_id: Some("req-123".into()),
        };
        assert!(api.to_string().contains("RequestId: req-123"));
        assert!(CloudError::VaultLocked.to_string().contains("Vault"));
    }

    #[test]
    fn ingress_cidr_protocol_and_port_range_normalization() {
        assert_eq!(normalize_ingress_protocol("TCP").unwrap(), "tcp");
        assert_eq!(normalize_ingress_protocol("-1").unwrap(), "all");
        assert!(normalize_ingress_protocol("gre").is_err());

        assert_eq!(parse_port_range("22").unwrap(), Some((22, 22)));
        assert_eq!(parse_port_range("8000-8010").unwrap(), Some((8000, 8010)));
        assert_eq!(parse_port_range("80/443").unwrap(), Some((80, 443)));
        assert_eq!(parse_port_range("all").unwrap(), None);
        assert!(parse_port_range("9000-8000").is_err());
        assert!(parse_port_range("0").is_err());

        assert_eq!(format_port_range_slash("tcp", Some((22, 22))), "22/22");
        assert_eq!(format_port_range_slash("tcp", None), "1/65535");
        assert_eq!(format_port_range_slash("all", None), "-1/-1");
        assert_eq!(format_port_range_slash("icmp", Some((22, 22))), "-1/-1");
        assert_eq!(parse_port_range_for_protocol("all", "22").unwrap(), None);
        assert_eq!(parse_port_range_for_protocol("icmp", "22").unwrap(), None);
        assert_eq!(
            parse_port_range_for_protocol("tcp", "22").unwrap(),
            Some((22, 22))
        );

        assert_eq!(
            normalize_ipv4_cidr("203.0.113.5").unwrap(),
            "203.0.113.5/32"
        );
        assert_eq!(normalize_ipv4_cidr("10.0.0.0/8").unwrap(), "10.0.0.0/8");
        assert!(normalize_ipv4_cidr("10.0.0.1/33").is_err());
        assert!(normalize_ipv4_cidr("").is_err());
        assert!(normalize_ipv4_cidr("::1/128").is_err());
    }

    #[test]
    fn lightweight_capabilities_and_secret_string_redaction_work() {
        let vm_caps = ProviderKind::Aliyun.capabilities_for_kind(InstanceKind::Vm);
        assert!(vm_caps.security_groups && vm_caps.snapshots && vm_caps.metrics);

        let swas_caps = ProviderKind::Aliyun.capabilities_for_kind(InstanceKind::Swas);
        assert!(!swas_caps.security_groups && !swas_caps.snapshots && !swas_caps.metrics);

        let lh_caps = ProviderKind::Tencent.capabilities_for_kind(InstanceKind::Lighthouse);
        assert!(!lh_caps.security_groups && !lh_caps.snapshots && !lh_caps.metrics);

        let sec = SecretString::new("top-secret-value".into());
        assert!(!format!("{sec:?}").contains("top-secret-value"));
        assert_eq!(format!("{sec:?}"), "[REDACTED]");
    }
}
