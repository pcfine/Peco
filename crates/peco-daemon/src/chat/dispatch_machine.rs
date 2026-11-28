//! 会话模式派发的宿主侧实现：准入（per-ws 锁 + 空闲判据）与执行体（一轮会话对话）。
//!
//! 任务身份、快照、终态、观察流仍归 `TaskHub`；这里只把执行体从「临时 looper」
//! 换成「桥接到空间会话的一轮 [`spawn_run`]」，于是目标空间页看得见这一轮、
//! 能 attach / steer / pause / cancel，历史照常落库。
//!
//! 准入锁是一把 per-ws 的 `tokio::sync::Mutex<()>`：`admit_*` 取锁、`hub.submit`
//! 返回后由 core 随准入结果 drop。[`ConversationMachine`] 的 future 在提交之后才
//! 走 `spawn_run`，那时锁已经放了 —— 锁内只允许「查状态 + 提交」。
//!
//! 两个不变量值得写在最前面：
//!
//! * 「谁在跑」只有一份真相（`TaskHub::active`），这里不另存在飞集合；
//! * 终态只经 `TaskSink::finish` 写一次，`state_detail` 恒为 `None`，失败细节
//!   全部落 `TaskOutcome.error`。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use model_provider::Content;
use peco_core::agent::{TurnFailureReason, TurnOutcome};
use peco_core::machine::agent::verdict_of_turn;
use peco_core::machine::hub::ActiveTask;
use peco_core::machine::{
    CONVERSATION_KIND_PREFIX, Machine, MachineDescriptor, MachineError, OutputChunk, SinkError,
    TaggedJson, Task, TaskError, TaskHub, TaskId, TaskOutcome, TaskSink, TaskSnapshot, TaskState,
};
use peco_core::tools::{ConversationAdmission, ConversationDispatch, TaskAdmission};
use sqlx::SqlitePool;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::{Instant, sleep};
use tracing::warn;

use crate::db::conversations;
use crate::space::SpaceEnv;
use crate::space::registry::SpaceRegistry;

use super::feed::{CancelCause, FeedOutcome, LiveFrames};
use super::run::{RunAudience, RunDeps, RunError, RunLimits, spawn_run};
use super::sse::ChatSseEvent;

/// 会话模式的落点 agent：空间会话固定挂在 `@master` 上，与唤醒投递、调度器同此落点。
const SPACE_AGENT_NAME: &str = "@master";

/// 任务载荷的 tag：与 `build_task` 写进去的形状一致。
const PROMPT_TAG: &str = "prompt";

/// 增量流在 `OutputView` 里的名字：与 task 模式的执行体同名，观察侧不必按模式分流。
const TEXT_STREAM: &str = "text";

/// 看门狗节拍：与 Hub 扫描活跃表同量级。它不掐短长对话，只在「run 已经结束、
/// feed 却还没置终态」时提供收口起点（判据是 `ChatActiveRuns::is_active`）。
const WATCHDOG_TICK: Duration = Duration::from_millis(500);

/// 忙因的 blocker 闭集：派发侧读第一个词即可决定「稍后重试」还是「改投 task 模式」。
const BLOCKER_CONVERSATION_TURN: &str = "conversation-turn";
const BLOCKER_CONVERSATION_TASK: &str = "conversation-task";
const BLOCKER_MACHINE_TASK: &str = "machine-task";
const BLOCKER_WORKSPACE_CLOSING: &str = "workspace-closing";

/// `machine-task` 里最多列出的 task_id：派发侧只需要知道「有东西在跑」，列全只是噪音。
const MAX_LISTED_TASKS: usize = 5;

// ============================================================================
// 准入
// ============================================================================

/// per-ws 准入锁表。
///
/// 内层 `std` 锁只保护这张 map，临界区内无 await；真正的串行发生在取出来的
/// `tokio::sync::Mutex` 上。
pub struct AdmissionTable {
    inner: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl Default for AdmissionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl AdmissionTable {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// 该 ws 的准入锁；不存在则建。返回 `Arc` 供 `lock_owned()` 取 `'static` 守卫 ——
    /// 守卫要跨 crate 传、跨 await 持有，带生命周期的 `MutexGuard` 传不出去。
    pub fn lock_for(&self, ws_id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(map.entry(ws_id.to_string()).or_default())
    }
}

/// 会话模式的宿主缝：preflight 与执行体都在这一侧。
///
/// 本类型自身没有可变状态（准入锁在 `SpaceEnv.admission`、谁在跑在 `hub.active`、
/// 在途轮在 `chat_runs`），因此每次 `conversation_dispatch()` 新建一个是安全的。
pub struct DaemonConversationDispatch {
    env: Arc<SpaceEnv>,
    registry: Arc<SpaceRegistry>,
    ws_id: String,
}

impl DaemonConversationDispatch {
    pub fn new(env: Arc<SpaceEnv>, registry: Arc<SpaceRegistry>, ws_id: String) -> Self {
        Self {
            env,
            registry,
            ws_id,
        }
    }

