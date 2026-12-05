//! Background scheduler for workflow scheduled tasks: polls every 10s after the vault unlocks,
//! claims due tasks atomically in SQLite, executes non-empty workflows concurrently, and stops cleanly on quit.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gpui_kit::{App, BackgroundExecutor, Global, Task};
use ops_ssh::Ctx;
use ops_workflow::executor::{
    execute_workflow_with, ProgressEvent, LOG_CYCLE_DETECTED, LOG_NO_ENABLED_STEPS,
    LOG_USER_TERMINATED,
};
use ops_workflow::model::collect_workflow_host_ids;

use super::runtime::{AppRuntime, ConfirmRequest};
use super::store::WorkflowHandle;

const POLL_INTERVAL: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_SCHEDULED_WORKFLOWS: usize = 8;

struct SchedulerCoord {
    running_tasks: parking_lot::Mutex<HashSet<String>>,
    semaphore: Arc<tokio::sync::Semaphore>,
}

fn scheduler_coord() -> &'static SchedulerCoord {
    static COORD: OnceLock<SchedulerCoord> = OnceLock::new();
    COORD.get_or_init(|| SchedulerCoord {
        running_tasks: parking_lot::Mutex::new(HashSet::new()),
        semaphore: Arc::new(tokio::sync::Semaphore::new(
            MAX_CONCURRENT_SCHEDULED_WORKFLOWS,
        )),
    })
}

/// 定时任务运行占位守卫：无论执行完成、失败或任务被丢弃，析构时自动从 `running_tasks` 中释放。
struct RunningTaskGuard {
    task_id: Option<String>,
}

impl RunningTaskGuard {
    fn try_acquire(task_id: &str) -> Option<Self> {
        let mut running = scheduler_coord().running_tasks.lock();
        if running.insert(task_id.to_string()) {
            Some(Self {
                task_id: Some(task_id.to_string()),
            })
        } else {
            None
        }
    }
}

impl Drop for RunningTaskGuard {
    fn drop(&mut self) {
        if let Some(id) = self.task_id.take() {
            scheduler_coord().running_tasks.lock().remove(&id);
        }
    }
}

static ACTIVE_STOP: OnceLock<parking_lot::Mutex<Arc<AtomicBool>>> = OnceLock::new();

fn active_stop_slot() -> &'static parking_lot::Mutex<Arc<AtomicBool>> {
    ACTIVE_STOP.get_or_init(|| parking_lot::Mutex::new(Arc::new(AtomicBool::new(false))))
}

fn current_stop_flag() -> Arc<AtomicBool> {
    active_stop_slot().lock().clone()
}

fn install_fresh_stop_flag() -> Arc<AtomicBool> {
    let fresh = Arc::new(AtomicBool::new(false));
    *active_stop_slot().lock() = fresh.clone();
    fresh
}

fn release_stop_flag(flag: &Arc<AtomicBool>) {
    let mut guard = active_stop_slot().lock();
    if Arc::ptr_eq(&*guard, flag) {
        *guard = Arc::new(AtomicBool::new(false));
    }
}

struct SchedulerGlobal {
    _task: Task<()>,
}

impl Global for SchedulerGlobal {}

/// Claim all due scheduled tasks atomically and launch each valid workflow concurrently.
pub async fn tick_scheduled_tasks(
    ctx: Arc<Ctx>,
    executor: BackgroundExecutor,
) -> Result<usize, String> {
    tick_scheduled_tasks_with_stop(ctx, executor, current_stop_flag()).await
}

