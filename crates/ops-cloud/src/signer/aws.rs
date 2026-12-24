//! AWS SigV4 签名与 EC2/STS XML 响应解析实现。

use super::{canonical_query_string, header_value, hex_encode, hex_sha256, hmac_sha256};
use crate::model::{
    AccountIdentity, CloudDisk, CloudError, CloudInstance, CloudSnapshot, InstanceKind,
    ProviderKind, Region, SecurityGroup, SecurityGroupRule,
};
use reqwest::header::{HeaderMap, HeaderName};
use std::collections::BTreeMap;
use std::fmt;

/// AWS SigV4 已签名请求结果（Debug 输出已脱敏）。
#[derive(Clone)]
pub struct AwsSignedRequest {
    pub url: String,
    pub authorization: String,
    pub canonical_request: String,
    pub string_to_sign: String,
    pub signature: String,
    pub headers: HeaderMap,
}

impl fmt::Debug for AwsSignedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsSignedRequest")
            .field("url", &crate::http::redact_secrets(&self.url, &[]))
            .field("authorization", &"[REDACTED]")
            .field("signature", &"[REDACTED]")
            .field("header_count", &self.headers.len())
            .finish()
    }
}

/// 生成 AWS SigV4 GET 请求签名（空载荷 SHA-256 固定值）。
#[allow(clippy::too_many_arguments)]
pub fn sign_aws_v4_get(
    base_url: &str,
    host: &str,
    signing_region: &str,
    service: &str,
    access_key_id: &str,
    access_key_secret: &str,
    query_params: &BTreeMap<String, String>,
    amz_date: &str,
    date_stamp: &str,
) -> Result<AwsSignedRequest, CloudError> {
    let clean_host = host.trim().to_ascii_lowercase();
    let clean_ak = access_key_id.trim();
    let clean_sk = access_key_secret.trim();
    let clean_region = signing_region.trim();
    let clean_service = service.trim();
    let clean_date = amz_date.trim();
    let clean_stamp = date_stamp.trim();
    let canonical_querystring = canonical_query_string(query_params);

    let method = "GET";
    let canonical_uri = "/";
    let canonical_headers = format!("host:{}\nx-amz-date:{}\n", clean_host, clean_date);
    let signed_headers = "host;x-amz-date";
    let payload_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method,
        canonical_uri,
        canonical_querystring,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let algorithm = "AWS4-HMAC-SHA256";
    let credential_scope = format!(
        "{}/{}/{}/aws4_request",
        clean_stamp, clean_region, clean_service
    );
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        algorithm,
        clean_date,
        credential_scope,
        hex_sha256(canonical_request.as_bytes())
    );

    let k_date = hmac_sha256(
        format!("AWS4{}", clean_sk).as_bytes(),
        clean_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, clean_region.as_bytes());
    let k_service = hmac_sha256(&k_region, clean_service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "{} Credential={}/{}, SignedHeaders={}, Signature={}",
        algorithm, clean_ak, credential_scope, signed_headers, signature
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("host"),
        header_value("host", &clean_host)?,
    );
    headers.insert(
        HeaderName::from_static("x-amz-date"),
        header_value("x-amz-date", clean_date)?,
    );
    headers.insert(
        HeaderName::from_static("authorization"),
        header_value("authorization", &authorization)?,
    );

    let clean_base = base_url.trim_end_matches('/');
    let url = if canonical_querystring.is_empty() {
        clean_base.to_string()
    } else {
        format!("{}/?{}", clean_base, canonical_querystring)
    };

    Ok(AwsSignedRequest {
        url,
        authorization,
        canonical_request,
        string_to_sign,
        signature,
        headers,
    })
}

/// 使用当前系统 UTC 时间生成 AWS SigV4 GET 签名请求。
pub fn build_aws_v4_get(
    base_url: &str,
    host: &str,
    signing_region: &str,
    service: &str,
    access_key_id: &str,
    access_key_secret: &str,
    query_params: &BTreeMap<String, String>,
) -> Result<AwsSignedRequest, CloudError> {
    let now = chrono::Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    sign_aws_v4_get(
        base_url,
        host,
        signing_region,
        service,
        access_key_id,
        access_key_secret,
        query_params,
        &amz_date,
        &date_stamp,
    )
}

