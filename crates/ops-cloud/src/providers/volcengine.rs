//! 火山引擎驱动实现（STS、ECS、VPC 安全组、EBS 云盘与快照）。

use super::{current_synced_at, map_provider_error, pagination_limit_error, MAX_CLOUD_PAGES};
use crate::driver::CloudDriver;
use crate::http::{get_text, redact_secrets, truncate_utf8_chars};
use crate::model::{
    normalize_ingress_protocol, normalize_ipv4_cidr, parse_port_range_for_protocol,
    validate_cloud_region, AccountCredential, AccountIdentity, Capabilities, CloudDisk, CloudError,
    CloudInstance, CloudSnapshot, IngressRuleRequest, InstanceAction, InstanceKind, OpResult,
    ProviderKind, Region, SecurityGroup, SecurityGroupRule,
};
use crate::signer::volcengine::build_volcengine_request;
use std::collections::BTreeMap;

/// 火山引擎多云驱动。
#[derive(Debug, Clone, Default)]
pub struct VolcengineDriver {
    sts_endpoint_override: Option<String>,
    ecs_endpoint_override: Option<String>,
    vpc_endpoint_override: Option<String>,
    ebs_endpoint_override: Option<String>,
}

impl VolcengineDriver {
    /// 创建使用火山引擎官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoints(
        sts: Option<String>,
        ecs: Option<String>,
        vpc: Option<String>,
        ebs: Option<String>,
    ) -> Self {
        Self {
            sts_endpoint_override: sts,
            ecs_endpoint_override: ecs,
            vpc_endpoint_override: vpc,
            ebs_endpoint_override: ebs,
        }
    }

    fn endpoint_for_service(&self, service: &str) -> (String, String) {
        let default_host = match service {
            "sts" => "sts.volcengineapi.com",
            _ => "open.volcengineapi.com",
        };
        let override_url = match service {
            "sts" => self.sts_endpoint_override.as_ref(),
            "ecs" => self.ecs_endpoint_override.as_ref(),
            "vpc" => self.vpc_endpoint_override.as_ref(),
            "storage_ebs" => self.ebs_endpoint_override.as_ref(),
            _ => None,
        };
        let url = override_url
            .cloned()
            .unwrap_or_else(|| format!("https://{}", default_host));
        (url, default_host.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    fn call_volcengine(
        &self,
        service: &str,
        region: &str,
        action: &str,
        version: &str,
        extra_params: BTreeMap<String, String>,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<(serde_json::Value, Option<String>), CloudError> {
        let secrets = [cred.access_key_secret.as_str(), cred.access_key_id.as_str()];
        let (base_url, host) = self.endpoint_for_service(service);

        let mut query = extra_params;
        query.insert("Action".to_string(), action.to_string());
        query.insert("Version".to_string(), version.to_string());

        let signed = build_volcengine_request(
            "GET",
            &base_url,
            &host,
            "/",
            region,
            service,
            &query,
            None,
            b"",
            &cred.access_key_id,
            &cred.access_key_secret,
        )?;
        let (status, text) = get_text(&signed.url, signed.headers, &secrets)?;
        let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| CloudError::Api {
            code: format!("HTTP_{}", status),
            message: format!(
                "解析火山引擎响应 JSON 失败 ({}): {}",
                e,
                truncate_utf8_chars(&redact_secrets(&text, &secrets), 200)
            ),
            request_id: None,
        })?;

        let meta = &body["ResponseMetadata"];
        let req_id = meta["RequestId"]
            .as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if status >= 400 || meta["Error"].is_object() {
            let code = meta["Error"]["Code"]
                .as_str()
                .or_else(|| meta["Error"]["CodeN"].as_str())
                .unwrap_or("")
                .trim();
            let msg = meta["Error"]["Message"]
                .as_str()
                .map(|m| redact_secrets(m, &secrets))
                .unwrap_or_else(|| "未知错误".to_string());
            return Err(map_provider_error(
                ProviderKind::Volcengine,
                status,
                code,
                &msg,
                req_id,
                action_hint,
            ));
        }

        Ok((body, req_id))
    }
}

impl CloudDriver for VolcengineDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Volcengine
    }

    fn capabilities(&self) -> Capabilities {
        ProviderKind::Volcengine.capabilities()
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let (body, req_id) = self.call_volcengine(
            "sts",
            "cn-beijing",
            "GetCallerIdentity",
            "2018-01-01",
            BTreeMap::new(),
            cred,
            "sts:GetCallerIdentity",
        )?;
        let res = &body["Result"];
        let account_id = match &res["AccountId"] {
            serde_json::Value::String(s) => s.trim().to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if account_id.is_empty() {
            return Err(CloudError::Api {
                code: "InvalidResponse".into(),
                message: "火山引擎 STS GetCallerIdentity 响应中未解析到 AccountId".into(),
                request_id: req_id,
            });
        }
        let display_name = res["Trn"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                res["IdentityType"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or(&account_id)
            .trim()
            .to_string();
        Ok(AccountIdentity {
            account_id,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let (body, _) = self.call_volcengine(
            "ecs",
            "cn-beijing",
            "DescribeRegions",
            "2020-04-01",
            BTreeMap::new(),
            cred,
            "ecs:DescribeRegions",
        )?;
        let mut regions = Vec::new();
        if let Some(arr) = body["Result"]["Regions"].as_array() {
            for item in arr {
                let id = item["RegionId"].as_str().unwrap_or("").trim();
                if id.is_empty() || validate_cloud_region(id).is_err() {
                    continue;
                }
                let name = item["RegionName"]
                    .as_str()
                    .or_else(|| item["LocalName"].as_str())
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
        let synced_at = current_synced_at();
        let mut instances = Vec::new();
        let mut next_token: Option<String> = None;
        let mut seen_tokens = std::collections::HashSet::new();

        for _page in 0..MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("MaxResults".into(), "100".into());
            if let Some(ref tok) = next_token {
                params.insert("NextToken".into(), tok.clone());
            }

            let (body, _) = self.call_volcengine(
                "ecs",
                region,
                "DescribeInstances",
                "2020-04-01",
                params,
                cred,
                "ecs:DescribeInstances",
            )?;

            if let Some(arr) = body["Result"]["Instances"].as_array() {
                for inst in arr {
                    instances.push(parse_volc_instance(inst, cred, region, &synced_at));
                }
            }

            next_token = body["Result"]["NextToken"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref tok) = next_token {
                if !seen_tokens.insert(tok.clone()) {
                    return Err(CloudError::Api {
                        code: "DuplicatePaginationToken".into(),
                        message:
                            "火山引擎 DescribeInstances 分页返回重复 NextToken，已中止避免死循环"
                                .into(),
                        request_id: None,
                    });
                }
            } else {
                return Ok(instances);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Volcengine,
            "ecs:DescribeInstances",
        ))
    }

    fn list_lightweight_instances(
        &self,
        _cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        Ok(Vec::new())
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
        if kind != InstanceKind::Vm {
            return Err(CloudError::Unsupported(format!(
                "火山引擎当前仅支持标准 ECS (vm) 实例操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let api_action = match action {
            InstanceAction::Start => "StartInstances",
            InstanceAction::Stop => "StopInstances",
            InstanceAction::Reboot => "RebootInstances",
        };
        let mut req_ids = Vec::new();
        for chunk in instance_ids.chunks(100) {
            let mut params = BTreeMap::new();
            for (idx, id) in chunk.iter().enumerate() {
                params.insert(format!("InstanceIds.{}", idx + 1), id.clone());
            }
            let (body, req_id) = crate::http::retry_chunk_on_throttle(|| {
                self.call_volcengine(
                    "ecs",
                    region,
                    api_action,
                    "2020-04-01",
                    params.clone(),
                    cred,
                    &format!("ecs:{}", api_action),
                )
            })?;
            if let Some(op_details) = body["Result"]["OperationDetails"].as_array() {
                let errors: Vec<String> = op_details
                    .iter()
                    .filter_map(|d| {
                        let err = &d["Error"];
                        if err.is_object() {
                            let id = d["InstanceId"].as_str().unwrap_or("");
                            let code = err["Code"].as_str().unwrap_or("");
                            let msg = err["Message"].as_str().unwrap_or("");
                            Some(format!("{}: [{}] {}", id, code, msg))
                        } else {
                            None
                        }
                    })
                    .collect();
                if !errors.is_empty() {
                    let prefix = if errors.len() < chunk.len() {
                        format!("部分实例操作失败 ({}/{}): ", errors.len(), chunk.len())
                    } else {
                        String::new()
                    };
                    return Err(CloudError::Api {
                        code: format!("{}Failed", api_action),
                        message: format!("{}{}", prefix, errors.join("; ")),
                        request_id: req_id,
                    });
                }
            }
            if let Some(rid) = req_id {
                req_ids.push(rid);
            }
        }

        Ok(OpResult {
            action,
            region: region.to_string(),
            instance_ids: instance_ids.to_vec(),
            request_id: req_ids.join(","),
            message: format!(
                "已提交火山引擎 ECS {} 请求（{} 台）",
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

        let mut ins_params = BTreeMap::new();
        ins_params.insert("InstanceIds.1".into(), inst_id.to_string());
        let (ins_body, _) = self.call_volcengine(
            "ecs",
            region,
            "DescribeInstances",
            "2020-04-01",
            ins_params,
            cred,
            "ecs:DescribeInstances",
        )?;

        let mut sg_ids = Vec::new();
        if let Some(inst) = ins_body["Result"]["Instances"]
            .as_array()
            .and_then(|arr| arr.first())
        {
            if let Some(nics) = inst["NetworkInterfaces"].as_array() {
                for nic in nics {
                    if let Some(arr) = nic["SecurityGroupIds"].as_array() {
                        for sg in arr {
                            if let Some(id) = sg.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                if !sg_ids.iter().any(|x| x == id) {
                                    sg_ids.push(id.to_string());
                                }
                            }
                        }
                    }
                }
            }
            if let Some(arr) = inst["SecurityGroupIds"].as_array() {
                for sg in arr {
                    if let Some(id) = sg.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if !sg_ids.iter().any(|x| x == id) {
                            sg_ids.push(id.to_string());
                        }
                    }
                }
            }
        }
        if sg_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut groups = Vec::with_capacity(sg_ids.len());
        for sg_id in sg_ids {
            let mut sg_params = BTreeMap::new();
            sg_params.insert("SecurityGroupId".into(), sg_id.clone());
            let (sg_body, _) = self.call_volcengine(
                "vpc",
                region,
                "DescribeSecurityGroupAttributes",
                "2020-04-01",
                sg_params,
                cred,
                "vpc:DescribeSecurityGroupAttributes",
            )?;
            groups.push(parse_volc_security_group(&sg_body["Result"], &sg_id));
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
        let params = build_volc_sg_ingress_params(req, true)?;
        let (_, req_id) = self.call_volcengine(
            "vpc",
            region,
            "AuthorizeSecurityGroupIngress",
            "2020-04-01",
            params,
            cred,
            "vpc:AuthorizeSecurityGroupIngress",
        )?;
        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id: req_id.unwrap_or_default(),
            message: format!(
                "已放行火山引擎安全组 {} 入站规则",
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
        let params = build_volc_sg_ingress_params(req, false)?;
        let (_, req_id) = self.call_volcengine(
            "vpc",
            region,
            "RevokeSecurityGroupIngress",
            "2020-04-01",
            params,
            cred,
            "vpc:RevokeSecurityGroupIngress",
        )?;
        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id: req_id.unwrap_or_default(),
            message: format!(
                "已撤销火山引擎安全组 {} 入站规则",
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
        let page_size: usize = 100;
        let inst_filter = instance_id.trim();
        let mut disks = Vec::new();

        for page_num in 1..=MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("PageNumber".into(), page_num.to_string());
            params.insert("PageSize".into(), page_size.to_string());
            if !inst_filter.is_empty() {
                params.insert("InstanceId".into(), inst_filter.to_string());
            }

            let (body, _) = self.call_volcengine(
                "storage_ebs",
                region,
                "DescribeVolumes",
                "2020-04-01",
                params,
                cred,
                "storage_ebs:DescribeVolumes",
            )?;

            let batch_len = body["Result"]["Volumes"]
                .as_array()
                .map(|arr| {
                    for v in arr {
                        disks.push(parse_volc_disk(v, region));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["Result"]["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < page_size || (total_count > 0 && disks.len() >= total_count) {
                return Ok(disks);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Volcengine,
            "storage_ebs:DescribeVolumes",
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

        let mut params = BTreeMap::new();
        params.insert("VolumeId".into(), did.to_string());
        if !name.trim().is_empty() {
            params.insert("SnapshotName".into(), name.trim().to_string());
        }

        let (body, req_id) = self.call_volcengine(
            "storage_ebs",
            region,
            "CreateSnapshot",
            "2020-04-01",
            params,
            cred,
            "storage_ebs:CreateSnapshot",
        )?;
        let snapshot_id = body["Result"]["SnapshotId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(did)
            .to_string();

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snapshot_id.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已为火山引擎 EBS 云盘 {} 创建快照 {}", did, snapshot_id),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let page_size: usize = 100;
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());
        let mut snapshots = Vec::new();

        for page_num in 1..=MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("PageNumber".into(), page_num.to_string());
            params.insert("PageSize".into(), page_size.to_string());
            if let Some(did) = disk_filter {
                params.insert("VolumeId".into(), did.to_string());
            }

            let (body, _) = self.call_volcengine(
                "storage_ebs",
                region,
                "DescribeSnapshots",
                "2020-04-01",
                params,
                cred,
                "storage_ebs:DescribeSnapshots",
            )?;

            let batch_len = body["Result"]["Snapshots"]
                .as_array()
                .map(|arr| {
                    for s in arr {
                        snapshots.push(parse_volc_snapshot(s, region));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["Result"]["TotalCount"].as_u64().unwrap_or(0) as usize;
            if batch_len < page_size || (total_count > 0 && snapshots.len() >= total_count) {
                return Ok(snapshots);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Volcengine,
            "storage_ebs:DescribeSnapshots",
        ))
    }
}

fn build_volc_sg_ingress_params(
    req: &IngressRuleRequest,
    include_policy_and_desc: bool,
) -> Result<BTreeMap<String, String>, CloudError> {
    let sg_id = req.security_group_id.trim();
    if sg_id.is_empty() {
        return Err(CloudError::Unsupported("安全组 ID 不能为空".into()));
    }
    let proto = normalize_ingress_protocol(&req.protocol)?;
    let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
    let cidr = normalize_ipv4_cidr(&req.cidr)?;

    let (port_start, port_end) = match (proto, ports) {
        ("all", _) | ("icmp", None) => (-1i32, -1i32),
        (_, None) => (1, 65535),
        (_, Some((s, e))) => (i32::from(s), i32::from(e)),
    };

    let mut params = BTreeMap::new();
    params.insert("SecurityGroupId".into(), sg_id.to_string());
    params.insert("Protocol".into(), proto.to_string());
    params.insert("PortStart".into(), port_start.to_string());
    params.insert("PortEnd".into(), port_end.to_string());
    params.insert("CidrIp".into(), cidr);
    if include_policy_and_desc {
        params.insert("Policy".into(), "accept".into());
        if !req.description.trim().is_empty() {
            params.insert("Description".into(), req.description.trim().to_string());
        }
    }
    Ok(params)
}

fn parse_volc_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let public_ip = inst["EipAddress"]["IpAddress"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();

    let mut private_ip = String::new();
    if let Some(nics) = inst["NetworkInterfaces"].as_array() {
        for nic in nics {
            if let Some(ip) = nic["PrimaryIpAddress"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                private_ip = ip.to_string();
                break;
            }
        }
    }

    let os = inst["OsName"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            inst["OsType"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("linux")
        .to_string();

    let mut tags = BTreeMap::new();
    if let Some(arr) = inst["Tags"].as_array() {
        for t in arr {
            if let Some(k) = t["Key"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                tags.insert(
                    k.to_string(),
                    t["Value"].as_str().unwrap_or("").trim().to_string(),
                );
            }
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Volcengine,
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
        status: inst["Status"].as_str().unwrap_or("").trim().to_string(),
        instance_type: inst["InstanceTypeId"]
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
        expire_at: inst["ExpiredAt"].as_str().unwrap_or("").trim().to_string(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn parse_volc_security_group(res: &serde_json::Value, fallback_id: &str) -> SecurityGroup {
    let id = res["SecurityGroupId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id)
        .to_string();
    let name = res["SecurityGroupName"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let description = res["Description"].as_str().unwrap_or("").trim().to_string();

    let mut rules = Vec::new();
    if let Some(arr) = res["Permissions"].as_array() {
        for p in arr {
            let raw_dir = p["Direction"]
                .as_str()
                .unwrap_or("ingress")
                .trim()
                .to_ascii_lowercase();
            let direction = match raw_dir.as_str() {
                "entry" | "ingress" | "" => "ingress".to_string(),
                "egress" | "exit" => "egress".to_string(),
                other => other.to_string(),
            };
            let protocol = p["Protocol"]
                .as_str()
                .or_else(|| p["IpProtocol"].as_str())
                .unwrap_or("all")
                .trim()
                .to_ascii_lowercase();
            let port_start = p["PortStart"].as_i64().unwrap_or(-1);
            let port_end = p["PortEnd"].as_i64().unwrap_or(-1);
            let port_range = if port_start > 0 && port_end > 0 {
                format!("{}/{}", port_start, port_end)
            } else {
                "-1/-1".to_string()
            };
            let cidr = p["CidrIp"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| p["SourceGroupId"].as_str().filter(|s| !s.trim().is_empty()))
                .unwrap_or("")
                .trim()
                .to_string();
            rules.push(SecurityGroupRule {
                direction,
                protocol,
                port_range,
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

fn parse_volc_disk(v: &serde_json::Value, region: &str) -> CloudDisk {
    let size_gb = v["Size"]
        .as_u64()
        .or_else(|| {
            v["Size"]
                .as_str()
                .and_then(|s| s.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    let kind = v["Kind"].as_str().unwrap_or("").trim().to_ascii_lowercase();
    let disk_type = if kind == "system" || kind == "data" {
        kind
    } else if !v["InstanceId"].as_str().unwrap_or("").trim().is_empty() {
        "data".to_string()
    } else {
        "ebs".to_string()
    };

    CloudDisk {
        disk_id: v["VolumeId"].as_str().unwrap_or("").trim().to_string(),
        name: v["VolumeName"].as_str().unwrap_or("").trim().to_string(),
        size_gb,
        category: v["VolumeType"].as_str().unwrap_or("").trim().to_string(),
        disk_type,
        status: v["Status"].as_str().unwrap_or("").trim().to_string(),
        instance_id: v["InstanceId"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
        zone: v["ZoneId"].as_str().unwrap_or("").trim().to_string(),
        encrypted: v["Encrypted"].as_bool().unwrap_or(false),
    }
}

fn parse_volc_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    let size_gb = s["VolumeSize"]
        .as_u64()
        .or_else(|| {
            s["VolumeSize"]
                .as_str()
                .and_then(|st| st.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    let progress = match &s["Progress"] {
        serde_json::Value::Number(n) => format!("{}%", n),
        serde_json::Value::String(st) => st.trim().to_string(),
        _ => {
            if s["Status"]
                .as_str()
                .is_some_and(|st| st.eq_ignore_ascii_case("available"))
            {
                "100%".to_string()
            } else {
                String::new()
            }
        }
    };

    CloudSnapshot {
        snapshot_id: s["SnapshotId"].as_str().unwrap_or("").trim().to_string(),
        name: s["SnapshotName"].as_str().unwrap_or("").trim().to_string(),
        disk_id: s["VolumeId"].as_str().unwrap_or("").trim().to_string(),
        size_gb,
        status: s["Status"].as_str().unwrap_or("").trim().to_string(),
        progress,
        created_at: s["CreationTime"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_cred() -> AccountCredential {
        AccountCredential {
            account_id: "acc-volc".into(),
            account_name: "volc-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Volcengine,
            access_key_id: "AKLT_VOLC".into(),
            access_key_secret: "SK_VOLC".into(),
            extra: serde_json::json!({}),
        }
    }

    fn spawn_volc_mock<F>(handler: F) -> String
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
    fn volcengine_verify_regions_pagination_and_action_work() {
        let mock_url = spawn_volc_mock(|req_line| {
            if req_line.contains("Action=GetCallerIdentity") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-sts-1"},"Result":{"AccountId":2000123456,"Trn":"trn:iam::2000123456:user/ops","IdentityType":"User"}}"#.into(),
                )
            } else if req_line.contains("Action=DescribeRegions") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-reg-1"},"Result":{"Regions":[{"RegionId":"cn-beijing","RegionName":"华北2（北京）"},{"RegionId":"cn-shanghai","RegionName":"华东2（上海）"}]}}"#.into(),
                )
            } else if req_line.contains("Action=DescribeInstances")
                && req_line.contains("NextToken=p2")
            {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-ins-2"},"Result":{"Instances":[{"InstanceId":"i-volc-2","InstanceName":"db-2","Status":"STOPPED","InstanceTypeId":"ecs.g3i.large","ZoneId":"cn-beijing-b","OsType":"Linux","InstanceChargeType":"PostPaid","NetworkInterfaces":[{"PrimaryIpAddress":"10.0.0.2","SecurityGroupIds":["sg-volc-1"]}]}]}}"#.into(),
                )
            } else if req_line.contains("Action=DescribeInstances") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-ins-1"},"Result":{"NextToken":"p2","Instances":[{"InstanceId":"i-volc-1","InstanceName":"web-1","Status":"RUNNING","InstanceTypeId":"ecs.g3i.large","ZoneId":"cn-beijing-a","OsName":"Ubuntu 22.04","InstanceChargeType":"PrePaid","ExpiredAt":"2027-01-01T00:00:00Z","EipAddress":{"IpAddress":"110.1.2.3"},"NetworkInterfaces":[{"PrimaryIpAddress":"10.0.0.1","SecurityGroupIds":["sg-volc-1"]}],"Tags":[{"Key":"Env","Value":"prod"}]}]}}"#.into(),
                )
            } else if req_line.contains("Action=RebootInstances") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-reb-1"},"Result":{"OperationDetails":[{"InstanceId":"i-volc-1","Error":null}]}}"#.into(),
                )
            } else {
                (
                    401,
                    r#"{"ResponseMetadata":{"RequestId":"volc-err-1","Error":{"Code":"InvalidAccessKeyId","Message":"Bad AK"}}}"#.into(),
                )
            }
        });

        let driver = VolcengineDriver::with_endpoints(
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred();

        let identity = driver.verify(&cred).unwrap();
        assert_eq!(identity.account_id, "2000123456");
        assert_eq!(identity.display_name, "trn:iam::2000123456:user/ops");

        let regions = driver.list_regions(&cred).unwrap();
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].id, "cn-beijing");

        let insts = driver.list_instances(&cred, "cn-beijing").unwrap();
        assert_eq!(insts.len(), 2);
        assert_eq!(insts[0].public_ip, "110.1.2.3");
        assert_eq!(insts[0].private_ip, "10.0.0.1");
        assert_eq!(insts[0].tags.get("Env").map(String::as_str), Some("prod"));
        assert_eq!(insts[1].instance_id, "i-volc-2");

        let op = driver
            .instance_action(
                &cred,
                "cn-beijing",
                InstanceKind::Vm,
                &["i-volc-1".into()],
                InstanceAction::Reboot,
            )
            .unwrap();
        assert_eq!(op.request_id, "volc-reb-1");
    }

    #[test]
    fn volcengine_security_groups_disks_and_snapshots_work() {
        let mock_url = spawn_volc_mock(|req_line| {
            if req_line.contains("Action=DescribeInstances") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-ins-sg"},"Result":{"Instances":[{"InstanceId":"i-volc-1","NetworkInterfaces":[{"SecurityGroupIds":["sg-volc-1"]}]}]}}"#.into(),
                )
            } else if req_line.contains("Action=DescribeSecurityGroupAttributes") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-sg-1"},"Result":{"SecurityGroupId":"sg-volc-1","SecurityGroupName":"default","Description":"SSH","Permissions":[{"Direction":"entry","Protocol":"tcp","PortStart":22,"PortEnd":22,"CidrIp":"203.0.113.9/32","Policy":"accept","Description":"temp"}]}}"#.into(),
                )
            } else if req_line.contains("Action=AuthorizeSecurityGroupIngress") {
                assert!(req_line.contains("Protocol=tcp"));
                assert!(req_line.contains("PortStart=22"));
                assert!(req_line.contains("PortEnd=22"));
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-sg-auth-1"},"Result":{}}"#.into(),
                )
            } else if req_line.contains("Action=RevokeSecurityGroupIngress") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-sg-rev-1"},"Result":{}}"#.into(),
                )
            } else if req_line.contains("Action=DescribeVolumes") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-vol-1"},"Result":{"TotalCount":1,"Volumes":[{"VolumeId":"vol-v1","VolumeName":"sys","Size":40,"VolumeType":"ESSD_PL0","Kind":"system","Status":"attached","InstanceId":"i-volc-1","ZoneId":"cn-beijing-a"}]}}"#.into(),
                )
            } else if req_line.contains("Action=CreateSnapshot") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-snap-c1"},"Result":{"SnapshotId":"snap-v1"}}"#.into(),
                )
            } else if req_line.contains("Action=DescribeSnapshots") {
                (
                    200,
                    r#"{"ResponseMetadata":{"RequestId":"volc-snap-l1"},"Result":{"TotalCount":1,"Snapshots":[{"SnapshotId":"snap-v1","SnapshotName":"daily","VolumeId":"vol-v1","VolumeSize":40,"Status":"available","CreationTime":"2026-12-04T12:00:00Z"}]}}"#.into(),
                )
            } else {
                (
                    429,
                    r#"{"ResponseMetadata":{"RequestId":"volc-rl","Error":{"Code":"FlowControl","Message":"Rate limit"}}}"#.into(),
                )
            }
        });

        let driver = VolcengineDriver::with_endpoints(
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred();

        let sgs = driver
            .list_security_groups(&cred, "cn-beijing", "i-volc-1")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].rules[0].direction, "ingress");
        assert_eq!(sgs[0].rules[0].port_range, "22/22");

        let req = IngressRuleRequest {
            security_group_id: "sg-volc-1".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.9".into(),
            description: "temp".into(),
            ttl_minutes: Some(30),
            instance_id: String::new(),
            remote_rule_id: None,
        };
        assert_eq!(
            driver
                .authorize_ingress(&cred, "cn-beijing", &req)
                .unwrap()
                .request_id,
            "volc-sg-auth-1"
        );
        assert_eq!(
            driver
                .revoke_ingress(&cred, "cn-beijing", &req)
                .unwrap()
                .request_id,
            "volc-sg-rev-1"
        );

        let disks = driver.list_disks(&cred, "cn-beijing", "i-volc-1").unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_type, "system");

        let snap_op = driver
            .create_snapshot(&cred, "cn-beijing", "vol-v1", "daily")
            .unwrap();
        assert_eq!(snap_op.instance_ids, vec!["snap-v1"]);

        let snaps = driver
            .list_snapshots(&cred, "cn-beijing", Some("vol-v1"))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].progress, "100%");
    }

    #[test]
    fn volcengine_maps_auth_permission_throttled_and_redacts_secrets() {
        let auth_url = spawn_volc_mock(|_| {
            (
                401,
                r#"{"ResponseMetadata":{"RequestId":"r1","Error":{"Code":"SignatureDoesNotMatch","Message":"Signature mismatch SK_VOLC"}}}"#.into(),
            )
        });
        let perm_url = spawn_volc_mock(|_| {
            (
                403,
                r#"{"ResponseMetadata":{"RequestId":"r2","Error":{"Code":"UnauthorizedOperation","Message":"AccessDenied"}}}"#.into(),
            )
        });
        let throttle_url = spawn_volc_mock(|_| {
            (
                429,
                r#"{"ResponseMetadata":{"RequestId":"r3","Error":{"Code":"RequestLimitExceeded","Message":"Throttled"}}}"#.into(),
            )
        });

        let cred = test_cred();
        let d_auth = VolcengineDriver::with_endpoints(Some(auth_url), None, None, None);
        let err_auth = d_auth.verify(&cred).unwrap_err();
        assert!(matches!(err_auth, CloudError::Auth(_)));
        assert!(!err_auth.to_string().contains("SK_VOLC"));

        let d_perm = VolcengineDriver::with_endpoints(None, Some(perm_url), None, None);
        let err_perm = d_perm.list_instances(&cred, "cn-beijing").unwrap_err();
        assert!(matches!(err_perm, CloudError::Permission { .. }));

        let d_throttle = VolcengineDriver::with_endpoints(None, Some(throttle_url), None, None);
        let err_throttle = d_throttle.list_instances(&cred, "cn-beijing").unwrap_err();
        assert!(err_throttle.is_throttled());
    }
}