async fn tick_scheduled_tasks_with_stop(
    ctx: Arc<Ctx>,
    executor: BackgroundExecutor,
    stop: Arc<AtomicBool>,
) -> Result<usize, String> {
    if stop.load(Ordering::Acquire) {
        return Ok(0);
    }
    let db = ctx.core.db.clone();
    let tasks =
        ops_core::rt::run_blocking(move || ops_workflow::store::claim_due_scheduled_tasks(&db))
            .await
            .and_then(|r| r)?;
    let claimed = tasks.len();
    if tasks.is_empty() || stop.load(Ordering::Acquire) {
        return Ok(claimed);
    }

    let db = ctx.core.db.clone();
    let loaded = ops_core::rt::run_blocking(move || {
        tasks
            .into_iter()
            .map(|task| {
                let workflow = ops_workflow::store::get_workflow(&db, &task.workflow_id);
                (task, workflow)
            })
            .collect::<Vec<_>>()
    })
    .await?;

    for (task, workflow_result) in loaded {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let workflow = match workflow_result {
            Ok(wf) if wf.nodes.is_empty() => {
                ops_core::log::emit_log(
                    &ctx.core,
                    "warn",
                    "workflow",
                    &format!(
                        "跳过定时任务「{}」（{}）：工作流「{}」（{}）没有节点",
                        task.name, task.id, wf.name, wf.id
                    ),
                    "backend",
                );
                continue;
            }
            Ok(wf) => wf,
            Err(err) => {
                ops_core::log::emit_log(
                    &ctx.core,
                    "warn",
                    "workflow",
                    &format!(
                        "跳过定时任务「{}」（{}）：工作流 {} 已删除或无法加载（{err}）",
                        task.name, task.id, task.workflow_id
                    ),
                    "backend",
                );
                continue;
            }
        };

        let Some(run_guard) = RunningTaskGuard::try_acquire(&task.id) else {
            ops_core::log::emit_log(
                &ctx.core,
                "warn",
                "workflow",
                &format!(
                    "跳过定时任务「{}」（{}）：上一轮工作流「{}」（{}）仍在运行",
                    task.name, task.id, workflow.name, workflow.id
                ),
                "backend",
            );
            continue;
        };

        let task_ctx = ctx.clone();
        let task_executor = executor.clone();
        let task_stop = stop.clone();
        let task_id = task.id;
        let task_name = task.name;
        let wf_id = workflow.id;
        let wf_name = workflow.name;
        let nodes = workflow.nodes;
        let connections = workflow.connections;
        let host_ids = collect_workflow_host_ids(&nodes);
        let interval = workflow.settings.default_node_interval_seconds;

        ops_core::log::emit_log(
            &task_ctx.core,
            "info",
            "workflow",
            &format!("定时任务「{task_name}」（{task_id}）开始执行工作流「{wf_name}」（{wf_id}）"),
            "backend",
        );

        let sem = Arc::clone(&scheduler_coord().semaphore);
        executor
            .spawn(async move {
                let _run_guard = run_guard;
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                if task_stop.load(Ordering::Acquire) {
                    return;
                }

                // Scheduled runs have no UI dialog; dropping confirm_rx lets confirm nodes return false without hanging.
                let (confirm_tx, confirm_rx) = flume::unbounded::<ConfirmRequest>();
                drop(confirm_rx);
                let runtime = AppRuntime::new(
                    task_ctx.clone(),
                    task_executor,
                    confirm_tx,
                    task_stop.clone(),
                );
                let mut had_failure = false;
                let mut terminated = false;
                let mut last_note: Option<String> = None;

                execute_workflow_with(
                    &nodes,
                    &connections,
                    &host_ids,
                    &runtime,
                    |event| match event {
                        ProgressEvent::NodeComplete { success: false, .. } => {
                            had_failure = true;
                        }
                        ProgressEvent::Log(msg) => {
                            if matches!(
                                msg.as_str(),
                                LOG_NO_ENABLED_STEPS | LOG_CYCLE_DETECTED | LOG_USER_TERMINATED
                            ) {
                                terminated = true;
                            }
                            last_note = Some(msg);
                        }
                        _ => {}
                    },
                    interval,
                )
                .await;

                let (level, summary) = if task_stop.load(Ordering::Relaxed) || terminated {
                    (
                        "warn",
                        format!(
                            "定时任务「{task_name}」（{task_id}）执行结束（{}）：工作流「{wf_name}」（{wf_id}）",
                            last_note.as_deref().unwrap_or("已终止")
                        ),
                    )
                } else if had_failure {
                    (
                        "warn",
                        format!(
                            "定时任务「{task_name}」（{task_id}）执行完成（存在失败节点）：工作流「{wf_name}」（{wf_id}）"
                        ),
                    )
                } else {
                    (
                        "success",
                        format!(
                            "定时任务「{task_name}」（{task_id}）执行完成：工作流「{wf_name}」（{wf_id}）"
                        ),
                    )
                };
                let core = task_ctx.core.clone();
                let _ = ops_core::rt::run_blocking(move || {
                    ops_core::log::emit_log(&core, level, "workflow", &summary, "backend");
                })
                .await;
            })
            .detach();
    }

    Ok(claimed)
}

