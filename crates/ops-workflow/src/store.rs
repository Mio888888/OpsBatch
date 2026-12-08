//! Workflows, templates and scheduled tasks in SQLite (port of `commands/workflow.rs`).

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike};
use ops_core::db::Database;
use rusqlite::{params, TransactionBehavior};

use crate::model::{
    parse_nodes_payload, stringify_nodes_payload, Connection, WorkflowRecord, WorkflowSettings,
    WorkflowStatus,
};

const WORKFLOW_COLUMNS: &str =
    "id, name, description, nodes, connections, status, created_at, updated_at";

fn record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowRecord> {
    let nodes_raw: String = row.get(3)?;
    let connections_raw: String = row.get(4)?;
    // A damaged row still shows up (empty) instead of hiding every workflow.
    let payload = parse_nodes_payload(&nodes_raw).unwrap_or(crate::model::WorkflowPayload {
        nodes: Vec::new(),
        settings: WorkflowSettings::default(),
    });
    let connections: Vec<Connection> = serde_json::from_str(if connections_raw.is_empty() {
        "[]"
    } else {
        &connections_raw
    })
    .unwrap_or_default();
    let status: String = row.get(5)?;
    Ok(WorkflowRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        nodes: payload.nodes,
        connections,
        settings: payload.settings,
        status: WorkflowStatus::parse(&status),
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

pub fn list_workflows(db: &Database) -> Result<Vec<WorkflowRecord>, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {WORKFLOW_COLUMNS} FROM workflows ORDER BY updated_at DESC"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], record_from_row)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub fn get_workflow(db: &Database, id: &str) -> Result<WorkflowRecord, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.query_row(
        &format!("SELECT {WORKFLOW_COLUMNS} FROM workflows WHERE id=?1"),
        params![id],
        record_from_row,
    )
    .map_err(|e| e.to_string())
}

pub fn create_workflow(
    db: &Database,
    name: &str,
    description: &str,
) -> Result<WorkflowRecord, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute("INSERT INTO workflows (id, name, description, nodes, connections, status) VALUES (?1, ?2, ?3, '[]', '[]', 'draft')", params![id, name, description]).map_err(|e| e.to_string())?;
    drop(conn);
    get_workflow(db, &id)
}

pub fn update_workflow(db: &Database, workflow: &WorkflowRecord) -> Result<(), String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE workflows SET name=?1, description=?2, nodes=?3, connections=?4, status=?5, updated_at=datetime('now','localtime') WHERE id=?6",
        params![
            workflow.name,
            workflow.description,
            stringify_nodes_payload(&workflow.nodes, workflow.settings),
            serde_json::to_string(&workflow.connections).map_err(|e| e.to_string())?,
            workflow.status.as_str(),
            workflow.id
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_workflow(db: &Database, id: &str) -> Result<(), String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM workflows WHERE id=?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---- templates ----

#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowTemplate {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Raw `nodes` column (payload JSON), kept as text so a template round-trips untouched.
    pub nodes: String,
    pub connections: String,
    pub created_at: String,
}

pub fn list_templates(db: &Database) -> Result<Vec<WorkflowTemplate>, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare("SELECT id, name, description, nodes, connections, created_at FROM workflow_templates ORDER BY name").map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok(WorkflowTemplate {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                nodes: row.get(3)?,
                connections: row.get(4)?,
                created_at: row.get(5)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub fn save_template(
    db: &Database,
    name: &str,
    description: &str,
    nodes: &str,
    connections: &str,
) -> Result<String, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute("INSERT INTO workflow_templates (id, name, description, nodes, connections) VALUES (?1, ?2, ?3, ?4, ?5)", params![id, name, description, nodes, connections]).map_err(|e| e.to_string())?;
    Ok(id)
}

pub fn delete_template(db: &Database, id: &str) -> Result<(), String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM workflow_templates WHERE id=?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---- scheduled tasks ----

#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledTask {
    pub id: String,
    pub name: String,
    pub cron: String,
    pub workflow_id: String,
    pub enabled: bool,
    pub last_run_at: Option<String>,
    pub next_run_at: Option<String>,
    pub created_at: String,
}

