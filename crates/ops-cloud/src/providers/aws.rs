//! AWS 驱动实现（STS、EC2）。

use super::{
    current_synced_at, map_provider_error, pagination_limit_error, summarize_samples,
    MAX_CLOUD_PAGES,
};
use crate::driver::CloudDriver;
use crate::http::{get_text, redact_secrets, truncate_utf8_chars};
use crate::model::{
    normalize_ingress_protocol, normalize_ipv4_cidr, parse_port_range_for_protocol,
    validate_cloud_region, AccountCredential, AccountIdentity, Capabilities, CloudDisk, CloudError,
    CloudInstance, CloudSnapshot, IngressRuleRequest, InstanceAction, InstanceKind,
    InstanceMetrics, OpResult, ProviderKind, Region, SecurityGroup,
};
use crate::signer::aws::{
    build_aws_v4_get, parse_aws_cloudwatch_datapoints_xml, parse_aws_create_snapshot_id_xml,
    parse_aws_error, parse_aws_instance_sg_ids_xml, parse_aws_instances_xml, parse_aws_regions_xml,
    parse_aws_request_id, parse_aws_security_groups_xml, parse_aws_snapshots_xml,
    parse_aws_sts_identity, parse_aws_volumes_xml, CloudWatchDatapoint,
};
use std::collections::BTreeMap;

/// AWS 多云驱动。
#[derive(Debug, Clone, Default)]
pub struct AwsDriver {
    sts_endpoint_override: Option<String>,
    ec2_endpoint_override: Option<String>,
    cloudwatch_endpoint_override: Option<String>,
}

impl AwsDriver {
    /// 创建使用 AWS 官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoints(sts: Option<String>, ec2: Option<String>) -> Self {
        Self::with_all_endpoints(sts, ec2, None)
    }

    /// 创建支持全部服务端点（含 CloudWatch）覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_all_endpoints(
        sts: Option<String>,
        ec2: Option<String>,
        cloudwatch: Option<String>,
    ) -> Self {
        Self {
            sts_endpoint_override: sts,
            ec2_endpoint_override: ec2,
            cloudwatch_endpoint_override: cloudwatch,
        }
    }

    fn sts_target(&self) -> (String, String, &'static str) {
        let host = "sts.amazonaws.com".to_string();
        let url = self
            .sts_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host, "us-east-1")
    }

    fn ec2_target(&self, region: &str) -> (String, String) {
        let host = format!("ec2.{}.amazonaws.com", region);
        let url = self
            .ec2_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn cloudwatch_target(&self, region: &str) -> (String, String) {
        let host = format!("monitoring.{}.amazonaws.com", region);
        let url = self
            .cloudwatch_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_cloudwatch_datapoints(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
        metric_name: &str,
        statistics: &[&str],
        period_secs: u32,
        start_time: &str,
        end_time: &str,
    ) -> Result<Vec<CloudWatchDatapoint>, CloudError> {
        let (url, host) = self.cloudwatch_target(region);
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "GetMetricStatistics".into());
        params.insert("Version".into(), "2010-08-01".into());
        params.insert("Namespace".into(), "AWS/EC2".into());
        params.insert("MetricName".into(), metric_name.to_string());
        params.insert("Dimensions.member.1.Name".into(), "InstanceId".into());
        params.insert("Dimensions.member.1.Value".into(), instance_id.to_string());
        params.insert("Period".into(), period_secs.to_string());
        params.insert("StartTime".into(), start_time.to_string());
        params.insert("EndTime".into(), end_time.to_string());
        for (idx, stat) in statistics.iter().enumerate() {
            params.insert(
                format!("Statistics.member.{}", idx + 1),
                (*stat).to_string(),
            );
        }

        let xml = self.call_sigv4_get(
            &url,
            &host,
            region,
            "monitoring",
            cred,
            &params,
            "cloudwatch:GetMetricStatistics",
        )?;
        Ok(parse_aws_cloudwatch_datapoints_xml(&xml))
    }

    #[allow(clippy::too_many_arguments)]
    fn call_sigv4_get(
        &self,
        base_url: &str,
        host: &str,
        signing_region: &str,
        service: &str,
        cred: &AccountCredential,
        params: &BTreeMap<String, String>,
        action_hint: &str,
    ) -> Result<String, CloudError> {
        let secrets = [cred.access_key_secret.as_str(), cred.access_key_id.as_str()];
        let signed = build_aws_v4_get(
            base_url,
            host,
            signing_region,
            service,
            &cred.access_key_id,
            &cred.access_key_secret,
            params,
        )?;
        let (status, text) = get_text(&signed.url, signed.headers, &secrets)?;

        if status >= 400 {
            if let Some((code, msg, req_id)) = parse_aws_error(&text) {
                return Err(map_provider_error(
                    ProviderKind::Aws,
                    status,
                    &code,
                    &redact_secrets(&msg, &secrets),
                    req_id,
                    action_hint,
                ));
            }
            return Err(map_provider_error(
                ProviderKind::Aws,
                status,
                "",
                &truncate_utf8_chars(&redact_secrets(&text, &secrets), 300),
                parse_aws_request_id(&text),
                action_hint,
            ));
        }

        Ok(text)
    }
}