    /// 本空间的任务 Hub。与执行体用的必须是同一个 —— 判定「有东西在跑」与提交
    /// 任务若看两个 Hub，两者都会说自己空闲。
    async fn hub(&self) -> Result<Arc<TaskHub>, String> {
        let closing = || workspace_closing(&self.ws_id);
        let ws = self.registry.workspace(&self.ws_id).await.map_err(|e| {
            warn!(ws_id = %self.ws_id, error = %e, "space is not open; refusing admission");
            closing()
        })?;
        let runtime = ws.machine_runtime().upgrade().ok_or_else(|| {
            warn!(ws_id = %self.ws_id, "machine runtime is gone; refusing admission");
            closing()
        })?;
        runtime.hub().map_err(|e| {
            warn!(ws_id = %self.ws_id, error = %e, "machine hub is unavailable");
            closing()
        })
    }
}

#[async_trait]
impl ConversationDispatch for DaemonConversationDispatch {
    async fn admit_task(&self) -> Result<TaskAdmission, String> {
        let guard = self.lock().await;
        // task 模式不需要全空间空闲：只拒绝「该空间已有会话任务在飞」，否则两个
        // 模式会并行占用同一条空间会话。
        let active = self.hub().await?.active_tasks();
        if let Some(reason) = conversation_task_reason(&active) {
            return Err(reason);
        }
        Ok(TaskAdmission::new(guard))
    }

    async fn admit_conversation(&self) -> Result<ConversationAdmission, String> {
        // 锁先到手：判据与构造都要在「预检 → 提交」这一个窗口里完成。
        let guard = self.lock().await;

        // 判据 1：目标空间任何一个会话都不能有在途轮。「任何会话」而不是只查空间
        // 会话 —— 这才是「工作空间空闲」的诚实读法。
        let conv_ids = conversations::ids_by_workspace(&self.env.pool, &self.ws_id)
            .await
            .map_err(|e| {
                warn!(ws_id = %self.ws_id, error = %e, "cannot list the space's conversations");
                workspace_closing(&self.ws_id)
            })?;
        if let Some(reason) = turn_busy_reason(&conv_ids, |id| self.env.chat_runs.is_active(id)) {
            return Err(reason);
        }

        // 判据 2：本空间不能有任何非终态任务（会话任务与普通任务都在 `hub.active` 里）。
        let hub = self.hub().await?;
        let active = hub.active_tasks();
        if let Some(reason) = busy_reason(&active) {
            return Err(reason);
        }

        let machine = ConversationMachine::new(
            self.env.pool.clone(),
            Arc::clone(&self.env),
            Arc::clone(&self.registry),
            hub,
            self.ws_id.clone(),
            self.env.run_limits,
        );
        Ok(ConversationAdmission::new(Arc::new(machine), guard))
    }
}

impl DaemonConversationDispatch {
    /// 取本 ws 的准入锁。守卫活到 `hub.submit` 返回之后：预检与提交之间的窗口
    /// 由它闭合，两个方向（task / conversation）因此不会交错通过。
    async fn lock(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.env.admission.lock_for(&self.ws_id))
            .lock_owned()
            .await
    }
}

fn workspace_closing(ws_id: &str) -> String {
    format!("{BLOCKER_WORKSPACE_CLOSING}: {ws_id}")
}

/// 判据 1：某会话有在途轮。命中第一个即可返回 —— 派发侧不需要知道全部。
fn turn_busy_reason(conv_ids: &[String], is_active: impl Fn(&str) -> bool) -> Option<String> {
    conv_ids
        .iter()
        .find(|id| is_active(id))
        .map(|id| format!("{BLOCKER_CONVERSATION_TURN}: {id}"))
}

/// 判据 2 的会话任务子集：只按 kind 前缀认，不比字面值（前缀是唯一来源）。
fn conversation_task_reason(tasks: &[ActiveTask]) -> Option<String> {
    let ids = task_ids(tasks.iter().filter(|task| is_conversation_task(task)));
    ids.first()
        .map(|id| format!("{BLOCKER_CONVERSATION_TASK}: {id}"))
}

/// 判据 2 的完整形态：会话任务单独报（派发侧据此决定等它还是改投），其余聚合。
fn busy_reason(tasks: &[ActiveTask]) -> Option<String> {
    if let Some(reason) = conversation_task_reason(tasks) {
        return Some(reason);
    }
    let mut ids = task_ids(tasks.iter().filter(|task| !is_conversation_task(task)));
    let total = ids.len();
    if total == 0 {
        return None;
    }
    ids.truncate(MAX_LISTED_TASKS);
    let mut detail = ids.join(", ");
    if total > MAX_LISTED_TASKS {
        detail.push_str(&format!(", +{} more", total - MAX_LISTED_TASKS));
    }
    Some(format!("{BLOCKER_MACHINE_TASK}: {detail}"))
}

fn is_conversation_task(task: &ActiveTask) -> bool {
    task.kind.starts_with(CONVERSATION_KIND_PREFIX)
}

/// 排好序的 task_id：活跃表是 HashMap，不排序的话同一份状态会给出不同的 reason 串。
fn task_ids<'a>(tasks: impl Iterator<Item = &'a ActiveTask>) -> Vec<String> {
    let mut ids: Vec<String> = tasks.map(|task| task.id.to_string()).collect();
    ids.sort();
    ids
}

// ============================================================================
// 执行体
// ============================================================================

