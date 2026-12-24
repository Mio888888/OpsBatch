//! Vultr API v2 (Bearer Token) 驱动实现。

use super::{
    current_synced_at, map_provider_error, pagination_limit_error, validate_resource_segment,
    MAX_CLOUD_PAGES,
};
use crate::driver::CloudDriver;
use crate::http::{redact_secrets, send_text_with_request_id, truncate_utf8_chars};
use crate::model::{
    validate_cloud_region, AccountCredential, AccountIdentity, Capabilities, CloudDisk, CloudError,
    CloudInstance, CloudSnapshot, InstanceAction, InstanceKind, OpResult, ProviderKind, Region,
};
use crate::signer::percent_encode;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use std::collections::{BTreeMap, HashMap};

/// Vultr API v2 官方根端点。
const DEFAULT_VULTR_BASE_URL: &str = "https://api.vultr.com";

/// Vultr 多云驱动。
#[derive(Debug, Clone, Default)]
pub struct VultrDriver {
    endpoint_override: Option<String>,
}

impl VultrDriver {
    /// 创建使用 Vultr 官方标准 HTTPS 端点的驱动。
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
            .unwrap_or_else(|| DEFAULT_VULTR_BASE_URL.to_string())
    }

    fn bearer_token<'a>(&self, cred: &'a AccountCredential) -> Result<&'a str, CloudError> {
        let token = cred.access_key_secret.trim();
        if token.is_empty() {
            return Err(CloudError::Auth("Vultr API Key 不能为空".into()));
        }
        Ok(token)
    }

    fn call_api(
        &self,
        method: Method,
        path: &str,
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
            .map_err(|e| CloudError::Auth(format!("构造 Vultr Authorization 头失败: {}", e)))?;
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
                    ProviderKind::Vultr,
                    status,
                    "",
                    "Vultr API 返回空错误响应",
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
                    "解析 Vultr 响应 JSON 失败 ({}): {}",
                    e,
                    truncate_utf8_chars(&redact_secrets(&text, &secrets), 240)
                ),
                request_id: req_id.clone(),
            })?;

        if status >= 400 {
            let msg = parsed["error"]
                .as_str()
                .map(|m| redact_secrets(m, &secrets))
                .unwrap_or_else(|| "Vultr API 返回未知错误".to_string());
            return Err(map_provider_error(
                ProviderKind::Vultr,
                status,
                &format!("HTTP_{}", status),
                &msg,
                req_id,
                action_hint,
            ));
        }

        Ok((parsed, req_id))
    }

    fn fetch_cursor_array(
        &self,
        base_path: &str,
        array_key: &str,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<Vec<serde_json::Value>, CloudError> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();

        for _page in 0..MAX_CLOUD_PAGES {
            let path = match cursor {
                Some(ref c) => {
                    let sep = if base_path.contains('?') { '&' } else { '?' };
                    format!("{}{}cursor={}", base_path, sep, percent_encode(c))
                }
                None => base_path.to_string(),
            };
            let (mut body, _) = self.call_api(Method::GET, &path, None, cred, action_hint)?;
            if let Some(arr) = body[array_key].as_array_mut() {
                items.append(arr);
            }
            cursor = body["meta"]["links"]["next"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref next_c) = cursor {
                if !seen_cursors.insert(next_c.clone()) {
                    return Err(CloudError::Api {
                        code: "DuplicatePaginationToken".into(),
                        message: format!(
                            "Vultr {} 分页返回重复 cursor，已中止避免死循环",
                            action_hint
                        ),
                        request_id: None,
                    });
                }
            } else {
                return Ok(items);
            }
        }

        if cursor.is_some() {
            return Err(pagination_limit_error(ProviderKind::Vultr, action_hint));
        }

        Ok(items)
    }
}

