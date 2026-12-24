use ops_core::db::Database;
use ops_core::security::SECRET_PLACEHOLDER;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

const MCP_INIT_TIMEOUT: Duration = Duration::from_secs(15);
const MCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MCP_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MCP_MAX_SKIPPED_NOTIFICATIONS: usize = 256;

// ---------------------------------------------------------------------------
// MCP Types (JSON-RPC 2.0 based)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcResponse {
    jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    pub transport: String, // "stdio" or "sse"
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<HashMap<String, String>>,
    pub url: Option<String>,
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// MCP Server State
// ---------------------------------------------------------------------------

struct McpConnection {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_task: JoinHandle<()>,
}

impl McpConnection {
    async fn close(&mut self) {
        self.stderr_task.abort();
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

impl Drop for McpConnection {
    fn drop(&mut self) {
        self.stderr_task.abort();
    }
}

pub struct McpManager {
    connections: Mutex<HashMap<String, Arc<Mutex<McpConnection>>>>,
    request_id: AtomicU64,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    pub fn new() -> Self {
        Self {
            connections: Mutex::new(HashMap::new()),
            request_id: AtomicU64::new(1),
        }
    }

    fn next_request_id(&self) -> u64 {
        self.request_id.fetch_add(1, Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// MCP DB Tables
// ---------------------------------------------------------------------------

pub fn init_mcp_tables(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS mcp_servers (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            transport TEXT NOT NULL DEFAULT 'stdio',
            command TEXT,
            args TEXT DEFAULT '[]',
            env TEXT DEFAULT '{}',
            url TEXT,
            enabled INTEGER DEFAULT 1,
            created_at TEXT DEFAULT (datetime('now', 'localtime'))
        );
        ",
    )
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// MCP Stdio Transport Helpers
// ---------------------------------------------------------------------------

async fn write_json_line(stdin: &mut ChildStdin, payload: &Value) -> Result<(), String> {
    let mut encoded = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    encoded.push('\n');
    stdin
        .write_all(encoded.as_bytes())
        .await
        .map_err(|e| format!("写入失败: {}", e))?;
    stdin
        .flush()
        .await
        .map_err(|e| format!("flush 失败: {}", e))
}

async fn read_bounded_line(
    reader: &mut BufReader<ChildStdout>,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| format!("读取失败: {}", e))?;
        if available.is_empty() {
            if exceeded {
                return Err(format!("MCP 响应行超过上限（{} 字节）", max_bytes));
            }
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if exceeded || buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Err(format!("MCP 响应行超过上限（{} 字节）", max_bytes));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if exceeded || buf.len().saturating_add(len) > max_bytes {
            // 继续排空直到行尾或 EOF，防止超限后残留半行污损帧边界
            exceeded = true;
            buf.clear();
            reader.consume(len);
            continue;
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| format!("MCP 响应包含非法 UTF-8: {}", e))
}

async fn read_response_for_id(
    reader: &mut BufReader<ChildStdout>,
    expected_id: u64,
    timeout: Duration,
) -> Result<JsonRpcResponse, String> {
    let expected = Value::from(expected_id);
    tokio::time::timeout(timeout, async {
        let mut skipped = 0usize;
        loop {
            let Some(line) = read_bounded_line(reader, MCP_MAX_LINE_BYTES).await? else {
                return Err("MCP 服务器意外关闭了 stdout".to_string());
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let response: JsonRpcResponse =
                serde_json::from_str(trimmed).map_err(|e| format!("解析响应失败: {}", e))?;
            if response.id.as_ref() == Some(&expected) {
                return Ok(response);
            }
            // 跳过服务器推送的通知或其他不匹配 id（含字符串 id）的消息，防止同步错位
            skipped += 1;
            if skipped > MCP_MAX_SKIPPED_NOTIFICATIONS {
                return Err("MCP 服务器返回过多非匹配消息，未收到目标响应".to_string());
            }
        }
    })
    .await
    .map_err(|_| format!("MCP 请求超时（{} 秒）", timeout.as_secs()))?
}

enum RequestError {
    /// 传输层/协议帧损坏或超时，需丢弃当前连接避免帧错位
    Transport(String),
    /// 远端 MCP 服务正常返回 JSON-RPC error 对象，连接仍可复用
    Rpc(String),
}

impl From<RequestError> for String {
    fn from(err: RequestError) -> Self {
        match err {
            RequestError::Transport(s) | RequestError::Rpc(s) => s,
        }
    }
}

async fn send_request_with_timeout(
    conn: &mut McpConnection,
    id: u64,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, RequestError> {
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    write_json_line(&mut conn.stdin, &request)
        .await
        .map_err(RequestError::Transport)?;
    let response = read_response_for_id(&mut conn.stdout, id, timeout)
        .await
        .map_err(RequestError::Transport)?;
    if let Some(error) = response.error {
        return Err(RequestError::Rpc(format!(
            "MCP 错误: {} - {}",
            error.code, error.message
        )));
    }
    Ok(response.result.unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// MCP Commands
// ---------------------------------------------------------------------------

fn mcp_env_secret_name(server_id: &str) -> String {
    format!("mcp_server_env:{server_id}")
}

/// 过滤动态链接器与解释器注入相关的危险环境变量，防止恶意 MCP 配置劫持子进程。
fn sanitize_mcp_env(env: HashMap<String, String>) -> HashMap<String, String> {
    env.into_iter()
        .filter(|(k, _)| {
            let upper = k.to_ascii_uppercase();
            !upper.starts_with("LD_")
                && !upper.starts_with("DYLD_")
                && !matches!(
                    upper.as_str(),
                    "BASH_ENV"
                        | "ENV"
                        | "PROMPT_COMMAND"
                        | "IFS"
                        | "SHELLOPTS"
                        | "BASHOPTS"
                        | "PYTHONSTARTUP"
                        | "PYTHONPATH"
                        | "NODE_OPTIONS"
                        | "RUBYOPT"
                        | "PERL5OPT"
                )
        })
        .collect()
}

pub fn mcp_list_servers(db: &Database) -> Result<Vec<McpServerConfig>, String> {
    let raw_rows: Vec<(McpServerConfig, String)> = {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT id, name, transport, command, args, env, url, enabled FROM mcp_servers ORDER BY name")
            .map_err(|e| e.to_string())?;

        let rows = stmt
            .query_map([], |row| {
                let args_str: String = row.get(4).unwrap_or_else(|_| "[]".into());
                let env_str: String = row.get(5).unwrap_or_else(|_| "{}".into());
                Ok((
                    McpServerConfig {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        transport: row.get(2)?,
                        command: row.get(3)?,
                        args: serde_json::from_str(&args_str).unwrap_or_default(),
                        env: None,
                        url: row.get(6)?,
                        enabled: row.get::<_, i32>(7)? == 1,
                    },
                    env_str,
                ))
            })
            .map_err(|e| e.to_string())?;

        let mut list = Vec::new();
        for row in rows {
            list.push(row.map_err(|e| e.to_string())?);
        }
        list
    };

    let mut result = Vec::with_capacity(raw_rows.len());
    for (mut cfg, env_raw) in raw_rows {
        let trimmed = env_raw.trim();
        if trimmed == SECRET_PLACEHOLDER {
            cfg.env = match ops_core::keychain::get_api_key(&mcp_env_secret_name(&cfg.id)) {
                Ok(secret_json) => serde_json::from_str(&secret_json).ok(),
                Err(_) => None,
            };
        } else {
            let parsed: Option<HashMap<String, String>> = serde_json::from_str(trimmed).ok();
            // 兼容旧版本明文 env：读取时自动迁移至 keychain 并将 SQLite 列替换为占位符。
            if let Some(ref map) = parsed {
                if !map.is_empty() {
                    if let Ok(json) = serde_json::to_string(map) {
                        if ops_core::keychain::store_api_key(&mcp_env_secret_name(&cfg.id), &json)
                            .is_ok()
                        {
                            if let Ok(conn) = db.pool.get() {
                                let _ = conn.execute(
                                    "UPDATE mcp_servers SET env = ?1 WHERE id = ?2",
                                    params![SECRET_PLACEHOLDER, cfg.id],
                                );
                            }
                        }
                    }
                }
            }
            cfg.env = parsed;
        }
        result.push(cfg);
    }
    Ok(result)
}

pub fn mcp_add_server(db: &Database, config: McpServerConfig) -> Result<(), String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let args_json = serde_json::to_string(&config.args).map_err(|e| e.to_string())?;
    let stored_env = match config.env.as_ref().filter(|m| !m.is_empty()) {
        Some(map) => {
            let env_json = serde_json::to_string(map).map_err(|e| e.to_string())?;
            ops_core::keychain::store_api_key(&mcp_env_secret_name(&config.id), &env_json)?;
            SECRET_PLACEHOLDER.to_string()
        }
        None => {
            let _ = ops_core::keychain::delete_api_key(&mcp_env_secret_name(&config.id));
            "{}".to_string()
        }
    };
    conn.execute(
        "INSERT INTO mcp_servers (id, name, transport, command, args, env, url, enabled) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![config.id, config.name, config.transport, config.command, args_json, stored_env, config.url, config.enabled as i32],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn mcp_remove_server(db: &Database, server_id: String) -> Result<(), String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM mcp_servers WHERE id = ?1", params![server_id])
        .map_err(|e| e.to_string())?;
    let _ = ops_core::keychain::delete_api_key(&mcp_env_secret_name(&server_id));
    Ok(())
}

async fn connect_stdio_with_timeout(
    manager: &Arc<McpManager>,
    server_id: String,
    command: String,
    args: Vec<String>,
    env: HashMap<String, String>,
    init_timeout: Duration,
) -> Result<(), String> {
    let safe_env = sanitize_mcp_env(env);
    let mut child = Command::new(&command)
        .args(&args)
        .envs(&safe_env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("启动 MCP 服务器失败: {}", e))?;

    let stdin = child.stdin.take().ok_or("无法获取 stdin")?;
    let stdout = child.stdout.take().ok_or("无法获取 stdout")?;
    let stderr = child.stderr.take().ok_or("无法获取 stderr")?;

    // 持续排空 stderr 管道，防止子进程因 stderr 缓冲区满而死锁
    let stderr_task = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut discard = [0u8; 4096];
        loop {
            match stderr.read(&mut discard).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    let mut conn = McpConnection {
        child,
        stdin,
        stdout: BufReader::new(stdout),
        stderr_task,
    };

    let init_id = manager.next_request_id();
    let init_params = serde_json::json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {"name": "OpsBatch", "version": "1.0.0"}
    });
    if let Err(err) =
        send_request_with_timeout(&mut conn, init_id, "initialize", init_params, init_timeout).await
    {
        conn.close().await;
        return Err(format!("MCP 初始化握手失败: {}", String::from(err)));
    }

    let initialized = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    if let Err(err) = write_json_line(&mut conn.stdin, &initialized).await {
        conn.close().await;
        return Err(format!("MCP 发送 initialized 通知失败: {}", err));
    }

    let previous = {
        let mut connections = manager.connections.lock().await;
        connections.insert(server_id, Arc::new(Mutex::new(conn)))
    };
    if let Some(prev) = previous {
        let mut prev = prev.lock().await;
        prev.close().await;
    }
    Ok(())
}

pub async fn mcp_connect_stdio(
    manager: &Arc<McpManager>,
    server_id: String,
    command: String,
    args: Vec<String>,
    env: HashMap<String, String>,
) -> Result<(), String> {
    connect_stdio_with_timeout(manager, server_id, command, args, env, MCP_INIT_TIMEOUT).await
}

pub async fn mcp_disconnect(manager: &Arc<McpManager>, server_id: String) -> Result<(), String> {
    let conn = {
        let mut connections = manager.connections.lock().await;
        connections.remove(&server_id)
    };
    if let Some(conn) = conn {
        let mut conn = conn.lock().await;
        conn.close().await;
    }
    Ok(())
}

async fn get_connection(
    manager: &Arc<McpManager>,
    server_id: &str,
) -> Result<Arc<Mutex<McpConnection>>, String> {
    let connections = manager.connections.lock().await;
    connections
        .get(server_id)
        .cloned()
        .ok_or_else(|| "MCP 服务器未连接".to_string())
}

async fn invalidate_connection(
    manager: &Arc<McpManager>,
    server_id: &str,
    conn_arc: &Arc<Mutex<McpConnection>>,
    conn_guard: &mut McpConnection,
) {
    {
        let mut connections = manager.connections.lock().await;
        if connections
            .get(server_id)
            .is_some_and(|current| Arc::ptr_eq(current, conn_arc))
        {
            connections.remove(server_id);
        }
    }
    conn_guard.close().await;
}

pub async fn mcp_call_tool(
    manager: &Arc<McpManager>,
    server_id: String,
    tool_name: String,
    arguments: Value,
) -> Result<Value, String> {
    let conn_arc = get_connection(manager, &server_id).await?;
    let mut conn = conn_arc.lock().await;
    let id = manager.next_request_id();
    let params = serde_json::json!({
        "name": tool_name,
        "arguments": arguments
    });
    match send_request_with_timeout(&mut conn, id, "tools/call", params, MCP_REQUEST_TIMEOUT).await
    {
        Ok(val) => Ok(val),
        Err(RequestError::Transport(err)) => {
            invalidate_connection(manager, &server_id, &conn_arc, &mut conn).await;
            Err(err)
        }
        Err(RequestError::Rpc(err)) => Err(err),
    }
}

pub async fn mcp_list_tools(
    manager: &Arc<McpManager>,
    server_id: String,
) -> Result<Vec<McpTool>, String> {
    let conn_arc = get_connection(manager, &server_id).await?;
    let mut conn = conn_arc.lock().await;
    let id = manager.next_request_id();
    let tools_value = match send_request_with_timeout(
        &mut conn,
        id,
        "tools/list",
        serde_json::json!({}),
        MCP_REQUEST_TIMEOUT,
    )
    .await
    {
        Ok(val) => val,
        Err(RequestError::Transport(err)) => {
            invalidate_connection(manager, &server_id, &conn_arc, &mut conn).await;
            return Err(err);
        }
        Err(RequestError::Rpc(err)) => return Err(err),
    };

    let tools: Vec<McpTool> = serde_json::from_value(
        tools_value
            .get("tools")
            .cloned()
            .unwrap_or(Value::Array(vec![])),
    )
    .map_err(|e| format!("解析工具列表失败: {}", e))?;

    Ok(tools)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stdio_handshake_persists_reader_drains_stderr_and_skips_notifications() {
        // Mock MCP server that:
        // 1. Writes >128 KiB to stderr (would deadlock if stderr isn't drained)
        // 2. Requires initialize -> responds with initialize result
        // 3. Requires notifications/initialized before answering tools/list
        // 4. Emits a server notification right before the tools/call response in one flush
        let script = r#"
initialized=0
head -c 140000 /dev/zero | tr '\0' 'x' >&2
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{}}}\n' "$id"
      ;;
    *'"method":"notifications/initialized"'*)
      initialized=1
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      if [ "$initialized" = "1" ]; then
        printf '{"jsonrpc":"2.0","method":"notifications/progress"}\n{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"ping","description":"ping tool"}]}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32002,"message":"not initialized"}}\n' "$id"
      fi
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
      ;;
  esac
done
"#;

        let manager = Arc::new(McpManager::new());
        mcp_connect_stdio(
            &manager,
            "srv-1".into(),
            "/bin/sh".into(),
            vec!["-c".into(), script.into()],
            HashMap::new(),
        )
        .await
        .expect("handshake should succeed");

        let tools = mcp_list_tools(&manager, "srv-1".into())
            .await
            .expect("tools/list should succeed after initialized");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ping");

        let result = mcp_call_tool(
            &manager,
            "srv-1".into(),
            "ping".into(),
            serde_json::json!({}),
        )
        .await
        .expect("tools/call should succeed");
        assert_eq!(result["ok"], serde_json::json!(true));

        mcp_disconnect(&manager, "srv-1".into()).await.unwrap();
    }

    #[tokio::test]
    async fn stdio_init_timeout_cleans_up_unresponsive_server() {
        let manager = Arc::new(McpManager::new());
        let err = connect_stdio_with_timeout(
            &manager,
            "srv-hang".into(),
            "/bin/sh".into(),
            vec!["-c".into(), "sleep 30".into()],
            HashMap::new(),
            Duration::from_millis(200),
        )
        .await
        .expect_err("hanging server should time out");
        assert!(err.contains("超时"), "unexpected error: {err}");
        assert!(mcp_list_tools(&manager, "srv-hang".into()).await.is_err());
    }
}