/// 反转义常见 XML 字符与数字实体（`&amp;`、`&lt;`、`&gt;`、`&quot;`、`&apos;`、`&#...;`）。
pub fn xml_unescape(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        if let Some(stripped) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = stripped;
        } else if let Some(stripped) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = stripped;
        } else if let Some(stripped) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = stripped;
        } else if let Some(stripped) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = stripped;
        } else if let Some(stripped) = after.strip_prefix("&apos;") {
            out.push('\'');
            rest = stripped;
        } else if let Some(semi) = after
            .get(1..)
            .and_then(|s| s.find(';'))
            .filter(|&n| n <= 10)
        {
            let entity = &after[1..1 + semi];
            if let Some(ch) = entity
                .strip_prefix('#')
                .and_then(|num| {
                    if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u32>().ok()
                    }
                })
                .and_then(char::from_u32)
            {
                out.push(ch);
                rest = &after[2 + semi..];
                continue;
            }
            out.push('&');
            rest = &after[1..];
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

/// 提取 XML 中首个 `<tag>...</tag>` 的内部文本片段。
pub fn xml_extract_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let rest = &xml[start..];
    let end = rest.find(&close)?;
    Some(&rest[..end])
}

/// 抽取 XML 容器中直接子级 `<tag>...</tag>` 块，正确追踪任意层数的同名嵌套标签。
pub fn xml_direct_tag_blocks<'a>(container: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let mut blocks = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = container[cursor..].find(&open) {
        let start = cursor + rel_start + open.len();
        let mut depth = 1usize;
        let mut pos = start;
        while pos < container.len() && depth > 0 {
            let next_open = container[pos..].find(&open);
            let next_close = container[pos..].find(&close);
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    pos += o + open.len();
                }
                (_, Some(c)) => {
                    depth -= 1;
                    let close_start = pos + c;
                    pos = close_start + close.len();
                    if depth == 0 {
                        blocks.push(&container[start..close_start]);
                    }
                }
                _ => return blocks,
            }
        }
        cursor = pos;
    }
    blocks
}

/// 抽取 XML 容器中直接子级 `<item>...</item>` 块，正确追踪任意层数的嵌套 `<item>` 标签。
pub fn xml_direct_items(container: &str) -> Vec<&str> {
    xml_direct_tag_blocks(container, "item")
}

/// 抽取 XML 容器中直接子级 `<member>...</member>` 块（用于 CloudWatch `Datapoints` 等查询 API）。
pub fn xml_direct_members(container: &str) -> Vec<&str> {
    xml_direct_tag_blocks(container, "member")
}

/// 解析 AWS EC2 `DescribeInstances` XML 响应，返回实例列表与 `nextToken`。
pub fn parse_aws_instances_xml(
    body_text: &str,
    region: &str,
    account_id: &str,
    account_name: &str,
    env: &str,
    synced_at: &str,
) -> (Vec<CloudInstance>, Option<String>) {
    let mut instances = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_open) = body_text[cursor..].find("<instancesSet>") {
        let set_start = cursor + rel_open + "<instancesSet>".len();
        let Some(rel_close) = body_text[set_start..].find("</instancesSet>") else {
            break;
        };
        let set_body = &body_text[set_start..set_start + rel_close];
        cursor = set_start + rel_close + "</instancesSet>".len();

        for block in xml_direct_items(set_body) {
            let instance_id = xml_extract_tag(block, "instanceId")
                .unwrap_or("")
                .trim()
                .to_string();
            if instance_id.is_empty() {
                continue;
            }
            let private_ip = xml_extract_tag(block, "privateIpAddress")
                .unwrap_or("")
                .trim()
                .to_string();
            let public_ip = xml_extract_tag(block, "ipAddress")
                .unwrap_or("")
                .trim()
                .to_string();
            let status = xml_extract_tag(block, "instanceState")
                .and_then(|s| xml_extract_tag(s, "name"))
                .unwrap_or("unknown")
                .trim()
                .to_string();
            let instance_type = xml_extract_tag(block, "instanceType")
                .unwrap_or("")
                .trim()
                .to_string();
            let os = xml_extract_tag(block, "platform")
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    xml_extract_tag(block, "platformDetails")
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                })
                .unwrap_or("linux")
                .to_string();
            let zone = xml_extract_tag(block, "placement")
                .and_then(|p| xml_extract_tag(p, "availabilityZone"))
                .unwrap_or("")
                .trim()
                .to_string();
            let charge_type = xml_extract_tag(block, "instanceLifecycle")
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or("on-demand")
                .to_string();

            let mut tags = BTreeMap::new();
            let mut name = String::new();
            if let Some(tag_set) = xml_extract_tag(block, "tagSet") {
                for tag_item in xml_direct_items(tag_set) {
                    if let Some(key) =
                        xml_extract_tag(tag_item, "key").map(|k| xml_unescape(k.trim()))
                    {
                        let val = xml_extract_tag(tag_item, "value")
                            .map(|v| xml_unescape(v.trim()))
                            .unwrap_or_default();
                        if key == "Name" {
                            name = val.clone();
                        }
                        if !key.is_empty() {
                            tags.insert(key, val);
                        }
                    }
                }
            }

            instances.push(CloudInstance {
                account_id: account_id.to_string(),
                provider: ProviderKind::Aws,
                account_name: account_name.to_string(),
                env: env.to_string(),
                region: region.to_string(),
                instance_id,
                kind: InstanceKind::Vm,
                name,
                public_ip,
                private_ip,
                os,
                status,
                instance_type,
                zone,
                charge_type,
                expire_at: String::new(),
                tags,
                gone: false,
                synced_at: synced_at.to_string(),
                linked_host_id: None,
            });
        }
    }

    let next_token = xml_extract_tag(body_text, "nextToken")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (instances, next_token)
}