pub fn list_scheduled_tasks(db: &Database) -> Result<Vec<ScheduledTask>, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare("SELECT id, name, cron, workflow_id, enabled, last_run_at, next_run_at, created_at FROM scheduled_tasks ORDER BY name").map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok(ScheduledTask {
                id: row.get(0)?,
                name: row.get(1)?,
                cron: row.get(2)?,
                workflow_id: row.get(3)?,
                enabled: row.get::<_, i32>(4)? == 1,
                last_run_at: row.get(5)?,
                next_run_at: row.get(6)?,
                created_at: row.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

const MAX_INTERVAL_SECONDS: i64 = 315_360_000;

/// 校验定时规则格式与未来可触发性，并返回基于 `now` 的下一次预计触发时间。
fn validate_schedule_rule_at(rule: &str, now: NaiveDateTime) -> Result<NaiveDateTime, String> {
    let trimmed = rule.trim();
    if let Some(n) = trimmed.strip_prefix("every:") {
        let secs = n
            .trim()
            .parse::<i64>()
            .map_err(|_| "定时间隔秒数格式无效".to_string())?;
        if !(1..=MAX_INTERVAL_SECONDS).contains(&secs) {
            return Err(format!(
                "定时间隔秒数超出允许范围 (1..={MAX_INTERVAL_SECONDS})"
            ));
        }
        return Duration::try_seconds(secs)
            .and_then(|d| now.checked_add_signed(d))
            .ok_or_else(|| "定时间隔超出有效日期范围".to_string());
    }
    let cron = CronSchedule::parse(trimmed)
        .ok_or_else(|| "无效的 Cron 表达式（需为 every:<秒> 或 5 段 Cron）".to_string())?;
    cron.next_after(now)
        .ok_or_else(|| "该 Cron 表达式在未来无合法触发时间".to_string())
}

pub fn add_scheduled_task_at(
    db: &Database,
    name: &str,
    cron: &str,
    workflow_id: &str,
    now: NaiveDateTime,
) -> Result<String, String> {
    let next_dt = validate_schedule_rule_at(cron, now)?;
    let id = uuid::Uuid::new_v4().to_string();
    let next_run = Some(format_timestamp(next_dt));
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO scheduled_tasks (id, name, cron, workflow_id, enabled, next_run_at) VALUES (?1, ?2, ?3, ?4, 1, ?5)",
        params![id, name, cron, workflow_id, next_run],
    )
    .map_err(|e| e.to_string())?;
    Ok(id)
}

pub fn add_scheduled_task(
    db: &Database,
    name: &str,
    cron: &str,
    workflow_id: &str,
) -> Result<String, String> {
    add_scheduled_task_at(
        db,
        name,
        cron,
        workflow_id,
        chrono::Local::now().naive_local(),
    )
}

pub fn update_scheduled_task(
    db: &Database,
    id: &str,
    name: &str,
    cron: &str,
    workflow_id: &str,
    enabled: bool,
) -> Result<(), String> {
    let now = chrono::Local::now().naive_local();
    let next_dt = validate_schedule_rule_at(cron, now)?;
    let next_run = enabled.then(|| format_timestamp(next_dt));
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE scheduled_tasks SET name=?1, cron=?2, workflow_id=?3, enabled=?4, next_run_at=?5 WHERE id=?6",
        params![name, cron, workflow_id, enabled as i32, next_run, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_scheduled_task(db: &Database, id: &str) -> Result<(), String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM scheduled_tasks WHERE id=?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

const TS_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

fn format_timestamp(dt: NaiveDateTime) -> String {
    dt.format(TS_FORMAT).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CronField {
    allowed: Vec<bool>,
    min: u32,
    wildcard: bool,
}

impl CronField {
    fn parse(spec: &str, min: u32, max: u32, wrap_seven_to_zero: bool) -> Option<Self> {
        let spec = spec.trim();
        if spec.is_empty() {
            return None;
        }
        let size = (max - min + 1) as usize;
        let mut allowed = vec![false; size];
        let wildcard = spec == "*";

        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            let (range_part, step) = match part.split_once('/') {
                Some((lhs, rhs)) => {
                    let s = rhs.parse::<u32>().ok()?;
                    if s == 0 {
                        return None;
                    }
                    (lhs, s)
                }
                None => (part, 1),
            };
            let (start, end) = if range_part == "*" {
                (min, max)
            } else if let Some((a, b)) = range_part.split_once('-') {
                let s = a.parse::<u32>().ok()?;
                let e = b.parse::<u32>().ok()?;
                // 星期字段同时支持 0 与 7 表示周日：必须先于将 7 归 0 校验 `s <= e`，保证 `1-7`/`5-7`/`6-7` 合法
                let raw_max = if wrap_seven_to_zero { max + 1 } else { max };
                if s < min || s > raw_max || e < min || e > raw_max || s > e {
                    return None;
                }
                (s, e)
            } else {
                let mut v = range_part.parse::<u32>().ok()?;
                if wrap_seven_to_zero && v == 7 {
                    v = 0;
                }
                if v < min || v > max {
                    return None;
                }
                if part.contains('/') {
                    (v, max)
                } else {
                    (v, v)
                }
            };
            let mut cur = start;
            while cur <= end {
                let mapped = if wrap_seven_to_zero && cur == 7 {
                    0
                } else {
                    cur
                };
                allowed[(mapped - min) as usize] = true;
                cur = cur.saturating_add(step);
            }
        }

        if !allowed.iter().any(|&v| v) {
            return None;
        }
        Some(Self {
            allowed,
            min,
            wildcard,
        })
    }

    fn matches(&self, value: u32) -> bool {
        value
            .checked_sub(self.min)
            .and_then(|idx| self.allowed.get(idx as usize))
            .copied()
            .unwrap_or(false)
    }
}

/// Pure-Rust 5-field cron schedule (`min hour dom month dow`, plus standard `@hourly`/`@daily` aliases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minute: CronField,
    hour: CronField,
    dom: CronField,
    month: CronField,
    dow: CronField,
}

impl CronSchedule {
    pub fn parse(expr: &str) -> Option<Self> {
        let trimmed = expr.trim();
        let expanded = match trimmed {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            other => other,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        if fields.len() != 5 {
            return None;
        }
        Some(Self {
            minute: CronField::parse(fields[0], 0, 59, false)?,
            hour: CronField::parse(fields[1], 0, 23, false)?,
            dom: CronField::parse(fields[2], 1, 31, false)?,
            month: CronField::parse(fields[3], 1, 12, false)?,
            dow: CronField::parse(fields[4], 0, 6, true)?,
        })
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        let dom_ok = self.dom.matches(date.day());
        let dow_ok = self.dow.matches(date.weekday().num_days_from_sunday());
        match (self.dom.wildcard, self.dow.wildcard) {
            (true, true) => true,
            (false, true) => dom_ok,
            (true, false) => dow_ok,
            // Standard cron: when both DOM and DOW are restricted, either match triggers.
            (false, false) => dom_ok || dow_ok,
        }
    }

    /// Earliest timestamp strictly greater than `after` that matches this cron schedule.
    pub fn next_after(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let base =
            after.date().and_hms_opt(after.hour(), after.minute(), 0)? + Duration::minutes(1);
        let mut dt = base;
        let max_year = dt.year() + 5;

        while dt.year() <= max_year {
            if !self.month.matches(dt.month()) {
                let (y, m) = if dt.month() == 12 {
                    (dt.year() + 1, 1)
                } else {
                    (dt.year(), dt.month() + 1)
                };
                dt = NaiveDate::from_ymd_opt(y, m, 1)?.and_hms_opt(0, 0, 0)?;
                continue;
            }
            if !self.day_matches(dt.date()) {
                let next_day = dt.date().succ_opt()?;
                dt = next_day.and_hms_opt(0, 0, 0)?;
                continue;
            }
            if !self.hour.matches(dt.hour()) {
                dt = dt.date().and_hms_opt(dt.hour(), 0, 0)? + Duration::hours(1);
                continue;
            }
            if !self.minute.matches(dt.minute()) {
                dt += Duration::minutes(1);
                continue;
            }
            return Some(dt);
        }
        None
    }
}

enum ScheduleRule {
    Interval(i64),
    Cron(CronSchedule),
    Never,
}

fn parse_schedule_rule(rule: &str) -> ScheduleRule {
    if let Some(n) = rule.trim().strip_prefix("every:") {
        let secs = n.trim().parse::<i64>().unwrap_or(0);
        return if (1..=MAX_INTERVAL_SECONDS).contains(&secs) {
            ScheduleRule::Interval(secs)
        } else {
            ScheduleRule::Never
        };
    }
    if let Some(cron) = CronSchedule::parse(rule) {
        return ScheduleRule::Cron(cron);
    }
    ScheduleRule::Never
}

/// Compute the next fire timestamp after `from` for either `every:N` or a 5-field cron expression.
pub fn next_run_time(rule: &str, from: NaiveDateTime) -> Option<NaiveDateTime> {
    match parse_schedule_rule(rule) {
        ScheduleRule::Interval(secs) => {
            Duration::try_seconds(secs).and_then(|d| from.checked_add_signed(d))
        }
        ScheduleRule::Cron(cron) => cron.next_after(from),
        ScheduleRule::Never => None,
    }
}

/// Seconds between runs for a rule: `every:N`; anything else is treated as hourly, a broken `N` as "never".
pub fn interval_seconds(rule: &str) -> i64 {
    match rule.strip_prefix("every:") {
        Some(n) => n.trim().parse::<i64>().unwrap_or(0),
        None => 3600,
    }
}

/// 判定定时任务在 `now` 是否到期；若到期则同时基于同一解析规则计算下一次计划触发时间，避免重复解析。
fn due_next_run_time(task: &ScheduledTask, now: NaiveDateTime) -> Option<Option<NaiveDateTime>> {
    if !task.enabled {
        return None;
    }
    let rule = parse_schedule_rule(&task.cron);
    if matches!(rule, ScheduleRule::Never) {
        return None;
    }
    if let Some(next) = task
        .next_run_at
        .as_deref()
        .and_then(|nr| NaiveDateTime::parse_from_str(nr, TS_FORMAT).ok())
    {
        if next > now {
            return None;
        }
    }
    let parsed_last = task
        .last_run_at
        .as_deref()
        .map(|lr| NaiveDateTime::parse_from_str(lr, TS_FORMAT));
    let due = match &rule {
        ScheduleRule::Never => false,
        ScheduleRule::Interval(interval) => match parsed_last {
            None | Some(Err(_)) => true,
            Some(Ok(last)) => now.signed_duration_since(last).num_seconds() >= *interval,
        },
        ScheduleRule::Cron(cron) => match parsed_last {
            None | Some(Err(_)) => cron.next_after(now).is_some(),
            Some(Ok(last)) => cron.next_after(last).is_some_and(|next| next <= now),
        },
    };
    if !due {
        return None;
    }
    let next_run = match rule {
        ScheduleRule::Interval(secs) => {
            Duration::try_seconds(secs).and_then(|d| now.checked_add_signed(d))
        }
        ScheduleRule::Cron(cron) => cron.next_after(now),
        ScheduleRule::Never => None,
    };
    Some(next_run)
}

fn is_task_due(task: &ScheduledTask, now: NaiveDateTime) -> bool {
    due_next_run_time(task, now).is_some()
}

/// Enabled tasks that are due at `now`.
pub fn due_tasks(tasks: &[ScheduledTask], now: NaiveDateTime) -> Vec<String> {
    tasks
        .iter()
        .filter(|t| is_task_due(t, now))
        .map(|t| format!("{}: {} (到期)", t.id, t.name))
        .collect()
}

pub fn check_scheduled_tasks(db: &Database) -> Result<Vec<String>, String> {
    Ok(due_tasks(
        &list_scheduled_tasks(db)?,
        chrono::Local::now().naive_local(),
    ))
}

/// Atomically claim all enabled tasks that are due at `now` using an `IMMEDIATE` SQLite transaction
/// with compare-and-swap on `last_run_at`, preventing concurrent schedulers from double-firing.
pub fn claim_due_scheduled_tasks_at(
    db: &Database,
    now: NaiveDateTime,
) -> Result<Vec<ScheduledTask>, String> {
    let now_str = format_timestamp(now);
    // 前置只读快检（命中 idx_scheduled_tasks_enabled_next 索引），无候选任务时免开 IMMEDIATE 写锁。
    {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        let mut probe = conn
            .prepare_cached(
                "SELECT 1 FROM scheduled_tasks WHERE enabled=1 AND (next_run_at IS NULL OR next_run_at = '' OR next_run_at <= ?1) LIMIT 1",
            )
            .map_err(|e| e.to_string())?;
        let has_candidate = probe
            .query_row(params![&now_str], |_| Ok(true))
            .unwrap_or(false);
        if !has_candidate {
            return Ok(Vec::new());
        }
    }

    let mut conn = db.pool.get().map_err(|e| e.to_string())?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let tasks = {
        let mut stmt = tx
            .prepare_cached("SELECT id, name, cron, workflow_id, enabled, last_run_at, next_run_at, created_at FROM scheduled_tasks WHERE enabled=1 ORDER BY name")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ScheduledTask {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    cron: row.get(2)?,
                    workflow_id: row.get(3)?,
                    enabled: row.get::<_, i32>(4)? == 1,
                    last_run_at: row.get(5)?,
                    next_run_at: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        rows
    };

    let mut claimed = Vec::new();
    {
        let mut update_stmt = tx
            .prepare_cached(
                "UPDATE scheduled_tasks SET last_run_at=?1, next_run_at=?2 WHERE id=?3 AND enabled=1 AND last_run_at IS ?4",
            )
            .map_err(|e| e.to_string())?;
        for mut task in tasks {
            let Some(next_dt) = due_next_run_time(&task, now) else {
                continue;
            };
            let next_run = next_dt.map(format_timestamp);
            let updated = update_stmt
                .execute(params![now_str, next_run, task.id, task.last_run_at])
                .map_err(|e| e.to_string())?;
            if updated == 1 {
                task.last_run_at = Some(now_str.clone());
                task.next_run_at = next_run;
                claimed.push(task);
            }
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(claimed)
}

pub fn claim_due_scheduled_tasks(db: &Database) -> Result<Vec<ScheduledTask>, String> {
    claim_due_scheduled_tasks_at(db, chrono::Local::now().naive_local())
}

/// Stamp `last_run_at` and recompute `next_run_at` after a scheduled run started.
pub fn mark_task_ran(db: &Database, id: &str) -> Result<(), String> {
    let now = chrono::Local::now().naive_local();
    let now_str = format_timestamp(now);
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let cron: Option<String> = conn
        .query_row(
            "SELECT cron FROM scheduled_tasks WHERE id=?1",
            params![id],
            |row| row.get(0),
        )
        .ok();
    let next_run = cron
        .as_deref()
        .and_then(|rule| next_run_time(rule, now))
        .map(format_timestamp);
    conn.execute(
        "UPDATE scheduled_tasks SET last_run_at=?1, next_run_at=?2 WHERE id=?3",
        params![now_str, next_run, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CanvasNode;

    fn core() -> ops_core::Core {
        ops_core::Core::open_temp("wf").unwrap()
    }

    #[test]
    fn workflows_round_trip_through_sqlite() {
        let core = core();
        let db = &core.db;
        let created = create_workflow(db, "发布", "上线流程").unwrap();
        assert_eq!(
            (created.status, created.nodes.len()),
            (WorkflowStatus::Draft, 0)
        );
        let mut wf = created.clone();
        wf.nodes = vec![
            CanvasNode::new("n1", "selectHost", "主机", r#"{"hostIds":["h1"]}"#),
            CanvasNode::new("n2", "command", "重启", "systemctl restart app"),
        ];
        wf.connections = vec![Connection {
            id: "e1".into(),
            from_id: "n1".into(),
            to_id: "n2".into(),
            source_handle: None,
        }];
        wf.settings = WorkflowSettings {
            default_node_interval_seconds: 2.0,
        };
        wf.status = WorkflowStatus::Ready;
        update_workflow(db, &wf).unwrap();
        let back = get_workflow(db, &wf.id).unwrap();
        assert_eq!(
            (back.nodes, back.connections, back.settings, back.status),
            (
                wf.nodes.clone(),
                wf.connections.clone(),
                wf.settings,
                WorkflowStatus::Ready
            )
        );
        assert_eq!(list_workflows(db).unwrap().len(), 1);
        delete_workflow(db, &wf.id).unwrap();
        assert!(list_workflows(db).unwrap().is_empty());
    }

    #[test]
    fn damaged_rows_stay_visible_and_empty() {
        let core = core();
        let wf = create_workflow(&core.db, "坏数据", "").unwrap();
        core.db
            .pool
            .get()
            .unwrap()
            .execute(
                "UPDATE workflows SET nodes='oops', connections='{' WHERE id=?1",
                params![wf.id],
            )
            .unwrap();
        let got = list_workflows(&core.db).unwrap();
        assert_eq!(
            (got.len(), got[0].nodes.len(), got[0].connections.len()),
            (1, 0, 0)
        );
    }

    #[test]
    fn templates_keep_their_text_and_sort_by_name() {
        let core = core();
        let payload = stringify_nodes_payload(
            &[CanvasNode::new("a", "start", "s", "")],
            WorkflowSettings::default(),
        );
        let b = save_template(&core.db, "B 模板", "d", &payload, "[]").unwrap();
        save_template(&core.db, "A 模板", "", &payload, "[]").unwrap();
        let list = list_templates(&core.db).unwrap();
        assert_eq!(
            list.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["A 模板", "B 模板"]
        );
        assert_eq!(list[1].nodes, payload);
        delete_template(&core.db, &b).unwrap();
        assert_eq!(list_templates(&core.db).unwrap().len(), 1);
    }

    #[test]
    fn scheduled_tasks_crud_and_due_rules() {
        let core = core();
        let wf = create_workflow(&core.db, "w", "").unwrap();
        let id = add_scheduled_task(&core.db, "每分钟", "every:60", &wf.id).unwrap();
        let t = &list_scheduled_tasks(&core.db).unwrap()[0];
        assert_eq!((t.enabled, t.last_run_at.as_deref()), (true, None));
        update_scheduled_task(&core.db, &id, "每分钟", "every:60", &wf.id, false).unwrap();
        assert!(!list_scheduled_tasks(&core.db).unwrap()[0].enabled);

        let now =
            NaiveDateTime::parse_from_str("2026-01-01 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        let task = |cron: &str, last: Option<&str>, enabled: bool| ScheduledTask {
            id: "i".into(),
            name: "n".into(),
            cron: cron.into(),
            workflow_id: "w".into(),
            enabled,
            last_run_at: last.map(str::to_string),
            next_run_at: None,
            created_at: String::new(),
        };
        let due = |t: ScheduledTask| !due_tasks(&[t], now).is_empty();
        assert!(due(task("every:60", None, true)), "never ran");
        assert!(due(task("every:60", Some("2026-01-01 11:58:59"), true)));
        assert!(
            !due(task("every:60", Some("2026-01-01 11:59:30"), true)),
            "ran 30s ago"
        );
        assert!(!due(task("every:60", None, false)), "disabled");
        assert!(!due(task("every:0", None, true)) && !due(task("every:x", None, true)));
        assert!(
            due(task("every:60", Some("garbage"), true)),
            "unreadable timestamps count as due"
        );
        assert!(
            due(task("0 * * * *", Some("2026-01-01 11:30:00"), true)),
            "top-of-hour cron fires at 12:00:00"
        );
        assert!(
            !due(task("30 * * * *", Some("2026-01-01 11:30:00"), true)),
            "next :30 fire is 12:30:00"
        );
        assert!(
            !due(task("unknown-rule", Some("2026-01-01 11:30:00"), true)),
            "unknown rules fall back to hourly"
        );
        assert_eq!(
            due_tasks(&[task("every:1", None, true)], now),
            vec!["i: n (到期)"]
        );

        mark_task_ran(&core.db, &id).unwrap();
        let after = &list_scheduled_tasks(&core.db).unwrap()[0];
        assert!(after.last_run_at.is_some());
        assert!(after.next_run_at.is_some());
        delete_scheduled_task(&core.db, &id).unwrap();
        assert!(list_scheduled_tasks(&core.db).unwrap().is_empty());
        assert_eq!(check_scheduled_tasks(&core.db).unwrap().len(), 0);
    }

    #[test]
    fn cron_schedule_matches_expressions_and_atomic_claim_prevents_double_fire() {
        let t0 = NaiveDateTime::parse_from_str("2026-01-01 11:40:00", TS_FORMAT).unwrap();
        assert_eq!(
            next_run_time("*/15 * * * *", t0),
            Some(NaiveDateTime::parse_from_str("2026-01-01 11:45:00", TS_FORMAT).unwrap())
        );
        assert_eq!(
            next_run_time("30 14 * * 1-5", t0),
            Some(NaiveDateTime::parse_from_str("2026-01-01 14:30:00", TS_FORMAT).unwrap())
        );
        assert_eq!(
            next_run_time("0 0 29 2 *", t0),
            Some(NaiveDateTime::parse_from_str("2028-02-29 00:00:00", TS_FORMAT).unwrap())
        );

        let core = core();
        let wf = create_workflow(&core.db, "w", "").unwrap();
        // Created at 11:40:00 -> next_run_at is 11:45:00; must NOT fire immediately before next_run_at.
        let id = add_scheduled_task_at(&core.db, "cron", "*/15 * * * *", &wf.id, t0).unwrap();
        assert!(
            claim_due_scheduled_tasks_at(&core.db, t0)
                .unwrap()
                .is_empty(),
            "newly created task must not be claimed at creation time"
        );
        let just_before = NaiveDateTime::parse_from_str("2026-01-01 11:44:59", TS_FORMAT).unwrap();
        assert!(
            claim_due_scheduled_tasks_at(&core.db, just_before)
                .unwrap()
                .is_empty(),
            "newly created task must not be claimed before next_run_at"
        );

        // At 11:45:00 it becomes due and is claimed atomically once.
        let t1 = NaiveDateTime::parse_from_str("2026-01-01 11:45:00", TS_FORMAT).unwrap();
        let first = claim_due_scheduled_tasks_at(&core.db, t1).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, id);
        // Re-claiming at the same instant returns nothing (atomic CAS).
        let second = claim_due_scheduled_tasks_at(&core.db, t1).unwrap();
        assert!(second.is_empty());
        // At 12:00:00 it becomes due again.
        let t2 = NaiveDateTime::parse_from_str("2026-01-01 12:00:00", TS_FORMAT).unwrap();
        let third = claim_due_scheduled_tasks_at(&core.db, t2).unwrap();
        assert_eq!(third.len(), 1);

        // Also verify interval task honors next_run_at before first run, and legacy rows without
        // next_run_at (Tauri 0.x compatibility) remain due.
        let interval_id = add_scheduled_task_at(&core.db, "int", "every:60", &wf.id, t0).unwrap();
        assert!(claim_due_scheduled_tasks_at(&core.db, t0)
            .unwrap()
            .is_empty());
        let t_int = NaiveDateTime::parse_from_str("2026-01-01 11:41:00", TS_FORMAT).unwrap();
        let claimed_int = claim_due_scheduled_tasks_at(&core.db, t_int).unwrap();
        assert_eq!(claimed_int.len(), 1);
        assert_eq!(claimed_int[0].id, interval_id);
        assert!(claim_due_scheduled_tasks_at(&core.db, t_int)
            .unwrap()
            .is_empty());

        let legacy = ScheduledTask {
            id: "legacy".into(),
            name: "legacy".into(),
            cron: "every:60".into(),
            workflow_id: wf.id.clone(),
            enabled: true,
            last_run_at: None,
            next_run_at: Some("unparseable".into()),
            created_at: String::new(),
        };
        assert!(!due_tasks(&[legacy], t0).is_empty());

        let never_with_past_next = ScheduledTask {
            id: "never".into(),
            name: "never".into(),
            cron: "every:0".into(),
            workflow_id: wf.id,
            enabled: true,
            last_run_at: None,
            next_run_at: Some("2025-01-01 00:00:00".into()),
            created_at: String::new(),
        };
        assert!(due_tasks(&[never_with_past_next], t0).is_empty());
    }

    #[test]
    fn interval_rules() {
        assert_eq!(interval_seconds("every:60"), 60);
        assert_eq!(interval_seconds("every: 90 "), 90);
        assert_eq!(interval_seconds("every:abc"), 0);
        assert_eq!(interval_seconds("0 * * * *"), 3600);
    }

    #[test]
    fn cron_dow_seven_ranges_and_overflow_never_fire_guards() {
        // 星期范围 1-7 与 5-7 均合法（0/7 表示周日），2026-01-04 为周日
        let sat = NaiveDateTime::parse_from_str("2026-01-03 10:00:00", TS_FORMAT).unwrap();
        assert_eq!(
            next_run_time("0 2 * * 5-7", sat),
            Some(NaiveDateTime::parse_from_str("2026-01-04 02:00:00", TS_FORMAT).unwrap())
        );
        assert_eq!(
            next_run_time("0 2 * * 1-7", sat),
            Some(NaiveDateTime::parse_from_str("2026-01-04 02:00:00", TS_FORMAT).unwrap())
        );

        // 极大 every:N 与不可达日历日期 (2月31日) 不得 panic 且不可入库或首次误触发
        assert_eq!(next_run_time("every:9999999999999999", sat), None);
        assert_eq!(next_run_time("unknown-rule", sat), None);
        assert_eq!(next_run_time("0 0 31 2 *", sat), None);

        let core = core();
        let wf = create_workflow(&core.db, "guard", "").unwrap();
        assert!(add_scheduled_task(&core.db, "bad", "0 0 31 2 *", &wf.id).is_err());
        assert!(add_scheduled_task(&core.db, "bad2", "unknown-rule", &wf.id).is_err());
        assert!(add_scheduled_task(&core.db, "bad3", "every:9999999999999999", &wf.id).is_err());

        let impossible_task = ScheduledTask {
            id: "imp".into(),
            name: "imp".into(),
            cron: "0 0 31 2 *".into(),
            workflow_id: wf.id,
            enabled: true,
            last_run_at: None,
            next_run_at: None,
            created_at: String::new(),
        };
        assert!(due_tasks(&[impossible_task], sat).is_empty());
    }
}
