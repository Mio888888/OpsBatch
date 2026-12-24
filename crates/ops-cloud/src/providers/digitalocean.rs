//! DigitalOcean API v2 (Bearer Token) 驱动实现。

use super::{
    current_synced_at, map_provider_error, pagination_limit_error, parse_json_f64,
    resolve_same_origin_url, MAX_CLOUD_PAGES,
};
use crate::driver::CloudDriver;
use crate::http::{redact_secrets, send_text_with_request_id, truncate_utf8_chars};
use crate::model::{
    normalize_ingress_protocol, normalize_ipv4_cidr, parse_port_range_for_protocol,
    validate_cloud_region, AccountCredential, AccountIdentity, BillingSummary, Capabilities,
    CloudDisk, CloudError, CloudInstance, CloudSnapshot, IngressRuleRequest, InstanceAction,
    InstanceKind, OpResult, ProviderKind, Region, SecurityGroup, SecurityGroupRule,
};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use std::collections::BTreeMap;

/// DigitalOcean API v2 官方根端点。
const DEFAULT_DO_BASE_URL: &str = "https://api.digitalocean.com";

/// DigitalOcean 多云驱动。
#[derive(Debug, Clone, Default)]
pub struct DigitalOceanDriver {
    endpoint_override: Option<String>,
}