/// Start the idempotent 10s scheduled task poller and wire cancellation into `graceful_quit`.
pub fn start(ctx: Arc<Ctx>, cx: &mut App) {
    if cx.try_global::<SchedulerGlobal>().is_some() {
        return;
    }
    let stop = install_fresh_stop_flag();
    let hook_stop = stop.clone();
    let _ = crate::app::register_quit_hook(
        move |_cx| {
            hook_stop.store(true, Ordering::SeqCst);
            release_stop_flag(&hook_stop);
        },
        cx,
    );

    let loop_stop = stop;
    let task = cx.spawn(async move |cx| loop {
        cx.background_executor().timer(POLL_INTERVAL).await;
        if loop_stop.load(Ordering::Acquire) {
            break;
        }
        let executor = cx.background_executor().clone();
        match tick_scheduled_tasks_with_stop(ctx.clone(), executor, loop_stop.clone()).await {
            Ok(claimed) if claimed > 0 => {
                if loop_stop.load(Ordering::Acquire) {
                    break;
                }
                cx.update(|cx| {
                    if cx.try_global::<crate::services::Services>().is_some() {
                        if let Some(store) = cx.try_global::<WorkflowHandle>().map(|h| h.0.clone())
                        {
                            store.update(cx, |s, cx| s.reload_tasks(cx));
                        }
                    }
                });
            }
            Ok(_) => {}
            Err(err) => {
                ops_core::log::emit_log(
                    &ctx.core,
                    "warn",
                    "workflow",
                    &format!("定时任务调度轮询失败: {err}"),
                    "backend",
                );
            }
        }
        if loop_stop.load(Ordering::Acquire) {
            break;
        }
    });
    cx.set_global(SchedulerGlobal { _task: task });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDateTime;
    use gpui_kit::TestAppContext;
    use ops_workflow::model::{CanvasNode, Connection, WorkflowStatus};
    use ops_workflow::store as db;
    use std::time::Instant;

    static SCHEDULER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn setup_ctx(cx: &mut TestAppContext) -> Arc<Ctx> {
        cx.executor().allow_parking();
        let core = ops_core::Core::open_temp("wf-sched").unwrap();
        let ctx = Ctx::new(core);
        let c2 = ctx.clone();
        cx.update(move |cx| {
            crate::services::init(c2, cx);
            crate::workflow::store::init(cx);
        });
        ctx
    }

    fn wait_logs(
        cx: &mut TestAppContext,
        core: &ops_core::Core,
        what: &str,
        mut pred: impl FnMut(&[ops_core::log::AppLogEntry]) -> bool,
    ) -> Vec<ops_core::log::AppLogEntry> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let entries = ops_core::log::get_log_history(core, Some(100)).unwrap();
            if pred(&entries) {
                return entries;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for logs: {what}; got: {entries:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn seed_due_task(db: &ops_core::Database, name: &str, workflow_id: &str) -> String {
        let past =
            NaiveDateTime::parse_from_str("2020-01-01 00:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        db::add_scheduled_task_at(db, name, "every:60", workflow_id, past).unwrap()
    }

    #[gpui_kit::test]
    fn tick_handles_missing_empty_confirm_and_valid_workflows(cx: &mut TestAppContext) {
        let _guard = SCHEDULER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = setup_ctx(cx);
        let exec = cx.background_executor.clone();

        // Nothing due initially.
        let count =
            ops_core::rt::block_on(tick_scheduled_tasks(ctx.clone(), exec.clone())).unwrap();
        assert_eq!(count, 0);

        // 1) Deleted workflow -> warn log and skip.
        seed_due_task(&ctx.core.db, "missing-wf-task", "no-such-workflow");

        // 2) Empty workflow -> warn log and skip.
        let mut empty_wf = db::create_workflow(&ctx.core.db, "空流程", "").unwrap();
        empty_wf.status = WorkflowStatus::Ready;
        db::update_workflow(&ctx.core.db, &empty_wf).unwrap();
        seed_due_task(&ctx.core.db, "empty-wf-task", &empty_wf.id);

        // 3) Workflow with confirm node -> confirm_rx dropped so confirm returns false without hanging.
        let mut confirm_wf = db::create_workflow(&ctx.core.db, "人工确认流程", "").unwrap();
        confirm_wf.nodes = vec![
            CanvasNode::new("c", "confirm", "审批", "继续吗?"),
            CanvasNode::new("e", "end", "结束", ""),
        ];
        confirm_wf.connections = vec![Connection {
            id: "c-e".into(),
            from_id: "c".into(),
            to_id: "e".into(),
            source_handle: None,
        }];
        confirm_wf.status = WorkflowStatus::Ready;
        db::update_workflow(&ctx.core.db, &confirm_wf).unwrap();
        seed_due_task(&ctx.core.db, "confirm-task", &confirm_wf.id);

        // 4) Valid runnable workflow without confirm -> completes cleanly.
        let mut ok_wf = db::create_workflow(&ctx.core.db, "正常流程", "").unwrap();
        ok_wf.nodes = vec![
            CanvasNode::new("s", "start", "开始", ""),
            CanvasNode::new("cond", "condition", "条件", "1 === 1"),
            CanvasNode::new("e", "end", "结束", ""),
        ];
        ok_wf.connections = vec![
            Connection {
                id: "s-c".into(),
                from_id: "s".into(),
                to_id: "cond".into(),
                source_handle: None,
            },
            Connection {
                id: "c-e".into(),
                from_id: "cond".into(),
                to_id: "e".into(),
                source_handle: Some("true".into()),
            },
        ];
        ok_wf.status = WorkflowStatus::Ready;
        db::update_workflow(&ctx.core.db, &ok_wf).unwrap();
        seed_due_task(&ctx.core.db, "ok-task", &ok_wf.id);

        let claimed =
            ops_core::rt::block_on(tick_scheduled_tasks(ctx.clone(), exec.clone())).unwrap();
        assert_eq!(claimed, 4);

        // Immediate second tick claims nothing (atomic CAS).
        let again = ops_core::rt::block_on(tick_scheduled_tasks(ctx.clone(), exec)).unwrap();
        assert_eq!(again, 0);

        let logs = wait_logs(cx, &ctx.core, "all task logs", |entries| {
            let wf_logs: Vec<_> = entries.iter().filter(|e| e.source == "workflow").collect();
            wf_logs
                .iter()
                .any(|e| e.message.contains("confirm-task") && e.message.contains("执行结束"))
                && wf_logs
                    .iter()
                    .any(|e| e.message.contains("ok-task") && e.message.contains("执行完成"))
        });
        let wf_logs: Vec<_> = logs.iter().filter(|e| e.source == "workflow").collect();
        assert!(wf_logs.iter().all(|e| e.origin == "backend"));
        assert!(wf_logs
            .iter()
            .any(|e| e.level == "warn" && e.message.contains("missing-wf-task")));
        assert!(wf_logs
            .iter()
            .any(|e| e.level == "warn" && e.message.contains("empty-wf-task")));
        assert!(wf_logs.iter().any(|e| e.level == "info"
            && e.message.contains("confirm-task")
            && e.message.contains("开始执行")));
        assert!(wf_logs.iter().any(|e| e.level == "info"
            && e.message.contains("ok-task")
            && e.message.contains("开始执行")));
        assert!(wf_logs.iter().any(|e| e.level == "success"
            && e.message.contains("ok-task")
            && e.message.contains("执行完成")));
    }

    #[gpui_kit::test]
    fn start_is_idempotent_polls_and_cancels_on_graceful_quit(cx: &mut TestAppContext) {
        let _guard = SCHEDULER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = setup_ctx(cx);
        let mut wf = db::create_workflow(&ctx.core.db, "延时流程", "").unwrap();
        wf.nodes = vec![
            CanvasNode::new("d", "delay", "等待", "2"),
            CanvasNode::new("e", "end", "结束", ""),
        ];
        wf.connections = vec![Connection {
            id: "d-e".into(),
            from_id: "d".into(),
            to_id: "e".into(),
            source_handle: None,
        }];
        wf.status = WorkflowStatus::Ready;
        db::update_workflow(&ctx.core.db, &wf).unwrap();
        seed_due_task(&ctx.core.db, "quit-cancel-task", &wf.id);

        cx.update(|cx| {
            start(ctx.clone(), cx);
            // Calling start again is a no-op (idempotent).
            start(ctx.clone(), cx);
        });

        // Advance 10s to trigger the first scheduler poll.
        cx.executor().advance_clock(POLL_INTERVAL);
        let start_logs = wait_logs(cx, &ctx.core, "start log", |entries| {
            entries.iter().any(|e| {
                e.source == "workflow"
                    && e.message.contains("quit-cancel-task")
                    && e.message.contains("开始执行")
            })
        });
        assert!(!start_logs.is_empty());

        // WorkflowStore.tasks should be reloaded when claimed > 0.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            let reloaded = cx.update(|cx| {
                crate::workflow::store::workflow_store(cx)
                    .read(cx)
                    .tasks
                    .iter()
                    .any(|t| t.name == "quit-cancel-task" && t.last_run_at.is_some())
            });
            if reloaded {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for WorkflowStore::reload_tasks"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Trigger graceful_quit: stop flag turns true, cancelling the running workflow after its delay.
        cx.update(crate::app::graceful_quit);
        cx.executor().advance_clock(Duration::from_secs(3));
        let end_logs = wait_logs(cx, &ctx.core, "cancelled log", |entries| {
            entries.iter().any(|e| {
                e.source == "workflow"
                    && e.message.contains("quit-cancel-task")
                    && e.message.contains("执行结束")
            })
        });
        assert!(end_logs.iter().any(|e| {
            e.level == "warn"
                && e.message.contains("quit-cancel-task")
                && e.message.contains("终止")
        }));
    }

    #[gpui_kit::test]
    fn condition_node_named_with_termination_word_is_not_misclassified_and_reentry_is_guarded(
        cx: &mut TestAppContext,
    ) {
        let _guard = SCHEDULER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = setup_ctx(cx);
        let exec = cx.background_executor.clone();

        // 节点名称含 "终止" 的正常条件工作流，执行成功后必须记 success "执行完成" 而非 "执行结束"
        let mut wf = db::create_workflow(&ctx.core.db, "正常含关键词流程", "").unwrap();
        wf.nodes = vec![
            CanvasNode::new("c", "condition", "检查是否终止", "1 === 1"),
            CanvasNode::new("e", "end", "结束", ""),
        ];
        wf.connections = vec![Connection {
            id: "c-e".into(),
            from_id: "c".into(),
            to_id: "e".into(),
            source_handle: Some("true".into()),
        }];
        wf.status = WorkflowStatus::Ready;
        db::update_workflow(&ctx.core.db, &wf).unwrap();
        let tid = seed_due_task(&ctx.core.db, "keyword-ok-task", &wf.id);

        assert_eq!(
            ops_core::rt::block_on(tick_scheduled_tasks(ctx.clone(), exec.clone())).unwrap(),
            1
        );
        let logs = wait_logs(cx, &ctx.core, "keyword-ok-task success", |entries| {
            entries
                .iter()
                .any(|e| e.message.contains("keyword-ok-task") && e.message.contains("执行完成"))
        });
        assert!(logs.iter().any(|e| {
            e.level == "success"
                && e.message.contains("keyword-ok-task")
                && e.message.contains("执行完成")
        }));

        // 验证同任务占位防重入守卫生效，释放后可再次获取
        let guard = RunningTaskGuard::try_acquire(&tid).expect("first acquire");
        assert!(RunningTaskGuard::try_acquire(&tid).is_none());
        drop(guard);
        assert!(RunningTaskGuard::try_acquire(&tid).is_some());
    }
}