impl CloudDriver for AwsDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Aws
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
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
        }
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let (url, host, signing_region) = self.sts_target();
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "GetCallerIdentity".into());
        params.insert("Version".into(), "2011-06-15".into());
        let text = self.call_sigv4_get(
            &url,
            &host,
            signing_region,
            "sts",
            cred,
            &params,
            "sts:GetCallerIdentity",
        )?;
        parse_aws_sts_identity(&text).ok_or_else(|| CloudError::Api {
            code: "InvalidResponse".into(),
            message: "AWS STS GetCallerIdentity 响应中未解析到 Account 字段".into(),
            request_id: parse_aws_request_id(&text),
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let region = "us-east-1";
        let (url, host) = self.ec2_target(region);
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "DescribeRegions".into());
        params.insert("Version".into(), "2016-11-15".into());
        let text = self.call_sigv4_get(
            &url,
            &host,
            region,
            "ec2",
            cred,
            &params,
            "ec2:DescribeRegions",
        )?;
        Ok(parse_aws_regions_xml(&text)
            .into_iter()
            .filter(|r| validate_cloud_region(&r.id).is_ok())
            .collect())
    }

    fn list_instances(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let (url, host) = self.ec2_target(region);
        let synced_at = current_synced_at();
        let mut all_instances = Vec::new();
        let mut next_token: Option<String> = None;
        let mut seen_tokens = std::collections::HashSet::new();

        for _page in 0..MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), "DescribeInstances".into());
            params.insert("MaxResults".into(), "100".into());
            params.insert("Version".into(), "2016-11-15".into());
            if let Some(ref token) = next_token {
                params.insert("NextToken".into(), token.clone());
            }

            let text = self.call_sigv4_get(
                &url,
                &host,
                region,
                "ec2",
                cred,
                &params,
                "ec2:DescribeInstances",
            )?;
            let (page_instances, token) = parse_aws_instances_xml(
                &text,
                region,
                &cred.account_id,
                &cred.account_name,
                &cred.env,
                &synced_at,
            );
            all_instances.extend(page_instances);
            next_token = token;
            if let Some(ref tok) = next_token {
                if !seen_tokens.insert(tok.clone()) {
                    return Err(CloudError::Api {
                        code: "DuplicatePaginationToken".into(),
                        message: "AWS DescribeInstances 分页返回重复 NextToken，已中止避免死循环"
                            .into(),
                        request_id: None,
                    });
                }
            } else {
                return Ok(all_instances);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Aws,
            "ec2:DescribeInstances",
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
                "AWS 当前仅支持标准 EC2 (vm) 实例生命周期操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let (url, host) = self.ec2_target(region);
        let api_action = match action {
            InstanceAction::Start => "StartInstances",
            InstanceAction::Stop => "StopInstances",
            InstanceAction::Reboot => "RebootInstances",
        };

        let mut req_ids = Vec::new();
        for chunk in instance_ids.chunks(100) {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), api_action.to_string());
            params.insert("Version".into(), "2016-11-15".into());
            for (idx, id) in chunk.iter().enumerate() {
                params.insert(format!("InstanceId.{}", idx + 1), id.clone());
            }
            let text = crate::http::retry_chunk_on_throttle(|| {
                self.call_sigv4_get(
                    &url,
                    &host,
                    region,
                    "ec2",
                    cred,
                    &params,
                    &format!("ec2:{}", api_action),
                )
            })?;
            if let Some(rid) = parse_aws_request_id(&text) {
                req_ids.push(rid);
            }
        }

        Ok(OpResult {
            action,
            region: region.to_string(),
            instance_ids: instance_ids.to_vec(),
            request_id: req_ids.join(","),
            message: format!(
                "已提交 AWS EC2 {} 请求（{} 台）",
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
        let (url, host) = self.ec2_target(region);

        let mut ins_params = BTreeMap::new();
        ins_params.insert("Action".into(), "DescribeInstances".into());
        ins_params.insert("Version".into(), "2016-11-15".into());
        ins_params.insert("InstanceId.1".into(), inst_id.to_string());
        let ins_xml = self.call_sigv4_get(
            &url,
            &host,
            region,
            "ec2",
            cred,
            &ins_params,
            "ec2:DescribeInstances",
        )?;

        let sg_ids = parse_aws_instance_sg_ids_xml(&ins_xml);
        if sg_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut sg_params = BTreeMap::new();
        sg_params.insert("Action".into(), "DescribeSecurityGroups".into());
        sg_params.insert("Version".into(), "2016-11-15".into());
        for (idx, gid) in sg_ids.iter().enumerate() {
            sg_params.insert(format!("GroupId.{}", idx + 1), gid.clone());
        }
        let sg_xml = self.call_sigv4_get(
            &url,
            &host,
            region,
            "ec2",
            cred,
            &sg_params,
            "ec2:DescribeSecurityGroups",
        )?;
        Ok(parse_aws_security_groups_xml(&sg_xml))
    }

    fn authorize_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let (url, host) = self.ec2_target(region);
        let params = build_aws_sg_ingress_params("AuthorizeSecurityGroupIngress", req, true)?;
        let xml = self.call_sigv4_get(
            &url,
            &host,
            region,
            "ec2",
            cred,
            &params,
            "ec2:AuthorizeSecurityGroupIngress",
        )?;
        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id: parse_aws_request_id(&xml).unwrap_or_default(),
            message: format!(
                "已放行 AWS EC2 安全组 {} 入站规则",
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
        let (url, host) = self.ec2_target(region);
        let params = build_aws_sg_ingress_params("RevokeSecurityGroupIngress", req, false)?;
        let xml = self.call_sigv4_get(
            &url,
            &host,
            region,
            "ec2",
            cred,
            &params,
            "ec2:RevokeSecurityGroupIngress",
        )?;
        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![req.security_group_id.trim().to_string()],
            request_id: parse_aws_request_id(&xml).unwrap_or_default(),
            message: format!(
                "已撤销 AWS EC2 安全组 {} 入站规则",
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
        let (url, host) = self.ec2_target(region);
        let mut all_disks = Vec::new();
        let mut next_token: Option<String> = None;
        let mut seen_tokens = std::collections::HashSet::new();
        let inst_filter = instance_id.trim();

        for _page in 0..MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), "DescribeVolumes".into());
            params.insert("MaxResults".into(), "100".into());
            params.insert("Version".into(), "2016-11-15".into());
            if !inst_filter.is_empty() {
                params.insert("Filter.1.Name".into(), "attachment.instance-id".into());
                params.insert("Filter.1.Value.1".into(), inst_filter.to_string());
            }
            if let Some(ref token) = next_token {
                params.insert("NextToken".into(), token.clone());
            }
            let xml = self.call_sigv4_get(
                &url,
                &host,
                region,
                "ec2",
                cred,
                &params,
                "ec2:DescribeVolumes",
            )?;
            let (page_disks, token) = parse_aws_volumes_xml(&xml, region);
            all_disks.extend(page_disks);
            next_token = token;
            if let Some(ref tok) = next_token {
                if !seen_tokens.insert(tok.clone()) {
                    return Err(CloudError::Api {
                        code: "DuplicatePaginationToken".into(),
                        message: "AWS DescribeVolumes 分页返回重复 NextToken，已中止避免死循环"
                            .into(),
                        request_id: None,
                    });
                }
            } else {
                return Ok(all_disks);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Aws,
            "ec2:DescribeVolumes",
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
        let (url, host) = self.ec2_target(region);
        let mut params = BTreeMap::new();
        params.insert("Action".into(), "CreateSnapshot".into());
        params.insert("Version".into(), "2016-11-15".into());
        params.insert("VolumeId".into(), did.to_string());
        if !name.trim().is_empty() {
            let trimmed = name.trim();
            params.insert("Description".into(), trimmed.to_string());
            params.insert(
                "TagSpecification.1.ResourceType".into(),
                "snapshot".to_string(),
            );
            params.insert("TagSpecification.1.Tag.1.Key".into(), "Name".to_string());
            params.insert("TagSpecification.1.Tag.1.Value".into(), trimmed.to_string());
        }

        let xml = self.call_sigv4_get(
            &url,
            &host,
            region,
            "ec2",
            cred,
            &params,
            "ec2:CreateSnapshot",
        )?;
        let snapshot_id = parse_aws_create_snapshot_id_xml(&xml).unwrap_or_else(|| did.to_string());
        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snapshot_id.clone()],
            request_id: parse_aws_request_id(&xml).unwrap_or_default(),
            message: format!("已为 AWS EBS 卷 {} 创建快照 {}", did, snapshot_id),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let (url, host) = self.ec2_target(region);
        let mut all_snaps = Vec::new();
        let mut next_token: Option<String> = None;
        let mut seen_tokens = std::collections::HashSet::new();
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());

        for _page in 0..MAX_CLOUD_PAGES {
            let mut params = BTreeMap::new();
            params.insert("Action".into(), "DescribeSnapshots".into());
            params.insert("Owner.1".into(), "self".into());
            params.insert("MaxResults".into(), "100".into());
            params.insert("Version".into(), "2016-11-15".into());
            if let Some(did) = disk_filter {
                params.insert("Filter.1.Name".into(), "volume-id".into());
                params.insert("Filter.1.Value.1".into(), did.to_string());
            }
            if let Some(ref token) = next_token {
                params.insert("NextToken".into(), token.clone());
            }
            let xml = self.call_sigv4_get(
                &url,
                &host,
                region,
                "ec2",
                cred,
                &params,
                "ec2:DescribeSnapshots",
            )?;
            let (page_snaps, token) = parse_aws_snapshots_xml(&xml, region);
            all_snaps.extend(page_snaps);
            next_token = token;
            if let Some(ref tok) = next_token {
                if !seen_tokens.insert(tok.clone()) {
                    return Err(CloudError::Api {
                        code: "DuplicatePaginationToken".into(),
                        message: "AWS DescribeSnapshots 分页返回重复 NextToken，已中止避免死循环"
                            .into(),
                        request_id: None,
                    });
                }
            } else {
                return Ok(all_snaps);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Aws,
            "ec2:DescribeSnapshots",
        ))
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
        // EC2 基础监控默认每 300 秒上报一次；仅当窗口小于 5 分钟时退回 60 秒粒度
        let period_secs: u32 = if win < 5 { 60 } else { 300 };
        let end = chrono::Utc::now();
        let start = end - chrono::Duration::minutes(i64::from(win));
        let start_iso = start.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let end_iso = end.format("%Y-%m-%dT%H:%M:%SZ").to_string();

        let cpu_dps = self.fetch_cloudwatch_datapoints(
            cred,
            region,
            inst_id,
            "CPUUtilization",
            &["Average", "Maximum"],
            period_secs,
            &start_iso,
            &end_iso,
        )?;
        let in_dps = self.fetch_cloudwatch_datapoints(
            cred,
            region,
            inst_id,
            "NetworkIn",
            &["Sum"],
            period_secs,
            &start_iso,
            &end_iso,
        )?;
        let out_dps = self.fetch_cloudwatch_datapoints(
            cred,
            region,
            inst_id,
            "NetworkOut",
            &["Sum"],
            period_secs,
            &start_iso,
            &end_iso,
        )?;

        let cpu_avgs: Vec<f64> = cpu_dps.iter().filter_map(|dp| dp.average).collect();
        let cpu_maxs: Vec<f64> = cpu_dps
            .iter()
            .filter_map(|dp| dp.maximum.or(dp.average))
            .collect();
        let (cpu_avg_percent, _) = summarize_samples(&cpu_avgs);
        let (_, cpu_max_percent) = summarize_samples(&cpu_maxs);

        let bytes_to_kbps = |dps: &[CloudWatchDatapoint]| -> Option<f64> {
            let rates: Vec<f64> = dps
                .iter()
                .filter_map(|dp| dp.sum.or(dp.average))
                .map(|bytes| bytes * 8.0 / (f64::from(period_secs) * 1000.0))
                .collect();
            summarize_samples(&rates).0
        };

        Ok(InstanceMetrics {
            instance_id: inst_id.to_string(),
            region: region.to_string(),
            window_minutes: win,
            cpu_avg_percent,
            cpu_max_percent,
            net_in_kbps: bytes_to_kbps(&in_dps),
            net_out_kbps: bytes_to_kbps(&out_dps),
            collected_at: current_synced_at(),
        })
    }
}

