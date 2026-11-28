//! 一次会话运行的执行体：HTTP 触发的轮与无客户端的唤醒投递共用同一条 looper 链。
//!
//! 与 [`handler`](super::handler) 的分工：handler 只做鉴权、取参、会话归属与响应
//! 封装；把 user 文本交给 looper、把 assistant 文本与产物落库、把 looper 事件转成
//! 帧都在这里。这些若各入口各写一份，前端看到的气泡就会与 `messages` 表分叉。
//!
//! **这一轮的生命周期不挂在 SSE 连接上**：事件出口恒为 [`TurnFeed`]，有没有订阅者
//! 是 feed 内部的事（见 [`RunSink`]）。客户端断连因此不再是事件 —— 少了这条分支，
//! 「关页面 = 杀掉这一轮、已产出的正文一个字都不落库」才不再成立。
//!
//! 一次收尾只有三个来源：looper 自己走到终态、用户 cancel、停机。观看者的来去不在
//! 其中；唯一与注意力有关的是唤醒轮的轮级上限，且它只能把上限往后推（见
//! [`headless_deadline`]）。
//!
//! 注册（这个会话谁在跑）在装配校验之后、looper spawn 之前完成，由 [`spawn_run`]
//! 自己做：注册早于「空间是否打开 / agent 是否还在」的校验，一个注定 409 的请求
//! 就会把该会话在途的 run 挤掉。有在途轮即 `Busy`（409）—— 顶替语义随 detach 一起
//! 删除：页面重载只需 attach，不需要挤掉别人正在看的那一轮。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use model_provider::{Content, Usage, text_of_blocks};
use peco_core::agent::{
    AgentLooper, LooperEvent, LooperState, ResponseOrigin, TurnFailureReason, TurnOutcome,
};
use peco_core::machine::{MAX_ARTIFACTS_PER_TASK, TaskSink, artifact_from_decl};
use peco_core::session::Session;
use peco_core::session::SessionPersister;
use peco_core::tools::KnowledgeAccess;
use sqlx::SqlitePool;
use tokio::time::Instant;
use uuid::Uuid;

use crate::LOCAL_USER_ID;
use crate::db::conversations::ConversationRow;
use crate::db::{agents, conversations, messages};
use crate::error::DaemonError;
use crate::provider::{self, ProviderFailure};
use crate::session_store::{SqliteSessionPersister, hydrate_inflight_turn};
use crate::space::SpaceEnv;
use crate::space::registry::SpaceRegistry;

use super::active::{ChatActiveRuns, ChatControl, RunRegistration};
use super::feed::{Audience, CancelCause, FeedOutcome, LiveFrames, TurnFeed};
use super::interrupt::relabel_last_interrupted_turn;
use super::sse::{
    ChatSseEvent, SubAgentInfo, UsageData, extract_sub_agent_result, map_looper_event,
    parse_sub_agent_infos, strip_suffix,
};

/// 一轮事件的出口。
pub(crate) enum RunSink {
    /// 有 HTTP 订阅者的一轮：出口是 feed，订阅者的来去与这一轮无关。
    Live(Arc<TurnFeed>),
    /// 唤醒轮：没有前端在看，事件只需进 feed（快照与终态判定照旧工作）。
    Headless(Arc<TurnFeed>),
    /// 派发进会话的一轮：同样没人守着连接，但有客户端能暂停。
    Dispatch(Arc<TurnFeed>),
}

impl RunSink {
    /// 送出一帧；永不失败 —— 失败面被 [`TurnFeed::publish`] 内部消化掉了。
    fn send(&self, event: ChatSseEvent) -> u64 {
        self.feed().publish(event)
    }

    fn feed(&self) -> &Arc<TurnFeed> {
        match self {
            Self::Live(feed) | Self::Headless(feed) | Self::Dispatch(feed) => feed,
        }
    }

    /// 这一轮的受众。出口形态与受众一一对应，转换只在这一个点发生。
    fn audience(&self) -> RunAudience {
        match self {
            Self::Live(_) => RunAudience::Live,
            Self::Headless(_) => RunAudience::Headless,
            Self::Dispatch(_) => RunAudience::Dispatch,
        }
    }
}

/// 唤醒轮结束的信号：Drop 即广播一条 `wake_turn_done`。
///
/// 挂在 Drop 上而不是在循环末尾写一句调用：早退（查询送不进去、控制通道关闭、
/// 上限到点）与 panic 展开都会跳过末尾语句，而「前端不刷新就看不到这一轮」
/// 恰恰要在这些路径上也成立。
struct WakeTurnSignal {
    tasks: Arc<crate::space::tasks::TaskObserver>,
    ws_id: String,
    conversation_id: String,
}

impl Drop for WakeTurnSignal {
    fn drop(&mut self) {
        self.tasks
            .notify_wake_turn(&self.ws_id, &self.conversation_id);
    }
}

/// 任务收尾守卫：Drop 时保证 feed 已经发出 `done`。
///
/// 正常路径由事件循环自己发终态帧；早退（查询送不进去）与 panic 展开会跳过它，
/// 订阅者就会一直等一个永远不来的 `done`。挂在 Drop 上而不是每处补调用：这些
/// 路径都要收敛，漏一处就是一条永远不断流的响应。
struct TurnEndGuard {
    feed: Arc<TurnFeed>,
}

impl Drop for TurnEndGuard {
    fn drop(&mut self) {
        self.feed.finish();
    }
}

/// 唤醒轮的时长上限三件套：生产值就是 `Default` 的那一组，端到端用例注入
/// 毫秒级的值。
///
/// 只作用于 [`RunAudience::Headless`]。这类轮没有人可救，卡死会永久占住该会话的
/// 运行条目、让唤醒队列永久让路；用户手打的一轮不设上限 —— 它只由用户 cancel 与
/// 停机收。
///
/// 做成可注入，是因为「到点 → 取消 → 收尾 → 改写成因」这条链只有整条跑出来才
/// 算数：写成常量就只能等上限真正到点，没有别的办法驱动它。
#[derive(Debug, Clone, Copy)]
pub struct RunLimits {
    /// 无人接手时留给工具与模型推进的时长。
    ///
    /// 与 [`crate::wake::DELIVERING_TIMEOUT`] 无关：一个是等投递认领，一个是等
    /// 一条真的在跑的轮，两件事各有一份数。
    pub headless_run: Duration,
    /// 上限到点之后再给的一段：有人接手就续一次，给「刚被打开的长任务」留出余量。
    pub headless_grace: Duration,
    /// 取消之后等 looper 收尾（冻结 + 落盘）的上限，与 [`SHUTDOWN_SETTLE`] 同一个
    /// 形状：工具卡住时宁可少落一条快照，也不能让注册条目永久占着这个会话。
    pub cap_settle: Duration,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            headless_run: Duration::from_secs(90 * 60),
            headless_grace: Duration::from_secs(30 * 60),
            cap_settle: Duration::from_secs(4),
        }
    }
}

/// 上限中止写进历史的中断成因。与停机那条同理：core 的取消路径只会写「用户取消」，
/// 而这一轮不是用户停的。
///
/// 按受众分开：唤醒轮与派发进会话的轮是两件事，历史里要能分得开。
const WAKE_CAP_CANCEL_REASON: &str = "wake turn run limit";
/// 派发进会话的那一轮。
const DISPATCH_CAP_CANCEL_REASON: &str = "dispatch turn run limit";

/// 时长的人读形态：整小时说小时，其余说分钟。
///
/// 上限默认是 90 分钟 + 30 分钟宽限，用户读到的是「2 小时」；注入毫秒级上限的
/// 只有用例，那里说「分钟」不会误导任何人。
fn duration_text(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{} 小时", secs / 3600)
    } else {
        format!("{} 分钟", secs.div_ceil(60))
    }
}

/// 上限到点的帧文案：说清是哪一种轮、上限多长。
///
/// 上限是注入值（用例注入毫秒级的一组），写死「2 小时」在那些场景里与事实相反；
/// 两种受众的轮上限也不是同一件事。
fn cap_exceeded_message(audience: RunAudience, limits: RunLimits) -> String {
    let cap = limits.headless_run.saturating_add(limits.headless_grace);
    let subject = match audience {
        RunAudience::Headless => "唤醒轮",
        RunAudience::Dispatch => "派发轮",
        // 上限不作用于用户手打的一轮（见 [`RunAudience::cap_applies`]），这句取不到；
        // 给一个不指向任何具体受众的说法，免得为一条不可达分支造出第三种轮。
        RunAudience::Live => "本轮",
    };
    format!("{subject}超过 {}上限，服务端已中止", duration_text(cap))
}

/// 打断这一轮：先解释原因，再把成因落进 feed。
///
/// 两件事必须同时发生：取消之后 looper 若迟迟不收敛，事件循环会在收尾预算到点时
/// 直接 `break`，此后不会再有终态事件 —— 缺这一条成因，「上限到点」与「停机」
/// 都会被记成执行体异常。
fn interrupt(sink: &RunSink, message: String, cause: CancelCause) {
    sink.feed().mark_cancelling();
    sink.send(ChatSseEvent::Error {
        message,
        cancelled: true,
        conversation_id: sink.feed().conversation_id(),
    });
    sink.feed().record_outcome(FeedOutcome::Cancelled { cause });
}

