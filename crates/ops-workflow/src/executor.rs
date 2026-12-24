//! Workflow executor (port of `pages/Workflow/workflowExecutor.ts` and `workflowExecutionLogs.ts`).
//!
//! Nodes run one after another in dependency order. Command-like nodes, file transfers, confirmations and sleeping are
//! delegated to a [`WorkflowRuntime`], so the logic here is deterministic and testable without hosts.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;

use crate::model::{CanvasNode, Connection};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeResult {
    pub success: bool,
    pub output: String,
    pub exit_code: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressEvent {
    Log(String),
    NodeStart {
        node_id: String,
        node_name: String,
    },
    NodeComplete {
        node_id: String,
        node_name: String,
        success: bool,
        output: String,
        exit_code: i32,
    },
    LevelStart {
        level: usize,
        total: usize,
        count: usize,
    },
    Done,
}

/// How a shell-ish node talks to the hosts: SSH timeout and how long to wait for the result events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub ssh_timeout_secs: u64,
    pub wait_cap_secs: u64,
}

pub const COMMAND_SPEC: CommandSpec = CommandSpec {
    ssh_timeout_secs: 30,
    wait_cap_secs: 120,
};
pub const SCRIPT_SPEC: CommandSpec = CommandSpec {
    ssh_timeout_secs: 60,
    wait_cap_secs: 180,
};
pub const ROLLBACK_SPEC: CommandSpec = CommandSpec {
    ssh_timeout_secs: 30,
    wait_cap_secs: 120,
};
pub const TRANSFER_TIMEOUT_SECS: u64 = 120;
/// 人工确认节点默认最大等待超时（秒），防止无人值守场景永久挂起。
pub const CONFIRM_TIMEOUT_SECS: u64 = 30 * 60;
/// `delay` 节点允许的最大等待秒数（24 小时），防止异常输入导致长时间阻塞或整数溢出。
pub const MAX_DELAY_SECONDS: i64 = 86_400;
const CANCELLED: &str = "用户取消";
pub const LOG_NO_ENABLED_STEPS: &str = "工作流没有启用的步骤";
pub const LOG_CYCLE_DETECTED: &str = "工作流存在循环依赖，无法执行";
pub const LOG_USER_TERMINATED: &str = "工作流已被用户终止";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// `[host] output` lines of every host that printed something.
    pub output: String,
    pub success: bool,
    pub exit_code: i32,
}

#[allow(async_fn_in_trait)]
pub trait WorkflowRuntime {
    async fn run_command(
        &self,
        host_ids: &[String],
        command: &str,
        spec: CommandSpec,
    ) -> Result<CommandOutput, String>;
    async fn transfer(
        &self,
        host_ids: &[String],
        direction: &str,
        local_path: &str,
        remote_path: &str,
        timeout_secs: u64,
    ) -> Result<(), String>;
    /// 执行云操作节点（默认返回未配置错误，兼容既有测试 Mock）。
    async fn cloud_action(
        &self,
        _host_ids: &[String],
        _config: &str,
    ) -> Result<CommandOutput, String> {
        Err("cloudAction runtime not configured".into())
    }
    /// Ask the user; `false` terminates the workflow.
    async fn confirm(&self, node_name: &str, description: &str) -> bool;
    async fn sleep(&self, duration: Duration);
    /// Set by a "stop" button; checked between nodes.
    fn cancelled(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Templates and conditions
// ---------------------------------------------------------------------------

fn js_bool(v: Option<bool>) -> String {
    v.map(|b| b.to_string()).unwrap_or_default()
}

fn template_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\{\{(lastResult|result\.([a-zA-Z0-9_-]+))(?:\.(output|exitCode|success))?\}\}")
            .expect("valid static template regex")
    })
}

fn condition_cmp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?s)^(.*?)\s*(===|!==|==|!=|>=|<=|>|<)\s*(.*)$"#)
            .expect("valid static condition comparison regex")
    })
}

