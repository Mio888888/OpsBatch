//! 多云统一驱动接口定义。

use crate::model::{
    AccountCredential, AccountIdentity, BillingSummary, Capabilities, CloudDisk, CloudError,
    CloudInstance, CloudSnapshot, IngressRuleRequest, InstanceAction, InstanceKind,
    InstanceMetrics, OpResult, ProviderKind, Region, SecurityGroup,
};

/// 各云厂商驱动需实现的统一抽象接口（同步阻塞，可在线程池中并发调用）。
pub trait CloudDriver: Send + Sync {
    /// 返回当前驱动对应的云厂商标识。
    fn provider(&self) -> ProviderKind;

    /// 返回当前驱动支持的能力矩阵。
    fn capabilities(&self) -> Capabilities;

    /// 校验凭据有效性并返回云账号身份信息（通常基于 STS `GetCallerIdentity`）。
    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError>;

    /// 获取该云厂商当前凭据可见的可用区域列表。
    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError>;

    /// 当前云厂商的 `list_instances` 是否在内部拉取全量资源后再按区域过滤。
    ///
    /// 返回 `true` 的驱动（如 GCP / Azure / DigitalOcean）会在多区域同步时改用 [`Self::list_instances_for_regions`] 单次拉取并分发，
    /// 避免重复发起 $N$ 倍全量请求触发限流。
    fn is_global_instance_list(&self) -> bool {
        false
    }

    /// 一次拉取多个目标区域的虚拟机实例并按区域分组返回；默认实现逐个区域调用 [`Self::list_instances`]。
    fn list_instances_for_regions(
        &self,
        cred: &AccountCredential,
        regions: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<CloudInstance>>, CloudError> {
        let mut grouped = std::collections::HashMap::with_capacity(regions.len());
        for region in regions {
            grouped.insert(region.clone(), self.list_instances(cred, region)?);
        }
        Ok(grouped)
    }

    /// 拉取指定区域下的标准虚拟机实例（ECS / CVM / EC2）。
    fn list_instances(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError>;

    /// 拉取指定区域下的轻量应用服务器实例（SWAS / Lighthouse）。
    ///
    /// 若凭据缺少轻量产品权限或该区域尚未支持轻量服务，应优雅降级返回空列表而非报错阻塞同步。
    fn list_lightweight_instances(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError>;

    /// 拉取指定区域下的轻量应用服务器实例，并区分「正常返回空列表」与「因权限/不支持而降级跳过」。
    ///
    /// 返回 `Ok(None)` 表示本次拉取被降级跳过，同步对账层不得将该产品线既有实例误标为 `gone = 1`。
    fn list_lightweight_instances_checked(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Option<Vec<CloudInstance>>, CloudError> {
        self.list_lightweight_instances(cred, region).map(Some)
    }

    /// 对指定区域和实例类型的一组实例执行生命周期操作（开机、关机、重启）。
    fn instance_action(
        &self,
        cred: &AccountCredential,
        region: &str,
        kind: InstanceKind,
        instance_ids: &[String],
        action: InstanceAction,
    ) -> Result<OpResult, CloudError>;

    /// 查询指定实例关联的安全组及规则列表。
    fn list_security_groups(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<SecurityGroup>, CloudError> {
        let _ = (cred, region, instance_id);
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现安全组查询".into(),
        ))
    }

    /// 放行指定安全组的一条入站规则。
    fn authorize_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        let _ = (cred, region, req);
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现安全组入站放行".into(),
        ))
    }

    /// 放行指定安全组的一条入站规则，并返回云端生成的精确规则 ID/名称（若驱动支持）。
    fn authorize_ingress_with_rule_id(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<(OpResult, Option<String>), CloudError> {
        self.authorize_ingress(cred, region, req)
            .map(|op| (op, None))
    }

    /// 撤销指定安全组的一条入站规则。
    fn revoke_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        let _ = (cred, region, req);
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现安全组入站撤销".into(),
        ))
    }

    /// 查询指定实例挂载的云盘列表（`instance_id` 为空时返回区域内云盘）。
    fn list_disks(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError> {
        let _ = (cred, region, instance_id);
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现云盘查询".into(),
        ))
    }

    /// 为指定云盘创建快照。
    fn create_snapshot(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: &str,
        name: &str,
    ) -> Result<OpResult, CloudError> {
        let _ = (cred, region, disk_id, name);
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现快照创建".into(),
        ))
    }

    /// 查询区域内的快照列表（可选按 `disk_id` 过滤）。
    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        let _ = (cred, region, disk_id);
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现快照查询".into(),
        ))
    }

    /// 查询指定云账号的余额与费用摘要。
    fn get_billing_summary(&self, _cred: &AccountCredential) -> Result<BillingSummary, CloudError> {
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现账号余额与费用摘要查询".into(),
        ))
    }

    /// 查询指定云实例在给定时间窗口内的基础监控指标。
    fn get_instance_metrics(
        &self,
        _cred: &AccountCredential,
        _region: &str,
        _instance_id: &str,
        _window_minutes: u32,
    ) -> Result<InstanceMetrics, CloudError> {
        Err(CloudError::Unsupported(
            "当前云厂商驱动尚未实现实例基础监控指标查询".into(),
        ))
    }
}
