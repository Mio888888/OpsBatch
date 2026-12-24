//! Microsoft Azure ARM Compute (`2024-03-01`) / Network REST API 驱动实现。

use super::{
    current_synced_at, map_provider_error, pagination_limit_error, resolve_same_origin_url,
    MAX_CLOUD_PAGES,
};
use crate::driver::CloudDriver;
use crate::http::{redact_secrets, send_text_with_request_id, truncate_utf8_chars};
use crate::model::{
    normalize_ingress_protocol, normalize_ipv4_cidr, parse_port_range_for_protocol,
    validate_cloud_region, AccountCredential, AccountIdentity, Capabilities, CloudDisk, CloudError,
    CloudInstance, CloudSnapshot, IngressRuleRequest, InstanceAction, InstanceKind, OpResult,
    ProviderKind, Region, SecurityGroup, SecurityGroupRule,
};
use crate::signer::azure::get_azure_access_token_with_endpoint;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Azure Resource Manager 官方根端点。
const DEFAULT_AZURE_ARM_BASE_URL: &str = "https://management.azure.com";
/// Azure Subscriptions / Locations API 版本。
const AZURE_SUB_API_VERSION: &str = "2022-12-01";
/// Azure Compute API 版本。
const AZURE_COMPUTE_API_VERSION: &str = "2024-03-01";
/// Azure Network API 版本。
const AZURE_NETWORK_API_VERSION: &str = "2023-11-01";

/// Azure 多云驱动。
#[derive(Debug, Clone, Default)]
pub struct AzureDriver {
    arm_endpoint_override: Option<String>,
    token_endpoint_override: Option<String>,
}

