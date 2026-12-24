//! OpsBatch 多云管理核心 crate。
//!
//! 提供统一的多云账号管理、本地加密密钥存储、API 签名、10 家云厂商驱动
//! （阿里云 / 腾讯云 / AWS / 华为云 / 火山引擎 / GCP / Azure / DigitalOcean / Vultr / Linode）、
//! 多区域并发实例同步、主机纳管关联、生命周期控制与操作审计日志能力。

pub mod driver;
pub mod http;
pub mod model;
pub mod providers;
pub mod service;
pub mod signer;
pub mod store;
pub mod sync;

pub use driver::CloudDriver;
pub use model::{
    validate_cloud_region, AccountCredential, AccountIdentity, AccountInput, AccountSyncError,
    AuthFieldMode, BillingSummary, Capabilities, CloudAccount, CloudDisk, CloudError,
    CloudInstance, CloudOperation, CloudSnapshot, EnrollOptions, EnrollReport, GroupStrategy,
    HostCloudLinkInfo, IngressRuleRequest, InstanceAction, InstanceFilter, InstanceKind,
    InstanceMetrics, NewCloudOperation, OpResult, ProviderKind, Region, SecretString,
    SecurityGroup, SecurityGroupRule, SyncSummary, TempSecurityRule,
};
pub use signer::clear_all_token_caches;
