use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ssh::{self, SshConnectionRegistry};
use ops_core::db::Database;
use ops_core::security::SECRET_PLACEHOLDER;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Host {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub port: i32,
    pub auth_type: String,
    pub username: String,
    pub password: Option<String>,
    pub private_key: Option<String>,
    pub os: String,
    pub tags: String,
    pub group_id: Option<String>,
    pub remark: String,
    pub status: String,
    pub jump_chain: String,
    pub rdp_settings: String,
    pub proxy_settings: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateHost {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub port: i32,
    pub auth_type: String,
    pub username: String,
    pub password: Option<String>,
    pub private_key: Option<String>,
    pub os: String,
    pub tags: String,
    pub group_id: Option<String>,
    pub remark: Option<String>,
    pub jump_chain: Option<String>,
    pub rdp_settings: Option<String>,
    pub proxy_settings: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostMonitorProcess {
    pub memory: String,
    pub cpu: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostMonitorNetwork {
    pub interface: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostMonitorFilesystem {
    pub path: String,
    pub used: String,
    pub available: String,
    pub total: String,
    pub percent: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostMonitorSnapshot {
    pub timestamp: u64,
    pub uptime: Option<String>,
    pub load_average: Option<String>,
    pub cpu_percent: Option<f64>,
    pub cpu_time_used: Option<u64>,
    pub cpu_time_total: Option<u64>,
    pub memory_used_mb: Option<u64>,
    pub memory_total_mb: Option<u64>,
    pub swap_used_mb: Option<u64>,
    pub swap_total_mb: Option<u64>,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub processes: Vec<HostMonitorProcess>,
    pub network: Option<HostMonitorNetwork>,
    pub networks: Vec<HostMonitorNetwork>,
    pub ping_ms: Option<f64>,
    pub filesystems: Vec<HostMonitorFilesystem>,
}

const HOST_SELECT_FIELDS: &str = "id, name, ip, port, auth_type, username, password, private_key, os, tags, group_id, remark, status, jump_chain, COALESCE(rdp_settings, '{}'), COALESCE(proxy_settings, '{}'), created_at, updated_at";

fn map_host_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Host> {
    let rdp_settings = row
        .get::<_, Option<String>>(14)?
        .unwrap_or_else(|| "{}".to_string());
    let proxy_settings = row
        .get::<_, Option<String>>(15)?
        .unwrap_or_else(|| "{}".to_string());

    Ok(Host {
        id: row.get(0)?,
        name: row.get(1)?,
        ip: row.get(2)?,
        port: row.get(3)?,
        auth_type: row.get(4)?,
        username: row.get(5)?,
        password: mask_secret_for_frontend(row.get(6)?),
        private_key: mask_secret_for_frontend(row.get(7)?),
        os: row.get(8)?,
        tags: row.get(9)?,
        group_id: row.get(10)?,
        remark: row.get(11)?,
        status: row.get(12)?,
        jump_chain: row
            .get::<_, Option<String>>(13)?
            .unwrap_or_else(|| "[]".to_string()),
        rdp_settings: mask_json_secret_for_frontend(&rdp_settings, "vncPassword"),
        proxy_settings: mask_json_secret_for_frontend(&proxy_settings, "password"),
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
    })
}

fn get_host_by_id(conn: &rusqlite::Connection, id: &str) -> Result<Host, String> {
    let sql = format!("SELECT {} FROM hosts WHERE id=?1", HOST_SELECT_FIELDS);
    conn.query_row(&sql, params![id], map_host_row)
        .map_err(|e| format!("host {} not found: {}", id, e))
}

pub(crate) fn parse_host_proxy_settings(value: Option<String>) -> Option<ssh::ProxySettings> {
    value
        .and_then(|raw| serde_json::from_str::<ssh::ProxySettings>(&raw).ok())
        .filter(|settings| {
            settings.enabled && !settings.host.trim().is_empty() && settings.port > 0
        })
}

pub fn resolve_host_proxy_settings(
    host_id: &str,
    value: Option<String>,
) -> Result<Option<ssh::ProxySettings>, String> {
    let mut settings = match parse_host_proxy_settings(value) {
        Some(settings) => settings,
        None => return Ok(None),
    };
    if settings.password.as_deref() == Some(SECRET_PLACEHOLDER) {
        settings.password = Some(
            ops_core::keychain::get_host_proxy_password(host_id).map_err(|error| match error {
                ops_core::keychain::SecretError::Missing => format!(
                    "主机 {} 的代理密码未在本地加密存储中找到，请重新编辑主机并保存代理密码。",
                    host_id
                ),
                other => other.to_string(),
            })?,
        );
    }
    Ok(Some(settings))
}

struct RawHostRow {
    id: String,
    name: String,
    ip: String,
    port: i32,
    auth_type: String,
    username: String,
    password: Option<String>,
    private_key: Option<String>,
    jump_chain: String,
    proxy_settings: Option<String>,
    os: String,
}

fn fetch_raw_hosts_by_ids(
    conn: &rusqlite::Connection,
    ids: &[String],
) -> Result<HashMap<String, RawHostRow>, String> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut unique: Vec<&str> = Vec::with_capacity(ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id.as_str()) {
            unique.push(id.as_str());
        }
    }
    let placeholders = (1..=unique.len())
        .map(|i| format!("?{}", i))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id, name, ip, port, auth_type, username, password, private_key, COALESCE(jump_chain, '[]'), COALESCE(proxy_settings, '{{}}'), COALESCE(os, '') FROM hosts WHERE id IN ({})",
        placeholders
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(unique.iter()), |row| {
            Ok(RawHostRow {
                id: row.get(0)?,
                name: row.get(1)?,
                ip: row.get(2)?,
                port: row.get(3)?,
                auth_type: row.get(4)?,
                username: row.get(5)?,
                password: row.get(6)?,
                private_key: row.get(7)?,
                jump_chain: row.get(8)?,
                proxy_settings: row.get(9)?,
                os: row.get(10)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(|r| (r.id.clone(), r)).collect())
}

fn resolve_raw_host_config(
    pool: &SshConnectionRegistry,
    row: &RawHostRow,
) -> Result<ssh::SshConfig, String> {
    if let Some(config) = pool.cached_config(&row.id) {
        return Ok(config);
    }
    let password = resolve_host_password(&row.id, row.password.clone())?;
    let private_key = resolve_host_private_key(&row.id, row.private_key.clone())?;
    let config = ssh::SshConfig {
        host: row.ip.clone(),
        port: row.port as u16,
        username: row.username.clone(),
        auth_type: row.auth_type.clone(),
        password,
        private_key,
        proxy: resolve_host_proxy_settings(&row.id, row.proxy_settings.clone())?,
    };
    pool.remember_config(&row.id, &config);
    Ok(config)
}

pub(crate) type ResolvedHostBatchItem = (
    String,
    String,
    ssh::SshConfig,
    Vec<(String, ssh::SshConfig)>,
);

/// Batch-load host configs and their jump-chain configs in at most 2 SQL queries (eliminates N+1).
pub(crate) fn load_hosts_batch(
    db: &Database,
    pool: &SshConnectionRegistry,
    host_ids: &[String],
) -> Result<Vec<ResolvedHostBatchItem>, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let primary_map = fetch_raw_hosts_by_ids(&conn, host_ids)?;

    let mut jump_ids: Vec<String> = Vec::new();
    let mut parsed_chains: HashMap<String, Vec<String>> = HashMap::new();
    for hid in host_ids {
        let row = primary_map
            .get(hid)
            .ok_or_else(|| format!("host {} not found", hid))?;
        let chain: Vec<String> = serde_json::from_str(&row.jump_chain).unwrap_or_default();
        if !chain.is_empty() {
            crate::proxyjump::validate_jump_chain_acyclic(hid, &chain)?;
            for jid in &chain {
                if !primary_map.contains_key(jid) {
                    jump_ids.push(jid.clone());
                }
            }
        }
        parsed_chains.insert(hid.clone(), chain);
    }
    let jump_map = fetch_raw_hosts_by_ids(&conn, &jump_ids)?;
    drop(conn);

    let mut out = Vec::with_capacity(host_ids.len());
    for hid in host_ids {
        let row = primary_map
            .get(hid)
            .ok_or_else(|| format!("host {} not found", hid))?;
        let config = resolve_raw_host_config(pool, row)?;
        let chain = parsed_chains.get(hid).cloned().unwrap_or_default();
        let mut jump_configs = Vec::with_capacity(chain.len());
        for jid in chain {
            let jrow = primary_map
                .get(&jid)
                .or_else(|| jump_map.get(&jid))
                .ok_or_else(|| format!("跳板机 {} 未找到", jid))?;
            let jcfg = resolve_raw_host_config(pool, jrow)?;
            jump_configs.push((jid, jcfg));
        }
        out.push((hid.clone(), row.name.clone(), config, jump_configs));
    }
    Ok(out)
}

struct ResolvedHostWithOs {
    os: String,
    config: ssh::SshConfig,
    jump_configs: Vec<(String, ssh::SshConfig)>,
}

/// 单次查询加载指定主机的系统类型、连接配置与跳板机链配置（避免监控快照二次查库）。
fn load_host_with_os(
    db: &Database,
    pool: &SshConnectionRegistry,
    id: &str,
) -> Result<ResolvedHostWithOs, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let mut primary_map = fetch_raw_hosts_by_ids(&conn, &[id.to_string()])?;
    let row = primary_map
        .remove(id)
        .ok_or_else(|| format!("host {} not found", id))?;
    let chain: Vec<String> = serde_json::from_str(&row.jump_chain).unwrap_or_default();
    let jump_map = if !chain.is_empty() {
        crate::proxyjump::validate_jump_chain_acyclic(id, &chain)?;
        fetch_raw_hosts_by_ids(&conn, &chain)?
    } else {
        HashMap::new()
    };
    drop(conn);

    let config = resolve_raw_host_config(pool, &row)?;
    let mut jump_configs = Vec::with_capacity(chain.len());
    for jid in chain {
        let jrow = jump_map
            .get(&jid)
            .ok_or_else(|| format!("跳板机 {} 未找到", jid))?;
        let jcfg = resolve_raw_host_config(pool, jrow)?;
        jump_configs.push((jid, jcfg));
    }
    Ok(ResolvedHostWithOs {
        os: row.os,
        config,
        jump_configs,
    })
}

pub fn resolve_host_password(
    host_id: &str,
    stored: Option<String>,
) -> Result<Option<String>, String> {
    match stored.as_deref() {
        Some(SECRET_PLACEHOLDER) => ops_core::keychain::get_host_password(host_id)
            .map(Some)
            .map_err(|e| missing_host_secret_message("密码", host_id, e)),
        _ => Ok(stored),
    }
}

pub(crate) fn resolve_host_private_key(
    host_id: &str,
    stored: Option<String>,
) -> Result<Option<String>, String> {
    match stored.as_deref() {
        Some(SECRET_PLACEHOLDER) => ops_core::keychain::get_host_private_key(host_id)
            .map(Some)
            .map_err(|e| missing_host_secret_message("私钥", host_id, e)),
        _ => Ok(stored),
    }
}

fn missing_host_secret_message(
    label: &str,
    host_id: &str,
    error: ops_core::keychain::SecretError,
) -> String {
    match error {
        ops_core::keychain::SecretError::Missing => format!(
            "主机 {} 的{}未在本地加密存储中找到，请重新编辑主机并保存凭据。",
            host_id, label
        ),
        other => other.to_string(),
    }
}

fn store_host_secrets(
    host_id: &str,
    password: Option<String>,
    private_key: Option<String>,
) -> Result<(Option<String>, Option<String>), String> {
    let stored_password = match password.filter(|value| !value.is_empty()) {
        Some(value) => {
            ops_core::keychain::store_host_password(host_id, &value)?;
            Some(SECRET_PLACEHOLDER.to_string())
        }
        None => None,
    };
    let stored_private_key = match private_key.filter(|value| !value.is_empty()) {
        Some(value) => {
            ops_core::keychain::store_host_private_key(host_id, &value)?;
            Some(SECRET_PLACEHOLDER.to_string())
        }
        None => None,
    };
    Ok((stored_password, stored_private_key))
}

fn store_host_rdp_settings(host_id: &str, settings: Option<String>) -> Result<String, String> {
    store_json_secret_for_save(
        host_id,
        settings,
        "vncPassword",
        ops_core::keychain::store_host_vnc_password,
    )
}

fn store_host_proxy_settings(host_id: &str, settings: Option<String>) -> Result<String, String> {
    store_json_secret_for_save(
        host_id,
        settings,
        "password",
        ops_core::keychain::store_host_proxy_password,
    )
}

fn stored_host_rdp_settings_for_update(
    host_id: &str,
    current_settings: Option<String>,
    incoming_settings: Option<String>,
) -> Result<String, String> {
    stored_json_secret_for_update(
        host_id,
        "VNC 密码",
        current_settings,
        incoming_settings,
        "vncPassword",
        ops_core::keychain::store_host_vnc_password,
        ops_core::keychain::get_host_vnc_password,
    )
}

fn stored_host_proxy_settings_for_update(
    host_id: &str,
    current_settings: Option<String>,
    incoming_settings: Option<String>,
) -> Result<String, String> {
    stored_json_secret_for_update(
        host_id,
        "代理密码",
        current_settings,
        incoming_settings,
        "password",
        ops_core::keychain::store_host_proxy_password,
        ops_core::keychain::get_host_proxy_password,
    )
}

fn store_json_secret_for_save<F>(
    host_id: &str,
    settings: Option<String>,
    field: &str,
    mut store: F,
) -> Result<String, String>
where
    F: FnMut(&str, &str) -> Result<(), String>,
{
    let mut value = parse_settings_json(settings.as_deref())?;
    if let Some(secret) = json_string_field(&value, field) {
        if !secret.is_empty() && secret != SECRET_PLACEHOLDER {
            store(host_id, &secret)?;
            set_json_string_field(&mut value, field, SECRET_PLACEHOLDER);
        }
    }
    serde_json::to_string(&value).map_err(|e| e.to_string())
}

fn stored_json_secret_for_update<F, R>(
    host_id: &str,
    label: &str,
    current_settings: Option<String>,
    incoming_settings: Option<String>,
    field: &str,
    mut store: F,
    mut read: R,
) -> Result<String, String>
where
    F: FnMut(&str, &str) -> Result<(), String>,
    R: FnMut(&str) -> Result<String, ops_core::keychain::SecretError>,
{
    let mut incoming = parse_settings_json(incoming_settings.as_deref())?;
    match json_string_field(&incoming, field).as_deref() {
        Some(SECRET_PLACEHOLDER) => ensure_json_placeholder_secret(
            host_id,
            label,
            current_settings.as_deref(),
            field,
            &mut store,
            &mut read,
        )?,
        Some(secret) => {
            store(host_id, secret)?;
            set_json_string_field(&mut incoming, field, SECRET_PLACEHOLDER);
        }
        None => {}
    }
    serde_json::to_string(&incoming).map_err(|e| e.to_string())
}

fn ensure_json_placeholder_secret<F, R>(
    host_id: &str,
    label: &str,
    current_settings: Option<&str>,
    field: &str,
    store: &mut F,
    read: &mut R,
) -> Result<(), String>
where
    F: FnMut(&str, &str) -> Result<(), String>,
    R: FnMut(&str) -> Result<String, ops_core::keychain::SecretError>,
{
    let current = parse_settings_json(current_settings)?;
    match json_string_field(&current, field).as_deref() {
        Some(SECRET_PLACEHOLDER) | None => read(host_id)
            .map(|_| ())
            .map_err(|error| missing_host_secret_message(label, host_id, error)),
        Some(secret) => store(host_id, secret),
    }
}

fn mask_json_secret_for_frontend(settings: &str, field: &str) -> String {
    let trimmed = settings.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return "{}".to_string();
    }
    let Ok(mut value) = parse_settings_json(Some(trimmed)) else {
        return "{}".to_string();
    };
    if trimmed.contains(field) {
        if let Some(secret) = json_string_field(&value, field) {
            if !secret.is_empty() {
                set_json_string_field(&mut value, field, SECRET_PLACEHOLDER);
            }
        }
    }
    serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
}

fn parse_settings_json(settings: Option<&str>) -> Result<serde_json::Value, String> {
    let raw = settings
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("{}");
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("settings JSON 格式无效: {}", e))?;
    match value {
        serde_json::Value::Object(_) => Ok(value),
        _ => Err("settings JSON 必须是对象".to_string()),
    }
}

fn json_string_field(value: &serde_json::Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn set_json_string_field(value: &mut serde_json::Value, field: &str, secret: &str) {
    if let Some(object) = value.as_object_mut() {
        object.insert(
            field.to_string(),
            serde_json::Value::String(secret.to_string()),
        );
    }
}

fn mask_secret_for_frontend(value: Option<String>) -> Option<String> {
    value
        .filter(|secret| !secret.is_empty())
        .map(|_| SECRET_PLACEHOLDER.to_string())
}

fn secret_state(value: Option<&str>) -> String {
    match value {
        None => "none".to_string(),
        Some("") => "empty".to_string(),
        Some(SECRET_PLACEHOLDER) => "placeholder".to_string(),
        Some(value) => format!("provided(len={})", value.len()),
    }
}

fn stored_host_secret_for_update(
    app: &ops_core::Core,
    host_id: &str,
    label: &str,
    current_stored: Option<String>,
    incoming: Option<String>,
    store: fn(&str, &str) -> Result<(), String>,
    read: fn(&str) -> Result<String, ops_core::keychain::SecretError>,
) -> Result<Option<String>, String> {
    match incoming.as_deref() {
        None | Some("") | Some(SECRET_PLACEHOLDER) => {
            if current_stored.as_deref() == Some(SECRET_PLACEHOLDER) {
                match read(host_id) {
                    Ok(_) => {}
                    Err(error) => {
                        ops_core::log::emit_log(
                            app,
                            "error",
                            "host-secret",
                            &format!(
                                "keychain entry missing/unreadable host={} field={} error={}",
                                host_id, label, error
                            ),
                            "backend",
                        );
                        return Err(missing_host_secret_message(label, host_id, error));
                    }
                }
            }
            Ok(current_stored)
        }
        Some(value) => {
            ops_core::log::emit_log(
                app,
                "info",
                "host-secret",
                &format!(
                    "storing new keychain secret host={} field={} len={}",
                    host_id,
                    label,
                    value.len()
                ),
                "backend",
            );
            store(host_id, value).map_err(|error| {
                ops_core::log::emit_log(
                    app,
                    "error",
                    "host-secret",
                    &format!(
                        "keychain store failed host={} field={} error={}",
                        host_id, label, error
                    ),
                    "backend",
                );
                error
            })?;
            ops_core::log::emit_log(
                app,
                "info",
                "host-secret",
                &format!("keychain store succeeded host={} field={}", host_id, label),
                "backend",
            );
            Ok(Some(SECRET_PLACEHOLDER.to_string()))
        }
    }
}

fn is_windows_host(os: &str) -> bool {
    os.trim().eq_ignore_ascii_case("windows")
}

fn host_status_probe_port(default_port: i32, rdp_settings: &str) -> i32 {
    let vnc_settings = ops_core::vnc_settings::parse_vnc_settings(rdp_settings);
    if vnc_settings.protocol.as_deref() == Some("vnc") {
        return ops_core::vnc_settings::vnc_port_from_settings(rdp_settings, default_port) as i32;
    }
    default_port
}

#[derive(Default)]
struct MonitorSections<'a> {
    uptime: Option<&'a str>,
    load: Option<&'a str>,
    cpu: Option<&'a str>,
    memory: Vec<&'a str>,
    os: Option<&'a str>,
    kernel: Option<&'a str>,
    network: Vec<&'a str>,
    processes: Vec<&'a str>,
    filesystems: Vec<&'a str>,
}

/// 单遍切分监控采集输出到固定段结构，消除 11 次全串扫描与多余字符串分配。
fn parse_monitor_sections(output: &str) -> MonitorSections<'_> {
    #[derive(Clone, Copy)]
    enum Section {
        None,
        Uptime,
        Load,
        Cpu,
        Memory,
        Os,
        Kernel,
        Network,
        Processes,
        Filesystems,
    }

    let mut sections = MonitorSections::default();
    let mut current = Section::None;
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.starts_with("__") && line.ends_with("__") {
            current = match line {
                "__UPTIME__" => Section::Uptime,
                "__LOAD__" => Section::Load,
                "__CPU__" => Section::Cpu,
                "__MEMORY__" => Section::Memory,
                "__OS__" => Section::Os,
                "__KERNEL__" => Section::Kernel,
                "__NETWORK__" => Section::Network,
                "__PROCESSES__" => Section::Processes,
                "__FILESYSTEMS__" => Section::Filesystems,
                _ => Section::None,
            };
            continue;
        }
        match current {
            Section::None => {}
            Section::Uptime if sections.uptime.is_none() && !line.is_empty() => {
                sections.uptime = Some(line);
            }
            Section::Load if sections.load.is_none() && !line.is_empty() => {
                sections.load = Some(line);
            }
            Section::Cpu if sections.cpu.is_none() && !line.is_empty() => {
                sections.cpu = Some(line);
            }
            Section::Os if sections.os.is_none() && !line.is_empty() => {
                sections.os = Some(line);
            }
            Section::Kernel if sections.kernel.is_none() && !line.is_empty() => {
                sections.kernel = Some(line);
            }
            Section::Memory => sections.memory.push(line),
            Section::Network => sections.network.push(line),
            Section::Processes => sections.processes.push(line),
            Section::Filesystems => sections.filesystems.push(line),
            _ => {}
        }
    }
    sections
}

