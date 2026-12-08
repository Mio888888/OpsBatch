use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

use crate::ssh::SshConnectionRegistry;
use ops_core::db::Database;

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
