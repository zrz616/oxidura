//! `WorkflowContext` 与 workflow 作者的错误类型（ADR-0009）。

use std::cell::RefCell;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context as TaskContext, Poll};

use chrono::{DateTime, Utc};

use crate::command::{ScheduleActivityTaskAttrs, StartTimerAttrs};
use crate::event::{Event, HistoryEvent};
use crate::{Command, Payload};

/// workflow 作者返回的错误。ADR-0009 定名 `WfError`。
#[derive(Debug, Clone, PartialEq)]
pub struct WfError {
    pub message: String,
}

/// 工作流代码手里的句柄；按值传、廉价 clone、`!Send`（ADR-0003）。
#[derive(Debug, Clone)]
pub struct WorkflowContext {
    inner: Rc<RefCell<Inner>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NonDeterminism {
    pub at_event_id: i64,
    pub expected: String,
    pub actual: String,
}

/// 一轮重放的内部状态。
#[derive(Debug)]
pub(crate) struct Inner {
    history: Rc<[HistoryEvent]>,
    cursor: usize,
    commands: Vec<Command>,
    seq: usize,
    now: DateTime<Utc>,
    nondeterminism: Option<NonDeterminism>,
}

impl WorkflowContext {
    pub(crate) fn new(history: &[HistoryEvent]) -> Self {
        // ctx.now() = replay 边界里最后一条 WorkflowTaskStarted 的时间（ADR-0010）。
        let now = history
            .iter()
            .rev()
            .find_map(|event| match &event.attributes {
                Event::WorkflowTaskStarted(_) => Some(event.event_time),
                _ => None,
            })
            .expect("replay 边界必须包含 WorkflowTaskStarted（ADR-0010）");

        Self {
            inner: Rc::new(RefCell::new(Inner {
                history: Rc::from(history),
                cursor: 0,
                commands: Vec::new(),
                seq: 0,
                now,
                nondeterminism: None,
            })),
        }
    }

    /// 确定性时钟 —— 不是系统时间（ADR-0010）。
    pub fn now(&self) -> DateTime<Utc> {
        self.inner.borrow().now
    }

    /// 调度一个活动。
    ///
    /// 历史里有结果 → 立刻返回；没有 → 登记一条 `ScheduleActivityTask` 并 `Pending`。
    pub fn execute_activity(&self, activity_type: &str, input: Payload) -> ActivityFuture {
        let activity_id = {
            let mut inner = self.inner.borrow_mut();
            let activity_id = inner.seq.to_string();
            inner.seq += 1;
            activity_id
        };

        ActivityFuture {
            ctx: self.clone(),
            activity_id,
            activity_type: activity_type.to_string(),
            input,
        }
    }

    pub fn sleep(&self, duration: std::time::Duration) -> SleepFuture {
        let timer_id = {
            let mut inner = self.inner.borrow_mut();
            let timer_id = inner.seq.to_string();
            inner.seq += 1;
            timer_id
        };

        SleepFuture {
            ctx: self.clone(),
            timer_id,
            duration,
        }
    }

    /// 本轮是否有未决命令 —— 直接读字段，不克隆缓冲。
    pub(crate) fn has_pending_commands(&self) -> bool {
        !self.inner.borrow().commands.is_empty()
    }

    /// 取下一条尚未被 await 消费的事件（跳过引擎记账）；闭合时用来发现残留历史。
    pub(crate) fn next_unconsumed_event(&self) -> Option<HistoryEvent> {
        self.inner.borrow_mut().next_awaited_event()
    }

    /// 取走本轮命令（`Blocked` 时交出；交出后 ctx 不再被使用）。
    pub(crate) fn take_commands(&self) -> Vec<Command> {
        std::mem::take(&mut self.inner.borrow_mut().commands)
    }

