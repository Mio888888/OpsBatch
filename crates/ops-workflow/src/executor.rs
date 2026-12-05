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

/// JavaScript `Number(text)` for the strings conditions compare.
fn js_number(text: &str) -> f64 {
    let t = text.trim();
    if t.is_empty() {
        return 0.0;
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

/// 先在原始未插值模板上拆分比较运算符与左右操作数，再分别插值求值，避免上游输出含 `>`/`<`/`==` 破坏语法切分。
pub fn evaluate_condition(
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
pub async fn execute_workflow_with<R: WorkflowRuntime, F: FnMut(ProgressEvent)>(
    nodes: &[CanvasNode],
    connections: &[Connection],
    host_ids: &[String],
    runtime: &R,
    mut on_progress: F,
    default_node_interval_seconds: f64,
) {
    let enabled: Vec<&CanvasNode> = nodes.iter().filter(|n| n.enabled).collect();
    if enabled.is_empty() {
        on_progress(ProgressEvent::Log(LOG_NO_ENABLED_STEPS.into()));
        return;
    }

    let node_map: HashMap<&str, &CanvasNode> =
        enabled.iter().map(|n| (n.id.as_str(), *n)).collect();
    let mut outgoing: HashMap<&str, Vec<&Connection>> = HashMap::new();
    let mut pending_in: HashMap<&str, usize> = enabled.iter().map(|n| (n.id.as_str(), 0)).collect();
    for c in connections {
        if !node_map.contains_key(c.from_id.as_str()) || !node_map.contains_key(c.to_id.as_str()) {
            continue;
        }
        outgoing.entry(c.from_id.as_str()).or_default().push(c);
        *pending_in.entry(c.to_id.as_str()).or_default() += 1;
    }

    if has_cycle(&enabled, &outgoing, &pending_in) {
        on_progress(ProgressEvent::Log(LOG_CYCLE_DETECTED.into()));
        on_progress(ProgressEvent::Done);
        return;
    }

    on_progress(ProgressEvent::Log(format!(
        "开始执行工作流（{} 个步骤）",
        enabled.len()
    )));

    let mut results: HashMap<String, NodeResult> = HashMap::new();
    let mut condition_results: HashMap<&str, bool> = HashMap::new();
    let mut switch_results: HashMap<&str, String> = HashMap::new();
    let mut active_in: HashMap<&str, usize> = HashMap::new();
    let mut last: Option<NodeResult> = None;
    let mut ready: Vec<&CanvasNode> = enabled
        .iter()
        .copied()
        .filter(|n| pending_in[n.id.as_str()] == 0)
        .collect();
    let mut processed: HashSet<&str> = HashSet::new();
    let mut executed = 0usize;
    let mut level = 0usize;
    let total_levels = enabled.len();

    while !ready.is_empty() {
        level += 1;
        on_progress(ProgressEvent::LevelStart {
            level,
            total: total_levels,
            count: ready.len(),
        });
        let mut next_ready: Vec<&CanvasNode> = Vec::new();

        for step in ready {
            if runtime.cancelled() {
                on_progress(ProgressEvent::Log(LOG_USER_TERMINATED.into()));
                on_progress(ProgressEvent::Done);
                return;
            }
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
            processed.insert(step.id.as_str());
            executed += 1;
            on_progress(ProgressEvent::NodeStart {
                node_id: step.id.clone(),
                node_name: step.name.clone(),
            });

            let outcome = execute_node(step, host_ids, runtime, last.as_ref(), &results).await;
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
            if step.kind == "switch" && !outcome.result.output.is_empty() {
                switch_results.insert(step.id.as_str(), outcome.result.output.clone());
                on_progress(ProgressEvent::Log(format!(
                    "多分支节点「{}」匹配分支: {}",
                    step.name, outcome.result.output
                )));
            }

            for edge in outgoing.get(step.id.as_str()).into_iter().flatten() {
                let target = edge.to_id.as_str();
                if processed.contains(target) {
                    continue;
                }
                let mut filtered_out = false;
                if let (true, Some(handle)) =
                    (step.kind == "condition", edge.source_handle.as_deref())
                {
                    match condition_results.get(step.id.as_str()).copied() {
                        Some(passed) => {
                            if (handle == "true" && !passed) || (handle == "false" && passed) {
                                filtered_out = true;
                            }
                        }
                        None => filtered_out = true,
                    }
                }
                if let (true, Some(handle)) = (step.kind == "switch", edge.source_handle.as_deref())
                {
                    match switch_results.get(step.id.as_str()) {
                        Some(matched) => {
                            if handle != matched {
                                filtered_out = true;
                            }
                        }
                        None => filtered_out = true,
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
            let text = resolve(if step.config.is_empty() {
                "请确认是否继续执行"
            } else {
                &step.config
            });
            if runtime.confirm(&step.name, &text).await {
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
            let resolved = resolve(&step.config);
            let run = async {
                let cfg: serde_json::Value =
                    serde_json::from_str(&resolved).map_err(|e| e.to_string())?;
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
    let first = || Outcome::ok("case-0");
    if step.config.is_empty() {
        return first();
    }
    let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&step.config) else {
        return first();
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
        return first();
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