/// `{{lastResult[.output|.exitCode|.success]}}` and `{{result.<id>[.output|.exitCode|.success]}}`.
/// Single-pass replacement so substituted values containing template markers are not re-expanded.
pub fn resolve_templates(
    template: &str,
    last: Option<&NodeResult>,
    results: &HashMap<String, NodeResult>,
) -> String {
    template_re()
        .replace_all(template, |caps: &regex::Captures<'_>| {
            let field = caps.get(3).map(|m| m.as_str()).unwrap_or("output");
            let target = match caps.get(2) {
                Some(id) => results.get(id.as_str()),
                None => last,
            };
            match field {
                "output" => target.map(|r| r.output.clone()).unwrap_or_default(),
                "exitCode" => target.map(|r| r.exit_code.to_string()).unwrap_or_default(),
                "success" => js_bool(target.map(|r| r.success)),
                _ => String::new(),
            }
        })
        .into_owned()
}

/// JavaScript `Number(text)` 语义子集；空字符串返回 `NaN`，防止未产出结果节点的 `exitCode === 0` 被误判为 `true`。
fn js_number(text: &str) -> f64 {
    let t = text.trim();
    if t.is_empty() {
        return f64::NAN;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return i64::from_str_radix(rest, radix)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN);
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust also parses "inf"/"nan"; JavaScript does not.
    if t.chars()
        .any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E')
    {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn strip_quotes(s: &str) -> String {
    let s = s.trim();
    if let Some(inner) = s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        return inner.to_string();
    }
    if let Some(inner) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        return inner.to_string();
    }
    s.to_string()
}

fn eval_operand(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('!') {
        match inner.trim() {
            "true" => return "false".to_string(),
            "false" => return "true".to_string(),
            _ => {}
        }
    }
    strip_quotes(trimmed)
}

fn evaluate_comparison(left_raw: &str, op: &str, right_raw: &str) -> bool {
    let (left, right) = (eval_operand(left_raw), eval_operand(right_raw));
    let (ln, rn) = (js_number(&left), js_number(&right));
    let use_num = !ln.is_nan() && !rn.is_nan();
    match op {
        "===" | "==" => {
            if use_num {
                ln == rn
            } else {
                left == right
            }
        }
        "!==" | "!=" => {
            if use_num {
                ln != rn
            } else {
                left != right
            }
        }
        ">=" => use_num && ln >= rn,
        "<=" => use_num && ln <= rn,
        ">" => use_num && ln > rn,
        "<" => use_num && ln < rn,
        _ => unreachable!(),
    }
}

fn evaluate_resolved_truthy(resolved: &str) -> bool {
    let resolved = resolved.trim();
    if resolved == "true" {
        return true;
    }
    if resolved == "false" {
        return false;
    }
    if let Some(inner) = resolved.strip_prefix('!') {
        match inner.trim() {
            "true" => return false,
            "false" => return true,
            _ => {}
        }
    }
    resolved != "0" && !resolved.is_empty() && resolved != "false"
}

/// 按顶层逻辑运算符（`&&` 或 `||`）拆分条件表达式，跳过引号字面量与 `{{...}}` 模板占位符。
fn split_top_level_logical<'a>(expr: &'a str, op: &str) -> Vec<&'a str> {
    let bytes = expr.as_bytes();
    let op_bytes = op.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut template_depth = 0usize;

    while i < bytes.len() {
        if !in_single && !in_double && bytes[i..].starts_with(b"{{") {
            template_depth += 1;
            i += 2;
            continue;
        }
        if template_depth > 0 && bytes[i..].starts_with(b"}}") {
            template_depth -= 1;
            i += 2;
            continue;
        }
        if template_depth == 0 {
            if !in_double && bytes[i] == b'\'' {
                in_single = !in_single;
                i += 1;
                continue;
            }
            if !in_single && bytes[i] == b'"' {
                in_double = !in_double;
                i += 1;
                continue;
            }
            if !in_single && !in_double && bytes[i..].starts_with(op_bytes) {
                parts.push(&expr[start..i]);
                i += op_bytes.len();
                start = i;
                continue;
            }
        }
        i += 1;
    }
    parts.push(&expr[start..]);
    parts
}

fn evaluate_atomic_condition(
    expression: &str,
    last: Option<&NodeResult>,
    results: &HashMap<String, NodeResult>,
) -> bool {
    let trimmed = expression.trim();
    if let Some(caps) = condition_cmp_re().captures(trimmed) {
        let left_resolved = resolve_templates(&caps[1], last, results);
        let right_resolved = resolve_templates(&caps[3], last, results);
        return evaluate_comparison(&left_resolved, &caps[2], &right_resolved);
    }
    let resolved = resolve_templates(expression, last, results);
    evaluate_resolved_truthy(&resolved)
}

