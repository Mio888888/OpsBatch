//! 华为云驱动实现（IAM、ECS、VPC 安全组、EVS 云盘与快照）。

use super::{
    current_synced_at, map_provider_error, pagination_limit_error, validate_resource_segment,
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
use crate::signer::huawei::build_huawei_signed_request;
use reqwest::Method;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

static HUAWEI_PROJECT_CACHE: OnceLock<Mutex<HashMap<(String, String), String>>> = OnceLock::new();

/// 清理进程级华为云 IAM `project_id` 缓存（用于账号变更/删除或锁库）。
pub(crate) fn clear_project_cache() {
    if let Some(cache) = HUAWEI_PROJECT_CACHE.get() {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

/// 华为云多云驱动。
#[derive(Debug, Default)]
pub struct HuaweiDriver {
    iam_endpoint_override: Option<String>,
    ecs_endpoint_override: Option<String>,
    vpc_endpoint_override: Option<String>,
    evs_endpoint_override: Option<String>,
    /// 进程内缓存 `(ak, region) -> project_id`，减少同一账号同步多区域时的重复 IAM 查询。
    project_cache: Mutex<HashMap<(String, String), String>>,
}

impl HuaweiDriver {
    /// 创建使用华为云官方标准 HTTPS 端点的驱动。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建支持测试端点覆盖的驱动实例（仅限测试使用）。
    #[cfg(test)]
    pub(crate) fn with_endpoints(
        iam: Option<String>,
        ecs: Option<String>,
        vpc: Option<String>,
        evs: Option<String>,
    ) -> Self {
        Self {
            iam_endpoint_override: iam,
            ecs_endpoint_override: ecs,
            vpc_endpoint_override: vpc,
            evs_endpoint_override: evs,
            project_cache: Mutex::new(HashMap::new()),
        }
    }

    fn iam_target(&self) -> (String, String) {
        let host = "iam.myhuaweicloud.com".to_string();
        let url = self
            .iam_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn ecs_target(&self, region: &str) -> (String, String) {
        let host = format!("ecs.{}.myhuaweicloud.com", region);
        let url = self
            .ecs_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn vpc_target(&self, region: &str) -> (String, String) {
        let host = format!("vpc.{}.myhuaweicloud.com", region);
        let url = self
            .vpc_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn evs_target(&self, region: &str) -> (String, String) {
        let host = format!("evs.{}.myhuaweicloud.com", region);
        let url = self
            .evs_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", host));
        (url, host)
    }

    fn active_project_cache(&self) -> &Mutex<HashMap<(String, String), String>> {
        // 生产环境复用进程级共享 project_id 缓存，测试覆盖自定义 IAM 端点时走实例私有缓存防串扰。
        if self.iam_endpoint_override.is_some() {
            &self.project_cache
        } else {
            HUAWEI_PROJECT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn call_huawei_json(
        &self,
        method: Method,
        base_url: &str,
        host: &str,
        path: &str,
        query: &BTreeMap<String, String>,
        body_opt: Option<&serde_json::Value>,
        cred: &AccountCredential,
        action_hint: &str,
    ) -> Result<(serde_json::Value, Option<String>), CloudError> {
        let secrets = [cred.access_key_secret.as_str(), cred.access_key_id.as_str()];
        let body_bytes = match body_opt {
            Some(v) => serde_json::to_vec(v).map_err(|e| CloudError::Unsupported(e.to_string()))?,
            None => Vec::new(),
        };
        let extra_headers: Vec<(&str, &str)> = if body_opt.is_some() {
            vec![("content-type", "application/json")]
        } else {
            Vec::new()
        };

        let signed = build_huawei_signed_request(
            method.as_str(),
            base_url,
            host,
            path,
            query,
            &extra_headers,
            &body_bytes,
            &cred.access_key_id,
            &cred.access_key_secret,
        )?;

        let raw = send_text_with_request_id(
            method,
            &signed.url,
            signed.headers,
            (!body_bytes.is_empty()).then_some(body_bytes),
            &secrets,
            &["x-request-id"],
        )?;
        let (status, header_req_id, text) = (raw.status, raw.request_id, raw.body);

        if text.trim().is_empty() && (200..300).contains(&status) {
            return Ok((serde_json::Value::Object(Default::default()), header_req_id));
        }

        let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| CloudError::Api {
            code: format!("HTTP_{}", status),
            message: format!(
                "解析华为云响应 JSON 失败 ({}): {}",
                e,
                truncate_utf8_chars(&redact_secrets(&text, &secrets), 200)
            ),
            request_id: header_req_id.clone(),
        })?;

        if status >= 400 {
            let (code, msg, body_req_id) = parse_huawei_error(&body);
            let req_id = body_req_id.or(header_req_id);
            let clean_msg = redact_secrets(&msg, &secrets);
            if is_huawei_auth_error(status, &code, &clean_msg) {
                return Err(CloudError::Auth(if clean_msg.is_empty() {
                    format!("错误码 {}", code)
                } else {
                    format!("[{}] {}", code, clean_msg)
                }));
            }
            return Err(map_provider_error(
                ProviderKind::Huawei,
                status,
                &code,
                &clean_msg,
                req_id,
                action_hint,
            ));
        }

        Ok((body, header_req_id))
    }

    fn fetch_iam_projects(
        &self,
        cred: &AccountCredential,
    ) -> Result<Vec<HuaweiProject>, CloudError> {
        let (url, host) = self.iam_target();
        let (body, _) = self.call_huawei_json(
            Method::GET,
            &url,
            &host,
            "/v3/projects",
            &BTreeMap::new(),
            None,
            cred,
            "iam:projects:listProjects",
        )?;

        let mut projects = Vec::new();
        if let Some(arr) = body["projects"].as_array() {
            for item in arr {
                if let Some(p) = parse_huawei_project(item) {
                    projects.push(p);
                }
            }
        }
        {
            let mut guard = self
                .active_project_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for p in &projects {
                if p.enabled {
                    guard.insert((cred.access_key_id.clone(), p.name.clone()), p.id.clone());
                }
            }
        }
        Ok(projects)
    }

    fn resolve_project_id(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<String, CloudError> {
        if let Some(pid) = cred.extra_str("project_id") {
            validate_project_id(pid)?;
            return Ok(pid.to_string());
        }
        {
            let guard = self
                .active_project_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(pid) = guard.get(&(cred.access_key_id.clone(), region.to_string())) {
                return Ok(pid.clone());
            }
        }
        let projects = self.fetch_iam_projects(cred)?;
        if let Some(found) = projects
            .into_iter()
            .find(|p| p.enabled && p.name.eq_ignore_ascii_case(region))
        {
            validate_project_id(&found.id)?;
            return Ok(found.id);
        }
        Err(CloudError::Unsupported(format!(
            "未在华为云 IAM 中找到区域 {} 对应的 project_id，请在账号扩展配置填写 project_id",
            region
        )))
    }
}

#[derive(Debug, Clone)]
struct HuaweiProject {
    id: String,
    name: String,
    domain_id: String,
    enabled: bool,
}

fn parse_huawei_project(val: &serde_json::Value) -> Option<HuaweiProject> {
    let id = val["id"].as_str().unwrap_or("").trim().to_string();
    if id.is_empty() {
        return None;
    }
    let name = val["name"].as_str().unwrap_or("").trim().to_string();
    let domain_id = val["domain_id"].as_str().unwrap_or("").trim().to_string();
    let enabled = val["enabled"].as_bool().unwrap_or(true);
    Some(HuaweiProject {
        id,
        name,
        domain_id,
        enabled,
    })
}

fn validate_project_id(pid: &str) -> Result<(), CloudError> {
    if pid.trim().is_empty() {
        return Err(CloudError::Auth("华为云 project_id 不能为空".into()));
    }
    validate_resource_segment("project_id", pid).map(|_| ())
}

fn is_huawei_auth_error(status: u16, code: &str, msg: &str) -> bool {
    let lower_code = code.to_ascii_lowercase();
    let lower_msg = msg.to_ascii_lowercase();
    status == 401
        || lower_code == "apigw.0301"
        || lower_code.starts_with("iam.0001")
        || lower_msg.contains("incorrect iam authentication")
        || lower_msg.contains("invalid ak")
        || lower_msg.contains("invalid signature")
}

fn parse_huawei_error(body: &serde_json::Value) -> (String, String, Option<String>) {
    let req_id = body["request_id"]
        .as_str()
        .or_else(|| body["requestId"].as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(code) = body["error_code"].as_str() {
        let msg = body["error_msg"].as_str().unwrap_or("");
        return (code.trim().to_string(), msg.trim().to_string(), req_id);
    }
    if let Some(err_obj) = body["error"].as_object() {
        let code = err_obj
            .get("code")
            .map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let msg = err_obj
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        return (code, msg, req_id);
    }
    let code = body["code"].as_str().unwrap_or("").trim().to_string();
    let msg = body["message"]
        .as_str()
        .or_else(|| body["error_msg"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    (code, msg, req_id)
}

impl CloudDriver for HuaweiDriver {
    fn provider(&self) -> ProviderKind {
        ProviderKind::Huawei
    }

    fn capabilities(&self) -> Capabilities {
        ProviderKind::Huawei.capabilities()
    }

    fn verify(&self, cred: &AccountCredential) -> Result<AccountIdentity, CloudError> {
        if let Some(pid) = cred.extra_str("project_id") {
            validate_project_id(pid)?;
            let (url, host) = self.iam_target();
            let path = format!("/v3/projects/{}", pid);
            let (body, _) = self.call_huawei_json(
                Method::GET,
                &url,
                &host,
                &path,
                &BTreeMap::new(),
                None,
                cred,
                "iam:projects:getProject",
            )?;
            let project =
                parse_huawei_project(&body["project"]).ok_or_else(|| CloudError::Api {
                    code: "InvalidResponse".into(),
                    message: "华为云 IAM 项目查询响应中未解析到 project 字段".into(),
                    request_id: None,
                })?;
            let account_id = if !project.domain_id.is_empty() {
                project.domain_id
            } else {
                project.id.clone()
            };
            let display_name = if !project.name.is_empty() {
                format!("{} ({})", project.name, project.id)
            } else {
                project.id
            };
            return Ok(AccountIdentity {
                account_id,
                display_name,
            });
        }

        let projects = self.fetch_iam_projects(cred)?;
        let first = projects.first().ok_or_else(|| {
            CloudError::Auth(
                "华为云 IAM 未返回任何可用项目，请检查 AK/SK 权限或填写 project_id".into(),
            )
        })?;
        let account_id = if !first.domain_id.is_empty() {
            first.domain_id.clone()
        } else {
            first.id.clone()
        };
        let display_name = format!("IAM Domain {} ({} projects)", account_id, projects.len());
        Ok(AccountIdentity {
            account_id,
            display_name,
        })
    }

    fn list_regions(&self, cred: &AccountCredential) -> Result<Vec<Region>, CloudError> {
        let projects = self.fetch_iam_projects(cred)?;
        let default_map: HashMap<String, String> = ProviderKind::Huawei
            .default_regions()
            .into_iter()
            .map(|r| (r.id, r.name))
            .collect();

        let mut regions = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for p in projects {
            if !p.enabled {
                continue;
            }
            let name = p.name.trim();
            if validate_cloud_region(name).is_ok() && seen.insert(name.to_string()) {
                let display = default_map
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| name.to_string());
                regions.push(Region::new(name, display));
            }
        }
        if regions.is_empty() {
            return Ok(ProviderKind::Huawei.default_regions());
        }
        Ok(regions)
    }

    fn list_instances(
        &self,
        cred: &AccountCredential,
        region: &str,
    ) -> Result<Vec<CloudInstance>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let project_id = self.resolve_project_id(cred, region)?;
        let (url, host) = self.ecs_target(region);
        let path = format!("/v1/{}/cloudservers/detail", project_id);
        let limit: usize = 100;
        let synced_at = current_synced_at();
        let mut instances = Vec::new();

        for page_num in 1..=MAX_CLOUD_PAGES {
            let mut query = BTreeMap::new();
            query.insert("limit".into(), limit.to_string());
            query.insert("offset".into(), page_num.to_string());

            let (body, _) = self.call_huawei_json(
                Method::GET,
                &url,
                &host,
                &path,
                &query,
                None,
                cred,
                "ecs:cloudServers:list",
            )?;

            let batch_len = body["servers"]
                .as_array()
                .map(|arr| {
                    for srv in arr {
                        instances.push(parse_huawei_instance(srv, cred, region, &synced_at));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["count"].as_u64().unwrap_or(0) as usize;
            if batch_len < limit || (total_count > 0 && instances.len() >= total_count) {
                return Ok(instances);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Huawei,
            "ecs:cloudServers:list",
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
                "华为云当前仅支持标准 ECS (vm) 实例操作，不支持 {}",
                kind.as_str()
            )));
        }
        if instance_ids.is_empty() {
            return Err(CloudError::Unsupported("实例 ID 列表不能为空".into()));
        }

        let project_id = self.resolve_project_id(cred, region)?;
        let (url, host) = self.ecs_target(region);
        let path = format!("/v1/{}/cloudservers/action", project_id);
        let action_hint = match action {
            InstanceAction::Start => "ecs:cloudServers:start",
            InstanceAction::Stop => "ecs:cloudServers:stop",
            InstanceAction::Reboot => "ecs:cloudServers:reboot",
        };

        let mut job_ids = Vec::new();
        for chunk in instance_ids.chunks(100) {
            let servers: Vec<serde_json::Value> = chunk
                .iter()
                .map(|id| serde_json::json!({ "id": id }))
                .collect();
            let payload = match action {
                InstanceAction::Start => serde_json::json!({
                    "os-start": { "servers": servers }
                }),
                InstanceAction::Stop => serde_json::json!({
                    "os-stop": { "type": "SOFT", "servers": servers }
                }),
                InstanceAction::Reboot => serde_json::json!({
                    "reboot": { "type": "SOFT", "servers": servers }
                }),
            };
            let (body, header_req_id) = crate::http::retry_chunk_on_throttle(|| {
                self.call_huawei_json(
                    Method::POST,
                    &url,
                    &host,
                    &path,
                    &BTreeMap::new(),
                    Some(&payload),
                    cred,
                    action_hint,
                )
            })?;
            if let Some(jid) = body["job_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(header_req_id)
            {
                job_ids.push(jid);
            }
        }

        Ok(OpResult {
            action,
            region: region.to_string(),
            instance_ids: instance_ids.to_vec(),
            request_id: job_ids.join(","),
            message: format!(
                "已提交华为云 ECS {} 请求（{} 台）",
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
        let inst_id = validate_resource_segment("instance_id", instance_id)?;
        let project_id = self.resolve_project_id(cred, region)?;
        let (ecs_url, ecs_host) = self.ecs_target(region);
        let srv_path = format!("/v1/{}/cloudservers/{}", project_id, inst_id);
        let (srv_body, _) = self.call_huawei_json(
            Method::GET,
            &ecs_url,
            &ecs_host,
            &srv_path,
            &BTreeMap::new(),
            None,
            cred,
            "ecs:cloudServers:get",
        )?;

        let mut sg_ids = Vec::new();
        if let Some(arr) = srv_body["server"]["security_groups"].as_array() {
            for item in arr {
                if let Some(id) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !sg_ids.iter().any(|x| x == id) {
                        sg_ids.push(id.to_string());
                    }
                }
            }
        }
        if sg_ids.is_empty() {
            return Ok(Vec::new());
        }

        let (vpc_url, vpc_host) = self.vpc_target(region);
        let mut groups = Vec::with_capacity(sg_ids.len());
        for sg_id in sg_ids {
            let sg_id = validate_resource_segment("security_group_id", &sg_id)?;
            let sg_path = format!("/v3/{}/vpc/security-groups/{}", project_id, sg_id);
            let (sg_body, _) = self.call_huawei_json(
                Method::GET,
                &vpc_url,
                &vpc_host,
                &sg_path,
                &BTreeMap::new(),
                None,
                cred,
                "vpc:securityGroups:get",
            )?;
            groups.push(parse_huawei_security_group(
                &sg_body["security_group"],
                &sg_id,
            ));
        }
        Ok(groups)
    }

    fn authorize_ingress_with_rule_id(
        &self,
        cred: &AccountCredential,
        region: &str,
        req: &IngressRuleRequest,
    ) -> Result<(OpResult, Option<String>), CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let sg_id = validate_resource_segment("security_group_id", &req.security_group_id)?;
        let project_id = self.resolve_project_id(cred, region)?;
        let payload = build_huawei_sg_rule_payload(req)?;
        let (vpc_url, vpc_host) = self.vpc_target(region);
        let path = format!("/v3/{}/vpc/security-group-rules", project_id);

        let (body, header_req_id) = self.call_huawei_json(
            Method::POST,
            &vpc_url,
            &vpc_host,
            &path,
            &BTreeMap::new(),
            Some(&payload),
            cred,
            "vpc:securityGroupRules:create",
        )?;
        let rule_id = body["security_group_rule"]["id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let req_id = body["request_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(header_req_id)
            .or_else(|| rule_id.clone())
            .unwrap_or_default();

        Ok((
            OpResult {
                action: InstanceAction::Start,
                region: region.to_string(),
                instance_ids: vec![sg_id.to_string()],
                request_id: req_id,
                message: format!("已放行华为云安全组 {} 入站规则", sg_id),
            },
            rule_id,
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
        let sg_id = validate_resource_segment("security_group_id", &req.security_group_id)?;
        let project_id = self.resolve_project_id(cred, region)?;
        let (vpc_url, vpc_host) = self.vpc_target(region);

        let exact_rule_id = req
            .remote_rule_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let matched_rule_id = if let Some(remote_id) = exact_rule_id {
            validate_resource_segment("security_group_rule_id", remote_id)?
        } else {
            let proto = normalize_ingress_protocol(&req.protocol)?;
            let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
            let expected_port_range = expected_huawei_port_range(proto, ports);
            let cidr = normalize_ipv4_cidr(&req.cidr)?;

            let rules_path = format!("/v3/{}/vpc/security-group-rules", project_id);
            let mut marker: Option<String> = None;
            let mut seen_markers: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut fallback_rule_id: Option<String> = None;
            let mut preferred_rule_id: Option<String> = None;
            let mut pagination_exhausted = false;

            for _page in 0..MAX_CLOUD_PAGES {
                let mut query = BTreeMap::new();
                query.insert("security_group_id".into(), sg_id.clone());
                query.insert("limit".into(), "200".into());
                if let Some(ref m) = marker {
                    query.insert("marker".into(), m.clone());
                }

                let (rules_body, _) = self.call_huawei_json(
                    Method::GET,
                    &vpc_url,
                    &vpc_host,
                    &rules_path,
                    &query,
                    None,
                    cred,
                    "vpc:securityGroupRules:list",
                )?;

                if let Some(arr) = rules_body["security_group_rules"].as_array() {
                    for r in arr {
                        if huawei_rule_matches(r, proto, &expected_port_range, &cidr) {
                            if let Some(id) =
                                r["id"].as_str().map(str::trim).filter(|s| !s.is_empty())
                            {
                                let desc_lower =
                                    r["description"].as_str().unwrap_or("").to_ascii_lowercase();
                                if desc_lower.contains("opsbatch") {
                                    preferred_rule_id = Some(id.to_string());
                                    break;
                                }
                                if fallback_rule_id.is_none() {
                                    fallback_rule_id = Some(id.to_string());
                                }
                            }
                        }
                    }
                }

                if preferred_rule_id.is_some() {
                    break;
                }

                marker = rules_body["page_info"]["next_marker"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(ref next_m) = marker {
                    if !seen_markers.insert(next_m.clone()) {
                        return Err(CloudError::Api {
                            code: "DuplicatePaginationToken".into(),
                            message: "华为云安全组规则分页返回重复 marker，已中止避免死循环".into(),
                            request_id: None,
                        });
                    }
                } else {
                    break;
                }
                if _page + 1 == MAX_CLOUD_PAGES {
                    pagination_exhausted = true;
                }
            }

            let found = preferred_rule_id.or(fallback_rule_id).ok_or_else(|| {
                if pagination_exhausted {
                    pagination_limit_error(ProviderKind::Huawei, "vpc:securityGroupRules:list")
                } else {
                    CloudError::Api {
                        code: "SecurityGroupRuleNotFound".into(),
                        message: format!(
                            "未在安全组 {} 中找到匹配的入站规则 ({} {} {})",
                            sg_id, proto, expected_port_range, cidr
                        ),
                        request_id: None,
                    }
                }
            })?;
            validate_resource_segment("security_group_rule_id", &found)?
        };

        let del_path = format!(
            "/v3/{}/vpc/security-group-rules/{}",
            project_id, matched_rule_id
        );
        let (del_body, header_req_id) = self.call_huawei_json(
            Method::DELETE,
            &vpc_url,
            &vpc_host,
            &del_path,
            &BTreeMap::new(),
            None,
            cred,
            "vpc:securityGroupRules:delete",
        )?;
        let req_id = del_body["request_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(header_req_id)
            .unwrap_or(matched_rule_id);

        Ok(OpResult {
            action: InstanceAction::Stop,
            region: region.to_string(),
            instance_ids: vec![sg_id.to_string()],
            request_id: req_id,
            message: format!("已撤销华为云安全组 {} 入站规则", sg_id),
        })
    }

    fn list_disks(
        &self,
        cred: &AccountCredential,
        region: &str,
        instance_id: &str,
    ) -> Result<Vec<CloudDisk>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let project_id = self.resolve_project_id(cred, region)?;
        let (evs_url, evs_host) = self.evs_target(region);
        let path = format!("/v2/{}/cloudvolumes/detail", project_id);
        let limit: usize = 100;
        let inst_filter = instance_id.trim();
        let mut disks = Vec::new();

        for page in 0..MAX_CLOUD_PAGES {
            let offset = page * limit;
            let mut query = BTreeMap::new();
            query.insert("limit".into(), limit.to_string());
            query.insert("offset".into(), offset.to_string());

            let (body, _) = self.call_huawei_json(
                Method::GET,
                &evs_url,
                &evs_host,
                &path,
                &query,
                None,
                cred,
                "evs:volumes:list",
            )?;

            let batch_len = body["volumes"]
                .as_array()
                .map(|arr| {
                    for v in arr {
                        let disk = parse_huawei_disk(v, region);
                        if inst_filter.is_empty() || disk.instance_id == inst_filter {
                            disks.push(disk);
                        }
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["count"].as_u64().unwrap_or(0) as usize;
            if batch_len < limit || (total_count > 0 && offset + batch_len >= total_count) {
                return Ok(disks);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Huawei,
            "evs:volumes:list",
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
        let project_id = self.resolve_project_id(cred, region)?;
        let (evs_url, evs_host) = self.evs_target(region);
        let path = format!("/v2/{}/cloudsnapshots", project_id);

        let mut snap_obj = serde_json::json!({
            "volume_id": did,
            "force": true,
        });
        if !name.trim().is_empty() {
            snap_obj["name"] = serde_json::Value::String(name.trim().to_string());
        }
        let payload = serde_json::json!({ "snapshot": snap_obj });

        let (body, header_req_id) = self.call_huawei_json(
            Method::POST,
            &evs_url,
            &evs_host,
            &path,
            &BTreeMap::new(),
            Some(&payload),
            cred,
            "evs:snapshots:create",
        )?;
        let snapshot_id = body["snapshot"]["id"]
            .as_str()
            .or_else(|| body["id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(did)
            .to_string();
        let req_id = header_req_id.unwrap_or_else(|| snapshot_id.clone());

        Ok(OpResult {
            action: InstanceAction::Start,
            region: region.to_string(),
            instance_ids: vec![snapshot_id.clone()],
            request_id: req_id,
            message: format!("已为华为云 EVS 云盘 {} 创建快照 {}", did, snapshot_id),
        })
    }

    fn list_snapshots(
        &self,
        cred: &AccountCredential,
        region: &str,
        disk_id: Option<&str>,
    ) -> Result<Vec<CloudSnapshot>, CloudError> {
        validate_cloud_region(region).map_err(CloudError::Unsupported)?;
        let project_id = self.resolve_project_id(cred, region)?;
        let (evs_url, evs_host) = self.evs_target(region);
        let path = format!("/v2/{}/cloudsnapshots/detail", project_id);
        let limit: usize = 100;
        let disk_filter = disk_id.map(str::trim).filter(|s| !s.is_empty());
        let mut snapshots = Vec::new();

        for page in 0..MAX_CLOUD_PAGES {
            let offset = page * limit;
            let mut query = BTreeMap::new();
            query.insert("limit".into(), limit.to_string());
            query.insert("offset".into(), offset.to_string());
            if let Some(did) = disk_filter {
                query.insert("volume_id".into(), did.to_string());
            }

            let (body, _) = self.call_huawei_json(
                Method::GET,
                &evs_url,
                &evs_host,
                &path,
                &query,
                None,
                cred,
                "evs:snapshots:list",
            )?;

            let batch_len = body["snapshots"]
                .as_array()
                .map(|arr| {
                    for s in arr {
                        snapshots.push(parse_huawei_snapshot(s, region));
                    }
                    arr.len()
                })
                .unwrap_or(0);

            let total_count = body["count"].as_u64().unwrap_or(0) as usize;
            if batch_len < limit || (total_count > 0 && snapshots.len() >= total_count) {
                return Ok(snapshots);
            }
        }

        Err(pagination_limit_error(
            ProviderKind::Huawei,
            "evs:snapshots:list",
        ))
    }
}

fn parse_huawei_instance(
    srv: &serde_json::Value,
    cred: &AccountCredential,
    region: &str,
    synced_at: &str,
) -> CloudInstance {
    let mut public_ip = String::new();
    let mut private_ip = String::new();

    if let Some(addr_map) = srv["addresses"].as_object() {
        for nic_addrs in addr_map.values() {
            let Some(arr) = nic_addrs.as_array() else {
                continue;
            };
            for item in arr {
                let ip = item["addr"].as_str().unwrap_or("").trim();
                if ip.is_empty() {
                    continue;
                }
                let kind = item["OS-EXT-IPS:type"]
                    .as_str()
                    .unwrap_or("fixed")
                    .trim()
                    .to_ascii_lowercase();
                if kind == "floating" && public_ip.is_empty() {
                    public_ip = ip.to_string();
                } else if kind == "fixed" && private_ip.is_empty() {
                    private_ip = ip.to_string();
                }
            }
        }
    }

    let os = srv["metadata"]["image_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            srv["metadata"]["os_type"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("linux")
        .to_string();

    let charge_type = match srv["metadata"]["charging_mode"]
        .as_str()
        .unwrap_or("")
        .trim()
    {
        "1" | "prePaid" => "PrePaid".to_string(),
        "0" | "postPaid" => "PostPaid".to_string(),
        other => other.to_string(),
    };

    let mut tags = BTreeMap::new();
    if let Some(arr) = srv["tags"].as_array() {
        for item in arr {
            if let Some(raw) = item.as_str() {
                if let Some((k, v)) = raw.split_once('=') {
                    let key = k.trim();
                    if !key.is_empty() {
                        tags.insert(key.to_string(), v.trim().to_string());
                    }
                } else if !raw.trim().is_empty() {
                    tags.insert(raw.trim().to_string(), String::new());
                }
            }
        }
    }
    if let Some(arr) = srv["server_tags"].as_array() {
        for item in arr {
            if let Some(k) = item["key"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                tags.insert(
                    k.to_string(),
                    item["value"].as_str().unwrap_or("").trim().to_string(),
                );
            }
        }
    }

    CloudInstance {
        account_id: cred.account_id.clone(),
        provider: ProviderKind::Huawei,
        account_name: cred.account_name.clone(),
        env: cred.env.clone(),
        region: region.to_string(),
        instance_id: srv["id"].as_str().unwrap_or("").trim().to_string(),
        kind: InstanceKind::Vm,
        name: srv["name"].as_str().unwrap_or("").trim().to_string(),
        public_ip,
        private_ip,
        os,
        status: srv["status"].as_str().unwrap_or("").trim().to_string(),
        instance_type: srv["flavor"]["id"]
            .as_str()
            .or_else(|| srv["flavor"]["name"].as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        zone: srv["OS-EXT-AZ:availability_zone"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        charge_type,
        expire_at: srv["metadata"]["expired_time"]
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

fn format_huawei_rule_port_range(r: &serde_json::Value) -> String {
    if let Some(mp) = r["multiport"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !mp.contains('-') && !mp.contains(',') {
            return format!("{}/{}", mp, mp);
        }
        return mp.replace('-', "/");
    }
    match (r["port_range_min"].as_i64(), r["port_range_max"].as_i64()) {
        (Some(min), Some(max)) if min > 0 && max > 0 => format!("{}/{}", min, max),
        _ => "-1/-1".to_string(),
    }
}

fn parse_huawei_security_group(sg: &serde_json::Value, fallback_id: &str) -> SecurityGroup {
    let id = sg["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_id)
        .to_string();
    let name = sg["name"].as_str().unwrap_or("").trim().to_string();
    let description = sg["description"].as_str().unwrap_or("").trim().to_string();

    let mut rules = Vec::new();
    if let Some(arr) = sg["security_group_rules"].as_array() {
        for r in arr {
            let direction = r["direction"]
                .as_str()
                .unwrap_or("ingress")
                .trim()
                .to_ascii_lowercase();
            let protocol = r["protocol"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("all")
                .to_ascii_lowercase();
            let cidr = r["remote_ip_prefix"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    r["remote_group_id"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or("")
                .trim()
                .to_string();
            let policy = match r["action"]
                .as_str()
                .unwrap_or("allow")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "allow" | "accept" => "accept".to_string(),
                other => other.to_string(),
            };
            rules.push(SecurityGroupRule {
                direction,
                protocol,
                port_range: format_huawei_rule_port_range(r),
                cidr,
                policy,
                description: r["description"].as_str().unwrap_or("").trim().to_string(),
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

fn build_huawei_sg_rule_payload(req: &IngressRuleRequest) -> Result<serde_json::Value, CloudError> {
    let sg_id = req.security_group_id.trim();
    if sg_id.is_empty() {
        return Err(CloudError::Unsupported("安全组 ID 不能为空".into()));
    }
    let proto = normalize_ingress_protocol(&req.protocol)?;
    let ports = parse_port_range_for_protocol(proto, &req.port_range)?;
    let cidr = normalize_ipv4_cidr(&req.cidr)?;

    let mut rule = serde_json::json!({
        "security_group_id": sg_id,
        "direction": "ingress",
        "ethertype": "IPv4",
        "remote_ip_prefix": cidr,
        "action": "allow",
    });

    if proto != "all" {
        rule["protocol"] = serde_json::Value::String(proto.to_string());
    }
    if proto == "tcp" || proto == "udp" {
        let multiport = match ports {
            Some((s, e)) if s == e => s.to_string(),
            Some((s, e)) => format!("{}-{}", s, e),
            None => "1-65535".to_string(),
        };
        rule["multiport"] = serde_json::Value::String(multiport);
    }
    if !req.description.trim().is_empty() {
        rule["description"] = serde_json::Value::String(req.description.trim().to_string());
    }

    Ok(serde_json::json!({ "security_group_rule": rule }))
}

fn expected_huawei_port_range(proto: &str, ports: Option<(u16, u16)>) -> String {
    if proto == "all" || proto == "icmp" {
        return "-1/-1".to_string();
    }
    match ports {
        Some((s, e)) => format!("{}/{}", s, e),
        None => "1/65535".to_string(),
    }
}

fn huawei_rule_matches(
    r: &serde_json::Value,
    expected_proto: &str,
    expected_port_range: &str,
    expected_cidr: &str,
) -> bool {
    let dir = r["direction"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if dir != "ingress" {
        return false;
    }
    let action = r["action"].as_str().unwrap_or("allow").trim();
    if !action.is_empty() && !action.eq_ignore_ascii_case("allow") {
        return false;
    }
    let rule_cidr = r["remote_ip_prefix"].as_str().unwrap_or("").trim();
    if rule_cidr != expected_cidr {
        return false;
    }
    let rule_proto = r["protocol"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("all")
        .to_ascii_lowercase();
    if rule_proto != expected_proto {
        return false;
    }
    if expected_proto == "all" || expected_proto == "icmp" {
        return true;
    }
    format_huawei_rule_port_range(r) == expected_port_range
}

fn parse_huawei_disk(v: &serde_json::Value, region: &str) -> CloudDisk {
    let attachments = v["attachments"].as_array();
    let first_att = attachments.and_then(|a| a.first());
    let instance_id = first_att
        .and_then(|att| att["server_id"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let device = first_att
        .and_then(|att| att["device"].as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let bootable = match &v["bootable"] {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    };
    let disk_type = if bootable || device.ends_with("vda") || device.ends_with("sda") {
        "system".to_string()
    } else if !instance_id.is_empty() {
        "data".to_string()
    } else {
        "evs".to_string()
    };

    CloudDisk {
        disk_id: v["id"].as_str().unwrap_or("").trim().to_string(),
        name: v["name"].as_str().unwrap_or("").trim().to_string(),
        size_gb: v["size"].as_u64().unwrap_or(0),
        category: v["volume_type"].as_str().unwrap_or("").trim().to_string(),
        disk_type,
        status: v["status"].as_str().unwrap_or("").trim().to_string(),
        instance_id,
        region: region.to_string(),
        zone: v["availability_zone"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        encrypted: v["encrypted"].as_bool().unwrap_or(false),
    }
}

fn parse_huawei_snapshot(s: &serde_json::Value, region: &str) -> CloudSnapshot {
    let progress = s["os-extended-snapshot-attributes:progress"]
        .as_str()
        .or_else(|| s["progress"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    CloudSnapshot {
        snapshot_id: s["id"].as_str().unwrap_or("").trim().to_string(),
        name: s["name"].as_str().unwrap_or("").trim().to_string(),
        disk_id: s["volume_id"].as_str().unwrap_or("").trim().to_string(),
        size_gb: s["size"].as_u64().unwrap_or(0),
        status: s["status"].as_str().unwrap_or("").trim().to_string(),
        progress,
        created_at: s["created_at"].as_str().unwrap_or("").trim().to_string(),
        region: region.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_cred(project_id: Option<&str>) -> AccountCredential {
        let extra = match project_id {
            Some(pid) => serde_json::json!({ "project_id": pid }),
            None => serde_json::json!({}),
        };
        AccountCredential {
            account_id: "acc-hw".into(),
            account_name: "hw-prod".into(),
            env: "prod".into(),
            provider: ProviderKind::Huawei,
            access_key_id: "HW_AK_TEST".into(),
            access_key_secret: "HW_SK_SECRET".into(),
            extra,
        }
    }

    fn spawn_huawei_mock<F>(handler: F) -> String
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
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nX-Request-Id: hw-req-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
    fn huawei_verify_regions_instances_and_actions_work() {
        let mock_url = spawn_huawei_mock(|req_line, req_body| {
            if req_line.starts_with("GET /v3/projects/proj-explicit") {
                (
                    200,
                    r#"{"project":{"id":"proj-explicit","name":"cn-north-4","domain_id":"dom-123","enabled":true}}"#.into(),
                )
            } else if req_line.starts_with("GET /v3/projects") {
                (
                    200,
                    r#"{"projects":[{"id":"proj-bj4","name":"cn-north-4","domain_id":"dom-123","enabled":true},{"id":"proj-sh1","name":"cn-east-3","domain_id":"dom-123","enabled":true},{"id":"proj-mos","name":"MOS","domain_id":"dom-123","enabled":true}]}"#.into(),
                )
            } else if req_line.starts_with("GET /v1/proj-bj4/cloudservers/detail") {
                (
                    200,
                    r#"{"count":1,"servers":[{"id":"srv-1","name":"hw-web-1","status":"ACTIVE","flavor":{"id":"s6.large.2"},"OS-EXT-AZ:availability_zone":"cn-north-4a","metadata":{"image_name":"Ubuntu 22.04","charging_mode":"1"},"addresses":{"vpc-1":[{"addr":"192.168.0.10","OS-EXT-IPS:type":"fixed"},{"addr":"121.36.1.2","OS-EXT-IPS:type":"floating"}]},"tags":["env=prod"]}]}"#.into(),
                )
            } else if req_line.starts_with("POST /v1/proj-explicit/cloudservers/action") {
                assert!(req_body.contains("os-stop"));
                (200, r#"{"job_id":"job-hw-stop-1"}"#.into())
            } else {
                (
                    401,
                    r#"{"error_code":"APIGW.0301","error_msg":"Incorrect IAM authentication information"}"#.into(),
                )
            }
        });

        let driver = HuaweiDriver::with_endpoints(
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url),
        );

        // 1. 不填 extra.project_id 时自动通过 /v3/projects 校验并按区域解析 project_id
        let cred_auto = test_cred(None);
        let id_auto = driver.verify(&cred_auto).unwrap();
        assert_eq!(id_auto.account_id, "dom-123");

        let regions = driver.list_regions(&cred_auto).unwrap();
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].id, "cn-north-4");
        assert_eq!(regions[1].id, "cn-east-3");

        let insts = driver.list_instances(&cred_auto, "cn-north-4").unwrap();
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].instance_id, "srv-1");
        assert_eq!(insts[0].public_ip, "121.36.1.2");
        assert_eq!(insts[0].private_ip, "192.168.0.10");
        assert_eq!(insts[0].charge_type, "PrePaid");
        assert_eq!(insts[0].tags.get("env").map(String::as_str), Some("prod"));

        // 2. 显式传入 extra.project_id 时直接使用该 project_id
        let cred_explicit = test_cred(Some("proj-explicit"));
        let id_explicit = driver.verify(&cred_explicit).unwrap();
        assert_eq!(id_explicit.account_id, "dom-123");
        assert!(id_explicit.display_name.contains("proj-explicit"));

        let op = driver
            .instance_action(
                &cred_explicit,
                "cn-north-4",
                InstanceKind::Vm,
                &["srv-1".into()],
                InstanceAction::Stop,
            )
            .unwrap();
        assert_eq!(op.request_id, "job-hw-stop-1");
    }

    #[test]
    fn huawei_security_groups_disks_snapshots_and_errors_work() {
        let mock_url = spawn_huawei_mock(|req_line, req_body| {
            if req_line.starts_with("GET /v1/proj-1/cloudservers/srv-1") {
                (
                    200,
                    r#"{"server":{"id":"srv-1","security_groups":[{"id":"sg-hw-1","name":"default"}]}}"#.into(),
                )
            } else if req_line.starts_with("GET /v3/proj-1/vpc/security-groups/sg-hw-1") {
                (
                    200,
                    r#"{"security_group":{"id":"sg-hw-1","name":"sg-default","description":"desc","security_group_rules":[{"id":"rule-1","direction":"ingress","protocol":"tcp","multiport":"22","remote_ip_prefix":"203.0.113.5/32","action":"allow","description":"ssh"}]}}"#.into(),
                )
            } else if req_line.starts_with("POST /v3/proj-1/vpc/security-group-rules") {
                assert!(req_body.contains("\"multiport\":\"22\""));
                assert!(req_body.contains("\"remote_ip_prefix\":\"203.0.113.5/32\""));
                (
                    201,
                    r#"{"security_group_rule":{"id":"rule-new-1"},"request_id":"hw-sg-auth-1"}"#
                        .into(),
                )
            } else if req_line.starts_with("GET /v3/proj-1/vpc/security-group-rules") {
                (
                    200,
                    r#"{"security_group_rules":[{"id":"rule-1","direction":"ingress","protocol":"tcp","multiport":"22","remote_ip_prefix":"203.0.113.5/32","action":"allow"}]}"#.into(),
                )
            } else if req_line.starts_with("DELETE /v3/proj-1/vpc/security-group-rules/rule-1") {
                (204, String::new())
            } else if req_line.starts_with("GET /v2/proj-1/cloudvolumes/detail") {
                (
                    200,
                    r#"{"count":1,"volumes":[{"id":"vol-hw-1","name":"sys-disk","size":40,"volume_type":"GPSSD","status":"in-use","bootable":"true","encrypted":true,"availability_zone":"cn-north-4a","attachments":[{"server_id":"srv-1","device":"/dev/vda"}]}]}"#.into(),
                )
            } else if req_line.starts_with("POST /v2/proj-1/cloudsnapshots") {
                assert!(req_body.contains("\"volume_id\":\"vol-hw-1\""));
                assert!(req_body.contains("\"force\":true"));
                (200, r#"{"snapshot":{"id":"snap-hw-1"}}"#.into())
            } else if req_line.starts_with("GET /v2/proj-1/cloudsnapshots/detail") {
                (
                    200,
                    r#"{"count":1,"snapshots":[{"id":"snap-hw-1","name":"daily","volume_id":"vol-hw-1","size":40,"status":"available","os-extended-snapshot-attributes:progress":"100%","created_at":"2026-12-04T12:00:00Z"}]}"#.into(),
                )
            } else {
                (
                    403,
                    r#"{"error_code":"ECS.0002","error_msg":"Forbidden"}"#.into(),
                )
            }
        });

        let driver = HuaweiDriver::with_endpoints(
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url.clone()),
            Some(mock_url),
        );
        let cred = test_cred(Some("proj-1"));

        let sgs = driver
            .list_security_groups(&cred, "cn-north-4", "srv-1")
            .unwrap();
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].rules[0].port_range, "22/22");

        let req = IngressRuleRequest {
            security_group_id: "sg-hw-1".into(),
            protocol: "tcp".into(),
            port_range: "22".into(),
            cidr: "203.0.113.5".into(),
            description: "ssh".into(),
            ttl_minutes: Some(30),
            instance_id: String::new(),
            remote_rule_id: None,
        };
        assert_eq!(
            driver
                .authorize_ingress(&cred, "cn-north-4", &req)
                .unwrap()
                .request_id,
            "hw-sg-auth-1"
        );
        assert_eq!(
            driver
                .revoke_ingress(&cred, "cn-north-4", &req)
                .unwrap()
                .request_id,
            "hw-req-1"
        );

        let disks = driver.list_disks(&cred, "cn-north-4", "srv-1").unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].disk_type, "system");
        assert!(disks[0].encrypted);

        let snap_op = driver
            .create_snapshot(&cred, "cn-north-4", "vol-hw-1", "daily")
            .unwrap();
        assert_eq!(snap_op.instance_ids, vec!["snap-hw-1"]);

        let snaps = driver
            .list_snapshots(&cred, "cn-north-4", Some("vol-hw-1"))
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].progress, "100%");
    }

    #[test]
    fn huawei_maps_auth_permission_throttled_and_redacts_secrets() {
        let auth_url = spawn_huawei_mock(|_, _| {
            (
                401,
                r#"{"error_code":"APIGW.0301","error_msg":"Invalid AK HW_AK_TEST secret HW_SK_SECRET"}"#.into(),
            )
        });
        let perm_url = spawn_huawei_mock(|_, _| {
            (
                403,
                r#"{"error_code":"ECS.0002","error_msg":"Policy forbidden"}"#.into(),
            )
        });
        let throttle_url = spawn_huawei_mock(|_, _| {
            (
                429,
                r#"{"error_code":"APIGW.0308","error_msg":"TooManyRequests"}"#.into(),
            )
        });

        let cred = test_cred(Some("proj-1"));
        let d_auth = HuaweiDriver::with_endpoints(Some(auth_url), None, None, None);
        let err_auth = d_auth.verify(&cred).unwrap_err();
        assert!(matches!(err_auth, CloudError::Auth(_)));
        assert!(!err_auth.to_string().contains("HW_SK_SECRET"));

        let d_perm = HuaweiDriver::with_endpoints(None, Some(perm_url), None, None);
        let err_perm = d_perm.list_instances(&cred, "cn-north-4").unwrap_err();
        assert!(matches!(err_perm, CloudError::Permission { .. }));

        let d_throttle = HuaweiDriver::with_endpoints(None, Some(throttle_url), None, None);
        let err_throttle = d_throttle.list_instances(&cred, "cn-north-4").unwrap_err();
        assert!(err_throttle.is_throttled());
    }
}
