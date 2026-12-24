//! Workflow data model (port of `stores/workflow.ts` + `components/nodeTypes.ts`). The JSON shapes are the ones the
//! Tauri build stored, so existing databases keep working.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasNode {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub config: String,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_width")]
    pub width: f64,
    #[serde(default = "default_height")]
    pub height: f64,
}

fn default_true() -> bool {
    true
}
fn default_width() -> f64 {
    160.0
}
fn default_height() -> f64 {
    56.0
}

impl CanvasNode {
    pub fn new(id: impl Into<String>, kind: &str, name: &str, config: &str) -> Self {
        Self {
            id: id.into(),
            kind: kind.into(),
            name: name.into(),
            config: config.into(),
            x: 0.0,
            y: 0.0,
            enabled: true,
            width: 160.0,
            height: 56.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    pub from_id: String,
    pub to_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_handle: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSettings {
    pub default_node_interval_seconds: f64,
}

impl Default for WorkflowSettings {
    fn default() -> Self {
        Self {
            default_node_interval_seconds: 0.0,
        }
    }
}

impl WorkflowSettings {
    fn normalized(self) -> Self {
        let v = self.default_node_interval_seconds;
        Self {
            default_node_interval_seconds: if v.is_finite() && v > 0.0 {
                v.clamp(0.0, 86_400.0)
            } else {
                0.0
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowPayload {
    pub nodes: Vec<CanvasNode>,
    pub settings: WorkflowSettings,
}

/// The `nodes` column holds either a bare node array (old builds) or `{nodes, settings}`.
pub fn parse_nodes_payload(raw: &str) -> Result<WorkflowPayload, String> {
    let raw = if raw.trim().is_empty() { "[]" } else { raw };
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    match value {
        serde_json::Value::Array(_) => Ok(WorkflowPayload {
            nodes: serde_json::from_value(value).map_err(|e| e.to_string())?,
            settings: WorkflowSettings::default(),
        }),
        serde_json::Value::Object(mut map) => {
            let nodes = match map.remove("nodes") {
                Some(v @ serde_json::Value::Array(_)) => {
                    serde_json::from_value(v).map_err(|e| e.to_string())?
                }
                _ => Vec::new(),
            };
            let settings = map
                .remove("settings")
                .and_then(|v| serde_json::from_value::<WorkflowSettings>(v).ok())
                .unwrap_or_default()
                .normalized();
            Ok(WorkflowPayload { nodes, settings })
        }
        _ => Ok(WorkflowPayload {
            nodes: Vec::new(),
            settings: WorkflowSettings::default(),
        }),
    }
}

pub fn stringify_nodes_payload(nodes: &[CanvasNode], settings: WorkflowSettings) -> String {
    serde_json::json!({ "nodes": nodes, "settings": settings.normalized() }).to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowRecord {
    pub id: String,
    pub name: String,
    pub description: String,
    pub nodes: Vec<CanvasNode>,
    pub connections: Vec<Connection>,
    pub settings: WorkflowSettings,
    pub status: WorkflowStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowStatus {
    Draft,
    Ready,
}

impl WorkflowStatus {
    pub fn parse(s: &str) -> Self {
        if s == "ready" {
            Self::Ready
        } else {
            Self::Draft
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Ready => "ready",
        }
    }
}

/// 收集所有**已启用**的 `selectHost` 节点所选主机 ID（去重，按首次出现顺序）。损坏的配置会被忽略。
pub fn collect_workflow_host_ids(nodes: &[CanvasNode]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for node in nodes.iter().filter(|n| n.enabled && n.kind == "selectHost") {
        let Ok(cfg) = serde_json::from_str::<serde_json::Value>(if node.config.is_empty() {
            "{}"
        } else {
            &node.config
        }) else {
            continue;
        };
        if let Some(list) = cfg.get("hostIds").and_then(|v| v.as_array()) {
            for id in list
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                if !ids.iter().any(|x| x == id) {
                    ids.push(id.to_string());
                }
            }
        }
    }
    ids
}

/// 判断工作流中是否包含已启用的纯手动 `cloudAction` 节点（`useSelectedHosts == false`）。
/// 这类节点无需依赖 `selectHost` 即可直接执行。
pub fn has_manual_cloud_action(nodes: &[CanvasNode]) -> bool {
    nodes.iter().any(|n| {
        n.enabled
            && n.kind == "cloudAction"
            && CloudActionConfig::parse(&n.config)
                .map(|cfg| !cfg.use_selected_hosts)
                .unwrap_or(false)
    })
}

/// 判断工作流是否具备可执行的入口目标（存在已启用 `selectHost` 主机或纯手动 `cloudAction` 节点）。
pub fn has_executable_target(nodes: &[CanvasNode]) -> bool {
    !collect_workflow_host_ids(nodes).is_empty() || has_manual_cloud_action(nodes)
}

pub struct NodeTypeEntry {
    pub value: &'static str,
    pub label_key: &'static str,
    pub fallback_label: &'static str,
    pub color: u32,
}

pub struct NodeGroup {
    pub label_key: &'static str,
    pub fallback_label: &'static str,
    pub types: &'static [NodeTypeEntry],
}

const fn nt(
    value: &'static str,
    label_key: &'static str,
    fallback_label: &'static str,
    color: u32,
) -> NodeTypeEntry {
    NodeTypeEntry {
        value,
        label_key,
        fallback_label,
        color,
    }
}

pub static NODE_GROUPS: &[NodeGroup] = &[
    NodeGroup {
        label_key: "nodePalette.flowControl",
        fallback_label: "流程控制",
        types: &[
            nt("start", "nodePalette.start", "开始", 0x52c41a),
            nt("end", "nodePalette.end", "结束", 0xff4d4f),
        ],
    },
    NodeGroup {
        label_key: "nodePalette.target",
        fallback_label: "目标",
        types: &[nt(
            "selectHost",
            "nodePalette.selectHost",
            "选择主机",
            0x1677ff,
        )],
    },
    NodeGroup {
        label_key: "nodePalette.executeOps",
        fallback_label: "执行操作",
        types: &[
            nt(
                "command",
                "nodePalette.executeCommand",
                "执行命令",
                0x1677ff,
            ),
            nt("script", "nodePalette.executeScript", "执行脚本", 0x52c41a),
            nt(
                "quickAction",
                "nodePalette.quickAction",
                "快捷指令",
                0xfa8c16,
            ),
            nt("transfer", "nodePalette.fileTransfer", "文件传输", 0x722ed1),
            nt("cloudAction", "nodePalette.cloudAction", "云操作", 0x1677ff),
        ],
    },
    NodeGroup {
        label_key: "nodePalette.logicControl",
        fallback_label: "逻辑控制",
        types: &[
            nt("condition", "nodePalette.condition", "条件判断", 0x13c2c2),
            nt("switch", "nodePalette.switch", "多分支判断", 0x722ed1),
            nt("delay", "nodePalette.delay", "等待延时", 0x8c8c8c),
            nt("confirm", "nodePalette.manualConfirm", "人工确认", 0xeb2f96),
        ],
    },
    NodeGroup {
        label_key: "nodePalette.rollback",
        fallback_label: "回滚",
        types: &[nt(
            "rollback",
            "nodePalette.rollbackOp",
            "回滚操作",
            0xff4d4f,
        )],
    },
];

pub fn node_type_entry(kind: &str) -> Option<&'static NodeTypeEntry> {
    NODE_GROUPS
        .iter()
        .flat_map(|g| g.types.iter())
        .find(|t| t.value == kind)
}

fn default_cloud_action() -> String {
    "start".to_string()
}

/// 兼容字符串列表或逗号/换行分隔字符串的反序列化辅助函数。
fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        Vec(Vec<String>),
        Str(String),
        Null,
    }

    match StringOrVec::deserialize(deserializer)? {
        StringOrVec::Vec(items) => Ok(items
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()),
        StringOrVec::Str(s) => Ok(s
            .split([',', '，', '\n'])
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect()),
        StringOrVec::Null => Ok(Vec::new()),
    }
}

/// 将 JSON 字符串字面量内部未转义的 ASCII 控制字符转为合法 JSON 转义序列。
///
/// 上游节点的 `output` 常带有末尾换行或终端控制序列，经文本替换进入 JSON 字符串时易破坏解析；
/// 即使前置了字面量反斜杠，若后方紧跟真实控制字符（如 `\\\n`），也必须把控制字符转义为可见转义序列。
fn escape_unescaped_json_string_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if in_string {
            if escaped {
                escaped = false;
                match ch {
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c < '\u{20}' => out.push_str(&format!("\\u{:04x}", c as u32)),
                    _ => out.push(ch),
                }
                continue;
            }
            match ch {
                '\\' => {
                    escaped = true;
                    out.push(ch);
                }
                '"' => {
                    in_string = false;
                    out.push(ch);
                }
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c < '\u{20}' => out.push_str(&format!("\\u{:04x}", c as u32)),
                _ => out.push(ch),
            }
        } else {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
        }
    }
    out
}

/// 云操作节点（`cloudAction`）的配置数据模型。
///
/// 序列化统一采用 camelCase（与既有工作流 JSON 风格保持一致），反序列化通过别名同时兼容
/// snake_case，以适配手写配置、表单持久化与模板渲染结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudActionConfig {
    /// 云操作类型：支持 `start`、`stop`、`reboot`、`snapshot`。
    #[serde(default = "default_cloud_action")]
    pub action: String,
    /// 是否使用上游「选择主机」节点选中的主机反查云实例关联信息。
    #[serde(default = "default_true", alias = "use_selected_hosts")]
    pub use_selected_hosts: bool,
    /// 手动模式下指定的云账号 ID。
    #[serde(default, alias = "account_id")]
    pub account_id: String,
    /// 手动模式下指定的云区域 ID（如 `cn-hangzhou`）。
    #[serde(default)]
    pub region: String,
    /// 手动模式下指定的目标云实例 ID 列表。
    #[serde(
        default,
        alias = "instance_ids",
        deserialize_with = "deserialize_string_or_vec"
    )]
    pub instance_ids: Vec<String>,
    /// 目标云盘 ID（仅 `snapshot` 操作可选；留空时自动选取实例首块云盘/系统盘）。
    #[serde(default, alias = "disk_id")]
    pub disk_id: String,
    /// 快照名称（支持 `{{var}}` 模板；仅 `snapshot` 操作使用）。
    #[serde(default, alias = "snapshot_name")]
    pub snapshot_name: String,
}

