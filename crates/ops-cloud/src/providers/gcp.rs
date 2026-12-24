//! Google Cloud Platform (GCP) Compute Engine v1 REST API 驱动实现。

use super::{current_synced_at, map_provider_error, pagination_limit_error, MAX_CLOUD_PAGES};
use crate::driver::CloudDriver;
use crate::http::{redact_secrets, send_text_with_request_id, truncate_utf8_chars};
use crate::model::{
    format_port_range_slash, normalize_ingress_protocol, normalize_ipv4_cidr,
    parse_port_range_for_protocol, validate_cloud_region, AccountCredential, AccountIdentity,
    Capabilities, CloudDisk, CloudError, CloudInstance, CloudSnapshot, IngressRuleRequest,
    InstanceAction, InstanceKind, OpResult, ProviderKind, Region, SecurityGroup, SecurityGroupRule,
};
use crate::signer::gcp::{get_gcp_access_token_with_endpoint, parse_service_account_json};
use crate::signer::percent_encode;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use std::collections::{BTreeMap, HashMap, HashSet};

/// GCP Compute Engine v1 官方根端点。
const DEFAULT_GCP_COMPUTE_BASE_URL: &str = "https://compute.googleapis.com/compute/v1";

/// GCP 多云驱动。
#[derive(Debug, Clone, Default)]
pub struct GcpDriver {
    compute_endpoint_override: Option<String>,
    token_endpoint_override: Option<String>,
}