/// 支持顶层 `||` / `&&` 复合条件（`&&` 优先级高于 `||`）；每个原子条件先在原始未插值模板上拆分比较运算符与左右操作数，
/// 再分别插值求值，避免上游输出含 `>`/`<`/`==`/`&&`/`||` 破坏语法切分。
pub fn evaluate_condition(
    expression: &str,
    last: Option<&NodeResult>,
    results: &HashMap<String, NodeResult>,
) -> bool {
    let trimmed = expression.trim();
    let or_parts = split_top_level_logical(trimmed, "||");
    if or_parts.len() > 1 {
        return or_parts
            .into_iter()
            .any(|part| evaluate_condition(part, last, results));
    }
    let and_parts = split_top_level_logical(trimmed, "&&");
    if and_parts.len() > 1 {
        return and_parts
            .into_iter()
            .all(|part| evaluate_atomic_condition(part, last, results));
    }
    evaluate_atomic_condition(expression, last, results)
}

/// JavaScript `parseInt(text)`: the leading integer, if any.
fn parse_int_prefix(text: &str) -> Option<i64> {
    let t = text.trim_start();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(r) => (-1, r),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse::<i64>().ok().map(|n| sign * n)
}

// ---------------------------------------------------------------------------
// Levels
// ---------------------------------------------------------------------------

/// Nodes grouped by dependency depth; nodes caught in a cycle follow one by one at the end.
pub fn build_execution_levels<'a>(
    nodes: &'a [CanvasNode],
    connections: &[Connection],
) -> Vec<Vec<&'a CanvasNode>> {
    let by_id: HashMap<&str, &CanvasNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut in_degree: HashMap<&str, i64> = nodes.iter().map(|n| (n.id.as_str(), 0)).collect();
    let mut children: HashMap<&str, Vec<&str>> =
        nodes.iter().map(|n| (n.id.as_str(), Vec::new())).collect();
    for c in connections {
        if by_id.contains_key(c.from_id.as_str()) && by_id.contains_key(c.to_id.as_str()) {
            *in_degree.entry(c.to_id.as_str()).or_default() += 1;
            children
                .entry(c.from_id.as_str())
                .or_default()
                .push(c.to_id.as_str());
        }
    }
    let mut queue: Vec<&CanvasNode> = nodes
        .iter()
        .filter(|n| in_degree[n.id.as_str()] == 0)
        .collect();
    let mut levels = Vec::new();
    let mut processed: HashSet<&str> = HashSet::new();
    while !queue.is_empty() {
        levels.push(queue.clone());
        processed.extend(queue.iter().map(|n| n.id.as_str()));
        let mut next = Vec::new();
        for n in &queue {
            for child in children.get(n.id.as_str()).into_iter().flatten() {
                let d = in_degree.entry(child).or_default();
                *d -= 1;
                if *d == 0 && !processed.contains(child) {
                    if let Some(node) = by_id.get(child) {
                        next.push(*node);
                    }
                }
            }
        }
        queue = next;
    }
    for n in nodes {
        if !processed.contains(n.id.as_str()) {
            levels.push(vec![n]);
        }
    }
    levels
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

struct Outcome {
    ok: bool,
    msg: String,
    result: NodeResult,
}

impl Outcome {
    fn ok(msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self {
            ok: true,
            result: NodeResult {
                success: true,
                output: msg.clone(),
                exit_code: 0,
            },
            msg,
        }
    }
    fn fail(msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self {
            ok: false,
            result: NodeResult {
                success: false,
                output: msg.clone(),
                exit_code: 1,
            },
            msg,
        }
    }
    fn from_command(out: CommandOutput, ok_text: &str, fail_text: &str) -> Self {
        let text = if out.output.is_empty() {
            (if out.success { ok_text } else { fail_text }).to_string()
        } else {
            out.output
        };
        Self {
            ok: out.success,
            msg: text.clone(),
            result: NodeResult {
                success: out.success,
                output: text,
                exit_code: out.exit_code,
            },
        }
    }
}

