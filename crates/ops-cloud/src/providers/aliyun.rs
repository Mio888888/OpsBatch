//! 阿里云驱动实现（STS、ECS、SWAS 轻量应用服务器）。

use super::{
    current_synced_at, map_provider_error, pagination_limit_error, parse_json_f64,
    summarize_samples, MAX_CLOUD_PAGES,
};
use crate::driver::CloudDriver;
use crate::http::{get_text, redact_secrets, truncate_utf8_chars};
use crate::model::{
    format_port_range_slash, normalize_ingress_protocol, normalize_ipv4_cidr,
    parse_port_range_for_protocol, validate_cloud_region, AccountCredential, AccountIdentity,
    BillingSummary, Capabilities, CloudDisk, CloudError, CloudInstance, CloudSnapshot,
    IngressRuleRequest, InstanceAction, InstanceKind, InstanceMetrics, OpResult, ProviderKind,
    Region, SecurityGroup, SecurityGroupRule,
};
use crate::signer::aliyun::build_aliyun_rpc_get;
use reqwest::header::HeaderMap;
use std::collections::BTreeMap;

/// 阿里云多云驱动。
#[derive(Debug, Clone, Default)]
pub struct AliyunDriver {
    sts_endpoint_override: Option<String>,
    ecs_endpoint_override: Option<String>,
    swas_endpoint_override: Option<String>,
    bss_endpoint_override: Option<String>,
    cms_endpoint_override: Option<String>,
}

impl AliyunDriver {
    /// 创建使用阿里云官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoints(
        sts: Option<String>,
        ecs: Option<String>,
        swas: Option<String>,
    ) -> Self {
        Self::with_all_endpoints(sts, ecs, swas, None, None)
    }

    /// 创建支持全服务端点（含 BSS 计费与 CMS 云监控）覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_all_endpoints(
        sts: Option<String>,
        ecs: Option<String>,
        swas: Option<String>,
        bss: Option<String>,
        cms: Option<String>,
    ) -> Self {
        Self {
            sts_endpoint_override: sts,
            ecs_endpoint_override: ecs,
            swas_endpoint_override: swas,
            bss_endpoint_override: bss,
            cms_endpoint_override: cms,
        }
    }

    fn sts_base_url(&self) -> String {
        self.sts_endpoint_override
            .clone()
            .unwrap_or_else(|| "https://sts.aliyuncs.com".to_string())
    }

    fn ecs_global_base_url(&self) -> String {
        self.ecs_endpoint_override
            .clone()
            .unwrap_or_else(|| "https://ecs.aliyuncs.com".to_string())
    }

    fn ecs_region_base_url(&self, region: &str) -> String {
        self.ecs_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://ecs.{}.aliyuncs.com", region))
    }

    fn swas_region_base_url(&self, region: &str) -> String {
        self.swas_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://swas.{}.aliyuncs.com", region))
    }

    fn bss_base_url(&self) -> String {
        self.bss_endpoint_override
            .clone()
            .unwrap_or_else(|| "https://business.aliyuncs.com".to_string())
    }

    fn cms_base_url(&self) -> String {
        self.cms_endpoint_override
            .clone()
            .unwrap_or_else(|| "https://metrics.aliyuncs.com".to_string())
    }

    fn call_rpc(
        &self,
        base_url: &str,
        cred: &AccountCredential,
        params: BTreeMap<String, String>,
        action_hint: &str,
    ) -> Result<serde_json::Value, CloudError> {
        let secrets = [cred.access_key_secret.as_str(), cred.access_key_id.as_str()];
        let signed = build_aliyun_rpc_get(
            base_url,
            &cred.access_key_id,
            &cred.access_key_secret,
            params,
        );
        let (status, text) = get_text(&signed.url, HeaderMap::new(), &secrets)?;
        let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| CloudError::Api {
            code: format!("HTTP_{}", status),
            message: format!(
                "解析阿里云响应 JSON 失败 ({}): {}",
                e,
                truncate_utf8_chars(&redact_secrets(&text, &secrets), 200)
            ),
            request_id: None,
        })?;

        let code = body["Code"]
            .as_str()
            .map(str::trim)
            .map(str::to_string)
            .or_else(|| body["Code"].as_u64().map(|n| n.to_string()))
            .unwrap_or_default();
        let success_flag = body["Success"].as_bool();
        // BSS OpenAPI 与 CMS 成功响应常携带 `"Code": "200"` / `"Success": true`，需避免误判为错误
        let is_ok_code = code == "200" || code.eq_ignore_ascii_case("success");
        let has_api_error =
            status >= 400 || success_flag == Some(false) || (!code.is_empty() && !is_ok_code);

        if has_api_error {
            let msg = body["Message"]
                .as_str()
                .map(|m| redact_secrets(m, &secrets))
                .unwrap_or_else(|| "未知错误".to_string());
            let request_id = body["RequestId"].as_str().map(str::to_string);
            return Err(map_provider_error(
                ProviderKind::Aliyun,
                status,
                &code,
                &msg,
                request_id,
                action_hint,
            ));
        }

        Ok(body)
    }

    fn fetch_cms_metric_datapoints(
        &self,
        cred: &AccountCredential,
        dimensions: &str,
        metric_name: &str,
        period: &str,
        start_time: &str,
        end_time: &str,
    ) -> Result<Vec<serde_json::Value>, CloudError> {
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "DescribeMetricList".into());
        params.insert("Version".into(), "2019-01-01".into());
        params.insert("Namespace".into(), "acs_ecs_dashboard".into());
        params.insert("MetricName".into(), metric_name.to_string());
        params.insert("Dimensions".into(), dimensions.to_string());
        params.insert("Period".into(), period.to_string());
        params.insert("StartTime".into(), start_time.to_string());
        params.insert("EndTime".into(), end_time.to_string());

        let body = self.call_rpc(&self.cms_base_url(), cred, params, "cms:DescribeMetricList")?;
        parse_aliyun_cms_datapoints(&body, cred)
    }
}

