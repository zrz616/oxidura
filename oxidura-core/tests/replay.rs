//! M1-02：`replay` 的同步驱动。

use std::pin::{Pin, pin};
use std::task::{Context, Poll};

use chrono::{DateTime, Duration, TimeZone, Utc};
use oxidura_core::WorkflowTaskFailedCause::WorkflowWorkerUnhandledFailure;
use oxidura_core::command::{Command, CompleteWorkflowExecutionAttrs, ScheduleActivityTaskAttrs};
use oxidura_core::event::{
    ActivityTaskCompletedAttrs, ActivityTaskScheduledAttrs, ActivityTaskStartedAttrs, Event,
    HistoryEvent, TimerFiredAttrs, TimerStartedAttrs, WorkflowExecutionStartedAttrs,
    WorkflowTaskCompletedAttrs, WorkflowTaskFailedAttrs, WorkflowTaskScheduledAttrs,
    WorkflowTaskStartedAttrs, WorkflowTaskTimedOutAttrs,
};
use oxidura_core::{
    Failure, Payload, ReplayOutcome, ReplayTaskError, TimeoutType, WfError, apply_commands, replay,
};
use serde_json::json;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap()
}

fn event(event_id: i64, event_time: DateTime<Utc>, attributes: Event) -> HistoryEvent {
    HistoryEvent {
        event_id,
        event_time,
        attributes,
    }
}

fn wf_started(event_id: i64, event_time: DateTime<Utc>) -> HistoryEvent {
    event(
        event_id,
        event_time,
        Event::WorkflowExecutionStarted(Box::new(WorkflowExecutionStartedAttrs {
            workflow_type: "order".to_string(),
            task_queue: "orders".to_string(),
            input: json!(null),
            workflow_execution_timeout: None,
            workflow_run_timeout: None,
            workflow_task_timeout: None,
            attempt: 1,
        })),
    )
}

fn wft_scheduled(event_id: i64, event_time: DateTime<Utc>) -> HistoryEvent {
    event(
        event_id,
        event_time,
        Event::WorkflowTaskScheduled(Box::new(WorkflowTaskScheduledAttrs {
            task_queue: "orders".to_string(),
            start_to_close_timeout: None,
            attempt: 1,
        })),
    )
}

fn wft_started(event_id: i64, event_time: DateTime<Utc>, scheduled_event_id: i64) -> HistoryEvent {
    event(
        event_id,
        event_time,
        Event::WorkflowTaskStarted(Box::new(WorkflowTaskStartedAttrs {
            scheduled_event_id,
            identity: "test".to_string(),
        })),
    )
}

fn minimal_fixture(started_id: i64, event_time: DateTime<Utc>) -> Vec<HistoryEvent> {
    let scheduled_id = started_id + 1;
    vec![
        wf_started(started_id, event_time),
        wft_scheduled(scheduled_id, event_time),
        wft_started(scheduled_id + 1, event_time, scheduled_id),
    ]
}

#[test]
fn replay_completes_immediately() {
    let t1 = now();

    // replay 边界：直到并包含本轮的 WorkflowTaskStarted（ADR-0010）。
    let history = minimal_fixture(1, t1);

    let result = replay(&history, 100, |_ctx| async move {
        Ok::<Payload, WfError>(json!("hello"))
    });

    assert_eq!(
        result,
        Ok(ReplayOutcome::Completed(vec![
            Command::CompleteWorkflowExecution(Box::new(CompleteWorkflowExecutionAttrs {
                result: json!("hello"),
            })),
        ])),
        "workflow 返回 Ok(v) 应产出一条 CompleteWorkflowExecution 命令"
    );
}

#[test]
fn replay_blocks_and_emits_schedule_activity() {
    let t1 = now();
    let history = vec![
        wf_started(1, t1),
        wft_scheduled(2, t1),
        wft_started(3, t1, 2),
    ];

    let outcome = replay(&history, 100, |ctx| async move {
        ctx.execute_activity("charge", json!("order-42")).await?;
        Ok::<Payload, WfError>(json!(null))
    })
    .unwrap();

    let ReplayOutcome::Blocked(commands) = outcome else {
        panic!("没有可消费的历史，应当 Blocked，得到 {outcome:?}");
    };
    assert_eq!(commands.len(), 1, "应当正好登记一条命令");
    let Command::ScheduleActivityTask(scheduled) = &commands[0] else {
        panic!("应当是 ScheduleActivityTask，得到 {:?}", commands[0]);
    };
    assert_eq!(scheduled.activity_id, "0", "activity_id 由每轮 seq 派生");
    assert_eq!(scheduled.activity_type, "charge");
    assert_eq!(scheduled.input, json!("order-42"));
}