/// 解析 AWS EC2 `DescribeRegions` XML 响应。
pub fn parse_aws_regions_xml(body_text: &str) -> Vec<Region> {
    let Some(region_info) = xml_extract_tag(body_text, "regionInfo") else {
        return Vec::new();
    };
    let mut regions = Vec::new();
    for item in xml_direct_items(region_info) {
        let Some(id) = xml_extract_tag(item, "regionName")
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        regions.push(Region::new(id, id));
    }
    regions
}

/// 解析 AWS STS `GetCallerIdentity` 响应（兼容 XML 或 JSON）。
pub fn parse_aws_sts_identity(body_text: &str) -> Option<AccountIdentity> {
    let trimmed = body_text.trim();
    if trimmed.starts_with('{') {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let account = json["Account"].as_str().unwrap_or("").trim();
            if !account.is_empty() {
                let arn = json["Arn"].as_str().unwrap_or(account).trim();
                return Some(AccountIdentity {
                    account_id: account.to_string(),
                    display_name: arn.to_string(),
                });
            }
        }
    }
    let account = xml_extract_tag(body_text, "Account")?.trim();
    if account.is_empty() {
        return None;
    }
    let display_name = xml_extract_tag(body_text, "Arn")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(account)
        .to_string();
    Some(AccountIdentity {
        account_id: account.to_string(),
        display_name,
    })
}

/// 解析 AWS EC2/STS 响应中的 `RequestId` / `requestId` / `RequestID`。
pub fn parse_aws_request_id(body_text: &str) -> Option<String> {
    for tag in ["requestId", "RequestId", "RequestID"] {
        if let Some(id) = xml_extract_tag(body_text, tag)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

/// 从 XML 块中提取指定标签之前的头部切片（防止误读嵌套子列表中的同名标签）。
fn xml_header_before<'a>(xml: &'a str, markers: &[&str]) -> &'a str {
    let end = markers
        .iter()
        .filter_map(|m| xml.find(m))
        .min()
        .unwrap_or(xml.len());
    &xml[..end]
}

fn extract_name_tag(block: &str) -> String {
    if let Some(tag_set) = xml_extract_tag(block, "tagSet") {
        for tag_item in xml_direct_items(tag_set) {
            if xml_extract_tag(tag_item, "key").map(str::trim) == Some("Name") {
                return xml_extract_tag(tag_item, "value")
                    .map(|v| xml_unescape(v.trim()))
                    .unwrap_or_default();
            }
        }
    }
    String::new()
}

/// 从 AWS EC2 `DescribeInstances` XML 响应中提取实例关联的安全组 ID 列表（去重保序）。
pub fn parse_aws_instance_sg_ids_xml(body_text: &str) -> Vec<String> {
    let mut sg_ids = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_open) = body_text[cursor..].find("<instancesSet>") {
        let set_start = cursor + rel_open + "<instancesSet>".len();
        let Some(rel_close) = body_text[set_start..].find("</instancesSet>") else {
            break;
        };
        let set_body = &body_text[set_start..set_start + rel_close];
        cursor = set_start + rel_close + "</instancesSet>".len();

        for block in xml_direct_items(set_body) {
            if let Some(group_set) = xml_extract_tag(block, "groupSet") {
                for group_item in xml_direct_items(group_set) {
                    if let Some(gid) = xml_extract_tag(group_item, "groupId")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if !sg_ids.iter().any(|existing| existing == gid) {
                            sg_ids.push(gid.to_string());
                        }
                    }
                }
            }
        }
    }
    sg_ids
}