fn parse_processes(lines: &[&str]) -> Vec<HostMonitorProcess> {
    lines
        .iter()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let rss_kb = parts.next()?.parse::<u64>().ok()?;
            let cpu = parts.next()?.to_string();
            let command = parts.collect::<Vec<_>>().join(" ");
            if command.is_empty() {
                return None;
            }
            let memory = if rss_kb >= 1024 {
                format!("{:.1}M", rss_kb as f64 / 1024.0)
            } else {
                format!("{}K", rss_kb)
            };
            Some(HostMonitorProcess {
                memory,
                cpu,
                command,
            })
        })
        .collect()
}

fn parse_filesystems(lines: &[&str]) -> Vec<HostMonitorFilesystem> {
    lines
        .iter()
        .filter_map(|line| {
            let mut parts = line.split('|');
            Some(HostMonitorFilesystem {
                path: parts.next()?.to_string(),
                used: parts.next()?.to_string(),
                available: parts.next()?.to_string(),
                total: parts.next()?.to_string(),
                percent: parts.next()?.to_string(),
            })
        })
        .collect()
}

fn parse_networks(lines: &[&str]) -> Vec<HostMonitorNetwork> {
    lines
        .iter()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some(HostMonitorNetwork {
                interface: parts.next()?.to_string(),
                rx_bytes: parts.next()?.parse::<u64>().ok()?,
                tx_bytes: parts.next()?.parse::<u64>().ok()?,
            })
        })
        .collect()
}