impl CloudDriver for AliyunDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Aliyun
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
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
        }
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "GetCallerIdentity".into());
        params.insert("Version".into(), "2015-04-01".into());
        let body = self.call_rpc(&self.sts_base_url(), cred, params, "sts:GetCallerIdentity")?;
        let account_id = body["AccountId"]
            .as_str()
            .or_else(|| body["PrincipalId"].as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if account_id.is_empty() {
            return Err(CloudError::Api {
                code: "InvalidResponse".into(),
                message: "阿里云 STS GetCallerIdentity 未返回 AccountId".into(),
                request_id: body["RequestId"].as_str().map(str::to_string),
            });
        }
        let display_name = body["Arn"]
            .as_str()
            .or_else(|| body["IdentityType"].as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&account_id)
            .to_string();
        Ok(AccountIdentity {
            account_id,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "DescribeRegions".into());
        params.insert("Version".into(), "2014-05-26".into());
        params.insert("AcceptLanguage".into(), "zh-CN".into());
        let body = self.call_rpc(
            &self.ecs_global_base_url(),
            cred,
            params,
            "ecs:DescribeRegions",
        )?;
        let mut regions = Vec::new();
        if let Some(arr) = body["Regions"]["Region"].as_array() {
            for item in arr {
                let id = item["RegionId"].as_str().unwrap_or("").trim();
                if id.is_empty() || validate_cloud_region(id).is_err() {
                    continue;
                }
                let name = item["LocalName"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id);
                regions.push(Region::new(id, name));
            }
        }
        Ok(regions)
    }

    fn list_instances(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let base_url = self.ecs_region_base_url(region);
        let page_size: usize = 100;
        let synced_at = current_synced_at();
        let mut instances = Vec::new();

        for page_num in 1..=MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), "DescribeInstances".into());
            params.insert("Version".into(), "2014-05-26".into());
            params.insert("RegionId".into(), region.to_string());
            params.insert("PageSize".into(), page_size.to_string());
            params.insert("PageNumber".into(), page_num.to_string());

            let body = self.call_rpc(&base_url, cred, params, "ecs:DescribeInstances")?;
            let batch_len = body["Instances"]["Instance"]
                .as_array()
                .map(|arr| {
                    for inst in arr {
                        instances.push(parse_ecs_instance(inst, cred, region, &synced_at));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < page_size || (total_count > 0 && instances.len() >= total_count) {
                return Ok(instances);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Aliyun,
            "ecs:DescribeInstances",
        ))
    }

    fn list_lightweight_instances_checked(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Option<Vec<CloudInstance>>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let base_url = self.swas_region_base_url(region);
        let page_size: usize = 100;
        let synced_at = current_synced_at();
        let mut instances = Vec::new();

        for page_num in 1..=MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), "ListInstances".into());
            params.insert("Version".into(), "2020-06-01".into());
            params.insert("RegionId".into(), region.to_string());
            params.insert("PageSize".into(), page_size.to_string());
            params.insert("PageNumber".into(), page_num.to_string());

            let body = match self.call_rpc(&base_url, cred, params, "swas:ListInstances") {
                Ok(val) => val,
                Err(err) if should_degrade_swas_error(&err) => {
                    log::warn!(
                        "阿里云 SWAS 拉取降级跳过，保留既有缓存不误标 gone (account={}, region={}): {}",
                        cred.account_id,
                        region,
                        err
                    );
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };

            let batch_len = body["Instances"]
                .as_array()
                .map(|arr| {
                    for inst in arr {
                        instances.push(parse_swas_instance(inst, cred, region, &synced_at));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < page_size || (total_count > 0 && instances.len() >= total_count) {
                return Ok(Some(instances));
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Aliyun,
            "swas:ListInstances",
        ))
    }

    fn list_lightweight_instances(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError> {
        Ok(self
            .list_lightweight_instances_checked(cred, region)?
            .unwrap_or_default())
    }

    fn instance_action(
        &self,
        cred: &AccountCredential,
        region: &str,
        kind: InstanceKind,
        instance_ids: &[String],
        action: InstanceAction,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        match kind {
            InstanceKind::Vm => {
                let base_url = self.ecs_region_base_url(region);
                let api_action = match action {
                    InstanceAction::Start => "StartInstances",
                    InstanceAction::Stop => "StopInstances",
                    InstanceAction::Reboot => "RebootInstances",
                };
                let mut req_ids = Vec::new();
                for chunk in instance_ids.chunks(100) {
                    let mut params = BTreeMap::new();
                    params.insert("Action".into(), api_action.to_string());
                    params.insert("Version".into(), "2014-05-26".into());
                    params.insert("RegionId".into(), region.to_string());
                    for (idx, id) in chunk.iter().enumerate() {
                        params.insert(format!("InstanceId.{}", idx + 1), id.clone());
                    }
                    let body = crate::http::retry_chunk_on_throttle(|| {
                        self.call_rpc(
                            &base_url,
                            cred,
                            params.clone(),
                            &format!("ecs:{}", api_action),
                        )
                    })?;
                    if let Some(rid) = body["RequestId"].as_str() {
                        if !rid.trim().is_empty() {
                            req_ids.push(rid.trim().to_string());
                        }
                    }
                }
                Ok(OpResult {
                    action,
                    region: region.to_string(),
                    instance_ids: instance_ids.to_vec(),
                    request_id: req_ids.join(","),
                    message: format!(
                        "已提交阿里云 ECS {} 请求（{} 台）",
                        action.as_str(),
                        instance_ids.len()
                    ),
                })
            }
            InstanceKind::Swas => {
                let base_url = self.swas_region_base_url(region);
                let mut req_ids = Vec::new();
                if instance_ids.len() == 1 {
                    let api_action = match action {
                        InstanceAction::Start => "StartInstance",
                        InstanceAction::Stop => "StopInstance",
                        InstanceAction::Reboot => "RebootInstance",
                    };
                    let mut params = BTreeMap::new();
                    params.insert("Action".into(), api_action.to_string());
                    params.insert("Version".into(), "2020-06-01".into());
                    params.insert("RegionId".into(), region.to_string());
                    params.insert("InstanceId".into(), instance_ids[0].clone());
                    let body =
                        self.call_rpc(&base_url, cred, params, &format!("swas:{}", api_action))?;
                    if let Some(rid) = body["RequestId"].as_str() {
                        req_ids.push(rid.trim().to_string());
                    }
                } else {
                    let api_action = match action {
                        InstanceAction::Start => "StartInstances",
                        InstanceAction::Stop => "StopInstances",
                        InstanceAction::Reboot => "RebootInstances",
                    };
                    for chunk in instance_ids.chunks(50) {
                        let ids_json = serde_json::to_string(chunk)
                            .map_err(|e| CloudError::Unsupported(e.to_string()))?;
                        let mut params = BTreeMap::new();
                        params.insert("Action".into(), api_action.to_string());
                        params.insert("Version".into(), "2020-06-01".into());
                        params.insert("RegionId".into(), region.to_string());
                        params.insert("InstanceIds".into(), ids_json);
                        let body = crate::http::retry_chunk_on_throttle(|| {
                            self.call_rpc(
                                &base_url,
                                cred,
                                params.clone(),
                                &format!("swas:{}", api_action),
                            )
                        })?;
                        if let Some(rid) = body["RequestId"].as_str() {
                            if !rid.trim().is_empty() {
                                req_ids.push(rid.trim().to_string());
                            }
                        }
                    }
                }
                Ok(OpResult {
                    action,
                    region: region.to_string(),
                    instance_ids: instance_ids.to_vec(),
                    request_id: req_ids.join(","),
                    message: format!(
                        "已提交阿里云 SWAS {} 请求（{} 台）",
                        action.as_str(),
                        instance_ids.len()
                    ),
                })
            }
            InstanceKind::Lighthouse => Err(CloudError::Unsupported(
                "阿里云不支持 Lighthouse 实例类型，请使用 SWAS 或 ECS".into(),
            )),
        }
    }

    fn list_security_groups(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<SecurityGroup>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let inst_id = instance_id.trim();
        if inst_id.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 不能为空".into()));
        }

        let base_url = self.ecs_region_base_url(region);
        let mut attr_params = BTreeMap::new();
        attr_params.insert("Action".into(), "DescribeInstanceAttribute".into());
        attr_params.insert("Version".into(), "2014-05-26".into());
        attr_params.insert("RegionId".into(), region.to_string());
        attr_params.insert("InstanceId".into(), inst_id.to_string());

        let attr_body = self.call_rpc(
            &base_url,
            cred,
            attr_params,
            "ecs:DescribeInstanceAttribute",
        )?;

        let mut sg_ids = Vec::new();
        let sg_arr = attr_body["SecurityGroupIds"]["SecurityGroupId"]
            .as_array()
            .or_else(|| attr_body["SecurityGroupIds"].as_array());
        if let Some(arr) = sg_arr {
            for item in arr {
                if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !sg_ids.iter().any(|x| x == id) {
                        sg_ids.push(id.to_string());
                    }
                }
            }
        }

        let mut groups = Vec::with_capacity(sg_ids.len());
        for sg_id in sg_ids {
            let mut sg_params = BTreeMap::new();
            sg_params.insert("Action".into(), "DescribeSecurityGroupAttribute".into());
            sg_params.insert("Version".into(), "2014-05-26".into());
            sg_params.insert("RegionId".into(), region.to_string());
            sg_params.insert("SecurityGroupId".into(), sg_id.clone());

            let sg_body = self.call_rpc(
                &base_url,
                cred,
                sg_params,
                "ecs:DescribeSecurityGroupAttribute",
            )?;
            groups.push(parse_aliyun_security_group(&sg_body, &sg_id));
        }

        Ok(groups)
    }

    fn authorize_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let base_url = self.ecs_region_base_url(region);
        let params = build_aliyun_sg_rule_params("AuthorizeSecurityGroup", region, req, true)?;
        let body = self.call_rpc(&base_url, cred, params, "ecs:AuthorizeSecurityGroup")?;
        let request_id = body["RequestId"].as_str().unwrap_or("").trim().to_string();
        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id,
            message: format!(
                "已放行阿里云安全组 {} 入站规则",
                req.security_group_id.trim()
            ),
        })
    }

    fn revoke_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let base_url = self.ecs_region_base_url(region);
        let params = build_aliyun_sg_rule_params("RevokeSecurityGroup", region, req, false)?;
        let body = self.call_rpc(&base_url, cred, params, "ecs:RevokeSecurityGroup")?;
        let request_id = body["RequestId"].as_str().unwrap_or("").trim().to_string();
        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id,
            message: format!(
                "已撤销阿里云安全组 {} 入站规则",
                req.security_group_id.trim()
            ),
        })
    }

    fn list_disks(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let base_url = self.ecs_region_base_url(region);
        let page_size: usize = 100;
        let mut disks = Vec::new();
        let inst_filter = instance_id.trim();

        for page_num in 1..=MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), "DescribeDisks".into());
            params.insert("Version".into(), "2014-05-26".into());
            params.insert("RegionId".into(), region.to_string());
            params.insert("PageSize".into(), page_size.to_string());
            params.insert("PageNumber".into(), page_num.to_string());
            if !inst_filter.is_empty() {
                params.insert("InstanceId".into(), inst_filter.to_string());
            }

            let body = self.call_rpc(&base_url, cred, params, "ecs:DescribeDisks")?;
            let batch_len = body["Disks"]["Disk"]
                .as_array()
                .map(|arr| {
                    for d in arr {
                        disks.push(parse_aliyun_disk(d, region));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < page_size || (total_count > 0 && disks.len() >= total_count) {
                return Ok(disks);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Aliyun,
            "ecs:DescribeDisks",
        ))
    }

    fn create_snapshot(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: &str,
        name: &str,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let did = disk_id.trim();
        if did.is_empty() {
            return Err(CloudError::Unsupported("云盘 ID 不能为空".into()));
        }

        let base_url = self.ecs_region_base_url(region);
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "CreateSnapshot".into());
        params.insert("Version".into(), "2014-05-26".into());
        params.insert("RegionId".into(), region.to_string());
        params.insert("DiskId".into(), did.to_string());
        if !name.trim().is_empty() {
            params.insert("SnapshotName".into(), name.trim().to_string());
        }

        let body = self.call_rpc(&base_url, cred, params, "ecs:CreateSnapshot")?;
        let snapshot_id = body["SnapshotId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(did)
            .to_string();
        let request_id = body["RequestId"].as_str().unwrap_or("").trim().to_string();

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snapshot_id.clone()],
            request_id,
            message: format!("已为阿里云云盘 {} 创建快照 {}", did, snapshot_id),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let base_url = self.ecs_region_base_url(region);
        let page_size: usize = 100;
        let mut snapshots = Vec::new();
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());

        for page_num in 1..=MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), "DescribeSnapshots".into());
            params.insert("Version".into(), "2014-05-26".into());
            params.insert("RegionId".into(), region.to_string());
            params.insert("PageSize".into(), page_size.to_string());
            params.insert("PageNumber".into(), page_num.to_string());
            if let Some(did) = disk_filter {
                params.insert("DiskId".into(), did.to_string());
            }

            let body = self.call_rpc(&base_url, cred, params, "ecs:DescribeSnapshots")?;
            let batch_len = body["Snapshots"]["Snapshot"]
                .as_array()
                .map(|arr| {
                    for s in arr {
                        snapshots.push(parse_aliyun_snapshot(s, region));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < page_size || (total_count > 0 && snapshots.len() >= total_count) {
                return Ok(snapshots);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Aliyun,
            "ecs:DescribeSnapshots",
        ))
    }

    fn get_billing_summary(&self, cred: &AccountCredential) -> Result<BillingSummary, CloudError> {
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "QueryAccountBalance".into());
        params.insert("Version".into(), "2017-12-14".into());
        let body = self.call_rpc(
            &self.bss_base_url(),
            cred,
            params,
            "bssopenapi:QueryAccountBalance",
        )?;
        parse_aliyun_billing_summary(&body, cred)
    }

    fn get_instance_metrics(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
        window_minutes: u32,
    ) -> Result<InstanceMetrics, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let inst_id = instance_id.trim();
        if inst_id.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 不能为空".into()));
        }
        let win = if window_minutes == 0 {
            15
        } else {
            window_minutes.min(1440)
        };
        let period = if win <= 60 { "60" } else { "300" };
        let end = chrono::Utc::now();
        let start = end - chrono::Duration::minutes(i64::from(win));
        let start_iso = start.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let end_iso = end.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let dimensions = serde_json::json!([{ "instanceId": inst_id }]).to_string();

        let cpu_points = self.fetch_cms_metric_datapoints(
            cred,
            &dimensions,
            "CPUUtilization",
            period,
            &start_iso,
            &end_iso,
        )?;
        let in_points = self.fetch_cms_metric_datapoints(
            cred,
            &dimensions,
            "InternetInRate",
            period,
            &start_iso,
            &end_iso,
        )?;
        let out_points = self.fetch_cms_metric_datapoints(
            cred,
            &dimensions,
            "InternetOutRate",
            period,
            &start_iso,
            &end_iso,
        )?;

        Ok(build_aliyun_instance_metrics(
            inst_id,
            region,
            win,
            &cpu_points,
            &in_points,
            &out_points,
        ))
    }
}