fn parse_aws_ip_permissions(container: &str, direction: &str, out: &mut Vec<SecurityGroupRule>) {
    for perm in xml_direct_items(container) {
        let perm_header = xml_header_before(perm, &["<ipRanges>", "<ipv6Ranges>", "<groups>"]);
        let raw_proto = xml_extract_tag(perm_header, "ipProtocol")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let protocol = if raw_proto == "-1" {
            "all".to_string()
        } else {
            raw_proto
        };

        let from_port = xml_extract_tag(perm_header, "fromPort").map(str::trim);
        let to_port = xml_extract_tag(perm_header, "toPort").map(str::trim);
        let port_range = match (from_port, to_port) {
            (Some(f), Some(t)) if !f.is_empty() && !t.is_empty() => format!("{}/{}", f, t),
            (Some(f), None) if !f.is_empty() => format!("{}/{}", f, f),
            _ => "-1/-1".to_string(),
        };

        let mut emitted = false;
        if let Some(ip_ranges) = xml_extract_tag(perm, "ipRanges") {
            for r in xml_direct_items(ip_ranges) {
                let cidr = xml_extract_tag(r, "cidrIp")
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let desc = xml_extract_tag(r, "description")
                    .map(|v| xml_unescape(v.trim()))
                    .unwrap_or_default();
                out.push(SecurityGroupRule {
                    direction: direction.to_string(),
                    protocol: protocol.clone(),
                    port_range: port_range.clone(),
                    cidr,
                    policy: "accept".to_string(),
                    description: desc,
                });
                emitted = true;
            }
        }
        if let Some(ipv6_ranges) = xml_extract_tag(perm, "ipv6Ranges") {
            for r in xml_direct_items(ipv6_ranges) {
                let cidr = xml_extract_tag(r, "cidrIpv6")
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let desc = xml_extract_tag(r, "description")
                    .map(|v| xml_unescape(v.trim()))
                    .unwrap_or_default();
                out.push(SecurityGroupRule {
                    direction: direction.to_string(),
                    protocol: protocol.clone(),
                    port_range: port_range.clone(),
                    cidr,
                    policy: "accept".to_string(),
                    description: desc,
                });
                emitted = true;
            }
        }
        if let Some(groups) = xml_extract_tag(perm, "groups") {
            for g in xml_direct_items(groups) {
                let gid = xml_extract_tag(g, "groupId").unwrap_or("").trim();
                let desc = xml_extract_tag(g, "description")
                    .map(|v| xml_unescape(v.trim()))
                    .unwrap_or_default();
                if !gid.is_empty() {
                    out.push(SecurityGroupRule {
                        direction: direction.to_string(),
                        protocol: protocol.clone(),
                        port_range: port_range.clone(),
                        cidr: gid.to_string(),
                        policy: "accept".to_string(),
                        description: desc,
                    });
                    emitted = true;
                }
            }
        }
        if !emitted {
            out.push(SecurityGroupRule {
                direction: direction.to_string(),
                protocol,
                port_range,
                cidr: String::new(),
                policy: "accept".to_string(),
                description: String::new(),
            });
        }
    }
}

/// 解析 AWS EC2 `DescribeSecurityGroups` XML 响应。
pub fn parse_aws_security_groups_xml(body_text: &str) -> Vec<SecurityGroup> {
    let Some(sg_info) = xml_extract_tag(body_text, "securityGroupInfo") else {
        return Vec::new();
    };
    let mut groups = Vec::new();
    for item in xml_direct_items(sg_info) {
        let header = xml_header_before(
            item,
            &["<ipPermissions>", "<ipPermissionsEgress>", "<tagSet>"],
        );
        let id = xml_extract_tag(header, "groupId")
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            continue;
        }
        let name = xml_extract_tag(header, "groupName")
            .map(|v| xml_unescape(v.trim()))
            .unwrap_or_default();
        let description = xml_extract_tag(header, "groupDescription")
            .map(|v| xml_unescape(v.trim()))
            .unwrap_or_default();
        let mut rules = Vec::new();
        if let Some(ingress) = xml_extract_tag(item, "ipPermissions") {
            parse_aws_ip_permissions(ingress, "ingress", &mut rules);
        }
        if let Some(egress) = xml_extract_tag(item, "ipPermissionsEgress") {
            parse_aws_ip_permissions(egress, "egress", &mut rules);
        }
        groups.push(SecurityGroup {
            id,
            name,
            description,
            rules,
        });
    }
    groups
}

