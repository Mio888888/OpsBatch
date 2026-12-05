use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs as std_fs;
use std::path::PathBuf;

use crate::ssh::SshConnectionRegistry;
use ops_core::db::Database;
use ops_core::security::SECRET_PLACEHOLDER;

// ---------------------------------------------------------------------------
// SSH config parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshConfigEntry {
    pub host_alias: String,
    pub hostname: Option<String>,
    pub port: u16,
    pub user: String,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
}
pub fn parse_ssh_config() -> Result<Vec<SshConfigEntry>, String> {
    let home = dirs_home_dir()?;
    let config_path = home.join(".ssh").join("config");

    if !config_path.exists() {
        return Ok(vec![]);
    }

    let content =
        std_fs::read_to_string(&config_path).map_err(|e| format!("读取 SSH config 失败: {}", e))?;

    Ok(parse_ssh_config_content(&content))
}

fn dirs_home_dir() -> Result<PathBuf, String> {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home));
        }
    }
    #[cfg(target_os = "windows")]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return Ok(PathBuf::from(profile));
        }
    }
    #[cfg(target_os = "windows")]
    if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        let combined = format!("{}{}", drive, path);
        if !combined.is_empty() {
            return Ok(PathBuf::from(combined));
        }
    }
    // Unix 兜底路径
    Ok(PathBuf::from("/").join(
        std::env::var("USER")
            .map(|u| format!("home/{}", u))
            .unwrap_or_else(|_| "root".to_string()),
    ))
}

fn parse_ssh_config_content(content: &str) -> Vec<SshConfigEntry> {
    let mut entries = Vec::new();
    let mut current: Option<SshConfigEntry> = None;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let (key, value) = if let Some(pos) = line.find(char::is_whitespace) {
            (&line[..pos], line[pos..].trim())
        } else if let Some(pos) = line.find('=') {
            (&line[..pos], line[pos + 1..].trim())
        } else {
            continue;
        };

        let key_lower = key.to_lowercase();

        match key_lower.as_str() {
            "host" => {
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
                // Skip wildcard/pattern hosts
                if value.contains('*') || value.contains('?') {
                    continue;
                }
                current = Some(SshConfigEntry {
                    host_alias: value.to_string(),
                    hostname: None,
                    port: 22,
                    user: String::new(),
                    identity_file: None,
                    proxy_jump: None,
                });
            }
            "hostname" => {
                if let Some(ref mut entry) = current {
                    entry.hostname = Some(value.to_string());
                }
            }
            "port" => {
                if let Some(ref mut entry) = current {
                    entry.port = value.parse().unwrap_or(22);
                }
            }
            "user" => {
                if let Some(ref mut entry) = current {
                    entry.user = value.to_string();
                }
            }
            "identityfile" => {
                if let Some(ref mut entry) = current {
                    // 使用跨平台 home_dir 解析 ~/ 前缀
                    let path = if value.starts_with("~/") {
                        dirs_home_dir()
                            .map(|home| home.join(&value[2..]).to_string_lossy().to_string())
                            .unwrap_or_else(|_| value.to_string())
                    } else {
                        value.to_string()
                    };
                    entry.identity_file = Some(path);
                }
            }
            "proxyjump" => {
                if let Some(ref mut entry) = current {
                    entry.proxy_jump = Some(value.to_string());
                }
            }
            _ => {}
        }
    }

    if let Some(entry) = current.take() {
        entries.push(entry);
    }

    entries
}

// ---------------------------------------------------------------------------
// Jump chain resolution (Dijkstra shortest path)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JumpTopologyNode {
    pub id: String,
    pub name: String,
    pub ip: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JumpTopologyEdge {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JumpTopology {
    pub nodes: Vec<JumpTopologyNode>,
    pub edges: Vec<JumpTopologyEdge>,
}

/// 跳板拓扑图：(节点列表, 主机ID -> 下游主机ID列表 的邻接表)
type TopologyGraph = (Vec<JumpTopologyNode>, HashMap<String, Vec<String>>);

/// Validate that a host's explicit jump chain does not loop onto itself or contain duplicates.
pub(crate) fn validate_jump_chain_acyclic(host_id: &str, chain: &[String]) -> Result<(), String> {
    let mut seen = HashSet::with_capacity(chain.len() + 1);
    seen.insert(host_id);
    for hop in chain {
        if !seen.insert(hop.as_str()) {
            return Err(format!("跳板链路存在环路或重复节点: {}", hop));
        }
    }
    Ok(())
}

/// Detect any cycle in a directed adjacency graph using 3-color DFS.
fn has_directed_cycle(adjacency: &HashMap<String, Vec<String>>) -> bool {
    // 0 = unvisited, 1 = visiting, 2 = visited
    let mut state: HashMap<&str, u8> = HashMap::new();
    fn dfs<'a>(
        node: &'a str,
        adjacency: &'a HashMap<String, Vec<String>>,
        state: &mut HashMap<&'a str, u8>,
    ) -> bool {
        state.insert(node, 1);
        if let Some(neighbors) = adjacency.get(node) {
            for next in neighbors {
                match state.get(next.as_str()).copied().unwrap_or(0) {
                    1 => return true,
                    0 if dfs(next.as_str(), adjacency, state) => return true,
                    _ => {}
                }
            }
        }
        state.insert(node, 2);
        false
    }
    for node in adjacency.keys() {
        if state.get(node.as_str()).copied().unwrap_or(0) == 0
            && dfs(node.as_str(), adjacency, &mut state)
        {
            return true;
        }
    }
    false
}