/// 上限的到点时刻：`max(起点 + 运行上限 + 宽限, 最近一次注意力 + 宽限)`。
///
/// 取向是单向的：注意力只能把它往后推。若改成「从最近一次注意力重新计时」，一个
/// 反复被打开的轮会永远不到点 —— 而这条上限存在的唯一理由，就是兜住没人能救的轮。
fn headless_deadline(
    start: Instant,
    last_attention: Option<Instant>,
    limits: RunLimits,
) -> Instant {
    let base = start + limits.headless_run + limits.headless_grace;
    match last_attention {
        Some(at) => base.max(at + limits.headless_grace),
        None => base,
    }
}

/// 停机取消之后等 looper 收尾的上限（冻结 + 落盘）。
///
/// 工具卡住时这一轮永远走不到 Idle：宁可少落一条快照，也不能让进程等在这里
/// 被 SIGKILL。
pub(crate) const SHUTDOWN_SETTLE: Duration = Duration::from_secs(4);

// 暂停无时限，也不留替代性的兜底超时。代价是明确的：暂停中的轮会一直占着
// `ChatActiveRuns` 的条目 —— 该会话再发消息是 409，唤醒队列也一直让路 —— 直到
// 用户 Resume 或 Cancel。这是要的语义：暂停若会自己到点取消，用户回来时看到的
// 就是一句悄悄消失的对话。条目何时释放，完全由用户决定。

/// 这一轮的受众：决定唤醒侧副作用、首轮标题、暂停语义与轮级上限。
///
/// 五件事各有取值，而不是一个「有没有订阅者」的布尔量：派发进会话的一轮要给唤醒
/// 信号、要有轮级上限，同时必须接受 pause / resume —— 单一判据在这里必然自相
/// 矛盾。收尾本身仍只由 looper 事件流、用户 cancel 与停机决定 —— 后续订阅者的
/// 来去不改变这里任何一项。
#[derive(Clone, Copy, Debug)]
pub(crate) enum RunAudience {
    /// 用户手打的一轮，有客户端在看。
    Live,
    /// 唤醒轮：没有客户端，也没人能救。
    Headless,
    /// 派发进来的会话轮：同样没人守着连接，但有客户端能暂停。
    Dispatch,
}

impl RunAudience {
    /// 轮级上限：没有人能救的轮需要一个绝对上限。派发来的轮同样算 —— 派发方等不
    /// 到一个不会现身的用户来停它。
    fn cap_applies(self) -> bool {
        matches!(self, Self::Headless | Self::Dispatch)
    }

    /// 唤醒侧副作用：没有连接在等帧流，不广播前端就永远不刷新。
    fn wants_wake_signal(self) -> bool {
        matches!(self, Self::Headless | Self::Dispatch)
    }

    /// 唤醒轮没有人能发 Resume：真去 pause 会把 looper 与守卫一起钉在暂停态，
    /// 该会话的唤醒队列从此永久让路。
    fn ignores_pause(self) -> bool {
        matches!(self, Self::Headless)
    }

    /// 首轮标题取用户的第一条消息，只有用户手打的轮有这句话：派发轮的第一条消息
    /// 是任务提示词，改成标题只会在列表里留一条没人认得的记录。
    fn auto_title(self) -> bool {
        matches!(self, Self::Live)
    }

    /// 上限到点写进历史与帧文案的成因。`Live` 轮没有上限（见 [`Self::cap_applies`]），
    /// 取不到它；给最小同形值而不是 panic，是因为这句只作措辞。
    fn cap_cancel_reason(self) -> &'static str {
        match self {
            Self::Headless => WAKE_CAP_CANCEL_REASON,
            Self::Dispatch => DISPATCH_CAP_CANCEL_REASON,
            Self::Live => WAKE_CAP_CANCEL_REASON,
        }
    }

    /// wire 快照里的受众。与 [`Audience`] 是两套枚举，转换只在这一个点显式发生。
    fn feed_audience(self) -> Audience {
        match self {
            Self::Live => Audience::Live,
            Self::Headless => Audience::Headless,
            Self::Dispatch => Audience::Dispatch,
        }
    }
}

/// 一次运行所需的外部依赖。
///
/// 只取运行真正用到的几件，而不是整个 `AppState`：唤醒侧的装配本就绕不开
/// `AppState`，运行再反过来持有一条就会成环，而它也不需要 HTTP 配置与广播入口。
pub(crate) struct RunDeps<'a> {
    pub pool: &'a SqlitePool,
    /// looper 配置与派发 hook 的唯一装配点。
    pub env: &'a SpaceEnv,
    /// 已打开实例表：空间未打开时的失败面只从这里来。
    pub spaces: &'a SpaceRegistry,
    /// 会话级运行注册表：注册由 [`spawn_run`] 在装配校验之后完成。
    pub chat_runs: &'a ChatActiveRuns,
    /// 轮级上限：三个起轮入口传的是同一份值（HTTP 取 `AppState` 的那一份，投递端
    /// 与调度器在装配时各拿一份拷贝）。
    pub limits: RunLimits,
    /// 这一轮所属任务的写入口。`Some` 只出现在「任务变会话轮」的执行体里：工具
    /// 声明的产物要同时进任务快照，否则台账/inspect 侧看不见它们。三个起轮入口
    /// （HTTP / 唤醒投递 / 定时任务）传 `None` —— 那些轮没有任务可写。
    pub artifacts: Option<TaskSink>,
}

/// 装配失败面：只覆盖 spawn 之前的一段，跑起来之后的错误走日志与落库。
#[derive(Debug)]
pub(crate) enum RunError {
    /// 空间未索引 / 未打开。
    Space(DaemonError),
    /// 会话记着的 agent 已不在。
    Agent(String),
    /// agent 装不上，且原因是 provider 配置不可用（`diagnose` 给出的分类 + core 原文）。
    Provider(ProviderFailure, String),
    /// 该会话已有在途运行（这一轮在跑，与有没有人连着无关）。
    Busy,
}

/// 用必达的 `TurnComplete` 文本补齐落库累加器。
///
/// batch 轮的 `assistant_text` 全部来自可丢弃的 `ModelOutput(Batch)`：事件被
/// `try_send` 丢掉时，成功轮会写不出 assistant 行。`TurnComplete` 是必达的，
/// 用它补上最后的整段文本。`saw_text_delta` 为真说明是流式轮、文本已逐块累加
/// （掉一块后再补整段会让已到达的片段重复），故不补。
fn backfill_assistant_text(
    assistant_text: &mut String,
    saw_text_delta: bool,
    final_text: Option<&str>,
) {
    let Some(text) = final_text else { return };
    if saw_text_delta || text.is_empty() || assistant_text.ends_with(text) {
        return;
    }
    assistant_text.push_str(text);
}

/// 本轮终态落进 feed 的那一份。
///
/// 取消的成因只能在这里分辨：core 的取消路径对用户停、上限到点、停机一视同仁，
/// 三者的任务终态却不同（`Canceled` / `TimedOut` / `Canceled`）。两个旗标按「上限
/// 优先」判：上限已经先到点，之后到来的停机不再改写这一轮的性质。
fn feed_outcome(outcome: &TurnOutcome, capping: bool, shutting_down: bool) -> FeedOutcome {
    match outcome {
        TurnOutcome::Success { text } => FeedOutcome::Completed { text: text.clone() },
        TurnOutcome::Failed {
            reason: TurnFailureReason::Cancelled,
            ..
        } if capping => FeedOutcome::Cancelled {
            cause: CancelCause::Cap,
        },
        TurnOutcome::Failed {
            reason: TurnFailureReason::Cancelled,
            ..
        } if shutting_down => FeedOutcome::Cancelled {
            cause: CancelCause::Shutdown,
        },
        TurnOutcome::Failed {
            reason: TurnFailureReason::Cancelled,
            ..
        } => FeedOutcome::Cancelled {
            cause: CancelCause::User,
        },
        // 其余失败原因原样带类型过去：下游按 `TurnFailureReason` 分类，从英文文案
        // 反解等于把会演进的措辞当成契约。
        TurnOutcome::Failed { reason, .. } => FeedOutcome::Failed {
            reason: reason.clone(),
        },
    }
}

/// 记下本轮的 token 用量 —— `TurnComplete` 是它唯一出现的载荷。
///
/// 走到 Idle 时本轮会话已不可读（`total_usage()` 随之不可再取），而结束帧要带的
/// 用量只能是这一轮的量，故在事件扫过来时当场留下。
fn remember_turn_usage(last_usage: &mut Usage, event: &LooperEvent) {
    if let LooperEvent::TurnComplete { usage, .. } = event {
        *last_usage = usage.clone();
    }
}

/// 一轮收尾要下发的 SSE 事件序列：先那条状态迁移，再结束帧。
///
/// `done` 是「流结束」的唯一信号 —— 少了它，客户端只能把每次正常收尾当成意外
/// 断流，进而去重取。用量来自本轮的 `TurnComplete.usage`（即
/// `session.total_usage()`），与 `Shutdown.total_usage` 同源。
fn turn_end_events(
    state_change: LooperEvent,
    last_usage: Usage,
    conversation_id: &str,
) -> Vec<ChatSseEvent> {
    let mut events: Vec<ChatSseEvent> = map_looper_event(state_change, conversation_id)
        .into_iter()
        .collect();
    events.push(ChatSseEvent::Done {
        usage: last_usage.into(),
        conversation_id: conversation_id.to_string(),
    });
    events
}

/// 空间没打开就打开它；已打开时是零成本的一次查表。
///
/// 打开是幂等的（Hub 串行化同一目录的打开/关闭并复用实例），故唤醒投递与定时任务
/// 已经各自打开过之后再走一遍也不会多建一个实例。
async fn ensure_space_open(deps: &RunDeps<'_>, ws_id: &str) -> Result<(), RunError> {
    if deps
        .spaces
        .opened(ws_id)
        .await
        .map_err(RunError::Space)?
        .is_some()
    {
        return Ok(());
    }
    deps.spaces.open(ws_id).await.map_err(RunError::Space)?;
    Ok(())
}