/// 会话模式的执行体：把一条任务变成目标空间 `@master` 会话里的一轮。
///
/// 一次性实例：每次会话派发经 `admit_conversation` 新建，`submit` 只被调一次。
/// 与 [`peco_core::machine::AgentMachine`] 同款纪律 —— future 与任务共寿命，不得
/// 把驱动扔进独立任务，否则 Hub 在 future 结束时会立刻判「执行体消失了」。
pub struct ConversationMachine {
    pool: SqlitePool,
    env: Arc<SpaceEnv>,
    registry: Arc<SpaceRegistry>,
    hub: Arc<TaskHub>,
    ws_id: String,
    /// 轮级上限的基准值。实际生效的值在 `submit` 里按任务 deadline 覆盖。
    limits: RunLimits,
    state: Mutex<RunState>,
}

/// 本实例的单任务状态。
struct RunState {
    task_id: Option<TaskId>,
    /// 终态出口。取消可能早于起跑，那时只有它能落终态（`cancel` 拿不到 sink）。
    sink: Option<TaskSink>,
    /// 本轮 run 的注册代次。`None` = 尚未起跑，或已经收口。
    run: Option<RunHandle>,
    /// 取消早于起跑时的置位点：`submit` 在几处入口按它收敛。
    cancel_requested: bool,
}

/// 一轮 run 的取消凭据：只取消这一代，同会话的下一轮是另一个代次。
#[derive(Clone)]
struct RunHandle {
    conversation_id: String,
    token: u64,
}