impl DigitalOceanDriver {
    /// 创建使用 DigitalOcean 官方标准 HTTPS 端点的驱动。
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
            .unwrap_or_else(|| DEFAULT_DO_BASE_URL.to_string())
    }

    fn bearer_token<'a>(&self, cred: &'a AccountCredential) -> Result<&'a str, CloudError> {
        let token = cred.access_key_secret.trim();
        if token.is_empty() {
            return Err(CloudError::Auth("DigitalOcean API Token 不能为空".into()));
        }
        Ok(token)
    }

    fn resolve_target_url(&self, path_or_next: &str) -> Result<String, CloudError> {
        resolve_same_origin_url(&self.base_url(), path_or_next)
    }

    fn call_api(
        &self,
        method: Method,
        path_or_url: &str,
        body: Option<&serde_json::Value>,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<(serde_json::Value, Option<String>), CloudError> {
        let token = self.bearer_token(cred)?;
        let secrets = [token, cred.access_key_id.as_str()];
        let url = self.resolve_target_url(path_or_url)?;

        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", token);
        let auth_val = HeaderValue::from_str(&bearer).map_err(|e| {
            CloudError::Auth(format!("构造 DigitalOcean Authorization 头失败: {}", e))
        })?;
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
            &["x-request-id"],
        )?;
        let (status, req_id, text) = (raw.status, raw.request_id, raw.body);

        if text.trim().is_empty() {
            if status >= 400 {
                return Err(map_provider_error(
                    ProviderKind::DigitalOcean,
                    status,
                    "",
                    "DigitalOcean 返回空错误响应",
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
                    "解析 DigitalOcean 响应 JSON 失败 ({}): {}",
                    e,
                    truncate_utf8_chars(&redact_secrets(&text, &secrets), 240)
                ),
                request_id: req_id.clone(),
            })?;

        if status >= 400 {
            let code = parsed["id"].as_str().unwrap_or("").trim();
            let msg = parsed["message"]
                .as_str()
                .map(|m| redact_secrets(m, &secrets))
                .unwrap_or_else(|| "DigitalOcean API 返回未知错误".to_string());
            return Err(map_provider_error(
                ProviderKind::DigitalOcean,
                status,
                code,
                &msg,
                req_id,
                action_hint,
            ));
        }

        Ok((parsed, req_id))
    }

    fn fetch_paginated_array(
        &self,
        initial_path: &str,
        array_key: &str,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<Vec<serde_json::Value>, CloudError> {
        let mut items = Vec::new();
        let mut next_url = Some(initial_path.to_string());
        let mut seen_urls = std::collections::HashSet::new();

        for _page in 0..MAX_CLOUD_PAGES {
            let Some(ref target) = next_url else {
                break;
            };
            if !seen_urls.insert(target.clone()) {
                return Err(CloudError::Api {
                    code: "DuplicatePaginationToken".into(),
                    message: format!(
                        "DigitalOcean {} 分页返回重复 next 链接，已中止避免死循环",
                        action_hint
                    ),
                    request_id: None,
                });
            }
            let (mut body, _) = self.call_api(Method::GET, target, None, cred, action_hint)?;
            if let Some(arr) = body[array_key].as_array_mut() {
                items.append(arr);
            }
            next_url = body["links"]["pages"]["next"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }

        if next_url.is_some() {
            return Err(pagination_limit_error(
                ProviderKind::DigitalOcean,
                action_hint,
            ));
        }

        Ok(items)
    }
}

impl CloudDriver for DigitalOceanDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::DigitalOcean
    }

    fn capabilities(&self) -> Capabilities {
        ProviderKind::DigitalOcean.capabilities()
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let (body, _) = self.call_api(Method::GET, "/v2/account", None, cred, "account:read")?;
        let acc = &body["account"];
        let uuid = acc["uuid"].as_str().unwrap_or("").trim().to_string();
        let email = acc["email"].as_str().unwrap_or("").trim().to_string();
        let account_id = if !uuid.is_empty() {
            uuid
        } else if !email.is_empty() {
            email.clone()
        } else {
            return Err(CloudError::Api {
                code: "InvalidResponse".into(),
                message: "DigitalOcean /v2/account 未返回账号 uuid 或 email".into(),
                request_id: None,
            });
        };
        let display_name = if !email.is_empty() {
            email
        } else {
            account_id.clone()
        };
        Ok(AccountIdentity {
            account_id,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let list =
            self.fetch_paginated_array("/v2/regions?per_page=200", "regions", cred, "region:read")?;
        let mut regions = Vec::new();
        for item in list {
            if item["available"].as_bool() == Some(false) {
                continue;
            }
            let slug = item["slug"].as_str().unwrap_or("").trim();
            if slug.is_empty() || validate_cloud_region(slug).is_err() {
                continue;
            }
            let name = item["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(slug);
            regions.push(Region::new(slug, name));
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
    ) -> Result<std::collections::HashMap<String, Vec<CloudInstance>>, CloudError> {
        let mut grouped = std::collections::HashMap::with_capacity(regions.len());
        for region in regions {
            validate_cloud_region(region).map_err(CloudError::Unsupported)?;
            grouped.entry(region.clone()).or_insert_with(Vec::new);
        }
        if grouped.is_empty() {
            return Ok(grouped);
        }
        let droplets = self.fetch_paginated_array(
            "/v2/droplets?per_page=200",
            "droplets",
            cred,
            "droplet:read",
        )?;
        let synced_at = current_synced_at();
        for d in &droplets {
            let reg_slug = d["region"]["slug"].as_str().unwrap_or("").trim();
            if reg_slug.is_empty() {
                // 空 region.slug 不得广播复制至所有区域，避免污染多区域对账结果
                log::warn!(
                    "[digitalocean] 跳过缺少 region.slug 的 Droplet {}",
                    json_id_to_string(&d["id"])
                );
                continue;
            }
            if let Some(bucket) = grouped.get_mut(reg_slug) {
                bucket.push(parse_do_droplet(d, cred, reg_slug, &synced_at));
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
        let droplets = self.fetch_paginated_array(
            "/v2/droplets?per_page=200",
            "droplets",
            cred,
            "droplet:read",
        )?;
        let synced_at = current_synced_at();
        let mut instances = Vec::new();
        for d in &droplets {
            let reg_slug = d["region"]["slug"].as_str().unwrap_or("").trim();
            if reg_slug != region {
                continue;
            }
            instances.push(parse_do_droplet(d, cred, region, &synced_at));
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
                "DigitalOcean 当前仅支持 Droplet (vm) 实例操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let action_type = match action {
            InstanceAction::Start => "power_on",
            InstanceAction::Stop => "shutdown",
            InstanceAction::Reboot => "reboot",
        };
        let payload = serde_json::json!({ "type": action_type });

        let mut req_ids = Vec::new();
        for id in instance_ids {
            let did = validate_do_segment(id, "droplet_id")?;
            let path = format!("/v2/droplets/{}/actions", did);
            let (body, hdr_req_id) =
                self.call_api(Method::POST, &path, Some(&payload), cred, "droplet:update")?;
            let action_id = json_id_to_string(&body["action"]["id"]);
            if !action_id.is_empty() {
                req_ids.push(action_id);
            } else if let Some(rid) = hdr_req_id {
                req_ids.push(rid);
            }
        }

        Ok(OpResult {
            action,
            region: region.to_string(),
            instance_ids: instance_ids.to_vec(),
            request_id: req_ids.join(","),
            message: format!(
                "已提交 DigitalOcean Droplet {} 请求（{} 台）",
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
        let mut droplet_tags = std::collections::HashSet::new();
        if let Ok(did) = validate_do_segment(inst_id, "droplet_id") {
            let droplet_path = format!("/v2/droplets/{}", did);
            if let Ok((d_body, _)) =
                self.call_api(Method::GET, &droplet_path, None, cred, "droplet:read")
            {
                if let Some(tags) = d_body["droplet"]["tags"].as_array() {
                    for t in tags {
                        if let Some(s) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            droplet_tags.insert(s.to_string());
                        }
                    }
                }
            }
        }

        let firewalls = self.fetch_paginated_array(
            "/v2/firewalls?per_page=200",
            "firewalls",
            cred,
            "firewall:read",
        )?;

        let mut groups = Vec::new();
        for fw in &firewalls {
            let attached_by_id = fw["droplet_ids"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| json_id_to_string(v) == inst_id));
            let attached_by_tag = !droplet_tags.is_empty()
                && fw["tags"].as_array().is_some_and(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::trim))
                        .any(|t| droplet_tags.contains(t))
                });
            if !attached_by_id && !attached_by_tag {
                continue;
            }
            groups.push(parse_do_firewall(fw));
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
        let fw_id = validate_do_segment(&req.security_group_id, "firewall_id")?;
        let payload = build_do_inbound_rules_payload(req)?;
        let path = format!("/v2/firewalls/{}/rules", fw_id);
        let (_, req_id) =
            self.call_api(Method::POST, &path, Some(&payload), cred, "firewall:update")?;
        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![fw_id.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已放行 DigitalOcean 防火墙 {} 入站规则", fw_id),
        })
    }

    fn revoke_ingress(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<OpResult, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let fw_id = validate_do_segment(&req.security_group_id, "firewall_id")?;
        let payload = build_do_inbound_rules_payload(req)?;
        let path = format!("/v2/firewalls/{}/rules", fw_id);
        let (_, req_id) = self.call_api(
            Method::DELETE,
            &path,
            Some(&payload),
            cred,
            "firewall:update",
        )?;
        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![fw_id.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已撤销 DigitalOcean 防火墙 {} 入站规则", fw_id),
        })
    }

    fn list_disks(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let path = format!("/v2/volumes?region={}&per_page=200", region);
        let volumes = self.fetch_paginated_array(&path, "volumes", cred, "volume:read")?;
        let inst_filter = instance_id.trim();

        let mut disks = Vec::new();
        for v in &volumes {
            let disk = parse_do_volume(v, region);
            if !inst_filter.is_empty() {
                let matched = v["droplet_ids"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|id| json_id_to_string(id) == inst_filter));
                if !matched {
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
        let vol_id = validate_do_segment(disk_id, "volume_id")?;
        let snap_name = sanitize_do_snapshot_name(name);
        let path = format!("/v2/volumes/{}/snapshots", vol_id);
        let payload = serde_json::json!({ "name": snap_name });
        let (body, req_id) =
            self.call_api(Method::POST, &path, Some(&payload), cred, "snapshot:create")?;
        let snapshot_id = body["snapshot"]["id"]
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
            message: format!("已为 DigitalOcean 卷 {} 创建快照 {}", vol_id, snapshot_id),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let raw_snaps = self.fetch_paginated_array(
            "/v2/snapshots?resource_type=volume&per_page=200",
            "snapshots",
            cred,
            "snapshot:read",
        )?;
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());

        let mut snapshots = Vec::new();
        for s in &raw_snaps {
            if let Some(regs) = s["regions"].as_array() {
                if !regs.is_empty() && !regs.iter().any(|r| r.as_str() == Some(region)) {
                    continue;
                }
            }
            let snap = parse_do_snapshot(s, region);
            if let Some(filter) = disk_filter {
                if snap.disk_id != filter {
                    continue;
                }
            }
            snapshots.push(snap);
        }
        Ok(snapshots)
    }

    fn get_billing_summary(&self, cred: &AccountCredential) -> Result<BillingSummary, CloudError> {
        let (body, req_id) = self.call_api(
            Method::GET,
            "/v2/customers/my/balance",
            None,
            cred,
            "billing:read",
        )?;
        parse_do_billing_summary(&body, cred, req_id)
    }
}

fn parse_do_billing_summary(
    body: &serde_json::Value,
    cred: &AccountCredential,
    req_id: Option<String>,
) -> Result<BillingSummary, CloudError> {
    let account_balance = parse_json_f64(&body["account_balance"]);
    let month_spend = parse_json_f64(&body["month_to_date_usage"]);
    let month_to_date_balance = parse_json_f64(&body["month_to_date_balance"]);

    if account_balance.is_none() && month_spend.is_none() && month_to_date_balance.is_none() {
        return Err(CloudError::Api {
            code: "InvalidResponse".into(),
            message: "DigitalOcean /v2/customers/my/balance 未返回有效的余额或用量字段".into(),
            request_id: req_id,
        });
    }

    let updated_at = body["generated_at"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(current_synced_at);

    let note = match month_to_date_balance {
        Some(mtd) => format!("月至今总余额: {:.2}", mtd),
        None => String::new(),
    };

    Ok(BillingSummary {
        account_id: cred.account_id.clone(),
        currency: "USD".to_string(),
        available_balance: account_balance.or(month_to_date_balance),
        month_spend,
        updated_at,
        note,
    })
}

fn validate_do_segment(raw: &str, field: &str) -> Result<String, CloudError> {
    let trimmed = raw.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= 128
        && !trimmed.contains("..")
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !ok {
        return Err(CloudError::Unsupported(format!(
            "DigitalOcean {} 格式非法: {}",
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

fn normalize_do_status(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "active" => "running".to_string(),
        "off" => "stopped".to_string(),
        "new" => "starting".to_string(),
        "" => "unknown".to_string(),
        other => other.to_string(),
    }
}

fn parse_do_droplet(
    d: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let mut public_ip = String::new();
    let mut private_ip = String::new();
    if let Some(v4s) = d["networks"]["v4"].as_array() {
        for iface in v4s {
            let ip = iface["ip_address"].as_str().unwrap_or("").trim();
            let kind = iface["type"].as_str().unwrap_or("").trim();
            if ip.is_empty() {
                continue;
            }
            if kind == "public" && public_ip.is_empty() {
                public_ip = ip.to_string();
            } else if kind == "private" && private_ip.is_empty() {
                private_ip = ip.to_string();
            }
        }
    }

    let os = {
        let dist = d["image"]["distribution"].as_str().unwrap_or("").trim();
        let name = d["image"]["name"].as_str().unwrap_or("").trim();
        if !dist.is_empty() && !name.is_empty() {
            format!("{} {}", dist, name)
        } else {
            d["image"]["slug"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("linux")
                .to_string()
        }
    };

    let mut tags = BTreeMap::new();
    if let Some(arr) = d["tags"].as_array() {
        for t in arr {
            if let Some(tag) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                tags.insert(tag.to_string(), String::new());
            }
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::DigitalOcean,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id: json_id_to_string(&d["id"]),
        kind: InstanceKind::Vm,
        name: d["name"].as_str().unwrap_or("").trim().to_string(),
        public_ip,
        private_ip,
        os,
        status: normalize_do_status(d["status"].as_str().unwrap_or("")),
        instance_type: d["size_slug"].as_str().unwrap_or("").trim().to_string(),
        zone: d["region"]["slug"]
            .as_str()
            .unwrap_or(region)
            .trim()
            .to_string(),
        charge_type: "postpaid".to_string(),
        expire_at: String::new(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn normalize_do_port_display(proto: &str, raw: &str) -> String {
    if proto == "icmp" {
        return "-1/-1".to_string();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") || trimmed == "0" {
        "-1/-1".to_string()
    } else if let Some((a, b)) = trimmed.split_once('-') {
        format!("{}/{}", a.trim(), b.trim())
    } else {
        format!("{}/{}", trimmed, trimmed)
    }
}

fn parse_do_firewall(fw: &serde_json::Value) -> SecurityGroup {
    let id = fw["id"].as_str().unwrap_or("").trim().to_string();
    let name = fw["name"].as_str().unwrap_or("").trim().to_string();
    let mut rules = Vec::new();

    for (key, direction, addr_key) in [
        ("inbound_rules", "ingress", "sources"),
        ("outbound_rules", "egress", "destinations"),
    ] {
        if let Some(arr) = fw[key].as_array() {
            for r in arr {
                let proto = r["protocol"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let port_range =
                    normalize_do_port_display(&proto, r["ports"].as_str().unwrap_or(""));
                let addrs = r[addr_key]["addresses"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::trim))
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let cidr_list = if addrs.is_empty() {
                    vec![String::new()]
                } else {
                    addrs
                };
                for cidr in cidr_list {
                    rules.push(SecurityGroupRule {
                        direction: direction.to_string(),
                        protocol: proto.clone(),
                        port_range: port_range.clone(),
                        cidr,
                        policy: "accept".to_string(),
                        description: name.clone(),
                    });
                }
            }
        }
    }

    SecurityGroup {
        id,
        name,
        description: fw["status"].as_str().unwrap_or("").trim().to_string(),
        rules,
    }
}

fn build_do_inbound_rules_payload(
    req: &IngressRuleRequest,
) -> Result<serde_json::Value, CloudError> {
    let proto = normalize_ingress_protocol(&req.protocol)?;
    let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
    let cidr = normalize_ipv4_cidr(&req.cidr)?;

    let port_spec = match ports {
        Some((s, e)) if s == e => s.to_string(),
        Some((s, e)) => format!("{}-{}", s, e),
        None => "1-65535".to_string(),
    };

    let inbound_rules = if proto == "all" {
        vec![
            serde_json::json!({
                "protocol": "tcp",
                "ports": "1-65535",
                "sources": { "addresses": [cidr] }
            }),
            serde_json::json!({
                "protocol": "udp",
                "ports": "1-65535",
                "sources": { "addresses": [cidr] }
            }),
            serde_json::json!({
                "protocol": "icmp",
                "sources": { "addresses": [cidr] }
            }),
        ]
    } else if proto == "icmp" {
        vec![serde_json::json!({
            "protocol": "icmp",
            "sources": { "addresses": [cidr] }
        })]
    } else {
        vec![serde_json::json!({
            "protocol": proto,
            "ports": port_spec,
            "sources": { "addresses": [cidr] }
        })]
    };

    Ok(serde_json::json!({ "inbound_rules": inbound_rules }))
}

fn parse_do_volume(v: &serde_json::Value, fallback_region: &str) -> CloudDisk {
    let first_droplet = v["droplet_ids"]
        .as_array()
        .and_then(|a| a.first())
        .map(json_id_to_string)
        .unwrap_or_default();
    let status = if first_droplet.is_empty() {
        "Available"
    } else {
        "In_use"
    };
    let region = v["region"]["slug"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_region)
        .to_string();

    CloudDisk {
        disk_id: v["id"].as_str().unwrap_or("").trim().to_string(),
        name: v["name"].as_str().unwrap_or("").trim().to_string(),
        size_gb: v["size_gigabytes"].as_u64().unwrap_or(0),
        category: v["filesystem_type"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("block")
            .to_string(),
        disk_type: "data".to_string(),
        status: status.to_string(),
        instance_id: first_droplet,
        region,
        zone: String::new(),
        encrypted: false,
    }
}

fn parse_do_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    CloudSnapshot {
        snapshot_id: json_id_to_string(&s["id"]),
        name: s["name"].as_str().unwrap_or("").trim().to_string(),
        disk_id: json_id_to_string(&s["resource_id"]),
        size_gb: s["min_disk_size"].as_u64().unwrap_or(0),
        status: "available".to_string(),
        progress: "100%".to_string(),
        created_at: s["created_at"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
    }
}

fn sanitize_do_snapshot_name(raw: &str) -> String {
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
    if !trimmed.is_empty() {
        let truncated: String = trimmed.chars().take(64).collect();
        let final_name = truncated.trim_end_matches('-');
        if !final_name.is_empty() {
            final_name.to_string()
        } else {
            format!("snap-{}", chrono::Utc::now().timestamp_millis())
        }
    } else {
        format!("snap-{}", chrono::Utc::now().timestamp_millis())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_cred() -> AccountCredential {
        AccountCredential {
            account_id: "acc-do".into(),
            account_name: "do-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::DigitalOcean,
            access_key_id: String::new(),
            access_key_secret: "dop_v1_secret_token_test".into(),
            extra: serde_json::json!({}),
        }
    }

    fn spawn_do_mock<F>(handler: F) -> String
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
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nx-request-id: do-req-99\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
    fn do_verify_regions_droplets_actions_firewalls_volumes_snapshots_work() {
        let mock_url = spawn_do_mock(|req_line, body| {
            if req_line.starts_with("GET /v2/account") {
                (
                    200,
                    serde_json::json!({
                        "account": {"uuid": "do-uuid-1", "email": "ops@do.example", "status": "active"}
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/regions") {
                (
                    200,
                    serde_json::json!({
                        "regions": [
                            {"slug": "sgp1", "name": "Singapore 1", "available": true},
                            {"slug": "nyc2", "name": "New York 2", "available": false}
                        ]
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/droplets") {
                (
                    200,
                    serde_json::json!({
                        "droplets": [{
                            "id": 3164444,
                            "name": "web-sgp-1",
                            "status": "active",
                            "size_slug": "s-2vcpu-4gb",
                            "region": {"slug": "sgp1"},
                            "image": {"distribution": "Ubuntu", "name": "22.04 (LTS) x64"},
                            "networks": {
                                "v4": [
                                    {"ip_address": "10.104.0.2", "type": "private"},
                                    {"ip_address": "188.166.200.1", "type": "public"}
                                ]
                            },
                            "tags": ["prod"]
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("POST /v2/droplets/3164444/actions") {
                assert!(body.contains("power_on"));
                (
                    201,
                    serde_json::json!({"action": {"id": 98765}}).to_string(),
                )
            } else if req_line.starts_with("GET /v2/firewalls") {
                (
                    200,
                    serde_json::json!({
                        "firewalls": [{
                            "id": "fw-do-1",
                            "name": "web-fw",
                            "status": "succeeded",
                            "droplet_ids": [3164444],
                            "inbound_rules": [{
                                "protocol": "tcp",
                                "ports": "22",
                                "sources": {"addresses": ["203.0.113.1/32"]}
                            }],
                            "outbound_rules": []
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("POST /v2/firewalls/fw-do-1/rules")
                || req_line.starts_with("DELETE /v2/firewalls/fw-do-1/rules")
            {
                assert!(body.contains("inbound_rules"));
                (204, String::new())
            } else if req_line.starts_with("GET /v2/volumes") {
                (
                    200,
                    serde_json::json!({
                        "volumes": [{
                            "id": "vol-do-1",
                            "name": "data-disk",
                            "size_gigabytes": 100,
                            "filesystem_type": "ext4",
                            "region": {"slug": "sgp1"},
                            "droplet_ids": [3164444]
                        }]
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("POST /v2/volumes/vol-do-1/snapshots") {
                (
                    201,
                    serde_json::json!({"snapshot": {"id": "snap-do-1", "name": "vol-bk"}})
                        .to_string(),
                )
            } else if req_line.starts_with("GET /v2/snapshots") {
                (
                    200,
                    serde_json::json!({
                        "snapshots": [{
                            "id": "snap-do-1",
                            "name": "vol-bk",
                            "resource_id": "vol-do-1",
                            "min_disk_size": 100,
                            "regions": ["sgp1"],
                            "created_at": "2026-12-04T08:00:00Z"
                        }]
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let driver = DigitalOceanDriver::with_endpoint(mock_url);
        let cred = test_cred();

        let id = driver.verify(&cred).unwrap();
        assert_eq!(id.account_id, "do-uuid-1");
        assert_eq!(id.display_name, "ops@do.example");

        let regions = driver.list_regions(&cred).unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id, "sgp1");

        let droplets = driver.list_instances(&cred, "sgp1").unwrap();
        assert_eq!(droplets.len(), 1);
        assert_eq!(droplets[0].instance_id, "3164444");
        assert_eq!(droplets[0].public_ip, "188.166.200.1");
        assert_eq!(droplets[0].private_ip, "10.104.0.2");
        assert_eq!(droplets[0].status, "running");

        let op = driver
            .instance_action(
                &cred,
                "sgp1",
                InstanceKind::Vm,
                &["3164444".into()],
                InstanceAction::Start,
            )
            .unwrap();
        assert_eq!(op.request_id, "98765");

        let sgs = driver
            .list_security_groups(&cred, "sgp1", "3164444")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].rules[0].port_range, "22/22");

        let rule_req = IngressRuleRequest {
            security_group_id: "fw-do-1".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.1".into(),
            description: String::new(),
            ttl_minutes: None,
            instance_id: String::new(),
            remote_rule_id: None,
        };
        assert_eq!(
            driver
                .authorize_ingress(&cred, "sgp1", &rule_req)
                .unwrap()
                .request_id,
            "do-req-99"
        );
        assert_eq!(
            driver
                .revoke_ingress(&cred, "sgp1", &rule_req)
                .unwrap()
                .request_id,
            "do-req-99"
        );

        let disks = driver.list_disks(&cred, "sgp1", "3164444").unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].size_gb, 100);

        let snap_op = driver
            .create_snapshot(&cred, "sgp1", "vol-do-1", "vol-bk")
            .unwrap();
        assert_eq!(snap_op.instance_ids, vec!["snap-do-1".to_string()]);

        let snaps = driver
            .list_snapshots(&cred, "sgp1", Some("vol-do-1"))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].snapshot_id, "snap-do-1");
    }

    #[test]
    fn do_maps_401_403_429_errors_and_redacts_token() {
        let mock_url = spawn_do_mock(|req_line, _| {
            if req_line.contains("/v2/account") {
                (
                    401,
                    serde_json::json!({
                        "id": "unauthorized",
                        "message": "Invalid token dop_v1_secret_token_test"
                    })
                    .to_string(),
                )
            } else if req_line.contains("/v2/regions") {
                (
                    403,
                    serde_json::json!({"id": "forbidden", "message": "Forbidden"}).to_string(),
                )
            } else {
                (
                    429,
                    serde_json::json!({"id": "too_many_requests", "message": "Rate limit exceeded"})
                        .to_string(),
                )
            }
        });

        let driver = DigitalOceanDriver::with_endpoint(mock_url);
        let cred = test_cred();

        let err401 = driver.verify(&cred).unwrap_err();
        assert!(matches!(err401, CloudError::Auth(_)));
        assert!(!err401.to_string().contains("dop_v1_secret_token_test"));

        let err403 = driver.list_regions(&cred).unwrap_err();
        assert!(matches!(err403, CloudError::Permission { .. }));

        let err429 = driver.list_instances(&cred, "sgp1").unwrap_err();
        assert!(err429.is_throttled());
    }

    #[test]
    fn do_billing_balance_and_error_redaction_work() {
        let mock_url = spawn_do_mock(|req_line, _| {
            if req_line.starts_with("GET /v2/customers/my/balance") {
                (
                    200,
                    serde_json::json!({
                        "month_to_date_balance": "23.44",
                        "account_balance": "12.23",
                        "month_to_date_usage": "11.21",
                        "generated_at": "2026-12-04T15:01:12Z"
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let driver = DigitalOceanDriver::with_endpoint(mock_url);
        let cred = test_cred();
        assert!(driver.capabilities().billing);
        assert!(!driver.capabilities().metrics);

        let billing = driver.get_billing_summary(&cred).unwrap();
        assert_eq!(billing.account_id, "acc-do");
        assert_eq!(billing.currency, "USD");
        assert!((billing.available_balance.unwrap() - 12.23).abs() < 1e-6);
        assert!((billing.month_spend.unwrap() - 11.21).abs() < 1e-6);
        assert_eq!(billing.updated_at, "2026-12-04T15:01:12Z");
        assert!(billing.note.contains("23.44"));

        // 校验不支持的实例监控与错误脱敏
        let metrics_err = driver
            .get_instance_metrics(&cred, "sgp1", "3164444", 15)
            .unwrap_err();
        assert!(matches!(metrics_err, CloudError::Unsupported(_)));

        let err_url = spawn_do_mock(|_, _| {
            (
                403,
                serde_json::json!({
                    "id": "forbidden",
                    "message": "Token dop_v1_secret_token_test lacks billing:read"
                })
                .to_string(),
            )
        });
        let err_driver = DigitalOceanDriver::with_endpoint(err_url);
        let err = err_driver.get_billing_summary(&cred).unwrap_err();
        assert!(matches!(err, CloudError::Permission { .. }));
        assert!(!err.to_string().contains("dop_v1_secret_token_test"));
    }

    #[test]
    fn do_skips_empty_region_slug_matches_firewall_tags_and_stops_duplicate_page() {
        let mock_url = spawn_do_mock(|req_line, _| {
            if req_line.starts_with("GET /v2/droplets/42") {
                (
                    200,
                    serde_json::json!({
                        "droplet": {
                            "id": 42,
                            "tags": ["web-prod"]
                        }
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/droplets") {
                (
                    200,
                    serde_json::json!({
                        "droplets": [
                            {
                                "id": 42,
                                "name": "nyc-vm",
                                "status": "active",
                                "region": {"slug": "nyc3"},
                                "networks": {"v4": []},
                                "tags": ["web-prod"]
                            },
                            {
                                "id": 99,
                                "name": "no-region-vm",
                                "status": "active",
                                "region": {"slug": ""},
                                "networks": {"v4": []},
                                "tags": []
                            }
                        ],
                        "links": {}
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/firewalls") {
                (
                    200,
                    serde_json::json!({
                        "firewalls": [{
                            "id": "fw-tag-1",
                            "name": "tag-fw",
                            "droplet_ids": [],
                            "tags": ["web-prod"],
                            "inbound_rules": [],
                            "outbound_rules": []
                        }],
                        "links": {}
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/regions") {
                (
                    200,
                    serde_json::json!({
                        "regions": [],
                        "links": {"pages": {"next": "/v2/regions?per_page=200"}}
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let driver = DigitalOceanDriver::with_endpoint(mock_url);
        let cred = test_cred();

        // 空 region.slug 不得广播到所有区域
        let grouped = driver
            .list_instances_for_regions(&cred, &["nyc3".into(), "sgp1".into()])
            .unwrap();
        assert_eq!(grouped["nyc3"].len(), 1);
        assert_eq!(grouped["nyc3"][0].instance_id, "42");
        assert!(grouped["sgp1"].is_empty());

        // 防火墙按 tags 匹配
        let sgs = driver.list_security_groups(&cred, "nyc3", "42").unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].id, "fw-tag-1");

        // 分页重复 next 链接立即报错短路
        let page_err = driver.list_regions(&cred).unwrap_err();
        assert!(matches!(
            page_err,
            CloudError::Api { ref code, .. } if code == "DuplicatePaginationToken"
        ));
    }
}