struct MemoryFields {
    mem_used: Option<u64>,
    mem_total: Option<u64>,
    swap_used: Option<u64>,
    swap_total: Option<u64>,
}

fn parse_memory_fields(lines: &[&str]) -> MemoryFields {
    let mut out = MemoryFields {
        mem_used: None,
        mem_total: None,
        swap_used: None,
        swap_total: None,
    };
    for line in lines {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "mem_used" => out.mem_used = Some(val),
            "mem_total" => out.mem_total = Some(val),
            "swap_used" => out.swap_used = Some(val),
            "swap_total" => out.swap_total = Some(val),
            _ => {}
        }
    }
    out
}

fn validate_host_port_and_jump_chain(
    port: i32,
    host_id: &str,
    jump_chain_json: &str,
) -> Result<(), String> {
    if !(1..=65535).contains(&port) {
        return Err(format!("无效端口号 {}，必须处于 1..=65535 之间", port));
    }
    let trimmed = jump_chain_json.trim();
    let chain: Vec<String> = if trimmed.is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(trimmed)
            .map_err(|e| format!("jump_chain 必须是字符串数组 JSON: {}", e))?
    };
    crate::proxyjump::validate_jump_chain_acyclic(host_id, &chain)?;
    Ok(())
}

fn compute_host_key_scope_from_db(
    conn: &rusqlite::Connection,
    ip: &str,
    port: i32,
    jump_chain_json: &str,
) -> Option<String> {
    let port_u16 = u16::try_from(port).ok().filter(|&p| p > 0)?;
    let chain: Vec<String> = serde_json::from_str(jump_chain_json).unwrap_or_default();
    if chain.is_empty() {
        return Some(crate::ssh::endpoint_host_key_id(ip, port_u16));
    }
    let map = fetch_raw_hosts_by_ids(conn, &chain).ok()?;
    let mut jump_endpoints = Vec::with_capacity(chain.len());
    for jid in &chain {
        let row = map.get(jid)?;
        let jport = u16::try_from(row.port).ok().filter(|&p| p > 0)?;
        jump_endpoints.push((row.ip.clone(), jport));
    }
    Some(crate::ssh::scoped_host_key_id(
        &jump_endpoints,
        ip,
        port_u16,
    ))
}