fn has_cycle<'a>(
    enabled: &[&'a CanvasNode],
    outgoing: &HashMap<&'a str, Vec<&'a Connection>>,
    in_degree: &HashMap<&'a str, usize>,
) -> bool {
    let mut deg = in_degree.clone();
    let mut queue: Vec<&'a str> = enabled
        .iter()
        .filter(|n| deg.get(n.id.as_str()).copied().unwrap_or(0) == 0)
        .map(|n| n.id.as_str())
        .collect();
    let mut visited = 0usize;
    while let Some(u) = queue.pop() {
        visited += 1;
        for edge in outgoing.get(u).into_iter().flatten() {
            if let Some(d) = deg.get_mut(edge.to_id.as_str()) {
                *d = d.saturating_sub(1);
                if *d == 0 {
                    queue.push(edge.to_id.as_str());
                }
            }
        }
    }
    visited < enabled.len()
}

#[allow(clippy::too_many_arguments)]
fn propagate_skipped_edge<'a>(
    initial_target: &'a str,
    outgoing: &HashMap<&'a str, Vec<&'a Connection>>,
    node_map: &HashMap<&'a str, &'a CanvasNode>,
    pending_in: &mut HashMap<&'a str, usize>,
    active_in: &HashMap<&'a str, usize>,
    processed: &mut HashSet<&'a str>,
    next_ready: &mut Vec<&'a CanvasNode>,
) {
    let mut worklist = vec![initial_target];
    while let Some(target) = worklist.pop() {
        if processed.contains(target) {
            continue;
        }
        let pending = pending_in.entry(target).or_insert(0);
        *pending = pending.saturating_sub(1);
        if *pending == 0 {
            if active_in.get(target).copied().unwrap_or(0) > 0 {
                if let Some(node) = node_map.get(target) {
                    if !next_ready.iter().any(|n| n.id == target) {
                        next_ready.push(node);
                    }
                }
            } else {
                // All incoming branches to this node were pruned: skip it and propagate downstream.
                processed.insert(target);
                for edge in outgoing.get(target).into_iter().flatten() {
                    worklist.push(edge.to_id.as_str());
                }
            }
        }
    }
}

pub async fn execute_workflow<R: WorkflowRuntime>(
    nodes: &[CanvasNode],
    connections: &[Connection],
    host_ids: &[String],
    runtime: &R,
    on_progress: &mut dyn FnMut(ProgressEvent),
    default_node_interval_seconds: f64,
) {
    execute_workflow_with(
        nodes,
        connections,
        host_ids,
        runtime,
        on_progress,
        default_node_interval_seconds,
    )
    .await;
}

/// 泛型进度回调版工作流执行器：当 `R: Sync` 且回调 `F: Send` 时生成的 Future 自动实现 `Send`，
/// 可直接在多线程异步执行器上 `.await` 调度，无需额外阻塞线程。
/// 解析单个已启用 `selectHost` 节点配置中的 `hostIds`（去重、过滤空串）。
/// 配置损坏或无有效主机时返回空向量，避免支路作用域向其他主机越权回退。
fn parse_select_host_ids(config: &str) -> Vec<String> {
    let Ok(cfg) = serde_json::from_str::<serde_json::Value>(if config.trim().is_empty() {
        "{}"
    } else {
        config
    }) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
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
    ids
}

/// 合并支路传播过来的主机列表（去重并保持首次出现顺序）。
fn merge_host_ids(target: &mut Vec<String>, incoming: &[String]) {
    for id in incoming {
        if !target.iter().any(|x| x == id) {
            target.push(id.clone());
        }
    }
}