#[test]
fn replay_now_comes_from_replay_boundary() {
    let t1 = now();
    let history = vec![
        wf_started(1, t1),
        wft_scheduled(2, t1),
        wft_started(3, t1, 2),
    ];

    let outcome = replay(&history, 100, |ctx| async move {
        ctx.execute_activity("charge", json!({ "now": ctx.now() }))
            .await?;
        Ok::<Payload, WfError>(json!(null))
    })
    .unwrap();

    let ReplayOutcome::Blocked(commands) = outcome else {
        panic!("应当 Blocked，得到 {outcome:?}");
    };
    let Command::ScheduleActivityTask(scheduled) = &commands[0] else {
        panic!("应当是 ScheduleActivityTask");
    };
    assert_eq!(
        scheduled.input,
        json!({ "now": t1 }),
        "ctx.now() 必须来自边界里的 WorkflowTaskStarted，而不是系统时间"
    );
}

#[test]
fn replay_consumes_activity_result() {
    let t1 = now();
    let t2 = t1 + Duration::seconds(30);

    let mut history = vec![
        wf_started(1, t1),
        wft_scheduled(2, t1),
        wft_started(3, t1, 2),
    ];

    // 上一轮的提交：WFT Completed + 命令物化（ADR-0008）。
    history.push(event(
        4,
        t1,
        Event::WorkflowTaskCompleted(Box::new(WorkflowTaskCompletedAttrs {
            scheduled_event_id: 2,
            started_event_id: 3,
            identity: "worker".to_string(),
        })),
    ));
    let command = Command::ScheduleActivityTask(Box::new(ScheduleActivityTaskAttrs {
        activity_id: "0".to_string(),
        activity_type: "charge".to_string(),
        task_queue: "activities".to_string(),
        input: json!("order-42"),
        schedule_to_close_timeout: None,
        schedule_to_start_timeout: None,
        start_to_close_timeout: None,
        heartbeat_timeout: None,
    }));
    history.extend(apply_commands(4, 4, t1, &[command]));

    // 外部世界：活动跑完了（不走 apply_commands）。
    history.push(event(
        6,
        t1,
        Event::ActivityTaskStarted(Box::new(ActivityTaskStartedAttrs {
            scheduled_event_id: 5,
            identity: "activity-worker".to_string(),
            attempt: 1,
            last_failure: None,
        })),
    ));
    history.push(event(
        7,
        t2,
        Event::ActivityTaskCompleted(Box::new(ActivityTaskCompletedAttrs {
            result: json!("charged"),
            scheduled_event_id: 5,
            started_event_id: 6,
            identity: "activity-worker".to_string(),
        })),
    ));

    // 本轮新的 WFT 边界。
    history.push(wft_scheduled(8, t2));
    history.push(wft_started(9, t2, 8));

    let outcome = replay(&history, 100, |ctx| async move {
        let result = ctx.execute_activity("charge", json!("order-42")).await?;
        Ok::<Payload, WfError>(json!({ "result": result }))
    })
    .unwrap();

    let ReplayOutcome::Completed(commands) = outcome else {
        panic!("历史里已有活动结果，应当 Completed，得到 {outcome:?}");
    };
    let Command::CompleteWorkflowExecution(completed) = &commands[0] else {
        panic!("应当是 CompleteWorkflowExecution");
    };
    assert_eq!(completed.result, json!({ "result": "charged" }));
}

