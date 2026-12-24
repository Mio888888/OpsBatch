//! Linode (Akamai) API v4 (Bearer Token) 驱动实现。

use super::{current_synced_at, map_provider_error, pagination_limit_error, MAX_CLOUD_PAGES};
use crate::driver::CloudDriver;
use crate::http::{redact_secrets, send_text_with_request_id, truncate_utf8_chars};
use crate::model::{
    normalize_ingress_protocol, normalize_ipv4_cidr, parse_port_range_for_protocol,
    validate_cloud_region, AccountCredential, AccountIdentity, Capabilities, CloudError,
    CloudInstance, IngressRuleRequest, InstanceAction, InstanceKind, OpResult, ProviderKind,
    Region, SecurityGroup, SecurityGroupRule,
};
use crate::signer::{header_name, header_value};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;

/// Linode 防火墙规则读写锁表（自动回收空闲键），防止同防火墙并发 `GET -> modify -> PUT` 发生更新覆盖丢失。
fn firewall_locks() -> &'static crate::signer::KeyedMutexMap {
    static FW_LOCKS: crate::signer::KeyedMutexMap = crate::signer::KeyedMutexMap::new();
    &FW_LOCKS
}

/// Linode API v4 官方根端点。
const DEFAULT_LINODE_BASE_URL: &str = "https://api.linode.com";

/// Linode 多云驱动。
#[derive(Debug, Clone, Default)]
pub struct LinodeDriver {
    endpoint_override: Option<String>,
}

impl LinodeDriver {
    /// 创建使用 Linode 官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoint(endpoint: String) -> Self {
        Self {
            endpoint_override: Some(endpoint),
        }
    }

    fn base_url(&self) -> String {
        self.endpoint_override
            .as_deref()
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_LINODE_BASE_URL.to_string())
    }

    fn bearer_token<'a>(&self, cred: &'a AccountCredential) -> Result<&'a str, CloudError> {
        let token = cred.access_key_secret.trim();
        if token.is_empty() {
            return Err(CloudError::Auth(
                "Linode Personal Access Token 不能为空".into(),
            ));
        }
        Ok(token)
    }

    fn call_api(
        &self,
        method: Method,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&serde_json::Value>,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<(serde_json::Value, Option<String>), CloudError> {
        let token = self.bearer_token(cred)?;
        let secrets = [token, cred.access_key_id.as_str()];
        let rel = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{}", path)
        };
        let url = format!("{}{}", self.base_url(), rel);

        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", token);
        let auth_val = HeaderValue::from_str(&bearer)
            .map_err(|e| CloudError::Auth(format!("构造 Linode Authorization 头失败: {}", e)))?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        for (k, v) in extra_headers {
            headers.insert(header_name(k)?, header_value(k, v)?);
        }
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
            &["x-request-id"],
        )?;
        let (status, req_id, text) = (raw.status, raw.request_id, raw.body);

        if text.trim().is_empty() {
            if status >= 400 {
                return Err(map_provider_error(
                    ProviderKind::Linode,
                    status,
                    "",
                    "Linode API 返回空错误响应",
                    req_id,
                    action_hint,
                ));
            }
            return Ok((serde_json::json!({}), req_id));
        }

        let parsed: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| CloudError::Api {
                code: format!("HTTP_{}", status),
                message: format!(
                    "解析 Linode 响应 JSON 失败 ({}): {}",
                    e,
                    truncate_utf8_chars(&redact_secrets(&text, &secrets), 240)
                ),
                request_id: req_id.clone(),
            })?;

        if status >= 400 {
            let reason = parsed["errors"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|e| e["reason"].as_str().map(str::trim))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Linode API 返回未知错误".to_string());
            let clean_msg = redact_secrets(&reason, &secrets);
            return Err(map_provider_error(
                ProviderKind::Linode,
                status,
                &format!("HTTP_{}", status),
                &clean_msg,
                req_id,
                action_hint,
            ));
        }

        Ok((parsed, req_id))
    }

    fn fetch_paged_data(
        &self,
        base_path: &str,
        extra_headers: &[(&str, &str)],
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<Vec<serde_json::Value>, CloudError> {
        let mut items = Vec::new();

        for page in 1..=MAX_CLOUD_PAGES {
            let sep = if base_path.contains('?') { '&' } else { '?' };
            let path = format!("{}{}page={}&page_size=100", base_path, sep, page);
            let (mut body, _) =
                self.call_api(Method::GET, &path, extra_headers, None, cred, action_hint)?;
            if let Some(arr) = body["data"].as_array_mut() {
                items.append(arr);
            }
            let cur_page = body["page"].as_usize().unwrap_or(page);
            let total_pages = body["pages"].as_usize().unwrap_or(1);
            if cur_page >= total_pages {
                return Ok(items);
            }
        }

        Err(pagination_limit_error(ProviderKind::Linode, action_hint))
    }
}