pub async fn execute_workflow_with<R: WorkflowRuntime, F: FnMut(ProgressEvent)>(
    nodes: &[CanvasNode],
    connections: &[Connection],
    host_ids: &[String],
    runtime: &R,
    mut on_progress: F,
    default_node_interval_seconds: f64,
) {
    let enabled_count = nodes.iter().filter(|n| n.enabled).count();
    if enabled_count == 0 {
        on_progress(ProgressEvent::Log(LOG_NO_ENABLED_STEPS.into()));
        return;
    }

    // 保留全部节点（含 `enabled == false`）与连线参与拓扑排序、环检测与剪枝传播，
    // 防止禁用的中间节点导致下游受控/回滚节点 `pending_in` 归零而在 Level 1 无条件越权执行。
    let all_nodes: Vec<&CanvasNode> = nodes.iter().collect();
    let node_map: HashMap<&str, &CanvasNode> =
        all_nodes.iter().map(|n| (n.id.as_str(), *n)).collect();
    let mut outgoing: HashMap<&str, Vec<&Connection>> = HashMap::new();
    let mut pending_in: HashMap<&str, usize> =
        all_nodes.iter().map(|n| (n.id.as_str(), 0)).collect();
    for c in connections {
        if !node_map.contains_key(c.from_id.as_str()) || !node_map.contains_key(c.to_id.as_str()) {
            continue;
        }
        outgoing.entry(c.from_id.as_str()).or_default().push(c);
        *pending_in.entry(c.to_id.as_str()).or_default() += 1;
    }

    if has_cycle(&all_nodes, &outgoing, &pending_in) {
        on_progress(ProgressEvent::Log(LOG_CYCLE_DETECTED.into()));
        on_progress(ProgressEvent::Done);
        return;
    }

    on_progress(ProgressEvent::Log(format!(
        "开始执行工作流（{enabled_count} 个步骤）"
    )));

    let mut results: HashMap<String, NodeResult> = HashMap::new();
    let mut condition_results: HashMap<&str, bool> = HashMap::new();
    let mut switch_results: HashMap<&str, String> = HashMap::new();
    let mut active_in: HashMap<&str, usize> = HashMap::new();
    // 按激活边聚合各节点有效目标主机：Some(list) 表示至少一条激活支路经由 selectHost 设置或已聚合有效主机列表。
    let mut incoming_hosts: HashMap<&str, Vec<String>> = HashMap::new();
    let mut has_incoming_scope: HashSet<&str> = HashSet::new();
    let mut last: Option<NodeResult> = None;
    let mut ready: Vec<&CanvasNode> = all_nodes
        .iter()
        .copied()
        .filter(|n| pending_in[n.id.as_str()] == 0)
        .collect();
    let mut processed: HashSet<&str> = HashSet::new();
    let mut executed = 0usize;
    let mut level = 0usize;
    let total_levels = enabled_count;

    while !ready.is_empty() {
        let enabled_in_level = ready.iter().filter(|n| n.enabled).count();
        if enabled_in_level > 0 {
            level += 1;
            on_progress(ProgressEvent::LevelStart {
                level,
                total: total_levels,
                count: enabled_in_level,
            });
        }
        let mut next_ready: Vec<&CanvasNode> = Vec::new();

        for step in ready {
            if runtime.cancelled() {
                on_progress(ProgressEvent::Log(LOG_USER_TERMINATED.into()));
                on_progress(ProgressEvent::Done);
                return;
            }
            processed.insert(step.id.as_str());

            // 计算本节点从所有已激活上游支路继承的目标主机作用域（未经过 selectHost 时回退入口 host_ids）。
            let inherited_scope: Option<Vec<String>> =
                if has_incoming_scope.contains(step.id.as_str()) {
                    Some(
                        incoming_hosts
                            .get(step.id.as_str())
                            .cloned()
                            .unwrap_or_default(),
                    )
                } else {
                    None
                };
            let effective_hosts: &[String] = match inherited_scope.as_deref() {
                Some(scoped) => scoped,
                None => host_ids,
            };

            // 禁用节点：不执行、不覆盖上下文与作用域，作为透传 No-op 向激活边传播。
            // 若禁用节点本身为 condition/switch，不写入分支结果，使带条件 handle 的边被剪枝而非同时放行。
            let outgoing_scope: Option<Vec<String>> = if !step.enabled {
                inherited_scope
            } else {
                if executed > 0
                    && default_node_interval_seconds.is_finite()
                    && default_node_interval_seconds > 0.0
                {
                    let bounded_secs = default_node_interval_seconds.clamp(0.0, 86_400.0);
                    on_progress(ProgressEvent::Log(format!(
                        "等待 {bounded_secs}s 后执行下一个节点"
                    )));
                    runtime
                        .sleep(Duration::try_from_secs_f64(bounded_secs).unwrap_or(Duration::ZERO))
                        .await;
                    if runtime.cancelled() {
                        on_progress(ProgressEvent::Log(LOG_USER_TERMINATED.into()));
                        on_progress(ProgressEvent::Done);
                        return;
                    }
                }
                executed += 1;
                on_progress(ProgressEvent::NodeStart {
                    node_id: step.id.clone(),
                    node_name: step.name.clone(),
                });

                let outcome =
                    execute_node(step, effective_hosts, runtime, last.as_ref(), &results).await;
                results.insert(step.id.clone(), outcome.result.clone());
                last = Some(outcome.result.clone());
                on_progress(ProgressEvent::NodeComplete {
                    node_id: step.id.clone(),
                    node_name: step.name.clone(),
                    success: outcome.ok,
                    output: outcome.msg.clone(),
                    exit_code: outcome.result.exit_code,
                });

                if !outcome.ok && outcome.msg == CANCELLED {
                    on_progress(ProgressEvent::Log(LOG_USER_TERMINATED.into()));
                    on_progress(ProgressEvent::Done);
                    return;
                }

                if step.kind == "condition" {
                    condition_results.insert(step.id.as_str(), outcome.ok);
                    on_progress(ProgressEvent::Log(format!(
                        "条件节点「{}」评估结果: {}",
                        step.name,
                        if outcome.ok {
                            "是 (true)"
                        } else {
                            "否 (false)"
                        }
                    )));
                }
                if step.kind == "switch" && outcome.ok && !outcome.result.output.is_empty() {
                    switch_results.insert(step.id.as_str(), outcome.result.output.clone());
                    on_progress(ProgressEvent::Log(format!(
                        "多分支节点「{}」匹配分支: {}",
                        step.name, outcome.result.output
                    )));
                }

                if step.kind == "selectHost" {
                    Some(parse_select_host_ids(&step.config))
                } else {
                    inherited_scope
                }
            };

            let propagate_hosts: &[String] = match outgoing_scope.as_deref() {
                Some(scoped) => scoped,
                None => host_ids,
            };

            for edge in outgoing.get(step.id.as_str()).into_iter().flatten() {
                let target = edge.to_id.as_str();
                if processed.contains(target) {
                    continue;
                }
                let mut filtered_out = false;
                if let (true, Some(handle)) =
                    (step.kind == "condition", edge.source_handle.as_deref())
                {
                    if handle == "true" || handle == "false" {
                        match condition_results.get(step.id.as_str()).copied() {
                            Some(passed) => {
                                if (handle == "true" && !passed) || (handle == "false" && passed) {
                                    filtered_out = true;
                                }
                            }
                            None => filtered_out = true,
                        }
                    }
                }
                if let (true, Some(handle)) = (step.kind == "switch", edge.source_handle.as_deref())
                {
                    if handle.starts_with("case-") {
                        match switch_results.get(step.id.as_str()) {
                            Some(matched) => {
                                if handle != matched {
                                    filtered_out = true;
                                }
                            }
                            None => filtered_out = true,
                        }
                    }
                }

                if filtered_out {
                    propagate_skipped_edge(
                        target,
                        &outgoing,
                        &node_map,
                        &mut pending_in,
                        &active_in,
                        &mut processed,
                        &mut next_ready,
                    );
                    continue;
                }

                // 仅在激活边上合并下游主机作用域：
                // 多激活支路汇聚时取已激活支路有效主机并集，未经过 selectHost 的支路回退入口 host_ids。
                if outgoing_scope.is_some() || has_incoming_scope.contains(target) {
                    if !has_incoming_scope.contains(target) {
                        has_incoming_scope.insert(target);
                    }
                    let entry = incoming_hosts.entry(target).or_default();
                    merge_host_ids(entry, propagate_hosts);
                }

                *active_in.entry(target).or_insert(0) += 1;
                let pending = pending_in.entry(target).or_insert(0);
                *pending = pending.saturating_sub(1);
                if *pending == 0 && !processed.contains(target) {
                    if let Some(node) = node_map.get(target) {
                        if !next_ready.iter().any(|n| n.id == target) {
                            next_ready.push(node);
                        }
                    }
                }
            }
        }
        ready = next_ready;
    }

    on_progress(ProgressEvent::Log("工作流执行完成".into()));
    on_progress(ProgressEvent::Done);
}