impl AzureDriver {
    /// 创建使用 Azure 官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoints(arm: Option<String>, token: Option<String>) -> Self {
        Self {
            arm_endpoint_override: arm,
            token_endpoint_override: token,
        }
    }

    fn arm_base_url(&self) -> String {
        self.arm_endpoint_override
            .as_deref()
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_AZURE_ARM_BASE_URL.to_string())
    }

    fn resolve_subscription_id(&self, cred: &AccountCredential) -> Result<String, CloudError> {
        let sub = cred
            .extra_str("subscription_id")
            .map(str::to_string)
            .or_else(|| {
                let ak = cred.access_key_id.trim();
                if ak.is_empty() {
                    None
                } else {
                    Some(ak.to_string())
                }
            })
            .ok_or_else(|| {
                CloudError::Auth(
                    "Azure 账号缺少 subscription_id（请在 extra.subscription_id 中填写）".into(),
                )
            })?;

        let valid = !sub.is_empty()
            && sub.len() <= 128
            && sub.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !valid {
            return Err(CloudError::Auth(format!(
                "Azure subscription_id 格式非法: {}",
                truncate_utf8_chars(&sub, 40)
            )));
        }
        Ok(sub)
    }

    fn resolve_target_url(&self, path_or_next_link: &str) -> Result<String, CloudError> {
        resolve_same_origin_url(&self.arm_base_url(), path_or_next_link)
    }

    fn call_arm(
        &self,
        method: Method,
        path_or_url: &str,
        body: Option<&serde_json::Value>,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<(serde_json::Value, Option<String>), CloudError> {
        let token =
            get_azure_access_token_with_endpoint(cred, self.token_endpoint_override.as_deref())?;
        let secrets = [
            cred.access_key_secret.as_str(),
            cred.access_key_id.as_str(),
            token.as_str(),
        ];

        let url = self.resolve_target_url(path_or_url)?;
        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", token);
        let auth_val = HeaderValue::from_str(&bearer)
            .map_err(|e| CloudError::Auth(format!("构造 Azure Authorization 头失败: {}", e)))?;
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
            &["x-ms-request-id", "x-ms-correlation-request-id"],
        )?;
        let (status, req_id_hdr, text) = (raw.status, raw.request_id, raw.body);

        if text.trim().is_empty() {
            if status >= 400 {
                return Err(map_provider_error(
                    ProviderKind::Azure,
                    status,
                    "",
                    "Azure ARM 返回空错误响应",
                    req_id_hdr,
                    action_hint,
                ));
            }
            return Ok((serde_json::json!({}), req_id_hdr));
        }

        let parsed: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| CloudError::Api {
                code: format!("HTTP_{}", status),
                message: format!(
                    "解析 Azure ARM 响应 JSON 失败 ({}): {}",
                    e,
                    truncate_utf8_chars(&redact_secrets(&text, &secrets), 240)
                ),
                request_id: req_id_hdr.clone(),
            })?;

        let has_err = parsed
            .get("error")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
        if status >= 400 || has_err {
            return Err(map_azure_arm_error(
                status,
                &parsed,
                req_id_hdr,
                &secrets,
                action_hint,
            ));
        }

        Ok((parsed, req_id_hdr))
    }

    fn fetch_arm_list(
        &self,
        initial_path: &str,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<Vec<serde_json::Value>, CloudError> {
        let mut items = Vec::new();
        let mut next_url = Some(initial_path.to_string());

        for _page in 0..MAX_CLOUD_PAGES {
            let Some(ref target) = next_url else {
                break;
            };
            let (mut body, _) = self.call_arm(Method::GET, target, None, cred, action_hint)?;
            if let Some(arr) = body["value"].as_array_mut() {
                items.append(arr);
            }
            next_url = body["nextLink"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }

        if next_url.is_some() {
            return Err(pagination_limit_error(ProviderKind::Azure, action_hint));
        }

        Ok(items)
    }

    fn fetch_network_maps(
        &self,
        sub: &str,
        cred: &AccountCredential,
    ) -> Result<AzureNetworkMaps, CloudError> {
        let nics_path = format!(
            "/subscriptions/{}/providers/Microsoft.Network/networkInterfaces?api-version={}",
            sub, AZURE_NETWORK_API_VERSION
        );
        let pips_path = format!(
            "/subscriptions/{}/providers/Microsoft.Network/publicIPAddresses?api-version={}",
            sub, AZURE_NETWORK_API_VERSION
        );

        // 并行拉取网卡与公网 IP 映射列表（二者的 OAuth2 刷新由 TokenCache 内置互斥锁保护）。
        let (nics_res, pips_res) = std::thread::scope(|s| {
            let nics_h = s.spawn(|| {
                self.fetch_arm_list(&nics_path, cred, "Microsoft.Network/networkInterfaces/read")
            });
            let pips_h = s.spawn(|| {
                self.fetch_arm_list(&pips_path, cred, "Microsoft.Network/publicIPAddresses/read")
            });
            (
                nics_h
                    .join()
                    .unwrap_or_else(|_| Err(CloudError::Network("Azure NIC 线程异常".into()))),
                pips_h
                    .join()
                    .unwrap_or_else(|_| Err(CloudError::Network("Azure PIP 线程异常".into()))),
            )
        });

        let mut nic_map = HashMap::new();
        match nics_res {
            Ok(nics) => {
                for nic in nics {
                    if let Some(id) = nic["id"].as_str().map(|s| s.trim().to_ascii_lowercase()) {
                        let ip_cfg = nic["properties"]["ipConfigurations"]
                            .as_array()
                            .and_then(|a| a.first());
                        let private_ip = ip_cfg
                            .and_then(|c| c["properties"]["privateIPAddress"].as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        let public_ip_id = ip_cfg
                            .and_then(|c| c["properties"]["publicIPAddress"]["id"].as_str())
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        let nsg_id = nic["properties"]["networkSecurityGroup"]["id"]
                            .as_str()
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        nic_map.insert(
                            id,
                            NicSummary {
                                private_ip,
                                public_ip_id,
                                nsg_id,
                            },
                        );
                    }
                }
            }
            Err(err) if should_degrade_network_lookup(&err) => {}
            Err(err) => return Err(err),
        }

        let mut pip_map = HashMap::new();
        match pips_res {
            Ok(pips) => {
                for pip in pips {
                    if let Some(id) = pip["id"].as_str().map(|s| s.trim().to_ascii_lowercase()) {
                        if let Some(ip) = pip["properties"]["ipAddress"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            pip_map.insert(id, ip.to_string());
                        }
                    }
                }
            }
            Err(err) if should_degrade_network_lookup(&err) => {}
            Err(err) => return Err(err),
        }

        Ok((nic_map, pip_map))
    }

    fn resolve_vm_rg_and_name(
        &self,
        sub: &str,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<(String, String), CloudError> {
        let trimmed = instance_id.trim();
        if let Some((rg, name)) = parse_arm_resource_path(trimmed, "virtualMachines") {
            return Ok((rg, name));
        }
        let vm_path = format!(
            "/subscriptions/{}/providers/Microsoft.Compute/virtualMachines?api-version={}&statusOnly=true",
            sub, AZURE_COMPUTE_API_VERSION
        );
        let vms = self.fetch_arm_list(&vm_path, cred, "Microsoft.Compute/virtualMachines/read")?;
        for vm in &vms {
            let loc = normalize_azure_location(vm["location"].as_str().unwrap_or(""));
            if !loc.is_empty() && loc != region {
                continue;
            }
            let arm_id = vm["id"].as_str().unwrap_or("").trim();
            let vm_id = vm["properties"]["vmId"].as_str().unwrap_or("").trim();
            let vm_name = vm["name"].as_str().unwrap_or("").trim();
            if arm_id.eq_ignore_ascii_case(trimmed)
                || (!vm_id.is_empty() && vm_id.eq_ignore_ascii_case(trimmed))
                || (!vm_name.is_empty() && vm_name == trimmed)
            {
                if let Some((rg, name)) = parse_arm_resource_path(arm_id, "virtualMachines") {
                    return Ok((rg, name));
                }
            }
        }
        Err(CloudError::Api {
            code: "ResourceNotFound".into(),
            message: format!("在 Azure 区域 {} 未找到虚拟机 {}", region, trimmed),
            request_id: None,
        })
    }

    fn resolve_nsg_rg_and_name(
        &self,
        sub: &str,
        cred: &AccountCredential,
        sg_id: &str,
    ) -> Result<(String, String), CloudError> {
        let trimmed = sg_id.trim();
        if let Some((rg, name)) = parse_arm_resource_path(trimmed, "networkSecurityGroups") {
            return Ok((rg, name));
        }
        if let Some((rg, name)) = trimmed.split_once('/') {
            validate_arm_segment(rg, "resourceGroup")?;
            validate_arm_segment(name, "nsgName")?;
            return Ok((rg.to_string(), name.to_string()));
        }

        let path = format!(
            "/subscriptions/{}/providers/Microsoft.Network/networkSecurityGroups?api-version={}",
            sub, AZURE_NETWORK_API_VERSION
        );
        let nsgs =
            self.fetch_arm_list(&path, cred, "Microsoft.Network/networkSecurityGroups/read")?;
        for nsg in &nsgs {
            let arm_id = nsg["id"].as_str().unwrap_or("").trim();
            let name = nsg["name"].as_str().unwrap_or("").trim();
            if arm_id.eq_ignore_ascii_case(trimmed) || name == trimmed {
                if let Some((rg, n)) = parse_arm_resource_path(arm_id, "networkSecurityGroups") {
                    return Ok((rg, n));
                }
            }
        }
        Err(CloudError::Api {
            code: "ResourceNotFound".into(),
            message: format!("未找到 Azure 网络安全组 {}", trimmed),
            request_id: None,
        })
    }
}

#[derive(Debug, Clone)]
struct NicSummary {
    private_ip: String,
    public_ip_id: String,
    nsg_id: String,
}

type AzureNetworkMaps = (HashMap<String, NicSummary>, HashMap<String, String>);

impl CloudDriver for AzureDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Azure
    }

    fn capabilities(&self) -> Capabilities {
        ProviderKind::Azure.capabilities()
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let sub = self.resolve_subscription_id(cred)?;
        let path = format!(
            "/subscriptions/{}?api-version={}",
            sub, AZURE_SUB_API_VERSION
        );
        let (body, _) = self.call_arm(
            Method::GET,
            &path,
            None,
            cred,
            "Microsoft.Resources/subscriptions/read",
        )?;

        let account_id = body["subscriptionId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&sub)
            .to_string();
        let display_name = body["displayName"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&account_id)
            .to_string();

        Ok(AccountIdentity {
            account_id,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let sub = self.resolve_subscription_id(cred)?;
        let path = format!(
            "/subscriptions/{}/locations?api-version={}",
            sub, AZURE_SUB_API_VERSION
        );
        let list = self.fetch_arm_list(
            &path,
            cred,
            "Microsoft.Resources/subscriptions/locations/read",
        )?;
        let mut regions = Vec::new();
        for item in list {
            if let Some(region_type) = item["metadata"]["regionType"].as_str() {
                if !region_type.eq_ignore_ascii_case("Physical") {
                    continue;
                }
            }
            let id = item["name"].as_str().unwrap_or("").trim();
            if id.is_empty() || validate_cloud_region(id).is_err() {
                continue;
            }
            let display = item["displayName"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            regions.push(Region::new(id, display));
        }
        Ok(regions)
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
        let mut norm_map = HashMap::with_capacity(regions.len());
        for region in regions {
            validate_cloud_region(region).map_err(CloudError::Unsupported)?;
            grouped.entry(region.clone()).or_insert_with(Vec::new);
            norm_map.insert(normalize_azure_location(region), region.clone());
        }
        if grouped.is_empty() {
            return Ok(grouped);
        }
        let sub = self.resolve_subscription_id(cred)?;
        let synced_at = current_synced_at();
        let vm_path = format!(
            "/subscriptions/{}/providers/Microsoft.Compute/virtualMachines?api-version={}&statusOnly=true",
            sub, AZURE_COMPUTE_API_VERSION
        );
        let (vms_res, net_res) = std::thread::scope(|s| {
            let vms_h = s.spawn(|| {
                self.fetch_arm_list(&vm_path, cred, "Microsoft.Compute/virtualMachines/read")
            });
            let net_h = s.spawn(|| self.fetch_network_maps(&sub, cred));
            (
                vms_h
                    .join()
                    .unwrap_or_else(|_| Err(CloudError::Network("Azure VM 线程异常".into()))),
                net_h
                    .join()
                    .unwrap_or_else(|_| Err(CloudError::Network("Azure 网络映射线程异常".into()))),
            )
        });
        let vms = vms_res?;
        let (nic_map, pip_map) = net_res?;

        for vm in &vms {
            let loc = normalize_azure_location(vm["location"].as_str().unwrap_or(""));
            if let Some(target_region) = norm_map.get(&loc) {
                if let Some(bucket) = grouped.get_mut(target_region) {
                    bucket.push(parse_azure_vm(
                        vm,
                        cred,
                        target_region,
                        &synced_at,
                        &nic_map,
                        &pip_map,
                    ));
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
        let sub = self.resolve_subscription_id(cred)?;
        let synced_at = current_synced_at();

        let vm_path = format!(
            "/subscriptions/{}/providers/Microsoft.Compute/virtualMachines?api-version={}&statusOnly=true",
            sub, AZURE_COMPUTE_API_VERSION
        );
        let (vms_res, net_res) = std::thread::scope(|s| {
            let vms_h = s.spawn(|| {
                self.fetch_arm_list(&vm_path, cred, "Microsoft.Compute/virtualMachines/read")
            });
            let net_h = s.spawn(|| self.fetch_network_maps(&sub, cred));
            (
                vms_h
                    .join()
                    .unwrap_or_else(|_| Err(CloudError::Network("Azure VM 线程异常".into()))),
                net_h
                    .join()
                    .unwrap_or_else(|_| Err(CloudError::Network("Azure 网络映射线程异常".into()))),
            )
        });
        let vms = vms_res?;
        let (nic_map, pip_map) = net_res?;
        let mut instances = Vec::new();

        for vm in &vms {
            let loc = normalize_azure_location(vm["location"].as_str().unwrap_or(""));
            if loc != region {
                continue;
            }
            instances.push(parse_azure_vm(
                vm, cred, region, &synced_at, &nic_map, &pip_map,
            ));
        }

        Ok(instances)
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
                "Azure 当前仅支持标准虚拟机 (vm) 操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let sub = self.resolve_subscription_id(cred)?;
        let (action_seg, perm_hint) = match action {
            InstanceAction::Start => ("start", "Microsoft.Compute/virtualMachines/start/action"),
            InstanceAction::Stop => (
                "deallocate",
                "Microsoft.Compute/virtualMachines/deallocate/action",
            ),
            InstanceAction::Reboot => (
                "restart",
                "Microsoft.Compute/virtualMachines/restart/action",
            ),
        };

        let mut req_ids = Vec::new();
        for inst_id in instance_ids {
            let (rg, vm_name) = self.resolve_vm_rg_and_name(&sub, cred, region, inst_id)?;
            validate_arm_segment(&rg, "resourceGroup")?;
            validate_arm_segment(&vm_name, "vmName")?;
            let path = format!(
                "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/virtualMachines/{}/{}?api-version={}",
                sub, rg, vm_name, action_seg, AZURE_COMPUTE_API_VERSION
            );
            let (_, req_id) = self.call_arm(Method::POST, &path, None, cred, perm_hint)?;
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
                "已提交 Azure VM {} 请求（{} 台）",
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
        let sub = self.resolve_subscription_id(cred)?;
        let (rg, vm_name) = self.resolve_vm_rg_and_name(&sub, cred, region, inst_id)?;
        let vm_path = format!(
            "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/virtualMachines/{}?api-version={}",
            sub, rg, vm_name, AZURE_COMPUTE_API_VERSION
        );
        let (vm, _) = self.call_arm(
            Method::GET,
            &vm_path,
            None,
            cred,
            "Microsoft.Compute/virtualMachines/read",
        )?;

        let (nic_map, _) = self.fetch_network_maps(&sub, cred)?;
        let mut nsg_ids = Vec::new();
        if let Some(nics) = vm["properties"]["networkProfile"]["networkInterfaces"].as_array() {
            for nic_ref in nics {
                if let Some(nic_id) = nic_ref["id"]
                    .as_str()
                    .map(|s| s.trim().to_ascii_lowercase())
                {
                    if let Some(summary) = nic_map.get(&nic_id) {
                        if !summary.nsg_id.is_empty()
                            && !nsg_ids.iter().any(|x| x == &summary.nsg_id)
                        {
                            nsg_ids.push(summary.nsg_id.clone());
                        }
                    }
                }
            }
        }

        let mut groups = Vec::with_capacity(nsg_ids.len());
        for nsg_id in nsg_ids {
            let Some((nsg_rg, nsg_name)) =
                parse_arm_resource_path(&nsg_id, "networkSecurityGroups")
            else {
                continue;
            };
            let nsg_path = format!(
                "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Network/networkSecurityGroups/{}?api-version={}",
                sub, nsg_rg, nsg_name, AZURE_NETWORK_API_VERSION
            );
            let (nsg_body, _) = self.call_arm(
                Method::GET,
                &nsg_path,
                None,
                cred,
                "Microsoft.Network/networkSecurityGroups/read",
            )?;
            groups.push(parse_azure_nsg(&nsg_body, &nsg_id));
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
        if req.security_group_id.trim().is_empty() {
            return Err(CloudError::Unsupported("网络安全组 ID 不能为空".into()));
        }
        let proto = normalize_ingress_protocol(&req.protocol)?;
        let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
        let cidr = normalize_ipv4_cidr(&req.cidr)?;

        let sub = self.resolve_subscription_id(cred)?;
        let (rg, nsg_name) = self.resolve_nsg_rg_and_name(&sub, cred, &req.security_group_id)?;
        let nsg_path = format!(
            "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Network/networkSecurityGroups/{}?api-version={}",
            sub, rg, nsg_name, AZURE_NETWORK_API_VERSION
        );
        let (nsg_body, _) = self.call_arm(
            Method::GET,
            &nsg_path,
            None,
            cred,
            "Microsoft.Network/networkSecurityGroups/read",
        )?;

        let used_priorities: HashSet<u64> = nsg_body["properties"]["securityRules"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| r["properties"]["priority"].as_u64())
                    .collect()
            })
            .unwrap_or_default();
        let priority = (1000..=4096)
            .find(|p| !used_priorities.contains(p))
            .ok_or_else(|| CloudError::Api {
                code: "PriorityExhausted".into(),
                message: "Azure NSG 规则优先级 1000..=4096 已耗尽".into(),
                request_id: None,
            })?;

        let azure_proto = match proto {
            "tcp" => "Tcp",
            "udp" => "Udp",
            "icmp" => "Icmp",
            _ => "*",
        };
        let port_str = format_azure_port_spec(proto, ports);
        let rule_name = build_azure_rule_name(proto, ports, &cidr);
        let rule_path = format!(
            "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Network/networkSecurityGroups/{}/securityRules/{}?api-version={}",
            sub, rg, nsg_name, rule_name, AZURE_NETWORK_API_VERSION
        );

        let payload = serde_json::json!({
            "properties": {
                "description": req.description.trim(),
                "protocol": azure_proto,
                "sourcePortRange": "*",
                "destinationPortRange": port_str,
                "sourceAddressPrefix": cidr,
                "destinationAddressPrefix": "*",
                "access": "Allow",
                "priority": priority,
                "direction": "Inbound"
            }
        });

        let (_, req_id) = self.call_arm(
            Method::PUT,
            &rule_path,
            Some(&payload),
            cred,
            "Microsoft.Network/networkSecurityGroups/securityRules/write",
        )?;

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![rule_name.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已放行 Azure NSG {} 入站规则 {}", nsg_name, rule_name),
        })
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

    fn revoke_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        if req.security_group_id.trim().is_empty() {
            return Err(CloudError::Unsupported("网络安全组 ID 不能为空".into()));
        }
        let sub = self.resolve_subscription_id(cred)?;
        let (rg, nsg_name) = self.resolve_nsg_rg_and_name(&sub, cred, &req.security_group_id)?;

        // 优先按云端创建时持久化的精确规则名删除，避免回退误删永久规则
        let exact_rule_id = req
            .remote_rule_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let rule_name = if let Some(remote_id) = exact_rule_id {
            remote_id.to_string()
        } else {
            let proto = normalize_ingress_protocol(&req.protocol)?;
            let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
            let target_port_spec = format_azure_port_spec(proto, ports);
            let cidr = normalize_ipv4_cidr(&req.cidr)?;

            let nsg_path = format!(
                "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Network/networkSecurityGroups/{}?api-version={}",
                sub, rg, nsg_name, AZURE_NETWORK_API_VERSION
            );
            let (nsg_body, _) = self.call_arm(
                Method::GET,
                &nsg_path,
                None,
                cred,
                "Microsoft.Network/networkSecurityGroups/read",
            )?;

            // 无精确规则 ID 回退时强制校验 `opsbatch-` 前缀，绝不误删永久规则
            nsg_body["properties"]["securityRules"]
                .as_array()
                .and_then(|arr| {
                    arr.iter().find(|r| {
                        let name = r["name"].as_str().unwrap_or("").trim();
                        if !name.starts_with("opsbatch-") {
                            return false;
                        }
                        let props = &r["properties"];
                        let dir = props["direction"].as_str().unwrap_or("");
                        let access = props["access"].as_str().unwrap_or("");
                        let r_proto =
                            normalize_azure_proto(props["protocol"].as_str().unwrap_or("*"));
                        let r_port = props["destinationPortRange"].as_str().unwrap_or("*").trim();
                        let r_cidr = props["sourceAddressPrefix"].as_str().unwrap_or("").trim();
                        dir.eq_ignore_ascii_case("Inbound")
                            && access.eq_ignore_ascii_case("Allow")
                            && r_proto == proto
                            && r_port == target_port_spec
                            && r_cidr == cidr
                    })
                })
                .and_then(|r| r["name"].as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CloudError::Api {
                    code: "RuleNotFound".into(),
                    message: format!(
                        "在 Azure NSG {} 未找到匹配的 opsbatch- 临时入站规则 ({} {} {})",
                        nsg_name, proto, target_port_spec, cidr
                    ),
                    request_id: None,
                })?
                .to_string()
        };

        validate_arm_segment(&rule_name, "securityRule")?;
        let del_path = format!(
            "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Network/networkSecurityGroups/{}/securityRules/{}?api-version={}",
            sub, rg, nsg_name, rule_name, AZURE_NETWORK_API_VERSION
        );
        let (_, req_id) = self.call_arm(
            Method::DELETE,
            &del_path,
            None,
            cred,
            "Microsoft.Network/networkSecurityGroups/securityRules/delete",
        )?;

        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![rule_name.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已撤销 Azure NSG {} 入站规则 {}", nsg_name, rule_name),
        })
    }

    fn list_disks(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let sub = self.resolve_subscription_id(cred)?;
        let path = format!(
            "/subscriptions/{}/providers/Microsoft.Compute/disks?api-version={}",
            sub, AZURE_COMPUTE_API_VERSION
        );
        let raw_disks = self.fetch_arm_list(&path, cred, "Microsoft.Compute/disks/read")?;
        let inst_filter = instance_id.trim();

        let mut disks = Vec::new();
        for d in &raw_disks {
            let loc = normalize_azure_location(d["location"].as_str().unwrap_or(""));
            if !loc.is_empty() && loc != region {
                continue;
            }
            let disk = parse_azure_disk(d, region);
            if !inst_filter.is_empty() {
                let managed_name = disk.instance_id.rsplit('/').next().unwrap_or("");
                if !disk.instance_id.eq_ignore_ascii_case(inst_filter)
                    && managed_name != inst_filter
                {
                    continue;
                }
            }
            disks.push(disk);
        }
        Ok(disks)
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
        let sub = self.resolve_subscription_id(cred)?;

        let (rg, disk_arm_id) = if let Some((rg, d_name)) = parse_arm_resource_path(did, "disks") {
            let clean_id = format!(
                "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/disks/{}",
                sub, rg, d_name
            );
            (rg, clean_id)
        } else {
            let list_path = format!(
                "/subscriptions/{}/providers/Microsoft.Compute/disks?api-version={}",
                sub, AZURE_COMPUTE_API_VERSION
            );
            let raw_disks =
                self.fetch_arm_list(&list_path, cred, "Microsoft.Compute/disks/read")?;
            let found = raw_disks
                .iter()
                .find(|d| {
                    d["id"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(did))
                        || d["name"].as_str().map(str::trim) == Some(did)
                })
                .and_then(|d| {
                    let id = d["id"].as_str()?.trim().to_string();
                    parse_arm_resource_path(&id, "disks").map(|(rg, _)| (rg, id))
                })
                .ok_or_else(|| CloudError::Api {
                    code: "DiskNotFound".into(),
                    message: format!("在 Azure 区域 {} 未找到磁盘 {}", region, did),
                    request_id: None,
                })?;
            found
        };

        let snap_name = sanitize_azure_snapshot_name(name);
        let path = format!(
            "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/snapshots/{}?api-version={}",
            sub, rg, snap_name, AZURE_COMPUTE_API_VERSION
        );
        let payload = serde_json::json!({
            "location": region,
            "properties": {
                "creationData": {
                    "createOption": "Copy",
                    "sourceResourceId": disk_arm_id
                }
            }
        });

        let (body, req_id) = self.call_arm(
            Method::PUT,
            &path,
            Some(&payload),
            cred,
            "Microsoft.Compute/snapshots/write",
        )?;
        let snapshot_id = body["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&snap_name)
            .to_string();

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snapshot_id.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已为 Azure 磁盘创建快照 {}", snap_name),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let sub = self.resolve_subscription_id(cred)?;
        let path = format!(
            "/subscriptions/{}/providers/Microsoft.Compute/snapshots?api-version={}",
            sub, AZURE_COMPUTE_API_VERSION
        );
        let raw_snaps = self.fetch_arm_list(&path, cred, "Microsoft.Compute/snapshots/read")?;
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());

        let mut snapshots = Vec::new();
        for s in &raw_snaps {
            let loc = normalize_azure_location(s["location"].as_str().unwrap_or(""));
            if !loc.is_empty() && loc != region {
                continue;
            }
            let snap = parse_azure_snapshot(s, region);
            if let Some(filter) = disk_filter {
                let src_short = snap.disk_id.rsplit('/').next().unwrap_or("");
                if !snap.disk_id.eq_ignore_ascii_case(filter) && src_short != filter {
                    continue;
                }
            }
            snapshots.push(snap);
        }
        Ok(snapshots)
    }
}

fn should_degrade_network_lookup(err: &CloudError) -> bool {
    match err {
        CloudError::Permission { .. } | CloudError::Unsupported(_) => true,
        CloudError::Api { code, .. } => code.eq_ignore_ascii_case("HTTP_404"),
        _ => false,
    }
}

fn normalize_azure_location(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn validate_arm_segment(val: &str, field: &str) -> Result<(), CloudError> {
    let trimmed = val.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.contains("..")
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
    if !ok {
        return Err(CloudError::Unsupported(format!(
            "Azure {} 格式非法: {}",
            field,
            truncate_utf8_chars(trimmed, 40)
        )));
    }
    Ok(())
}

fn parse_arm_resource_path(arm_id: &str, resource_type: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = arm_id.trim().trim_start_matches('/').split('/').collect();
    let mut rg = None;
    let mut name = None;
    let mut i = 0usize;
    while i + 1 < parts.len() {
        if parts[i].eq_ignore_ascii_case("resourceGroups") {
            rg = Some(parts[i + 1].to_string());
        } else if parts[i].eq_ignore_ascii_case(resource_type) {
            name = Some(parts[i + 1].to_string());
        }
        i += 1;
    }
    match (rg, name) {
        (Some(r), Some(n))
            if validate_arm_segment(&r, "resourceGroup").is_ok()
                && validate_arm_segment(&n, resource_type).is_ok() =>
        {
            Some((r, n))
        }
        _ => None,
    }
}

fn parse_azure_vm(
    vm: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
    nic_map: &HashMap<String, NicSummary>,
    pip_map: &HashMap<String, String>,
) -> CloudInstance {
    let arm_id = vm["id"].as_str().unwrap_or("").trim().to_string();
    let name = vm["name"].as_str().unwrap_or("").trim().to_string();
    let instance_id = if !arm_id.is_empty() {
        arm_id
    } else {
        vm["properties"]["vmId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&name)
            .to_string()
    };

    let mut private_ip = String::new();
    let mut public_ip = String::new();
    if let Some(nics) = vm["properties"]["networkProfile"]["networkInterfaces"].as_array() {
        for nic_ref in nics {
            if let Some(nic_id) = nic_ref["id"]
                .as_str()
                .map(|s| s.trim().to_ascii_lowercase())
            {
                if let Some(summary) = nic_map.get(&nic_id) {
                    if private_ip.is_empty() && !summary.private_ip.is_empty() {
                        private_ip = summary.private_ip.clone();
                    }
                    if public_ip.is_empty() && !summary.public_ip_id.is_empty() {
                        if let Some(pip) = pip_map.get(&summary.public_ip_id) {
                            public_ip = pip.clone();
                        }
                    }
                }
            }
        }
    }

    let status = vm["properties"]["instanceView"]["statuses"]
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .filter_map(|s| s["code"].as_str())
                .find(|c| c.starts_with("PowerState/"))
                .map(|c| match c.trim_start_matches("PowerState/") {
                    "running" => "running",
                    "deallocated" | "stopped" => "stopped",
                    "starting" => "starting",
                    "deallocating" | "stopping" => "stopping",
                    other => other,
                })
        })
        .unwrap_or_else(|| {
            match vm["properties"]["provisioningState"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "succeeded" => "running",
                "creating" => "starting",
                "deleting" => "stopping",
                _ => "unknown",
            }
        })
        .to_string();

    let os = vm["properties"]["storageProfile"]["imageReference"]["offer"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            vm["properties"]["storageProfile"]["osDisk"]["osType"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("Linux")
        .to_string();

    let charge_type = if vm["properties"]["priority"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("Spot"))
    {
        "spot".to_string()
    } else {
        "on-demand".to_string()
    };

    let zone = vm["zones"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let mut tags = BTreeMap::new();
    if let Some(obj) = vm["tags"].as_object() {
        for (k, v) in obj {
            tags.insert(k.clone(), v.as_str().unwrap_or("").to_string());
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Azure,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id,
        kind: InstanceKind::Vm,
        name,
        public_ip,
        private_ip,
        os,
        status,
        instance_type: vm["properties"]["hardwareProfile"]["vmSize"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        zone,
        charge_type,
        expire_at: String::new(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn normalize_azure_proto(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "*" | "all" | "any" => "all".to_string(),
        other => other.to_string(),
    }
}

fn normalize_azure_port_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "*" || trimmed.is_empty() {
        "-1/-1".to_string()
    } else if let Some((a, b)) = trimmed.split_once('-') {
        format!("{}/{}", a.trim(), b.trim())
    } else {
        format!("{}/{}", trimmed, trimmed)
    }
}

fn format_azure_port_spec(proto: &str, ports: Option<(u16, u16)>) -> String {
    if proto == "all" || proto == "icmp" {
        return "*".to_string();
    }
    match ports {
        Some((s, e)) if s == e => s.to_string(),
        Some((s, e)) => format!("{}-{}", s, e),
        None => "*".to_string(),
    }
}

fn build_azure_rule_name(proto: &str, ports: Option<(u16, u16)>, cidr: &str) -> String {
    let port_part = match ports {
        Some((s, e)) if s == e => s.to_string(),
        Some((s, e)) => format!("{}-{}", s, e),
        None => "all".to_string(),
    };
    let cidr_clean: String = cidr
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("opsbatch-{}-{}-{}", proto, port_part, cidr_clean)
}

fn parse_azure_nsg(nsg: &serde_json::Value, fallback_id: &str) -> SecurityGroup {
    let id = nsg["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id)
        .to_string();
    let name = nsg["name"].as_str().unwrap_or("").trim().to_string();
    let mut rules = Vec::new();

    if let Some(arr) = nsg["properties"]["securityRules"].as_array() {
        for r in arr {
            let props = &r["properties"];
            let direction = match props["direction"]
                .as_str()
                .unwrap_or("Inbound")
                .to_ascii_lowercase()
                .as_str()
            {
                "outbound" => "egress".to_string(),
                _ => "ingress".to_string(),
            };
            let policy = match props["access"]
                .as_str()
                .unwrap_or("Allow")
                .to_ascii_lowercase()
                .as_str()
            {
                "deny" => "drop".to_string(),
                _ => "accept".to_string(),
            };
            let proto = normalize_azure_proto(props["protocol"].as_str().unwrap_or("*"));
            let port_range = if let Some(s) = props["destinationPortRange"].as_str() {
                normalize_azure_port_display(s)
            } else if let Some(arr) = props["destinationPortRanges"].as_array() {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(normalize_azure_port_display)
                    .collect::<Vec<_>>()
                    .join(",")
            } else {
                "-1/-1".to_string()
            };
            let cidr = if direction == "egress" {
                props["destinationAddressPrefix"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("*")
            } else {
                props["sourceAddressPrefix"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("*")
            }
            .trim()
            .to_string();
            let desc = props["description"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| r["name"].as_str().map(str::trim))
                .unwrap_or("")
                .to_string();

            rules.push(SecurityGroupRule {
                direction,
                protocol: proto,
                port_range,
                cidr,
                policy,
                description: desc,
            });
        }
    }

    let resolved_name = if name.is_empty() { id.clone() } else { name };
    SecurityGroup {
        id,
        name: resolved_name,
        description: nsg["location"].as_str().unwrap_or("").trim().to_string(),
        rules,
    }
}

fn parse_azure_disk(d: &serde_json::Value, region: &str) -> CloudDisk {
    let props = &d["properties"];
    let id = d["id"].as_str().unwrap_or("").trim().to_string();
    let name = d["name"].as_str().unwrap_or("").trim().to_string();
    let disk_type = if props["osType"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        "system".to_string()
    } else {
        "data".to_string()
    };
    let zone = d["zones"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    CloudDisk {
        disk_id: if id.is_empty() { name.clone() } else { id },
        name,
        size_gb: props["diskSizeGB"].as_u64().unwrap_or(0),
        category: d["sku"]["name"].as_str().unwrap_or("").trim().to_string(),
        disk_type,
        status: props["diskState"].as_str().unwrap_or("").trim().to_string(),
        instance_id: props["managedBy"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
        zone,
        encrypted: props["encryption"]["type"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
    }
}

fn parse_azure_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    let props = &s["properties"];
    let id = s["id"].as_str().unwrap_or("").trim().to_string();
    let name = s["name"].as_str().unwrap_or("").trim().to_string();
    let status = props["provisioningState"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let progress = props["completionPercent"]
        .as_f64()
        .map(|p| format!("{:.0}%", p))
        .unwrap_or_else(|| {
            if status.eq_ignore_ascii_case("Succeeded") {
                "100%".to_string()
            } else {
                String::new()
            }
        });

    CloudSnapshot {
        snapshot_id: if id.is_empty() { name.clone() } else { id },
        name,
        disk_id: props["creationData"]["sourceResourceId"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        size_gb: props["diskSizeGB"].as_u64().unwrap_or(0),
        status,
        progress,
        created_at: props["timeCreated"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        region: region.to_string(),
    }
}

fn sanitize_azure_snapshot_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['-', '_']);
    if !trimmed.is_empty() {
        let truncated: String = trimmed.chars().take(72).collect();
        let final_name = truncated.trim_end_matches(['-', '_']);
        if !final_name.is_empty() {
            final_name.to_string()
        } else {
            format!("opsbatch-snap-{}", chrono::Utc::now().timestamp_millis())
        }
    } else {
        format!("opsbatch-snap-{}", chrono::Utc::now().timestamp_millis())
    }
}

fn map_azure_arm_error(
    status: u16,
    body: &serde_json::Value,
    request_id: Option<String>,
    secrets: &[&str],
    action_hint: &str,
) -> CloudError {
    let err_obj = &body["error"];
    let code = err_obj["code"].as_str().unwrap_or("").trim();
    let msg = err_obj["message"]
        .as_str()
        .map(|m| redact_secrets(m, secrets))
        .unwrap_or_else(|| "Azure ARM 返回未知错误".to_string());

    map_provider_error(
        ProviderKind::Azure,
        status,
        code,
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

    fn test_cred() -> AccountCredential {
        AccountCredential {
            account_id: "acc-azure".into(),
            account_name: "azure-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Azure,
            access_key_id: "11111111-1111-1111-1111-111111111111".into(),
            access_key_secret: "secret-azure-sp-pass".into(),
            extra: serde_json::json!({
                "tenant_id": "22222222-2222-2222-2222-222222222222",
                "client_id": "33333333-3333-3333-3333-333333333333",
                "subscription_id": "11111111-1111-1111-1111-111111111111"
            }),
        }
    }

    fn spawn_azure_mock<F>(handler: F) -> String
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
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nx-ms-request-id: az-req-123\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
    fn azure_verify_regions_vms_and_actions_work() {
        let vm_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Compute/virtualMachines/vm-web-1";
        let nic_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Network/networkInterfaces/nic-1";
        let pip_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Network/publicIPAddresses/pip-1";
        let nsg_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Network/networkSecurityGroups/nsg-web";

        let mock_url = spawn_azure_mock(move |req_line, _body| {
            if req_line.starts_with("POST /token") {
                (
                    200,
                    serde_json::json!({
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "access_token": "eyJ-azure-mock"
                    })
                    .to_string(),
                )
            } else if req_line.contains("/subscriptions/11111111-1111-1111-1111-111111111111?") {
                (
                    200,
                    serde_json::json!({
                        "subscriptionId": "11111111-1111-1111-1111-111111111111",
                        "displayName": "OpsBatch Prod Sub"
                    })
                    .to_string(),
                )
            } else if req_line.contains("/locations?") {
                (
                    200,
                    serde_json::json!({
                        "value": [
                            {"name": "eastus", "displayName": "East US", "metadata": {"regionType": "Physical"}},
                            {"name": "staging", "displayName": "Logical", "metadata": {"regionType": "Logical"}}
                        ]
                    })
                    .to_string(),
                )
            } else if req_line.contains("/providers/Microsoft.Compute/virtualMachines?") {
                (
                    200,
                    serde_json::json!({
                        "value": [{
                            "id": vm_arm_id,
                            "name": "vm-web-1",
                            "location": "East US",
                            "zones": ["1"],
                            "tags": {"env": "prod"},
                            "properties": {
                                "vmId": "vm-uuid-1",
                                "hardwareProfile": {"vmSize": "Standard_B2s"},
                                "storageProfile": {
                                    "imageReference": {"offer": "0001-com-ubuntu-server-jammy"},
                                    "osDisk": {"osType": "Linux"}
                                },
                                "networkProfile": {"networkInterfaces": [{"id": nic_arm_id}]},
                                "instanceView": {"statuses": [{"code": "PowerState/running"}]}
                            }
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.contains("/providers/Microsoft.Network/networkInterfaces?") {
                (
                    200,
                    serde_json::json!({
                        "value": [{
                            "id": nic_arm_id,
                            "properties": {
                                "networkSecurityGroup": {"id": nsg_arm_id},
                                "ipConfigurations": [{
                                    "properties": {
                                        "privateIPAddress": "10.0.1.4",
                                        "publicIPAddress": {"id": pip_arm_id}
                                    }
                                }]
                            }
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.contains("/providers/Microsoft.Network/publicIPAddresses?") {
                (
                    200,
                    serde_json::json!({
                        "value": [{
                            "id": pip_arm_id,
                            "properties": {"ipAddress": "20.84.10.55"}
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.contains("/deallocate?api-version=2024-03-01") {
                (202, String::new())
            } else {
                (404, "{}".into())
            }
        });

        let token_url = format!("{}/token", mock_url);
        let cred = test_cred();
        let driver = AzureDriver::with_endpoints(Some(mock_url), Some(token_url));

        let id = driver.verify(&cred).unwrap();
        assert_eq!(id.display_name, "OpsBatch Prod Sub");

        let regions = driver.list_regions(&cred).unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id, "eastus");

        let vms = driver.list_instances(&cred, "eastus").unwrap();
        assert_eq!(vms.len(), 1);
        assert_eq!(vms[0].name, "vm-web-1");
        assert_eq!(vms[0].public_ip, "20.84.10.55");
        assert_eq!(vms[0].private_ip, "10.0.1.4");
        assert_eq!(vms[0].status, "running");

        let op = driver
            .instance_action(
                &cred,
                "eastus",
                InstanceKind::Vm,
                &[vm_arm_id.to_string()],
                InstanceAction::Stop,
            )
            .unwrap();
        assert_eq!(op.request_id, "az-req-123");
    }

    #[test]
    fn azure_nsg_disks_and_snapshots_work() {
        let vm_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Compute/virtualMachines/vm-web-1";
        let nic_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Network/networkInterfaces/nic-1";
        let nsg_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Network/networkSecurityGroups/nsg-web";
        let disk_arm_id = "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Compute/disks/osdisk-1";

        let mock_url = spawn_azure_mock(move |req_line, _body| {
            if req_line.starts_with("POST /token") {
                (
                    200,
                    serde_json::json!({
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "access_token": "eyJ-azure-mock-2"
                    })
                    .to_string(),
                )
            } else if req_line.contains("/virtualMachines/vm-web-1?api-version=") {
                (
                    200,
                    serde_json::json!({
                        "id": vm_arm_id,
                        "name": "vm-web-1",
                        "properties": {
                            "networkProfile": {"networkInterfaces": [{"id": nic_arm_id}]}
                        }
                    })
                    .to_string(),
                )
            } else if req_line.contains("/providers/Microsoft.Network/networkInterfaces?") {
                (
                    200,
                    serde_json::json!({
                        "value": [{
                            "id": nic_arm_id,
                            "properties": {"networkSecurityGroup": {"id": nsg_arm_id}}
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.contains("/providers/Microsoft.Network/publicIPAddresses?") {
                (200, serde_json::json!({"value": []}).to_string())
            } else if req_line.contains("/networkSecurityGroups/nsg-web?api-version=") {
                (
                    200,
                    serde_json::json!({
                        "id": nsg_arm_id,
                        "name": "nsg-web",
                        "location": "eastus",
                        "properties": {
                            "securityRules": [{
                                "name": "AllowSSH",
                                "properties": {
                                    "protocol": "Tcp",
                                    "destinationPortRange": "22",
                                    "sourceAddressPrefix": "203.0.113.5/32",
                                    "access": "Allow",
                                    "priority": 1000,
                                    "direction": "Inbound",
                                    "description": "admin ssh"
                                }
                            }]
                        }
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("PUT ") && req_line.contains("/securityRules/") {
                (200, serde_json::json!({"name": "added"}).to_string())
            } else if req_line.starts_with("DELETE ")
                && req_line.contains("/securityRules/opsbatch-tcp-22-203_0_113_5_32")
            {
                (202, String::new())
            } else if req_line.starts_with("DELETE ")
                && req_line.contains("/securityRules/AllowSSH")
            {
                (
                    500,
                    r#"{"error":{"code":"MustNotDeletePermanentRule"}}"#.into(),
                )
            } else if req_line.contains("/providers/Microsoft.Compute/disks?") {
                (
                    200,
                    serde_json::json!({
                        "value": [{
                            "id": disk_arm_id,
                            "name": "osdisk-1",
                            "location": "eastus",
                            "sku": {"name": "Premium_LRS"},
                            "properties": {
                                "diskSizeGB": 64,
                                "osType": "Linux",
                                "diskState": "Attached",
                                "managedBy": vm_arm_id,
                                "encryption": {"type": "EncryptionAtRestWithPlatformKey"}
                            }
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("PUT ") && req_line.contains("/snapshots/") {
                (
                    200,
                    serde_json::json!({
                        "id": "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Compute/snapshots/bk-1",
                        "name": "bk-1"
                    })
                    .to_string(),
                )
            } else if req_line.contains("/providers/Microsoft.Compute/snapshots?") {
                (
                    200,
                    serde_json::json!({
                        "value": [{
                            "id": "/subscriptions/11111111-1111-1111-1111-111111111111/resourceGroups/rg-prod/providers/Microsoft.Compute/snapshots/bk-1",
                            "name": "bk-1",
                            "location": "eastus",
                            "properties": {
                                "diskSizeGB": 64,
                                "provisioningState": "Succeeded",
                                "completionPercent": 100.0,
                                "timeCreated": "2026-12-04T09:00:00Z",
                                "creationData": {"sourceResourceId": disk_arm_id}
                            }
                        }]
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let token_url = format!("{}/token", mock_url);
        let cred = test_cred();
        let driver = AzureDriver::with_endpoints(Some(mock_url), Some(token_url));

        let sgs = driver
            .list_security_groups(&cred, "eastus", vm_arm_id)
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].rules[0].port_range, "22/22");

        let req = IngressRuleRequest {
            security_group_id: nsg_arm_id.into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.5".into(),
            description: "admin ssh".into(),
            ttl_minutes: None,
            instance_id: String::new(),
            remote_rule_id: None,
        };
        let (auth_op, remote_id) = driver
            .authorize_ingress_with_rule_id(&cred, "eastus", &req)
            .unwrap();
        assert_eq!(auth_op.request_id, "az-req-123");
        let rule_id = remote_id.expect("Azure 放行应返回 remote_rule_id");
        assert!(rule_id.starts_with("opsbatch-"));

        // 无 remote_rule_id 回退时应拒绝误删永久规则 AllowSSH
        assert!(driver.revoke_ingress(&cred, "eastus", &req).is_err());

        // 携带精确 remote_rule_id 时应精准撤销临时规则
        let rev_req = IngressRuleRequest {
            remote_rule_id: Some(rule_id),
            ..req
        };
        assert_eq!(
            driver
                .revoke_ingress(&cred, "eastus", &rev_req)
                .unwrap()
                .request_id,
            "az-req-123"
        );

        let disks = driver.list_disks(&cred, "eastus", vm_arm_id).unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_type, "system");
        assert!(disks[0].encrypted);

        driver
            .create_snapshot(&cred, "eastus", disk_arm_id, "bk-1")
            .unwrap();
        let snaps = driver
            .list_snapshots(&cred, "eastus", Some(disk_arm_id))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].progress, "100%");
    }

    #[test]
    fn azure_maps_401_403_429_errors_and_redacts_secrets() {
        let secrets = ["secret-azure-sp-pass", "eyJ-token"];
        let err401 = map_azure_arm_error(
            401,
            &serde_json::json!({"error": {"code": "InvalidAuthenticationToken", "message": "Token eyJ-token expired"}}),
            None,
            &secrets,
            "Microsoft.Compute/virtualMachines/read",
        );
        assert!(matches!(err401, CloudError::Auth(_)));
        assert!(!err401.to_string().contains("eyJ-token"));

        let err403 = map_azure_arm_error(
            403,
            &serde_json::json!({"error": {"code": "AuthorizationFailed", "message": "No permission"}}),
            None,
            &secrets,
            "Microsoft.Compute/virtualMachines/read",
        );
        assert!(matches!(err403, CloudError::Permission { .. }));

        let err429 = map_azure_arm_error(
            429,
            &serde_json::json!({"error": {"code": "TooManyRequests", "message": "Rate limited"}}),
            None,
            &secrets,
            "Microsoft.Compute/virtualMachines/read",
        );
        assert!(err429.is_throttled());
    }
}