/// 解析 AWS EC2 `DescribeVolumes` XML 响应，返回云盘列表与 `nextToken`。
pub fn parse_aws_volumes_xml(body_text: &str, region: &str) -> (Vec<CloudDisk>, Option<String>) {
    let mut disks = Vec::new();
    if let Some(vol_set) = xml_extract_tag(body_text, "volumeSet") {
        for item in xml_direct_items(vol_set) {
            let header = xml_header_before(item, &["<attachmentSet>", "<tagSet>"]);
            let disk_id = xml_extract_tag(header, "volumeId")
                .unwrap_or("")
                .trim()
                .to_string();
            if disk_id.is_empty() {
                continue;
            }
            let size_gb = xml_extract_tag(header, "size")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let category = xml_extract_tag(header, "volumeType")
                .unwrap_or("")
                .trim()
                .to_string();
            let status = xml_extract_tag(header, "status")
                .unwrap_or("")
                .trim()
                .to_string();
            let zone = xml_extract_tag(header, "availabilityZone")
                .unwrap_or("")
                .trim()
                .to_string();
            let encrypted = xml_extract_tag(header, "encrypted")
                .map(|s| s.trim().eq_ignore_ascii_case("true"))
                .unwrap_or(false);

            let (instance_id, device) = xml_extract_tag(item, "attachmentSet")
                .and_then(|att_set| xml_direct_items(att_set).into_iter().next())
                .map(|att| {
                    (
                        xml_extract_tag(att, "instanceId")
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        xml_extract_tag(att, "device")
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase(),
                    )
                })
                .unwrap_or_default();

            let disk_type =
                if device.ends_with("sda1") || device.ends_with("xvda") || device == "/dev/nvme0n1"
                {
                    "system".to_string()
                } else if !instance_id.is_empty() {
                    "data".to_string()
                } else {
                    "ebs".to_string()
                };

            let name = extract_name_tag(item);

            disks.push(CloudDisk {
                disk_id,
                name,
                size_gb,
                category,
                disk_type,
                status,
                instance_id,
                region: region.to_string(),
                zone,
                encrypted,
            });
        }
    }
    let next_token = xml_extract_tag(body_text, "nextToken")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (disks, next_token)
}