async fn execute_node<R: WorkflowRuntime>(
    step: &CanvasNode,
    host_ids: &[String],
    runtime: &R,
    last: Option<&NodeResult>,
    results: &HashMap<String, NodeResult>,
) -> Outcome {
    let noop = || Outcome::ok(step.kind.clone());
    let skipped = |msg: &str| Outcome::ok(msg);
    let resolve = |text: &str| resolve_templates(text, last, results);

    match step.kind.as_str() {
        "confirm" => {
            if runtime.cancelled() {
                return Outcome::fail(CANCELLED);
            }
            let text = resolve(if step.config.is_empty() {
                "请确认是否继续执行"
            } else {
                &step.config
            });
            if runtime.confirm(&step.name, &text).await && !runtime.cancelled() {
                Outcome::ok("已确认")
            } else {
                Outcome::fail(CANCELLED)
            }
        }
        "start" | "end" | "selectHost" => noop(),
        "command" | "quickAction" | "script" | "rollback" => {
            let (spec, empty_msg, ok_text, fail_text) = match step.kind.as_str() {
                "script" => (SCRIPT_SPEC, "跳过(无配置)", "成功", "失败"),
                "rollback" => (ROLLBACK_SPEC, "回滚(无配置)", "回滚成功", "回滚失败"),
                _ => (COMMAND_SPEC, "跳过(无配置)", "成功", "失败"),
            };
            if step.config.is_empty() {
                return skipped(empty_msg);
            }
            match runtime
                .run_command(host_ids, &resolve(&step.config), spec)
                .await
            {
                Ok(out) => Outcome::from_command(out, ok_text, fail_text),
                Err(e) => Outcome::fail(e),
            }
        }
        "transfer" => {
            if step.config.is_empty() {
                return skipped("跳过(无配置)");
            }
            let run = async {
                let mut cfg: serde_json::Value =
                    serde_json::from_str(&step.config).map_err(|e| e.to_string())?;
                // AST 级模板替换，防止上游输出包含引号/换行/控制字符导致 JSON 注入或解析报错。
                resolve_json_value_templates(&mut cfg, &resolve);
                let text = |k: &str| {
                    cfg.get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                let direction = text("direction");
                let selected: Vec<String> = match cfg.get("localPaths").and_then(|v| v.as_array()) {
                    Some(list) if !list.is_empty() => list
                        .iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect(),
                    _ => Some(text("localPath"))
                        .filter(|s| !s.is_empty())
                        .into_iter()
                        .collect(),
                };
                let paths: Vec<String> = if direction == "download" {
                    selected.into_iter().take(1).collect()
                } else {
                    selected
                };
                if paths.is_empty() {
                    return Err("本地路径为空".to_string());
                }
                let direction = if direction.is_empty() {
                    "upload".to_string()
                } else {
                    direction
                };
                for path in &paths {
                    runtime
                        .transfer(
                            host_ids,
                            &direction,
                            path,
                            &text("remotePath"),
                            TRANSFER_TIMEOUT_SECS,
                        )
                        .await?;
                }
                Ok(paths.len())
            };
            match run.await {
                Ok(n) if n > 1 => Outcome::ok(format!("传输成功({n}项)")),
                Ok(_) => Outcome::ok("传输成功"),
                Err(e) => Outcome::fail(e),
            }
        }
        "delay" => {
            if runtime.cancelled() {
                return Outcome::fail(CANCELLED);
            }
            let seconds = parse_int_prefix(&step.config)
                .filter(|n| *n > 0)
                .map(|n| n.min(MAX_DELAY_SECONDS))
                .unwrap_or(5);
            runtime.sleep(Duration::from_secs(seconds as u64)).await;
            if runtime.cancelled() {
                return Outcome::fail(CANCELLED);
            }
            Outcome::ok(format!("等待{seconds}s"))
        }
        "condition" => {
            if step.config.is_empty() {
                return Outcome::ok("条件通过(无条件表达式)");
            }
            let expr = resolve(&step.config);
            let passed = evaluate_condition(&step.config, last, results);
            let msg = if passed {
                format!("条件通过: {expr}")
            } else {
                format!("条件不满足: {expr}")
            };
            Outcome {
                ok: passed,
                result: NodeResult {
                    success: passed,
                    output: msg.clone(),
                    exit_code: i32::from(!passed),
                },
                msg,
            }
        }
        "switch" => execute_switch(step, last, results),
        "cloudAction" => {
            let rendered_config = resolve_cloud_action_config(&step.config, &resolve);
            match runtime.cloud_action(host_ids, &rendered_config).await {
                Ok(out) => Outcome::from_command(out, "云操作成功", "云操作失败"),
                Err(e) => Outcome::fail(e),
            }
        }
        _ => noop(),
    }
}

/// 先解析原始 JSON 结构，再仅对字符串值递归执行模板变量替换并重新序列化为标准 JSON，
/// 彻底防止上游节点输出包含引号、反斜杠、控制字符或额外键值对时破坏解析与产生 JSON 注入。
fn resolve_json_value_templates(value: &mut serde_json::Value, resolve: &dyn Fn(&str) -> String) {
    match value {
        serde_json::Value::String(s) => {
            *s = resolve(s);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                resolve_json_value_templates(item, resolve);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                resolve_json_value_templates(v, resolve);
            }
        }
        _ => {}
    }
}

