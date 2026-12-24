//! 腾讯云驱动实现（STS、CVM、Lighthouse 轻量应用服务器）。

use super::{
    current_synced_at, map_provider_error, pagination_limit_error, parse_json_f64,
    summarize_samples, MAX_CLOUD_PAGES,
};
use crate::driver::CloudDriver;
use crate::http::{post_text, redact_secrets, truncate_utf8_chars};
use crate::model::{
    normalize_ingress_protocol, normalize_ipv4_cidr, parse_port_range_for_protocol,
    validate_cloud_region, AccountCredential, AccountIdentity, BillingSummary, Capabilities,
    CloudDisk, CloudError, CloudInstance, CloudSnapshot, IngressRuleRequest, InstanceAction,
    InstanceKind, InstanceMetrics, OpResult, ProviderKind, Region, SecurityGroup,
    SecurityGroupRule,
};
use crate::signer::tencent::build_tc3_post;
use std::collections::{BTreeMap, HashMap};

/// 腾讯云多云驱动。
#[derive(Debug, Clone, Default)]
pub struct TencentDriver {
    sts_endpoint_override: Option<String>,
    cvm_endpoint_override: Option<String>,
    lighthouse_endpoint_override: Option<String>,
    vpc_endpoint_override: Option<String>,
    cbs_endpoint_override: Option<String>,
    billing_endpoint_override: Option<String>,
    monitor_endpoint_override: Option<String>,
}