fn parse_aliyun_billing_summary(
    body: &serde_json::Value,
    cred: &AccountCredential,
) -> Result<BillingSummary, CloudError> {
    let data = &body["Data"];
    if !data.is_object() {
        return Err(CloudError::Api {
            code: "InvalidResponse".into(),
            message: "阿里云 QueryAccountBalance 未返回有效的 Data 余额数据".into(),
            request_id: body["RequestId"].as_str().map(str::to_string),
        });
    }

    let available_balance = parse_json_f64(&data["AvailableAmount"])
        .or_else(|| parse_json_f64(&data["AvailableCashAmount"]));
    if available_balance.is_none() {
        return Err(CloudError::Api {
            code: "InvalidResponse".into(),
            message: "阿里云 QueryAccountBalance 未返回可解析的 AvailableAmount 字段".into(),
            request_id: body["RequestId"].as_str().map(str::to_string),
        });
    }

    let currency = data["Currency"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CNY")
        .to_string();

    let mut notes = Vec::new();
    if let Some(cash) = parse_json_f64(&data["AvailableCashAmount"]) {
        notes.push(format!("现金余额: {:.2}", cash));
    }
    if let Some(credit) = parse_json_f64(&data["CreditAmount"]) {
        notes.push(format!("信用额度: {:.2}", credit));
    }

    Ok(BillingSummary {
        account_id: cred.account_id.clone(),
        currency,
        available_balance,
        month_spend: None,
        updated_at: current_synced_at(),
        note: notes.join("，"),
    })
}

fn parse_aliyun_cms_datapoints(
    body: &serde_json::Value,
    cred: &AccountCredential,
) -> Result<Vec<serde_json::Value>, CloudError> {
    let secrets = [cred.access_key_secret.as_str(), cred.access_key_id.as_str()];
    let raw = &body["Datapoints"];
    match raw {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::Array(arr) => Ok(arr.clone()),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(Vec::new());
            }
            let parsed: serde_json::Value =
                serde_json::from_str(trimmed).map_err(|e| CloudError::Api {
                    code: "InvalidResponse".into(),
                    message: format!(
                        "解析阿里云 CMS Datapoints JSON 失败 ({}): {}",
                        e,
                        truncate_utf8_chars(&redact_secrets(trimmed, &secrets), 160)
                    ),
                    request_id: body["RequestId"].as_str().map(str::to_string),
                })?;
            Ok(parsed.as_array().cloned().unwrap_or_default())
        }
        _ => Ok(Vec::new()),
    }
}