/// Build a directed jump topology graph from all hosts' jump_chain fields.
fn build_topology(db: &Database) -> Result<TopologyGraph, String> {
    let rows = {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT id, name, ip, jump_chain FROM hosts")
            .map_err(|e| e.to_string())?;

        let rows: Vec<(String, String, String, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, Option<String>>(3)?
                        .unwrap_or_else(|| "[]".to_string()),
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(stmt);
        drop(conn);
        rows
    };

    let mut nodes = Vec::new();
    let mut adjacency: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen_edges: HashSet<(String, String)> = HashSet::new();

    for (id, name, ip, jump_chain_json) in &rows {
        nodes.push(JumpTopologyNode {
            id: id.clone(),
            name: name.clone(),
            ip: ip.clone(),
        });

        let chain: Vec<String> = serde_json::from_str(jump_chain_json).unwrap_or_default();
        let mut path_segments = chain;
        path_segments.push(id.clone());

        // Directed edges only: jump_host -> next_hop -> target (never reverse).
        for i in 0..path_segments.len().saturating_sub(1) {
            let from = path_segments[i].clone();
            let to = path_segments[i + 1].clone();
            if from == to {
                continue;
            }
            if seen_edges.insert((from.clone(), to.clone())) {
                adjacency.entry(from).or_default().push(to);
            }
        }
    }

    Ok((nodes, adjacency))
}
pub fn get_jump_topology(db: &Database) -> Result<JumpTopology, String> {
    let (nodes, adjacency) = build_topology(db)?;

    let mut edges = Vec::new();
    let mut seen = HashSet::new();
    for (from, tos) in &adjacency {
        for to in tos {
            let key = format!("{}->{}", from, to);
            if seen.insert(key) {
                edges.push(JumpTopologyEdge {
                    from: from.clone(),
                    to: to.clone(),
                });
            }
        }
    }

    Ok(JumpTopology { nodes, edges })
}

/// 仅对目标主机 `host_id` 的相关可达子图做有向环检测，避免全库其他无关主机配错成环阻塞正常连接。
fn subgraph_has_cycle_for(
    target_id: &str,
    explicit_chain: &[String],
    adjacency: &HashMap<String, Vec<String>>,
) -> bool {
    let mut rev: HashMap<String, Vec<String>> = HashMap::new();
    for (from, tos) in adjacency {
        for to in tos {
            rev.entry(to.clone()).or_default().push(from.clone());
        }
    }
    let mut relevant: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    relevant.insert(target_id.to_string());
    queue.push_back(target_id.to_string());
    for hop in explicit_chain {
        if relevant.insert(hop.clone()) {
            queue.push_back(hop.clone());
        }
    }
    while let Some(cur) = queue.pop_front() {
        if let Some(parents) = rev.get(&cur) {
            for p in parents {
                if relevant.insert(p.clone()) {
                    queue.push_back(p.clone());
                }
            }
        }
    }

    let mut sub_adj: HashMap<String, Vec<String>> = HashMap::new();
    for node in &relevant {
        if let Some(neighbors) = adjacency.get(node) {
            let filtered: Vec<String> = neighbors
                .iter()
                .filter(|n| relevant.contains(*n))
                .cloned()
                .collect();
            if !filtered.is_empty() {
                sub_adj.insert(node.clone(), filtered);
            }
        }
    }
    has_directed_cycle(&sub_adj)
}

/// Shortest directed path from directly reachable hosts to target host, rejecting cycles.
pub fn resolve_jump_chain(db: &Database, host_id: String) -> Result<Vec<String>, String> {
    // First check if the host already has an explicit jump_chain
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let existing_chain: Option<String> = conn
        .query_row(
            "SELECT jump_chain FROM hosts WHERE id=?1",
            params![host_id],
            |row| row.get(0),
        )
        .ok();
    drop(conn);

    if let Some(chain_json) = existing_chain {
        let chain: Vec<String> = serde_json::from_str(&chain_json).unwrap_or_default();
        if !chain.is_empty() {
            validate_jump_chain_acyclic(&host_id, &chain)?;
            let (_, adjacency) = build_topology(db)?;
            if subgraph_has_cycle_for(&host_id, &chain, &adjacency) {
                return Err("跳板拓扑存在循环路由，请检查各主机的 jump_chain 配置".to_string());
            }
            return Ok(chain);
        }
    }

    // Try to find a path using the directed acyclic topology graph
    let (_, adjacency) = build_topology(db)?;
    if subgraph_has_cycle_for(&host_id, &[], &adjacency) {
        return Err("跳板拓扑存在循环路由，请检查各主机的 jump_chain 配置".to_string());
    }

    // BFS from all directly reachable hosts (hosts with empty jump_chain, meaning client can reach them directly)
    let client_reachable = {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT id FROM hosts WHERE jump_chain = '[]' OR jump_chain IS NULL")
            .map_err(|e| e.to_string())?;
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);
        drop(conn);
        ids
    };

    // BFS from client-reachable nodes to find shortest path to host_id
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, Vec<String>)> = VecDeque::new();

    for id in &client_reachable {
        if id == &host_id {
            return Ok(vec![]); // Target is directly reachable
        }
        visited.insert(id.clone());
        queue.push_back((id.clone(), vec![id.clone()]));
    }

    while let Some((current, path)) = queue.pop_front() {
        if let Some(neighbors) = adjacency.get(&current) {
            for neighbor in neighbors {
                if neighbor == &host_id {
                    return Ok(path);
                }
                if !visited.contains(neighbor) {
                    visited.insert(neighbor.clone());
                    let mut new_path = path.clone();
                    new_path.push(neighbor.clone());
                    queue.push_back((neighbor.clone(), new_path));
                }
            }
        }
    }

    Ok(vec![]) // No path found, treat as direct connection
}