impl CloudDriver for LinodeDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Linode
    }

    fn capabilities(&self) -> Capabilities {
        ProviderKind::Linode.capabilities()
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let (body, _) = self.call_api(
            Method::GET,
            "/v4/profile",
            &[],
            None,
            cred,
            "account:read_only",
        )?;
        let uid = json_id_to_string(&body["uid"]);
        let username = body["username"].as_str().unwrap_or("").trim().to_string();
        let email = body["email"].as_str().unwrap_or("").trim().to_string();

        let account_id = if !uid.is_empty() {
            uid
        } else if !username.is_empty() {
            username.clone()
        } else if !email.is_empty() {
            email.clone()
        } else {
            return Err(CloudError::Api {
                code: "InvalidResponse".into(),
                message: "Linode /v4/profile 未返回 uid 或 username".into(),
                request_id: None,
            });
        };

        let display_name = match (username.is_empty(), email.is_empty()) {
            (false, false) => format!("{} ({})", username, email),
            (false, true) => username,
            (true, false) => email,
            (true, true) => account_id.clone(),
        };

        Ok(AccountIdentity {
            account_id,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let list = self.fetch_paged_data("/v4/regions", &[], cred, "account:read_only")?;
        let mut regions = Vec::new();
        for item in list {
            if let Some(status) = item["status"].as_str() {
                if !status.eq_ignore_ascii_case("ok") {
                    continue;
                }
            }
            let id = item["id"].as_str().unwrap_or("").trim();
            if id.is_empty() || validate_cloud_region(id).is_err() {
                continue;
            }
            let label = item["label"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            regions.push(Region::new(id, label));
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
        for region in regions {
            validate_cloud_region(region).map_err(CloudError::Unsupported)?;
            grouped.entry(region.clone()).or_insert_with(Vec::new);
        }
        if grouped.is_empty() {
            return Ok(grouped);
        }
        // Linode /v4/linode/instances 默认返回账号下全区域实例，一次分页拉取并按区域归类。
        let list = self.fetch_paged_data("/v4/linode/instances", &[], cred, "linodes:read_only")?;
        let synced_at = current_synced_at();
        for inst in &list {
            let inst_region = inst["region"].as_str().unwrap_or("").trim();
            if let Some(bucket) = grouped.get_mut(inst_region) {
                bucket.push(parse_linode_instance(inst, cred, inst_region, &synced_at));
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
        let filter_hdr = serde_json::json!({ "region": region }).to_string();
        let list = self.fetch_paged_data(
            "/v4/linode/instances",
            &[("X-Filter", &filter_hdr)],
            cred,
            "linodes:read_only",
        )?;
        let synced_at = current_synced_at();

        let mut instances = Vec::new();
        for inst in &list {
            let inst_region = inst["region"].as_str().unwrap_or("").trim();
            if !inst_region.is_empty() && inst_region != region {
                continue;
            }
            instances.push(parse_linode_instance(inst, cred, region, &synced_at));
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
                "Linode 当前仅支持标准实例 (vm) 操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let op_seg = match action {
            InstanceAction::Start => "boot",
            InstanceAction::Stop => "shutdown",
            InstanceAction::Reboot => "reboot",
        };

        let mut req_ids = Vec::new();
        for id in instance_ids {
            let lid = validate_linode_id(id, "linode_id")?;
            let path = format!("/v4/linode/instances/{}/{}", lid, op_seg);
            let (_, req_id) =
                self.call_api(Method::POST, &path, &[], None, cred, "linodes:read_write")?;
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
                "已提交 Linode 实例 {} 请求（{} 台）",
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
        let lid = validate_linode_id(instance_id, "linode_id")?;
        let inst_fw_path = format!("/v4/linode/instances/{}/firewalls", lid);

        let firewalls = match self.fetch_paged_data(&inst_fw_path, &[], cred, "firewall:read_only")
        {
            Ok(list) => list,
            Err(CloudError::Api { ref code, .. }) if code == "HTTP_404" => {
                let all_fw = self.fetch_paged_data(
                    "/v4/networking/firewalls",
                    &[],
                    cred,
                    "firewall:read_only",
                )?;
                all_fw
                    .into_iter()
                    .filter(|fw| {
                        fw["entities"].as_array().is_some_and(|ents| {
                            ents.iter().any(|e| {
                                e["type"].as_str() == Some("linode")
                                    && json_id_to_string(&e["id"]) == lid
                            })
                        })
                    })
                    .collect()
            }
            Err(err) => return Err(err),
        };

        Ok(firewalls.iter().map(parse_linode_firewall).collect())
    }

    fn authorize_ingress_with_rule_id(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<(OpResult, Option<String>), CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let fw_id = validate_linode_id(&req.security_group_id, "firewall_id")?;
        let proto = normalize_ingress_protocol(&req.protocol)?;
        let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
        let cidr = normalize_ipv4_cidr(&req.cidr)?;

        let lock_key = format!("{}:{}", cred.account_id, fw_id);
        let _fw_guard = firewall_locks().lock(&lock_key);

        let rules_path = format!("/v4/networking/firewalls/{}/rules", fw_id);
        let (mut rules_body, _) = self.call_api(
            Method::GET,
            &rules_path,
            &[],
            None,
            cred,
            "firewall:read_only",
        )?;

        let (new_rule, rule_label) =
            build_linode_inbound_rule(proto, ports, &cidr, &req.description);
        let mut inbound = rules_body["inbound"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        inbound.insert(0, new_rule);
        rules_body["inbound"] = serde_json::Value::Array(inbound);

        let (_, req_id) = self.call_api(
            Method::PUT,
            &rules_path,
            &[],
            Some(&rules_body),
            cred,
            "firewall:read_write",
        )?;

        Ok((
            OpResult {
                action: InstanceAction::Start,
                region: region.to_string(),
                instance_ids: vec![fw_id.clone()],
                request_id: req_id.unwrap_or_default(),
                message: format!("已放行 Linode 防火墙 {} 入站规则 {}", fw_id, rule_label),
            },
            Some(rule_label),
        ))
    }

    fn authorize_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        self.authorize_ingress_with_rule_id(cred, region, req)
            .map(|(op, _)| op)
    }

    fn revoke_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let fw_id = validate_linode_id(&req.security_group_id, "firewall_id")?;
        let proto = normalize_ingress_protocol(&req.protocol)?;
        let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
        let target_ports = format_linode_port_spec(proto, ports);
        let cidr = normalize_ipv4_cidr(&req.cidr)?;

        let lock_key = format!("{}:{}", cred.account_id, fw_id);
        let _fw_guard = firewall_locks().lock(&lock_key);

        let rules_path = format!("/v4/networking/firewalls/{}/rules", fw_id);
        let (mut rules_body, _) = self.call_api(
            Method::GET,
            &rules_path,
            &[],
            None,
            cred,
            "firewall:read_only",
        )?;

        let exact_label = req
            .remote_rule_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let upper_proto = proto.to_ascii_uppercase();
        let target_proto = if proto == "all" {
            "ALL"
        } else {
            upper_proto.as_str()
        };
        let inbound = rules_body["inbound"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        let mut removed = false;
        let mut updated_inbound = Vec::with_capacity(inbound.len());
        for mut rule in inbound {
            let r_label = rule["label"].as_str().unwrap_or("").trim();
            let r_proto = rule["protocol"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase();
            let r_ports = rule["ports"].as_str().unwrap_or("").trim();
            let r_action = rule["action"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase();
            let port_matches = r_ports == target_ports
                || (target_ports.is_empty() && (r_ports.is_empty() || r_ports == "1-65535"));

            // 优先按 remote_rule_id 精确匹配 label；无 ID 回退时强制校验 `opsbatch-` 前缀，绝不误删永久规则
            let label_matches = if let Some(target_label) = exact_label {
                r_label == target_label
            } else {
                r_label.starts_with("opsbatch-")
            };

            if !removed
                && label_matches
                && r_action == "ACCEPT"
                && r_proto == target_proto
                && port_matches
            {
                if let Some(ipv4_arr) = rule["addresses"]["ipv4"].as_array().cloned() {
                    if ipv4_arr
                        .iter()
                        .any(|v| v.as_str().map(str::trim) == Some(cidr.as_str()))
                    {
                        removed = true;
                        let filtered: Vec<serde_json::Value> = ipv4_arr
                            .into_iter()
                            .filter(|v| v.as_str().map(str::trim) != Some(cidr.as_str()))
                            .collect();
                        let has_ipv6 = rule["addresses"]["ipv6"]
                            .as_array()
                            .is_some_and(|arr| !arr.is_empty());
                        if !filtered.is_empty() || has_ipv6 {
                            if filtered.is_empty() {
                                if let Some(obj) = rule["addresses"].as_object_mut() {
                                    obj.remove("ipv4");
                                }
                            } else {
                                rule["addresses"]["ipv4"] = serde_json::Value::Array(filtered);
                            }
                            updated_inbound.push(rule);
                        }
                        continue;
                    }
                }
            }
            updated_inbound.push(rule);
        }

        if !removed {
            return Err(CloudError::Api {
                code: "RuleNotFound".into(),
                message: format!(
                    "在 Linode 防火墙 {} 未找到匹配的 opsbatch- 临时入站规则 ({} {} {})",
                    fw_id, proto, req.port_range, cidr
                ),
                request_id: None,
            });
        }

        rules_body["inbound"] = serde_json::Value::Array(updated_inbound);
        let (_, req_id) = self.call_api(
            Method::PUT,
            &rules_path,
            &[],
            Some(&rules_body),
            cred,
            "firewall:read_write",
        )?;

        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![fw_id.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已撤销 Linode 防火墙 {} 入站规则", fw_id),
        })
    }
}

trait AsUsizeExt {
    fn as_usize(&self) -> Option<usize>;
}

impl AsUsizeExt for serde_json::Value {
    fn as_usize(&self) -> Option<usize> {
        self.as_u64().and_then(|v| usize::try_from(v).ok())
    }
}

fn validate_linode_id(raw: &str, field: &str) -> Result<String, CloudError> {
    let trimmed = raw.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !ok {
        return Err(CloudError::Unsupported(format!(
            "Linode {} 格式非法: {}",
            field,
            truncate_utf8_chars(trimmed, 40)
        )));
    }
    Ok(trimmed.to_string())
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

fn normalize_linode_status(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" => "running".to_string(),
        "offline" => "stopped".to_string(),
        "booting" | "provisioning" => "starting".to_string(),
        "shutting_down" => "stopping".to_string(),
        "" => "unknown".to_string(),
        other => other.to_string(),
    }
}

fn parse_linode_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let mut public_ip = String::new();
    let mut private_ip = String::new();
    if let Some(ips) = inst["ipv4"].as_array() {
        for item in ips {
            let ip_str = item.as_str().unwrap_or("").trim();
            if ip_str.is_empty() {
                continue;
            }
            if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
                if ip.is_private() || ip.is_link_local() {
                    if private_ip.is_empty() {
                        private_ip = ip_str.to_string();
                    }
                } else if public_ip.is_empty() {
                    public_ip = ip_str.to_string();
                }
            } else if public_ip.is_empty() {
                public_ip = ip_str.to_string();
            }
        }
    }

    let mut tags = BTreeMap::new();
    if let Some(arr) = inst["tags"].as_array() {
        for t in arr {
            if let Some(tag) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                tags.insert(tag.to_string(), String::new());
            }
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Linode,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id: json_id_to_string(&inst["id"]),
        kind: InstanceKind::Vm,
        name: inst["label"].as_str().unwrap_or("").trim().to_string(),
        public_ip,
        private_ip,
        os: inst["image"].as_str().unwrap_or("linux").trim().to_string(),
        status: normalize_linode_status(inst["status"].as_str().unwrap_or("")),
        instance_type: inst["type"].as_str().unwrap_or("").trim().to_string(),
        zone: inst["region"].as_str().unwrap_or(region).trim().to_string(),
        charge_type: "postpaid".to_string(),
        expire_at: String::new(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn normalize_linode_port_display(proto: &str, raw: &str) -> String {
    if proto == "icmp" || proto == "all" {
        return "-1/-1".to_string();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        "-1/-1".to_string()
    } else if trimmed.contains(',') {
        trimmed.to_string()
    } else if let Some((a, b)) = trimmed.split_once('-') {
        format!("{}/{}", a.trim(), b.trim())
    } else {
        format!("{}/{}", trimmed, trimmed)
    }
}

fn parse_linode_firewall(fw: &serde_json::Value) -> SecurityGroup {
    let id = json_id_to_string(&fw["id"]);
    let name = fw["label"].as_str().unwrap_or("").trim().to_string();
    let mut rules = Vec::new();

    for (key, direction) in [("inbound", "ingress"), ("outbound", "egress")] {
        if let Some(arr) = fw["rules"][key].as_array() {
            for r in arr {
                let raw_proto = r["protocol"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let proto = if raw_proto == "all" || raw_proto.is_empty() {
                    "all".to_string()
                } else {
                    raw_proto
                };
                let port_range =
                    normalize_linode_port_display(&proto, r["ports"].as_str().unwrap_or(""));
                let policy = match r["action"]
                    .as_str()
                    .unwrap_or("ACCEPT")
                    .to_ascii_uppercase()
                    .as_str()
                {
                    "DROP" => "drop".to_string(),
                    _ => "accept".to_string(),
                };
                let desc = r["label"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| r["description"].as_str().map(str::trim))
                    .unwrap_or("")
                    .to_string();

                let mut cidrs: Vec<String> = r["addresses"]["ipv4"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::trim))
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if cidrs.is_empty() {
                    cidrs.push(String::new());
                }
                for cidr in cidrs {
                    rules.push(SecurityGroupRule {
                        direction: direction.to_string(),
                        protocol: proto.clone(),
                        port_range: port_range.clone(),
                        cidr,
                        policy: policy.clone(),
                        description: desc.clone(),
                    });
                }
            }
        }
    }

    let resolved_name = if name.is_empty() { id.clone() } else { name };
    SecurityGroup {
        id,
        name: resolved_name,
        description: fw["status"].as_str().unwrap_or("").trim().to_string(),
        rules,
    }
}

fn format_linode_port_spec(proto: &str, ports: Option<(u16, u16)>) -> String {
    if proto == "all" || proto == "icmp" {
        return String::new();
    }
    match ports {
        Some((s, e)) if s == e => s.to_string(),
        Some((s, e)) => format!("{}-{}", s, e),
        None => "1-65535".to_string(),
    }
}

fn build_linode_inbound_rule(
    proto: &str,
    ports: Option<(u16, u16)>,
    cidr: &str,
    description: &str,
) -> (serde_json::Value, String) {
    let linode_proto = proto.to_ascii_uppercase();
    let port_spec = format_linode_port_spec(proto, ports);
    // Linode API 要求防火墙规则 label 为合法 ASCII（<=32 字符），中文备注写入 description
    let suffix: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    let port_tag = match ports {
        Some((s, e)) if s == e => format!("p{}", s),
        Some((s, e)) => format!("p{}-{}", s, e),
        None => "all".to_string(),
    };
    let raw_label = format!("opsbatch-{}-{}-{}", proto, port_tag, suffix);
    let label: String = raw_label.chars().take(32).collect();
    let desc_text: String = if description.trim().is_empty() {
        format!("OpsBatch 临时入站放行 ({})", cidr)
    } else {
        description.trim().chars().take(100).collect()
    };

    let mut obj = serde_json::json!({
        "action": "ACCEPT",
        "protocol": linode_proto,
        "label": label,
        "description": desc_text,
        "addresses": { "ipv4": [cidr] }
    });
    if !port_spec.is_empty() {
        obj["ports"] = serde_json::Value::String(port_spec);
    }
    (obj, label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_cred() -> AccountCredential {
        AccountCredential {
            account_id: "acc-linode".into(),
            account_name: "linode-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Linode,
            access_key_id: String::new(),
            access_key_secret: "linode_pat_secret_token_test".into(),
            extra: serde_json::json!({}),
        }
    }

    fn spawn_linode_mock<F>(handler: F) -> String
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
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nx-request-id: lin-req-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
    fn linode_verify_regions_instances_actions_and_firewalls_work() {
        let mock_url = spawn_linode_mock(|req_line, body| {
            if req_line.starts_with("GET /v4/profile") {
                (
                    200,
                    serde_json::json!({
                        "uid": 9001,
                        "username": "ops-admin",
                        "email": "ops@linode.example"
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v4/regions") {
                (
                    200,
                    serde_json::json!({
                        "data": [
                            {"id": "ap-northeast", "label": "Tokyo, JP", "status": "ok"},
                            {"id": "outage-dc", "label": "Outage", "status": "outage"}
                        ],
                        "page": 1,
                        "pages": 1
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v4/linode/instances/12345/firewalls") {
                (
                    200,
                    serde_json::json!({
                        "data": [{
                            "id": 777,
                            "label": "prod-fw",
                            "status": "enabled",
                            "rules": {
                                "inbound": [{
                                    "action": "ACCEPT",
                                    "protocol": "TCP",
                                    "ports": "22",
                                    "label": "ssh-rule",
                                    "addresses": {"ipv4": ["203.0.113.8/32"]}
                                }],
                                "outbound": []
                            }
                        }],
                        "page": 1,
                        "pages": 1
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v4/linode/instances") {
                (
                    200,
                    serde_json::json!({
                        "data": [{
                            "id": 12345,
                            "label": "linode-tyo-1",
                            "region": "ap-northeast",
                            "type": "g6-standard-2",
                            "image": "linode/ubuntu22.04",
                            "status": "running",
                            "ipv4": ["139.162.10.20", "192.168.128.5"],
                            "tags": ["web"]
                        }],
                        "page": 1,
                        "pages": 1
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("POST /v4/linode/instances/12345/reboot") {
                (200, "{}".into())
            } else if req_line.starts_with("GET /v4/networking/firewalls/777/rules") {
                (
                    200,
                    serde_json::json!({
                        "inbound": [
                            {
                                "action": "ACCEPT",
                                "protocol": "TCP",
                                "ports": "22",
                                "label": "ssh-rule",
                                "addresses": {"ipv4": ["203.0.113.8/32"]}
                            },
                            {
                                "action": "ACCEPT",
                                "protocol": "TCP",
                                "ports": "22",
                                "label": "opsbatch-tcp-p22-deadbeef",
                                "description": "临时放行",
                                "addresses": {"ipv4": ["203.0.113.8/32"]}
                            }
                        ],
                        "inbound_policy": "DROP",
                        "outbound": [],
                        "outbound_policy": "ACCEPT"
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("PUT /v4/networking/firewalls/777/rules") {
                assert!(body.contains("inbound"));
                assert!(body.contains("ssh-rule"), "绝不应误删永久规则 ssh-rule");
                (200, "{}".into())
            } else {
                (404, "{}".into())
            }
        });

        let driver = LinodeDriver::with_endpoint(mock_url);
        let cred = test_cred();
        assert!(driver.capabilities().security_groups);
        assert!(!driver.capabilities().snapshots);

        let id = driver.verify(&cred).unwrap();
        assert_eq!(id.account_id, "9001");
        assert!(id.display_name.contains("ops-admin"));

        let regions = driver.list_regions(&cred).unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id, "ap-northeast");

        let insts = driver.list_instances(&cred, "ap-northeast").unwrap();
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].public_ip, "139.162.10.20");
        assert_eq!(insts[0].private_ip, "192.168.128.5");
        assert_eq!(insts[0].status, "running");

        let op = driver
            .instance_action(
                &cred,
                "ap-northeast",
                InstanceKind::Vm,
                &["12345".into()],
                InstanceAction::Reboot,
            )
            .unwrap();
        assert_eq!(op.request_id, "lin-req-42");

        let sgs = driver
            .list_security_groups(&cred, "ap-northeast", "12345")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].rules[0].port_range, "22/22");

        let rule_req = IngressRuleRequest {
            security_group_id: "777".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.8".into(),
            description: "临时 SSH 放行".into(),
            ttl_minutes: None,
            instance_id: String::new(),
            remote_rule_id: None,
        };
        let (auth_op, rule_label) = driver
            .authorize_ingress_with_rule_id(&cred, "ap-northeast", &rule_req)
            .unwrap();
        assert_eq!(auth_op.request_id, "lin-req-42");
        let label = rule_label.expect("Linode 放行应返回 ASCII label 作为 remote_rule_id");
        assert!(label.starts_with("opsbatch-") && label.is_ascii() && label.len() <= 32);

        let rev_req = IngressRuleRequest {
            remote_rule_id: Some("opsbatch-tcp-p22-deadbeef".into()),
            ..rule_req
        };
        assert_eq!(
            driver
                .revoke_ingress(&cred, "ap-northeast", &rev_req)
                .unwrap()
                .request_id,
            "lin-req-42"
        );
    }

    #[test]
    fn linode_maps_401_403_429_errors_and_redacts_token() {
        let mock_url = spawn_linode_mock(|req_line, _| {
            if req_line.contains("/v4/profile") {
                (
                    401,
                    serde_json::json!({
                        "errors": [{"reason": "Invalid Token linode_pat_secret_token_test"}]
                    })
                    .to_string(),
                )
            } else if req_line.contains("/v4/regions") {
                (
                    403,
                    serde_json::json!({"errors": [{"reason": "Forbidden"}]}).to_string(),
                )
            } else {
                (
                    429,
                    serde_json::json!({"errors": [{"reason": "Too many requests"}]}).to_string(),
                )
            }
        });

        let driver = LinodeDriver::with_endpoint(mock_url);
        let cred = test_cred();

        let err401 = driver.verify(&cred).unwrap_err();
        assert!(matches!(err401, CloudError::Auth(_)));
        assert!(!err401.to_string().contains("linode_pat_secret_token_test"));

        let err403 = driver.list_regions(&cred).unwrap_err();
        assert!(matches!(err403, CloudError::Permission { .. }));

        let err429 = driver.list_instances(&cred, "ap-northeast").unwrap_err();
        assert!(err429.is_throttled());
    }

    #[test]
    fn linode_global_instance_list_distributes_across_regions_in_single_fetch() {
        let fetch_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = std::sync::Arc::clone(&fetch_hits);
        let mock_url = spawn_linode_mock(move |req_line, _| {
            if req_line.starts_with("GET /v4/linode/instances") {
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    200,
                    serde_json::json!({
                        "data": [
                            {
                                "id": 101,
                                "label": "tyo-1",
                                "region": "ap-northeast",
                                "type": "g6-standard-1",
                                "image": "linode/ubuntu22.04",
                                "status": "running",
                                "ipv4": ["139.162.1.1"],
                                "tags": []
                            },
                            {
                                "id": 102,
                                "label": "ewr-1",
                                "region": "us-east",
                                "type": "g6-standard-1",
                                "image": "linode/ubuntu22.04",
                                "status": "running",
                                "ipv4": ["45.33.1.2"],
                                "tags": []
                            }
                        ],
                        "page": 1,
                        "pages": 1
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let driver = LinodeDriver::with_endpoint(mock_url);
        assert!(driver.is_global_instance_list());
        let grouped = driver
            .list_instances_for_regions(
                &test_cred(),
                &["ap-northeast".into(), "us-east".into(), "eu-central".into()],
            )
            .unwrap();
        assert_eq!(fetch_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(grouped["ap-northeast"].len(), 1);
        assert_eq!(grouped["ap-northeast"][0].instance_id, "101");
        assert_eq!(grouped["us-east"].len(), 1);
        assert_eq!(grouped["us-east"][0].instance_id, "102");
        assert!(grouped["eu-central"].is_empty());
    }
}