fn cms_point_to_kbps(point: &serde_json::Value) -> Option<f64> {
    let raw_val = parse_json_f64(&point["Average"]).or_else(|| parse_json_f64(&point["Value"]))?;
    let unit_lower = point["Unit"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if unit_lower.contains("kbit") || unit_lower == "kbps" {
        Some(raw_val)
    } else if unit_lower.contains("mbit") || unit_lower == "mbps" {
        Some(raw_val * 1000.0)
    } else if unit_lower.contains("byte") || unit_lower == "b/s" {
        Some(raw_val * 8.0 / 1000.0)
    } else {
        // CMS `InternetInRate` / `InternetOutRate` 默认单位为 `bit/s`
        Some(raw_val / 1000.0)
    }
}

fn build_aliyun_instance_metrics(
    instance_id: &str,
    region: &str,
    window_minutes: u32,
    cpu_points: &[serde_json::Value],
    in_points: &[serde_json::Value],
    out_points: &[serde_json::Value],
) -> InstanceMetrics {
    let cpu_avgs: Vec<f64> = cpu_points
        .iter()
        .filter_map(|p| parse_json_f64(&p["Average"]).or_else(|| parse_json_f64(&p["Value"])))
        .collect();
    let cpu_maxs: Vec<f64> = cpu_points
        .iter()
        .filter_map(|p| {
            parse_json_f64(&p["Maximum"])
                .or_else(|| parse_json_f64(&p["Average"]))
                .or_else(|| parse_json_f64(&p["Value"]))
        })
        .collect();
    let (cpu_avg_percent, _) = summarize_samples(&cpu_avgs);
    let (_, cpu_max_percent) = summarize_samples(&cpu_maxs);

    let in_kbps: Vec<f64> = in_points.iter().filter_map(cms_point_to_kbps).collect();
    let out_kbps: Vec<f64> = out_points.iter().filter_map(cms_point_to_kbps).collect();
    let (net_in_kbps, _) = summarize_samples(&in_kbps);
    let (net_out_kbps, _) = summarize_samples(&out_kbps);

    InstanceMetrics {
        instance_id: instance_id.to_string(),
        region: region.to_string(),
        window_minutes,
        cpu_avg_percent,
        cpu_max_percent,
        net_in_kbps,
        net_out_kbps,
        collected_at: current_synced_at(),
    }
}

fn build_aliyun_sg_rule_params(
    action: &str,
    region: &str,
    req: &IngressRuleRequest,
    include_description: bool,
) -> Result<BTreeMap<String, String>, CloudError> {
    let sg_id = req.security_group_id.trim();
    if sg_id.is_empty() {
        return Err(CloudError::Unsupported("安全组 ID 不能为空".into()));
    }
    let proto = normalize_ingress_protocol(&req.protocol)?;
    let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
    let port_range = format_port_range_slash(proto, ports);
    let cidr = normalize_ipv4_cidr(&req.cidr)?;

    let mut params = BTreeMap::new();
    params.insert("Action".into(), action.to_string());
    params.insert("Version".into(), "2014-05-26".into());
    params.insert("RegionId".into(), region.to_string());
    params.insert("SecurityGroupId".into(), sg_id.to_string());
    params.insert("IpProtocol".into(), proto.to_string());
    params.insert("PortRange".into(), port_range);
    params.insert("SourceCidrIp".into(), cidr);
    params.insert("Policy".into(), "accept".into());
    if include_description && !req.description.trim().is_empty() {
        params.insert("Description".into(), req.description.trim().to_string());
    }
    Ok(params)
}

fn parse_aliyun_security_group(body: &serde_json::Value, fallback_id: &str) -> SecurityGroup {
    let id = body["SecurityGroupId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id)
        .to_string();
    let name = body["SecurityGroupName"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let description = body["Description"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();

    let mut rules = Vec::new();
    if let Some(arr) = body["Permissions"]["Permission"].as_array() {
        for p in arr {
            let direction = p["Direction"]
                .as_str()
                .unwrap_or("ingress")
                .trim()
                .to_ascii_lowercase();
            let cidr = if direction == "egress" {
                p["DestCidrIp"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        p["Ipv6DestCidrIp"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| p["DestGroupId"].as_str().filter(|s| !s.trim().is_empty()))
                    .or_else(|| p["SourceCidrIp"].as_str())
                    .unwrap_or("")
            } else {
                p["SourceCidrIp"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        p["Ipv6SourceCidrIp"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| p["SourceGroupId"].as_str().filter(|s| !s.trim().is_empty()))
                    .unwrap_or("")
            }
            .trim()
            .to_string();

            rules.push(SecurityGroupRule {
                direction,
                protocol: p["IpProtocol"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase(),
                port_range: p["PortRange"].as_str().unwrap_or("").trim().to_string(),
                cidr,
                policy: p["Policy"]
                    .as_str()
                    .unwrap_or("accept")
                    .trim()
                    .to_ascii_lowercase(),
                description: p["Description"].as_str().unwrap_or("").trim().to_string(),
            });
        }
    }

    SecurityGroup {
        id,
        name,
        description,
        rules,
    }
}

fn parse_aliyun_disk(d: &serde_json::Value, fallback_region: &str) -> CloudDisk {
    CloudDisk {
        disk_id: d["DiskId"].as_str().unwrap_or("").trim().to_string(),
        name: d["DiskName"].as_str().unwrap_or("").trim().to_string(),
        size_gb: d["Size"].as_u64().unwrap_or(0),
        category: d["Category"].as_str().unwrap_or("").trim().to_string(),
        disk_type: d["Type"].as_str().unwrap_or("").trim().to_ascii_lowercase(),
        status: d["Status"].as_str().unwrap_or("").trim().to_string(),
        instance_id: d["InstanceId"].as_str().unwrap_or("").trim().to_string(),
        region: d["RegionId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_region)
            .to_string(),
        zone: d["ZoneId"].as_str().unwrap_or("").trim().to_string(),
        encrypted: d["Encrypted"].as_bool().unwrap_or(false),
    }
}

fn parse_aliyun_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    let size_gb = s["SourceDiskSize"]
        .as_u64()
        .or_else(|| {
            s["SourceDiskSize"]
                .as_str()
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    CloudSnapshot {
        snapshot_id: s["SnapshotId"].as_str().unwrap_or("").trim().to_string(),
        name: s["SnapshotName"].as_str().unwrap_or("").trim().to_string(),
        disk_id: s["SourceDiskId"].as_str().unwrap_or("").trim().to_string(),
        size_gb,
        status: s["Status"].as_str().unwrap_or("").trim().to_string(),
        progress: s["Progress"].as_str().unwrap_or("").trim().to_string(),
        created_at: s["CreationTime"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
    }
}

fn should_degrade_swas_error(err: &CloudError) -> bool {
    match err {
        CloudError::Permission { .. } | CloudError::Unsupported(_) => true,
        CloudError::Api { code, .. } => {
            let lower = code.to_ascii_lowercase();
            lower.contains("unsupported")
                || lower.contains("invalidregion")
                || lower.contains("notfound")
                || lower.contains("servicenotopen")
                || lower.contains("http_404")
        }
        _ => false,
    }
}

fn parse_ecs_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let public_ip = inst["PublicIpAddress"]["IpAddress"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            inst["EipAddress"]["IpAddress"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("")
        .trim()
        .to_string();

    let private_ip = inst["VpcAttributes"]["PrivateIpAddress"]["IpAddress"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            inst["InnerIpAddress"]["IpAddress"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("")
        .trim()
        .to_string();

    let os = inst["OSName"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            inst["OSType"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("linux")
        .to_string();

    let mut tags = BTreeMap::new();
    if let Some(arr) = inst["Tags"]["Tag"].as_array() {
        for tag in arr {
            let k = tag["TagKey"].as_str().unwrap_or("").trim();
            let v = tag["TagValue"].as_str().unwrap_or("").trim();
            if !k.is_empty() {
                tags.insert(k.to_string(), v.to_string());
            }
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Aliyun,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id: inst["InstanceId"].as_str().unwrap_or("").trim().to_string(),
        kind: InstanceKind::Vm,
        name: inst["InstanceName"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        public_ip,
        private_ip,
        os,
        status: inst["Status"]
            .as_str()
            .unwrap_or("unknown")
            .trim()
            .to_string(),
        instance_type: inst["InstanceType"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        zone: inst["ZoneId"].as_str().unwrap_or("").trim().to_string(),
        charge_type: inst["InstanceChargeType"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        expire_at: inst["ExpiredTime"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn parse_swas_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let os = inst["Image"]["OsType"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            inst["ImageName"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            inst["ImageId"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("linux")
        .to_string();

    let mut tags = BTreeMap::new();
    if let Some(arr) = inst["Tags"].as_array() {
        for tag in arr {
            let k = tag["Key"]
                .as_str()
                .or_else(|| tag["TagKey"].as_str())
                .unwrap_or("")
                .trim();
            let v = tag["Value"]
                .as_str()
                .or_else(|| tag["TagValue"].as_str())
                .unwrap_or("")
                .trim();
            if !k.is_empty() {
                tags.insert(k.to_string(), v.to_string());
            }
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Aliyun,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id: inst["InstanceId"].as_str().unwrap_or("").trim().to_string(),
        kind: InstanceKind::Swas,
        name: inst["InstanceName"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        public_ip: inst["PublicIpAddress"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        private_ip: inst["InnerIpAddress"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        os,
        status: inst["Status"]
            .as_str()
            .unwrap_or("unknown")
            .trim()
            .to_string(),
        instance_type: inst["PlanId"]
            .as_str()
            .or_else(|| inst["InstanceType"].as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        zone: inst["ZoneId"].as_str().unwrap_or("").trim().to_string(),
        charge_type: inst["ChargeType"].as_str().unwrap_or("").trim().to_string(),
        expire_at: inst["ExpiredTime"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_cred() -> AccountCredential {
        AccountCredential {
            account_id: "acc-ali".into(),
            account_name: "ali-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Aliyun,
            access_key_id: "AKID_TEST".into(),
            access_key_secret: "SECRET_TEST".into(),
            extra: serde_json::json!({}),
        }
    }

    fn spawn_mock_http<F>(handler: F) -> String
    where
        F: Fn(&str) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = handler(first_line);
                let resp = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{}", addr)
    }

    #[test]
    fn aliyun_verify_regions_instances_action_and_swas_graceful_degrade() {
        let mock_url = spawn_mock_http(|req_line| {
            if req_line.contains("Action=GetCallerIdentity") {
                (
                    200,
                    r#"{"AccountId":"196813200012","Arn":"acs:ram::196813200012:user/ops","RequestId":"req-sts"}"#.into(),
                )
            } else if req_line.contains("Action=DescribeRegions") {
                (
                    200,
                    r#"{"Regions":{"Region":[{"RegionId":"cn-hangzhou","LocalName":"华东1"}]}}"#
                        .into(),
                )
            } else if req_line.contains("Action=DescribeInstances") {
                (
                    200,
                    r#"{"TotalCount":1,"Instances":{"Instance":[{"InstanceId":"i-ecs1","InstanceName":"web-1","OSType":"linux","OSName":"Ubuntu 22.04","Status":"Running","InstanceType":"ecs.c6.large","ZoneId":"cn-hangzhou-h","InstanceChargeType":"PostPaid","PublicIpAddress":{"IpAddress":["1.2.3.4"]},"VpcAttributes":{"PrivateIpAddress":{"IpAddress":["10.0.0.2"]}},"Tags":{"Tag":[{"TagKey":"env","TagValue":"prod"}]}}]}}"#.into(),
                )
            } else if req_line.contains("Action=ListInstances") {
                (
                    403,
                    r#"{"Code":"Forbidden.RAM","Message":"User not authorized to operate on the specified resource","RequestId":"req-swas-403"}"#.into(),
                )
            } else if req_line.contains("Action=StartInstances") {
                (200, r#"{"RequestId":"req-start-1"}"#.into())
            } else {
                (400, r#"{"Code":"Unknown","Message":"Unexpected"}"#.into())
            }
        });

        let driver = AliyunDriver::with_endpoints(
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred();

        let id = driver.verify(&cred).unwrap();
        assert_eq!(id.account_id, "196813200012");

        let regions = driver.list_regions(&cred).unwrap();
        assert_eq!(regions, vec![Region::new("cn-hangzhou", "华东1")]);

        let insts = driver.list_instances(&cred, "cn-hangzhou").unwrap();
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].public_ip, "1.2.3.4");
        assert_eq!(insts[0].private_ip, "10.0.0.2");
        assert_eq!(insts[0].tags.get("env").map(String::as_str), Some("prod"));

        // SWAS 无权限时优雅降级为空列表而非报错
        let swas = driver
            .list_lightweight_instances(&cred, "cn-hangzhou")
            .unwrap();
        assert!(swas.is_empty());

        let op = driver
            .instance_action(
                &cred,
                "cn-hangzhou",
                InstanceKind::Vm,
                &["i-ecs1".into()],
                InstanceAction::Start,
            )
            .unwrap();
        assert_eq!(op.request_id, "req-start-1");
    }

    #[test]
    fn aliyun_swas_listing_actions_and_error_mapping() {
        let mock_url = spawn_mock_http(|req_line| {
            if req_line.contains("Action=ListInstances") {
                (
                    200,
                    r#"{"TotalCount":1,"Instances":[{"InstanceId":"swas-1","InstanceName":"app-1","PublicIpAddress":"8.8.8.8","InnerIpAddress":"172.16.0.5","Status":"Running","PlanId":"swas.s.c2m2s40","ImageName":"Debian 12","ChargeType":"PrePaid","ExpiredTime":"2027-01-01T00:00Z"}]}"#.into(),
                )
            } else if req_line.contains("Action=StopInstance") {
                (200, r#"{"RequestId":"req-swas-stop-single"}"#.into())
            } else if req_line.contains("Action=RebootInstances") {
                (200, r#"{"RequestId":"req-swas-reboot-batch"}"#.into())
            } else if req_line.contains("Action=DescribeInstances") {
                (
                    429,
                    r#"{"Code":"Throttling.User","Message":"Request was denied due to user flow control","RequestId":"req-throttle"}"#.into(),
                )
            } else {
                (
                    401,
                    r#"{"Code":"InvalidAccessKeyId.NotFound","Message":"Specified access key is not found","RequestId":"req-auth"}"#.into(),
                )
            }
        });

        let driver = AliyunDriver::with_endpoints(
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred();

        let swas = driver
            .list_lightweight_instances(&cred, "cn-hangzhou")
            .unwrap();
        assert_eq!(swas.len(), 1);
        assert_eq!(swas[0].kind, InstanceKind::Swas);
        assert_eq!(swas[0].public_ip, "8.8.8.8");
        assert_eq!(swas[0].os, "Debian 12");

        let single = driver
            .instance_action(
                &cred,
                "cn-hangzhou",
                InstanceKind::Swas,
                &["swas-1".into()],
                InstanceAction::Stop,
            )
            .unwrap();
        assert_eq!(single.request_id, "req-swas-stop-single");

        let batch = driver
            .instance_action(
                &cred,
                "cn-hangzhou",
                InstanceKind::Swas,
                &["swas-1".into(), "swas-2".into()],
                InstanceAction::Reboot,
            )
            .unwrap();
        assert_eq!(batch.request_id, "req-swas-reboot-batch");

        assert!(driver
            .list_instances(&cred, "cn-hangzhou")
            .unwrap_err()
            .is_throttled());
        assert!(matches!(
            driver.verify(&cred).unwrap_err(),
            CloudError::Auth(_)
        ));
    }

    #[test]
    fn aliyun_security_groups_disks_and_snapshots_work() {
        let mock_url = spawn_mock_http(|req_line| {
            if req_line.contains("Action=DescribeInstanceAttribute") {
                (
                    200,
                    r#"{"InstanceId":"i-ecs1","SecurityGroupIds":{"SecurityGroupId":["sg-ali-1"]},"RequestId":"req-attr"}"#.into(),
                )
            } else if req_line.contains("Action=DescribeSecurityGroupAttribute") {
                (
                    200,
                    r#"{"SecurityGroupId":"sg-ali-1","SecurityGroupName":"default-web","Description":"web sg","Permissions":{"Permission":[{"Direction":"ingress","IpProtocol":"TCP","PortRange":"22/22","SourceCidrIp":"203.0.113.10/32","Policy":"Accept","Description":"ops ssh"}]},"RequestId":"req-sg"}"#.into(),
                )
            } else if req_line.contains("Action=AuthorizeSecurityGroup") {
                assert!(req_line.contains("PortRange=22%2F22"));
                assert!(req_line.contains("SourceCidrIp=203.0.113.10%2F32"));
                (200, r#"{"RequestId":"req-auth-sg"}"#.into())
            } else if req_line.contains("Action=RevokeSecurityGroup") {
                (200, r#"{"RequestId":"req-revoke-sg"}"#.into())
            } else if req_line.contains("Action=DescribeDisks") {
                (
                    200,
                    r#"{"TotalCount":1,"Disks":{"Disk":[{"DiskId":"d-ali-1","DiskName":"sys-disk","Size":80,"Category":"cloud_essd","Type":"system","Status":"In_use","InstanceId":"i-ecs1","RegionId":"cn-hangzhou","ZoneId":"cn-hangzhou-h","Encrypted":true}]},"RequestId":"req-disks"}"#.into(),
                )
            } else if req_line.contains("Action=CreateSnapshot") {
                (
                    200,
                    r#"{"SnapshotId":"s-ali-1","RequestId":"req-snap-create"}"#.into(),
                )
            } else if req_line.contains("Action=DescribeSnapshots") {
                (
                    200,
                    r#"{"TotalCount":1,"Snapshots":{"Snapshot":[{"SnapshotId":"s-ali-1","SnapshotName":"daily-bk","SourceDiskId":"d-ali-1","SourceDiskSize":"80","Status":"accomplished","Progress":"100%","CreationTime":"2026-12-04T09:00:00Z"}]},"RequestId":"req-snaps"}"#.into(),
                )
            } else {
                (400, r#"{"Code":"Unknown","Message":"Unexpected"}"#.into())
            }
        });

        let driver = AliyunDriver::with_endpoints(None, Some(mock_url), None);
        let cred = test_cred();
        assert!(driver.capabilities().security_groups);
        assert!(driver.capabilities().snapshots);

        let sgs = driver
            .list_security_groups(&cred, "cn-hangzhou", "i-ecs1")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].id, "sg-ali-1");
        assert_eq!(sgs[0].rules[0].protocol, "tcp");
        assert_eq!(sgs[0].rules[0].cidr, "203.0.113.10/32");

        let req = IngressRuleRequest {
            security_group_id: "sg-ali-1".into(),
            protocol: "TCP".into(),
            port_range: "22".into(),
            cidr: "203.0.113.10".into(),
            description: "ops ssh".into(),
            ttl_minutes: Some(30),
            instance_id: String::new(),
            remote_rule_id: None,
        };
        let auth_res = driver
            .authorize_ingress(&cred, "cn-hangzhou", &req)
            .unwrap();
        assert_eq!(auth_res.request_id, "req-auth-sg");
        let rev_res = driver.revoke_ingress(&cred, "cn-hangzhou", &req).unwrap();
        assert_eq!(rev_res.request_id, "req-revoke-sg");

        // all / icmp 协议即使传入默认端口 22 也应规范为 -1/-1
        let icmp_params = build_aliyun_sg_rule_params(
            "AuthorizeSecurityGroup",
            "cn-hangzhou",
            &IngressRuleRequest {
                security_group_id: "sg-ali-1".into(),
                protocol: "icmp".into(),
                port_range: "22".into(),
                cidr: "203.0.113.10".into(),
                description: String::new(),
                ttl_minutes: None,
                instance_id: String::new(),
                remote_rule_id: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(
            icmp_params.get("IpProtocol").map(String::as_str),
            Some("icmp")
        );
        assert_eq!(
            icmp_params.get("PortRange").map(String::as_str),
            Some("-1/-1")
        );

        let disks = driver.list_disks(&cred, "cn-hangzhou", "i-ecs1").unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_id, "d-ali-1");
        assert_eq!(disks[0].size_gb, 80);
        assert!(disks[0].encrypted);

        let snap_op = driver
            .create_snapshot(&cred, "cn-hangzhou", "d-ali-1", "daily-bk")
            .unwrap();
        assert_eq!(snap_op.instance_ids, vec!["s-ali-1"]);
        assert_eq!(snap_op.request_id, "req-snap-create");

        let snaps = driver
            .list_snapshots(&cred, "cn-hangzhou", Some("d-ali-1"))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].snapshot_id, "s-ali-1");
        assert_eq!(snaps[0].size_gb, 80);
    }

    #[test]
    fn aliyun_billing_and_cms_metrics_work_with_redacted_errors() {
        let mock_url = spawn_mock_http(|req_line| {
            if req_line.contains("Action=QueryAccountBalance") {
                (
                    200,
                    r#"{"Code":"200","Success":true,"RequestId":"req-bss-1","Data":{"AvailableAmount":"1,234.56","AvailableCashAmount":"1,000.00","CreditAmount":"234.56","Currency":"CNY"}}"#.into(),
                )
            } else if req_line.contains("Action=DescribeMetricList")
                && req_line.contains("MetricName=CPUUtilization")
            {
                (
                    200,
                    r#"{"Code":"200","Success":true,"RequestId":"req-cms-cpu","Datapoints":"[{\"timestamp\":1700000000000,\"Average\":20.5,\"Maximum\":45.2},{\"timestamp\":1700000060000,\"Average\":30.5,\"Maximum\":60.0}]"}"#.into(),
                )
            } else if req_line.contains("Action=DescribeMetricList")
                && req_line.contains("MetricName=InternetInRate")
            {
                (
                    200,
                    r#"{"Code":"200","Success":true,"RequestId":"req-cms-in","Datapoints":[{"timestamp":1700000000000,"Average":256000.0,"Unit":"bit/s"}]}"#.into(),
                )
            } else if req_line.contains("Action=DescribeMetricList")
                && req_line.contains("MetricName=InternetOutRate")
            {
                (
                    200,
                    r#"{"Code":"200","Success":true,"RequestId":"req-cms-out","Datapoints":"[{\"timestamp\":1700000000000,\"Average\":512000.0,\"Unit\":\"bit/s\"}]"}"#.into(),
                )
            } else {
                (
                    403,
                    r#"{"Code":"Forbidden.RAM","Message":"Denied for SECRET_TEST","RequestId":"req-bss-403"}"#.into(),
                )
            }
        });

        let driver = AliyunDriver::with_all_endpoints(
            None,
            None,
            None,
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred();
        assert!(driver.capabilities().billing);
        assert!(driver.capabilities().metrics);

        let billing = driver.get_billing_summary(&cred).unwrap();
        assert_eq!(billing.account_id, "acc-ali");
        assert_eq!(billing.currency, "CNY");
        assert_eq!(billing.available_balance, Some(1234.56));
        assert!(billing.month_spend.is_none());
        assert!(billing.note.contains("1000.00"));

        let metrics = driver
            .get_instance_metrics(&cred, "cn-hangzhou", "i-ecs1", 15)
            .unwrap();
        assert_eq!(metrics.instance_id, "i-ecs1");
        assert_eq!(metrics.region, "cn-hangzhou");
        assert_eq!(metrics.window_minutes, 15);
        assert!((metrics.cpu_avg_percent.unwrap() - 25.5).abs() < 1e-6);
        assert!((metrics.cpu_max_percent.unwrap() - 60.0).abs() < 1e-6);
        assert!((metrics.net_in_kbps.unwrap() - 256.0).abs() < 1e-6);
        assert!((metrics.net_out_kbps.unwrap() - 512.0).abs() < 1e-6);

        // 验证错误映射与密钥脱敏
        let err_url = spawn_mock_http(|_| {
            (
                403,
                r#"{"Code":"Forbidden.RAM","Message":"Denied with SECRET_TEST and AKID_TEST","RequestId":"req-err"}"#.into(),
            )
        });
        let err_driver = AliyunDriver::with_all_endpoints(
            None,
            None,
            None,
            Some(err_url.clone()),
            Some(err_url),
        );
        let bill_err = err_driver.get_billing_summary(&cred).unwrap_err();
        assert!(matches!(bill_err, CloudError::Permission { .. }));
        assert!(!bill_err.to_string().contains("SECRET_TEST"));
        assert!(!bill_err.to_string().contains("AKID_TEST"));

        let metric_err = err_driver
            .get_instance_metrics(&cred, "cn-hangzhou", "i-ecs1", 15)
            .unwrap_err();
        assert!(matches!(metric_err, CloudError::Permission { .. }));
        assert!(!metric_err.to_string().contains("SECRET_TEST"));
    }
}