impl ConversationMachine {
    pub fn new(
        pool: SqlitePool,
        env: Arc<SpaceEnv>,
        registry: Arc<SpaceRegistry>,
        hub: Arc<TaskHub>,
        ws_id: String,
        limits: RunLimits,
    ) -> Self {
        Self {
            pool,
            env,
            registry,
            hub,
            ws_id,
            limits,
            state: Mutex::new(RunState {
                task_id: None,
                sink: None,
                run: None,
                cancel_requested: false,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RunState> {
        // 锁内只有普通数据，中毒只可能来自 panic 展开的写者：沿用旧值比让整台
        // machine 失效更接近真实。
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 一次终态写。`IllegalTransition` / `Closed` 说明别的路径已经写定（先到者胜）
    /// 或 Hub 已关，重试只会撞同一堵墙，故顺手 retire。
    async fn settle(&self, sink: &TaskSink, state: TaskState, outcome: TaskOutcome) {
        match sink.finish(state, outcome).await {
            Ok(()) => self.retire(),
            Err(err @ (SinkError::IllegalTransition { .. } | SinkError::Closed)) => {
                tracing::debug!(error = %err, "the conversation turn was already settled");
                self.retire();
            }
            Err(err) => {
                warn!(error = %err, "the conversation turn settle was rejected");
                self.retire();
            }
        }
    }

    /// 注册描述。`kind` 同时是 Hub 的路由键，由常量拼出 —— 手写字面量会在前缀
    /// 一改时注册到一个没人会用的键上，提交时才报 `UnknownKind`。
    fn descriptor_of() -> MachineDescriptor {
        MachineDescriptor {
            kind: format!("{CONVERSATION_KIND_PREFIX}{SPACE_AGENT_NAME}"),
            // 与 task 模式的执行体同 tag：观察侧按 tag 聚合，自造新值只会多一格。
            state_tag: "agent".to_string(),
            input_tag: PROMPT_TAG.to_string(),
            description: "runs one turn inside the space's @master conversation".to_string(),
        }
    }

    /// 收口：此后本实例不再接受取消转发（终态已写定）。
    fn retire(&self) {
        let mut state = self.lock();
        state.run = None;
        state.sink = None;
    }

    /// `begin()` 之后是否已有取消在等：终态那时已由 `cancel()` 写定，这里只负责
    /// 不再起跑。查询点紧贴 `begin()` 与 `spawn_run` 两处 —— 中间隔着两次查库。
    fn canceled_since_launch(&self) -> bool {
        self.lock().cancel_requested
    }

    /// 取消本轮的 run（代次不匹配即 no-op：那是同会话的下一轮）。
    fn cancel_run(&self, run: &RunHandle) {
        self.env
            .chat_runs
            .cancel_generation(&run.conversation_id, run.token);
    }

    /// 桥接并等到终态。
    ///
    /// 终态只认 `TurnFeed::finished()`：帧通道是 broadcast 有损通道，且在途轮的
    /// 发送端与注册条目同寿命，`rx.recv()` 不会返回 `Closed` —— 任何「等 rx 关流」
    /// 的执行体都会永不返回，进而让整个空间永久忙。
    async fn bridge(&self, sink: &TaskSink, conv_id: &str, frames: LiveFrames) -> TurnEnd {
        let feed = frames.feed;
        let mut rx = frames.rx;
        // 帧通道只作实时视图（丢帧由快照与终态结果兜），因此 Closed / 偏移撞车都
        // 只关掉这一路，不当终态。
        let mut rx_open = true;
        let mut offset = 0u64;
        let watchdog = sleep(WATCHDOG_TICK);
        tokio::pin!(watchdog);

        loop {
            tokio::select! {
                received = rx.recv(), if rx_open => match received {
                    Ok(frame) => {
                        let ChatSseEvent::TextDelta { content, .. } = &frame.event else {
                            continue;
                        };
                        if content.is_empty() {
                            continue;
                        }
                        if !matches!(
                            write_delta(sink, &mut offset, content.as_bytes()).await,
                            DeltaWrite::Written
                        ) {
                            rx_open = false;
                        }
                    }
                    // 落后只影响实时视图：缺的正文在终态结果里是完整的。
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => rx_open = false,
                },
                _ = feed.finished() => break,
                _ = &mut watchdog => {
                    if self.env.chat_runs.is_active(conv_id) {
                        watchdog.as_mut().reset(Instant::now() + WATCHDOG_TICK);
                        continue;
                    }
                    // run 任务已经结束（正常收尾 / panic / abort 都算），feed 却没置
                    // 终态：只有 `finish()` 自己没跑成这一种可能，给它一段收口预算。
                    if tokio::time::timeout(self.limits.cap_settle, feed.finished())
                        .await
                        .is_err()
                    {
                        warn!(conversation_id = %conv_id, "the turn feed never settled");
                        return TurnEnd::Unconverged;
                    }
                    break;
                }
            }
        }

        match feed.outcome() {
            Some(outcome) => TurnEnd::Settled(outcome),
            None => TurnEnd::WithoutOutcome,
        }
    }
}

/// 一轮的收口结论。
enum TurnEnd {
    Settled(FeedOutcome),
    /// `finished` 已置位却没有终态结果：`finish()` 的不变量被破坏了。
    WithoutOutcome,
    /// 看门狗兜底到点。
    Unconverged,
}

#[async_trait]
impl Machine for ConversationMachine {
    fn descriptor(&self) -> MachineDescriptor {
        Self::descriptor_of()
    }

    async fn submit(&self, task: Task, sink: TaskSink) -> Result<(), MachineError> {
        let prompt = prompt_of(&task.input)?;
        let id = task.id;
        let deadline = task.deadline;
        let limits = limits_for(deadline, self.limits);

        // 身份与终态出口先登记：取消可能早于起跑，那时只有这里能落终态。
        let cancel_requested = {
            let mut state = self.lock();
            state.task_id = Some(id);
            state.sink = Some(sink.clone());
            state.cancel_requested
        };

        // 入口过期判定一次做定：`sleep(0)` 的首个 poll 仍是 `Pending`，交给 run.rs
        // 的上限循环等于让一条注定超时的任务先白跑一轮。
        if deadline.is_some_and(|at| at <= Utc::now()) {
            self.settle(&sink, TaskState::TimedOut, deadline_outcome())
                .await;
            return Ok(());
        }
        if cancel_requested {
            self.settle(&sink, TaskState::Canceled, canceled_outcome())
                .await;
            return Ok(());
        }

        // 准入发生在 Hub 分配 id 之前，那时提不出「自己」；提交之后复查一次，排除自身。
        let others = task_ids(
            self.hub
                .active_tasks()
                .iter()
                .filter(|active| active.id != id),
        );
        if !others.is_empty() {
            self.settle(&sink, TaskState::Failed, workspace_busy_outcome(&others))
                .await;
            return Ok(());
        }

        if let Err(err) = sink.begin().await {
            // 终态已被另一条路径写定（取消早于起跑）或 Hub 已关：没有可推进的一轮。
            warn!(task_id = %id, error = %err, "the conversation turn cannot begin");
            self.retire();
            return Ok(());
        }

        // 起跑已经成立，`cancel()` 从此走不通「未起跑」那条路：它在等 `state.run`
        // 出现，而下面还有几个 await 才登记。这一段里到达的取消只能靠这里复查，
        // 否则终态已落 `Canceled`，这一轮仍会起跑，往会话里多塞一轮。
        if self.canceled_since_launch() {
            return Ok(());
        }

        // 空间会话是「每空间一条」的幂等单例：先建会话、后注册 run（run 的参数就是
        // 这一行），窗口内抢注的代价只是提前出现一条本来就要存在的会话。
        let (conv_id, created) =
            match conversations::ensure_space_session(&self.pool, &self.ws_id, SPACE_AGENT_NAME)
                .await
            {
                Ok(pair) => pair,
                Err(err) => {
                    warn!(ws_id = %self.ws_id, error = %err, "cannot ensure the space session");
                    self.settle(
                        &sink,
                        TaskState::Failed,
                        error_outcome("space_unavailable", err.to_string()),
                    )
                    .await;
                    return Ok(());
                }
            };
        if created {
            tracing::info!(ws_id = %self.ws_id, conversation_id = %conv_id, "space session created by a dispatch");
        }
        let conv = match conversations::find_by_id_and_workspace(&self.pool, &conv_id, &self.ws_id)
            .await
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                self.settle(
                    &sink,
                    TaskState::Failed,
                    error_outcome(
                        "space_unavailable",
                        format!("space session {conv_id} is not readable in {}", self.ws_id),
                    ),
                )
                .await;
                return Ok(());
            }
            Err(err) => {
                warn!(conversation_id = %conv_id, error = %err, "cannot read the space session");
                self.settle(
                    &sink,
                    TaskState::Failed,
                    error_outcome("space_unavailable", err.to_string()),
                )
                .await;
                return Ok(());
            }
        };

        // 合成文本是这一轮的 user 消息：来源空间 / 会话的归属留在台账，不塞进 prompt。
        let message = format!("[peco-dispatch] task={id}\n{prompt}");
        // 第二次复查紧贴起跑点：上面两次查库（建会话 / 读会话行）同样可能横跨一次取消。
        if self.canceled_since_launch() {
            return Ok(());
        }

        let deps = RunDeps {
            pool: &self.pool,
            env: self.env.as_ref(),
            spaces: self.registry.as_ref(),
            chat_runs: self.env.chat_runs.as_ref(),
            limits,
            // 会话轮的产物有两个读者：`artifacts` 表（前端）与任务快照（台账 / inspect）。
            // 后者只有拿着任务的 sink 才写得进去。
            artifacts: Some(sink.clone()),
        };
        let frames = match spawn_run(
            deps,
            &self.ws_id,
            &conv,
            message.clone(),
            Content::Text(message),
            RunAudience::Dispatch,
        )
        .await
        {
            Ok(frames) => frames,
            Err(err) => {
                self.settle(&sink, TaskState::Failed, run_error_outcome(&err))
                    .await;
                return Ok(());
            }
        };

        // 代次由注册表在 spawn 内部写入帧流：任务侧取消只按它比对。
        let token = frames.run_token;
        let cancel_now = {
            let mut state = self.lock();
            state.run = Some(RunHandle {
                conversation_id: conv_id.clone(),
                token,
            });
            state.cancel_requested
        };
        // 起跑期间到达的取消：此刻才有代次可比对。
        if cancel_now {
            self.cancel_run(&RunHandle {
                conversation_id: conv_id.clone(),
                token,
            });
        }

        let (state, outcome) = match self.bridge(&sink, &conv_id, frames).await {
            TurnEnd::Settled(outcome) => outcome_of(outcome),
            TurnEnd::WithoutOutcome => (
                TaskState::Failed,
                error_outcome(
                    "looper_closed",
                    "turn ended without a terminal outcome".to_string(),
                ),
            ),
            TurnEnd::Unconverged => (
                TaskState::Failed,
                error_outcome(
                    "looper_closed",
                    "turn did not converge within settle grace".to_string(),
                ),
            ),
        };
        self.settle(&sink, state, outcome).await;
        Ok(())
    }

    async fn cancel(&self, id: &TaskId) -> Result<(), MachineError> {
        let (run, sink) = {
            let mut state = self.lock();
            if state.task_id.is_some_and(|task_id| task_id != *id) {
                return Err(MachineError::NotFound { id: *id });
            }
            state.cancel_requested = true;
            (state.run.clone(), state.sink.clone())
        };
        match run {
            Some(run) => self.cancel_run(&run),
            // 未起跑：没有可转发的控制端，直接落终态 —— 否则这一轮还会起跑。
            None => {
                if let Some(sink) = sink {
                    self.settle(&sink, TaskState::Canceled, canceled_outcome())
                        .await;
                }
            }
        }
        // 未知 id 与已终态都算成功：任务的所有权在 Hub，这里只转发。
        Ok(())
    }

    async fn snapshot(&self, id: &TaskId) -> Result<TaskSnapshot, MachineError> {
        // Hub 是权威副本：本执行体不另存状态，终态只经 sink 写一处。
        self.hub.snapshot(id).await
    }
}

/// 增量落进 sink 的偏移通道。Hub 校验连续性并给出真实缺口，按它校正一次即可。
enum DeltaWrite {
    Written,
    /// 校正后仍不连续，或终态已被写定：本轮不再往帧流上写。
    Blocked,
}

async fn write_delta(sink: &TaskSink, offset: &mut u64, data: &[u8]) -> DeltaWrite {
    let chunk = |at: u64| OutputChunk {
        stream: TEXT_STREAM.to_string(),
        offset: at,
        data: data.to_vec(),
    };
    match sink.output(chunk(*offset)).await {
        Ok(()) => {
            *offset += data.len() as u64;
            DeltaWrite::Written
        }
        Err(SinkError::OffsetGap { expected, .. }) => {
            *offset = expected;
            match sink.output(chunk(expected)).await {
                Ok(()) => {
                    *offset += data.len() as u64;
                    DeltaWrite::Written
                }
                Err(_) => DeltaWrite::Blocked,
            }
        }
        Err(_) => DeltaWrite::Blocked,
    }
}

/// 有 deadline 时上限就是 deadline 本身：`grace = 0` 让 `max(start + run,
/// attention)` 退化，「注意力 ≤ deadline 时不变，晚于 deadline 则立即到点」由此
/// 白拿，不需要额外代码。
fn limits_for(deadline: Option<DateTime<Utc>>, base: RunLimits) -> RunLimits {
    let Some(at) = deadline else {
        return base;
    };
    RunLimits {
        headless_run: (at - Utc::now()).to_std().unwrap_or(Duration::ZERO),
        headless_grace: Duration::ZERO,
        cap_settle: base.cap_settle,
    }
}

fn prompt_of(input: &TaggedJson) -> Result<String, MachineError> {
    if input.tag == PROMPT_TAG
        && let Some(prompt) = input.payload.as_str()
    {
        return Ok(prompt.to_string());
    }
    Err(MachineError::Illegal {
        reason: format!(
            "input must carry tag \"{PROMPT_TAG}\" with a string payload, got tag \"{}\"",
            input.tag
        ),
    })
}

/// 终态映射。成功与失败复用 core 的同一张表（`error.kind` 的词表只有一份），
/// 只有取消的成因需要在这一侧再分一次 —— looper 只知道「被取消」。
fn outcome_of(outcome: FeedOutcome) -> (TaskState, TaskOutcome) {
    match outcome {
        FeedOutcome::Completed { text } => verdict_of_turn(TurnOutcome::Success { text }),
        FeedOutcome::Failed { reason } => verdict_of_turn(TurnOutcome::Failed {
            reason,
            partial_text: String::new(),
        }),
        FeedOutcome::Cancelled { cause } => match cause {
            // 上限到点是超时，不是用户取消：派发方等的是一个会到点的硬上限。
            CancelCause::Cap => (TaskState::TimedOut, deadline_outcome()),
            CancelCause::User => verdict_of_turn(cancelled_turn()),
            CancelCause::Shutdown => {
                let (state, mut outcome) = verdict_of_turn(cancelled_turn());
                if let Some(error) = outcome.error.as_mut() {
                    error.message = "daemon shutting down".to_string();
                }
                (state, outcome)
            }
        },
    }
}

fn cancelled_turn() -> TurnOutcome {
    TurnOutcome::Failed {
        reason: TurnFailureReason::Cancelled,
        partial_text: String::new(),
    }
}

fn canceled_outcome() -> TaskOutcome {
    verdict_of_turn(cancelled_turn()).1
}

/// delegate 到 run.rs 抛出来的装配错误：四类各自一个终态，不重试、不降级到 task
/// 模式 —— 派发者从回执或快照就能看到确定原因。
fn run_error_outcome(error: &RunError) -> TaskOutcome {
    let (kind, message) = match error {
        RunError::Busy => (
            "workspace_busy",
            "a conversation turn registered concurrently".to_string(),
        ),
        RunError::Space(err) => ("space_unavailable", err.to_string()),
        RunError::Agent(detail) => ("agent_unavailable", detail.clone()),
        RunError::Provider(failure, detail) => {
            ("provider_unavailable", failure.user_message(detail))
        }
    };
    error_outcome(kind, message)
}

fn workspace_busy_outcome(others: &[String]) -> TaskOutcome {
    let total = others.len();
    let listed: Vec<&str> = others
        .iter()
        .take(MAX_LISTED_TASKS)
        .map(String::as_str)
        .collect();
    let mut detail = listed.join(", ");
    if total > MAX_LISTED_TASKS {
        detail.push_str(&format!(", +{} more", total - MAX_LISTED_TASKS));
    }
    error_outcome(
        "workspace_busy",
        format!("{total} task(s) still running: {detail}"),
    )
}

fn deadline_outcome() -> TaskOutcome {
    error_outcome(
        "dispatch_deadline",
        "dispatch turn exceeded its deadline".to_string(),
    )
}

fn error_outcome(kind: &str, message: String) -> TaskOutcome {
    TaskOutcome {
        output: None,
        error: Some(TaskError {
            kind: kind.to_string(),
            message,
            detail: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use peco_core::machine::{HubConfig, InMemoryStore, TaskContext, TaskSource};
    use peco_core::tools::WorkspaceHub;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::chat::active::ChatActiveRuns;

    fn active_task(id: u128, kind: &str) -> ActiveTask {
        ActiveTask {
            id: TaskId(Uuid::from_u128(id)),
            kind: kind.to_string(),
        }
    }

    fn conversation_kind() -> String {
        format!("{CONVERSATION_KIND_PREFIX}{SPACE_AGENT_NAME}")
    }

    // ── 准入锁 ──────────────────────────────────────────────────────────

    /// 同一空间必须排队在同一把锁上，不同空间互不相干：锁若按调用新建，两个
    /// 派发会同时通过预检，独占语义就不存在了。
    ///
    /// 变异方法：`lock_for` 每次返回新的 `Arc` → 第一条断言变红。
    #[test]
    fn the_same_space_shares_one_admission_lock() {
        let table = AdmissionTable::new();
        assert!(
            Arc::ptr_eq(&table.lock_for("ws_a"), &table.lock_for("ws_a")),
            "同一空间的两次准入必须排在同一把锁上"
        );
        assert!(
            !Arc::ptr_eq(&table.lock_for("ws_a"), &table.lock_for("ws_b")),
            "不同空间不应互相卡住"
        );
    }

    /// 准入锁的持有期就是「预检 → 提交」的窗口：第一段不放手，第二段进不来。
    ///
    /// 变异方法：`admit_task` / `admit_conversation` 不持守卫（取完即 drop）→
    /// 第二个 `lock_owned` 立刻成功，超时断言变红。
    #[tokio::test]
    async fn the_admission_lock_covers_the_whole_window() {
        let table = Arc::new(AdmissionTable::new());
        let held = table.lock_for("ws_a").lock_owned().await;

        let blocked = tokio::time::timeout(
            Duration::from_millis(50),
            table.lock_for("ws_a").lock_owned(),
        )
        .await;
        assert!(blocked.is_err(), "已持有的窗口内不得再进一个准入");

        drop(held);
        let next =
            tokio::time::timeout(Duration::from_secs(1), table.lock_for("ws_a").lock_owned()).await;
        assert!(next.is_ok(), "放锁之后下一个准入必须立刻进来");
    }

    // ── 忙因词表 ────────────────────────────────────────────────────────

    /// 判据 1：某会话有在途轮。判据读的是注册表本身（`is_active`），不是第二份状态。
    ///
    /// 变异方法：理由里的 id 换成空间 id 或写成 `busy` → 断言变红。
    #[test]
    fn an_active_turn_is_reported_with_the_conversation_id() {
        let runs = ChatActiveRuns::new();
        let ids = vec!["conv-1".to_string(), "conv-2".to_string()];
        assert_eq!(
            turn_busy_reason(&ids, |id| runs.is_active(id)),
            None,
            "没有在途轮时判据 1 不命中"
        );

        let (_rx, guard) = runs.register("conv-2");
        assert_eq!(
            turn_busy_reason(&ids, |id| runs.is_active(id)).as_deref(),
            Some("conversation-turn: conv-2"),
            "命中第一个有在途轮的会话"
        );

        drop(guard);
        assert_eq!(
            turn_busy_reason(&ids, |id| runs.is_active(id)),
            None,
            "条目释放后不再算忙"
        );
    }

    /// 判据 2：会话任务单独报，其它任务聚合报（上限 5 条，超出附 `+k more`）。
    ///
    /// 变异方法：两条判据合并成一条 → 「agent 任务不拒 task 模式」那条断言变红；
    /// 上限改成 3 → 聚合串变红。
    #[test]
    fn the_busy_reason_vocabulary_is_exact() {
        let conversation = active_task(1, "conversation:@master");
        let agent = active_task(2, "agent:@master");

        assert_eq!(
            conversation_task_reason(std::slice::from_ref(&conversation)).as_deref(),
            Some("conversation-task: 00000000-0000-0000-0000-000000000001"),
            "会话任务在飞时 task 模式必须被拒"
        );
        assert_eq!(
            conversation_task_reason(std::slice::from_ref(&agent)),
            None,
            "普通任务在飞不阻止 task 模式（反向排他只约束会话任务）"
        );

        assert_eq!(
            busy_reason(std::slice::from_ref(&agent)).as_deref(),
            Some("machine-task: 00000000-0000-0000-0000-000000000002"),
            "普通任务在飞时会话模式必须被拒"
        );
        assert_eq!(
            busy_reason(&[agent, conversation]).as_deref(),
            Some("conversation-task: 00000000-0000-0000-0000-000000000001"),
            "会话任务是更强的理由，必须先报"
        );
        assert_eq!(busy_reason(&[]), None, "空闲的空间不构成拒绝");

        let many: Vec<ActiveTask> = (1..=7).map(|n| active_task(n, "agent:@master")).collect();
        let reason = busy_reason(&many).expect("七条非终态任务必须命中判据 2");
        assert_eq!(
            reason,
            "machine-task: 00000000-0000-0000-0000-000000000001, \
             00000000-0000-0000-0000-000000000002, \
             00000000-0000-0000-0000-000000000003, \
             00000000-0000-0000-0000-000000000004, \
             00000000-0000-0000-0000-000000000005, +2 more",
            "只列前 {} 条，其余折成 +k more",
            MAX_LISTED_TASKS
        );
    }

    // ── 执行体 ──────────────────────────────────────────────────────────

    /// `kind` 同时是 Hub 的路由键：由常量拼出，且值必须是 `conversation:@master`
    /// （`agent:@master` 那一格永不被碰）。
    ///
    /// 变异方法：把手写字面量改成别的前缀（或改 `CONVERSATION_KIND_PREFIX`）→
    /// 第一条断言变红。
    #[test]
    fn the_kind_is_derived_from_the_conversation_prefix() {
        let descriptor = ConversationMachine::descriptor_of();
        assert_eq!(descriptor.kind, "conversation:@master");
        assert_eq!(
            descriptor.kind,
            format!("{CONVERSATION_KIND_PREFIX}{SPACE_AGENT_NAME}"),
            "kind 必须由常量拼出，不能另写一份字面量"
        );
        assert_eq!(descriptor.input_tag, "prompt");
        assert_eq!(
            descriptor.state_tag, "agent",
            "观察侧按 tag 聚合，不自造新值"
        );
    }

    /// 有 deadline 时上限就是它本身：`grace = 0` 让 `max(start + run, attention)`
    /// 退化 —— attach 不续期，暂停跨过 deadline 后 Resume 立即到点。
    ///
    /// 变异方法：保留 base 的宽限 → 第二条断言变红（deadline 会被推后 30 分钟）。
    #[test]
    fn a_deadline_becomes_the_run_cap_without_grace() {
        let base = RunLimits::default();
        let without = limits_for(None, base);
        assert_eq!(without.headless_run, base.headless_run);
        assert_eq!(without.headless_grace, base.headless_grace);

        let deadline = Utc::now() + chrono::Duration::seconds(30);
        let with = limits_for(Some(deadline), base);
        assert_eq!(
            with.headless_grace,
            Duration::ZERO,
            "宽限会把 deadline 推后"
        );
        assert!(
            with.headless_run > Duration::from_secs(25)
                && with.headless_run <= Duration::from_secs(30),
            "上限是到 deadline 的剩余时长，实际 {:?}",
            with.headless_run
        );
        assert_eq!(with.cap_settle, base.cap_settle, "收尾预算仍取默认值");
    }

    /// 终态映射：成功与失败复用 core 的表（`error.kind` 词表只有一份），取消的成因
    /// 在这一侧再分一次 —— `Cap` 是超时，`User` / `Shutdown` 是取消。
    ///
    /// 变异方法：`Cap` 落成 `Canceled` → 第一条变红（派发方读到的是一轮超时）；
    /// 失败原因按文案反解 → `rate_limited` 那条变红。
    #[test]
    fn the_terminal_mapping_keeps_the_cause_typed() {
        let (state, outcome) = outcome_of(FeedOutcome::Completed {
            text: "答".to_string(),
        });
        assert_eq!(state, TaskState::Completed);
        let output = outcome.output.expect("成功轮必须带正文");
        assert_eq!(output.tag, "text", "回执按这个 tag 取正文");
        assert_eq!(output.payload, json!("答"));

        let (state, outcome) = outcome_of(FeedOutcome::Cancelled {
            cause: CancelCause::Cap,
        });
        assert_eq!(state, TaskState::TimedOut, "上限到点是超时，不是用户取消");
        assert_eq!(
            outcome.error.expect("终态必须带原因").kind,
            "dispatch_deadline"
        );

        let (state, outcome) = outcome_of(FeedOutcome::Cancelled {
            cause: CancelCause::User,
        });
        assert_eq!(state, TaskState::Canceled);
        assert_eq!(outcome.error.expect("终态必须带原因").kind, "canceled");

        let (state, outcome) = outcome_of(FeedOutcome::Cancelled {
            cause: CancelCause::Shutdown,
        });
        assert_eq!(state, TaskState::Canceled);
        assert_eq!(
            outcome.error.expect("终态必须带原因").message,
            "daemon shutting down"
        );

        // 失败原因原样带类型：把 provider 的英文文案改成任意字符串，kind 都不变。
        let (state, outcome) = outcome_of(FeedOutcome::Failed {
            reason: TurnFailureReason::RateLimited {
                attempts: 3,
                message: "429 whatever the provider says".to_string(),
            },
        });
        assert_eq!(state, TaskState::Failed);
        assert_eq!(outcome.error.expect("终态必须带原因").kind, "rate_limited");
    }

    // ── 过期 deadline 的入口判定 ────────────────────────────────────────

    /// 一个能装配出 `ConversationMachine` 的宿主。派发路径本身不在本用例范围内，
    /// 但 pool 与注册表要是真的：断言「没起跑」靠的是它们没被写过。
    async fn host() -> (Arc<SpaceEnv>, Arc<SpaceRegistry>, tempfile::TempDir) {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("teams")).unwrap();
        let config = crate::config::DaemonConfig::load_from(home.path()).unwrap();
        let pool = crate::db::connect(&config.db_url()).await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let shutdown = crate::shutdown::Shutdown::new();
        let peco = Arc::new(crate::space::peco::resolve(&config.peco_home));
        let wake = Arc::new(crate::wake::pump::WakePump::new(
            pool.clone(),
            Arc::clone(&peco),
            shutdown,
        ));
        let tasks = Arc::new(crate::space::tasks::TaskObserver::new(pool.clone(), wake));
        let env = Arc::new(SpaceEnv::new(
            &config,
            pool,
            crate::config::base_system_config(),
            peco,
            tasks,
            Arc::new(ChatActiveRuns::new()),
        ));
        let registry = Arc::new(SpaceRegistry::new(
            Arc::new(WorkspaceHub::new()),
            Arc::clone(&env),
        ));
        (env, registry, home)
    }

    fn task_with_deadline(deadline: Option<DateTime<Utc>>) -> Task {
        Task {
            id: TaskId(Uuid::nil()),
            kind: conversation_kind(),
            input: TaggedJson {
                tag: PROMPT_TAG.to_string(),
                payload: json!("把报表跑出来"),
            },
            context: TaskContext {
                scope: None,
                data: None,
            },
            source: TaskSource::System {
                component: "test".to_string(),
            },
            deadline,
            labels: BTreeMap::new(),
            created_at: Utc::now(),
        }
    }

    /// 过期的 deadline 必须在起跑前收敛：不建会话、不注册 run、终态 `TimedOut`。
    ///
    /// 变异方法：把入口判定挪进 run 的上限循环（或删掉）→ 这里会走 `ensure_space_session`
    /// 并留下一条会话行，两条「零副作用」断言变红。
    #[tokio::test]
    async fn an_overdue_deadline_settles_timed_out_without_starting_a_turn() {
        let (env, registry, _home) = host().await;
        let hub = TaskHub::new(HubConfig::default(), Arc::new(InMemoryStore::new()));
        let machine = Arc::new(ConversationMachine::new(
            env.pool.clone(),
            Arc::clone(&env),
            registry,
            Arc::clone(&hub),
            "ws_alpha".to_string(),
            RunLimits::default(),
        ));
        hub.register(machine as Arc<dyn Machine>)
            .expect("the conversation machine registers under its own kind");

        let kind = conversation_kind();
        let id = hub
            .submit(
                &kind,
                task_with_deadline(Some(Utc::now() - chrono::Duration::seconds(1))),
            )
            .await
            .expect("submit");
        let snapshot = hub
            .await_terminal(&id, Some(Duration::from_secs(5)))
            .await
            .expect("an overdue task must reach a terminal state");
        assert_eq!(snapshot.state, TaskState::TimedOut);
        assert_eq!(
            snapshot
                .outcome
                .expect("a terminal task carries an outcome")
                .error
                .expect("a timed out task carries an error")
                .kind,
            "dispatch_deadline"
        );
        assert!(
            snapshot.state_detail.is_none(),
            "失败细节只落 TaskOutcome.error，两种模式的 state_detail 都是 None"
        );

        assert_eq!(env.chat_runs.active_count(), 0, "过期的任务不得起跑一轮");
        let conversations: i64 = sqlx::query_scalar("SELECT count(*) FROM conversations")
            .fetch_one(&env.pool)
            .await
            .expect("count conversations");
        assert_eq!(conversations, 0, "不得为一个注定超时的任务建会话");
    }
}
