use crate::ctx::Ctx;
use dashmap::DashMap;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;

use ops_core::db::Database;
use ops_core::security::{clamp_execution_concurrency, truncate_output_lossy};

/// Single-host execution outcome stored into `execution_details`.
struct HostExecOutcome {
    host_id: String,
    host_name: String,
    status: &'static str,
    output: String,
    exit_code: i32,
    duration_ms: u64,
    record_asciinema: bool,
}

fn active_cancellations() -> &'static DashMap<String, watch::Sender<bool>> {
    static MAP: OnceLock<DashMap<String, watch::Sender<bool>>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionHistory {
    pub id: String,
    pub command: String,
    pub host_ids: String,
    pub host_count: i32,
    pub success_count: i32,
    pub fail_count: i32,
    pub started_at: String,
    pub completed_at: String,
    pub duration: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryDetail {
    pub host_id: String,
    pub host_name: String,
    pub status: String,
    pub output: String,
    pub exit_code: i32,
    pub duration: i64,
}

fn is_cancelled_in_db(db: &Database, task_id: &str) -> bool {
    let Ok(conn) = db.pool.get() else {
        return false;
    };
    conn.query_row(
        "SELECT 1 FROM execution_cancellations WHERE task_id=?1 LIMIT 1",
        params![task_id],
        |_| Ok(()),
    )
    .is_ok()
}

pub async fn list_execution_history(db: &Database) -> Result<Vec<ExecutionHistory>, String> {
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, command, host_ids, host_count, success_count, fail_count, started_at, completed_at, duration FROM execution_history ORDER BY started_at DESC LIMIT 100",
            )
            .map_err(|e| e.to_string())?;
        let history = stmt
            .query_map([], |row| {
                Ok(ExecutionHistory {
                    id: row.get(0)?,
                    command: row.get(1)?,
                    host_ids: row.get(2)?,
                    host_count: row.get(3)?,
                    success_count: row.get(4)?,
                    fail_count: row.get(5)?,
                    started_at: row.get(6)?,
                    // still NULL while the task runs
                    completed_at: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    duration: row.get(8)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(history)
    })
    .await?
}

pub async fn get_execution_detail(
    db: &Database,
    history_id: String,
) -> Result<Vec<HistoryDetail>, String> {
    let pool = db.pool.clone();
    ops_core::rt::run_blocking(move || {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT host_id, host_name, status, output, exit_code, duration FROM execution_details WHERE history_id=?1 ORDER BY host_name",
            )
            .map_err(|e| e.to_string())?;
        let details = stmt
            .query_map(params![history_id], |row| {
                Ok(HistoryDetail {
                    host_id: row.get(0)?,
                    host_name: row.get(1)?,
                    status: row.get(2)?,
                    output: row.get(3)?,
                    exit_code: row.get(4)?,
                    duration: row.get(5)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(details)
    })
    .await?
}

fn emit_host_output(app: &Arc<Ctx>, task_id: &str, outcome: &HostExecOutcome) {
    app.emit(
        &format!("exec:{}:output", task_id),
        serde_json::json!({
            "hostId": outcome.host_id,
            "hostName": outcome.host_name,
            "status": outcome.status,
            "output": outcome.output,
            "exitCode": outcome.exit_code,
            "duration": outcome.duration_ms,
        }),
    );
}

#[allow(clippy::too_many_arguments)] // Tauri command 参数与前端调用一一对应，无法合并
pub fn execute_command(
    app: Arc<Ctx>,
    db: &Database,
    task_id: String,
    host_ids: Vec<String>,
    command: String,
    concurrency: u32,
    timeout: u64,
    quick_action_id: Option<String>,
) -> Result<String, String> {
    // Batch-load all hosts and jump chains in at most 2 SQL queries.
    let hosts = crate::hosts::load_hosts_batch(db, &app.registry, &host_ids)?;

    let host_count = host_ids.len() as i32;
    let host_ids_str = serde_json::to_string(&host_ids).unwrap_or_default();
    let qa_id_for_insert = quick_action_id.clone();

    // Save execution history (with optional quick_action_id)
    {
        let conn = db.pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO execution_history (id, command, host_ids, host_count, success_count, fail_count, started_at, duration, quick_action_id) VALUES (?1, ?2, ?3, ?4, 0, 0, datetime('now','localtime'), 0, ?5)",
            params![task_id, command, host_ids_str, host_count, qa_id_for_insert],
        )
        .map_err(|e| e.to_string())?;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    active_cancellations().insert(task_id.clone(), cancel_tx.clone());
    if is_cancelled_in_db(db, &task_id) {
        let _ = cancel_tx.send(true);
    }
    drop(cancel_tx);

    let task_id_arc: Arc<str> = Arc::from(task_id.as_str());
    let cmd_arc: Arc<str> = Arc::from(command.as_str());
    let max_concurrent = clamp_execution_concurrency(concurrency) as usize;

    ops_core::rt::spawn(async move {
        let start = Instant::now();
        let mut success_count = 0u32;
        let mut fail_count = 0u32;

        ops_core::log::emit_log(
            &app,
            "info",
            "execution",
            &format!("Execute command [{}], {} host(s)", cmd_arc, host_count),
            "backend",
        );

        let semaphore = Arc::new(Semaphore::new(max_concurrent));
        let mut join_set: JoinSet<HostExecOutcome> = JoinSet::new();
        let mut outcomes: Vec<HostExecOutcome> = Vec::with_capacity(hosts.len());

        let cancelled_outcome = |host_id: String, host_name: String| HostExecOutcome {
            host_id,
            host_name,
            status: "failed",
            output: "[已取消]".to_string(),
            exit_code: -1,
            duration_ms: 0,
            record_asciinema: false,
        };

        for (hid, host_name, config, jump_configs) in hosts {
            let mut host_cancel_rx = cancel_rx.clone();
            if *host_cancel_rx.borrow() {
                let outcome = cancelled_outcome(hid, host_name);
                emit_host_output(&app, &task_id_arc, &outcome);
                outcomes.push(outcome);
                continue;
            }

            let permit = tokio::select! {
                biased;
                changed = host_cancel_rx.changed() => {
                    if changed.is_ok() && *host_cancel_rx.borrow() {
                        let outcome = cancelled_outcome(hid, host_name);
                        emit_host_output(&app, &task_id_arc, &outcome);
                        outcomes.push(outcome);
                        continue;
                    }
                    match semaphore.clone().acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => break,
                    }
                }
                permit = semaphore.clone().acquire_owned() => match permit {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };

            if *host_cancel_rx.borrow() {
                drop(permit);
                let outcome = cancelled_outcome(hid, host_name);
                emit_host_output(&app, &task_id_arc, &outcome);
                outcomes.push(outcome);
                continue;
            }

            let app_spawn = app.clone();
            let task_id_spawn = Arc::clone(&task_id_arc);
            let cmd_spawn = Arc::clone(&cmd_arc);

            join_set.spawn(async move {
                let _permit = permit;
                if *host_cancel_rx.borrow() {
                    let outcome = HostExecOutcome {
                        host_id: hid,
                        host_name,
                        status: "failed",
                        output: "[已取消]".to_string(),
                        exit_code: -1,
                        duration_ms: 0,
                        record_asciinema: false,
                    };
                    emit_host_output(&app_spawn, &task_id_spawn, &outcome);
                    return outcome;
                }

                app_spawn.emit(&format!("exec:{}:start", task_id_spawn), &hid);
                let host_start = Instant::now();
                let pool = app_spawn.registry.clone();

                // 若已收到取消信号则立即中断等待并关闭远端执行通道
                let mut exec_cancel_rx = host_cancel_rx.clone();
                match pool
                    .execute_with_result_cancellable_async(
                        &hid,
                        &config,
                        &jump_configs,
                        &cmd_spawn,
                        timeout,
                        Some(&mut exec_cancel_rx),
                    )
                    .await
                {
                    Ok(exec_res) => {
                        let outcome = HostExecOutcome {
                            host_id: hid,
                            host_name,
                            status: if exec_res.success {
                                "success"
                            } else {
                                "failed"
                            },
                            output: truncate_output_lossy(exec_res.output),
                            exit_code: exec_res.exit_code,
                            duration_ms: exec_res.duration_ms,
                            record_asciinema: true,
                        };
                        emit_host_output(&app_spawn, &task_id_spawn, &outcome);
                        outcome
                    }
                    Err(err) if err == "[已取消]" => {
                        let outcome = HostExecOutcome {
                            host_id: hid,
                            host_name,
                            status: "failed",
                            output: err,
                            exit_code: -1,
                            duration_ms: host_start.elapsed().as_millis() as u64,
                            record_asciinema: false,
                        };
                        emit_host_output(&app_spawn, &task_id_spawn, &outcome);
                        outcome
                    }
                    Err(err) => {
                        let outcome = HostExecOutcome {
                            host_id: hid,
                            host_name,
                            status: if err.contains("超时") {
                                "timeout"
                            } else {
                                "failed"
                            },
                            output: truncate_output_lossy(err),
                            exit_code: -1,
                            duration_ms: host_start.elapsed().as_millis() as u64,
                            record_asciinema: true,
                        };
                        emit_host_output(&app_spawn, &task_id_spawn, &outcome);
                        outcome
                    }
                }
            });
        }

        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(outcome) => outcomes.push(outcome),
                Err(err) => {
                    eprintln!("[Exec] Host task join error: {}", err);
                    fail_count += 1;
                }
            }
        }

        active_cancellations().remove(&*task_id_arc);

        for outcome in &outcomes {
            if outcome.status == "success" {
                success_count += 1;
            } else {
                fail_count += 1;
            }
        }

        let duration_ms = start.elapsed().as_millis() as i32;
        let app_db = app.clone();
        let task_id_db = task_id_arc.to_string();
        let cmd_db = cmd_arc.to_string();
        let qa_db = quick_action_id.clone();

        // Single blocking offload for detail transaction, history update, and asciinema logs.
        let _ = ops_core::rt::run_blocking(move || {
            for outcome in &outcomes {
                if outcome.record_asciinema {
                    let _ = ops_core::asciinema::write_asciinema_recording(
                        &app_db,
                        task_id_db.clone(),
                        outcome.host_id.clone(),
                        outcome.host_name.clone(),
                        cmd_db.clone(),
                        outcome.output.clone(),
                    );
                }
            }

            let db = app_db.core.db.clone();
            if let Ok(mut conn) = db.pool.get() {
                if let Ok(tx) = conn.transaction() {
                    if let Ok(mut stmt) = tx.prepare(
                        "INSERT INTO execution_details (history_id, host_id, host_name, status, output, exit_code, duration) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    ) {
                        for outcome in &outcomes {
                            if let Err(e) = stmt.execute(params![
                                &task_id_db,
                                &outcome.host_id,
                                &outcome.host_name,
                                outcome.status,
                                &outcome.output,
                                outcome.exit_code,
                                outcome.duration_ms as i64,
                            ]) {
                                eprintln!("[Exec] DB insert failed host={}: {}", outcome.host_id, e);
                            }
                        }
                    }
                    let _ = tx.execute(
                        "UPDATE execution_history SET success_count=?1, fail_count=?2, completed_at=datetime('now','localtime'), duration=?3 WHERE id=?4",
                        params![success_count, fail_count, duration_ms, &task_id_db],
                    );
                    let _ = tx.execute(
                        "DELETE FROM execution_cancellations WHERE task_id=?1",
                        params![&task_id_db],
                    );
                    if let Some(ref qa_id) = qa_db {
                        let qa_status = if fail_count == 0 {
                            "success"
                        } else if success_count == 0 {
                            "failed"
                        } else {
                            "partial"
                        };
                        let _ = tx.execute(
                            "UPDATE quick_actions SET last_run_at=datetime('now','localtime'), last_status=?1 WHERE id=?2",
                            params![qa_status, qa_id],
                        );
                    }
                    if let Err(e) = tx.commit() {
                        eprintln!("[Exec] DB transaction commit failed: {}", e);
                    }
                }
            }
        })
        .await;

        app.emit(
            &format!("exec:{}:done", task_id_arc),
            serde_json::json!({
                "successCount": success_count,
                "failCount": fail_count,
                "duration": duration_ms,
            }),
        );

        let (level, summary) = if fail_count == 0 {
            (
                "success",
                format!(
                    "Command [{}]: all succeeded ({} host(s), {}ms)",
                    cmd_arc, success_count, duration_ms
                ),
            )
        } else if success_count == 0 {
            (
                "error",
                format!(
                    "Command [{}]: all failed ({} host(s), {}ms)",
                    cmd_arc, fail_count, duration_ms
                ),
            )
        } else {
            (
                "warn",
                format!(
                    "Command [{}]: {} succeeded, {} failed ({}ms)",
                    cmd_arc, success_count, fail_count, duration_ms
                ),
            )
        };
        ops_core::log::emit_log(&app, level, "execution", &summary, "backend");
    });

    Ok(task_id)
}

pub async fn cancel_execution(db: &Database, task_id: String) -> Result<(), String> {
    if let Some(tx) = active_cancellations().get(&task_id) {
        let _ = tx.send(true);
    }
    let pool = db.pool.clone();
    let tid = task_id.clone();
    ops_core::rt::run_blocking(move || -> Result<(), String> {
        let conn = pool.get().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO execution_cancellations (task_id) VALUES (?1) ON CONFLICT(task_id) DO UPDATE SET cancelled_at=datetime('now','localtime')",
            params![tid],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await??;
    if let Some(tx) = active_cancellations().get(&task_id) {
        let _ = tx.send(true);
    }
    Ok(())
}