// ---------------------------------------------------------------------------
// Cascade disconnect
// ---------------------------------------------------------------------------
pub fn cascade_disconnect(
    pool: &SshConnectionRegistry,
    db: &Database,
    jump_host_id: String,
) -> Result<Vec<String>, String> {
    let downstream = {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT id, jump_chain FROM hosts")
            .map_err(|e| e.to_string())?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?
                        .unwrap_or_else(|| "[]".to_string()),
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(stmt);
        drop(conn);

        let mut result = Vec::new();
        for (host_id, chain_json) in &rows {
            let chain: Vec<String> = serde_json::from_str(chain_json).unwrap_or_default();
            if chain.contains(&jump_host_id) {
                result.push(host_id.clone());
            }
        }
        result
    };

    // Disconnect all downstream hosts (both direct and jump-keyed pooled entries)
    let mut disconnected: Vec<String> = Vec::new();
    let removed_by_route = pool.remove_connections_for_host(&jump_host_id);
    for host_id in &downstream {
        let matched_route = removed_by_route
            .iter()
            .any(|k| k == host_id || k.starts_with(&format!("{}:jump:", host_id)));
        let removed_direct = !pool.remove_connections_for_host(host_id).is_empty();
        if matched_route || removed_direct {
            disconnected.push(host_id.clone());
        }
    }

    Ok(disconnected)
}

fn read_ssh_identity_file_safely(path: &str) -> Option<String> {
    let home = dirs_home_dir().ok()?;
    let ssh_dir = std_fs::canonicalize(home.join(".ssh")).ok()?;
    let candidate = std_fs::canonicalize(path).ok()?;
    if !candidate.starts_with(&ssh_dir) {
        return None;
    }
    std_fs::read_to_string(candidate).ok()
}

// ---------------------------------------------------------------------------
// Import SSH config entries as hosts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct ImportSshConfigRequest {
    pub entries: Vec<SshConfigEntry>,
    pub group_id: Option<String>,
}
struct SshConfigKeyGuard(Vec<String>);

impl Drop for SshConfigKeyGuard {
    fn drop(&mut self) {
        for kid in &self.0 {
            let _ = ops_core::keychain::delete_host_private_key(kid);
        }
    }
}

fn parse_jump_token_host(raw: &str) -> &str {
    let without_user = raw.rsplit_once('@').map(|(_, host)| host).unwrap_or(raw);
    if let Some(rest) = without_user.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &rest[..end];
        }
    }
    if let Some((host, port)) = without_user.rsplit_once(':') {
        if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
            return host;
        }
    }
    without_user
}