/// 跑一轮：把 `message` / `content` 交给会话的 looper，事件经 feed 出去，
/// assistant 文本与工具产物照旧落库。
///
/// 返回这一轮的订阅端（首帧快照 + 后续帧）。`RunAudience::Headless` 的调用方直接
/// 丢弃它 —— 唤醒轮没有人在看帧。
///
/// 返回 `Ok` 表示校验全部通过、控制通道已登记、looper 已 spawn。查询的投递与
/// user 行的落库都发生在 spawn 出的任务内，早于本函数返回无法保证；投递失败作为
/// 一条错误帧送出，不再回传。
pub(crate) async fn spawn_run(
    deps: RunDeps<'_>,
    ws_id: &str,
    conv: &ConversationRow,
    message: String,
    content: Content,
    audience: RunAudience,
) -> Result<LiveFrames, RunError> {
    let conv_id = conv.id.clone();

    // ── 0. 空间没开着就先打开它（HTTP 发消息也算一次「要用这个空间」）────
    // 位置在装配校验之前、注册之前：打开失败与今天走同一条错误路径，一行注册条目
    // 都不会产生；反过来先注册，会让一次注定失败的请求把该会话挂上几百毫秒的 409，
    // 并且在那段窗口里让空闲回收看见「有轮在跑」。
    //
    // 副作用是 `touch_opened` 刷新 `last_opened_at` —— 正是想要的：用户发一条消息
    // 算一次工作事件，而切页面、开关 SSE 都不算。
    ensure_space_open(&deps, ws_id).await?;

    // ── 1. 加载空间实例与 Agent（从 agent_name 字段，非 agent_id）───────
    // 经 `SpaceRegistry` 取实例：空间未打开时是 409，路径与四个资源模块一致。
    let ws = deps
        .spaces
        .workspace(ws_id)
        .await
        .map_err(RunError::Space)?;
    // team_id 先取：agent 加载失败时要靠它重算层列表，才能判断失败是不是
    // 「provider 配置不可用」这一类。
    let team_id = deps.spaces.team_id(ws_id).await.map_err(RunError::Space)?;
    let agent = ws
        .agent_manager()
        .load_cached(&conv.agent_name)
        .map_err(|e| {
            let detail = format!("failed to load agent '{}': {e}", conv.agent_name);
            // 先判配置、再保留 core 的原文当证据：分类来自配置判定，不来自解析
            // core 的英文报错（那些文案会演进）。
            match provider::diagnose(&ws.config(), &deps.spaces.provider_layer_roots(&team_id)) {
                Some(failure) => RunError::Provider(failure, detail),
                None => RunError::Agent(detail),
            }
        })?;

    // ── 2. 加载或创建 Session ────────────────────────────────────────────
    let persister = SqliteSessionPersister::new(deps.pool.clone());
    let mut session: Box<Session> = match persister.load(&conv_id).await {
        Ok(Some((snapshot, _meta))) => {
            tracing::info!(
                conversation_id = %conv_id,
                turns = snapshot.committed_turns.len(),
                "Session restored from snapshot"
            );
            let created_at = snapshot
                .committed_turns
                .first()
                .and_then(|t| t.first())
                .map(|m| m.timestamp_ms / 1000)
                .unwrap_or_else(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0)
                });
            Box::new(Session::from_snapshot(
                conv_id.clone(),
                conv.title.clone(),
                created_at,
                snapshot,
            ))
        }
        Err(e) => {
            tracing::warn!(
                conversation_id = %conv_id,
                error = %e,
                "failed to load session snapshot; starting a new session (history lost)"
            );
            Box::new(Session::new(conv_id.clone(), conv.title.clone()))
        }
        Ok(None) => {
            tracing::info!(conversation_id = %conv_id, "Creating new session");
            Box::new(Session::new(conv_id.clone(), conv.title.clone()))
        }
    };

    // ── 2b. 崩溃恢复：冻结上次进程留下的在途轮 ────────────────────────────
    hydrate_inflight_turn(&persister, &mut session).await;

    // 「首轮」据水化**之后**的历史判定 —— 水化刚冻结的轮次同样是历史，
    // 否则新一轮消息会去覆盖一个已有内容的会话标题。
    let is_first_turn = session.committed_turns().is_empty();

    // ── 3. 登记本次运行的控制端 ──────────────────────────────────────────
    // 注册落在装配校验之后（理由见模块文档）；有在途轮就让路 `Busy`。
    let RunRegistration {
        mut control_rx,
        guard,
        feed,
        pulse,
    } = deps
        .chat_runs
        .try_register(&conv_id)
        .ok_or(RunError::Busy)?;

    // 受众在首帧快照里下发，晚于 `feed.start()` 就赶不上了。
    feed.mark_audience(audience.feed_audience());
    // 上限的有无也由受众定死，且必须在这里取：`audience` 随后被 move 进 sink。
    let capped = audience.cap_applies();
    let sink = match audience {
        RunAudience::Live => RunSink::Live(Arc::clone(&feed)),
        RunAudience::Headless => RunSink::Headless(Arc::clone(&feed)),
        RunAudience::Dispatch => RunSink::Dispatch(Arc::clone(&feed)),
    };
    // 订阅端在 spawn 之前取：此刻 feed 还没有任何帧、也必然未进入终态。放到
    // spawn 之后取，一轮极快的对话可能已经发完 `done`，这一轮的首帧就没了。
    let frames = feed.start();

    // ── 4. 装配 looper 配置 ──────────────────────────────────────────────
    // 观察 hook 与动态上下文在 spawn 之前装配：两者都要读 `ws` 的 work_dir 与
    // `team_id`，而这两者随后会被 move 进后台任务。压缩与收尾报告挂在这条聊天
    // 路径上，摘要模型取自本轮 agent 的 provider（跨空间不必配第二份模型）。
    let config = deps.env.chat_looper_config(
        ws_id,
        &team_id,
        ws.work_dir().root().to_path_buf(),
        Arc::clone(agent.provider()),
        // 请求级护栏从模型窗口里扣掉本轮输出预留，剩余才是消息体预算。
        agent.model_config().max_tokens,
        // 记忆写进本轮空间自己的库（打开空间时注入的那一份），不是团队的。
        ws.memory_manager().map(Arc::clone),
        // 压缩日志与边界观测按会话归档，指标才能只读本会话的时间线。
        &conv_id,
    );

    // 上限当场取值：`deps` 借自调用方，进不了 spawn 出的任务。
    let limits = deps.limits;
    let db_for_bg = deps.pool.clone();
    // sink 随任务进后台是安全的：它持的是 Hub 的弱引用，不延长任何寿命。
    let artifacts_for_bg = deps.artifacts;
    // 唤醒轮没有客户端，只能靠广播告诉前端「这个会话里多了一条消息」。
    let tasks_for_bg = Arc::clone(&deps.env.tasks);
    let ws_id_for_bg = ws_id.to_string();
    let conv_id_for_bg = conv_id.clone();
    let message_for_bg = message.clone();
    let message_content_for_bg = content;
    let team_id_for_bg = team_id;
    let ws_for_bg = ws.clone();

    // ── 5. 后台执行 AgentLooper ──────────────────────────────────────────
    tokio::spawn(async move {
        // 持有至任务结束：守卫 drop 才移除注册表条目（见 `chat::active`）。
        let _run_guard = guard;
        // 声明在 `_run_guard` 之后 ⇒ 先 drop：终态帧早于条目移除（订阅者据此把
        // 「拿不到在途轮」读成历史权威），晚于下面所有落库（I1：先落库，后收尾）。
        let _end_guard = TurnEndGuard {
            feed: Arc::clone(sink.feed()),
        };

        // 只有无客户端的一轮需要这条信号：HTTP 入口的前端已经在看帧流。
        let _wake_turn_signal = sink.audience().wants_wake_signal().then(|| WakeTurnSignal {
            tasks: tasks_for_bg,
            ws_id: ws_id_for_bg,
            conversation_id: conv_id_for_bg.clone(),
        });

        let persister: Arc<dyn SessionPersister> =
            Arc::new(SqliteSessionPersister::new(db_for_bg.clone()));

        let handle = AgentLooper::spawn(agent, session, config, persister.clone());

        if let Err(e) = handle.send_query_content(message_content_for_bg).await {
            // 查询没送进去：这一轮从未开始，但订阅者已经在等帧流，收尾要给出解释
            // （`_end_guard` 只兜 `done`）。
            sink.send(ChatSseEvent::Error {
                message: format!("Failed to send message: {e}"),
                cancelled: false,
                conversation_id: conv_id_for_bg.clone(),
            });
            return;
        }

        let _ = conversations::touch(&db_for_bg, &conv_id_for_bg).await;

        // 落库失败不影响这一轮，但必须留痕：唤醒轮里「台账记 delivered、消息却
        // 没进表」是没有任何 UI 症状的丢消息。
        if let Err(e) = messages::insert(
            &db_for_bg,
            &Uuid::new_v4().to_string(),
            &conv_id_for_bg,
            "user",
            &message_for_bg,
            None,
            None,
        )
        .await
        {
            tracing::warn!(
                conversation_id = %conv_id_for_bg,
                error = %e,
                "user message not persisted"
            );
        }

        let mut assistant_text = String::new();
        // 流式轮是否真的收到过增量：决定 TurnComplete 的兜底能否追加整段文本。
        let mut saw_text_delta = false;
        // 最近一轮的用量：轮末的结束帧只能用它（见 `remember_turn_usage`）。
        let mut last_usage = Usage::default();
        let mut sub_agent_registry: HashMap<String, Vec<SubAgentInfo>> = HashMap::new();
        // is_first_turn is captured from the outer scope — based on session
        // snapshot committed_turns, NOT reset per turn.
        let mut is_first_turn = is_first_turn;
        // 本轮 assistant 正文是否已经写过库。兜底落库靠它保持幂等：一次运行只投
        // 一条查询（steering 的续轮由另一次运行承担），故「本轮」= 本任务。
        let mut persisted_this_turn = false;
        // 终态帧（`done`）是否已经发出。没有就在收尾时补一条。
        let mut terminal_published = false;
        // 已经上浮进任务快照的声明条数：上限按任务累计，不是按事件。
        let mut declared_artifacts = 0usize;
        // 非正常退出的解释帧：不补的话订阅者只能把「没有 done 的断流」当成网络故障。
        let mut abnormal_exit: Option<ChatSseEvent> = None;

        let resolve_agent_id = |agent_name: &str| -> String {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(agents::find_id_by_name_and_team(
                    &db_for_bg,
                    agent_name,
                    &team_id_for_bg,
                ))
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_string())
        };

        // 轮级上限：起点是注册时刻，注意力只能把它往后推（见 [`headless_deadline`]）。
        // `sleep_until` 而不是 `sleep`：重算时给的是绝对时刻，不必再算一次间隔。
        let cap_deadline = tokio::time::sleep_until(headless_deadline(
            pulse.started(),
            pulse.last_attention(),
            limits,
        ));
        tokio::pin!(cap_deadline);
        // 已发过「超过上限」并投出取消：此后只等收尾，不再重复发帧。
        let mut capping = false;
        // 取消之后等收尾的上限；只在 `capping` 之后有意义，故初值不参与判定。
        let settle_deadline = tokio::time::sleep(limits.cap_settle);
        tokio::pin!(settle_deadline);
        // 是否处在暂停态。暂停无时限：上限在暂停期间整个关掉。
        let mut paused = false;
        let shutdown_deadline = tokio::time::sleep(SHUTDOWN_SETTLE);
        tokio::pin!(shutdown_deadline);
        let mut shutting_down = false;

        loop {
            // 多路复用：looper 事件 / 轮级上限（注意力与到点）/ 上限取消后的收尾 /
            // 停机兜底 / 控制命令。上限那三路只在有上限的轮上生效，暂停期间关掉
            // （暂停因此没有时限）。
            //
            // 没有「客户端断连」这一路 —— 连接只是出口之一，它的消失不是事件。
            tokio::select! {
                event = handle.recv_event() => {
                    match event {
                    Some(LooperEvent::TextDelta { delta }) => {
                        saw_text_delta = true;
                        assistant_text.push_str(&delta);
                        if let Some(sse_ev) =
                            map_looper_event(LooperEvent::TextDelta { delta }, &conv_id_for_bg)
                        {
                            sink.send(sse_ev);
                        }
                    }

                    // ── batch 模型输出 ───────────────────────────────────────
                    // 与 TextDelta 共用同一条落库累加器：帧流展示了、messages 表却是
                    // 空的，是比「不展示」更糟的不一致。
                    Some(LooperEvent::ModelOutput {
                        call_index,
                        origin,
                        output,
                    }) if origin == ResponseOrigin::Batch => {
                        assistant_text.push_str(&text_of_blocks(&output));
                        // 文本提取只借用，随后把同一份 `output` 原样交给映射层
                        // （不 clone、也不需要再解构一次事件）。
                        let event = LooperEvent::ModelOutput {
                            call_index,
                            origin,
                            output,
                        };
                        if let Some(sse_ev) = map_looper_event(event, &conv_id_for_bg) {
                            sink.send(sse_ev);
                        }
                    }

                    // ── 子 Agent 调用 ────────────────────────────────────────
                    Some(LooperEvent::ToolCallStart {
                        ref id,
                        ref name,
                        ref arguments,
                    }) if name == "delegate_sub_agent" || name == "run_parallel_sub_agents" => {
                        let infos = parse_sub_agent_infos(id, name, arguments, resolve_agent_id);

                        for info in &infos {
                            let task = if name == "delegate_sub_agent" {
                                serde_json::from_str::<serde_json::Value>(arguments)
                                    .ok()
                                    .and_then(|v| v["prompt"].as_str().map(|s| s.to_string()))
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };

                            sink.send(ChatSseEvent::AgentCallStart {
                                call_id: info.call_id.clone(),
                                agent_id: info.agent_id.clone(),
                                agent_name: info.agent_name.clone(),
                                task,
                                conversation_id: conv_id_for_bg.clone(),
                            });
                        }
                        sub_agent_registry.insert(id.clone(), infos);

                        if let Some(sse_ev) = map_looper_event(
                            LooperEvent::ToolCallStart {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: arguments.clone(),
                            },
                            &conv_id_for_bg,
                        ) {
                            sink.send(sse_ev);
                        }
                    }

                    // ── 子 Agent 调用结束 ────────────────────────────────────
                    Some(LooperEvent::ToolResult {
                        ref id,
                        ref name,
                        ref result,
                        ref artifacts,
                        ..
                    }) if name == "delegate_sub_agent" || name == "run_parallel_sub_agents" => {
                        if let Some(infos) = sub_agent_registry.remove(id.as_str()) {
                            for info in infos {
                                let sub_result = extract_sub_agent_result(result, &info, name);
                                sink.send(ChatSseEvent::AgentCallEnd {
                                    call_id: info.call_id,
                                    agent_id: info.agent_id,
                                    agent_name: info.agent_name,
                                    result: sub_result,
                                    conversation_id: conv_id_for_bg.clone(),
                                });
                            }
                        }

                        // 子 agent 的最终正文若带声明行，父层构造结果时已剥离并挂在
                        // 本事件上；`AgentCallEnd` 只带文本，不能吞掉 —— 必须同样落库。
                        let sse_ev = crate::artifact::build_tool_result_event(
                            &db_for_bg,
                            crate::artifact::work_dir(&ws_for_bg),
                            &conv_id_for_bg,
                            LOCAL_USER_ID,
                            id.clone(),
                            name.clone(),
                            String::new(),
                            Vec::new(),
                            artifacts,
                        )
                        .await;
                        sink.send(sse_ev);
                    }

                    Some(event @ LooperEvent::TurnComplete { .. }) => {
                        remember_turn_usage(&mut last_usage, &event);
                        if let LooperEvent::TurnComplete { outcome, .. } = &event {
                            backfill_assistant_text(
                                &mut assistant_text,
                                saw_text_delta,
                                outcome.text(),
                            );
                            // 终态趁类型化原因还在手上落进 feed：这条事件一旦被压成
                            // 英文文案的 `Error` 帧，成因就再也取不回来了。
                            sink.feed()
                                .record_outcome(feed_outcome(outcome, capping, shutting_down));
                        }
                        if !assistant_text.is_empty() {
                            // 与 user 行同理：落库失败只留痕，不影响这一轮。
                            match messages::insert(
                                &db_for_bg,
                                &Uuid::new_v4().to_string(),
                                &conv_id_for_bg,
                                "assistant",
                                &assistant_text,
                                None,
                                None,
                            )
                            .await
                            {
                                Ok(()) => persisted_this_turn = true,
                                Err(e) => tracing::warn!(
                                    conversation_id = %conv_id_for_bg,
                                    error = %e,
                                    "assistant message not persisted"
                                ),
                            }

                            // 仅首轮对话时根据用户第一条消息自动生成标题；没有用户的
                            // 轮（唤醒 / 派发）改了标题只会在列表里留一条没人认得的
                            // 记录。
                            if is_first_turn && sink.audience().auto_title() {
                                let short: String = message_for_bg.chars().take(50).collect();
                                let new_title = if short.len() >= message_for_bg.len() {
                                    short
                                } else {
                                    format!("{short}...")
                                };
                                if new_title.len() > 3 {
                                    let _ = conversations::update_title(
                                        &db_for_bg,
                                        &conv_id_for_bg,
                                        &new_title,
                                    )
                                    .await;
                                }
                                is_first_turn = false;
                            }
                        }
                        assistant_text.clear();
                        saw_text_delta = false;

                        if let Some(sse_ev) = map_looper_event(event, &conv_id_for_bg) {
                            // 上限已经用一条说明帧解释过原因；取消收尾再补一条
                            // 普通的「已取消」只会让用户看到两个互相矛盾的说法。
                            if !(capping && matches!(sse_ev, ChatSseEvent::Error { .. })) {
                                sink.send(sse_ev);
                            }
                        }
                    }

                    // ── 截断重试 ─────────────────────────────────────────────
                    // 就地剥离被作废那次的正文 —— 它不属于最终答案，不该进
                    // `messages` 表。前端侧不删自己已收到的增量，只把这条事件当
                    // 通知看：落库内容对齐最终答案、帧流内容对齐用户一路看到的
                    // 东西，两者在这里分道。
                    Some(event @ LooperEvent::TruncationRetry { .. }) => {
                        if let LooperEvent::TruncationRetry { discarded_text, .. } = &event {
                            strip_suffix(&mut assistant_text, discarded_text);
                        }
                        if let Some(sse_ev) = map_looper_event(event, &conv_id_for_bg) {
                            sink.send(sse_ev);
                        }
                    }

                    Some(LooperEvent::Shutdown { total_usage, .. }) => {
                        // looper 自己收摊，而这一轮没有走到终态事件：按「被停机打断」记。
                        // 已有终态（`TurnComplete` 先到）时先到者胜，这一条不生效。
                        sink.feed().record_outcome(FeedOutcome::Cancelled {
                            cause: CancelCause::Shutdown,
                        });
                        sink.send(ChatSseEvent::Done {
                            usage: UsageData::from(total_usage),
                            conversation_id: conv_id_for_bg.clone(),
                        });
                        terminal_published = true;
                        break;
                    }

                    // ── 工具声明的产物 ────────────────────────────────────────
                    // 必须先落库再发事件：事件里的 id 是前端访问内容/下载端点的
                    // 唯一凭据，不能等到前端自己上报。带产物的 ToolResult 因此
                    // 不进 `map_looper_event`（那是纯函数，拿不到 DB）。
                    Some(LooperEvent::ToolResult {
                        ref id,
                        ref name,
                        ref result,
                        ref images,
                        ref artifacts,
                    }) if !artifacts.is_empty() => {
                        let sse_ev = crate::artifact::build_tool_result_event(
                            &db_for_bg,
                            crate::artifact::work_dir(&ws_for_bg),
                            &conv_id_for_bg,
                            LOCAL_USER_ID,
                            id.clone(),
                            name.clone(),
                            result.clone(),
                            images.clone(),
                            artifacts,
                        )
                        .await;
                        sink.send(sse_ev);

                        // 声明还有第二个出口：派发轮有任务，台账与 inspect 读的是任务
                        // 快照而不是 `artifacts` 表。上限与写失败口径与 core 的
                        // `AgentMachine` 一致 —— 上限按任务累计，丢一条不改变本轮收敛。
                        if let Some(task_sink) = &artifacts_for_bg {
                            for decl in artifacts {
                                if declared_artifacts >= MAX_ARTIFACTS_PER_TASK {
                                    tracing::warn!(
                                        conversation_id = %conv_id_for_bg,
                                        "artifact declarations beyond the per-task cap are dropped"
                                    );
                                    break;
                                }
                                let Some(artifact) = artifact_from_decl(decl) else {
                                    continue;
                                };
                                if let Err(err) = task_sink.artifact(artifact).await {
                                    tracing::warn!(
                                        conversation_id = %conv_id_for_bg,
                                        path = %decl.path,
                                        error = %err,
                                        "artifact declaration dropped; the hub refused it"
                                    );
                                }
                                declared_artifacts += 1;
                            }
                        }
                    }

                    // 一轮结束在 Idle：一轮一条流，注册条目随任务 drop，于是「忙」
                    // 等于「这一轮真的在跑」，而不是「连接还开着」。
                    // `set()` 对同态迁移是 no-op，收到 Idle 即意味着这一轮真的停了。
                    //
                    // 终态帧一律发：状态迁移承载「迁出暂停态」，少了它一轮结束后
                    // 订阅者会停在「暂停中」。顺序固定 —— 先状态、后结束帧。
                    // 没有订阅者时是两次内存写，代价远小于「这一轮永远不结束」。
                    Some(event @ LooperEvent::StateChange {
                        to: LooperState::Idle,
                        ..
                    }) => {
                        for sse_ev in turn_end_events(event, last_usage.clone(), &conv_id_for_bg)
                        {
                            sink.send(sse_ev);
                        }
                        terminal_published = true;
                        break;
                    }

                    // 暂停态以 looper 的状态迁移为准：控制命令只表示意图，落地点在
                    // 边界检查点。
                    Some(event @ LooperEvent::StateChange { to, .. }) => {
                        if to.is_paused() {
                            paused = true;
                        } else if paused {
                            // 恢复：上限在暂停期间到过点，此刻的 sleep 已经就绪 —— 不重算
                            // 就会在恢复的同一瞬间把这一轮收掉。Resume 已经 touch 过，
                            // 宽限因此从那次注意力起算。
                            paused = false;
                            cap_deadline.as_mut().reset(headless_deadline(
                                pulse.started(),
                                pulse.last_attention(),
                                limits,
                            ));
                        }
                        if let Some(sse_ev) = map_looper_event(event, &conv_id_for_bg) {
                            sink.send(sse_ev);
                        }
                    }

                    Some(event) => {
                        if let Some(sse_ev) = map_looper_event(event, &conv_id_for_bg) {
                            sink.send(sse_ev);
                        }
                    }

                    None => {
                        // `Shutdown` 是必达事件，走到这里说明 looper 没走正常收尾就没了。
                        tracing::warn!(
                            conversation_id = %conv_id_for_bg,
                            "looper event stream ended without a shutdown event"
                        );
                        abnormal_exit = Some(ChatSseEvent::Error {
                            message: "本轮意外结束".to_string(),
                            cancelled: false,
                            conversation_id: conv_id_for_bg.clone(),
                        });
                        break;
                    }
                    }
                }

                // 有人接手了这一轮：上限往后推，事件流本身不受影响。
                _ = pulse.touched(), if capped && !paused && !capping => {
                    cap_deadline.as_mut().reset(headless_deadline(
                        pulse.started(),
                        pulse.last_attention(),
                        limits,
                    ));
                    continue;
                }

                // 上限到点：走正常取消，不是 abort —— 冻结与落盘都在 looper 侧，
                // 这一轮的正文因此照旧进历史。`!capping` 必须留着：到点之后这个
                // sleep 已经就绪，再被选中就是热循环里反复发同一帧。
                _ = &mut cap_deadline, if capped && !paused && !capping => {
                    tracing::warn!(
                        conversation_id = %conv_id_for_bg,
                        // 注意力会把到点时刻往后推，故报「到点时刻距起点多远」而不是
                        // 配置里的那个数：后者在有人接手过之后与事实不符。
                        limit_secs = cap_deadline
                            .deadline()
                            .saturating_duration_since(pulse.started())
                            .as_secs(),
                        "the run reached its run limit; cancelling the turn"
                    );
                    interrupt(
                        &sink,
                        cap_exceeded_message(sink.audience(), limits),
                        CancelCause::Cap,
                    );
                    if let Err(e) = handle.cancel().await {
                        tracing::warn!(
                            conversation_id = %conv_id_for_bg,
                            error = %e,
                            "Failed to deliver the run cap cancel"
                        );
                    }
                    capping = true;
                    settle_deadline.as_mut().reset(Instant::now() + limits.cap_settle);
                }

                // 取消之后 looper 仍要走完收尾（冻结 + 落盘）：超过这一段就放弃这一轮，
                // 注册条目不能为了等一条快照永久占住这个会话。
                _ = &mut settle_deadline, if capping => {
                    tracing::warn!(
                        conversation_id = %conv_id_for_bg,
                        settle_secs = limits.cap_settle.as_secs(),
                        "looper did not settle after the run cap cancel; ending the turn"
                    );
                    break;
                }

                _ = &mut shutdown_deadline, if shutting_down => {
                    tracing::warn!(
                        conversation_id = %conv_id_for_bg,
                        settle_secs = SHUTDOWN_SETTLE.as_secs(),
                        "looper did not settle after the shutdown cancel; ending the turn"
                    );
                    break;
                }

                // 暂停 / 恢复 / 取消：来自 `POST .../pause|resume|cancel`。
                cmd = control_rx.recv() => {
                    match cmd {
                        // 无客户端的运行没有人能发 Resume：真去 pause 会把 looper 与守卫
                        // 一起钉在暂停态，该会话的唤醒队列从此永久让路。派发来的轮不属于
                        // 这一类 —— 有客户端能 Resume。
                        Some(ChatControl::Pause) if sink.audience().ignores_pause() => {
                            tracing::warn!(
                                conversation_id = %conv_id_for_bg,
                                "headless run ignores pause; no client can resume it"
                            );
                        }
                        Some(ChatControl::Pause) => {
                            if let Err(e) = handle.pause().await {
                                tracing::warn!(
                                    conversation_id = %conv_id_for_bg,
                                    error = %e,
                                    "Failed to deliver pause"
                                );
                            }
                        }
                        Some(ChatControl::Resume) if sink.audience().ignores_pause() => {
                            tracing::warn!(
                                conversation_id = %conv_id_for_bg,
                                "headless run has nothing to resume"
                            );
                        }
                        Some(ChatControl::Resume) => {
                            // 暂停期间上限关掉了；恢复本身是一次注意力，宽限从这一刻续。
                            pulse.touch();
                            if let Err(e) = handle.resume().await {
                                tracing::warn!(
                                    conversation_id = %conv_id_for_bg,
                                    error = %e,
                                    "Failed to deliver resume"
                                );
                            }
                        }
                        Some(ChatControl::Query(content)) => {
                            // 用户行由本任务写：原消息行已在进入本循环前写完，故这里写出
                            // 的行必然排在它之后。交给 handler 写会与那次插入竞争（同一
                            // 秒内按 rowid 排，历史顺序会反过来）。
                            let text = content.text_view_plain();
                            if let Err(e) = messages::insert(
                                &db_for_bg,
                                &Uuid::new_v4().to_string(),
                                &conv_id_for_bg,
                                "user",
                                &text,
                                None,
                                None,
                            )
                            .await
                            {
                                tracing::warn!(
                                    conversation_id = %conv_id_for_bg,
                                    error = %e,
                                    "steered user message not persisted"
                                );
                            }

                            // 注入只是把用户输入排进这一轮的 pending：与 pause 不同，
                            // 它不会把队列钉死，故 headless 轮不需要特判。送不进去说明
                            // looper 已经退出，订阅者很快会收到 `done`，不必额外收尾。
                            if let Err(e) = handle.send_query_content(content).await {
                                tracing::warn!(
                                    conversation_id = %conv_id_for_bg,
                                    error = %e,
                                    "Failed to deliver steering input"
                                );
                            }
                        }
                        Some(ChatControl::Cancel) => {
                            // 取消是会话级命令：先让快照进入 cancelling（此刻及之后
                            // 的订阅者据此渲染「正在停止」），收尾在 looper 的步进
                            // 边界，可能晚于 HTTP 响应。
                            sink.feed().mark_cancelling();
                            if let Err(e) = handle.cancel().await {
                                tracing::warn!(
                                    conversation_id = %conv_id_for_bg,
                                    error = %e,
                                    "Failed to deliver cancel"
                                );
                            }
                        }
                        Some(ChatControl::Shutdown) => {
                            // 先告知断开的原因，再走 core 的取消收尾：冻结与落盘都在
                            // looper 侧，本任务消费事件到 Idle，落盘因此早于进程退出。
                            interrupt(
                                &sink,
                                "服务重启，本轮已中止".to_string(),
                                CancelCause::Shutdown,
                            );
                            if let Err(e) = handle.cancel().await {
                                tracing::warn!(
                                    conversation_id = %conv_id_for_bg,
                                    error = %e,
                                    "Failed to deliver the shutdown cancel"
                                );
                            }
                            shutting_down = true;
                            shutdown_deadline
                                .as_mut()
                                .reset(Instant::now() + SHUTDOWN_SETTLE);
                        }
                        None => {
                            // 控制发送端关闭（条目被摘除/顶替）：没有继续的理由。
                            tracing::warn!(
                                conversation_id = %conv_id_for_bg,
                                "control channel closed; ending the turn"
                            );
                            abnormal_exit = Some(ChatSseEvent::Error {
                                message: "本轮的控制端已关闭，服务端已收尾".to_string(),
                                cancelled: false,
                                conversation_id: conv_id_for_bg.clone(),
                            });
                            break;
                        }
                    }
                }
            }
        }

        // ── 收尾（所有退出路径共用）────────────────────────────────────────
        // 兜底落库：中途退出（空闲超时、控制端关闭、looper 意外结束）
        // 走不到 `TurnComplete` 分支，这一轮已产出的正文只活在内存里。这是「不丢」
        // 的下限，与轮末的正常写入不重复：单任务串行 + `persisted_this_turn`。
        // 顺序即 I1：落库严格早于终态帧（`_end_guard` 补的 `done` 同样在后面）。
        if !persisted_this_turn
            && !assistant_text.is_empty()
            && let Err(e) = messages::insert(
                &db_for_bg,
                &Uuid::new_v4().to_string(),
                &conv_id_for_bg,
                "assistant",
                &assistant_text,
                None,
                None,
            )
            .await
        {
            tracing::warn!(
                conversation_id = %conv_id_for_bg,
                error = %e,
                "salvage insert of the partial assistant text failed"
            );
        }

        if let Some(err) = abnormal_exit {
            sink.send(err);
        }
        if !terminal_published {
            sink.send(ChatSseEvent::Done {
                usage: last_usage.into(),
                conversation_id: conv_id_for_bg.clone(),
            });
        }

        drop(handle);

        // 放在 `drop(handle)` 之后：成因改的是 looper 收尾时落盘的那份快照，早一步
        // 读到的还是没有中断标记的旧快照。改写失败只留痕 —— 历史里那句
        // `cancelled by user` 会让用户以为是自己停的，但这一轮该落的正文已经在库里。
        if capping
            && let Err(e) = relabel_last_interrupted_turn(
                &db_for_bg,
                &conv_id_for_bg,
                sink.audience().cap_cancel_reason(),
            )
            .await
        {
            tracing::warn!(
                conversation_id = %conv_id_for_bg,
                error = %e,
                "cannot rewrite the interrupted turn reason of a capped run"
            );
        }
    });

    Ok(frames)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// 唤醒轮上限写进历史的那一句（与端到端用例断言的值同字面量）。
    const CAP_REASON: &str = "wake turn run limit";

    #[test]
    fn backfills_when_no_delta_was_seen() {
        let mut acc = String::new();
        backfill_assistant_text(&mut acc, false, Some("answer"));
        assert_eq!(acc, "answer");
    }

    #[test]
    fn appends_final_text_when_earlier_batch_calls_landed() {
        let mut acc = "first".to_string();
        backfill_assistant_text(&mut acc, false, Some("answer"));
        assert_eq!(acc, "firstanswer");
    }

    #[test]
    fn does_not_duplicate_when_final_text_is_already_the_suffix() {
        let mut acc = "firstanswer".to_string();
        backfill_assistant_text(&mut acc, false, Some("answer"));
        assert_eq!(acc, "firstanswer");
    }

    #[test]
    fn leaves_streamed_text_untouched() {
        // 流式轮已逐块累加；掉一块时补整段会让已到达的片段重复。
        let mut acc = " world".to_string();
        backfill_assistant_text(&mut acc, true, Some("hello world"));
        assert_eq!(acc, " world");
    }

    #[test]
    fn failed_turns_have_no_final_text() {
        let mut acc = String::new();
        backfill_assistant_text(&mut acc, false, None);
        assert!(acc.is_empty());
    }

    /// 一轮收尾非 headless 时必须紧跟一条 `done`，用量取自本轮 `TurnComplete`。
    ///
    /// 端到端跑不了：事件循环体在 `spawn_run` 的 `tokio::spawn` 里，装配它要真实
    /// DB、已打开的空间与带 provider 的 Agent（会真的调模型），crate 内单测构造
    /// 不出来。断言因此落在收尾序列与用量记忆这两段真实生产代码上。
    ///
    /// 变异方法：结束帧漏发 → 序列只剩 `looper_state`；用量取 `Usage::default()`
    /// 而非 `TurnComplete` 的值 → 用量断言变红。
    #[test]
    fn idle_exit_emits_done_carrying_the_turn_usage() {
        let turn_usage = Usage {
            input_tokens: 120,
            output_tokens: 34,
            total_tokens: 154,
        };
        let mut last_usage = Usage::default();
        remember_turn_usage(
            &mut last_usage,
            &LooperEvent::TurnComplete {
                turn_index: 2,
                outcome: TurnOutcome::Success {
                    text: "好了".to_string(),
                },
                usage: turn_usage.clone(),
            },
        );
        assert_eq!(last_usage, turn_usage, "TurnComplete 的用量必须被记住");

        let events = turn_end_events(
            LooperEvent::StateChange {
                from: LooperState::PausedDuringTools,
                to: LooperState::Idle,
            },
            last_usage,
            "conv-1",
        );

        assert!(
            matches!(
                events.first(),
                Some(ChatSseEvent::LooperState {
                    paused: false,
                    conversation_id,
                }) if conversation_id == "conv-1"
            ),
            "迁出暂停态的状态事件在前，实际 {events:?}"
        );
        let Some(ChatSseEvent::Done {
            usage,
            conversation_id,
        }) = events.get(1)
        else {
            panic!("`done` 必须紧跟状态事件，且是最后一条，实际 {events:?}");
        };
        assert_eq!(events.len(), 2, "收尾只有这两条，实际 {events:?}");
        assert_eq!(usage.input_tokens, turn_usage.input_tokens);
        assert_eq!(usage.output_tokens, turn_usage.output_tokens);
        assert_eq!(conversation_id, "conv-1");
    }

    /// 未跨暂停态的 Idle 没有状态事件可发，但 `done` 照发 —— 否则最常见的
    /// 「一轮跑完正常退出」反而收不到结束帧。
    #[test]
    fn idle_exit_without_pause_transition_still_emits_done() {
        let events = turn_end_events(
            LooperEvent::StateChange {
                from: LooperState::PreparingRequest,
                to: LooperState::Idle,
            },
            Usage::default(),
            "conv-1",
        );
        assert!(
            matches!(events.as_slice(), [ChatSseEvent::Done { .. }]),
            "实际 {events:?}"
        );
    }

    /// 上限的到点时刻：注意力只能把它往后推（四格逐行）。
    ///
    /// 变异方法：把 `base.max(at + limits.headless_grace)` 改成 `min`（或去掉
    /// `base` 项）→ 第 2、4 行同时变红：一次早于 base 的注意力会把上限提前，晚于
    /// base 的注意力反而被 base 截断。
    #[test]
    fn the_headless_cap_moves_later_only_with_attention() {
        let t0 = Instant::now();
        let minutes = |n: u64| Duration::from_secs(n * 60);
        let at = |n: u64| Some(t0 + minutes(n));
        let limits = RunLimits::default();

        // 无注意力：无人可救的轮兜底。
        assert_eq!(headless_deadline(t0, None, limits), t0 + minutes(120));
        // 10 分钟：早于 base，不缩短。
        assert_eq!(headless_deadline(t0, at(10), limits), t0 + minutes(120));
        // 95 分钟：宽限期从注意力起算。
        assert_eq!(headless_deadline(t0, at(95), limits), t0 + minutes(125));
        // 130 分钟：每次都续 30 分钟。
        assert_eq!(headless_deadline(t0, at(130), limits), t0 + minutes(160));
    }

    /// 到点时刻只认传进来的 `RunLimits`：注入的值不生效，端到端用例就只能等生产
    /// 上限，等于没测。
    ///
    /// 变异方法：`headless_deadline` 内部改回读常量 → 这里的两行全错。
    #[test]
    fn the_headless_deadline_reads_the_injected_limits() {
        let t0 = Instant::now();
        let limits = RunLimits {
            headless_run: Duration::from_millis(100),
            headless_grace: Duration::from_millis(50),
            cap_settle: Duration::from_secs(2),
        };

        assert_eq!(
            headless_deadline(t0, None, limits),
            t0 + Duration::from_millis(150)
        );
        assert_eq!(
            headless_deadline(t0, Some(t0 + Duration::from_millis(400)), limits),
            t0 + Duration::from_millis(450),
            "宽限期同样来自注入值"
        );
    }

    /// 上限必须长于投递认领的存活上限：短于它，一条正常的长轮会被认领方判死重投，
    /// 同一个任务被跑两遍。
    ///
    /// 变异方法：把 `RunLimits::default()` 的运行上限调到分钟以下 → 断言变红。
    #[test]
    fn the_headless_cap_outlives_the_claim_timeout() {
        let limits = RunLimits::default();
        assert!(
            limits.headless_run + limits.headless_grace > crate::wake::DELIVERING_TIMEOUT,
            "运行上限 {:?} 必须长于认领超时 {:?}",
            limits.headless_run + limits.headless_grace,
            crate::wake::DELIVERING_TIMEOUT
        );
    }

    /// `Live` 轮没有轮级上限：它只由用户 cancel 与停机收。
    ///
    /// 变异方法：`cap_applies` 改成恒 `true` → 用户手打的一轮也会在上限到点时被掐断，
    /// 第一条断言变红。
    #[test]
    fn the_cap_applies_to_unwatched_audiences() {
        assert!(!RunAudience::Live.cap_applies(), "用户在看的一轮不设上限");
        assert!(
            RunAudience::Headless.cap_applies(),
            "无人可救的唤醒轮必须有上限"
        );
        assert!(
            RunAudience::Dispatch.cap_applies(),
            "派发方等不到一个不会现身的用户来停它，同样要有上限"
        );
    }

    /// 受众五谓词的取值表。
    ///
    /// 前两行是既有两个受众的逐条回归：Live 无上限、无唤醒信号、接受暂停、要标题；
    /// Headless 有上限、要唤醒信号、忽略暂停、不改标题。第三行是新受众 —— 它必须与
    /// 前两者都不同，否则「派发进会话」只是换个名字。
    ///
    /// 变异方法：`ignores_pause` 写成 `Headless | Dispatch` → Dispatch 那行的暂停断言
    /// 变红（派发来的轮会被钉死在暂停态）；`auto_title` 写成恒 `true` → 后两行的标题
    /// 断言变红；`wants_wake_signal` 漏掉 Dispatch → 第三行的唤醒断言变红。
    #[test]
    fn the_audience_table_pins_both_existing_audiences_and_the_new_one() {
        // (受众, 有轮级上限, 要唤醒信号, 忽略 pause/resume, 自动标题)
        let table = [
            (RunAudience::Live, false, false, false, true),
            (RunAudience::Headless, true, true, true, false),
            (RunAudience::Dispatch, true, true, false, false),
        ];

        for (audience, capped, wakes, ignores_pause, titles) in table {
            assert_eq!(audience.cap_applies(), capped, "{audience:?}: 轮级上限");
            assert_eq!(
                audience.wants_wake_signal(),
                wakes,
                "{audience:?}: 唤醒信号"
            );
            assert_eq!(
                audience.ignores_pause(),
                ignores_pause,
                "{audience:?}: pause / resume 是否被忽略"
            );
            assert_eq!(audience.auto_title(), titles, "{audience:?}: 首轮标题");
        }
    }

    /// 上限成因文案按受众取：Headless 保持历史里的那一句逐字节不变，Dispatch 另起
    /// 一句 —— 两者在历史里必须分得开。
    ///
    /// 变异方法：让 `cap_cancel_reason` 恒返回唤醒那句 → Dispatch 断言变红。
    #[test]
    fn the_cap_cause_is_written_per_audience() {
        assert_eq!(RunAudience::Headless.cap_cancel_reason(), CAP_REASON);
        assert_eq!(
            RunAudience::Dispatch.cap_cancel_reason(),
            "dispatch turn run limit"
        );
    }

    /// 上限到点的帧文案：按受众取主语，按上限报时长。
    ///
    /// 第一条是逐字节回归：用户在历史里读到的那句不能因为内部换了成因标识而改写。
    ///
    /// 变异方法：时长只输出分钟 → 第一条变红（会变成「120 分钟」）；主语写成固定
    /// 「唤醒轮」→ 派发轮那条变红。
    #[test]
    fn the_cap_frame_reports_the_audience_and_the_actual_cap() {
        let limits = RunLimits::default();
        assert_eq!(
            cap_exceeded_message(RunAudience::Headless, limits),
            "唤醒轮超过 2 小时上限，服务端已中止",
            "默认上限下的唤醒轮文案必须与用户读到的那句逐字节一致"
        );
        assert_eq!(
            cap_exceeded_message(RunAudience::Dispatch, limits),
            "派发轮超过 2 小时上限，服务端已中止",
            "派发进会话的一轮不是唤醒轮"
        );

        // 非整小时的上限说分钟：注入毫秒级/分钟级上限的只有用例与运维改动。
        let injected = RunLimits {
            headless_run: Duration::from_secs(90 * 60),
            headless_grace: Duration::ZERO,
            cap_settle: Duration::from_secs(2),
        };
        assert_eq!(
            cap_exceeded_message(RunAudience::Headless, injected),
            "唤醒轮超过 90 分钟上限，服务端已中止"
        );
    }

    /// 时长的人读形态：整小时说小时，其余说分钟。
    ///
    /// 变异方法：只输出分钟 → 前两条变红；只输出小时（截断）→ 后两条变红。
    #[test]
    fn durations_read_as_hours_only_when_they_are_whole_hours() {
        let minutes = |n: u64| Duration::from_secs(n * 60);
        assert_eq!(duration_text(minutes(120)), "2 小时");
        assert_eq!(duration_text(minutes(60)), "1 小时");
        assert_eq!(duration_text(minutes(90)), "90 分钟");
        assert_eq!(duration_text(minutes(59)), "59 分钟");
    }

    /// 打断这一轮时成因必须与说明帧一起落地。
    ///
    /// 取消之后 looper 若一直不收敛，事件循环会在收尾预算到点时直接 `break`，
    /// 此后不会再有终态事件 —— 只有收尾守卫补的 `done`。成因靠在投取消的同一处
    /// 记下，否则「上限到点」与「停机」都会退化成执行体异常。
    ///
    /// 变异方法：去掉 `interrupt` 里的 `record_outcome` → 两条断言都变成
    /// `Failed{Other("looper closed without terminal event")}`。
    #[tokio::test]
    async fn an_interruption_keeps_its_cause_when_the_looper_never_settles() {
        let caps = Arc::new(TurnFeed::new("conv-cap".to_string()));
        let sink = RunSink::Headless(Arc::clone(&caps));
        interrupt(
            &sink,
            cap_exceeded_message(RunAudience::Headless, RunLimits::default()),
            CancelCause::Cap,
        );
        // 收尾预算到点：循环 break，只剩收尾守卫跑过 `finish()`。
        drop(TurnEndGuard {
            feed: Arc::clone(&caps),
        });

        tokio::time::timeout(Duration::from_millis(500), caps.finished())
            .await
            .expect("收尾守卫必须置位终态");
        assert!(
            matches!(
                caps.outcome(),
                Some(FeedOutcome::Cancelled {
                    cause: CancelCause::Cap
                })
            ),
            "上限到点不得退化成执行体异常，实际 {:?}",
            caps.outcome()
        );

        let shutdown = Arc::new(TurnFeed::new("conv-shutdown".to_string()));
        let sink = RunSink::Live(Arc::clone(&shutdown));
        interrupt(
            &sink,
            "服务重启，本轮已中止".to_string(),
            CancelCause::Shutdown,
        );
        drop(TurnEndGuard {
            feed: Arc::clone(&shutdown),
        });
        assert!(
            matches!(
                shutdown.outcome(),
                Some(FeedOutcome::Cancelled {
                    cause: CancelCause::Shutdown
                })
            ),
            "停机中断同样不得退化成执行体异常，实际 {:?}",
            shutdown.outcome()
        );
    }

    /// 终态映射（取消的成因只能在这一侧分开）：四种终态各一条，失败原因原样带类型。
    ///
    /// 变异方法：把 `Failed{reason}` 改成从文案反解 → `RateLimited` 那条变红；
    /// 让 `capping` 不再优先 → Cap 那条落成 `Canceled` 而不是超时。
    #[test]
    fn every_terminal_state_lands_in_the_feed_as_a_typed_outcome() {
        assert_same_outcome(
            &feed_outcome(
                &TurnOutcome::Success {
                    text: "答".to_string(),
                },
                false,
                false,
            ),
            &FeedOutcome::Completed {
                text: "答".to_string(),
            },
        );

        let cancelled = TurnOutcome::Failed {
            reason: TurnFailureReason::Cancelled,
            partial_text: String::new(),
        };
        assert_same_outcome(
            &feed_outcome(&cancelled, false, false),
            &FeedOutcome::Cancelled {
                cause: CancelCause::User,
            },
        );
        assert_same_outcome(
            &feed_outcome(&cancelled, true, false),
            &FeedOutcome::Cancelled {
                cause: CancelCause::Cap,
            },
        );
        assert_same_outcome(
            &feed_outcome(&cancelled, false, true),
            &FeedOutcome::Cancelled {
                cause: CancelCause::Shutdown,
            },
        );
        // 上限先到点、随后又赶上停机：这一轮的性质是「超时」，不再改写。
        assert_same_outcome(
            &feed_outcome(&cancelled, true, true),
            &FeedOutcome::Cancelled {
                cause: CancelCause::Cap,
            },
        );

        let rate_limited = TurnFailureReason::RateLimited {
            attempts: 3,
            message: "429 Too Many Requests".to_string(),
        };
        assert_same_outcome(
            &feed_outcome(
                &TurnOutcome::Failed {
                    reason: rate_limited.clone(),
                    partial_text: String::new(),
                },
                false,
                false,
            ),
            &FeedOutcome::Failed {
                reason: rate_limited,
            },
        );
    }

    /// `FeedOutcome` 没有 `PartialEq`（生产侧只对它做 match），用例里逐变体比。
    fn assert_same_outcome(got: &FeedOutcome, expected: &FeedOutcome) {
        match (got, expected) {
            (FeedOutcome::Completed { text: got }, FeedOutcome::Completed { text: want }) => {
                assert_eq!(got, want)
            }
            (FeedOutcome::Cancelled { cause: got }, FeedOutcome::Cancelled { cause: want }) => {
                assert_eq!(got, want, "取消成因必须原样带到读者")
            }
            (FeedOutcome::Failed { reason: got }, FeedOutcome::Failed { reason: want }) => {
                assert_eq!(got, want, "失败原因必须原样带到读者")
            }
            _ => panic!("终态变体不一致: got={got:?} expected={expected:?}"),
        }
    }

    /// panic 展开也只能经收尾守卫收敛：`finish()` 是唯一置位点，读者与终态结果都在
    /// 它之后才可见。
    ///
    /// 变异方法：把守卫从任务里挪走（或让 `finish()` 不补缺失的终态）→ 超时或
    /// `outcome` 断言变红。
    #[tokio::test]
    async fn a_panicking_turn_still_settles_the_feed() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe({
            let feed = Arc::clone(&feed);
            move || {
                let _end_guard = TurnEndGuard {
                    feed: Arc::clone(&feed),
                };
                panic!("looper exploded");
            }
        }))
        .is_err();
        assert!(unwound, "用例得真的展开一次");

        tokio::time::timeout(Duration::from_millis(500), feed.finished())
            .await
            .expect("展开路径也必须置位终态");
        assert!(
            matches!(
                feed.outcome(),
                Some(FeedOutcome::Failed {
                    reason: TurnFailureReason::Other(_)
                })
            ),
            "没有终态事件的一轮只能落成 looper_closed"
        );
    }

    /// 受众与 wire 值一一对应：两套枚举各守一层，转换点写错就会让前端把派发轮当成
    /// 用户轮（多一个按不动的暂停按钮）或当成唤醒轮。
    ///
    /// 变异方法：`feed_audience` 的 Dispatch 分支写错 → 断言变红。
    #[test]
    fn every_audience_maps_to_its_wire_value() {
        assert_eq!(
            serde_json::to_value(RunAudience::Live.feed_audience()).unwrap(),
            "live"
        );
        assert_eq!(
            serde_json::to_value(RunAudience::Headless.feed_audience()).unwrap(),
            "headless"
        );
        assert_eq!(
            serde_json::to_value(RunAudience::Dispatch.feed_audience()).unwrap(),
            "dispatch"
        );
    }

    /// 注意力只延长、永不缩短：任意一串注意力时刻给出单调不减的到点序列。
    ///
    /// 变异方法：同 [`the_headless_cap_moves_later_only_with_attention`]。
    #[test]
    fn extra_attention_never_pulls_the_deadline_earlier() {
        let t0 = Instant::now();
        let attentions: [Option<u64>; 5] = [None, Some(10), Some(30), Some(95), Some(130)];
        let limits = RunLimits::default();
        let deadlines: Vec<Instant> = attentions
            .into_iter()
            .map(|at| {
                headless_deadline(
                    t0,
                    at.map(|minutes| t0 + Duration::from_secs(minutes * 60)),
                    limits,
                )
            })
            .collect();

        for pair in deadlines.windows(2) {
            assert!(pair[0] <= pair[1], "注意力只能把上限往后推，实际 {pair:?}");
        }
        assert!(
            deadlines[0] < *deadlines.last().expect("至少一项"),
            "晚来的注意力必须真的推后上限，否则这条用例什么都没测到"
        );
    }

    /// 出口是 feed：没人订阅时 `send` 照旧分配序号并进快照。
    ///
    /// 变异方法：把 `send` 改回「发送失败即 false / 断流」→ 这里拿不到序号，
    /// 且集成用例 V1 的轮会随断连退出、assistant 行写不出来。
    #[test]
    fn a_live_sink_keeps_publishing_without_subscribers() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        let sink = RunSink::Live(Arc::clone(&feed));
        assert!(
            !sink.audience().wants_wake_signal(),
            "HTTP 入口的轮不用广播告诉前端"
        );

        let seq = sink.send(ChatSseEvent::TextDelta {
            content: "半段".to_string(),
            conversation_id: "conv-1".to_string(),
        });
        assert_eq!(seq, 1, "没有订阅者时序号照旧分配");
        assert_eq!(feed.snapshot().text, "半段", "快照是这一轮的唯一在途视图");
    }

    /// 唤醒轮的出口也是 feed（只是没人订阅），受众仍然是唤醒轮。
    #[test]
    fn a_headless_sink_publishes_into_its_feed() {
        let feed = Arc::new(TurnFeed::new("conv-2".to_string()));
        let sink = RunSink::Headless(Arc::clone(&feed));
        assert_eq!(
            sink.audience().wants_wake_signal(),
            RunAudience::Headless.wants_wake_signal(),
            "出口形态与受众一一对应"
        );

        sink.send(ChatSseEvent::ReasoningDelta {
            content: "想".to_string(),
            conversation_id: "conv-2".to_string(),
        });
        assert_eq!(feed.snapshot().reasoning, "想");
    }

    /// 派发进会话的轮同样是 feed 出口，且它既不忽略暂停、也不改标题 —— 这两条是它与
    /// 唤醒轮的全部区别，写错任一处的代价都是「派发轮被钉死在暂停态」或「会话标题被
    /// 任务提示词覆盖」。
    ///
    /// 变异方法：`RunSink::Dispatch` 的 `audience()` 返回 `Headless` → 两条断言变红。
    #[test]
    fn a_dispatch_sink_keeps_its_own_audience() {
        let feed = Arc::new(TurnFeed::new("conv-3".to_string()));
        let sink = RunSink::Dispatch(Arc::clone(&feed));
        let audience = sink.audience();

        assert!(!audience.ignores_pause(), "有客户端能 Resume，暂停必须生效");
        assert!(
            !audience.auto_title(),
            "派发轮的首条消息是任务提示词，不是标题"
        );
        assert!(audience.wants_wake_signal(), "没人守着连接，照旧广播");

        sink.send(ChatSseEvent::TextDelta {
            content: "半段".to_string(),
            conversation_id: "conv-3".to_string(),
        });
        assert_eq!(feed.snapshot().text, "半段");
    }

    /// 收尾守卫必须在任何退出路径上补出 `done` —— 订阅者靠它结束帧流，缺一次就是
    /// 一条永不结束的响应。已经发过 `done` 时不得重复发（客户端会当成第二轮结束）。
    #[test]
    fn the_end_guard_closes_the_feed_exactly_once() {
        let feed = Arc::new(TurnFeed::new("conv-3".to_string()));
        let frames = feed.start();

        {
            let _guard = TurnEndGuard {
                feed: Arc::clone(&feed),
            };
        }
        // 第二次（正常收尾路径已经发过帧之后）什么都不做。
        let _guard = TurnEndGuard {
            feed: Arc::clone(&feed),
        };
        drop(_guard);

        let events = collect_wire_events(frames);
        assert_eq!(events.len(), 2, "首帧快照 + 一条 done，实际 {events:?}");
        assert_eq!(events[0].0, Some(0), "首帧是序号 0 的快照");
        assert_eq!(events[1].0, Some(1));
        assert!(
            events[1].1.starts_with("event: done"),
            "实际 {:?}",
            events[1]
        );
    }

    /// 把帧流收成 `(id, 报文首行)`，用来断言帧序、序号与事件名。
    pub(super) fn collect_wire_events(frames: LiveFrames) -> Vec<(Option<u64>, String)> {
        use futures::StreamExt;
        use futures::executor::block_on;

        let stream = super::super::feed::frame_stream(frames, crate::shutdown::Shutdown::new());
        block_on(stream.collect::<Vec<_>>())
            .into_iter()
            .map(|item| {
                let event = item.expect("帧流不会产出错误");
                let wire = wire_of(event);
                (sse_id(&wire), wire)
            })
            .collect()
    }

    /// `Event` 没有公开读接口，故把它重新走一遍 SSE 序列化拿到报文字节。
    fn wire_of(event: axum::response::sse::Event) -> String {
        use axum::response::IntoResponse;

        futures::executor::block_on(async {
            let body = axum::response::Sse::new(futures::stream::once(async move {
                Ok::<_, std::convert::Infallible>(event)
            }))
            .into_response()
            .into_body();
            let bytes = axum::body::to_bytes(body, usize::MAX)
                .await
                .expect("读取 SSE 报文失败");
            String::from_utf8(bytes.into()).expect("SSE 报文必须是 UTF-8")
        })
    }

    fn sse_id(wire: &str) -> Option<u64> {
        wire.lines()
            .find_map(|line| line.strip_prefix("id: "))
            .and_then(|value| value.trim().parse().ok())
    }
}