impl CloudDriver for VultrDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Vultr
    }

    fn capabilities(&self) -> Capabilities {
        ProviderKind::Vultr.capabilities()
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        let (body, _) = self.call_api(Method::GET, "/v2/account", None, cred, "account:read")?;
        let acc = &body["account"];
        let email = acc["email"].as_str().unwrap_or("").trim().to_string();
        let name = acc["name"].as_str().unwrap_or("").trim().to_string();
        let account_id = if !email.is_empty() {
            email.clone()
        } else if !name.is_empty() {
            name.clone()
        } else {
            return Err(CloudError::Api {
                code: "InvalidResponse".into(),
                message: "Vultr /v2/account 未返回账号 email 或 name".into(),
                request_id: None,
            });
        };
        let display_name = if !name.is_empty() && !email.is_empty() && name != email {
            format!("{} ({})", name, email)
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
            self.fetch_cursor_array("/v2/regions?per_page=500", "regions", cred, "regions:read")?;
        let mut regions = Vec::new();
        for item in list {
            let id = item["id"].as_str().unwrap_or("").trim();
            if id.is_empty() || validate_cloud_region(id).is_err() {
                continue;
            }
            let city = item["city"].as_str().unwrap_or("").trim();
            let country = item["country"].as_str().unwrap_or("").trim();
            let display = match (city.is_empty(), country.is_empty()) {
                (false, false) => format!("{}, {}", city, country),
                (false, true) => city.to_string(),
                _ => id.to_string(),
            };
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
        for region in regions {
            validate_cloud_region(region).map_err(CloudError::Unsupported)?;
            grouped.entry(region.clone()).or_insert_with(Vec::new);
        }
        if grouped.is_empty() {
            return Ok(grouped);
        }
        // Vultr `/v2/instances` 在不指定 `region` 时一次返回全账号所有区域实例。
        let list = self.fetch_cursor_array(
            "/v2/instances?per_page=500",
            "instances",
            cred,
            "instances:read",
        )?;
        let synced_at = current_synced_at();
        for inst in &list {
            let inst_region = inst["region"].as_str().unwrap_or("").trim();
            if let Some(bucket) = grouped.get_mut(inst_region) {
                bucket.push(parse_vultr_instance(inst, cred, inst_region, &synced_at));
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
        let path = format!("/v2/instances?region={}&per_page=500", region);
        let list = self.fetch_cursor_array(&path, "instances", cred, "instances:read")?;
        let synced_at = current_synced_at();

        let mut instances = Vec::new();
        for inst in &list {
            let inst_region = inst["region"].as_str().unwrap_or("").trim();
            if !inst_region.is_empty() && inst_region != region {
                continue;
            }
            instances.push(parse_vultr_instance(inst, cred, region, &synced_at));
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
                "Vultr 当前仅支持标准实例 (vm) 操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let op_seg = match action {
            InstanceAction::Start => "start",
            InstanceAction::Stop => "halt",
            InstanceAction::Reboot => "reboot",
        };

        let mut req_ids = Vec::new();
        if instance_ids.len() == 1 {
            let id = validate_vultr_id(&instance_ids[0], "instance_id")?;
            let path = format!("/v2/instances/{}/{}", id, op_seg);
            let (_, req_id) = self.call_api(Method::POST, &path, None, cred, "instances:power")?;
            if let Some(rid) = req_id {
                req_ids.push(rid);
            }
        } else {
            let path = format!("/v2/instances/{}", op_seg);
            for chunk in instance_ids.chunks(50) {
                let valid_ids: Vec<String> = chunk
                    .iter()
                    .map(|id| validate_vultr_id(id, "instance_id"))
                    .collect::<Result<Vec<_>, _>>()?;
                let payload = serde_json::json!({ "instance_ids": valid_ids });
                let (_, req_id) = crate::http::retry_chunk_on_throttle(|| {
                    self.call_api(Method::POST, &path, Some(&payload), cred, "instances:power")
                })?;
                if let Some(rid) = req_id {
                    req_ids.push(rid);
                }
            }
        }

        Ok(OpResult {
            action,
            region: region.to_string(),
            instance_ids: instance_ids.to_vec(),
            request_id: req_ids.join(","),
            message: format!(
                "已提交 Vultr 实例 {} 请求（{} 台）",
                action.as_str(),
                instance_ids.len()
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
        let inst_filter = instance_id.trim();
        let mut disks = Vec::new();

        // 若指定了实例，先查询其自带系统盘（Vultr 快照针对实例直接创建）
        if !inst_filter.is_empty() {
            let valid_id = validate_vultr_id(inst_filter, "instance_id")?;
            let inst_path = format!("/v2/instances/{}", valid_id);
            match self.call_api(Method::GET, &inst_path, None, cred, "instances:read") {
                Ok((body, _)) => {
                    let inst = &body["instance"];
                    if inst.is_object() {
                        let label = inst["label"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .or_else(|| inst["hostname"].as_str().map(str::trim))
                            .unwrap_or(&valid_id);
                        disks.push(CloudDisk {
                            disk_id: valid_id.clone(),
                            name: format!("{} (系统盘)", label),
                            size_gb: inst["disk"].as_u64().unwrap_or(0),
                            category: inst["plan"].as_str().unwrap_or("nvme").trim().to_string(),
                            disk_type: "system".to_string(),
                            status: "In_use".to_string(),
                            instance_id: valid_id,
                            region: region.to_string(),
                            zone: String::new(),
                            encrypted: false,
                        });
                    }
                }
                Err(CloudError::Api { ref code, .. }) if code == "HTTP_404" => {}
                Err(err) => return Err(err),
            }
        }

        // 同时查询 Block Storage 块存储卷（若账号无 blocks 权限则优雅忽略）
        match self.fetch_cursor_array("/v2/blocks?per_page=500", "blocks", cred, "blocks:read") {
            Ok(blocks) => {
                for b in &blocks {
                    let b_reg = b["region"].as_str().unwrap_or("").trim();
                    if !b_reg.is_empty() && b_reg != region {
                        continue;
                    }
                    let attached = b["attached_to_instance"].as_str().unwrap_or("").trim();
                    if !inst_filter.is_empty() && attached != inst_filter {
                        continue;
                    }
                    disks.push(CloudDisk {
                        disk_id: b["id"].as_str().unwrap_or("").trim().to_string(),
                        name: b["label"].as_str().unwrap_or("").trim().to_string(),
                        size_gb: b["size_gb"].as_u64().unwrap_or(0),
                        category: b["block_type"]
                            .as_str()
                            .unwrap_or("block_storage")
                            .trim()
                            .to_string(),
                        disk_type: "data".to_string(),
                        status: b["status"].as_str().unwrap_or("").trim().to_string(),
                        instance_id: attached.to_string(),
                        region: region.to_string(),
                        zone: String::new(),
                        encrypted: false,
                    });
                }
            }
            Err(CloudError::Permission { .. } | CloudError::Unsupported(_)) => {}
            Err(CloudError::Api { ref code, .. }) if code == "HTTP_404" => {}
            Err(err) => return Err(err),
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
        let target_id =
            validate_resource_segment("instance_id", &validate_vultr_id(disk_id, "instance_id")?)?;
        // 核验目标属于 Vultr 实例（Vultr 仅支持对实例系统盘快照，不支持 Block Storage 数据盘 ID）
        let inst_path = format!("/v2/instances/{}", target_id);
        match self.call_api(Method::GET, &inst_path, None, cred, "instances:read") {
            Ok((inst_body, _)) if inst_body["instance"].is_object() => {}
            Ok(_) => {
                return Err(CloudError::Unsupported(format!(
                    "Vultr 仅支持对实例系统盘创建快照，未找到实例 {}（请确认未选择 Block Storage 数据盘）",
                    target_id
                )));
            }
            Err(CloudError::Api { ref code, .. }) if code == "HTTP_404" => {
                return Err(CloudError::Unsupported(format!(
                    "Vultr 仅支持对实例系统盘创建快照，实例 {} 不存在（若传入的是 Block Storage 数据盘 ID 则不支持快照）",
                    target_id
                )));
            }
            Err(err) => return Err(err),
        }
        let mut payload = serde_json::json!({ "instance_id": target_id });
        if !name.trim().is_empty() {
            payload["description"] = serde_json::Value::String(name.trim().to_string());
        }

        let (body, req_id) = self.call_api(
            Method::POST,
            "/v2/snapshots",
            Some(&payload),
            cred,
            "snapshots:create",
        )?;
        let snapshot_id = body["snapshot"]["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&target_id)
            .to_string();

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snapshot_id.clone()],
            request_id: req_id.unwrap_or_default(),
            message: format!("已为 Vultr 实例 {} 创建快照 {}", target_id, snapshot_id),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let list = self.fetch_cursor_array(
            "/v2/snapshots?per_page=500",
            "snapshots",
            cred,
            "snapshots:read",
        )?;
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());

        let mut snapshots = Vec::new();
        for s in &list {
            let snap = parse_vultr_snapshot(s, region);
            if let Some(filter) = disk_filter {
                if !snap.disk_id.is_empty() && snap.disk_id != filter {
                    continue;
                }
            }
            snapshots.push(snap);
        }
        Ok(snapshots)
    }
}

fn validate_vultr_id(raw: &str, field: &str) -> Result<String, CloudError> {
    let trimmed = raw.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= 128
        && !trimmed.contains("..")
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !ok {
        return Err(CloudError::Unsupported(format!(
            "Vultr {} 格式非法: {}",
            field,
            truncate_utf8_chars(trimmed, 40)
        )));
    }
    Ok(trimmed.to_string())
}

fn clean_vultr_ip(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "0.0.0.0" {
        String::new()
    } else {
        trimmed.to_string()
    }
}

fn normalize_vultr_status(power_status: &str, status: &str) -> String {
    let p = power_status.trim().to_ascii_lowercase();
    if !p.is_empty() {
        return p;
    }
    match status.trim().to_ascii_lowercase().as_str() {
        "active" => "running".to_string(),
        "pending" => "starting".to_string(),
        "" => "unknown".to_string(),
        other => other.to_string(),
    }
}

fn parse_vultr_instance(
    inst: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let label = inst["label"].as_str().unwrap_or("").trim();
    let hostname = inst["hostname"].as_str().unwrap_or("").trim();
    let name = if !label.is_empty() {
        label.to_string()
    } else {
        hostname.to_string()
    };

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
        provider: ProviderKind::Vultr,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id: inst["id"].as_str().unwrap_or("").trim().to_string(),
        kind: InstanceKind::Vm,
        name,
        public_ip: clean_vultr_ip(inst["main_ip"].as_str().unwrap_or("")),
        private_ip: clean_vultr_ip(inst["internal_ip"].as_str().unwrap_or("")),
        os: inst["os"].as_str().unwrap_or("linux").trim().to_string(),
        status: normalize_vultr_status(
            inst["power_status"].as_str().unwrap_or(""),
            inst["status"].as_str().unwrap_or(""),
        ),
        instance_type: inst["plan"].as_str().unwrap_or("").trim().to_string(),
        zone: inst["region"].as_str().unwrap_or(region).trim().to_string(),
        charge_type: "postpaid".to_string(),
        expire_at: String::new(),
        tags,
        gone: false,
        synced_at: synced_at.to_string(),
        linked_host_id: None,
    }
}

fn parse_vultr_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    let raw_size = s["size"].as_u64().unwrap_or(0);
    let size_gb = if raw_size >= 1_073_741_824 {
        raw_size / 1_073_741_824
    } else {
        raw_size
    };
    let status = s["status"].as_str().unwrap_or("").trim().to_string();
    let progress = if status.eq_ignore_ascii_case("complete") {
        "100%".to_string()
    } else {
        String::new()
    };

    CloudSnapshot {
        snapshot_id: s["id"].as_str().unwrap_or("").trim().to_string(),
        name: s["description"].as_str().unwrap_or("").trim().to_string(),
        disk_id: s["instance_id"].as_str().unwrap_or("").trim().to_string(),
        size_gb,
        status,
        progress,
        created_at: s["date_created"].as_str().unwrap_or("").trim().to_string(),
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
            account_id: "acc-vultr".into(),
            account_name: "vultr-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Vultr,
            access_key_id: String::new(),
            access_key_secret: "VULTR_SECRET_TOKEN_XYZ".into(),
            extra: serde_json::json!({}),
        }
    }

    fn spawn_vultr_mock<F>(handler: F) -> String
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
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nx-request-id: vultr-req-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
    fn vultr_verify_regions_instances_batch_actions_and_snapshots_work() {
        let mock_url = spawn_vultr_mock(|req_line, body| {
            if req_line.starts_with("GET /v2/account") {
                (
                    200,
                    serde_json::json!({
                        "account": {"name": "OpsBatch", "email": "ops@vultr.example", "balance": -12.5}
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/regions") {
                (
                    200,
                    serde_json::json!({
                        "regions": [
                            {"id": "nrt", "city": "Tokyo", "country": "JP"}
                        ],
                        "meta": {"links": {"next": ""}}
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/instances?") {
                (
                    200,
                    serde_json::json!({
                        "instances": [{
                            "id": "cb676a46-66fd-4dfb-b839-443f2e6c0b60",
                            "label": "tokyo-api-1",
                            "hostname": "tokyo-api-1",
                            "main_ip": "149.28.10.20",
                            "internal_ip": "10.99.0.5",
                            "os": "Ubuntu 22.04 x64",
                            "power_status": "running",
                            "status": "active",
                            "plan": "vc2-2c-4gb",
                            "region": "nrt",
                            "disk": 80,
                            "tags": ["api"]
                        }],
                        "meta": {"links": {"next": ""}}
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/instances/cb676a46-66fd-4dfb-b839-443f2e6c0b60")
            {
                (
                    200,
                    serde_json::json!({
                        "instance": {
                            "id": "cb676a46-66fd-4dfb-b839-443f2e6c0b60",
                            "label": "tokyo-api-1",
                            "disk": 80,
                            "plan": "vc2-2c-4gb"
                        }
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/blocks") {
                (200, serde_json::json!({"blocks": []}).to_string())
            } else if req_line
                .starts_with("POST /v2/instances/cb676a46-66fd-4dfb-b839-443f2e6c0b60/halt")
            {
                (204, String::new())
            } else if req_line.starts_with("POST /v2/instances/reboot") {
                assert!(body.contains("instance_ids"));
                (204, String::new())
            } else if req_line.starts_with("POST /v2/snapshots") {
                (
                    201,
                    serde_json::json!({
                        "snapshot": {
                            "id": "88205543-08f5-4c30-a3f5-511223344556",
                            "description": "nightly",
                            "status": "pending"
                        }
                    })
                    .to_string(),
                )
            } else if req_line.starts_with("GET /v2/snapshots") {
                (
                    200,
                    serde_json::json!({
                        "snapshots": [{
                            "id": "88205543-08f5-4c30-a3f5-511223344556",
                            "description": "nightly",
                            "size": 85899345920u64,
                            "status": "complete",
                            "date_created": "2026-12-04T06:00:00Z"
                        }],
                        "meta": {"links": {"next": ""}}
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let driver = VultrDriver::with_endpoint(mock_url);
        let cred = test_cred();
        assert!(driver.capabilities().batch_action);
        assert!(!driver.capabilities().security_groups);

        let id = driver.verify(&cred).unwrap();
        assert_eq!(id.account_id, "ops@vultr.example");

        let regions = driver.list_regions(&cred).unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id, "nrt");

        let insts = driver.list_instances(&cred, "nrt").unwrap();
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].public_ip, "149.28.10.20");
        assert_eq!(insts[0].private_ip, "10.99.0.5");

        let op1 = driver
            .instance_action(
                &cred,
                "nrt",
                InstanceKind::Vm,
                &["cb676a46-66fd-4dfb-b839-443f2e6c0b60".into()],
                InstanceAction::Stop,
            )
            .unwrap();
        assert_eq!(op1.request_id, "vultr-req-1");

        let op_batch = driver
            .instance_action(
                &cred,
                "nrt",
                InstanceKind::Vm,
                &["id-1".into(), "id-2".into()],
                InstanceAction::Reboot,
            )
            .unwrap();
        assert_eq!(op_batch.instance_ids.len(), 2);

        let disks = driver
            .list_disks(&cred, "nrt", "cb676a46-66fd-4dfb-b839-443f2e6c0b60")
            .unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].size_gb, 80);

        let snap_op = driver
            .create_snapshot(
                &cred,
                "nrt",
                "cb676a46-66fd-4dfb-b839-443f2e6c0b60",
                "nightly",
            )
            .unwrap();
        assert_eq!(
            snap_op.instance_ids,
            vec!["88205543-08f5-4c30-a3f5-511223344556".to_string()]
        );

        let snaps = driver.list_snapshots(&cred, "nrt", None).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].size_gb, 80);
        assert_eq!(snaps[0].progress, "100%");
    }

    #[test]
    fn vultr_maps_401_403_429_errors_and_redacts_token() {
        let mock_url = spawn_vultr_mock(|req_line, _| {
            if req_line.contains("/v2/account") {
                (
                    401,
                    serde_json::json!({
                        "error": "Invalid API token VULTR_SECRET_TOKEN_XYZ.",
                        "status": 401
                    })
                    .to_string(),
                )
            } else if req_line.contains("/v2/regions") {
                (
                    403,
                    serde_json::json!({"error": "Insufficient ACL", "status": 403}).to_string(),
                )
            } else {
                (
                    429,
                    serde_json::json!({"error": "Rate limit reached", "status": 429}).to_string(),
                )
            }
        });

        let driver = VultrDriver::with_endpoint(mock_url);
        let cred = test_cred();

        let err401 = driver.verify(&cred).unwrap_err();
        assert!(matches!(err401, CloudError::Auth(_)));
        assert!(!err401.to_string().contains("VULTR_SECRET_TOKEN_XYZ"));

        let err403 = driver.list_regions(&cred).unwrap_err();
        assert!(matches!(err403, CloudError::Permission { .. }));

        let err429 = driver.list_instances(&cred, "nrt").unwrap_err();
        assert!(err429.is_throttled());
    }

    #[test]
    fn vultr_global_instance_list_distributes_across_regions_in_single_fetch() {
        let fetch_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = std::sync::Arc::clone(&fetch_hits);
        let mock_url = spawn_vultr_mock(move |req_line, _| {
            if req_line.starts_with("GET /v2/instances") {
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    200,
                    serde_json::json!({
                        "instances": [
                            {
                                "id": "v-1",
                                "label": "tyo-v1",
                                "region": "nrt",
                                "main_ip": "149.28.1.1",
                                "internal_ip": "10.0.0.1",
                                "os": "Ubuntu",
                                "power_status": "running",
                                "plan": "vc2-1c-1gb"
                            },
                            {
                                "id": "v-2",
                                "label": "sgp-v2",
                                "region": "sgp",
                                "main_ip": "149.28.2.2",
                                "internal_ip": "10.0.0.2",
                                "os": "Ubuntu",
                                "power_status": "stopped",
                                "plan": "vc2-1c-1gb"
                            }
                        ],
                        "meta": {"links": {"next": ""}}
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let driver = VultrDriver::with_endpoint(mock_url);
        assert!(driver.is_global_instance_list());
        let grouped = driver
            .list_instances_for_regions(&test_cred(), &["nrt".into(), "sgp".into(), "fra".into()])
            .unwrap();
        assert_eq!(fetch_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(grouped["nrt"].len(), 1);
        assert_eq!(grouped["nrt"][0].instance_id, "v-1");
        assert_eq!(grouped["sgp"].len(), 1);
        assert_eq!(grouped["sgp"][0].instance_id, "v-2");
        assert!(grouped["fra"].is_empty());
    }
}