impl GcpDriver {
    /// 创建使用 GCP 官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoints(compute: Option<String>, token: Option<String>) -> Self {
        Self {
            compute_endpoint_override: compute,
            token_endpoint_override: token,
        }
    }

    fn compute_base_url(&self) -> String {
        self.compute_endpoint_override
            .as_deref()
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_GCP_COMPUTE_BASE_URL.to_string())
    }

    fn resolve_project_id(&self, cred: &AccountCredential) -> Result<String, CloudError> {
        let project_id = cred
            .extra_str("project_id")
            .map(str::to_string)
            .or_else(|| {
                parse_service_account_json(&cred.access_key_secret)
                    .ok()
                    .and_then(|sa| sa.project_id.clone())
            })
            .or_else(|| {
                let ak = cred.access_key_id.trim();
                if !ak.is_empty() && !ak.contains('@') {
                    Some(ak.to_string())
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                CloudError::Auth(
                    "GCP 账号缺少 project_id（请在 extra.project_id 或 Service Account JSON 中指定）"
                        .into(),
                )
            })?;

        validate_gcp_resource_segment(&project_id, "project_id", true)?;
        Ok(project_id)
    }

    fn call_compute(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&serde_json::Value>,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<serde_json::Value, CloudError> {
        let token =
            get_gcp_access_token_with_endpoint(cred, self.token_endpoint_override.as_deref())?;
        let secrets = [
            cred.access_key_secret.as_str(),
            cred.access_key_id.as_str(),
            token.as_str(),
        ];

        let mut url = format!("{}{}", self.compute_base_url(), path);
        if !query.is_empty() {
            let qs: String = query
                .iter()
                .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
                .collect::<Vec<_>>()
                .join("&");
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&qs);
        }

        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", token);
        let auth_val = HeaderValue::from_str(&bearer)
            .map_err(|e| CloudError::Auth(format!("构造 GCP Authorization 头失败: {}", e)))?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let body_bytes = if let Some(json_body) = body {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            Some(json_body.to_string().into_bytes())
        } else {
            None
        };

        let raw = send_text_with_request_id(
            method,
            &url,
            headers,
            body_bytes,
            &secrets,
            &["x-guploader-uploadid", "x-request-id"],
        )?;
        let (status, req_id_hdr, text) = (raw.status, raw.request_id, raw.body);

        if text.trim().is_empty() {
            if status >= 400 {
                return Err(map_provider_error(
                    ProviderKind::Gcp,
                    status,
                    "",
                    "GCP Compute Engine 返回空错误响应",
                    req_id_hdr,
                    action_hint,
                ));
            }
            return Ok(serde_json::json!({}));
        }

        let parsed: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| CloudError::Api {
                code: format!("HTTP_{}", status),
                message: format!(
                    "解析 GCP 响应 JSON 失败 ({}): {}",
                    e,
                    truncate_utf8_chars(&redact_secrets(&text, &secrets), 240)
                ),
                request_id: req_id_hdr.clone(),
            })?;

        let has_err = parsed
            .get("error")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
        if status >= 400 || has_err {
            return Err(map_gcp_compute_error(
                status,
                &parsed,
                req_id_hdr,
                &secrets,
                action_hint,
            ));
        }

        Ok(parsed)
    }

    fn fetch_all_instances_raw(
        &self,
        cred: &AccountCredential,
        project_id: &str,
    ) -> Result<Vec<(String, serde_json::Value)>, CloudError> {
        let path = format!("/projects/{}/aggregated/instances", project_id);
        let mut results = Vec::new();
        let mut page_token: Option<String> = None;

        for _page in 0..MAX_CLOUD_PAGES {
            let mut query = vec![("maxResults", "500")];
            let token_holder;
            if let Some(ref pt) = page_token {
                token_holder = pt.clone();
                query.push(("pageToken", token_holder.as_str()));
            }
            let body = self.call_compute(
                Method::GET,
                &path,
                &query,
                None,
                cred,
                "compute.instances.list",
            )?;

            if let Some(items_map) = body["items"].as_object() {
                for (scope_key, scope_val) in items_map {
                    let scope_zone = scope_key.strip_prefix("zones/").unwrap_or("");
                    if let Some(arr) = scope_val["instances"].as_array() {
                        for inst in arr {
                            let zone =
                                extract_last_segment(inst["zone"].as_str().unwrap_or(scope_zone));
                            results.push((zone, inst.clone()));
                        }
                    }
                }
            }

            page_token = body["nextPageToken"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if page_token.is_none() {
                return Ok(results);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Gcp,
            "compute.instances.list",
        ))
    }

    fn fetch_region_instances_raw(
        &self,
        cred: &AccountCredential,
        project_id: &str,
        region: &str,
    ) -> Result<Vec<(String, serde_json::Value)>, CloudError> {
        let all = self.fetch_all_instances_raw(cred, project_id)?;
        Ok(all
            .into_iter()
            .filter(|(zone, _)| zone_belongs_to_region(zone, region))
            .collect())
    }

    fn fetch_region_disks_raw(
        &self,
        cred: &AccountCredential,
        project_id: &str,
        region: &str,
    ) -> Result<Vec<(String, serde_json::Value)>, CloudError> {
        let path = format!("/projects/{}/aggregated/disks", project_id);
        let mut results = Vec::new();
        let mut page_token: Option<String> = None;

        for _page in 0..MAX_CLOUD_PAGES {
            let mut query = vec![("maxResults", "500")];
            let token_holder;
            if let Some(ref pt) = page_token {
                token_holder = pt.clone();
                query.push(("pageToken", token_holder.as_str()));
            }
            let body =
                self.call_compute(Method::GET, &path, &query, None, cred, "compute.disks.list")?;

            if let Some(items_map) = body["items"].as_object() {
                for (scope_key, scope_val) in items_map {
                    let scope_zone = scope_key.strip_prefix("zones/").unwrap_or("");
                    if let Some(arr) = scope_val["disks"].as_array() {
                        for disk in arr {
                            let zone =
                                extract_last_segment(disk["zone"].as_str().unwrap_or(scope_zone));
                            if zone_belongs_to_region(&zone, region) {
                                results.push((zone, disk.clone()));
                            }
                        }
                    }
                }
            }

            page_token = body["nextPageToken"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if page_token.is_none() {
                return Ok(results);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Gcp,
            "compute.disks.list",
        ))
    }

    fn fetch_firewalls_raw(
        &self,
        cred: &AccountCredential,
        project_id: &str,
    ) -> Result<Vec<serde_json::Value>, CloudError> {
        let path = format!("/projects/{}/global/firewalls", project_id);
        let mut results = Vec::new();
        let mut page_token: Option<String> = None;

        for _page in 0..MAX_CLOUD_PAGES {
            let mut query = vec![("maxResults", "500")];
            let token_holder;
            if let Some(ref pt) = page_token {
                token_holder = pt.clone();
                query.push(("pageToken", token_holder.as_str()));
            }
            let mut body = self.call_compute(
                Method::GET,
                &path,
                &query,
                None,
                cred,
                "compute.firewalls.list",
            )?;
            if let Some(arr) = body["items"].as_array_mut() {
                results.append(arr);
            }
            page_token = body["nextPageToken"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if page_token.is_none() {
                return Ok(results);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Gcp,
            "compute.firewalls.list",
        ))
    }
}

impl CloudDriver for GcpDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Gcp
    }

    fn capabilities(&self) -> Capabilities {
        ProviderKind::Gcp.capabilities()
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let sa = parse_service_account_json(&cred.access_key_secret)?;
        let project_id = self.resolve_project_id(cred)?;
        let path = format!("/projects/{}", project_id);
        let body = self.call_compute(
            Method::GET,
            &path,
            &[],
            None,
            cred,
            "resourcemanager.projects.get",
        )?;

        let resolved_name = body["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&project_id)
            .to_string();
        let project_num = json_id_to_string(&body["id"]);
        let display_name = if project_num.is_empty() {
            format!("{} ({})", resolved_name, sa.client_email)
        } else {
            format!("{} #{} ({})", resolved_name, project_num, sa.client_email)
        };

        Ok(AccountIdentity {
            account_id: resolved_name,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let project_id = self.resolve_project_id(cred)?;
        let path = format!("/projects/{}/regions", project_id);
        let mut regions = Vec::new();
        let mut page_token: Option<String> = None;

        for _page in 0..MAX_CLOUD_PAGES {
            let mut query = vec![("maxResults", "500")];
            let token_holder;
            if let Some(ref pt) = page_token {
                token_holder = pt.clone();
                query.push(("pageToken", token_holder.as_str()));
            }
            let body = self.call_compute(
                Method::GET,
                &path,
                &query,
                None,
                cred,
                "compute.regions.list",
            )?;
            if let Some(arr) = body["items"].as_array() {
                for item in arr {
                    let id = item["name"].as_str().unwrap_or("").trim();
                    if id.is_empty() || validate_cloud_region(id).is_err() {
                        continue;
                    }
                    if item["status"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("DOWN"))
                    {
                        continue;
                    }
                    let desc = item["description"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(id);
                    regions.push(Region::new(id, desc));
                }
            }
            page_token = body["nextPageToken"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if page_token.is_none() {
                return Ok(regions);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Gcp,
            "compute.regions.list",
        ))
    }

    fn is_global_instance_list(&self) -> bool {
        true
    }

    fn list_instances_for_regions(
        &self,
        cred: &AccountCredential,
        regions: &[String],
    ) -> Result<HashMap<String, Vec<CloudInstance>>, CloudError> {
        let mut grouped = HashMap::with_capacity(regions.len());
        for region in regions {
            validate_cloud_region(region).map_err(CloudError::Unsupported)?;
            grouped.entry(region.clone()).or_insert_with(Vec::new);
        }
        if grouped.is_empty() {
            return Ok(grouped);
        }
        let project_id = self.resolve_project_id(cred)?;
        let synced_at = current_synced_at();
        let all = self.fetch_all_instances_raw(cred, &project_id)?;
        for (zone, inst) in &all {
            for region in regions {
                if zone_belongs_to_region(zone, region) {
                    if let Some(bucket) = grouped.get_mut(region) {
                        bucket.push(parse_gcp_instance(inst, cred, region, zone, &synced_at));
                    }
                }
            }
        }
        Ok(grouped)
    }

    fn list_instances(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let project_id = self.resolve_project_id(cred)?;
        let synced_at = current_synced_at();
        let raw = self.fetch_region_instances_raw(cred, &project_id, region)?;
        Ok(raw
            .iter()
            .map(|(zone, inst)| parse_gcp_instance(inst, cred, region, zone, &synced_at))
            .collect())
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
                "GCP 当前仅支持 GCE 标准虚拟机 (vm) 操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let project_id = self.resolve_project_id(cred)?;
        let region_instances = self.fetch_region_instances_raw(cred, &project_id, region)?;

        let mut target_map: HashMap<String, (String, String)> = HashMap::new();
        for (zone, inst) in &region_instances {
            let id_str = json_id_to_string(&inst["id"]);
            let name_str = inst["name"].as_str().unwrap_or("").trim().to_string();
            let resource_ref = if !name_str.is_empty() {
                name_str.clone()
            } else {
                id_str.clone()
            };
            if !id_str.is_empty() {
                target_map.insert(id_str, (zone.clone(), resource_ref.clone()));
            }
            if !name_str.is_empty() {
                target_map.insert(name_str, (zone.clone(), resource_ref));
            }
        }

        let (op_suffix, perm_hint) = match action {
            InstanceAction::Start => ("start", "compute.instances.start"),
            InstanceAction::Stop => ("stop", "compute.instances.stop"),
            InstanceAction::Reboot => ("reset", "compute.instances.reset"),
        };

        let mut op_names = Vec::new();
        for req_id in instance_ids {
            let trimmed = req_id.trim();
            let (zone, resource_ref) = target_map.get(trimmed).ok_or_else(|| CloudError::Api {
                code: "InstanceNotFound".into(),
                message: format!("在 GCP 区域 {} 未找到实例 {}", region, trimmed),
                request_id: None,
            })?;
            validate_gcp_resource_segment(zone, "zone", false)?;
            validate_gcp_resource_segment(resource_ref, "instance", false)?;

            let path = format!(
                "/projects/{}/zones/{}/instances/{}/{}",
                project_id, zone, resource_ref, op_suffix
            );
            let resp = self.call_compute(Method::POST, &path, &[], None, cred, perm_hint)?;
            if let Some(op_name) = resp["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                op_names.push(op_name.to_string());
            }
        }

        Ok(OpResult {
            action,
            region: region.to_string(),
            instance_ids: instance_ids.to_vec(),
            request_id: op_names.join(","),
            message: format!(
                "已提交 GCP GCE {} 请求（{} 台）",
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

        let project_id = self.resolve_project_id(cred)?;
        let region_instances = self.fetch_region_instances_raw(cred, &project_id, region)?;
        let matched = region_instances
            .iter()
            .find(|(_, inst)| {
                json_id_to_string(&inst["id"]) == inst_id
                    || inst["name"].as_str().map(str::trim) == Some(inst_id)
            })
            .map(|(_, inst)| inst);

        let Some(inst) = matched else {
            return Err(CloudError::Api {
                code: "InstanceNotFound".into(),
                message: format!("在 GCP 区域 {} 未找到实例 {}", region, inst_id),
                request_id: None,
            });
        };

        let mut instance_networks: HashSet<String> = HashSet::new();
        let mut instance_tags: HashSet<String> = HashSet::new();
        let mut instance_service_accounts: HashSet<String> = HashSet::new();
        if let Some(nics) = inst["networkInterfaces"].as_array() {
            for nic in nics {
                if let Some(net) = nic["network"].as_str() {
                    let short = extract_last_segment(net);
                    if !short.is_empty() {
                        instance_networks.insert(short);
                    }
                }
            }
        }
        if let Some(tags) = inst["tags"]["items"].as_array() {
            for t in tags {
                if let Some(s) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    instance_tags.insert(s.to_string());
                }
            }
        }
        if let Some(sas) = inst["serviceAccounts"].as_array() {
            for sa in sas {
                if let Some(email) = sa["email"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    instance_service_accounts.insert(email.to_string());
                }
            }
        }

        let firewalls = self.fetch_firewalls_raw(cred, &project_id)?;
        let mut grouped: BTreeMap<String, Vec<SecurityGroupRule>> = BTreeMap::new();

        for fw in &firewalls {
            if fw["disabled"].as_bool() == Some(true) {
                continue;
            }
            let fw_network = extract_last_segment(fw["network"].as_str().unwrap_or("default"));
            if !instance_networks.is_empty() && !instance_networks.contains(&fw_network) {
                continue;
            }

            // 若规则限定了 targetTags 或 targetServiceAccounts，实例必须命中其中之一；否则对全 VPC 生效
            let target_tags = fw["targetTags"].as_array().filter(|a| !a.is_empty());
            let target_sas = fw["targetServiceAccounts"]
                .as_array()
                .filter(|a| !a.is_empty());
            if target_tags.is_some() || target_sas.is_some() {
                let tag_hit = target_tags.is_some_and(|targets| {
                    targets
                        .iter()
                        .filter_map(|t| t.as_str().map(str::trim))
                        .any(|t| instance_tags.contains(t))
                });
                let sa_hit = target_sas.is_some_and(|targets| {
                    targets
                        .iter()
                        .filter_map(|t| t.as_str().map(str::trim))
                        .any(|t| instance_service_accounts.contains(t))
                });
                if !tag_hit && !sa_hit {
                    continue;
                }
            }

            let entry = grouped.entry(fw_network).or_default();
            parse_gcp_firewall_rules(fw, entry);
        }

        // 确保实例关联 VPC 至少返回一个可操作的组（即使暂无匹配规则）
        for net in &instance_networks {
            grouped.entry(net.clone()).or_default();
        }

        Ok(grouped
            .into_iter()
            .map(|(net, rules)| SecurityGroup {
                id: net.clone(),
                name: format!("VPC 防火墙 ({})", net),
                description: format!("GCP VPC 网络 {} 生效的防火墙规则", net),
                rules,
            })
            .collect())
    }

    fn authorize_ingress_with_rule_id(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<(OpResult, Option<String>), CloudError> {
        let op = self.authorize_ingress(cred, region, req)?;
        let rule_id = op.instance_ids.first().cloned();
        Ok((op, rule_id))
    }

    fn authorize_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let inst_id = req.instance_id.trim();
        if inst_id.is_empty() {
            return Err(CloudError::Unsupported(
                "GCP 临时防火墙放行必须指定目标实例 ID（拒绝静默创建全 VPC 放行规则）".into(),
            ));
        }
        let project_id = self.resolve_project_id(cred)?;
        let region_instances = self.fetch_region_instances_raw(cred, &project_id, region)?;
        let inst = region_instances
            .iter()
            .find(|(_, inst)| {
                json_id_to_string(&inst["id"]) == inst_id
                    || inst["name"].as_str().map(str::trim) == Some(inst_id)
            })
            .map(|(_, inst)| inst)
            .ok_or_else(|| CloudError::Api {
                code: "InstanceNotFound".into(),
                message: format!("在 GCP 区域 {} 未找到目标实例 {}", region, inst_id),
                request_id: None,
            })?;

        let target_tags: Vec<String> = inst["tags"]["items"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let target_sas: Vec<String> = inst["serviceAccounts"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v["email"].as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        if target_tags.is_empty() && target_sas.is_empty() {
            return Err(CloudError::Unsupported(format!(
                "GCP 实例 {} 未配置网络标签（tags.items）或服务账号（serviceAccounts），为防止误放行整个 VPC 已拒绝创建防火墙规则；请先为实例添加网络标签或绑定服务账号",
                inst_id
            )));
        }

        let proto = normalize_ingress_protocol(&req.protocol)?;
        let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
        let cidr = normalize_ipv4_cidr(&req.cidr)?;

        let sg_raw = req.security_group_id.trim();
        let network_name = if sg_raw.is_empty() {
            "default".to_string()
        } else {
            extract_last_segment(sg_raw)
        };
        validate_gcp_resource_segment(&network_name, "network", false)?;

        let fw_name = build_gcp_firewall_name(proto, ports);
        let allowed_entry = build_gcp_allowed_entry(proto, ports);
        let desc = if req.description.trim().is_empty() {
            format!("OpsBatch 临时入站放行 ({})", cidr)
        } else {
            req.description.trim().to_string()
        };

        let mut payload = serde_json::json!({
            "name": fw_name,
            "description": desc,
            "network": format!("projects/{}/global/networks/{}", project_id, network_name),
            "direction": "INGRESS",
            "priority": 1000,
            "sourceRanges": [cidr],
            "allowed": [allowed_entry],
        });
        if !target_tags.is_empty() {
            payload["targetTags"] = serde_json::json!(target_tags);
        } else {
            payload["targetServiceAccounts"] = serde_json::json!(target_sas);
        }

        let path = format!("/projects/{}/global/firewalls", project_id);
        let resp = self.call_compute(
            Method::POST,
            &path,
            &[],
            Some(&payload),
            cred,
            "compute.firewalls.create",
        )?;
        let op_name = resp["name"].as_str().unwrap_or("").trim().to_string();

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![fw_name.clone()],
            request_id: op_name,
            message: format!("已创建 GCP VPC {} 入站防火墙规则 {}", network_name, fw_name),
        })
    }

    fn revoke_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let project_id = self.resolve_project_id(cred)?;
        let sg_raw = req.security_group_id.trim();
        if sg_raw.is_empty() {
            return Err(CloudError::Unsupported("防火墙或 VPC 标识不能为空".into()));
        }

        let proto = normalize_ingress_protocol(&req.protocol)?;
        let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
        let target_port_slash = format_port_range_slash(proto, ports);
        let cidr = normalize_ipv4_cidr(&req.cidr)?;

        let target_fw_name = if sg_raw.starts_with("opsbatch-") {
            validate_gcp_resource_segment(sg_raw, "firewall", false)?;
            sg_raw.to_string()
        } else {
            let firewalls = self.fetch_firewalls_raw(cred, &project_id)?;
            firewalls
                .iter()
                .find(|fw| {
                    gcp_opsbatch_firewall_matches(fw, sg_raw, proto, &target_port_slash, &cidr)
                })
                .and_then(|fw| fw["name"].as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CloudError::Api {
                    code: "FirewallNotFound".into(),
                    message: format!(
                        "未找到匹配的 GCP 临时防火墙规则 ({} {} {})",
                        proto, target_port_slash, cidr
                    ),
                    request_id: None,
                })?
                .to_string()
        };

        validate_gcp_resource_segment(&target_fw_name, "firewall", false)?;
        let path = format!(
            "/projects/{}/global/firewalls/{}",
            project_id, target_fw_name
        );
        let resp = self.call_compute(
            Method::DELETE,
            &path,
            &[],
            None,
            cred,
            "compute.firewalls.delete",
        )?;
        let op_name = resp["name"].as_str().unwrap_or("").trim().to_string();

        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![target_fw_name.clone()],
            request_id: op_name,
            message: format!("已删除 GCP 防火墙入站规则 {}", target_fw_name),
        })
    }

    fn list_disks(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let project_id = self.resolve_project_id(cred)?;
        let inst_filter = instance_id.trim();

        // 若传入的是实例数值 ID，则先查出实例 name 以便匹配 disk.users URL
        let mut filter_names: HashSet<String> = HashSet::new();
        if !inst_filter.is_empty() {
            filter_names.insert(inst_filter.to_string());
            let region_instances = self.fetch_region_instances_raw(cred, &project_id, region)?;
            for (_, inst) in &region_instances {
                let id_str = json_id_to_string(&inst["id"]);
                let name_str = inst["name"].as_str().unwrap_or("").trim();
                if id_str == inst_filter || name_str == inst_filter {
                    if !name_str.is_empty() {
                        filter_names.insert(name_str.to_string());
                    }
                    if !id_str.is_empty() {
                        filter_names.insert(id_str);
                    }
                }
            }
        }

        let raw_disks = self.fetch_region_disks_raw(cred, &project_id, region)?;
        let mut out = Vec::new();
        for (zone, d) in &raw_disks {
            let disk = parse_gcp_disk(d, region, zone);
            if !filter_names.is_empty() && !filter_names.contains(&disk.instance_id) {
                continue;
            }
            out.push(disk);
        }
        Ok(out)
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

        let project_id = self.resolve_project_id(cred)?;
        let raw_disks = self.fetch_region_disks_raw(cred, &project_id, region)?;
        let (zone, disk_name) = raw_disks
            .iter()
            .find(|(_, d)| {
                d["name"].as_str().map(str::trim) == Some(did) || json_id_to_string(&d["id"]) == did
            })
            .map(|(z, d)| {
                let name = d["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(did)
                    .to_string();
                (z.clone(), name)
            })
            .ok_or_else(|| CloudError::Api {
                code: "DiskNotFound".into(),
                message: format!("在 GCP 区域 {} 未找到磁盘 {}", region, did),
                request_id: None,
            })?;

        validate_gcp_resource_segment(&zone, "zone", false)?;
        validate_gcp_resource_segment(&disk_name, "disk", false)?;

        let snap_name = sanitize_gcp_snapshot_name(name);
        let mut payload = serde_json::json!({ "name": snap_name });
        if !name.trim().is_empty() {
            payload["description"] = serde_json::Value::String(name.trim().to_string());
        }

        let path = format!(
            "/projects/{}/zones/{}/disks/{}/createSnapshot",
            project_id, zone, disk_name
        );
        let resp = self.call_compute(
            Method::POST,
            &path,
            &[],
            Some(&payload),
            cred,
            "compute.disks.createSnapshot",
        )?;
        let op_name = resp["name"].as_str().unwrap_or("").trim().to_string();

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snap_name.clone()],
            request_id: op_name,
            message: format!("已为 GCP 磁盘 {} 创建快照 {}", disk_name, snap_name),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let project_id = self.resolve_project_id(cred)?;
        let path = format!("/projects/{}/global/snapshots", project_id);
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());

        let mut snapshots = Vec::new();
        let mut page_token: Option<String> = None;

        for _page in 0..MAX_CLOUD_PAGES {
            let mut query = vec![("maxResults", "500")];
            let token_holder;
            if let Some(ref pt) = page_token {
                token_holder = pt.clone();
                query.push(("pageToken", token_holder.as_str()));
            }
            let body = self.call_compute(
                Method::GET,
                &path,
                &query,
                None,
                cred,
                "compute.snapshots.list",
            )?;
            if let Some(arr) = body["items"].as_array() {
                for s in arr {
                    let snap = parse_gcp_snapshot(s, region);
                    if let Some(filter) = disk_filter {
                        let source_id = json_id_to_string(&s["sourceDiskId"]);
                        if snap.disk_id != filter && source_id != filter {
                            continue;
                        }
                    }
                    snapshots.push(snap);
                }
            }
            page_token = body["nextPageToken"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if page_token.is_none() {
                return Ok(snapshots);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Gcp,
            "compute.snapshots.list",
        ))
    }
}

fn validate_gcp_resource_segment(
    value: &str,
    field: &str,
    allow_colon: bool,
) -> Result<(), CloudError> {
    let trimmed = value.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= 128
        && !trimmed.contains("..")
        && trimmed.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || b == b'-'
                || b == b'_'
                || b == b'.'
                || (allow_colon && b == b':')
        });
    if !ok {
        return Err(CloudError::Unsupported(format!(
            "GCP {} 格式非法: {}",
            field,
            truncate_utf8_chars(trimmed, 40)
        )));
    }
    Ok(())
}

fn extract_last_segment(url_or_name: &str) -> String {
    url_or_name
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn zone_belongs_to_region(zone: &str, region: &str) -> bool {
    zone == region || zone.starts_with(&format!("{}-", region))
}

fn json_id_to_string(val: &serde_json::Value) -> String {
    if let Some(s) = val.as_str() {
        s.trim().to_string()
    } else if let Some(n) = val.as_u64() {
        n.to_string()
    } else {
        String::new()
    }
}

fn json_u64_flexible(val: &serde_json::Value) -> u64 {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .unwrap_or(0)
}

fn normalize_gcp_status(raw: &str) -> String {
    match raw.trim().to_ascii_uppercase().as_str() {
        "RUNNING" => "running".to_string(),
        "TERMINATED" | "STOPPED" => "stopped".to_string(),
        "PROVISIONING" | "STAGING" => "starting".to_string(),
        "STOPPING" | "SUSPENDING" => "stopping".to_string(),
        "SUSPENDED" => "suspended".to_string(),
        "" => "unknown".to_string(),
        other => other.to_ascii_lowercase(),
    }
}

fn parse_gcp_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    zone: &str,
    synced_at: &str,
) -> CloudInstance {
    let name = inst["name"].as_str().unwrap_or("").trim().to_string();
    let id_str = json_id_to_string(&inst["id"]);
    let instance_id = if !id_str.is_empty() {
        id_str
    } else {
        name.clone()
    };

    let mut private_ip = String::new();
    let mut public_ip = String::new();
    if let Some(nics) = inst["networkInterfaces"].as_array() {
        for nic in nics {
            if private_ip.is_empty() {
                if let Some(ip) = nic["networkIP"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    private_ip = ip.to_string();
                }
            }
            if public_ip.is_empty() {
                if let Some(acs) = nic["accessConfigs"].as_array() {
                    for ac in acs {
                        if let Some(ip) = ac["natIP"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            public_ip = ip.to_string();
                            break;
                        }
                    }
                }
            }
        }
    }

    let os = inst["disks"]
        .as_array()
        .and_then(|disks| {
            disks
                .iter()
                .find(|d| d["boot"].as_bool() == Some(true))
                .or_else(|| disks.first())
        })
        .and_then(|d| {
            d["licenses"]
                .as_array()
                .and_then(|l| l.first())
                .and_then(|v| v.as_str())
                .map(extract_last_segment)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "linux".to_string());

    let charge_type = if inst["scheduling"]["preemptible"].as_bool() == Some(true)
        || inst["scheduling"]["provisioningModel"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("SPOT"))
    {
        "spot".to_string()
    } else {
        "on-demand".to_string()
    };

    let mut tags = BTreeMap::new();
    if let Some(labels) = inst["labels"].as_object() {
        for (k, v) in labels {
            tags.insert(k.clone(), v.as_str().unwrap_or("").to_string());
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Gcp,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id,
        kind: InstanceKind::Vm,
        name,
        public_ip,
        private_ip,
        os,
        status: normalize_gcp_status(inst["status"].as_str().unwrap_or("")),
        instance_type: extract_last_segment(inst["machineType"].as_str().unwrap_or("")),
        zone: zone.to_string(),
        charge_type,
        expire_at: String::new(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn format_gcp_ports(proto: &str, ports: Option<&serde_json::Value>) -> String {
    if proto == "all" || proto == "icmp" {
        return "-1/-1".to_string();
    }
    let Some(arr) = ports.and_then(|v| v.as_array()) else {
        return "1/65535".to_string();
    };
    if arr.is_empty() {
        return "1/65535".to_string();
    }
    arr.iter()
        .filter_map(|p| p.as_str().map(str::trim))
        .filter(|s| !s.is_empty())
        .map(|s| {
            if let Some((a, b)) = s.split_once('-') {
                format!("{}/{}", a.trim(), b.trim())
            } else {
                format!("{}/{}", s, s)
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// 仅精确匹配由 OpsBatch 创建且只包含单一目标 CIDR 与单一目标协议/端口的入站防火墙，
/// 严防按多源/多端口复合规则误删既有生产防火墙。
fn gcp_opsbatch_firewall_matches(
    fw: &serde_json::Value,
    sg_raw: &str,
    proto: &str,
    target_port_slash: &str,
    cidr: &str,
) -> bool {
    let name = fw["name"].as_str().unwrap_or("").trim();
    if !name.starts_with("opsbatch-") {
        return false;
    }
    let net = extract_last_segment(fw["network"].as_str().unwrap_or("default"));
    if net != extract_last_segment(sg_raw) {
        return false;
    }
    let dir = fw["direction"].as_str().unwrap_or("INGRESS");
    if !dir.eq_ignore_ascii_case("INGRESS") {
        return false;
    }
    if fw["denied"].as_array().is_some_and(|d| !d.is_empty()) {
        return false;
    }
    let Some(sources) = fw["sourceRanges"].as_array() else {
        return false;
    };
    if sources.len() != 1 || sources[0].as_str().map(str::trim) != Some(cidr) {
        return false;
    }
    let Some(allowed) = fw["allowed"].as_array() else {
        return false;
    };
    if allowed.len() != 1 {
        return false;
    }
    let mut rules = Vec::new();
    parse_gcp_firewall_rules(fw, &mut rules);
    rules.len() == 1
        && rules[0].policy == "accept"
        && rules[0].protocol == proto
        && rules[0].port_range == target_port_slash
        && rules[0].cidr == cidr
}

fn parse_gcp_firewall_rules(fw: &serde_json::Value, out: &mut Vec<SecurityGroupRule>) {
    let fw_name = fw["name"].as_str().unwrap_or("").trim();
    let fw_desc = fw["description"].as_str().unwrap_or("").trim();
    let description = if fw_desc.is_empty() {
        fw_name.to_string()
    } else if fw_name.is_empty() {
        fw_desc.to_string()
    } else {
        format!("[{}] {}", fw_name, fw_desc)
    };

    let direction = match fw["direction"]
        .as_str()
        .unwrap_or("INGRESS")
        .to_ascii_uppercase()
        .as_str()
    {
        "EGRESS" => "egress".to_string(),
        _ => "ingress".to_string(),
    };

    let cidrs: Vec<String> = if direction == "egress" {
        fw["destinationRanges"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        fw["sourceRanges"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let cidr_list = if cidrs.is_empty() {
        vec![String::new()]
    } else {
        cidrs
    };

    for (field, policy) in [("allowed", "accept"), ("denied", "drop")] {
        if let Some(entries) = fw[field].as_array() {
            for entry in entries {
                let raw_proto = entry["IPProtocol"]
                    .as_str()
                    .unwrap_or("all")
                    .trim()
                    .to_ascii_lowercase();
                let proto = if raw_proto == "-1" {
                    "all".to_string()
                } else {
                    raw_proto
                };
                let port_range = format_gcp_ports(&proto, entry.get("ports"));
                for cidr in &cidr_list {
                    out.push(SecurityGroupRule {
                        direction: direction.clone(),
                        protocol: proto.clone(),
                        port_range: port_range.clone(),
                        cidr: cidr.clone(),
                        policy: policy.to_string(),
                        description: description.clone(),
                    });
                }
            }
        }
    }
}

fn build_gcp_firewall_name(proto: &str, ports: Option<(u16, u16)>) -> String {
    let ts = chrono::Utc::now().timestamp_millis();
    let port_tag = match ports {
        Some((s, e)) if s == e => format!("p{}", s),
        Some((s, e)) => format!("p{}-{}", s, e),
        None => "all".to_string(),
    };
    format!("opsbatch-{}-{}-{}", proto, port_tag, ts)
}

fn build_gcp_allowed_entry(proto: &str, ports: Option<(u16, u16)>) -> serde_json::Value {
    let ip_proto = if proto == "all" { "all" } else { proto };
    match (ip_proto, ports) {
        ("all", _) | ("icmp", _) => serde_json::json!({ "IPProtocol": ip_proto }),
        (_, Some((s, e))) => {
            let port_spec = if s == e {
                s.to_string()
            } else {
                format!("{}-{}", s, e)
            };
            serde_json::json!({
                "IPProtocol": ip_proto,
                "ports": [port_spec]
            })
        }
        (_, None) => serde_json::json!({ "IPProtocol": ip_proto }),
    }
}

fn parse_gcp_disk(d: &serde_json::Value, region: &str, zone: &str) -> CloudDisk {
    let name = d["name"].as_str().unwrap_or("").trim().to_string();
    let disk_id = if !name.is_empty() {
        name.clone()
    } else {
        json_id_to_string(&d["id"])
    };
    let instance_id = d["users"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .map(extract_last_segment)
        .unwrap_or_default();
    let disk_type = if d["licenses"].as_array().is_some_and(|a| !a.is_empty()) {
        "system".to_string()
    } else {
        "data".to_string()
    };

    CloudDisk {
        disk_id,
        name,
        size_gb: json_u64_flexible(&d["sizeGb"]),
        category: extract_last_segment(d["type"].as_str().unwrap_or("")),
        disk_type,
        status: d["status"].as_str().unwrap_or("").trim().to_string(),
        instance_id,
        region: region.to_string(),
        zone: zone.to_string(),
        encrypted: d.get("diskEncryptionKey").is_some_and(|v| !v.is_null()),
    }
}

fn parse_gcp_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    let name = s["name"].as_str().unwrap_or("").trim().to_string();
    let id_str = json_id_to_string(&s["id"]);
    let snapshot_id = if !name.is_empty() {
        name.clone()
    } else {
        id_str
    };
    let status = s["status"].as_str().unwrap_or("").trim().to_string();
    let progress = if status.eq_ignore_ascii_case("READY") {
        "100%".to_string()
    } else {
        String::new()
    };

    CloudSnapshot {
        snapshot_id,
        name,
        disk_id: extract_last_segment(s["sourceDisk"].as_str().unwrap_or("")),
        size_gb: json_u64_flexible(&s["diskSizeGb"]),
        status,
        progress,
        created_at: s["creationTimestamp"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        region: region.to_string(),
    }
}

fn sanitize_gcp_snapshot_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if !trimmed.is_empty() && trimmed.as_bytes()[0].is_ascii_lowercase() {
        let truncated: String = trimmed.chars().take(60).collect();
        truncated.trim_end_matches('-').to_string()
    } else {
        format!("snap-{}", chrono::Utc::now().timestamp_millis())
    }
}

fn map_gcp_compute_error(
    status: u16,
    body: &serde_json::Value,
    request_id: Option<String>,
    secrets: &[&str],
    action_hint: &str,
) -> CloudError {
    let err_obj = &body["error"];
    let reason = err_obj["errors"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|e| e["reason"].as_str())
        .unwrap_or("")
        .trim();
    let status_str = err_obj["status"].as_str().unwrap_or("").trim();
    let raw_code = if !reason.is_empty() {
        reason
    } else if !status_str.is_empty() {
        status_str
    } else {
        ""
    };
    let msg = err_obj["message"]
        .as_str()
        .map(|m| redact_secrets(m, secrets))
        .unwrap_or_else(|| "GCP Compute Engine 返回未知错误".to_string());

    // GCP 限流有时返回 HTTP 403 + reason=rateLimitExceeded / userRateLimitExceeded
    let reason_lower = raw_code.to_ascii_lowercase();
    let effective_status = if status == 403
        && (reason_lower.contains("ratelimit") || reason_lower.contains("quotaexceeded"))
    {
        429
    } else {
        status
    };

    map_provider_error(
        ProviderKind::Gcp,
        effective_status,
        raw_code,
        &msg,
        request_id,
        action_hint,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const TEST_RSA_PKCS8_PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC2jNLRLl//0V1f\n\
b4T4hpYNNQzC+OVgBes/IFA0B3SqJJPuw/L/vRrV8YneaZHbCEB7LKgLNxFL9pXV\n\
Az9r9uUSUyCaSkBUbfHptlHclP9gIL95kCsH2U7JESk+YYoLVjTbTF3ADbRfp8I9\n\
hLim8AlYse/yNqgUBjBE27RB5DQCV9cvJBF4SqinTXVXy/dgsRUYpEAjFqTWwYbH\n\
XLUugu+SrB7swHq2VmBG7M2xTMEbMiS3axsRymFYDBur+kT+lOoSPyRJL1o+NWmS\n\
wqIp+IFCgtlrLLVEQgPdbYLfcYYFjUSeT980J2gatIG9Xv/ystZqZJM0LMIpV0zb\n\
PqrZI1TZAgMBAAECggEBAKJbBtiSRUExRLkvZvTeRjAC4ZG6ac6IFRy0sYBErUbx\n\
dzxgvAsldeuXgcX04IsMgMTMB7zJwjFsYv/rfomYMU2l7xYqOaKdkg0JYS8suSAW\n\
oBUO2qaFZ+O9xo+7klnY1vO/rJW12plEi6XJF60pSTbAMqaaY8xDYMStHlmIC5WU\n\
Z20Kk3C87vyguEMX6/cLiquerQOzeDt+0LudoD+3Xnueh1hG13urQDxjKclXttL+\n\
ZvveM5Fd9+LAzygLMlO90fyxjhBcYO43GeQZi9ANxpcz+rDli55tXQZ/kmLPR2rY\n\
gCmOacJFe03GZirls++qMtWo4SSYpeEZKBeWRBE67h0CgYEA4SNbtQ4fi5DHOZ8z\n\
vf6qBTKiz4wOVuT8SwwtQW7hIW+W9yT3HidhfCm2GsV0tr8QNoJo6qzyi6whu8BE\n\
IecijwuERBMb97FCAW8XpxUjhwSlQ+Rvd+rwzI1q8AE3D2QOSRQkOvWsaLQ70LQ8\n\
7FSpQB/U0Z59HdtCtzIdbMXnsdsCgYEAz5Lyw6PSQ3IeHrd7jXJ0wCsu9fHGUGZU\n\
w8y5xZoU5NXThUZpyXhxrt7qOT3NS/hCr8OS8e1zjdTzro6MyMGHUM//hlh9bhKf\n\
fdtwRKMP1AokZLIpmAlJA5wc8JNNIg+plMUI4+Uqt5EnoKbo3ut26FuGYmgcUR25\n\
QnnmhIxGFFsCgYEArCRa9J8t44r5qcdeysEzwvGqp0MRm8NOXRucZtGe9e/a4HG1\n\
Oasm0Mcb5HBiA3EntmYUTouakM02pdYmwj12oSVPJrXtxoAUVgBZd3mkRpJ4wuah\n\
jHFpWR4wS/7B2NTKT3pFEYfTIePdcIC/rHw3RT6RfQ3P4MpLwsNg2FCiDc0CgYBJ\n\
J5fpPT4oSPq2hqHDmvfslguJ4DitMzNigi9ipcgBUh6m1McJmyotoCBaJh7JTGhs\n\
O3f5TV8xOEDdXx3czt/aqkN63IrwFR4ipAiwF+vHJf/ngSbJj1QtMoK8gp1niK+S\n\
X9KfRq/EXCLkKo7dqYyRnVgCLID2UYxuEjocsrcsCwKBgH8E1MmSFSQ+5kQh0yv9\n\
l54zQRxtE4ktrIyS63uEc0c92FNEoFTCD0ANjNXxmAt8C7gY1lcEBKrQ43UcVhhU\n\
AqqogxWAUiYsJ2uPqWgME+ZC8GdRb1eMiVbigqHP0d0fh7elPAUfqlbAtuHI7QTt\n\
R3ar7+fjqNexvaMOua8FuuIu\n\
-----END PRIVATE KEY-----";

    fn test_cred(_token_url: &str) -> AccountCredential {
        let sa_json = serde_json::json!({
            "type": "service_account",
            "project_id": "gcp-ops-proj",
            "private_key_id": "k1",
            "private_key": TEST_RSA_PKCS8_PEM,
            "client_email": "ops@gcp-ops-proj.iam.gserviceaccount.com",
            "token_uri": crate::signer::gcp::DEFAULT_GCP_TOKEN_URI
        })
        .to_string();

        AccountCredential {
            account_id: "acc-gcp".into(),
            account_name: "gcp-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Gcp,
            access_key_id: "gcp-ops-proj".into(),
            access_key_secret: sa_json,
            extra: serde_json::json!({ "project_id": "gcp-ops-proj" }),
        }
    }

    fn spawn_gcp_mock<F>(handler: F) -> String
    where
        F: Fn(&str, &str) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 16384];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body_part = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let (status, body) = handler(first_line, body_part);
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
    fn gcp_verify_regions_aggregated_instances_and_lifecycle_work() {
        let mock_url = spawn_gcp_mock(|req_line, _body| {
            if req_line.starts_with("POST /token") {
                (
                    200,
                    serde_json::json!({
                        "access_token": "ya29.gcp-mock-tok",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /projects/gcp-ops-proj ") {
                (
                    200,
                    serde_json::json!({
                        "id": "9988776655",
                        "name": "gcp-ops-proj"
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /projects/gcp-ops-proj/regions") {
                (
                    200,
                    serde_json::json!({
                        "items": [
                            {"name": "us-central1", "description": "us-central1", "status": "UP"},
                            {"name": "down-region", "description": "down", "status": "DOWN"}
                        ]
                    })
                    .to_string(),
                )
            } else if req_line.contains("/aggregated/instances")
                && req_line.contains("pageToken=p2")
            {
                (
                    200,
                    serde_json::json!({
                        "items": {
                            "zones/us-central1-b": {
                                "instances": [{
                                    "id": "1002",
                                    "name": "gce-node-2",
                                    "status": "TERMINATED",
                                    "zone": "projects/gcp-ops-proj/zones/us-central1-b",
                                    "machineType": "projects/gcp-ops-proj/machineTypes/e2-small",
                                    "networkInterfaces": [{"networkIP": "10.128.0.3", "network": "projects/gcp-ops-proj/global/networks/default"}],
                                    "scheduling": {"preemptible": true}
                                }]
                            }
                        }
                    })
                    .to_string(),
                )
            } else if req_line.contains("/aggregated/instances") {
                (
                    200,
                    serde_json::json!({
                        "items": {
                            "zones/us-central1-a": {
                                "instances": [{
                                    "id": "1001",
                                    "name": "gce-node-1",
                                    "status": "RUNNING",
                                    "zone": "projects/gcp-ops-proj/zones/us-central1-a",
                                    "machineType": "projects/gcp-ops-proj/machineTypes/e2-medium",
                                    "networkInterfaces": [{
                                        "networkIP": "10.128.0.2",
                                        "network": "projects/gcp-ops-proj/global/networks/default",
                                        "accessConfigs": [{"natIP": "34.68.10.20"}]
                                    }],
                                    "disks": [{"boot": true, "licenses": ["projects/debian-cloud/global/licenses/debian-12-bookworm"]}],
                                    "labels": {"role": "web"},
                                    "tags": {"items": ["http-server"]}
                                }]
                            },
                            "zones/asia-east1-a": {
                                "instances": [{"id": "9999", "name": "other-region-vm", "status": "RUNNING"}]
                            }
                        },
                        "nextPageToken": "p2"
                    })
                    .to_string(),
                )
            } else if req_line.contains("/zones/us-central1-a/instances/gce-node-1/reset") {
                (200, serde_json::json!({"name": "op-reset-1"}).to_string())
            } else {
                (
                    404,
                    serde_json::json!({"error": {"code": 404, "message": "not found"}}).to_string(),
                )
            }
        });

        let token_url = format!("{}/token", mock_url);
        let cred = test_cred(&token_url);
        let driver = GcpDriver::with_endpoints(Some(mock_url), Some(token_url));

        let identity = driver.verify(&cred).unwrap();
        assert_eq!(identity.account_id, "gcp-ops-proj");
        assert!(identity.display_name.contains("9988776655"));

        let regions = driver.list_regions(&cred).unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id, "us-central1");

        let insts = driver.list_instances(&cred, "us-central1").unwrap();
        assert_eq!(insts.len(), 2);
        assert_eq!(insts[0].instance_id, "1001");
        assert_eq!(insts[0].public_ip, "34.68.10.20");
        assert_eq!(insts[0].private_ip, "10.128.0.2");
        assert_eq!(insts[0].status, "running");
        assert_eq!(insts[0].os, "debian-12-bookworm");
        assert_eq!(insts[0].tags.get("role").map(String::as_str), Some("web"));
        assert_eq!(insts[1].status, "stopped");
        assert_eq!(insts[1].charge_type, "spot");

        let op = driver
            .instance_action(
                &cred,
                "us-central1",
                InstanceKind::Vm,
                &["1001".into()],
                InstanceAction::Reboot,
            )
            .unwrap();
        assert_eq!(op.request_id, "op-reset-1");
    }

    #[test]
    fn gcp_firewalls_disks_and_snapshots_work() {
        let mock_url = spawn_gcp_mock(|req_line, _body| {
            if req_line.starts_with("POST /token") {
                (
                    200,
                    serde_json::json!({"access_token": "ya29.gcp-fw-tok", "expires_in": 3600})
                        .to_string(),
                )
            } else if req_line.contains("/aggregated/instances") {
                (
                    200,
                    serde_json::json!({
                        "items": {
                            "zones/us-central1-a": {
                                "instances": [{
                                    "id": "1001",
                                    "name": "gce-node-1",
                                    "networkInterfaces": [{"network": "projects/gcp-ops-proj/global/networks/default"}],
                                    "tags": {"items": ["ssh-allow"]}
                                }]
                            }
                        }
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /projects/gcp-ops-proj/global/firewalls") {
                (
                    200,
                    serde_json::json!({
                        "items": [
                            {
                                "name": "prod-multi-ssh",
                                "network": "projects/gcp-ops-proj/global/networks/default",
                                "direction": "INGRESS",
                                "targetTags": ["ssh-allow"],
                                "sourceRanges": ["203.0.113.10/32", "10.0.0.0/8"],
                                "allowed": [{"IPProtocol": "tcp", "ports": ["22"]}]
                            },
                            {
                                "name": "opsbatch-tcp-p22-1760000000",
                                "network": "projects/gcp-ops-proj/global/networks/default",
                                "direction": "INGRESS",
                                "targetTags": ["ssh-allow"],
                                "sourceRanges": ["203.0.113.10/32"],
                                "allowed": [{"IPProtocol": "tcp", "ports": ["22"]}]
                            },
                            {
                                "name": "other-tag-only",
                                "network": "projects/gcp-ops-proj/global/networks/default",
                                "direction": "INGRESS",
                                "targetTags": ["db-only"],
                                "sourceRanges": ["10.0.0.0/8"],
                                "allowed": [{"IPProtocol": "tcp", "ports": ["5432"]}]
                            }
                        ]
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("POST /projects/gcp-ops-proj/global/firewalls") {
                (200, serde_json::json!({"name": "op-fw-add"}).to_string())
            } else if req_line.starts_with(
                "DELETE /projects/gcp-ops-proj/global/firewalls/opsbatch-tcp-p22-1760000000",
            ) {
                (200, serde_json::json!({"name": "op-fw-del"}).to_string())
            } else if req_line.contains("/aggregated/disks") {
                (
                    200,
                    serde_json::json!({
                        "items": {
                            "zones/us-central1-a": {
                                "disks": [{
                                    "id": "5001",
                                    "name": "gce-node-1",
                                    "sizeGb": "50",
                                    "status": "READY",
                                    "type": "projects/gcp-ops-proj/zones/us-central1-a/diskTypes/pd-balanced",
                                    "users": ["projects/gcp-ops-proj/zones/us-central1-a/instances/gce-node-1"],
                                    "licenses": ["debian-12"]
                                }]
                            }
                        }
                    })
                    .to_string(),
                )
            } else if req_line.contains("/disks/gce-node-1/createSnapshot") {
                (200, serde_json::json!({"name": "op-snap-1"}).to_string())
            } else if req_line.starts_with("GET /projects/gcp-ops-proj/global/snapshots") {
                (
                    200,
                    serde_json::json!({
                        "items": [{
                            "id": "8001",
                            "name": "snap-boot-1",
                            "sourceDisk": "projects/gcp-ops-proj/zones/us-central1-a/disks/gce-node-1",
                            "diskSizeGb": "50",
                            "status": "READY",
                            "creationTimestamp": "2026-12-04T10:00:00Z"
                        }]
                    })
                    .to_string(),
                )
            } else {
                (400, "{}".into())
            }
        });

        let token_url = format!("{}/token", mock_url);
        let cred = test_cred(&token_url);
        let driver = GcpDriver::with_endpoints(Some(mock_url), Some(token_url));

        let sgs = driver
            .list_security_groups(&cred, "us-central1", "1001")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].id, "default");
        assert_eq!(sgs[0].rules.len(), 3);
        assert_eq!(sgs[0].rules[0].port_range, "22/22");

        let req = IngressRuleRequest {
            security_group_id: "default".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.10".into(),
            description: "ssh".into(),
            ttl_minutes: None,
            instance_id: "1001".into(),
            remote_rule_id: None,
        };
        assert_eq!(
            driver
                .authorize_ingress(&cred, "us-central1", &req)
                .unwrap()
                .request_id,
            "op-fw-add"
        );
        assert_eq!(
            driver
                .revoke_ingress(&cred, "us-central1", &req)
                .unwrap()
                .request_id,
            "op-fw-del"
        );

        let disks = driver.list_disks(&cred, "us-central1", "1001").unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].size_gb, 50);
        assert_eq!(disks[0].category, "pd-balanced");

        let snap_op = driver
            .create_snapshot(&cred, "us-central1", "gce-node-1", "Daily Backup")
            .unwrap();
        assert_eq!(snap_op.request_id, "op-snap-1");

        let snaps = driver
            .list_snapshots(&cred, "us-central1", Some("gce-node-1"))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].progress, "100%");
    }

    #[test]
    fn gcp_maps_401_403_429_errors_and_redacts_secrets() {
        let secrets = ["secret-private-key", "ya29.tok"];
        let err401 = map_gcp_compute_error(
            401,
            &serde_json::json!({"error": {"code": 401, "message": "Invalid credentials ya29.tok"}}),
            None,
            &secrets,
            "compute.instances.list",
        );
        assert!(matches!(err401, CloudError::Auth(_)));
        assert!(!err401.to_string().contains("ya29.tok"));

        let err403 = map_gcp_compute_error(
            403,
            &serde_json::json!({"error": {"code": 403, "status": "PERMISSION_DENIED", "message": "Required compute.instances.list"}}),
            None,
            &secrets,
            "compute.instances.list",
        );
        assert!(matches!(err403, CloudError::Permission { .. }));

        let err429 = map_gcp_compute_error(
            429,
            &serde_json::json!({"error": {"code": 429, "message": "Quota exceeded"}}),
            None,
            &secrets,
            "compute.instances.list",
        );
        assert!(err429.is_throttled());

        let err_rate403 = map_gcp_compute_error(
            403,
            &serde_json::json!({"error": {"code": 403, "errors": [{"reason": "rateLimitExceeded"}], "message": "Rate limit"}}),
            None,
            &secrets,
            "compute.instances.list",
        );
        assert!(err_rate403.is_throttled());
    }

    #[test]
    fn gcp_authorize_requires_instance_target_and_matches_service_account_firewalls() {
        let captured_post = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured_srv = std::sync::Arc::clone(&captured_post);
        let mock_url = spawn_gcp_mock(move |req_line, req_body| {
            if req_line.starts_with("POST /token") {
                (
                    200,
                    serde_json::json!({
                        "access_token": "ya29.gcp-sa-mock",
                        "expires_in": 3600,
                        "token_type": "Bearer"
                    })
                    .to_string(),
                )
            } else if req_line.contains("/aggregated/instances") {
                (
                    200,
                    serde_json::json!({
                        "items": {
                            "zones/us-central1-a": {
                                "instances": [
                                    {
                                        "id": "2001",
                                        "name": "gce-sa-only",
                                        "networkInterfaces": [{"network": "projects/gcp-ops-proj/global/networks/default"}],
                                        "serviceAccounts": [{"email": "app@gcp-ops-proj.iam.gserviceaccount.com"}]
                                    },
                                    {
                                        "id": "2002",
                                        "name": "gce-no-target",
                                        "networkInterfaces": [{"network": "projects/gcp-ops-proj/global/networks/default"}]
                                    }
                                ]
                            }
                        }
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /projects/gcp-ops-proj/global/firewalls") {
                (
                    200,
                    serde_json::json!({
                        "items": [
                            {
                                "name": "sa-scoped-fw",
                                "network": "projects/gcp-ops-proj/global/networks/default",
                                "direction": "INGRESS",
                                "targetServiceAccounts": ["app@gcp-ops-proj.iam.gserviceaccount.com"],
                                "sourceRanges": ["203.0.113.2/32"],
                                "allowed": [{"IPProtocol": "tcp", "ports": ["22"]}]
                            },
                            {
                                "name": "other-sa-fw",
                                "network": "projects/gcp-ops-proj/global/networks/default",
                                "direction": "INGRESS",
                                "targetServiceAccounts": ["other@gcp-ops-proj.iam.gserviceaccount.com"],
                                "sourceRanges": ["10.0.0.0/8"],
                                "allowed": [{"IPProtocol": "tcp", "ports": ["443"]}]
                            }
                        ]
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("POST /projects/gcp-ops-proj/global/firewalls") {
                *captured_srv.lock().unwrap() = req_body.to_string();
                (200, serde_json::json!({"name": "op-sa-fw"}).to_string())
            } else {
                (400, "{}".into())
            }
        });

        let token_url = format!("{}/token", mock_url);
        let cred = test_cred(&token_url);
        let driver = GcpDriver::with_endpoints(Some(mock_url), Some(token_url));

        // targetServiceAccounts 匹配
        let sgs = driver
            .list_security_groups(&cred, "us-central1", "2001")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].rules.len(), 1);
        assert_eq!(sgs[0].rules[0].cidr, "203.0.113.2/32");

        // 无 tags 与 serviceAccounts 时拒绝静默创建全 VPC 规则
        let no_target_req = IngressRuleRequest {
            security_group_id: "default".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.9".into(),
            description: "should reject".into(),
            ttl_minutes: None,
            instance_id: "2002".into(),
            remote_rule_id: None,
        };
        assert!(matches!(
            driver.authorize_ingress(&cred, "us-central1", &no_target_req),
            Err(CloudError::Unsupported(_))
        ));

        // 无 tags 但有 serviceAccounts 时自动写入 targetServiceAccounts
        let sa_req = IngressRuleRequest {
            instance_id: "2001".into(),
            ..no_target_req
        };
        let (_, rid) = driver
            .authorize_ingress_with_rule_id(&cred, "us-central1", &sa_req)
            .unwrap();
        assert!(rid.as_deref().is_some_and(|s| s.starts_with("opsbatch-")));
        let posted = captured_post.lock().unwrap().clone();
        assert!(posted.contains("targetServiceAccounts"));
        assert!(posted.contains("app@gcp-ops-proj.iam.gserviceaccount.com"));
    }
}