fn measure_ping_ms(host: &str) -> Option<f64> {
    #[cfg(target_os = "windows")]
    use std::os::windows::process::CommandExt;

    let host = host.trim();
    // 禁止空字符串、以 '-' 开头的选项注入参数以及空白/控制字符
    if host.is_empty()
        || host.starts_with('-')
        || host.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    let mut command = std::process::Command::new("ping");

    #[cfg(target_os = "windows")]
    command
        .args(["-n", "1", "-w", "3000", host])
        .creation_flags(CREATE_NO_WINDOW);

    #[cfg(target_os = "macos")]
    command.args(["-c", "1", "-W", "3000", host]);

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    command.args(["-c", "1", "-W", "3", host]);

    let output = command.output().ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);

    stdout.lines().find_map(|line| {
        if let Some(value) = parse_ping_value_after(line, "time=") {
            return Some(value);
        }
        parse_ping_value_after(line, "时间=")
    })
}

fn parse_ping_value_after(line: &str, marker: &str) -> Option<f64> {
    let start = line.find(marker)? + marker.len();
    let rest = line[start..].trim_start();
    let value = rest
        .trim_start_matches('<')
        .split(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .next()?;

    value.parse::<f64>().ok()
}

fn empty_monitor_snapshot(
    timestamp: u64,
    os: Option<String>,
    ping_ms: Option<f64>,
) -> HostMonitorSnapshot {
    HostMonitorSnapshot {
        timestamp,
        uptime: None,
        load_average: None,
        cpu_percent: None,
        cpu_time_used: None,
        cpu_time_total: None,
        memory_used_mb: None,
        memory_total_mb: None,
        swap_used_mb: None,
        swap_total_mb: None,
        os,
        kernel: None,
        processes: Vec::new(),
        network: None,
        networks: Vec::new(),
        ping_ms,
        filesystems: Vec::new(),
    }
}

const LINUX_MONITOR_SCRIPT: &str = r#"
printf '__UPTIME__\n'; uptime -p 2>/dev/null || awk '{print int($1/86400) " 天"}' /proc/uptime 2>/dev/null
printf '__LOAD__\n'; awk '{print $1", "$2", "$3}' /proc/loadavg 2>/dev/null
printf '__CPU__\n'; head -n1 /proc/stat 2>/dev/null | awk '{t=0; for(i=2;i<=9&&i<=NF;i++) t+=$i; u=t-$5-$6; printf "%.0f %.0f\n", u, t}'
printf '__MEMORY__\n'; free -m 2>/dev/null | awk '/^Mem:/ {print "mem_used "$3; print "mem_total "$2} /^Swap:/ {print "swap_used "$3; print "swap_total "$2}'
printf '__OS__\n'; . /etc/os-release 2>/dev/null; printf '%s\n' "${PRETTY_NAME:-$(uname -s)}"
printf '__KERNEL__\n'; uname -r 2>/dev/null
printf '__NETWORK__\n'; awk '/:/ {sub(/:/, " "); if ($1 != "lo") print $1, $2, $10}' /proc/net/dev 2>/dev/null
printf '__PROCESSES__\n'; ps -eo rss=,pcpu=,comm= --sort=-rss 2>/dev/null | head -n 6
printf '__FILESYSTEMS__\n'; df -hP 2>/dev/null | awk 'NR>1 {print $6 "|" $3 "|" $4 "|" $2 "|" $5}' | head -n 8
"#;

fn inner_get_host_monitor_snapshot(
    db: &Database,
    pool: &SshConnectionRegistry,
    id: &str,
) -> Result<HostMonitorSnapshot, String> {
    let ResolvedHostWithOs {
        os,
        config,
        jump_configs,
    } = load_host_with_os(db, pool, id)?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis() as u64;

    // 代理或跳板机接入时跳过本地 ICMP ping，避免无谓阻塞 3 秒
    let should_ping = config.proxy.is_none() && jump_configs.is_empty();
    if is_windows_host(&os) {
        let ping_ms = should_ping.then(|| measure_ping_ms(&config.host)).flatten();
        return Ok(empty_monitor_snapshot(
            timestamp,
            Some("Windows".to_string()),
            ping_ms,
        ));
    }

    // 使用 /bin/sh -c 包裹采集脚本，避免目标主机默认 shell 为 fish/csh 等导致语法报错
    let command = format!(
        "/bin/sh -c {}",
        ops_core::security::shell_quote_unchecked(LINUX_MONITOR_SCRIPT)
    );
    // 并发执行本地 ICMP ping 与远端 SSH 采样，避免目标主机禁 ping 时额外串行阻塞 3 秒。
    let (ping_ms, output) = std::thread::scope(|s| {
        let ping_handle = should_ping.then(|| s.spawn(|| measure_ping_ms(&config.host)));
        let ssh_output = pool
            .execute_with_jump(id, &config, &jump_configs, &command, 10)
            .unwrap_or_default();
        let ping = ping_handle.and_then(|h| h.join().ok().flatten());
        (ping, ssh_output)
    });
    let sections = parse_monitor_sections(&output);
    let networks = parse_networks(&sections.network);
    let network = networks.first().cloned();
    let (cpu_time_used, cpu_time_total) = match sections.cpu {
        Some(value) => {
            let mut parts = value.split_whitespace();
            (
                parts.next().and_then(|v| v.parse::<u64>().ok()),
                parts.next().and_then(|v| v.parse::<u64>().ok()),
            )
        }
        None => (None, None),
    };
    let mem = parse_memory_fields(&sections.memory);

    Ok(HostMonitorSnapshot {
        timestamp,
        uptime: sections.uptime.map(str::to_string),
        load_average: sections.load.map(str::to_string),
        cpu_percent: None,
        cpu_time_used,
        cpu_time_total,
        memory_used_mb: mem.mem_used,
        memory_total_mb: mem.mem_total,
        swap_used_mb: mem.swap_used,
        swap_total_mb: mem.swap_total,
        os: sections.os.map(str::to_string),
        kernel: sections.kernel.map(str::to_string),
        processes: parse_processes(&sections.processes),
        network,
        networks,
        ping_ms,
        filesystems: parse_filesystems(&sections.filesystems),
    })
}
pub async fn get_host_monitor_snapshot(
    app: ops_core::Core,
    pool: Arc<SshConnectionRegistry>,
    id: String,
) -> Result<HostMonitorSnapshot, String> {
    ops_core::rt::run_blocking(move || inner_get_host_monitor_snapshot(&app.db, &pool, &id)).await?
}
pub async fn list_hosts(db: &Database) -> Result<Vec<Host>, String> {
    let conn = db.pool.clone();
    tokio::task::spawn_blocking(move || {
        let conn = conn.get().map_err(|e| e.to_string())?;
        let sql = format!("SELECT {} FROM hosts ORDER BY name", HOST_SELECT_FIELDS);
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;

        let hosts = stmt
            .query_map([], map_host_row)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;

        Ok(hosts)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 按主机 ID 精确查询单台主机详情（不存在时返回 `Ok(None)`）。
pub async fn get_host(db: &Database, id: String) -> Result<Option<Host>, String> {
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let sql = format!("SELECT {} FROM hosts WHERE id=?1", HOST_SELECT_FIELDS);
        let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
        match stmt.query_row(params![id], map_host_row) {
            Ok(host) => Ok(Some(host)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    })
    .await?
}

/// 按给定主机 ID 列表批量查询主机详情（按名称排序）。
pub async fn list_hosts_by_ids(db: &Database, ids: Vec<String>) -> Result<Vec<Host>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let mut unique: Vec<String> = Vec::with_capacity(ids.len());
        let mut seen: HashSet<String> = HashSet::with_capacity(ids.len());
        for id in ids {
            if seen.insert(id.clone()) {
                unique.push(id);
            }
        }
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        let conn = pool.get().map_err(|e| e.to_string())?;
        let placeholders = (1..=unique.len())
            .map(|i| format!("?{}", i))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT {} FROM hosts WHERE id IN ({}) ORDER BY name",
            HOST_SELECT_FIELDS, placeholders
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let hosts = stmt
            .query_map(rusqlite::params_from_iter(unique.iter()), map_host_row)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(hosts)
    })
    .await?
}

#[derive(Deserialize)]
pub struct NewHost {
    pub name: String,
    pub ip: String,
    pub port: Option<i32>,
    pub auth_type: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub private_key: Option<String>,
    pub os: Option<String>,
    pub tags: Option<String>,
    pub group_id: Option<String>,
    pub remark: Option<String>,
    pub jump_chain: Option<String>,
    pub rdp_settings: Option<String>,
    pub proxy_settings: Option<String>,
}
struct HostSecretCleanupGuard {
    id: String,
    armed: bool,
}

impl Drop for HostSecretCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = ops_core::keychain::delete_host_password(&self.id);
            let _ = ops_core::keychain::delete_host_private_key(&self.id);
            let _ = ops_core::keychain::delete_host_vnc_password(&self.id);
            let _ = ops_core::keychain::delete_host_proxy_password(&self.id);
        }
    }
}