impl Default for CloudActionConfig {
    fn default() -> Self {
        Self {
            action: default_cloud_action(),
            use_selected_hosts: true,
            account_id: String::new(),
            region: String::new(),
            instance_ids: Vec::new(),
            disk_id: String::new(),
            snapshot_name: String::new(),
        }
    }
}

impl CloudActionConfig {
    /// 严格解析节点配置 JSON；空配置或非法 JSON 返回错误信息。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("云操作节点配置为空".to_string());
        }
        match serde_json::from_str::<Self>(trimmed) {
            Ok(cfg) => Ok(cfg),
            Err(first_err) => {
                let sanitized = escape_unescaped_json_string_controls(trimmed);
                serde_json::from_str::<Self>(&sanitized).map_err(|_| first_err.to_string())
            }
        }
    }

    /// 容错解析节点配置（供编辑器表单回显使用，空串或损坏 JSON 返回默认值）。
    pub fn parse_lossy(raw: &str) -> Self {
        if raw.trim().is_empty() {
            return Self::default();
        }
        Self::parse(raw).unwrap_or_default()
    }

    /// 序列化为工作流节点持久化使用的 camelCase JSON 字符串。
    pub fn to_config(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trips_and_accepts_the_legacy_array_form() {
        let nodes = vec![CanvasNode::new("a", "command", "跑命令", "ls")];
        let raw = stringify_nodes_payload(
            &nodes,
            WorkflowSettings {
                default_node_interval_seconds: 3.0,
            },
        );
        let back = parse_nodes_payload(&raw).unwrap();
        assert_eq!(back.nodes, nodes);
        assert_eq!(back.settings.default_node_interval_seconds, 3.0);
        let legacy = parse_nodes_payload(r#"[{"id":"x","type":"start","name":"s","config":"","x":1,"y":2,"enabled":true,"width":160,"height":56}]"#).unwrap();
        assert_eq!(legacy.nodes[0].kind, "start");
        assert_eq!(legacy.settings, WorkflowSettings::default());
        assert!(parse_nodes_payload("").unwrap().nodes.is_empty());
        assert!(parse_nodes_payload("not json").is_err());
    }

    #[test]
    fn settings_are_normalised() {
        let p = parse_nodes_payload(r#"{"nodes":[],"settings":{"defaultNodeIntervalSeconds":-4}}"#)
            .unwrap();
        assert_eq!(p.settings.default_node_interval_seconds, 0.0);
        let p = parse_nodes_payload(r#"{"nodes":"oops"}"#).unwrap();
        assert!(p.nodes.is_empty());
    }

    #[test]
    fn connection_json_matches_the_tauri_shape() {
        let c = Connection {
            id: "e1".into(),
            from_id: "a".into(),
            to_id: "b".into(),
            source_handle: Some("true".into()),
        };
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"id":"e1","fromId":"a","toId":"b","sourceHandle":"true"}"#
        );
        let plain: Connection =
            serde_json::from_str(r#"{"id":"e","fromId":"a","toId":"b"}"#).unwrap();
        assert_eq!(plain.source_handle, None);
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"id":"e","fromId":"a","toId":"b"}"#
        );
    }

    #[test]
    fn host_ids_come_from_enabled_select_host_nodes_only() {
        let mut disabled_host =
            CanvasNode::new("6", "selectHost", "disabled", r#"{"hostIds":["h-off"]}"#);
        disabled_host.enabled = false;
        let nodes = vec![
            CanvasNode::new("1", "selectHost", "h", r#"{"hostIds":["h1","h2"," ",3]}"#),
            CanvasNode::new("2", "selectHost", "h", r#"{"hostIds":["h2","h3"]}"#),
            CanvasNode::new("3", "selectHost", "broken", "{nope"),
            CanvasNode::new("4", "command", "c", r#"{"hostIds":["zzz"]}"#),
            CanvasNode::new("5", "selectHost", "empty", ""),
            disabled_host,
        ];
        assert_eq!(collect_workflow_host_ids(&nodes), vec!["h1", "h2", "h3"]);
        assert!(has_executable_target(&nodes));
        assert!(!has_manual_cloud_action(&nodes));

        let manual = vec![CanvasNode::new(
            "ca",
            "cloudAction",
            "cloud",
            r#"{"action":"start","useSelectedHosts":false,"accountId":"acc","region":"cn-hangzhou","instanceIds":["i-1"]}"#,
        )];
        assert!(has_manual_cloud_action(&manual));
        assert!(has_executable_target(&manual));
    }

    #[test]
    fn node_palette_has_all_original_types() {
        let all: Vec<&str> = NODE_GROUPS
            .iter()
            .flat_map(|g| g.types.iter().map(|t| t.value))
            .collect();
        assert_eq!(
            all,
            [
                "start",
                "end",
                "selectHost",
                "command",
                "script",
                "quickAction",
                "transfer",
                "cloudAction",
                "condition",
                "switch",
                "delay",
                "confirm",
                "rollback"
            ]
        );
        assert_eq!(node_type_entry("delay").unwrap().color, 0x8c8c8c);
        let cloud = node_type_entry("cloudAction").unwrap();
        assert_eq!(cloud.label_key, "nodePalette.cloudAction");
        assert_eq!(cloud.fallback_label, "云操作");
        assert_eq!(cloud.color, 0x1677ff);
    }

    #[test]
    fn cloud_action_config_supports_camel_snake_aliases_and_controls() {
        let def = CloudActionConfig::parse_lossy("");
        assert_eq!(def.action, "start");
        assert!(def.use_selected_hosts);
        assert!(CloudActionConfig::parse("  ").is_err());

        let camel = CloudActionConfig {
            action: "snapshot".into(),
            use_selected_hosts: false,
            account_id: "acc-1".into(),
            region: "cn-hangzhou".into(),
            instance_ids: vec!["i-1".into(), "i-2".into()],
            disk_id: "d-1".into(),
            snapshot_name: "pre-deploy".into(),
        };
        let encoded = camel.to_config();
        assert!(encoded.contains("\"useSelectedHosts\":false"));
        assert!(encoded.contains("\"accountId\":\"acc-1\""));
        assert_eq!(CloudActionConfig::parse(&encoded).unwrap(), camel);

        // 兼容 snake_case 别名及逗号分隔实例字符串
        let snake_raw = r#"{
            "action": "reboot",
            "use_selected_hosts": false,
            "account_id": "acc-2",
            "region": "ap-guangzhou",
            "instance_ids": "ins-a, ins-b",
            "disk_id": "",
            "snapshot_name": "snap-line1\nsnap-line2"
        }"#;
        let parsed = CloudActionConfig::parse(snake_raw).unwrap();
        assert_eq!(parsed.action, "reboot");
        assert!(!parsed.use_selected_hosts);
        assert_eq!(parsed.account_id, "acc-2");
        assert_eq!(parsed.instance_ids, vec!["ins-a", "ins-b"]);

        // 模拟模板替换后字符串内部出现未转义换行符
        let raw_with_newline =
            "{\n  \"action\": \"snapshot\",\n  \"snapshotName\": \"snap-line1\nline2\"\n}";
        let recovered = CloudActionConfig::parse(raw_with_newline).unwrap();
        assert_eq!(recovered.snapshot_name, "snap-line1\nline2");
        assert!(recovered.use_selected_hosts);
    }
}