    pub(crate) fn take_nondeterminism(&self) -> Option<NonDeterminism> {
        self.inner.borrow_mut().nondeterminism.take()
    }
}

impl Inner {
    fn record_nondeterminism(&mut self, at_event_id: i64, expected: String, actual: String) {
        if self.nondeterminism.is_none() {
            self.nondeterminism = Some(NonDeterminism {
                at_event_id,
                expected,
                actual,
            })
        }
    }

    /// 游标前进到下一条「会被 await 认领」的事件上。
    fn advance_to_next_awaited(&mut self) {
        while let Some(event) = self.history.get(self.cursor) {
            if is_unawaited(&event.attributes) {
                self.cursor += 1;
            } else if is_async_event(&event.attributes) {
                self.route_async_event(self.cursor);
                self.cursor += 1;
            } else {
                break;
            }
        }
    }

    /// AsyncEvent 分流点（ADR-0010、D13）：不消费，投入 ctx 的按名缓冲。
    ///
    /// P5 的 `WorkflowExecutionSignaled` 接入后在这里实现。
    fn route_async_event(&mut self, event_index: usize) {
        todo!(
            "P5：把 history[{event_index}] 按 signal_name 投入 ctx 的按名缓冲，供 wait_signal 拉取"
        )
    }

    /// 取下一条被 await 认领的事件并推进游标。
    fn next_awaited_event(&mut self) -> Option<HistoryEvent> {
        self.advance_to_next_awaited();
        let event = self.history.get(self.cursor).cloned();
        if event.is_some() {
            self.cursor += 1;
        }
        event
    }

    fn has_activity_command(&self, activity_id: &str) -> bool {
        self.commands.iter().any(|command| {
            matches!(command, Command::ScheduleActivityTask(attrs) if attrs.activity_id == activity_id)
        })
    }

    fn register_activity(&mut self, activity_id: &str, activity_type: &str, input: Payload) {
        self.commands.push(Command::ScheduleActivityTask(Box::new(
            ScheduleActivityTaskAttrs {
                activity_id: activity_id.to_string(),
                activity_type: activity_type.to_string(),
                // 活动的 task queue 属于 ActivityOptions（P4）；M1 先写死。
                task_queue: "activities".to_string(),
                input,
                schedule_to_close_timeout: None,
                schedule_to_start_timeout: None,
                start_to_close_timeout: None,
                heartbeat_timeout: None,
            },
        )));
    }

    fn register_timer(&mut self, timer_id: &str, duration: std::time::Duration) {
        self.commands
            .push(Command::StartTimer(Box::new(StartTimerAttrs {
                timer_id: timer_id.to_string(),
                start_to_fire_timeout: duration,
            })));
    }
}

/// `is_unawaited`：这些事件**没有任何 await 点会消费它们** —— 游标经过时直接跨过。
///
/// 判据不是「谁写进历史的」（`ActivityTaskScheduled` 同样是引擎物化的），而是：
/// **工作流代码里有没有一个 `.await` 会停下来等它。**
///
/// - `ActivityTaskScheduled` → 要**消费**：活动 await 用它核对 `activity_id`；
/// - `ActivityTaskStarted` → 没人等 → 跳过；
/// - `ActivityTaskCompleted` → 要**消费**：拿结果。
///
/// WFT 生命周期（`Scheduled` / `Started` / `Completed` / `Failed` / `TimedOut`）、
/// `WorkflowExecutionStarted`（启动引导）与 `ActivityTaskStarted` 都是引擎记账，没有 await 等。
fn is_unawaited(event: &Event) -> bool {
    matches!(
        event,
        Event::WorkflowExecutionStarted(_)
            | Event::WorkflowTaskScheduled(_)
            | Event::WorkflowTaskStarted(_)
            | Event::WorkflowTaskCompleted(_)
            | Event::ActivityTaskStarted(_)
            | Event::WorkflowTaskFailed(_)
            | Event::WorkflowTaskTimedOut(_)
    )
}

/// `is_async_event`：**非需求驱动**的事件（signal 等）—— 没有任何 await 会等它。
///
/// 游标遇到它不消费，而是分流进 ctx 的按名缓冲（ADR-0010、D13）。M1 的事件子集里还没有这类
/// 事件（`WorkflowExecutionSignaled` 属 P5），所以恒为 false；P5 在这里列出它们。
fn is_async_event(_event: &Event) -> bool {
    false
}

/// `ctx.execute_activity(...)` 返回的 future。
#[derive(Debug)]
pub struct ActivityFuture {
    ctx: WorkflowContext,
    activity_id: String,
    activity_type: String,
    input: Payload,
}

impl Future for ActivityFuture {
    type Output = Result<Payload, WfError>;

    fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let me = self.get_mut();
        let mut inner = me.ctx.inner.borrow_mut();

        // 历史耗尽 = 我们领先于历史：登记命令（幂等）并停在 Pending。
        let Some(next) = inner.next_awaited_event() else {
            if !inner.has_activity_command(&me.activity_id) {
                inner.register_activity(&me.activity_id, &me.activity_type, me.input.clone());
            }
            return Poll::Pending;
        };

        match next {
            HistoryEvent {
                event_id,
                attributes: Event::ActivityTaskScheduled(scheduled),
                ..
            } if scheduled.activity_id == me.activity_id
                && scheduled.activity_type == me.activity_type =>
            {
                match inner.next_awaited_event() {
                    Some(HistoryEvent {
                        attributes: Event::ActivityTaskCompleted(completed),
                        ..
                    }) if completed.scheduled_event_id == event_id => {
                        Poll::Ready(Ok(completed.result))
                    }
                    other => unimplemented!("M1-02 只处理成功的活动往返：{other:?}"),
                }
            }
            // 有事件，但不是期望的 ActivityTaskScheduled(id, type) → 非确定性。
            other => {
                inner.record_nondeterminism(
                    other.event_id,
                    format!(
                        "ScheduleActivityTask({}, id {})",
                        me.activity_type, me.activity_id
                    ),
                    format!("{:?}", other.attributes.event_type()),
                );
                Poll::Ready(Err(WfError {
                    message: "non-deterministic replay".to_string(),
                }))
            }
        }
    }
}

#[derive(Debug)]
pub struct SleepFuture {
    ctx: WorkflowContext,
    timer_id: String,
    duration: std::time::Duration,
}

impl Future for SleepFuture {
    // `sleep` 不产生值，也不向 workflow 报错：timer 到点就是到点。
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let me = self.get_mut();
        let mut inner = me.ctx.inner.borrow_mut();

        match inner.next_awaited_event() {
            // 历史耗尽 = 我们领先于历史：登记 StartTimer 并停在 Pending。
            None => {
                inner.register_timer(&me.timer_id, me.duration);
                Poll::Pending
            }
            Some(HistoryEvent {
                event_id,
                attributes: Event::TimerStarted(started),
                ..
            }) if started.timer_id == me.timer_id
                && started.start_to_fire_timeout == me.duration =>
            {
                match inner.next_awaited_event() {
                    Some(HistoryEvent {
                        attributes: Event::TimerFired(fired),
                        ..
                    }) if fired.started_event_id == event_id => Poll::Ready(()),
                    other => todo!("timer 结果不匹配：{other:?}"),
                }
            }
            // 有事件，但不是期望的 TimerStarted(id, duration) → 非确定性。
            // sleep 的 Output 是 ()，没有 Err 通道：记录到 side channel 后停在 Pending，
            // replay 在 poll 之后会先查 side channel 并中断本轮。
            Some(other) => {
                inner.record_nondeterminism(
                    other.event_id,
                    format!("StartTimer({}, {:?})", me.timer_id, me.duration),
                    format!("{:?}", other.attributes.event_type()),
                );
                Poll::Pending
            }
        }
    }
}