struct HostSecretRollbackGuard {
    id: String,
    armed: bool,
    old_password: Option<Option<String>>,
    old_private_key: Option<Option<String>>,
    old_vnc_password: Option<Option<String>>,
    old_proxy_password: Option<Option<String>>,
}

impl Drop for HostSecretRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        fn restore_slot(
            id: &str,
            slot: &Option<Option<String>>,
            store: fn(&str, &str) -> Result<(), String>,
            del: fn(&str) -> Result<(), String>,
        ) {
            if let Some(prev) = slot {
                match prev {
                    Some(v) => {
                        let _ = store(id, v);
                    }
                    None => {
                        let _ = del(id);
                    }
                }
            }
        }
        restore_slot(
            &self.id,
            &self.old_password,
            ops_core::keychain::store_host_password,
            ops_core::keychain::delete_host_password,
        );
        restore_slot(
            &self.id,
            &self.old_private_key,
            ops_core::keychain::store_host_private_key,
            ops_core::keychain::delete_host_private_key,
        );
        restore_slot(
            &self.id,
            &self.old_vnc_password,
            ops_core::keychain::store_host_vnc_password,
            ops_core::keychain::delete_host_vnc_password,
        );
        restore_slot(
            &self.id,
            &self.old_proxy_password,
            ops_core::keychain::store_host_proxy_password,
            ops_core::keychain::delete_host_proxy_password,
        );
    }
}