fn resolve_cloud_action_config(raw: &str, resolve: &dyn Fn(&str) -> String) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parsed = serde_json::from_str::<serde_json::Value>(trimmed).or_else(|_| {
        crate::model::CloudActionConfig::parse(trimmed)
            .and_then(|cfg| serde_json::to_value(cfg).map_err(|e| e.to_string()))
    });
    match parsed {
        Ok(mut val) => {
            resolve_json_value_templates(&mut val, resolve);
            serde_json::to_string(&val).unwrap_or_else(|_| trimmed.to_string())
        }
        Err(_) => trimmed.to_string(),
    }
}

fn execute_switch(
    step: &CanvasNode,
    last: Option<&NodeResult>,
    results: &HashMap<String, NodeResult>,
) -> Outcome {
    if step.config.trim().is_empty() {
        return Outcome::fail("多分支节点配置为空");
    }
    let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&step.config) else {
        return Outcome::fail("多分支节点配置解析失败");
    };
    let expression = cfg.get("expression").and_then(|v| v.as_str()).unwrap_or("");
    let cases: Vec<(String, String)> = cfg
        .get("cases")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .map(|c| {
                    (
                        c.get("label")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        c.get("value")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if cases.is_empty() {
        return Outcome::fail("多分支节点未配置分支规则");
    }
    let value = resolve_templates(expression, last, results)
        .trim()
        .to_string();
    let mut matched: Option<usize> = None;
    let mut default: Option<usize> = None;
    for (i, (_, v)) in cases.iter().enumerate() {
        if v == "*" {
            default.get_or_insert(i);
            continue;
        }
        if *v == value {
            matched = Some(i);
            break;
        }
    }
    let index = matched.or(default).unwrap_or(0);
    let key = format!("case-{index}");
    let label = if cases[index].0.is_empty() {
        key.clone()
    } else {
        cases[index].0.clone()
    };
    // The result's output carries the case key; the executor reads it to pick the branch.
    Outcome {
        ok: true,
        msg: format!("匹配分支「{label}」: {expression} → {value}"),
        result: NodeResult {
            success: true,
            output: key,
            exit_code: 0,
        },
    }
}

// ---------------------------------------------------------------------------
// Execution log
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStatus {
    Running,
    Success,
    Fail,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub timestamp_ms: i64,
    pub message: String,
    pub status: Option<LogStatus>,
    pub node_name: Option<String>,
}

pub struct LogLabels {
    pub start_execute: String,
    pub execute_success: String,
    pub execute_fail: String,
    pub stage_info: Box<dyn Fn(usize, usize, usize) -> String>,
}

/// The log line for a progress event (`done` has none).
pub fn create_log_entry(
    event: &ProgressEvent,
    labels: &LogLabels,
    now_ms: i64,
) -> Option<LogEntry> {
    Some(match event {
        ProgressEvent::Log(message) => LogEntry {
            timestamp_ms: now_ms,
            message: message.clone(),
            status: Some(LogStatus::Info),
            node_name: None,
        },
        ProgressEvent::NodeStart { node_name, .. } => LogEntry {
            timestamp_ms: now_ms,
            message: labels.start_execute.clone(),
            status: Some(LogStatus::Running),
            node_name: Some(node_name.clone()),
        },
        ProgressEvent::NodeComplete {
            node_name,
            success,
            output,
            ..
        } => {
            let short = if output.encode_utf16().count() > 200 {
                format!("{}...", output.chars().take(200).collect::<String>())
            } else {
                output.clone()
            };
            let message = if short.is_empty() {
                (if *success {
                    &labels.execute_success
                } else {
                    &labels.execute_fail
                })
                .clone()
            } else {
                short
            };
            LogEntry {
                timestamp_ms: now_ms,
                message,
                status: Some(if *success {
                    LogStatus::Success
                } else {
                    LogStatus::Fail
                }),
                node_name: Some(node_name.clone()),
            }
        }
        ProgressEvent::LevelStart {
            level,
            total,
            count,
        } => LogEntry {
            timestamp_ms: now_ms,
            message: (labels.stage_info)(*level, *total, *count),
            status: Some(LogStatus::Info),
            node_name: None,
        },
        ProgressEvent::Done => return None,
    })
}