/// 解析 AWS EC2 `CreateSnapshot` XML 响应中的 `snapshotId`。
pub fn parse_aws_create_snapshot_id_xml(body_text: &str) -> Option<String> {
    xml_extract_tag(body_text, "snapshotId")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 解析 AWS EC2 `DescribeSnapshots` XML 响应，返回快照列表与 `nextToken`。
pub fn parse_aws_snapshots_xml(
    body_text: &str,
    region: &str,
) -> (Vec<CloudSnapshot>, Option<String>) {
    let mut snapshots = Vec::new();
    if let Some(snap_set) = xml_extract_tag(body_text, "snapshotSet") {
        for item in xml_direct_items(snap_set) {
            let header = xml_header_before(item, &["<tagSet>"]);
            let snapshot_id = xml_extract_tag(header, "snapshotId")
                .unwrap_or("")
                .trim()
                .to_string();
            if snapshot_id.is_empty() {
                continue;
            }
            let disk_id = xml_extract_tag(header, "volumeId")
                .unwrap_or("")
                .trim()
                .to_string();
            let size_gb = xml_extract_tag(header, "volumeSize")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let status = xml_extract_tag(header, "status")
                .unwrap_or("")
                .trim()
                .to_string();
            let progress = xml_extract_tag(header, "progress")
                .unwrap_or("")
                .trim()
                .to_string();
            let created_at = xml_extract_tag(header, "startTime")
                .unwrap_or("")
                .trim()
                .to_string();
            let tag_name = extract_name_tag(item);
            let name = if !tag_name.is_empty() {
                tag_name
            } else {
                xml_extract_tag(header, "description")
                    .map(|v| xml_unescape(v.trim()))
                    .unwrap_or_default()
            };

            snapshots.push(CloudSnapshot {
                snapshot_id,
                name,
                disk_id,
                size_gb,
                status,
                progress,
                created_at,
                region: region.to_string(),
            });
        }
    }
    let next_token = xml_extract_tag(body_text, "nextToken")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (snapshots, next_token)
}

/// AWS CloudWatch `GetMetricStatistics` 单个统计时间点。
#[derive(Debug, Clone, PartialEq)]
pub struct CloudWatchDatapoint {
    pub timestamp: String,
    pub average: Option<f64>,
    pub maximum: Option<f64>,
    pub sum: Option<f64>,
    pub unit: String,
}

fn parse_xml_f64(xml: &str, tag: &str) -> Option<f64> {
    xml_extract_tag(xml, tag)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// 解析 AWS CloudWatch `GetMetricStatistics` XML 响应中的 `<Datapoints>` 列表（按时间升序排列）。
pub fn parse_aws_cloudwatch_datapoints_xml(body_text: &str) -> Vec<CloudWatchDatapoint> {
    let Some(dp_container) = xml_extract_tag(body_text, "Datapoints") else {
        return Vec::new();
    };
    let mut points = Vec::new();
    for member in xml_direct_members(dp_container) {
        let timestamp = xml_extract_tag(member, "Timestamp")
            .unwrap_or("")
            .trim()
            .to_string();
        let average = parse_xml_f64(member, "Average");
        let maximum = parse_xml_f64(member, "Maximum");
        let sum = parse_xml_f64(member, "Sum");
        let unit = xml_extract_tag(member, "Unit")
            .unwrap_or("")
            .trim()
            .to_string();
        if average.is_none() && maximum.is_none() && sum.is_none() {
            continue;
        }
        points.push(CloudWatchDatapoint {
            timestamp,
            average,
            maximum,
            sum,
            unit,
        });
    }
    points.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    points
}

/// 解析 AWS EC2 / STS 错误响应体，返回 `(code, message, request_id)`。
pub fn parse_aws_error(body_text: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = body_text.trim();
    if trimmed.starts_with('{') {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let code = json["Error"]["Code"]
                .as_str()
                .or_else(|| json["code"].as_str())
                .or_else(|| json["__type"].as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let message = json["Error"]["Message"]
                .as_str()
                .or_else(|| json["message"].as_str())
                .or_else(|| json["Message"].as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !code.is_empty() || !message.is_empty() {
                let req_id = json["RequestId"]
                    .as_str()
                    .or_else(|| json["requestId"].as_str())
                    .map(|s| s.to_string());
                return Some((code, message, req_id));
            }
        }
    }
    let error_block = xml_extract_tag(body_text, "Error").unwrap_or(body_text);
    let code = xml_extract_tag(error_block, "Code")
        .map(|v| xml_unescape(v.trim()))
        .unwrap_or_default();
    let message = xml_extract_tag(error_block, "Message")
        .map(|v| xml_unescape(v.trim()))
        .unwrap_or_default();
    if code.is_empty() && message.is_empty() {
        return None;
    }
    Some((code, message, parse_aws_request_id(body_text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aws_instances_xml_with_nested_items_and_tags() {
        let xml = r#"
        <DescribeInstancesResponse>
          <reservationSet><item>
            <instancesSet>
              <item>
                <instanceId>i-abc123</instanceId>
                <instanceState><code>16</code><name>running</name></instanceState>
                <instanceType>t3.small</instanceType>
                <placement><availabilityZone>us-east-1a</availabilityZone></placement>
                <privateIpAddress>10.0.1.5</privateIpAddress>
                <ipAddress>54.1.2.3</ipAddress>
                <groupSet><item><groupId>sg-1</groupId><groupName>default</groupName></item></groupSet>
                <tagSet>
                  <item><key>Env</key><value>prod</value></item>
                  <item><key>Name</key><value>api-node-1</value></item>
                </tagSet>
              </item>
            </instancesSet>
          </item></reservationSet>
          <nextToken>tok-2</nextToken>
        </DescribeInstancesResponse>"#;

        let (insts, next) =
            parse_aws_instances_xml(xml, "us-east-1", "acc-1", "aws-prod", "prod", "2026-01-01");
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].instance_id, "i-abc123");
        assert_eq!(insts[0].name, "api-node-1");
        assert_eq!(insts[0].status, "running");
        assert_eq!(insts[0].public_ip, "54.1.2.3");
        assert_eq!(insts[0].private_ip, "10.0.1.5");
        assert_eq!(insts[0].zone, "us-east-1a");
        assert_eq!(insts[0].tags.get("Env").map(String::as_str), Some("prod"));
        assert_eq!(next.as_deref(), Some("tok-2"));
    }

    #[test]
    fn aws_sigv4_matches_deterministic_vector() {
        // 对照 AWS SigV4 官方规范参数（GetCallerIdentity-like GET 请求）验证完整签名流程
        let mut params = BTreeMap::new();
        params.insert("Action".to_string(), "DescribeInstances".to_string());
        params.insert("Version".to_string(), "2016-11-15".to_string());

        let signed = sign_aws_v4_get(
            "https://ec2.us-east-1.amazonaws.com",
            "ec2.us-east-1.amazonaws.com",
            "us-east-1",
            "ec2",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            &params,
            "20260101T000000Z",
            "20260101",
        )
        .unwrap();
        assert_eq!(
            xml_unescape("a &amp; b &lt;tag&gt; &quot;q&quot; &apos;s&apos;"),
            "a & b <tag> \"q\" 's'"
        );

        assert!(signed.canonical_request.starts_with(
            "GET\n/\nAction=DescribeInstances&Version=2016-11-15\nhost:ec2.us-east-1.amazonaws.com\nx-amz-date:20260101T000000Z\n\nhost;x-amz-date\n"
        ));
        assert!(signed
            .authorization
            .starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260101/us-east-1/ec2/aws4_request, SignedHeaders=host;x-amz-date, Signature="));
        assert_eq!(signed.signature.len(), 64);

        // 独立重新计算一次以验证签名链
        let k_date = hmac_sha256(b"AWS4wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", b"20260101");
        let k_region = hmac_sha256(&k_date, b"us-east-1");
        let k_service = hmac_sha256(&k_region, b"ec2");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let expected = hex_encode(&hmac_sha256(&k_signing, signed.string_to_sign.as_bytes()));
        assert_eq!(signed.signature, expected);
    }

    #[test]
    fn parses_aws_regions_sts_and_error_xml() {
        let regions_xml = r#"
        <DescribeRegionsResponse>
            <requestId>req-reg-1</requestId>
            <regionInfo>
                <item><regionName>us-east-1</regionName><regionEndpoint>ec2.us-east-1.amazonaws.com</regionEndpoint></item>
                <item><regionName>ap-southeast-1</regionName><regionEndpoint>ec2.ap-southeast-1.amazonaws.com</regionEndpoint></item>
            </regionInfo>
        </DescribeRegionsResponse>"#;
        let regions = parse_aws_regions_xml(regions_xml);
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].id, "us-east-1");

        let sts_xml = r#"
        <GetCallerIdentityResponse>
            <GetCallerIdentityResult>
                <Arn>arn:aws:iam::123456789012:user/ops</Arn>
                <UserId>AIDACKCEVSQ6C2EXAMPLE</UserId>
                <Account>123456789012</Account>
            </GetCallerIdentityResult>
            <ResponseMetadata><RequestId>req-sts-1</RequestId></ResponseMetadata>
        </GetCallerIdentityResponse>"#;
        let identity = parse_aws_sts_identity(sts_xml).unwrap();
        assert_eq!(identity.account_id, "123456789012");
        assert_eq!(identity.display_name, "arn:aws:iam::123456789012:user/ops");

        let err_xml = r#"
        <Response>
            <Errors><Error><Code>UnauthorizedOperation</Code><Message>You are not authorized</Message></Error></Errors>
            <RequestID>req-err-99</RequestID>
        </Response>"#;
        let (code, msg, req_id) = parse_aws_error(err_xml).unwrap();
        assert_eq!(code, "UnauthorizedOperation");
        assert_eq!(msg, "You are not authorized");
        assert_eq!(req_id.as_deref(), Some("req-err-99"));
    }

    #[test]
    fn parses_aws_security_groups_volumes_and_snapshots_xml() {
        let sg_xml = r#"
        <DescribeSecurityGroupsResponse>
          <securityGroupInfo>
            <item>
              <groupId>sg-111</groupId>
              <groupName>ssh-sg</groupName>
              <groupDescription>SSH access</groupDescription>
              <ipPermissions>
                <item>
                  <ipProtocol>tcp</ipProtocol>
                  <fromPort>22</fromPort>
                  <toPort>22</toPort>
                  <ipRanges>
                    <item>
                      <cidrIp>203.0.113.5/32</cidrIp>
                      <description>temp office</description>
                    </item>
                  </ipRanges>
                </item>
              </ipPermissions>
              <ipPermissionsEgress>
                <item>
                  <ipProtocol>-1</ipProtocol>
                  <ipRanges><item><cidrIp>0.0.0.0/0</cidrIp></item></ipRanges>
                </item>
              </ipPermissionsEgress>
            </item>
          </securityGroupInfo>
        </DescribeSecurityGroupsResponse>"#;
        let sgs = parse_aws_security_groups_xml(sg_xml);
        assert_eq!(sgs.len(), 1);
        assert_eq!(sgs[0].id, "sg-111");
        assert_eq!(sgs[0].name, "ssh-sg");
        assert_eq!(sgs[0].rules.len(), 2);
        assert_eq!(sgs[0].rules[0].direction, "ingress");
        assert_eq!(sgs[0].rules[0].port_range, "22/22");
        assert_eq!(sgs[0].rules[0].cidr, "203.0.113.5/32");
        assert_eq!(sgs[0].rules[1].direction, "egress");
        assert_eq!(sgs[0].rules[1].protocol, "all");

        let vol_xml = r#"
        <DescribeVolumesResponse>
          <volumeSet>
            <item>
              <volumeId>vol-root</volumeId>
              <size>40</size>
              <status>in-use</status>
              <availabilityZone>us-east-1a</availabilityZone>
              <volumeType>gp3</volumeType>
              <encrypted>true</encrypted>
              <attachmentSet>
                <item>
                  <instanceId>i-abc</instanceId>
                  <device>/dev/xvda</device>
                  <status>attached</status>
                </item>
              </attachmentSet>
              <tagSet><item><key>Name</key><value>boot-vol</value></item></tagSet>
            </item>
          </volumeSet>
        </DescribeVolumesResponse>"#;
        let (vols, _) = parse_aws_volumes_xml(vol_xml, "us-east-1");
        assert_eq!(vols.len(), 1);
        assert_eq!(vols[0].disk_id, "vol-root");
        assert_eq!(vols[0].name, "boot-vol");
        assert_eq!(vols[0].size_gb, 40);
        assert_eq!(vols[0].disk_type, "system");
        assert_eq!(vols[0].status, "in-use");
        assert!(vols[0].encrypted);

        let snap_xml = r#"
        <DescribeSnapshotsResponse>
          <snapshotSet>
            <item>
              <snapshotId>snap-99</snapshotId>
              <volumeId>vol-root</volumeId>
              <status>completed</status>
              <startTime>2026-12-04T10:00:00.000Z</startTime>
              <progress>100%</progress>
              <volumeSize>40</volumeSize>
              <description>backup before upgrade</description>
              <tagSet><item><key>Name</key><value>pre-upgrade</value></item></tagSet>
            </item>
          </snapshotSet>
        </DescribeSnapshotsResponse>"#;
        let (snaps, _) = parse_aws_snapshots_xml(snap_xml, "us-east-1");
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].snapshot_id, "snap-99");
        assert_eq!(snaps[0].name, "pre-upgrade");
        assert_eq!(snaps[0].size_gb, 40);
        assert_eq!(snaps[0].progress, "100%");
    }

    #[test]
    fn parses_aws_cloudwatch_datapoints_and_error_xml() {
        let cw_xml = r#"
        <GetMetricStatisticsResponse xmlns="http://monitoring.amazonaws.com/doc/2010-08-01/">
          <GetMetricStatisticsResult>
            <Label>CPUUtilization</Label>
            <Datapoints>
              <member>
                <Timestamp>2026-12-04T12:05:00Z</Timestamp>
                <Average>28.5</Average>
                <Maximum>64.0</Maximum>
                <Unit>Percent</Unit>
              </member>
              <member>
                <Timestamp>2026-12-04T12:00:00Z</Timestamp>
                <Average>11.5</Average>
                <Maximum>30.0</Maximum>
                <Unit>Percent</Unit>
              </member>
            </Datapoints>
          </GetMetricStatisticsResult>
          <ResponseMetadata><RequestId>cw-req-1</RequestId></ResponseMetadata>
        </GetMetricStatisticsResponse>"#;

        let dps = parse_aws_cloudwatch_datapoints_xml(cw_xml);
        assert_eq!(dps.len(), 2);
        assert_eq!(dps[0].timestamp, "2026-12-04T12:00:00Z");
        assert_eq!(dps[0].average, Some(11.5));
        assert_eq!(dps[1].maximum, Some(64.0));

        let cw_err = r#"
        <ErrorResponse xmlns="http://monitoring.amazonaws.com/doc/2010-08-01/">
          <Error>
            <Type>Sender</Type>
            <Code>AccessDenied</Code>
            <Message>User is not authorized to perform cloudwatch:GetMetricStatistics</Message>
          </Error>
          <RequestId>cw-err-1</RequestId>
        </ErrorResponse>"#;
        let (code, msg, req_id) = parse_aws_error(cw_err).unwrap();
        assert_eq!(code, "AccessDenied");
        assert!(msg.contains("cloudwatch:GetMetricStatistics"));
        assert_eq!(req_id.as_deref(), Some("cw-err-1"));
    }
}