fn build_aws_sg_ingress_params(
    action: &str,
    req: &IngressRuleRequest,
    include_description: bool,
) -> Result<BTreeMap<String, String>, CloudError> {
    let sg_id = req.security_group_id.trim();
    if sg_id.is_empty() {
        return Err(CloudError::Unsupported("安全组 ID 不能为空".into()));
    }
    let proto = normalize_ingress_protocol(&req.protocol)?;
    let aws_proto = if proto == "all" { "-1" } else { proto };
    let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
    let cidr = normalize_ipv4_cidr(&req.cidr)?;

    let mut params = BTreeMap::new();
    params.insert("Action".into(), action.to_string());
    params.insert("Version".into(), "2016-11-15".into());
    params.insert("GroupId".into(), sg_id.to_string());
    params.insert("IpPermissions.1.IpProtocol".into(), aws_proto.to_string());
    match (aws_proto, ports) {
        ("-1", _) => {}
        ("icmp", None) => {
            params.insert("IpPermissions.1.FromPort".into(), "-1".into());
            params.insert("IpPermissions.1.ToPort".into(), "-1".into());
        }
        (_, None) => {
            params.insert("IpPermissions.1.FromPort".into(), "1".into());
            params.insert("IpPermissions.1.ToPort".into(), "65535".into());
        }
        (_, Some((from, to))) => {
            params.insert("IpPermissions.1.FromPort".into(), from.to_string());
            params.insert("IpPermissions.1.ToPort".into(), to.to_string());
        }
    }
    params.insert("IpPermissions.1.IpRanges.1.CidrIp".into(), cidr);
    if include_description && !req.description.trim().is_empty() {
        params.insert(
            "IpPermissions.1.IpRanges.1.Description".into(),
            req.description.trim().to_string(),
        );
    }
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_cred() -> AccountCredential {
        AccountCredential {
            account_id: "acc-aws".into(),
            account_name: "aws-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Aws,
            access_key_id: "AKIA_TEST".into(),
            access_key_secret: "SECRET_AWS_TEST".into(),
            extra: serde_json::json!({}),
        }
    }

    fn spawn_aws_mock<F>(handler: F) -> String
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
                    "HTTP/1.1 {} OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
    fn aws_verify_regions_pagination_and_action_work() {
        let mock_url = spawn_aws_mock(|req_line| {
            if req_line.contains("Action=GetCallerIdentity") {
                (
                    200,
                    r#"<GetCallerIdentityResponse><GetCallerIdentityResult><Account>123456789012</Account><Arn>arn:aws:iam::123456789012:user/ops</Arn></GetCallerIdentityResult></GetCallerIdentityResponse>"#.into(),
                )
            } else if req_line.contains("Action=DescribeRegions") {
                (
                    200,
                    r#"<DescribeRegionsResponse><regionInfo><item><regionName>us-east-1</regionName></item></regionInfo></DescribeRegionsResponse>"#.into(),
                )
            } else if req_line.contains("Action=DescribeInstances")
                && req_line.contains("NextToken=p2")
            {
                (
                    200,
                    r#"<DescribeInstancesResponse><reservationSet><item><instancesSet><item><instanceId>i-2</instanceId><instanceState><name>stopped</name></instanceState><instanceType>t3.micro</instanceType><privateIpAddress>10.0.0.2</privateIpAddress></item></instancesSet></item></reservationSet></DescribeInstancesResponse>"#.into(),
                )
            } else if req_line.contains("Action=DescribeInstances") {
                (
                    200,
                    r#"<DescribeInstancesResponse><reservationSet><item><instancesSet><item><instanceId>i-1</instanceId><instanceState><name>running</name></instanceState><instanceType>t3.small</instanceType><ipAddress>54.1.1.1</ipAddress><privateIpAddress>10.0.0.1</privateIpAddress><tagSet><item><key>Name</key><value>node-1</value></item></tagSet></item></instancesSet></item></reservationSet><nextToken>p2</nextToken></DescribeInstancesResponse>"#.into(),
                )
            } else if req_line.contains("Action=StopInstances") {
                (
                    200,
                    r#"<StopInstancesResponse><requestId>aws-stop-req-1</requestId></StopInstancesResponse>"#.into(),
                )
            } else {
                (
                    403,
                    r#"<Response><Errors><Error><Code>UnauthorizedOperation</Code><Message>Denied</Message></Error></Errors><RequestID>aws-err-1</RequestID></Response>"#.into(),
                )
            }
        });

        let driver = AwsDriver::with_endpoints(Some(mock_url.clone()), Some(mock_url));
        let cred = test_cred();

        assert_eq!(driver.verify(&cred).unwrap().account_id, "123456789012");
        assert_eq!(driver.list_regions(&cred).unwrap()[0].id, "us-east-1");

        let insts = driver.list_instances(&cred, "us-east-1").unwrap();
        assert_eq!(insts.len(), 2);
        assert_eq!(insts[0].name, "node-1");
        assert_eq!(insts[1].instance_id, "i-2");

        let op = driver
            .instance_action(
                &cred,
                "us-east-1",
                InstanceKind::Vm,
                &["i-1".into(), "i-2".into()],
                InstanceAction::Stop,
            )
            .unwrap();
        assert_eq!(op.request_id, "aws-stop-req-1");
    }

    #[test]
    fn aws_security_groups_volumes_and_snapshots_work() {
        let mock_url = spawn_aws_mock(|req_line| {
            if req_line.contains("Action=DescribeInstances") {
                (
                    200,
                    r#"<DescribeInstancesResponse><reservationSet><item><instancesSet><item><instanceId>i-1</instanceId><groupSet><item><groupId>sg-aws-1</groupId><groupName>ssh-sg</groupName></item></groupSet></item></instancesSet></item></reservationSet></DescribeInstancesResponse>"#.into(),
                )
            } else if req_line.contains("Action=DescribeSecurityGroups") {
                (
                    200,
                    r#"<DescribeSecurityGroupsResponse><securityGroupInfo><item><groupId>sg-aws-1</groupId><groupName>ssh-sg</groupName><groupDescription>SSH SG</groupDescription><ipPermissions><item><ipProtocol>tcp</ipProtocol><fromPort>22</fromPort><toPort>22</toPort><ipRanges><item><cidrIp>203.0.113.20/32</cidrIp><description>temp</description></item></ipRanges></item></ipPermissions></item></securityGroupInfo></DescribeSecurityGroupsResponse>"#.into(),
                )
            } else if req_line.contains("Action=AuthorizeSecurityGroupIngress") {
                assert!(req_line.contains("GroupId=sg-aws-1"));
                assert!(req_line.contains("FromPort=22"));
                (
                    200,
                    r#"<AuthorizeSecurityGroupIngressResponse><requestId>aws-sg-auth</requestId></AuthorizeSecurityGroupIngressResponse>"#.into(),
                )
            } else if req_line.contains("Action=RevokeSecurityGroupIngress") {
                (
                    200,
                    r#"<RevokeSecurityGroupIngressResponse><requestId>aws-sg-rev</requestId></RevokeSecurityGroupIngressResponse>"#.into(),
                )
            } else if req_line.contains("Action=DescribeVolumes") {
                (
                    200,
                    r#"<DescribeVolumesResponse><volumeSet><item><volumeId>vol-1</volumeId><size>100</size><status>in-use</status><availabilityZone>us-east-1a</availabilityZone><volumeType>gp3</volumeType><encrypted>true</encrypted><attachmentSet><item><instanceId>i-1</instanceId><device>/dev/xvdf</device><status>attached</status></item></attachmentSet><tagSet><item><key>Name</key><value>data-vol</value></item></tagSet></item></volumeSet></DescribeVolumesResponse>"#.into(),
                )
            } else if req_line.contains("Action=CreateSnapshot") {
                (
                    200,
                    r#"<CreateSnapshotResponse><requestId>aws-snap-create</requestId><snapshotId>snap-aws-1</snapshotId></CreateSnapshotResponse>"#.into(),
                )
            } else if req_line.contains("Action=DescribeSnapshots") {
                (
                    200,
                    r#"<DescribeSnapshotsResponse><snapshotSet><item><snapshotId>snap-aws-1</snapshotId><volumeId>vol-1</volumeId><status>completed</status><startTime>2026-12-04T12:00:00Z</startTime><progress>100%</progress><volumeSize>100</volumeSize><tagSet><item><key>Name</key><value>data-bk</value></item></tagSet></item></snapshotSet></DescribeSnapshotsResponse>"#.into(),
                )
            } else {
                (
                    400,
                    r#"<Response><Errors><Error><Code>InvalidParameter</Code><Message>Unexpected</Message></Error></Errors></Response>"#.into(),
                )
            }
        });

        let driver = AwsDriver::with_endpoints(None, Some(mock_url));
        let cred = test_cred();
        assert!(driver.capabilities().security_groups);
        assert!(driver.capabilities().snapshots);

        let sgs = driver
            .list_security_groups(&cred, "us-east-1", "i-1")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].id, "sg-aws-1");
        assert_eq!(sgs[0].rules[0].cidr, "203.0.113.20/32");

        let req = IngressRuleRequest {
            security_group_id: "sg-aws-1".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.20".into(),
            description: "temp".into(),
            ttl_minutes: Some(30),
            instance_id: String::new(),
            remote_rule_id: None,
        };
        assert_eq!(
            driver
                .authorize_ingress(&cred, "us-east-1", &req)
                .unwrap()
                .request_id,
            "aws-sg-auth"
        );
        assert_eq!(
            driver
                .revoke_ingress(&cred, "us-east-1", &req)
                .unwrap()
                .request_id,
            "aws-sg-rev"
        );

        // all 协议应发送 IpProtocol=-1 且不传端口；icmp 应发送 FromPort=-1, ToPort=-1
        let all_params = build_aws_sg_ingress_params(
            "AuthorizeSecurityGroupIngress",
            &IngressRuleRequest {
                security_group_id: "sg-aws-1".into(),
                protocol: "all".into(),
                port_range: "22".into(),
                cidr: "203.0.113.20".into(),
                description: String::new(),
                ttl_minutes: None,
                instance_id: String::new(),
                remote_rule_id: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(
            all_params
                .get("IpPermissions.1.IpProtocol")
                .map(String::as_str),
            Some("-1")
        );
        assert!(!all_params.contains_key("IpPermissions.1.FromPort"));
        assert!(!all_params.contains_key("IpPermissions.1.ToPort"));

        let icmp_params = build_aws_sg_ingress_params(
            "AuthorizeSecurityGroupIngress",
            &IngressRuleRequest {
                security_group_id: "sg-aws-1".into(),
                protocol: "icmp".into(),
                port_range: "22".into(),
                cidr: "203.0.113.20".into(),
                description: String::new(),
                ttl_minutes: None,
                instance_id: String::new(),
                remote_rule_id: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(
            icmp_params
                .get("IpPermissions.1.IpProtocol")
                .map(String::as_str),
            Some("icmp")
        );
        assert_eq!(
            icmp_params
                .get("IpPermissions.1.FromPort")
                .map(String::as_str),
            Some("-1")
        );
        assert_eq!(
            icmp_params
                .get("IpPermissions.1.ToPort")
                .map(String::as_str),
            Some("-1")
        );

        let disks = driver.list_disks(&cred, "us-east-1", "i-1").unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_id, "vol-1");
        assert_eq!(disks[0].disk_type, "data");
        assert!(disks[0].encrypted);

        let snap_op = driver
            .create_snapshot(&cred, "us-east-1", "vol-1", "data-bk")
            .unwrap();
        assert_eq!(snap_op.instance_ids, vec!["snap-aws-1"]);

        let snaps = driver
            .list_snapshots(&cred, "us-east-1", Some("vol-1"))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].snapshot_id, "snap-aws-1");
    }

    #[test]
    fn aws_cloudwatch_metrics_and_error_redaction_work() {
        let mock_url = spawn_aws_mock(|req_line| {
            if req_line.contains("Action=GetMetricStatistics")
                && req_line.contains("MetricName=CPUUtilization")
            {
                (
                    200,
                    r#"<GetMetricStatisticsResponse><GetMetricStatisticsResult><Datapoints><member><Timestamp>2026-12-04T12:00:00Z</Timestamp><Average>15.0</Average><Maximum>40.0</Maximum><Unit>Percent</Unit></member><member><Timestamp>2026-12-04T12:05:00Z</Timestamp><Average>25.0</Average><Maximum>55.0</Maximum><Unit>Percent</Unit></member></Datapoints></GetMetricStatisticsResult></GetMetricStatisticsResponse>"#.into(),
                )
            } else if req_line.contains("Action=GetMetricStatistics")
                && req_line.contains("MetricName=NetworkIn")
            {
                // 300s 周期内累计 1,500,000 Bytes -> (1_500_000 * 8) / (300 * 1000) = 40.0 kbps
                (
                    200,
                    r#"<GetMetricStatisticsResponse><GetMetricStatisticsResult><Datapoints><member><Timestamp>2026-12-04T12:00:00Z</Timestamp><Sum>1500000</Sum><Unit>Bytes</Unit></member></Datapoints></GetMetricStatisticsResult></GetMetricStatisticsResponse>"#.into(),
                )
            } else if req_line.contains("Action=GetMetricStatistics")
                && req_line.contains("MetricName=NetworkOut")
            {
                // 300s 周期内累计 3,000,000 Bytes -> 80.0 kbps
                (
                    200,
                    r#"<GetMetricStatisticsResponse><GetMetricStatisticsResult><Datapoints><member><Timestamp>2026-12-04T12:00:00Z</Timestamp><Sum>3000000</Sum><Unit>Bytes</Unit></member></Datapoints></GetMetricStatisticsResult></GetMetricStatisticsResponse>"#.into(),
                )
            } else {
                (
                    403,
                    r#"<ErrorResponse><Error><Code>AccessDenied</Code><Message>Denied SECRET_AWS_TEST AKIA_TEST</Message></Error><RequestId>cw-err-1</RequestId></ErrorResponse>"#.into(),
                )
            }
        });

        let driver = AwsDriver::with_all_endpoints(None, None, Some(mock_url));
        let cred = test_cred();
        assert!(!driver.capabilities().billing);
        assert!(driver.capabilities().metrics);

        let metrics = driver
            .get_instance_metrics(&cred, "us-east-1", "i-1", 15)
            .unwrap();
        assert_eq!(metrics.instance_id, "i-1");
        assert_eq!(metrics.region, "us-east-1");
        assert_eq!(metrics.window_minutes, 15);
        assert!((metrics.cpu_avg_percent.unwrap() - 20.0).abs() < 1e-6);
        assert!((metrics.cpu_max_percent.unwrap() - 55.0).abs() < 1e-6);
        assert!((metrics.net_in_kbps.unwrap() - 40.0).abs() < 1e-6);
        assert!((metrics.net_out_kbps.unwrap() - 80.0).abs() < 1e-6);

        // AWS 暂不支持余额查询
        assert!(matches!(
            driver.get_billing_summary(&cred).unwrap_err(),
            CloudError::Unsupported(_)
        ));

        // 验证 CloudWatch 错误映射与密钥脱敏
        let err_url = spawn_aws_mock(|_| {
            (
                403,
                r#"<ErrorResponse><Error><Code>AccessDenied</Code><Message>Denied for SECRET_AWS_TEST AKIA_TEST</Message></Error><RequestId>cw-403</RequestId></ErrorResponse>"#.into(),
            )
        });
        let err_driver = AwsDriver::with_all_endpoints(None, None, Some(err_url));
        let err = err_driver
            .get_instance_metrics(&cred, "us-east-1", "i-1", 15)
            .unwrap_err();
        assert!(matches!(err, CloudError::Permission { .. }));
        assert!(!err.to_string().contains("SECRET_AWS_TEST"));
        assert!(!err.to_string().contains("AKIA_TEST"));
    }
}