pub fn import_ssh_config_hosts(
    db: &Database,
    request: ImportSshConfigRequest,
) -> Result<Vec<String>, String> {
    let mut conn = db.pool.get().map_err(|e| e.to_string())?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;

    // 读取已有主机索引（name / ip -> UUID）并预先为本次待导入条目分配 UUID，使 ProxyJump 别名映射为标准主机 ID
    let mut alias_to_id: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = tx
            .prepare("SELECT id, name, ip FROM hosts")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (id, name, ip) = row.map_err(|e| e.to_string())?;
            alias_to_id.entry(name).or_insert_with(|| id.clone());
            alias_to_id.entry(ip).or_insert(id);
        }
    }

    let entry_ids: Vec<String> = (0..request.entries.len())
        .map(|_| uuid::Uuid::new_v4().to_string())
        .collect();
    for (entry, id) in request.entries.iter().zip(entry_ids.iter()) {
        alias_to_id.insert(entry.host_alias.clone(), id.clone());
        if let Some(ref hn) = entry.hostname {
            alias_to_id.entry(hn.clone()).or_insert_with(|| id.clone());
        }
    }

    let mut imported_ids = Vec::new();
    let mut key_guard = SshConfigKeyGuard(Vec::new());

    for (entry, id) in request.entries.iter().zip(entry_ids.iter()) {
        let hostname = entry.hostname.as_deref().unwrap_or(&entry.host_alias);

        let mut jump_uuids = Vec::new();
        if let Some(ref raw_jump) = entry.proxy_jump {
            for token in raw_jump.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let target_id = alias_to_id
                    .get(token)
                    .or_else(|| alias_to_id.get(parse_jump_token_host(token)))
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "导入 {} 失败：跳板机 '{}' 未在配置或已有主机中找到",
                            entry.host_alias, token
                        )
                    })?;
                jump_uuids.push(target_id);
            }
            validate_jump_chain_acyclic(id, &jump_uuids)?;
        }
        let jump_chain = serde_json::to_string(&jump_uuids).unwrap_or_else(|_| "[]".to_string());

        // Only read identity files inside ~/.ssh and persist them into keychain (never plaintext in DB).
        let private_key_plain = entry
            .identity_file
            .as_deref()
            .and_then(read_ssh_identity_file_safely);

        let (auth_type, stored_private_key) = match private_key_plain {
            Some(key_content) if !key_content.is_empty() => {
                ops_core::keychain::store_host_private_key(id, &key_content)?;
                key_guard.0.push(id.clone());
                ("key", Some(SECRET_PLACEHOLDER.to_string()))
            }
            _ => ("password", None),
        };

        let affected = tx
            .execute(
                "INSERT OR IGNORE INTO hosts (id, name, ip, port, auth_type, username, password, private_key, os, tags, group_id, remark, status, jump_chain) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    id,
                    entry.host_alias,
                    hostname,
                    entry.port,
                    auth_type,
                    entry.user,
                    None::<String>, // password
                    stored_private_key,
                    "linux",
                    "[]",
                    request.group_id,
                    "",
                    "unknown",
                    jump_chain,
                ],
            )
            .map_err(|e| format!("导入 {} 失败: {}", entry.host_alias, e))?;

        if affected == 0 {
            if key_guard.0.last().is_some_and(|last| last == id) {
                key_guard.0.pop();
                let _ = ops_core::keychain::delete_host_private_key(id);
            }
        } else {
            imported_ids.push(id.clone());
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    key_guard.0.clear();

    Ok(imported_ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directed_topology_rejects_cycles_and_does_not_route_backwards() {
        let core = ops_core::Core::open_temp("proxyjump-dag").unwrap();
        let conn = core.db.pool.get().unwrap();
        conn.execute(
            "INSERT INTO hosts (id, name, ip, jump_chain) VALUES ('a', 'a', '10.0.0.1', '[]')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO hosts (id, name, ip, jump_chain) VALUES ('b', 'b', '10.0.0.2', '[\"a\"]')",
            [],
        )
        .unwrap();
        let topo = get_jump_topology(&core.db).unwrap();
        assert_eq!(topo.edges.len(), 1);
        assert_eq!(topo.edges[0].from, "a");
        assert_eq!(topo.edges[0].to, "b");

        // Introduce cycle a -> b -> a
        conn.execute("UPDATE hosts SET jump_chain = '[\"b\"]' WHERE id = 'a'", [])
            .unwrap();
        drop(conn);
        assert!(resolve_jump_chain(&core.db, "b".into()).is_err());
    }
}