#[test]
fn replay_multi_round_activity_round_trip() {
    let t1 = now();
    let t2 = t1 + Duration::seconds(30);

    let mut history = vec![
        wf_started(1, t1),
        wft_scheduled(2, t1),
        wft_started(3, t1, 2),
    ];

    let workflow = |ctx: oxidura_core::WorkflowContext| async move {
        let result = ctx
            .execute_activity("charge", json!({ "now": ctx.now() }))
            .await?;
        Ok::<Payload, WfError>(json!({ "now": ctx.now(), "result": result }))
    };

    // ── 第一轮：没有活动结果 → 登记命令并静止 ──
    let outcome = replay(&history, 100, workflow).unwrap();
    let ReplayOutcome::Blocked(commands) = outcome else {
        panic!("第一轮应当 Blocked，得到 {outcome:?}");
    };
    assert_eq!(commands.len(), 1, "第一轮应当正好登记一条命令");
    let round1_now = {
        let Command::ScheduleActivityTask(scheduled) = &commands[0] else {
            panic!("应当是 ScheduleActivityTask，得到 {:?}", commands[0]);
        };
        scheduled.input["now"].clone()
    };

    // ── 模拟第一轮的提交（ADR-0008），再注入外部世界的事件与新边界 ──
    let wft_completed_id = history.len() as i64 + 1;
    history.push(event(
        wft_completed_id,
        t1,
        Event::WorkflowTaskCompleted(Box::new(WorkflowTaskCompletedAttrs {
            scheduled_event_id: 2,
            started_event_id: 3,
            identity: "worker".to_string(),
        })),
    ));
    history.extend(apply_commands(
        history.len() as i64,
        wft_completed_id,
        t1,
        &commands,
    ));
    let activity_scheduled_id = history.last().unwrap().event_id;

    let activity_started_id = activity_scheduled_id + 1;
    history.push(event(
        activity_started_id,
        t1,
        Event::ActivityTaskStarted(Box::new(ActivityTaskStartedAttrs {
            scheduled_event_id: activity_scheduled_id,
            identity: "activity-worker".to_string(),
            attempt: 1,
            last_failure: None,
        })),
    ));
    history.push(event(
        activity_started_id + 1,
        t2,
        Event::ActivityTaskCompleted(Box::new(ActivityTaskCompletedAttrs {
            result: json!("ok"),
            scheduled_event_id: activity_scheduled_id,
            started_event_id: activity_started_id,
            identity: "activity-worker".to_string(),
        })),
    ));

    let next_scheduled_id = history.len() as i64 + 1;
    history.push(wft_scheduled(next_scheduled_id, t2));
    history.push(wft_started(next_scheduled_id + 1, t2, next_scheduled_id));

    // ── 第二轮：从零重放，结果解析回原来的 await 点 ──
    let outcome = replay(&history, 100, workflow).unwrap();
    let ReplayOutcome::Completed(commands) = outcome else {
        panic!("第二轮应当 Completed，得到 {outcome:?}");
    };
    let Command::CompleteWorkflowExecution(completed) = &commands[0] else {
        panic!("应当是 CompleteWorkflowExecution，得到 {:?}", commands[0]);
    };

    let round2_now = completed.result["now"].clone();
    assert_eq!(round1_now, json!(t1), "第一轮时钟");
    assert_eq!(round2_now, json!(t2), "第二轮时钟");
    assert_ne!(round1_now, round2_now, "两轮的 ctx.now() 必须不同");
    assert_eq!(completed.result["result"], json!("ok"));
}

/// 只唤醒自己、永远不推进的 future。
struct SelfWake;