pub async fn add_host(db: &Database, host: NewHost) -> Result<Host, String> {
    let conn = db.pool.clone();
    tokio::task::spawn_blocking(move || {
        let id = uuid::Uuid::new_v4().to_string();
        let port = host.port.unwrap_or(22);
        let jump_chain_json = host.jump_chain.unwrap_or_else(|| "[]".into());
        validate_host_port_and_jump_chain(port, &id, &jump_chain_json)?;

        let mut guard = HostSecretCleanupGuard {
            id: id.clone(),
            armed: true,
        };
        let (password, private_key) = store_host_secrets(&id, host.password, host.private_key)?;
        let rdp_settings = store_host_rdp_settings(&id, host.rdp_settings)?;
        let proxy_settings = store_host_proxy_settings(&id, host.proxy_settings)?;
        let conn = conn.get().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO hosts (id, name, ip, port, auth_type, username, password, private_key, os, tags, group_id, remark, jump_chain, rdp_settings, proxy_settings) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                id,
                host.name,
                host.ip,
                port,
                host.auth_type.unwrap_or_else(|| "password".into()),
                host.username.unwrap_or_else(|| "root".into()),
                password,
                private_key,
                host.os.unwrap_or_else(|| "linux".into()),
                host.tags.unwrap_or_else(|| "[]".into()),
                host.group_id,
                host.remark.unwrap_or_default(),
                jump_chain_json,
                rdp_settings,
                proxy_settings,
            ],
        )
        .map_err(|e| e.to_string())?;
        let created = get_host_by_id(&conn, &id)?;
        guard.armed = false;
        Ok(created)
    })
    .await
    .map_err(|e| e.to_string())?
}
pub async fn update_host(
    app: ops_core::Core,
    pool: Arc<SshConnectionRegistry>,
    host: UpdateHost,
) -> Result<Host, String> {
    let conn = app.db.pool.clone();
    tokio::task::spawn_blocking(move || {
        let jump_chain_str = host.jump_chain.as_deref().unwrap_or("[]");
        validate_host_port_and_jump_chain(host.port, &host.id, jump_chain_str)?;

        ops_core::log::emit_log(
            &app,
            "info",
            "host-secret",
            &format!(
                "update_host start host={} auth_type={} password={} private_key={}",
                host.id,
                host.auth_type,
                secret_state(host.password.as_deref()),
                secret_state(host.private_key.as_deref())
            ),
            "backend",
        );
        let (
            current_password,
            current_private_key,
            current_rdp_settings,
            current_proxy_settings,
        ): (Option<String>, Option<String>, Option<String>, Option<String>) = {
            let conn = conn.get().map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT password, private_key, rdp_settings, proxy_settings FROM hosts WHERE id=?1",
                params![host.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|e| format!("host {} not found: {}", host.id, e))?
        };

        let is_incoming_secret = |v: Option<&str>| {
            v.is_some_and(|s| !s.is_empty() && s != SECRET_PLACEHOLDER)
        };
        let mut rollback = HostSecretRollbackGuard {
            id: host.id.clone(),
            armed: true,
            old_password: is_incoming_secret(host.password.as_deref())
                .then(|| ops_core::keychain::get_host_password(&host.id).ok()),
            old_private_key: is_incoming_secret(host.private_key.as_deref())
                .then(|| ops_core::keychain::get_host_private_key(&host.id).ok()),
            old_vnc_password: Some(ops_core::keychain::get_host_vnc_password(&host.id).ok()),
            old_proxy_password: Some(ops_core::keychain::get_host_proxy_password(&host.id).ok()),
        };

        let password = stored_host_secret_for_update(
            &app,
            &host.id,
            "密码",
            current_password,
            host.password,
            ops_core::keychain::store_host_password,
            ops_core::keychain::get_host_password,
        )?;

        let private_key = stored_host_secret_for_update(
            &app,
            &host.id,
            "私钥",
            current_private_key,
            host.private_key,
            ops_core::keychain::store_host_private_key,
            ops_core::keychain::get_host_private_key,
        )?;
        let rdp_settings =
            stored_host_rdp_settings_for_update(&host.id, current_rdp_settings, host.rdp_settings)?;
        let proxy_settings = stored_host_proxy_settings_for_update(
            &host.id,
            current_proxy_settings,
            host.proxy_settings,
        )?;

        let updated_host = {
            let conn = conn.get().map_err(|e| e.to_string())?;
            conn.execute(
                "UPDATE hosts SET name=?1, ip=?2, port=?3, auth_type=?4, username=?5, password=?6, private_key=?7, os=?8, tags=?9, group_id=?10, remark=?11, jump_chain=?12, rdp_settings=?13, proxy_settings=?14, updated_at=datetime('now','localtime') WHERE id=?15",
                params![host.name, host.ip, host.port, host.auth_type, host.username, password, private_key, host.os, host.tags, host.group_id, host.remark, jump_chain_str, rdp_settings, proxy_settings, host.id],
            ).map_err(|e| e.to_string())?;
            get_host_by_id(&conn, &host.id)?
        };
        rollback.armed = false;
        ops_core::log::emit_log(
            &app,
            "info",
            "host-secret",
            &format!("update_host db update succeeded host={}", host.id),
            "backend",
        );
        pool.forget_config(&host.id);
        pool.remove_connections_for_host(&host.id);
        Ok(updated_host)
    }).await.map_err(|e| e.to_string())?
}
pub async fn delete_host(
    app: &ops_core::Core,
    pool: Arc<SshConnectionRegistry>,
    id: String,
) -> Result<(), String> {
    let conn = app.db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let mut conn = conn.get().map_err(|e| e.to_string())?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let target: Option<(String, i32, String)> = tx
            .query_row(
                "SELECT ip, port, COALESCE(jump_chain, '[]') FROM hosts WHERE id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok();
        let target_scope = target
            .as_ref()
            .and_then(|(ip, port, jc)| compute_host_key_scope_from_db(&tx, ip, *port, jc));
        tx.execute("DELETE FROM hosts WHERE id=?1", params![id])
            .map_err(|e| e.to_string())?;

        // 仅当数据库中不再有任何其他主机共享同一密钥作用域时才删除已钉扎 Host Key，防止触发 TOFU 降级
        let still_shared = if let Some(ref scope) = target_scope {
            let mut stmt = tx
                .prepare("SELECT id, ip, port, COALESCE(jump_chain, '[]') FROM hosts")
                .map_err(|e| e.to_string())?;
            let others = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i32>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            // 内存一次性构建 ID -> 端点索引并计算作用域，消除事务内 N+1 SQL 查询。
            let endpoint_by_id: HashMap<&str, (&str, u16)> = others
                .iter()
                .filter_map(|(hid, ip, port, _)| {
                    u16::try_from(*port)
                        .ok()
                        .filter(|&p| p > 0)
                        .map(|p| (hid.as_str(), (ip.as_str(), p)))
                })
                .collect();
            others.iter().any(|(_, ip, port, jc)| {
                let Some(port_u16) = u16::try_from(*port).ok().filter(|&p| p > 0) else {
                    return false;
                };
                let chain: Vec<String> = serde_json::from_str(jc).unwrap_or_default();
                if chain.is_empty() {
                    return crate::ssh::endpoint_host_key_id(ip, port_u16) == *scope;
                }
                let mut jump_endpoints = Vec::with_capacity(chain.len());
                for jid in &chain {
                    let Some(&(jip, jport)) = endpoint_by_id.get(jid.as_str()) else {
                        return false;
                    };
                    jump_endpoints.push((jip.to_string(), jport));
                }
                crate::ssh::scoped_host_key_id(&jump_endpoints, ip, port_u16) == *scope
            })
        } else {
            false
        };
        tx.commit().map_err(|e| e.to_string())?;

        let endpoint_key = (!still_shared).then_some(target_scope.as_deref()).flatten();
        let _ = ops_core::keychain::delete_host_secrets(&id, endpoint_key);
        pool.forget_config(&id);
        pool.remove_connections_for_host(&id);
        Ok(())
    })
    .await?
}
pub fn check_host_status(db: &Database, id: String) -> Result<String, String> {
    let (ip, port, rdp_settings, proxy_settings, jump_configs) = {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let (ip, port, rdp_settings, proxy_settings, jump_chain_json): (
            String,
            i32,
            String,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT ip, port, COALESCE(rdp_settings, '{}'), COALESCE(proxy_settings, '{}'), COALESCE(jump_chain, '[]') FROM hosts WHERE id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .map_err(|e| e.to_string())?;
        let chain: Vec<String> = serde_json::from_str(&jump_chain_json).unwrap_or_default();
        let jumps = if !chain.is_empty() {
            crate::proxyjump::validate_jump_chain_acyclic(&id, &chain)?;
            let jump_map = fetch_raw_hosts_by_ids(&conn, &chain)?;
            let mut out = Vec::with_capacity(chain.len());
            for jid in chain {
                let row = jump_map
                    .get(&jid)
                    .ok_or_else(|| format!("跳板机 {} 未找到", jid))?;
                let password = resolve_host_password(&row.id, row.password.clone())?;
                let private_key = resolve_host_private_key(&row.id, row.private_key.clone())?;
                let proxy = resolve_host_proxy_settings(&row.id, row.proxy_settings.clone())?;
                out.push((
                    jid,
                    ssh::SshConfig {
                        host: row.ip.clone(),
                        port: row.port as u16,
                        username: row.username.clone(),
                        auth_type: row.auth_type.clone(),
                        password,
                        private_key,
                        proxy,
                    },
                ));
            }
            out
        } else {
            Vec::new()
        };
        (ip, port, rdp_settings, proxy_settings, jumps)
    };

    let probe_port = host_status_probe_port(port, &rdp_settings);
    let proxy = resolve_host_proxy_settings(&id, proxy_settings)?;
    let status = match u16::try_from(probe_port).ok().filter(|&p| p > 0) {
        Some(p) if !jump_configs.is_empty() => {
            if ssh::probe_tcp_via_jump(ip.trim(), p, &jump_configs, 5).is_ok() {
                "online"
            } else {
                "offline"
            }
        }
        Some(p) if proxy.is_some() => {
            if ssh::connect_tcp_stream(ip.trim(), p, proxy, 5).is_ok() {
                "online"
            } else {
                "offline"
            }
        }
        Some(p) => match (ip.trim(), p).to_socket_addrs() {
            Ok(addrs) => {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut online = false;
                for socket_addr in addrs {
                    let Some(remaining) =
                        deadline.checked_duration_since(std::time::Instant::now())
                    else {
                        break;
                    };
                    if TcpStream::connect_timeout(&socket_addr, remaining).is_ok() {
                        online = true;
                        break;
                    }
                }
                if online {
                    "online"
                } else {
                    "offline"
                }
            }
            Err(_) => "offline",
        },
        None => "offline",
    };

    {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE hosts SET status=?1 WHERE id=?2",
            params![status, id],
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(status.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_status_probe_port_uses_vnc_default_port() {
        assert_eq!(5900, host_status_probe_port(22, r#"{"protocol":"vnc"}"#));
    }

    #[test]
    fn host_status_probe_port_uses_vnc_custom_port() {
        assert_eq!(
            5902,
            host_status_probe_port(22, r#"{"protocol":"vnc","vncPort":5902}"#)
        );
    }

    #[test]
    fn host_status_probe_port_keeps_regular_host_port() {
        assert_eq!(3389, host_status_probe_port(3389, r#"{"protocol":"rdp"}"#));
    }

    #[test]
    fn json_secret_is_stored_in_vault_and_replaced_with_placeholder() {
        let mut stored = Vec::new();
        let protected = store_json_secret_for_save(
            "host-a",
            Some(r#"{"protocol":"vnc","vncPassword":"secret"}"#.to_string()),
            "vncPassword",
            |host_id, secret| {
                stored.push((host_id.to_string(), secret.to_string()));
                Ok(())
            },
        )
        .expect("protect settings");

        let parsed: serde_json::Value = serde_json::from_str(&protected).expect("json");
        assert_eq!("vnc", parsed["protocol"]);
        assert_eq!(SECRET_PLACEHOLDER, parsed["vncPassword"]);
        assert_eq!(vec![("host-a".to_string(), "secret".to_string())], stored);
    }

    #[test]
    fn json_secret_placeholder_is_preserved_without_rewriting_vault() {
        let mut calls = 0;
        let protected = store_json_secret_for_save(
            "host-a",
            Some(format!(
                r#"{{"enabled":true,"password":"{}"}}"#,
                SECRET_PLACEHOLDER
            )),
            "password",
            |_host_id, _secret| {
                calls += 1;
                Ok(())
            },
        )
        .expect("protect settings");

        let parsed: serde_json::Value = serde_json::from_str(&protected).expect("json");
        assert_eq!(SECRET_PLACEHOLDER, parsed["password"]);
        assert_eq!(0, calls);
    }

    #[test]
    fn json_secret_update_migrates_current_plaintext_when_incoming_is_placeholder() {
        let mut stored = Vec::new();
        let protected = stored_json_secret_for_update(
            "host-a",
            "代理密码",
            Some(r#"{"enabled":true,"password":"legacy-secret"}"#.to_string()),
            Some(format!(
                r#"{{"enabled":true,"password":"{}"}}"#,
                SECRET_PLACEHOLDER
            )),
            "password",
            |host_id, secret| {
                stored.push((host_id.to_string(), secret.to_string()));
                Ok(())
            },
            |_host_id| Err(ops_core::keychain::SecretError::Missing),
        )
        .expect("protect settings");

        let parsed: serde_json::Value = serde_json::from_str(&protected).expect("json");
        assert_eq!(SECRET_PLACEHOLDER, parsed["password"]);
        assert_eq!(
            vec![("host-a".to_string(), "legacy-secret".to_string())],
            stored
        );
    }

    #[test]
    fn json_secret_update_rejects_placeholder_when_vault_entry_is_missing() {
        let error = stored_json_secret_for_update(
            "host-a",
            "代理密码",
            Some(format!(
                r#"{{"enabled":true,"password":"{}"}}"#,
                SECRET_PLACEHOLDER
            )),
            Some(format!(
                r#"{{"enabled":true,"password":"{}"}}"#,
                SECRET_PLACEHOLDER
            )),
            "password",
            |_host_id, _secret| Ok(()),
            |_host_id| Err(ops_core::keychain::SecretError::Missing),
        )
        .expect_err("missing vault entry should fail");

        assert!(error.contains("代理密码未在本地加密存储中找到"));
    }

    #[cfg(unix)]
    #[test]
    fn linux_monitor_awk_handles_large_cpu_counters_and_colon_attached_net_dev() {
        // 超过 i32::MAX 的 /proc/stat 计数值（旧 %d 在 mawk 下会溢出为负数），并附带 guest/guest_nice
        let stat_line =
            "cpu 3000000000 100 500000000 4000000000 200 300 400 500 999999999 888888888\n";
        let cpu_out = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "awk '{t=0; for(i=2;i<=9&&i<=NF;i++) t+=$i; u=t-$5-$6; printf \"%.0f %.0f\\n\", u, t}'",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child.stdin.take().unwrap().write_all(stat_line.as_bytes())?;
                child.wait_with_output()
            })
            .unwrap();
        let cpu_text = String::from_utf8(cpu_out.stdout).unwrap();
        let nums: Vec<u64> = cpu_text
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        let expected_total: u64 = 3000000000 + 100 + 500000000 + 4000000000 + 200 + 300 + 400 + 500;
        let expected_used: u64 = expected_total - 4000000000 - 200;
        assert_eq!(nums, vec![expected_used, expected_total]);

        // /proc/net/dev 冒号紧贴 RX 字节（无空格粘连）
        let net_data = "Inter-| Receive\n lo:100 1 0 0 0 0 0 0 200 1\neth0:123456789012 10 0 0 0 0 0 0 987654321098 20\n";
        let net_out = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "awk '/:/ {sub(/:/, \" \"); if ($1 != \"lo\") print $1, $2, $10}'",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child.stdin.take().unwrap().write_all(net_data.as_bytes())?;
                child.wait_with_output()
            })
            .unwrap();
        let net_text = String::from_utf8(net_out.stdout).unwrap();
        let parsed = parse_networks(&net_text.lines().collect::<Vec<_>>());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].interface, "eth0");
        assert_eq!(parsed[0].rx_bytes, 123456789012);
        assert_eq!(parsed[0].tx_bytes, 987654321098);
    }
}