impl TencentDriver {
    /// 创建使用腾讯云官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoints(
        sts: Option<String>,
        cvm: Option<String>,
        lighthouse: Option<String>,
    ) -> Self {
        Self::with_all_endpoints(sts, cvm, lighthouse, None, None)
    }

    /// 创建支持全部计算与存储服务端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_all_endpoints(
        sts: Option<String>,
        cvm: Option<String>,
        lighthouse: Option<String>,
        vpc: Option<String>,
        cbs: Option<String>,
    ) -> Self {
        Self::with_full_endpoints(sts, cvm, lighthouse, vpc, cbs, None, None)
    }

    /// 创建支持全服务端点（含 Billing 与 Monitor）覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_full_endpoints(
        sts: Option<String>,
        cvm: Option<String>,
        lighthouse: Option<String>,
        vpc: Option<String>,
        cbs: Option<String>,
        billing: Option<String>,
        monitor: Option<String>,
    ) -> Self {
        Self {
            sts_endpoint_override: sts,
            cvm_endpoint_override: cvm,
            lighthouse_endpoint_override: lighthouse,
            vpc_endpoint_override: vpc,
            cbs_endpoint_override: cbs,
            billing_endpoint_override: billing,
            monitor_endpoint_override: monitor,
        }
    }

    fn sts_target(&self) -> (String, String) {
        let host = "sts.tencentcloudapi.com".to_string();
        let url = self
            .sts_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn cvm_global_target(&self) -> (String, String) {
        let host = "cvm.tencentcloudapi.com".to_string();
        let url = self
            .cvm_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn cvm_region_target(&self, region: &str) -> (String, String) {
        let host = format!("cvm.{}.tencentcloudapi.com", region);
        let url = self
            .cvm_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn lighthouse_region_target(&self, region: &str) -> (String, String) {
        let host = format!("lighthouse.{}.tencentcloudapi.com", region);
        let url = self
            .lighthouse_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn vpc_target(&self) -> (String, String) {
        let host = "vpc.tencentcloudapi.com".to_string();
        let url = self
            .vpc_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn cbs_target(&self) -> (String, String) {
        let host = "cbs.tencentcloudapi.com".to_string();
        let url = self
            .cbs_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn billing_target(&self) -> (String, String) {
        let host = "billing.tencentcloudapi.com".to_string();
        let url = self
            .billing_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn monitor_target(&self) -> (String, String) {
        let host = "monitor.tencentcloudapi.com".to_string();
        let url = self
            .monitor_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn fetch_cvm_monitor_values(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
        metric_name: &str,
        window: (u32, &str, &str),
    ) -> Result<Vec<f64>, CloudError> {
        let (period, start_time, end_time) = window;
        let (url, host) = self.monitor_target();
        let payload = serde_json::json!({
            "Namespace": "QCE/CVM",
            "MetricName": metric_name,
            "Period": period,
            "StartTime": start_time,
            "EndTime": end_time,
            "Instances": [{
                "Dimensions": [{
                    "Name": "InstanceId",
                    "Value": instance_id,
                }]
            }]
        })
        .to_string();

        let body = self.call_tc3(
            &url,
            &host,
            "monitor",
            "GetMonitorData",
            "2018-07-24",
            Some(region),
            cred,
            &payload,
            "monitor:GetMonitorData",
        )?;

        Ok(parse_tc_monitor_values(&body))
    }

    #[allow(clippy::too_many_arguments)]
    fn call_tc3(
        &self,
        base_url: &str,
        host: &str,
        service: &str,
        action: &str,
        version: &str,
        region: Option<&str>,
        cred: &AccountCredential,
        payload: &str,
        action_hint: &str,
    ) -> Result<serde_json::Value, CloudError> {
        let secrets = [cred.access_key_secret.as_str(), cred.access_key_id.as_str()];
        let signed = build_tc3_post(
            base_url,
            host,
            service,
            action,
            version,
            region,
            &cred.access_key_id,
            &cred.access_key_secret,
            payload,
        )?;
        let (status, text) = post_text(&signed.url, signed.headers, payload.to_string(), &secrets)?;
        let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| CloudError::Api {
            code: format!("HTTP_{}", status),
            message: format!(
                "解析腾讯云响应 JSON 失败 ({}): {}",
                e,
                truncate_utf8_chars(&redact_secrets(&text, &secrets), 200)
            ),
            request_id: None,
        })?;

        let response = &body["Response"];
        if status >= 400 || response["Error"].is_object() {
            let code = response["Error"]["Code"].as_str().unwrap_or("");
            let msg = response["Error"]["Message"]
                .as_str()
                .map(|m| redact_secrets(m, &secrets))
                .unwrap_or_else(|| "未知错误".to_string());
            let request_id = response["RequestId"].as_str().map(str::to_string);
            return Err(map_provider_error(
                ProviderKind::Tencent,
                status,
                code,
                &msg,
                request_id,
                action_hint,
            ));
        }

        Ok(body)
    }
}

impl CloudDriver for TencentDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Tencent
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
        let (url, host) = self.sts_target();
        let body = self.call_tc3(
            &url,
            &host,
            "sts",
            "GetCallerIdentity",
            "2018-08-13",
            Some("ap-guangzhou"),
            cred,
            "{}",
            "sts:GetCallerIdentity",
        )?;
        let resp = &body["Response"];
        let account_id = resp["AccountId"]
            .as_str()
            .or_else(|| resp["PrincipalId"].as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if account_id.is_empty() {
            return Err(CloudError::Api {
                code: "InvalidResponse".into(),
                message: "腾讯云 STS GetCallerIdentity 未返回 AccountId".into(),
                request_id: resp["RequestId"].as_str().map(str::to_string),
            });
        }
        let display_name = resp["Arn"]
            .as_str()
            .or_else(|| resp["Type"].as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&account_id)
            .to_string();
        Ok(AccountIdentity {
            account_id,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let (url, host) = self.cvm_global_target();
        let body = self.call_tc3(
            &url,
            &host,
            "cvm",
            "DescribeRegions",
            "2017-03-12",
            None,
            cred,
            "{}",
            "cvm:DescribeRegions",
        )?;
        let mut regions = Vec::new();
        if let Some(arr) = body["Response"]["RegionSet"].as_array() {
            for item in arr {
                let id = item["Region"].as_str().unwrap_or("").trim();
                if id.is_empty() || validate_cloud_region(id).is_err() {
                    continue;
                }
                let name = item["RegionName"]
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
        let (url, host) = self.cvm_region_target(region);
        let limit: usize = 100;
        let synced_at = current_synced_at();
        let mut instances = Vec::new();

        for page in 0..MAX_CLOUD_PAGES {
            let offset = page * limit;
            let payload = format!(r#"{{"Offset":{},"Limit":{},"Filters":[]}}"#, offset, limit);
            let body = self.call_tc3(
                &url,
                &host,
                "cvm",
                "DescribeInstances",
                "2017-03-12",
                Some(region),
                cred,
                &payload,
                "cvm:DescribeInstances",
            )?;

            let batch_len = body["Response"]["InstanceSet"]
                .as_array()
                .map(|arr| {
                    for inst in arr {
                        instances.push(parse_cvm_instance(inst, cred, region, &synced_at));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["Response"]["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < limit || (total_count > 0 && instances.len() >= total_count) {
                return Ok(instances);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Tencent,
            "cvm:DescribeInstances",
        ))
    }

    fn list_lightweight_instances_checked(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Option<Vec<CloudInstance>>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let (url, host) = self.lighthouse_region_target(region);
        let limit: usize = 100;
        let synced_at = current_synced_at();
        let mut instances = Vec::new();

        for page in 0..MAX_CLOUD_PAGES {
            let offset = page * limit;
            let payload = format!(r#"{{"Offset":{},"Limit":{}}}"#, offset, limit);
            let body = match self.call_tc3(
                &url,
                &host,
                "lighthouse",
                "DescribeInstances",
                "2020-03-24",
                Some(region),
                cred,
                &payload,
                "lighthouse:DescribeInstances",
            ) {
                Ok(val) => val,
                Err(err) if should_degrade_lighthouse_error(&err) => {
                    log::warn!(
                        "腾讯云 Lighthouse 拉取降级跳过，保留既有缓存不误标 gone (account={}, region={}): {}",
                        cred.account_id,
                        region,
                        err
                    );
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };

            let batch_len = body["Response"]["InstanceSet"]
                .as_array()
                .map(|arr| {
                    for inst in arr {
                        instances.push(parse_lighthouse_instance(inst, cred, region, &synced_at));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["Response"]["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < limit || (total_count > 0 && instances.len() >= total_count) {
                return Ok(Some(instances));
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Tencent,
            "lighthouse:DescribeInstances",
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

        let (service, version, (url, host), prefix) = match kind {
            InstanceKind::Vm => ("cvm", "2017-03-12", self.cvm_region_target(region), "cvm"),
            InstanceKind::Lighthouse => (
                "lighthouse",
                "2020-03-24",
                self.lighthouse_region_target(region),
                "lighthouse",
            ),
            InstanceKind::Swas => {
                return Err(CloudError::Unsupported(
                    "腾讯云不支持 SWAS 实例类型，请使用 CVM 或 Lighthouse".into(),
                ));
            }
        };

        let api_action = match action {
            InstanceAction::Start => "StartInstances",
            InstanceAction::Stop => "StopInstances",
            InstanceAction::Reboot => "RebootInstances",
        };

        let mut req_ids = Vec::new();
        for chunk in instance_ids.chunks(100) {
            let payload = serde_json::json!({ "InstanceIds": chunk }).to_string();
            let body = crate::http::retry_chunk_on_throttle(|| {
                self.call_tc3(
                    &url,
                    &host,
                    service,
                    api_action,
                    version,
                    Some(region),
                    cred,
                    &payload,
                    &format!("{}:{}", prefix, api_action),
                )
            })?;
            if let Some(rid) = body["Response"]["RequestId"].as_str() {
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
                "已提交腾讯云 {} {} 请求（{} 台）",
                prefix.to_ascii_uppercase(),
                action.as_str(),
                instance_ids.len()
            ),
        })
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

        // 1. 先通过 CVM DescribeInstances 查询实例绑定的安全组 ID 列表
        let (cvm_url, cvm_host) = self.cvm_region_target(region);
        let cvm_payload = serde_json::json!({ "InstanceIds": [inst_id] }).to_string();
        let cvm_body = self.call_tc3(
            &cvm_url,
            &cvm_host,
            "cvm",
            "DescribeInstances",
            "2017-03-12",
            Some(region),
            cred,
            &cvm_payload,
            "cvm:DescribeInstances",
        )?;

        let mut sg_ids = Vec::new();
        if let Some(arr) = cvm_body["Response"]["InstanceSet"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|inst| inst["SecurityGroupIds"].as_array())
        {
            for item in arr {
                if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !sg_ids.iter().any(|x| x == id) {
                        sg_ids.push(id.to_string());
                    }
                }
            }
        }
        if sg_ids.is_empty() {
            return Ok(Vec::new());
        }

        // 2. 补充安全组名称与描述元数据（若非鉴权/限流错误且接口未返回则降级使用 ID）
        let (vpc_url, vpc_host) = self.vpc_target();
        let mut sg_meta: HashMap<String, (String, String)> = HashMap::new();
        let meta_payload = serde_json::json!({ "SecurityGroupIds": sg_ids }).to_string();
        match self.call_tc3(
            &vpc_url,
            &vpc_host,
            "vpc",
            "DescribeSecurityGroups",
            "2017-03-12",
            Some(region),
            cred,
            &meta_payload,
            "vpc:DescribeSecurityGroups",
        ) {
            Ok(meta_body) => {
                if let Some(set) = meta_body["Response"]["SecurityGroupSet"].as_array() {
                    for sg in set {
                        let id = sg["SecurityGroupId"].as_str().unwrap_or("").trim();
                        if !id.is_empty() {
                            let name = sg["SecurityGroupName"].as_str().unwrap_or(id).trim();
                            let desc = sg["SecurityGroupDesc"].as_str().unwrap_or("").trim();
                            sg_meta.insert(id.to_string(), (name.to_string(), desc.to_string()));
                        }
                    }
                }
            }
            Err(err)
                if matches!(
                    err,
                    CloudError::Auth(_)
                        | CloudError::Permission { .. }
                        | CloudError::Throttled(_)
                        | CloudError::Network(_)
                ) =>
            {
                return Err(err);
            }
            Err(_) => {}
        }

        // 3. 逐个查询安全组策略规则（Ingress / Egress）
        let mut groups = Vec::with_capacity(sg_ids.len());
        for sg_id in sg_ids {
            let pol_payload = serde_json::json!({ "SecurityGroupId": sg_id }).to_string();
            let pol_body = self.call_tc3(
                &vpc_url,
                &vpc_host,
                "vpc",
                "DescribeSecurityGroupPolicies",
                "2017-03-12",
                Some(region),
                cred,
                &pol_payload,
                "vpc:DescribeSecurityGroupPolicies",
            )?;
            let policy_set = &pol_body["Response"]["SecurityGroupPolicySet"];
            let mut rules = Vec::new();
            parse_tc_policy_list(&policy_set["Ingress"], "ingress", &mut rules);
            parse_tc_policy_list(&policy_set["Egress"], "egress", &mut rules);

            let (name, description) = sg_meta
                .get(&sg_id)
                .cloned()
                .unwrap_or_else(|| (sg_id.clone(), String::new()));

            groups.push(SecurityGroup {
                id: sg_id,
                name,
                description,
                rules,
            });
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
        let (vpc_url, vpc_host) = self.vpc_target();
        let payload = build_tc_sg_policy_payload(req, true)?;
        let body = self.call_tc3(
            &vpc_url,
            &vpc_host,
            "vpc",
            "CreateSecurityGroupPolicies",
            "2017-03-12",
            Some(region),
            cred,
            &payload,
            "vpc:CreateSecurityGroupPolicies",
        )?;
        let request_id = body["Response"]["RequestId"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id,
            message: format!(
                "已放行腾讯云安全组 {} 入站规则",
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
        let (vpc_url, vpc_host) = self.vpc_target();
        let payload = build_tc_sg_policy_payload(req, false)?;
        let body = self.call_tc3(
            &vpc_url,
            &vpc_host,
            "vpc",
            "DeleteSecurityGroupPolicies",
            "2017-03-12",
            Some(region),
            cred,
            &payload,
            "vpc:DeleteSecurityGroupPolicies",
        )?;
        let request_id = body["Response"]["RequestId"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id,
            message: format!(
                "已撤销腾讯云安全组 {} 入站规则",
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
        let (cbs_url, cbs_host) = self.cbs_target();
        let limit: usize = 100;
        let mut disks = Vec::new();
        let inst_filter = instance_id.trim();

        for page in 0..MAX_CLOUD_PAGES {
            let offset = page * limit;
            let payload = if inst_filter.is_empty() {
                serde_json::json!({ "Offset": offset, "Limit": limit }).to_string()
            } else {
                serde_json::json!({
                    "Offset": offset,
                    "Limit": limit,
                    "Filters": [{ "Name": "instance-id", "Values": [inst_filter] }]
                })
                .to_string()
            };

            let body = self.call_tc3(
                &cbs_url,
                &cbs_host,
                "cbs",
                "DescribeDisks",
                "2017-03-12",
                Some(region),
                cred,
                &payload,
                "cbs:DescribeDisks",
            )?;

            let batch_len = body["Response"]["DiskSet"]
                .as_array()
                .map(|arr| {
                    for d in arr {
                        disks.push(parse_cbs_disk(d, region));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["Response"]["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < limit || (total_count > 0 && disks.len() >= total_count) {
                return Ok(disks);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Tencent,
            "cbs:DescribeDisks",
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
        let (cbs_url, cbs_host) = self.cbs_target();
        let mut req_obj = serde_json::json!({ "DiskId": did });
        if !name.trim().is_empty() {
            req_obj["SnapshotName"] = serde_json::Value::String(name.trim().to_string());
        }
        let payload = req_obj.to_string();
        let body = self.call_tc3(
            &cbs_url,
            &cbs_host,
            "cbs",
            "CreateSnapshot",
            "2017-03-12",
            Some(region),
            cred,
            &payload,
            "cbs:CreateSnapshot",
        )?;
        let snapshot_id = body["Response"]["SnapshotId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(did)
            .to_string();
        let request_id = body["Response"]["RequestId"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snapshot_id.clone()],
            request_id,
            message: format!("已为腾讯云云盘 {} 创建快照 {}", did, snapshot_id),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let (cbs_url, cbs_host) = self.cbs_target();
        let limit: usize = 100;
        let mut snapshots = Vec::new();
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());

        for page in 0..MAX_CLOUD_PAGES {
            let offset = page * limit;
            let payload = if let Some(did) = disk_filter {
                serde_json::json!({
                    "Offset": offset,
                    "Limit": limit,
                    "Filters": [{ "Name": "disk-id", "Values": [did] }]
                })
                .to_string()
            } else {
                serde_json::json!({ "Offset": offset, "Limit": limit }).to_string()
            };

            let body = self.call_tc3(
                &cbs_url,
                &cbs_host,
                "cbs",
                "DescribeSnapshots",
                "2017-03-12",
                Some(region),
                cred,
                &payload,
                "cbs:DescribeSnapshots",
            )?;

            let batch_len = body["Response"]["SnapshotSet"]
                .as_array()
                .map(|arr| {
                    for s in arr {
                        snapshots.push(parse_cbs_snapshot(s, region));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["Response"]["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < limit || (total_count > 0 && snapshots.len() >= total_count) {
                return Ok(snapshots);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Tencent,
            "cbs:DescribeSnapshots",
        ))
    }

    fn get_billing_summary(&self, cred: &AccountCredential) -> Result<BillingSummary, CloudError> {
        let (url, host) = self.billing_target();
        let body = self.call_tc3(
            &url,
            &host,
            "billing",
            "DescribeAccountBalance",
            "2018-07-09",
            None,
            cred,
            "{}",
            "finance:DescribeAccountBalance",
        )?;
        parse_tc_billing_summary(&body, cred)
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
        let period = if win <= 120 { 60 } else { 300 };
        let end = chrono::Utc::now();
        let start = end - chrono::Duration::minutes(i64::from(win));
        let start_iso = start.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let end_iso = end.format("%Y-%m-%dT%H:%M:%SZ").to_string();

        let window = (period, start_iso.as_str(), end_iso.as_str());
        let cpu_vals = self.fetch_cvm_monitor_values(cred, region, inst_id, "CPUUsage", window)?;
        let in_mbps =
            self.fetch_cvm_monitor_values(cred, region, inst_id, "WanIntraffic", window)?;
        let out_mbps =
            self.fetch_cvm_monitor_values(cred, region, inst_id, "WanOuttraffic", window)?;

        let (cpu_avg_percent, cpu_max_percent) = summarize_samples(&cpu_vals);
        let net_in_kbps = summarize_samples(&in_mbps).0.map(|mbps| mbps * 1000.0);
        let net_out_kbps = summarize_samples(&out_mbps).0.map(|mbps| mbps * 1000.0);

        Ok(InstanceMetrics {
            instance_id: inst_id.to_string(),
            region: region.to_string(),
            window_minutes: win,
            cpu_avg_percent,
            cpu_max_percent,
            net_in_kbps,
            net_out_kbps,
            collected_at: current_synced_at(),
        })
    }
}

fn parse_tc_billing_summary(
    body: &serde_json::Value,
    cred: &AccountCredential,
) -> Result<BillingSummary, CloudError> {
    let resp = &body["Response"];
    // 腾讯云 DescribeAccountBalance 返回金额字段单位均为“分”（cents），需除以 100 换算为元
    let balance_cents = parse_json_f64(&resp["Balance"])
        .or_else(|| parse_json_f64(&resp["RealBalance"]))
        .or_else(|| parse_json_f64(&resp["CashAccountBalance"]));

    let Some(cents) = balance_cents else {
        return Err(CloudError::Api {
            code: "InvalidResponse".into(),
            message: "腾讯云 DescribeAccountBalance 未返回有效的余额字段".into(),
            request_id: resp["RequestId"].as_str().map(str::to_string),
        });
    };

    let currency = resp["Currency"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CNY")
        .to_string();

    let mut notes = Vec::new();
    if let Some(present) = parse_json_f64(&resp["PresentAccountBalance"]) {
        if present > 0.0 {
            notes.push(format!("赠送余额: {:.2}", present / 100.0));
        }
    }
    if let Some(credit) = parse_json_f64(&resp["CreditBalance"]) {
        if credit > 0.0 {
            notes.push(format!("信用额度可用: {:.2}", credit / 100.0));
        }
    }
    if let Some(freeze) = parse_json_f64(&resp["FreezeAmount"]) {
        if freeze > 0.0 {
            notes.push(format!("冻结金额: {:.2}", freeze / 100.0));
        }
    }
    if let Some(owe) = parse_json_f64(&resp["OweAmount"]) {
        if owe > 0.0 {
            notes.push(format!("欠费金额: {:.2}", owe / 100.0));
        }
    }

    Ok(BillingSummary {
        account_id: cred.account_id.clone(),
        currency,
        available_balance: Some(cents / 100.0),
        month_spend: None,
        updated_at: current_synced_at(),
        note: notes.join("，"),
    })
}

fn parse_tc_monitor_values(body: &serde_json::Value) -> Vec<f64> {
    let mut values = Vec::new();
    if let Some(points) = body["Response"]["DataPoints"].as_array() {
        for dp in points {
            if let Some(vals) = dp["Values"].as_array() {
                for v in vals {
                    if let Some(num) = parse_json_f64(v) {
                        values.push(num);
                    }
                }
            }
        }
    }
    values
}

fn build_tc_sg_policy_payload(
    req: &IngressRuleRequest,
    include_description_and_index: bool,
) -> Result<String, CloudError> {
    let sg_id = req.security_group_id.trim();
    if sg_id.is_empty() {
        return Err(CloudError::Unsupported("安全组 ID 不能为空".into()));
    }
    let proto_lower = normalize_ingress_protocol(&req.protocol)?;
    let proto = proto_lower.to_ascii_uppercase();
    let ports = parse_port_range_for_protocol(proto_lower, &req.port_range)?;
    let port_str = match ports {
        Some((s, e)) if s == e => s.to_string(),
        Some((s, e)) => format!("{}-{}", s, e),
        None => "ALL".to_string(),
    };
    let cidr = normalize_ipv4_cidr(&req.cidr)?;

    let mut rule = serde_json::json!({
        "Protocol": proto,
        "CidrBlock": cidr,
        "Action": "ACCEPT",
    });
    // 腾讯云安全组规范中 ICMP 协议与 Port 参数互斥，禁止传递 "Port"
    if proto_lower != "icmp" {
        rule["Port"] = serde_json::Value::String(port_str);
    }
    if include_description_and_index {
        rule["PolicyIndex"] = serde_json::json!(0);
        if !req.description.trim().is_empty() {
            rule["PolicyDescription"] =
                serde_json::Value::String(req.description.trim().to_string());
        }
    }

    Ok(serde_json::json!({
        "SecurityGroupId": sg_id,
        "SecurityGroupPolicySet": {
            "Ingress": [rule]
        }
    })
    .to_string())
}

fn parse_tc_policy_list(
    arr_val: &serde_json::Value,
    direction: &str,
    out: &mut Vec<SecurityGroupRule>,
) {
    let Some(arr) = arr_val.as_array() else {
        return;
    };
    for p in arr {
        let cidr = p["CidrBlock"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| p["Ipv6CidrBlock"].as_str().filter(|s| !s.trim().is_empty()))
            .or_else(|| {
                p["SecurityGroupId"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or("")
            .trim()
            .to_string();

        out.push(SecurityGroupRule {
            direction: direction.to_string(),
            protocol: p["Protocol"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase(),
            port_range: p["Port"].as_str().unwrap_or("").trim().to_string(),
            cidr,
            policy: p["Action"]
                .as_str()
                .unwrap_or("accept")
                .trim()
                .to_ascii_lowercase(),
            description: p["PolicyDescription"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string(),
        });
    }
}

fn parse_cbs_disk(d: &serde_json::Value, region: &str) -> CloudDisk {
    let usage = d["DiskUsage"].as_str().unwrap_or("").trim();
    let disk_type = match usage.to_ascii_uppercase().as_str() {
        "SYSTEM_DISK" => "system".to_string(),
        "DATA_DISK" => "data".to_string(),
        other => other.to_ascii_lowercase(),
    };
    CloudDisk {
        disk_id: d["DiskId"].as_str().unwrap_or("").trim().to_string(),
        name: d["DiskName"].as_str().unwrap_or("").trim().to_string(),
        size_gb: d["DiskSize"].as_u64().unwrap_or(0),
        category: d["DiskType"].as_str().unwrap_or("").trim().to_string(),
        disk_type,
        status: d["DiskState"].as_str().unwrap_or("").trim().to_string(),
        instance_id: d["InstanceId"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
        zone: d["Placement"]["Zone"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        encrypted: d["Encrypt"].as_bool().unwrap_or(false),
    }
}

fn parse_cbs_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    let progress = match &s["Percent"] {
        serde_json::Value::Number(n) => format!("{}%", n),
        serde_json::Value::String(st) => {
            let t = st.trim();
            if t.is_empty() || t.ends_with('%') {
                t.to_string()
            } else {
                format!("{}%", t)
            }
        }
        _ => String::new(),
    };
    CloudSnapshot {
        snapshot_id: s["SnapshotId"].as_str().unwrap_or("").trim().to_string(),
        name: s["SnapshotName"].as_str().unwrap_or("").trim().to_string(),
        disk_id: s["DiskId"].as_str().unwrap_or("").trim().to_string(),
        size_gb: s["DiskSize"].as_u64().unwrap_or(0),
        status: s["SnapshotState"].as_str().unwrap_or("").trim().to_string(),
        progress,
        created_at: s["CreateTime"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
    }
}

fn should_degrade_lighthouse_error(err: &CloudError) -> bool {
    match err {
        CloudError::Permission { .. } | CloudError::Unsupported(_) => true,
        CloudError::Api { code, .. } => {
            let lower = code.to_ascii_lowercase();
            lower.contains("unsupported")
                || lower.contains("regionnotsupport")
                || lower.contains("invalidparametervalue.region")
                || lower.contains("unauthorized")
        }
        _ => false,
    }
}

fn parse_tencent_tags(inst: &serde_json::Value) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    if let Some(arr) = inst["Tags"].as_array() {
        for tag in arr {
            let k = tag["Key"].as_str().unwrap_or("").trim();
            let v = tag["Value"].as_str().unwrap_or("").trim();
            if !k.is_empty() {
                tags.insert(k.to_string(), v.to_string());
            }
        }
    }
    tags
}

fn parse_cvm_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let public_ip = inst["PublicIpAddresses"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let private_ip = inst["PrivateIpAddresses"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Tencent,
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
        os: inst["OsName"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("linux")
            .trim()
            .to_string(),
        status: inst["InstanceState"]
            .as_str()
            .unwrap_or("unknown")
            .trim()
            .to_string(),
        instance_type: inst["InstanceType"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        zone: inst["Placement"]["Zone"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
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
        tags: parse_tencent_tags(inst),
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn parse_lighthouse_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let public_ip = inst["PublicAddresses"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let private_ip = inst["PrivateAddresses"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Tencent,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id: inst["InstanceId"].as_str().unwrap_or("").trim().to_string(),
        kind: InstanceKind::Lighthouse,
        name: inst["InstanceName"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        public_ip,
        private_ip,
        os: inst["OsName"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("linux")
            .trim()
            .to_string(),
        status: inst["InstanceState"]
            .as_str()
            .unwrap_or("unknown")
            .trim()
            .to_string(),
        instance_type: inst["BundleId"].as_str().unwrap_or("").trim().to_string(),
        zone: inst["Zone"].as_str().unwrap_or("").trim().to_string(),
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
        tags: parse_tencent_tags(inst),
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
            account_id: "acc-tc".into(),
            account_name: "tc-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Tencent,
            access_key_id: "AKID_TC_TEST".into(),
            access_key_secret: "SECRET_TC_TEST".into(),
            extra: serde_json::json!({}),
        }
    }

    fn spawn_tc_mock<F>(handler: F) -> String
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
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (status, body) = handler(&req);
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
    fn tencent_verify_cvm_lighthouse_and_action_work() {
        let mock_url = spawn_tc_mock(|req| {
            let lower = req.to_ascii_lowercase();
            if lower.contains("x-tc-action: getcalleridentity") {
                (
                    200,
                    r#"{"Response":{"AccountId":"1000262123","Arn":"qcs::cam::uin/1000262123:uin/1000262123","RequestId":"tc-sts-1"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: describeregions") {
                (
                    200,
                    r#"{"Response":{"RegionSet":[{"Region":"ap-guangzhou","RegionName":"华南地区(广州)"}],"RequestId":"tc-reg-1"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: describeinstances")
                && lower.contains("x-tc-version: 2017-03-12")
            {
                (
                    200,
                    r#"{"Response":{"TotalCount":1,"InstanceSet":[{"InstanceId":"ins-cvm1","InstanceName":"cvm-web","OsName":"CentOS 7","InstanceState":"RUNNING","InstanceType":"S5.MEDIUM4","Placement":{"Zone":"ap-guangzhou-3"},"InstanceChargeType":"POSTPAID_BY_HOUR","PublicIpAddresses":["119.29.1.2"],"PrivateIpAddresses":["10.0.1.2"],"Tags":[{"Key":"team","Value":"ops"}]}],"RequestId":"tc-cvm-1"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: describeinstances")
                && lower.contains("x-tc-version: 2020-03-24")
            {
                (
                    200,
                    r#"{"Response":{"TotalCount":1,"InstanceSet":[{"InstanceId":"lhins-1","InstanceName":"lh-blog","OsName":"Ubuntu 22.04","InstanceState":"RUNNING","BundleId":"bundle_starter","Zone":"ap-guangzhou-3","PublicAddresses":["129.204.1.1"],"PrivateAddresses":["10.0.2.2"]}],"RequestId":"tc-lh-1"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: rebootinstances") {
                (200, r#"{"Response":{"RequestId":"tc-reboot-9"}}"#.into())
            } else {
                (
                    200,
                    r#"{"Response":{"Error":{"Code":"AuthFailure.UnauthorizedOperation","Message":"denied"},"RequestId":"tc-err"}}"#.into(),
                )
            }
        });

        let driver = TencentDriver::with_endpoints(
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred();

        assert_eq!(driver.verify(&cred).unwrap().account_id, "1000262123");
        assert_eq!(driver.list_regions(&cred).unwrap()[0].id, "ap-guangzhou");

        let cvms = driver.list_instances(&cred, "ap-guangzhou").unwrap();
        assert_eq!(cvms.len(), 1);
        assert_eq!(cvms[0].kind, InstanceKind::Vm);
        assert_eq!(cvms[0].zone, "ap-guangzhou-3");

        let lhs = driver
            .list_lightweight_instances(&cred, "ap-guangzhou")
            .unwrap();
        assert_eq!(lhs.len(), 1);
        assert_eq!(lhs[0].kind, InstanceKind::Lighthouse);
        assert_eq!(lhs[0].instance_type, "bundle_starter");

        let op = driver
            .instance_action(
                &cred,
                "ap-guangzhou",
                InstanceKind::Lighthouse,
                &["lhins-1".into()],
                InstanceAction::Reboot,
            )
            .unwrap();
        assert_eq!(op.request_id, "tc-reboot-9");
    }

    #[test]
    fn tencent_lighthouse_unauthorized_degrades_gracefully() {
        let mock_url = spawn_tc_mock(|_req| {
            (
                200,
                r#"{"Response":{"Error":{"Code":"AuthFailure.UnauthorizedOperation","Message":"no lighthouse permission"},"RequestId":"tc-lh-403"}}"#.into(),
            )
        });
        let driver = TencentDriver::with_endpoints(None, None, Some(mock_url));
        let res = driver
            .list_lightweight_instances(&test_cred(), "ap-guangzhou")
            .unwrap();
        assert!(res.is_empty());
    }

    #[test]
    fn tencent_security_groups_cbs_disks_and_snapshots_work() {
        let mock_url = spawn_tc_mock(|req| {
            let lower = req.to_ascii_lowercase();
            if lower.contains("x-tc-action: describeinstances") {
                (
                    200,
                    r#"{"Response":{"InstanceSet":[{"InstanceId":"ins-cvm1","SecurityGroupIds":["sg-tc-1"]}],"RequestId":"tc-ins"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: describesecuritygroups") {
                (
                    200,
                    r#"{"Response":{"SecurityGroupSet":[{"SecurityGroupId":"sg-tc-1","SecurityGroupName":"prod-ssh","SecurityGroupDesc":"ssh sg"}],"RequestId":"tc-sg-meta"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: describesecuritygrouppolicies") {
                (
                    200,
                    r#"{"Response":{"SecurityGroupPolicySet":{"Version":"1","Ingress":[{"Protocol":"TCP","Port":"22","CidrBlock":"203.0.113.8/32","Action":"ACCEPT","PolicyDescription":"temp"}],"Egress":[{"Protocol":"ALL","Port":"ALL","CidrBlock":"0.0.0.0/0","Action":"ACCEPT"}]},"RequestId":"tc-sg-pol"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: createsecuritygrouppolicies") {
                assert!(req.contains("\"Port\":\"22\""));
                (200, r#"{"Response":{"RequestId":"tc-sg-create"}}"#.into())
            } else if lower.contains("x-tc-action: deletesecuritygrouppolicies") {
                (200, r#"{"Response":{"RequestId":"tc-sg-del"}}"#.into())
            } else if lower.contains("x-tc-action: describedisks") {
                (
                    200,
                    r#"{"Response":{"TotalCount":1,"DiskSet":[{"DiskId":"disk-tc-1","DiskName":"sys","DiskSize":50,"DiskType":"CLOUD_PREMIUM","DiskUsage":"SYSTEM_DISK","DiskState":"ATTACHED","InstanceId":"ins-cvm1","Placement":{"Zone":"ap-guangzhou-3"},"Encrypt":false}],"RequestId":"tc-cbs-disks"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: createsnapshot") {
                (
                    200,
                    r#"{"Response":{"SnapshotId":"snap-tc-1","RequestId":"tc-cbs-snap-create"}}"#
                        .into(),
                )
            } else if lower.contains("x-tc-action: describesnapshots") {
                (
                    200,
                    r#"{"Response":{"TotalCount":1,"SnapshotSet":[{"SnapshotId":"snap-tc-1","SnapshotName":"before-deploy","DiskId":"disk-tc-1","DiskSize":50,"SnapshotState":"NORMAL","Percent":100,"CreateTime":"2026-12-04 12:00:00"}],"RequestId":"tc-cbs-snaps"}}"#.into(),
                )
            } else {
                (
                    400,
                    r#"{"Response":{"Error":{"Code":"Unknown","Message":"Unexpected"},"RequestId":"tc-err"}}"#.into(),
                )
            }
        });

        let driver = TencentDriver::with_all_endpoints(
            None,
            Some(mock_url.clone()),
            None,
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred();
        assert!(driver.capabilities().security_groups);
        assert!(driver.capabilities().snapshots);

        let sgs = driver
            .list_security_groups(&cred, "ap-guangzhou", "ins-cvm1")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].name, "prod-ssh");
        assert_eq!(sgs[0].rules.len(), 2);
        assert_eq!(sgs[0].rules[0].cidr, "203.0.113.8/32");

        let req = IngressRuleRequest {
            security_group_id: "sg-tc-1".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.8".into(),
            description: "temp".into(),
            ttl_minutes: Some(15),
            instance_id: String::new(),
            remote_rule_id: None,
        };
        assert_eq!(
            driver
                .authorize_ingress(&cred, "ap-guangzhou", &req)
                .unwrap()
                .request_id,
            "tc-sg-create"
        );
        assert_eq!(
            driver
                .revoke_ingress(&cred, "ap-guangzhou", &req)
                .unwrap()
                .request_id,
            "tc-sg-del"
        );

        // all / icmp 协议即使传入默认端口 22 也应规范为 Port="ALL"
        let all_payload = build_tc_sg_policy_payload(
            &IngressRuleRequest {
                security_group_id: "sg-tc-1".into(),
                protocol: "all".into(),
                port_range: "22".into(),
                cidr: "203.0.113.8".into(),
                description: String::new(),
                ttl_minutes: None,
                instance_id: String::new(),
                remote_rule_id: None,
            },
            true,
        )
        .unwrap();
        assert!(all_payload.contains("\"Protocol\":\"ALL\""));
        assert!(all_payload.contains("\"Port\":\"ALL\""));

        let disks = driver
            .list_disks(&cred, "ap-guangzhou", "ins-cvm1")
            .unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_id, "disk-tc-1");
        assert_eq!(disks[0].disk_type, "system");
        assert_eq!(disks[0].category, "CLOUD_PREMIUM");

        let snap_op = driver
            .create_snapshot(&cred, "ap-guangzhou", "disk-tc-1", "before-deploy")
            .unwrap();
        assert_eq!(snap_op.instance_ids, vec!["snap-tc-1"]);

        let snaps = driver
            .list_snapshots(&cred, "ap-guangzhou", Some("disk-tc-1"))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].progress, "100%");
    }

    #[test]
    fn tencent_billing_and_monitor_metrics_work_with_redacted_errors() {
        let mock_url = spawn_tc_mock(|req| {
            let lower = req.to_ascii_lowercase();
            if lower.contains("x-tc-action: describeaccountbalance") {
                (
                    200,
                    r#"{"Response":{"Balance":125050,"RealBalance":125050,"PresentAccountBalance":5000,"FreezeAmount":1000,"OweAmount":0,"CreditBalance":20000,"RequestId":"tc-bill-1"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: getmonitordata")
                && req.contains("\"MetricName\":\"CPUUsage\"")
            {
                (
                    200,
                    r#"{"Response":{"MetricName":"CPUUsage","DataPoints":[{"Dimensions":[{"Name":"InstanceId","Value":"ins-cvm1"}],"Timestamps":[1700000000,1700000060],"Values":[18.0,42.0]}],"RequestId":"tc-mon-cpu"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: getmonitordata")
                && req.contains("\"MetricName\":\"WanIntraffic\"")
            {
                (
                    200,
                    r#"{"Response":{"MetricName":"WanIntraffic","DataPoints":[{"Dimensions":[{"Name":"InstanceId","Value":"ins-cvm1"}],"Timestamps":[1700000000],"Values":[1.5]}],"RequestId":"tc-mon-in"}}"#.into(),
                )
            } else if lower.contains("x-tc-action: getmonitordata")
                && req.contains("\"MetricName\":\"WanOuttraffic\"")
            {
                (
                    200,
                    r#"{"Response":{"MetricName":"WanOuttraffic","DataPoints":[{"Dimensions":[{"Name":"InstanceId","Value":"ins-cvm1"}],"Timestamps":[1700000000],"Values":[3.25]}],"RequestId":"tc-mon-out"}}"#.into(),
                )
            } else {
                (
                    200,
                    r#"{"Response":{"Error":{"Code":"AuthFailure.SignatureFailure","Message":"bad sig SECRET_TC_TEST AKID_TC_TEST"},"RequestId":"tc-err-sig"}}"#.into(),
                )
            }
        });

        let driver = TencentDriver::with_full_endpoints(
            None,
            None,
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
        assert_eq!(billing.account_id, "acc-tc");
        assert_eq!(billing.currency, "CNY");
        assert!((billing.available_balance.unwrap() - 1250.50).abs() < 1e-6);
        assert!(billing.month_spend.is_none());
        assert!(billing.note.contains("赠送余额: 50.00"));
        assert!(billing.note.contains("冻结金额: 10.00"));

        let metrics = driver
            .get_instance_metrics(&cred, "ap-guangzhou", "ins-cvm1", 15)
            .unwrap();
        assert_eq!(metrics.instance_id, "ins-cvm1");
        assert_eq!(metrics.region, "ap-guangzhou");
        assert_eq!(metrics.window_minutes, 15);
        assert!((metrics.cpu_avg_percent.unwrap() - 30.0).abs() < 1e-6);
        assert!((metrics.cpu_max_percent.unwrap() - 42.0).abs() < 1e-6);
        assert!((metrics.net_in_kbps.unwrap() - 1500.0).abs() < 1e-6);
        assert!((metrics.net_out_kbps.unwrap() - 3250.0).abs() < 1e-6);

        // 验证错误映射与密钥脱敏
        let err_url = spawn_tc_mock(|_| {
            (
                200,
                r#"{"Response":{"Error":{"Code":"RequestLimitExceeded","Message":"throttled SECRET_TC_TEST AKID_TC_TEST"},"RequestId":"tc-429"}}"#.into(),
            )
        });
        let err_driver = TencentDriver::with_full_endpoints(
            None,
            None,
            None,
            None,
            None,
            Some(err_url.clone()),
            Some(err_url),
        );
        let bill_err = err_driver.get_billing_summary(&cred).unwrap_err();
        assert!(bill_err.is_throttled());
        assert!(!bill_err.to_string().contains("SECRET_TC_TEST"));
        assert!(!bill_err.to_string().contains("AKID_TC_TEST"));

        let metric_err = err_driver
            .get_instance_metrics(&cred, "ap-guangzhou", "ins-cvm1", 15)
            .unwrap_err();
        assert!(metric_err.is_throttled());
        assert!(!metric_err.to_string().contains("SECRET_TC_TEST"));
    }
}