impl Future for SelfWake {
    type Output = Result<Payload, WfError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[test]
fn poll_budget_exceeded() {
    let t1 = now();
    let history = vec![
        wf_started(1, t1),
        wft_scheduled(2, t1),
        wft_started(3, t1, 2),
    ];

    let result = replay(&history, 3, |_ctx| SelfWake);

    assert_eq!(
        result,
        Err(ReplayTaskError::PollBudgetExceeded { limit: 3 }),
        "自唤醒的 future 必须被预算截断，而不是被误判成 Blocked"
    );
}

#[test]
fn replay_emits_fail_workflow_execution_on_workflow_error() {
    let t1 = now();
    let t2 = t1 + Duration::seconds(30);
    let mut history = vec![
        wf_started(1, t1),
        wft_scheduled(2, t1),
        wft_started(3, t1, 2),
    ];

    let wft_completed_id = history.len() as i64 + 1;
    history.push(event(
        wft_completed_id,
        t1,
        Event::WorkflowTaskCompleted(Box::new(WorkflowTaskCompletedAttrs {
            scheduled_event_id: 2,
            started_event_id: 3,
            identity: "worker".to_string(),
        })),
    ));
    let command = Command::ScheduleActivityTask(Box::new(ScheduleActivityTaskAttrs {
        activity_id: "0".to_string(),
        activity_type: "charge".to_string(),
        task_queue: "activities".to_string(),
        input: json!("order-42"),
        schedule_to_close_timeout: None,
        schedule_to_start_timeout: None,
        start_to_close_timeout: None,
        heartbeat_timeout: None,
    }));
    history.extend(apply_commands(
        history.len() as i64,
        wft_completed_id,
        t1,
        &[command],
    ));

    // 外部世界：活动跑完了（不走 apply_commands）。
    history.push(event(
        6,
        t1,
        Event::ActivityTaskStarted(Box::new(ActivityTaskStartedAttrs {
            scheduled_event_id: 5,
            identity: "activity-worker".to_string(),
            attempt: 1,
            last_failure: None,
        })),
    ));
    history.push(event(
        7,
        t2,
        Event::ActivityTaskCompleted(Box::new(ActivityTaskCompletedAttrs {
            result: json!("charged"),
            scheduled_event_id: 5,
            started_event_id: 6,
            identity: "activity-worker".to_string(),
        })),
    ));

    // 本轮新的 WFT 边界。
    history.push(wft_scheduled(8, t2));
    history.push(wft_started(9, t2, 8));

    let outcome = replay(&history, 3, |ctx| async move {
        let _result = ctx.execute_activity("charge", json!("ping")).await?;
        Err(WfError {
            message: "charge failed".to_string(),
        })
    })
    .unwrap();

    let ReplayOutcome::Completed(commands) = outcome else {
        panic!("execution failure 是正常终态，应当 Completed，得到 {outcome:?}");
    };
    let Command::FailWorkflowExecution(failed) = &commands[0] else {
        panic!("应当是 FailWorkflowExecution，得到 {:?}", commands[0]);
    };
    assert_eq!(failed.failure.message, "charge failed");
}

/// Poll `fut` 一次，然后把它丢掉。
///
/// 模拟「future 第一次 poll 时登记了命令，随后被丢弃」（例如 `select!` 丢掉分支）。
async fn poll_once_and_drop<F: Future>(fut: F) {
    let mut fut = pin!(fut);
    std::future::poll_fn(|cx| {
        let _ = fut.as_mut().poll(cx);
        Poll::Ready(())
    })
    .await;
}

#[test]
fn pending_command_at_close() {
    let t1 = now();

    let history = minimal_fixture(1, t1);
    let result = replay(&history, 3, |ctx| async move {
        poll_once_and_drop(ctx.execute_activity("charge", json!("ping"))).await;
        Ok::<Payload, WfError>(json!("ping"))
    });

    assert_eq!(result, Err(ReplayTaskError::PendingCommandAtClose));
}

#[test]
fn pending_command_at_close_when_workflow_errors() {
    let t1 = now();

    let history = minimal_fixture(1, t1);
    let result = replay(&history, 3, |ctx| async move {
        poll_once_and_drop(ctx.execute_activity("charge", json!("ping"))).await;
        Err(WfError {
            message: "boom".to_string(),
        })
    });

    assert_eq!(result, Err(ReplayTaskError::PendingCommandAtClose));
}

#[test]
fn workflow_panic_becomes_workflow_task_failure() {
    let t1 = now();
    let history = minimal_fixture(1, t1);
    let result = replay(
        &history,
        3,
        |_ctx| async move { panic!("boom inside workflow") },
    );

    assert_eq!(
        result,
        Err(ReplayTaskError::WorkflowTaskFailed {
            cause: WorkflowWorkerUnhandledFailure
        })
    );
}

/// 构造「WFT 失败/超时一次 → 重试 → 提交活动 → 往返 → 新边界」的历史。
///
/// `outcome` 是事件 4（两种结局都只占一条事件），所以失败与超时共用同一布局。
/// 注释约定：跳过 = `is_unawaited` 为真；消费 = 由某个 await 点核对。
fn history_with_wft_outcome(outcome: Event) -> Vec<HistoryEvent> {
    let t1 = now();
    let t2 = t1 + Duration::seconds(30);

    vec![
        wf_started(1, t1),     // 跳过：启动引导，没有 await 等它
        wft_scheduled(2, t1),  // 跳过：WFT 生命周期
        wft_started(3, t1, 2), // 跳过：WFT 生命周期
        // 跳过：失败/超时的 WFT 记账 —— 被测的那一条。
        event(4, t1, outcome),
        wft_scheduled(5, t1),  // 跳过：重试
        wft_started(6, t1, 5), // 跳过：重试
        // 跳过：提交命令的 WFT；命令本身由事件 8 认领。
        event(
            7,
            t1,
            Event::WorkflowTaskCompleted(Box::new(WorkflowTaskCompletedAttrs {
                scheduled_event_id: 5,
                started_event_id: 6,
                identity: "worker".to_string(),
            })),
        ),
        // 消费：`execute_activity("charge").await` 核对 activity_id == "0"。
        event(
            8,
            t1,
            Event::ActivityTaskScheduled(Box::new(ActivityTaskScheduledAttrs {
                activity_id: "0".to_string(),
                activity_type: "charge".to_string(),
                task_queue: "activities".to_string(),
                input: json!("order-42"),
                schedule_to_close_timeout: None,
                schedule_to_start_timeout: None,
                start_to_close_timeout: None,
                heartbeat_timeout: None,
                workflow_task_completed_event_id: 7,
            })),
        ),
        // 跳过：activity worker 认领；没有 await 等它。
        event(
            9,
            t1,
            Event::ActivityTaskStarted(Box::new(ActivityTaskStartedAttrs {
                scheduled_event_id: 8,
                identity: "activity-worker".to_string(),
                attempt: 1,
                last_failure: None,
            })),
        ),
        // 消费：同一个 await 核对 scheduled_event_id == 8，取回 "charged"。
        event(
            10,
            t2,
            Event::ActivityTaskCompleted(Box::new(ActivityTaskCompletedAttrs {
                result: json!("charged"),
                scheduled_event_id: 8,
                started_event_id: 9,
                identity: "activity-worker".to_string(),
            })),
        ),
        wft_scheduled(11, t2), // 跳过：下一轮调度
        // 跳过：本轮重放边界；`ctx.now()` 取它的 event_time（`WorkflowContext::new`）。
        wft_started(12, t2, 11),
    ]
}

fn assert_engine_event_skipped(history: &[HistoryEvent]) {
    let result = replay(history, 10, |ctx| async move {
        ctx.execute_activity("charge", json!("order-42")).await?;
        Ok::<Payload, WfError>(json!("done"))
    });

    assert_eq!(
        result,
        Ok(ReplayOutcome::Completed(vec![
            Command::CompleteWorkflowExecution(Box::new(CompleteWorkflowExecutionAttrs {
                result: json!("done"),
            })),
        ])),
        "引擎事件应当被跨过，活动结果照常回到 await 点"
    );
}

#[test]
fn skip_whitelist_workflow_task_failed() {
    let history = history_with_wft_outcome(Event::WorkflowTaskFailed(Box::new(
        WorkflowTaskFailedAttrs {
            scheduled_event_id: 2,
            started_event_id: 3,
            cause: WorkflowWorkerUnhandledFailure,
            failure: Failure {
                message: "worker crashed".to_string(),
            },
            identity: "worker".to_string(),
        },
    )));

    assert_engine_event_skipped(&history);
}

#[test]
fn skip_whitelist_workflow_task_timed_out() {
    let history = history_with_wft_outcome(Event::WorkflowTaskTimedOut(Box::new(
        WorkflowTaskTimedOutAttrs {
            scheduled_event_id: 2,
            started_event_id: 3,
            timeout_type: TimeoutType::StartToClose,
        },
    )));

    assert_engine_event_skipped(&history);
}

/// 旧代码两轮：charge（位置 0）→ notify（位置 1）。
///
/// 事件 1–15；事件 5 是 charge 的 `ActivityTaskScheduled`，事件 11 是 notify 的。
fn two_round_history() -> Vec<HistoryEvent> {
    let t1 = now();
    let t2 = t1 + Duration::seconds(30);
    let t3 = t1 + Duration::seconds(60);

    let mut history = minimal_fixture(1, t1);
    history.push(event(
        4,
        t1,
        Event::WorkflowTaskCompleted(Box::new(WorkflowTaskCompletedAttrs {
            scheduled_event_id: 2,
            started_event_id: 3,
            identity: "worker".to_string(),
        })),
    ));
    let charge = Command::ScheduleActivityTask(Box::new(ScheduleActivityTaskAttrs {
        activity_id: "0".to_string(),
        activity_type: "charge".to_string(),
        task_queue: "activities".to_string(),
        input: json!("order-42"),
        schedule_to_close_timeout: None,
        schedule_to_start_timeout: None,
        start_to_close_timeout: None,
        heartbeat_timeout: None,
    }));
    history.extend(apply_commands(4, 4, t1, &[charge]));
    history.push(event(
        6,
        t1,
        Event::ActivityTaskStarted(Box::new(ActivityTaskStartedAttrs {
            scheduled_event_id: 5,
            identity: "activities-worker".to_string(),
            attempt: 1,
            last_failure: None,
        })),
    ));
    history.push(event(
        7,
        t2,
        Event::ActivityTaskCompleted(Box::new(ActivityTaskCompletedAttrs {
            result: json!("charged"),
            scheduled_event_id: 5,
            started_event_id: 6,
            identity: "activities-worker".to_string(),
        })),
    ));

    // 第二轮：notify（位置 1）。
    history.push(wft_scheduled(8, t2));
    history.push(wft_started(9, t2, 8));
    history.push(event(
        10,
        t2,
        Event::WorkflowTaskCompleted(Box::new(WorkflowTaskCompletedAttrs {
            scheduled_event_id: 8,
            started_event_id: 9,
            identity: "worker".to_string(),
        })),
    ));
    let notify = Command::ScheduleActivityTask(Box::new(ScheduleActivityTaskAttrs {
        activity_id: "1".to_string(),
        activity_type: "notify".to_string(),
        task_queue: "activities".to_string(),
        input: json!("order-42"),
        schedule_to_close_timeout: None,
        schedule_to_start_timeout: None,
        start_to_close_timeout: None,
        heartbeat_timeout: None,
    }));
    history.extend(apply_commands(10, 10, t2, &[notify]));
    history.push(event(
        12,
        t2,
        Event::ActivityTaskStarted(Box::new(ActivityTaskStartedAttrs {
            scheduled_event_id: 11,
            identity: "activities-worker".to_string(),
            attempt: 1,
            last_failure: None,
        })),
    ));
    history.push(event(
        13,
        t3,
        Event::ActivityTaskCompleted(Box::new(ActivityTaskCompletedAttrs {
            result: json!("notified"),
            scheduled_event_id: 11,
            started_event_id: 12,
            identity: "activities-worker".to_string(),
        })),
    ));

    history.push(wft_scheduled(14, t3));
    history.push(wft_started(15, t3, 14));

    history
}

#[test]
fn nondeterminism_reordered_activities() {
    let history = two_round_history();

    let result = replay(&history, 3, |ctx| async move {
        let first = ctx.execute_activity("notify", json!("order-42")).await?;
        let second = ctx.execute_activity("charge", json!("order-42")).await?;
        Ok::<Payload, WfError>(json!({"notify": first, "charge": second}))
    });

    assert!(
        matches!(
            result,
            Err(ReplayTaskError::NonDeterminism { at_event_id: 5, .. }),
        ),
        "第一个 await 期望 notify(id 0)，历史在事件 5 是 charge(id 0)；得到 {result:?}"
    )
}

#[test]
fn nondeterminism_removed_activity() {
    let history = two_round_history();

    // 新代码把第二个活动删了：只调 charge 就闭合。
    let result = replay(&history, 10, |ctx| async move {
        ctx.execute_activity("charge", json!("order-42")).await?;
        Ok::<Payload, WfError>(json!(null))
    });

    assert!(
        matches!(
            result,
            Err(ReplayTaskError::NonDeterminism {
                at_event_id: 11,
                ..
            })
        ),
        "charge 消费完后，事件 11 的 notify 还没被消费；得到 {result:?}"
    );
}

#[test]
fn nondeterminism_added_activity() {
    let history = two_round_history();

    // 新代码在 charge 和 notify 之间插了一个 pack：位置 1 从 notify 变成 pack。
    let result = replay(&history, 20, |ctx| async move {
        ctx.execute_activity("charge", json!("order-42")).await?;
        ctx.execute_activity("pack", json!("order-42")).await?;
        ctx.execute_activity("notify", json!("order-42")).await?;
        Ok::<Payload, WfError>(json!(null))
    });

    assert!(
        matches!(
            result,
            Err(ReplayTaskError::NonDeterminism {
                at_event_id: 11,
                ..
            })
        ),
        "位置 1 期望 pack，历史在事件 11 是 notify；得到 {result:?}"
    );
}

#[test]
fn activities_poll_is_idempotent() {
    let t1 = now();
    let history = minimal_fixture(1, t1);
    let outcome = replay(&history, 10, |ctx| async move {
        let mut act = pin!(ctx.execute_activity("charge", json!("order-42")));
        std::future::poll_fn(|cx| {
            let _ = act.as_mut().poll(cx);
            let _ = act.as_mut().poll(cx);
            Poll::<()>::Pending
        })
        .await;
        Ok::<Payload, WfError>(json!(null))
    })
    .unwrap();

    let ReplayOutcome::Blocked(commands) = outcome else {
        panic!("应当 Blocked，得到 {outcome:?}")
    };
    assert_eq!(
        commands.len(),
        1,
        "同一个 ActivityFuture 被 poll 两次只登记一条命令"
    )
}

#[test]
fn replay_blocks_and_emits_start_timer() {
    let t1 = now();
    let history = minimal_fixture(1, t1);

    let outcome = replay(&history, 10, |ctx| async move {
        let _ = ctx.sleep(std::time::Duration::from_secs(30)).await;
        Ok::<Payload, WfError>(json!(null))
    })
    .unwrap();

    let ReplayOutcome::Blocked(commands) = outcome else {
        panic!("没有 timer 历史，应当 Blocked，得到 {outcome:?}");
    };
    assert_eq!(commands.len(), 1, "应当正好登记一条命令");
    let Command::StartTimer(timer) = &commands[0] else {
        panic!("应当是 StartTimer，得到 {:?}", commands[0]);
    };
    assert_eq!(timer.timer_id, "0", "timer_id 由每轮 seq 派生");
    assert_eq!(
        timer.start_to_fire_timeout,
        std::time::Duration::from_secs(30)
    );
}

/// 历史：一次 30s 的 timer 往返（`TimerStarted` 在事件 5，`TimerFired` 在 6）。
fn timer_history() -> Vec<HistoryEvent> {
    let t1 = now();
    let t2 = t1 + Duration::seconds(30);

    let mut history = minimal_fixture(1, t1);
    history.push(event(
        4,
        t1,
        Event::WorkflowTaskCompleted(Box::new(WorkflowTaskCompletedAttrs {
            scheduled_event_id: 2,
            started_event_id: 3,
            identity: "worker".to_string(),
        })),
    ));
    history.push(event(
        5,
        t1,
        Event::TimerStarted(Box::new(TimerStartedAttrs {
            timer_id: "0".to_string(),
            start_to_fire_timeout: std::time::Duration::from_secs(30),
            workflow_task_completed_event_id: 4,
        })),
    ));
    history.push(event(
        6,
        t2,
        Event::TimerFired(Box::new(TimerFiredAttrs {
            timer_id: "0".to_string(),
            started_event_id: 5,
        })),
    ));
    history.push(wft_scheduled(7, t2));
    history.push(wft_started(8, t2, 7));

    history
}

#[test]
fn replay_consumes_timer() {
    let history = timer_history();

    let result = replay(&history, 10, |ctx| async move {
        ctx.sleep(std::time::Duration::from_secs(30)).await;
        Ok::<Payload, WfError>(json!("done"))
    });

    assert_eq!(
        result,
        Ok(ReplayOutcome::Completed(vec![
            Command::CompleteWorkflowExecution(Box::new(CompleteWorkflowExecutionAttrs {
                result: json!("done"),
            })),
        ]))
    );
}

#[test]
fn nondeterminism_changed_timer_duration() {
    let history = timer_history();

    // 新代码把 30s 改成了 60s。
    let result = replay(&history, 10, |ctx| async move {
        ctx.sleep(std::time::Duration::from_secs(60)).await;
        Ok::<Payload, WfError>(json!("done"))
    });

    assert!(
        matches!(
            result,
            Err(ReplayTaskError::NonDeterminism { at_event_id: 5, .. })
        ),
        "历史在事件 5 是 30s 的 TimerStarted，新代码 sleep 60s；得到 {result:?}"
    );
}
