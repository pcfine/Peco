// ============================================================================
// TurnFeed — 一轮对话的帧扇出与在途快照
// ============================================================================
//
// 这一轮的生命周期归 daemon，不归任何一条 SSE 连接：run 任务把事件 `publish`
// 到这里，订阅者可来可走；走了再回来，凭首帧快照接上（[`TurnFeed::attach`]）。
//
// 三条不变量（订阅侧「不重不漏」全靠它们）：
//
// * I1 `publish` 在同一把锁内完成「分配 seq / 应用快照 / 广播」；
// * I2 终态（`done` 已发布）之后 `attach` 返回 `None` —— 调用方据此回 204，
//   「历史已是权威」于是有了确定信号；
// * I3 `attach` 先 `subscribe` 再取快照（同一把锁内）。反过来会丢掉「取快照
//   之后、订阅之前」发布的帧：既不在快照里，也不在流里；
// * I4 `finish()` 是 `finished` 的唯一置位点，且置位前保证 `outcome` 已有值 ——
//   等终态的读者拿到 `finished()` 之后读到的一定是终态结果。
//
// 快照是「显示的权威」，`messages` 表是「历史的权威」；两者只在 `done` 之后
// 交接 —— 落库严格早于 `done`，见 `chat::run` 的收尾顺序。

use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::response::sse::Event;
use futures::stream::Stream;
use peco_core::agent::TurnFailureReason;
use serde::Serialize;
use tokio::sync::{broadcast, watch};
use tracing::warn;

use super::sse::{ChatSseEvent, UsageData};

/// 广播缓冲容量。慢订阅者落后超过这个帧数就拿到 `Lagged`，随后由
/// [`frame_stream`] 补发一帧新快照（不重放旧帧）。
const FEED_CAPACITY: usize = 256;

/// `finish()` 在终态结果缺失时补的原因：走到那里说明 looper 连终态事件都没发出来，
/// 而这一轮已经不可能再有结果了 —— 保留一个可区分的成因比静默 `None` 好排查。
const LOOPER_CLOSED_WITHOUT_OUTCOME: &str = "looper closed without terminal event";

/// 一轮的终态结果。
///
/// 名字是 `FeedOutcome` 而不是 `TurnOutcome`：[`peco_core::agent`] 已有同名类型，
/// 聊天链路里两处都在用，同名会撞。
#[derive(Clone, Debug)]
pub(crate) enum FeedOutcome {
    Completed {
        text: String,
    },
    Cancelled {
        cause: CancelCause,
    },
    /// core 的失败原因原样带过来：从英文文案反解成因是禁止的（文案会演进）。
    Failed {
        reason: TurnFailureReason,
    },
}

/// 取消的成因。looper 只知道「被取消」，是谁取消的只有这一侧知道。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelCause {
    User,
    /// 轮级上限到点。
    Cap,
    /// 停机。
    Shutdown,
}

/// 一轮对话的出口：有没有订阅者是 feed 内部的事。
pub(crate) struct TurnFeed {
    /// 锁内只有内存操作 —— 不 await、不 IO，故用 `std::sync::Mutex`。
    inner: Mutex<FeedState>,
    tx: broadcast::Sender<Arc<Frame>>,
    /// [`TurnFeed::finished`] 的等待原语。用值语义的 `watch` 而不是 `Notify`：
    /// 先置位后等待的读者也必须立刻返回（`Notify` 会把那次通知丢掉）。
    settled: watch::Sender<bool>,
    /// 本轮的注册代次。注册表建 feed 时写入一次，此后只读：任务侧取消靠它分辨
    /// 「我这一轮」与同会话的下一轮，旧代次不得误杀新轮。未注册的 feed 恒为 0。
    run_token: AtomicU64,
}

struct FeedState {
    /// 这一轮此刻的样子；`seq` 是已经发布出去的最后一帧序号。
    snapshot: TurnSnapshot,
    /// 终态帧（`done`）已发布 —— 此后不再接受订阅。
    done_published: bool,
    /// [`TurnFeed::finish`] 已跑过 —— 终态收敛完成，此后 `outcome` 必为 `Some`。
    finished: bool,
    /// 终态结果；`finished` 之前可能已经有值（记录早于收尾守卫的兜底）。
    outcome: Option<FeedOutcome>,
}

/// 一帧：分配的序号 + 事件载荷。订阅端据此给 SSE 帧加 `id:`。
#[derive(Debug)]
pub(crate) struct Frame {
    pub(crate) seq: u64,
    pub(crate) event: ChatSseEvent,
}

/// 订阅首帧 `turn_snapshot` 的载荷 = 「这一轮此刻的样子」。
///
/// 它同时是 wire 载荷（`ChatSseEvent::TurnSnapshot` 的内容），故与事件枚举同
/// 可见性；模块本身是 crate 内部模块，对外仍是私有。
#[derive(Debug, Clone, Serialize)]
pub struct TurnSnapshot {
    pub(crate) conversation_id: String,
    /// 本快照已覆盖到的最后一帧序号；客户端丢弃 `id <= seq` 的后续帧。
    pub(crate) seq: u64,
    pub(crate) phase: Phase,
    /// 这一轮的在途受众：前端据此决定暂停按钮有没有对象。
    pub(crate) audience: Audience,
    /// 本轮**已产出**的 assistant 正文（不是历史库存量）。
    pub(crate) text: String,
    pub(crate) reasoning: String,
    pub(crate) tool_calls: Vec<ToolCallCard>,
    pub(crate) agent_calls: Vec<AgentCallCard>,
    /// 最近一次模型调用的用量；没有则 0/0。
    pub(crate) usage: UsageData,
}

/// 服务端权威的运行阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Running,
    Paused,
    /// 已收到 cancel、尚未收尾。
    Cancelling,
}

/// 这一轮的在途受众。
///
/// 与 [`RunAudience`](super::run::RunAudience) 描述同一件事，但那一侧在 run 任务的
/// 闭包里，订阅者拿不到；快照里带一份，前端才能知道「这一轮的暂停按钮没有对象」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Audience {
    Live,
    Headless,
    /// 派发进会话的一轮：有客户端能暂停，但没有用户手打的首轮标题。
    Dispatch,
}

/// 工具卡状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum CardStatus {
    Running,
    Done,
}

/// 在途/已完成的工具卡。
#[derive(Debug, Clone, Serialize)]
pub struct ToolCallCard {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
    status: CardStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
}

/// 子 Agent 卡。
#[derive(Debug, Clone, Serialize)]
pub struct AgentCallCard {
    pub(crate) call_id: String,
    pub(crate) agent_id: String,
    pub(crate) agent_name: String,
    status: CardStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
}

/// 一次订阅拿到的三件东西。
///
/// `feed` 一并给出，是因为落后（`Lagged`）时要补发一帧**新快照**：那需要再读
/// 一次当前状态，而不是重放旧帧。
pub(crate) struct LiveFrames {
    pub(crate) feed: Arc<TurnFeed>,
    pub(crate) rx: broadcast::Receiver<Arc<Frame>>,
    pub(crate) snapshot: TurnSnapshot,
    /// 本轮的注册代次（见 [`TurnFeed::set_run_token`]）：起轮的一方按它给「只取消
    /// 自己这一轮」留凭据，订阅已有轮的读者不发起取消，因此不必关心它。
    pub(crate) run_token: u64,
}

impl TurnFeed {
    pub(crate) fn new(conversation_id: String) -> Self {
        // 广播通道在第一个接收者出现前不需要保活：`send` 失败就是「没人看」。
        let (tx, _rx) = broadcast::channel(FEED_CAPACITY);
        Self {
            inner: Mutex::new(FeedState {
                snapshot: TurnSnapshot {
                    conversation_id,
                    seq: 0,
                    phase: Phase::Running,
                    audience: Audience::Live,
                    text: String::new(),
                    reasoning: String::new(),
                    tool_calls: Vec::new(),
                    agent_calls: Vec::new(),
                    usage: UsageData {
                        input_tokens: 0,
                        output_tokens: 0,
                    },
                },
                done_published: false,
                finished: false,
                outcome: None,
            }),
            tx,
            settled: watch::Sender::new(false),
            run_token: AtomicU64::new(0),
        }
    }

    /// 写入本轮的注册代次。只在注册表刚建好 feed、还没交给任何读者时调用。
    pub(crate) fn set_run_token(&self, token: u64) {
        self.run_token.store(token, Ordering::Relaxed);
    }

    pub(crate) fn conversation_id(&self) -> String {
        self.lock().snapshot.conversation_id.clone()
    }

    /// 分配 seq、应用到快照、广播；三件事必须在同一把锁内完成（I1）。
    ///
    /// 返回分配的序号。没有订阅者时广播失败是常态 —— detach 之后前端可能谁都
    /// 不在，这一轮照旧跑完并落库。
    pub(crate) fn publish(&self, event: ChatSseEvent) -> u64 {
        let (seq, frame) = {
            let mut state = self.lock();
            let seq = state.snapshot.seq + 1;
            state.snapshot.seq = seq;
            state.apply(&event);
            (seq, Arc::new(Frame { seq, event }))
        };
        let _ = self.tx.send(frame);
        seq
    }

    /// 标记「已收到取消、尚未收尾」。取消来自控制通道而不是 looper 事件，故不能
    /// 由 [`Self::publish`] 的快照规则推导。
    ///
    /// 只改快照、不发帧：`turn_snapshot` 是订阅首帧专用的载荷，中途插一帧会让
    /// 「客户端按 seq 去重」之外多出一条重置路径；在看的订阅者已经由自己的
    /// `POST .../cancel` 得知进入取消态。
    pub(crate) fn mark_cancelling(&self) {
        self.lock().snapshot.phase = Phase::Cancelling;
    }

    /// 标记这一轮的在途受众。必须在 [`Self::start`] 之前调用：快照随起始订阅端
    /// 一并取出，此后再改就赶不上首帧了。
    pub(crate) fn mark_audience(&self, audience: Audience) {
        self.lock().snapshot.audience = audience;
    }

    /// 起始订阅端：feed 刚建、还没有任何帧时用（`chat::run` 在 spawn 之前调用）。
    ///
    /// 顺序同 [`Self::attach`]：先订阅再取快照。
    pub(crate) fn start(self: &Arc<Self>) -> LiveFrames {
        let rx = self.tx.subscribe();
        let snapshot = self.lock().snapshot.clone();
        LiveFrames {
            feed: Arc::clone(self),
            rx,
            snapshot,
            run_token: self.run_token.load(Ordering::Relaxed),
        }
    }

    /// 加入一条在途轮：`finished` 之后返回 `None`（对应 HTTP 204，见 `I2`）。
    ///
    /// 实现顺序固定 —— 先 `subscribe`，再在同一把锁内 clone 快照（见 `I3`）。
    pub(crate) fn attach(self: &Arc<Self>) -> Option<LiveFrames> {
        let rx = self.tx.subscribe();
        let snapshot = {
            let state = self.lock();
            if state.done_published {
                return None;
            }
            state.snapshot.clone()
        };
        Some(LiveFrames {
            feed: Arc::clone(self),
            rx,
            snapshot,
            run_token: self.run_token.load(Ordering::Relaxed),
        })
    }

    /// 当前快照 —— 落后补发用（`Lagged` 之后不重放旧帧）。
    pub(crate) fn snapshot(&self) -> TurnSnapshot {
        self.lock().snapshot.clone()
    }

    /// 记录本轮终态。必须早于 [`Self::finish`]；重复调用保留第一次（先到者胜：
    /// 收尾路径可能各自记一次）。
    pub(crate) fn record_outcome(&self, outcome: FeedOutcome) {
        let mut state = self.lock();
        if state.outcome.is_none() {
            state.outcome = Some(outcome);
        }
    }

    /// 本轮终态结果。`finished` 之前恒 `None`（收尾之前记下的那一份不外露）—— 判
    /// 「还没结束」只许看 [`Self::finished`]，不许多这一个 `None` 当信号。
    pub(crate) fn outcome(&self) -> Option<FeedOutcome> {
        let state = self.lock();
        state.finished.then(|| state.outcome.clone()).flatten()
    }

    /// 等终态：返回后 [`Self::outcome`] 必为 `Some`（见 I4）。
    pub(crate) async fn finished(&self) {
        let mut settled = self.settled.subscribe();
        let _ = settled.wait_for(|settled| *settled).await;
    }

    /// 保证 feed 已进入终态：补发 `done`、补齐终态结果、置位 `finished` 并唤醒读者。
    /// 已置位则整体 no-op。
    ///
    /// 供任务收尾的 Drop 守卫调用（不能 await），覆盖「早退与 panic 展开跳过
    /// 循环末尾收尾」的路径 —— 否则读者会一直等一个永远不来的终态。
    ///
    /// 「查 + 置位」跨两次取锁，只在单一所有者（收尾守卫）调用时成立；读者拿到的
    /// 结果不受影响：晚到的读者看到的是已置位的值。
    pub(crate) fn finish(&self) {
        if self.lock().finished {
            return;
        }
        if !self.lock().done_published {
            let (usage, conversation_id) = {
                let state = self.lock();
                (
                    state.snapshot.usage.clone(),
                    state.snapshot.conversation_id.clone(),
                )
            };
            self.publish(ChatSseEvent::Done {
                usage,
                conversation_id,
            });
        }
        {
            let mut state = self.lock();
            if state.outcome.is_none() {
                state.outcome = Some(FeedOutcome::Failed {
                    reason: TurnFailureReason::Other(LOOPER_CLOSED_WITHOUT_OUTCOME.to_string()),
                });
            }
            state.finished = true;
        }
        self.settled.send_replace(true);
    }

    fn lock(&self) -> MutexGuard<'_, FeedState> {
        // 锁内只有内存操作，毒化只可能来自 panic 展开的写者：继续用旧值比连带
        // panic 掉整轮更好。
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl FeedState {
    /// 把一条事件应用到「这一轮的样子」上。
    fn apply(&mut self, event: &ChatSseEvent) {
        let snapshot = &mut self.snapshot;
        match event {
            ChatSseEvent::TextDelta { content, .. } => snapshot.text.push_str(content),
            ChatSseEvent::ReasoningDelta { content, .. } => snapshot.reasoning.push_str(content),
            ChatSseEvent::ToolCallStart {
                id,
                name,
                arguments,
                ..
            } => snapshot.tool_calls.push(ToolCallCard {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                status: CardStatus::Running,
                result: None,
            }),
            ChatSseEvent::ToolResult { id, result, .. } => {
                if let Some(card) = snapshot.tool_calls.iter_mut().find(|card| &card.id == id) {
                    card.status = CardStatus::Done;
                    card.result = Some(result.clone());
                }
            }
            ChatSseEvent::AgentCallStart {
                call_id,
                agent_id,
                agent_name,
                ..
            } => snapshot.agent_calls.push(AgentCallCard {
                call_id: call_id.clone(),
                agent_id: agent_id.clone(),
                agent_name: agent_name.clone(),
                status: CardStatus::Running,
                result: None,
            }),
            ChatSseEvent::AgentCallEnd {
                call_id, result, ..
            } => {
                if let Some(card) = snapshot
                    .agent_calls
                    .iter_mut()
                    .find(|card| &card.call_id == call_id)
                {
                    card.status = CardStatus::Done;
                    card.result = Some(result.clone());
                }
            }
            ChatSseEvent::Usage {
                input_tokens,
                output_tokens,
                ..
            } => {
                snapshot.usage = UsageData {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                }
            }
            ChatSseEvent::LooperState { paused, .. } => {
                snapshot.phase = if *paused {
                    Phase::Paused
                } else {
                    Phase::Running
                };
            }
            // 取消的收尾在即：阶段交回 running，由紧随其后的 `done` 结束这一轮。
            ChatSseEvent::Error { .. } => snapshot.phase = Phase::Running,
            ChatSseEvent::Done { .. } => self.done_published = true,
            // 其余帧不改变「这一轮的样子」。
            ChatSseEvent::TurnComplete { .. }
            | ChatSseEvent::ContextCompacted { .. }
            | ChatSseEvent::TruncationRetry { .. }
            | ChatSseEvent::UserSteer { .. }
            | ChatSseEvent::TurnSnapshot(_) => {}
        }
    }
}

/// 订阅端 → SSE 帧流：首帧快照，之后逐帧送出，`done` 之后结束。
///
/// 结束判据是 `done` 而不是「广播通道关闭」：订阅端自己也持着 `Arc<TurnFeed>`，
/// 只要它还在，广播发送端就不会 drop —— 等关闭等于永远等下去。
///
/// 停机闩也是结束判据：这是永久流，靠「等连接自然结束」等的优雅退出一辈子等不到。
/// 这里只断流、不补收尾帧 —— 收尾帧属于 run 任务。
pub(crate) fn frame_stream(
    frames: LiveFrames,
    shutdown: crate::shutdown::Shutdown,
) -> impl Stream<Item = Result<Event, Infallible>> {
    futures::stream::unfold(
        Some(Cursor::Snapshot(frames, shutdown)),
        |state| async move {
            let state = state?;
            match state {
                Cursor::Snapshot(
                    LiveFrames {
                        feed, rx, snapshot, ..
                    },
                    shutdown,
                ) => Some((
                    Ok(to_wire(snapshot.seq, &ChatSseEvent::TurnSnapshot(snapshot))),
                    Some(Cursor::Live { feed, rx, shutdown }),
                )),
                Cursor::Live {
                    feed,
                    mut rx,
                    shutdown,
                } => {
                    let received = tokio::select! {
                        _ = shutdown.cancelled() => return None,
                        received = rx.recv() => received,
                    };
                    match received {
                        Ok(frame) => {
                            let last = matches!(&frame.event, ChatSseEvent::Done { .. });
                            let event = to_wire(frame.seq, &frame.event);
                            let next = (!last).then_some(Cursor::Live { feed, rx, shutdown });
                            Some((Ok(event), next))
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // 落后于广播缓冲：补发一帧**新快照**而不是重放旧帧 ——
                            // 旧帧的正文已经包含在快照里，重放只会让客户端重复一遍。
                            warn!(
                                conversation_id = %feed.conversation_id(),
                                skipped,
                                "SSE subscriber lagged behind the feed; resending a snapshot"
                            );
                            let snapshot = feed.snapshot();
                            Some((
                                Ok(to_wire(snapshot.seq, &ChatSseEvent::TurnSnapshot(snapshot))),
                                Some(Cursor::Live { feed, rx, shutdown }),
                            ))
                        }
                        Err(broadcast::error::RecvError::Closed) => None,
                    }
                }
            }
        },
    )
}

enum Cursor {
    Snapshot(LiveFrames, crate::shutdown::Shutdown),
    Live {
        feed: Arc<TurnFeed>,
        rx: broadcast::Receiver<Arc<Frame>>,
        shutdown: crate::shutdown::Shutdown,
    },
}

/// 唯一的「帧 → wire」转换点：`event` / `id` / `data` 在这里一次拼好。
fn to_wire(seq: u64, event: &ChatSseEvent) -> Event {
    event.to_sse_event(seq).unwrap_or_else(|e| {
        tracing::error!(error = %e, "SSE frame serialization failed");
        Event::default().comment("frame serialization failed")
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    use futures::StreamExt;
    use serde_json::Value;

    use super::*;

    fn delta(content: &str) -> ChatSseEvent {
        ChatSseEvent::TextDelta {
            content: content.to_string(),
            conversation_id: "conv-1".to_string(),
        }
    }

    fn done() -> ChatSseEvent {
        ChatSseEvent::Done {
            usage: UsageData {
                input_tokens: 0,
                output_tokens: 0,
            },
            conversation_id: "conv-1".to_string(),
        }
    }

    /// 帧流里的一帧：`(id, 事件名, 载荷)`。
    #[derive(Debug)]
    struct Wire {
        id: Option<u64>,
        event: String,
        data: Value,
    }

    async fn collect(frames: LiveFrames) -> Vec<Wire> {
        frame_stream(frames, crate::shutdown::Shutdown::new())
            .map(|item| {
                let event = item.expect("帧流不会产出错误项");
                let wire = wire_of(event);
                Wire {
                    id: sse_id(&wire),
                    event: event_name(&wire),
                    data: sse_data(&wire),
                }
            })
            .collect()
            .await
    }

    /// `Event` 没有公开读接口，故把它重新走一遍 SSE 序列化拿到报文字节 ——
    /// 「帧长什么样」也就一并被测到了。
    fn wire_of(event: Event) -> String {
        use axum::response::IntoResponse;

        futures::executor::block_on(async {
            let body = axum::response::Sse::new(futures::stream::once(async move {
                Ok::<_, Infallible>(event)
            }))
            .into_response()
            .into_body();
            let bytes = axum::body::to_bytes(body, usize::MAX)
                .await
                .expect("读取 SSE 报文失败");
            String::from_utf8(bytes.into()).expect("SSE 报文必须是 UTF-8")
        })
    }

    fn event_name(wire: &str) -> String {
        wire.lines()
            .find_map(|line| line.strip_prefix("event: "))
            .unwrap_or_default()
            .to_string()
    }

    fn sse_id(wire: &str) -> Option<u64> {
        wire.lines()
            .find_map(|line| line.strip_prefix("id: "))
            .and_then(|value| value.trim().parse().ok())
    }

    fn sse_data(wire: &str) -> Value {
        let data = wire
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .collect::<Vec<_>>()
            .join("\n");
        serde_json::from_str(&data).unwrap_or_else(|e| panic!("data 不是合法 JSON: {e}\n{wire}"))
    }

    /// 「先订阅后取快照」不可反：反过来，两次操作之间发布的帧既不在快照里，也不在
    /// 订阅端的流里 —— 客户端既没有那段文字（快照），也永远收不到那几帧。
    ///
    /// 判据只看向订阅端拿到的**第一帧**：
    ///
    /// * `seq <= 快照水位` ⇒ 重叠。这**只有**「订阅早于取快照」才能发生（订阅端先
    ///   建好，随后发布的那一帧同时被快照吸收），是顺序正确的正面证据；
    /// * `seq > 水位 + 1` ⇒ 空洞。中间那一帧在两次操作之间发布，两边都没拿到。
    ///
    /// 单线程构造不出这个窗口，故发布端跑在另一条线程上连续发布，主循环反复
    /// `attach`。先等发布端真的跑起来：否则主循环可能在它被调度之前就结束，这条
    /// 用例会静默地什么都没测到。
    ///
    /// 变异方法：把 `attach` 改成先 `snapshot()` 后 `subscribe()` → 重叠永远发生
    /// 不了（断言变红），同时开始出现空洞。
    #[test]
    fn attach_subscribes_before_it_takes_the_snapshot() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        let stop = Arc::new(AtomicBool::new(false));
        let published = Arc::new(AtomicU64::new(0));

        let publisher = {
            let feed = Arc::clone(&feed);
            let stop = Arc::clone(&stop);
            let published = Arc::clone(&published);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    feed.publish(delta("x"));
                    published.fetch_add(1, Ordering::Relaxed);
                }
            })
        };

        let mut waited = 0u32;
        while published.load(Ordering::Relaxed) < 100 {
            std::thread::yield_now();
            waited += 1;
            assert!(waited < 1_000_000, "发布线程没跑起来，这条用例测不到窗口");
        }

        let mut overlaps = 0usize;
        let mut gaps: Vec<(u64, u64)> = Vec::new();
        for _ in 0..5_000 {
            let frames = feed.attach().expect("未 finished 的 feed 必可订阅");
            let watermark = frames.snapshot.seq;
            let mut rx = frames.rx;
            match rx.try_recv() {
                Ok(frame) if frame.seq <= watermark => overlaps += 1,
                Ok(frame) if frame.seq > watermark + 1 => gaps.push((watermark, frame.seq)),
                // 恰好在窗口外发布（`水位 + 1`）或这一轮还没发布：没有判据，跳过。
                Ok(_) | Err(_) => {}
            }
        }

        stop.store(true, Ordering::Relaxed);
        publisher.join().expect("发布线程不得 panic");

        assert!(gaps.is_empty(), "快照与帧流之间出现空洞: {gaps:?}");
        assert!(
            overlaps >= 20,
            "没有观察到「订阅早于快照」的证据（overlaps={overlaps}），顺序可能被写反了"
        );
    }

    /// 落后于广播缓冲时补发**新快照**（不重放旧帧）：快照覆盖到全部已发布内容，
    /// 之后拿到的帧都落在 `id <= snapshot.seq` 里（客户端按规则丢弃）。
    ///
    /// 变异方法：删掉 `Lagged` 分支（或改成返回 `None` 结束流）→ 首帧之后直接是
    /// 缓冲里最旧的一帧，已产出的正文凭空少一段，本用例的覆盖率断言变红。
    #[tokio::test]
    async fn a_lagging_subscriber_gets_a_snapshot_that_covers_the_skipped_frames() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        let frames = feed.start();

        // 一直不读，读到时必然已经落后于广播缓冲。
        let published = FEED_CAPACITY + 50;
        for _ in 0..published {
            feed.publish(delta("x"));
        }
        feed.publish(done());

        let events = collect(frames).await;

        assert_eq!(events[0].event, "turn_snapshot", "首帧必须是快照");
        assert_eq!(events[0].id, Some(0), "首发订阅的快照序号是 0");
        assert_eq!(events[0].data["data"]["text"], "", "订阅早于任何产出");

        let resend = events
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, event)| event.event == "turn_snapshot")
            .map(|(index, event)| (index, event.id, event.data.clone()))
            .expect("落后之后必须补发一帧 turn_snapshot");
        let (index, resend_id, resend_data) = resend;
        assert_eq!(
            resend_data["data"]["text"],
            "x".repeat(published),
            "补发的快照必须覆盖全部已发布正文"
        );

        // 补发之后的帧都是「客户端该按水位丢掉」的重叠帧，没有新的缺口。
        for event in &events[index + 1..] {
            assert!(
                event.id.is_some_and(|id| id <= resend_id.unwrap_or(0)),
                "补发之后的帧不得越过水位: {event:?}"
            );
        }
        assert_eq!(
            events.last().map(|event| event.event.as_str()),
            Some("done"),
            "帧流靠 done 结束（不要等广播通道关闭：订阅端自己也持着 feed）"
        );
    }

    /// 帧流的帧序：首帧快照 + 之后逐帧递增，`done` 之后收尾。
    #[tokio::test]
    async fn the_frame_stream_starts_with_a_snapshot_and_ends_at_done() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        let frames = feed.start();
        feed.publish(delta("你"));
        feed.publish(delta("好"));
        feed.publish(done());
        // done 之后的帧不该出现（事件循环已退出），这里多发一条验证「收到 done 即收尾」。
        feed.publish(delta("不该被读到"));

        let events = collect(frames).await;
        let ids: Vec<Option<u64>> = events.iter().map(|event| event.id).collect();
        assert_eq!(
            ids,
            vec![Some(0), Some(1), Some(2), Some(3)],
            "每帧都要带 id"
        );
        let names: Vec<&str> = events.iter().map(|event| event.event.as_str()).collect();
        assert_eq!(
            names,
            vec!["turn_snapshot", "text_delta", "text_delta", "done"]
        );
        assert_eq!(events[0].data["data"]["seq"], 0);
        assert_eq!(events[0].data["data"]["phase"], "running");
    }

    /// `publish` 的每条应用规则：快照是「这一轮此刻的样子」，供重连替换气泡。
    #[test]
    fn publish_applies_the_snapshot_rules() {
        let feed = TurnFeed::new("conv-1".to_string());
        feed.publish(delta("正文"));
        feed.publish(ChatSseEvent::ReasoningDelta {
            content: "推理".to_string(),
            conversation_id: "conv-1".to_string(),
        });
        feed.publish(ChatSseEvent::ToolCallStart {
            id: "t1".to_string(),
            name: "show_workspace".to_string(),
            arguments: "{}".to_string(),
            conversation_id: "conv-1".to_string(),
        });
        feed.publish(ChatSseEvent::AgentCallStart {
            call_id: "c1".to_string(),
            agent_id: "a1".to_string(),
            agent_name: "@coder".to_string(),
            task: "do it".to_string(),
            conversation_id: "conv-1".to_string(),
        });
        feed.publish(ChatSseEvent::Usage {
            input_tokens: 7,
            output_tokens: 3,
            conversation_id: "conv-1".to_string(),
        });
        feed.publish(ChatSseEvent::LooperState {
            paused: true,
            conversation_id: "conv-1".to_string(),
        });

        let snapshot = serde_json::to_value(feed.snapshot()).expect("快照必须可序列化");
        assert_eq!(snapshot["text"], "正文");
        assert_eq!(snapshot["reasoning"], "推理");
        assert_eq!(snapshot["phase"], "paused");
        assert_eq!(snapshot["usage"]["input_tokens"], 7);
        assert_eq!(snapshot["usage"]["output_tokens"], 3);
        assert_eq!(snapshot["tool_calls"][0]["id"], "t1");
        assert_eq!(snapshot["tool_calls"][0]["status"], "running");
        assert!(
            snapshot["tool_calls"][0].get("result").is_none(),
            "还没结果就别下发 result 字段: {snapshot}"
        );
        assert_eq!(snapshot["agent_calls"][0]["call_id"], "c1");
        assert_eq!(snapshot["agent_calls"][0]["status"], "running");
        assert_eq!(snapshot["conversation_id"], "conv-1");

        feed.publish(ChatSseEvent::ToolResult {
            id: "t1".to_string(),
            name: "show_workspace".to_string(),
            result: "结果".to_string(),
            images: Vec::new(),
            artifacts: Vec::new(),
            conversation_id: "conv-1".to_string(),
        });
        feed.publish(ChatSseEvent::AgentCallEnd {
            call_id: "c1".to_string(),
            agent_id: "a1".to_string(),
            agent_name: "@coder".to_string(),
            result: "子结果".to_string(),
            conversation_id: "conv-1".to_string(),
        });
        feed.publish(ChatSseEvent::LooperState {
            paused: false,
            conversation_id: "conv-1".to_string(),
        });

        let snapshot = serde_json::to_value(feed.snapshot()).expect("快照必须可序列化");
        assert_eq!(snapshot["tool_calls"][0]["status"], "done");
        assert_eq!(snapshot["tool_calls"][0]["result"], "结果");
        assert_eq!(snapshot["agent_calls"][0]["status"], "done");
        assert_eq!(snapshot["agent_calls"][0]["result"], "子结果");
        assert_eq!(
            snapshot["phase"], "running",
            "取消/失败之后阶段交回 running"
        );
    }

    /// 终态之后不再接受订阅（HTTP 回 204 的判据）；快照本身仍可读（补发用）。
    #[test]
    fn a_finished_turn_refuses_new_subscribers() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        assert!(feed.attach().is_some(), "在途时可订阅");

        feed.publish(delta("答"));
        feed.publish(done());

        assert!(
            feed.attach().is_none(),
            "已 finished 的 feed 不得再接受订阅：否则客户端会等一个永远不会来的 done"
        );
        assert_eq!(feed.snapshot().text, "答", "快照仍可读（落后补发要用）");
    }

    /// 受众随快照下发：前端据此决定是否给这一轮显示暂停按钮。
    ///
    /// 变异方法：`mark_audience` 改成写别的字段（或不写）→ 后面两条断言恒为 `live`。
    #[test]
    fn the_snapshot_reports_the_audience() {
        let feed = TurnFeed::new("conv-1".to_string());
        let snapshot = serde_json::to_value(feed.snapshot()).expect("快照必须可序列化");
        assert_eq!(snapshot["audience"], "live", "HTTP 入口的轮默认 live");

        feed.mark_audience(Audience::Headless);
        let snapshot = serde_json::to_value(feed.snapshot()).expect("快照必须可序列化");
        assert_eq!(
            snapshot["audience"], "headless",
            "唤醒轮没有客户端能 Resume，必须自报 headless"
        );

        feed.mark_audience(Audience::Dispatch);
        let snapshot = serde_json::to_value(feed.snapshot()).expect("快照必须可序列化");
        assert_eq!(
            snapshot["audience"], "dispatch",
            "派发进会话的那一轮有客户端能暂停，wire 值必须与另两个受众分得开"
        );
    }

    /// 终态结果只在 `finish()` 置位之后对外可见；置位之后读者拿到的一定是记录的
    /// 那一份 —— 四种终态逐条过。
    ///
    /// 变异方法：`finish()` 不置位 `finished`（或 `outcome` 不落盘）→ 超时断言、
    /// `expect` 与逐变体比较至少一条变红。
    #[tokio::test]
    async fn a_settled_turn_exposes_the_recorded_outcome() {
        let recorded = [
            FeedOutcome::Completed {
                text: "答".to_string(),
            },
            FeedOutcome::Cancelled {
                cause: CancelCause::User,
            },
            FeedOutcome::Cancelled {
                cause: CancelCause::Cap,
            },
            FeedOutcome::Cancelled {
                cause: CancelCause::Shutdown,
            },
            FeedOutcome::Failed {
                reason: TurnFailureReason::RateLimited {
                    attempts: 2,
                    message: "429".to_string(),
                },
            },
        ];

        for expected in recorded {
            let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
            feed.record_outcome(expected.clone());
            assert!(
                feed.outcome().is_none(),
                "收尾之前不对外可见：判「还没结束」只看 finished()"
            );

            feed.finish();
            tokio::time::timeout(Duration::from_millis(500), feed.finished())
                .await
                .expect("收尾之后读者必须立刻返回");
            let got = feed.outcome().expect("finished 之后 outcome 必为 Some");
            assert_same_outcome(&got, &expected);
        }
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

    /// 终态结果缺失时 `finish()` 自己补一条：缺了它，`finished` 之后就只剩
    /// 「`None` 是什么意思」这个说不清的状态。
    ///
    /// 变异方法：去掉兜底分支 → `outcome()` 恒为 `None`。
    #[test]
    fn finish_fills_a_missing_outcome() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        feed.finish();

        let Some(FeedOutcome::Failed {
            reason: TurnFailureReason::Other(reason),
        }) = feed.outcome()
        else {
            panic!("缺失的终态必须补成类型化的失败原因");
        };
        assert_eq!(reason, LOOPER_CLOSED_WITHOUT_OUTCOME);
    }

    /// `finish()` 重复调用整体 no-op：终态帧只发一条，先记下的结果不被覆盖。
    ///
    /// 变异方法：去掉开头的 `finished` 判定 → 帧流里多一条 `done`（客户端会当成
    /// 第二轮结束）。
    #[tokio::test]
    async fn finish_is_idempotent_and_keeps_the_first_outcome() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        let frames = feed.start();

        feed.record_outcome(FeedOutcome::Cancelled {
            cause: CancelCause::Cap,
        });
        feed.finish();
        // 迟到的记录与重复的收尾都不得改写已收敛的终态。
        feed.record_outcome(FeedOutcome::Cancelled {
            cause: CancelCause::User,
        });
        feed.finish();

        let events = collect(frames).await;
        let names: Vec<&str> = events.iter().map(|event| event.event.as_str()).collect();
        assert_eq!(names, vec!["turn_snapshot", "done"], "终态帧只发一条");
        let got = feed.outcome().expect("finished 之后 outcome 必为 Some");
        assert_same_outcome(
            &got,
            &FeedOutcome::Cancelled {
                cause: CancelCause::Cap,
            },
        );
    }

    /// 先等、后置位也要醒，且醒来那一刻 `outcome()` 已经有值 —— 这是「等终态」这条
    /// 路径唯一要保证的事。
    ///
    /// 变异方法：`finish()` 里漏掉 `send_replace(true)` → 读者永远醒不来；把置位挪到
    /// 填 `outcome` 之前 → 醒来读到的仍是 `None`。
    #[tokio::test]
    async fn a_reader_waiting_before_the_turn_settles_is_woken_with_the_outcome() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        let waiter = {
            let feed = Arc::clone(&feed);
            tokio::spawn(async move {
                feed.finished().await;
                feed.outcome()
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished(), "还没收尾，读者必须还等在那里");

        feed.record_outcome(FeedOutcome::Completed {
            text: "答".to_string(),
        });
        feed.finish();

        let outcome = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("收尾必须唤醒先来的读者")
            .expect("读者任务不得 panic");
        let Some(got) = outcome else {
            panic!("finished() 返回之后 outcome() 必为 Some");
        };
        assert_same_outcome(
            &got,
            &FeedOutcome::Completed {
                text: "答".to_string(),
            },
        );
    }

    /// 发布 `done` 帧不等于终态收敛：run 自己发完 `done` 之后还要落库与改写成因，
    /// 读者必须等收尾守卫 —— 否则读到的是一个还没落库的「完成」。
    ///
    /// 变异方法：让 `apply(Done)` 直接置位 `finished` → 第二个超时断言变红。
    #[tokio::test]
    async fn a_published_done_does_not_settle_the_reader() {
        let feed = Arc::new(TurnFeed::new("conv-1".to_string()));
        feed.publish(done());
        assert!(feed.attach().is_none(), "终态帧之后不再接受订阅");

        assert!(
            tokio::time::timeout(Duration::from_millis(50), feed.finished())
                .await
                .is_err(),
            "run 自己发的那条 done 不是终态收敛"
        );

        feed.finish();
        tokio::time::timeout(Duration::from_millis(500), feed.finished())
            .await
            .expect("收尾守卫置位后读者必须返回");
        assert_eq!(feed.snapshot().seq, 1, "已发过 done 就不再补一条");
    }

    /// 取消的可见性由快照承载，不额外占一帧：`turn_snapshot` 是订阅首帧专用载荷，
    /// 中途插一帧等于给客户端多一条重置路径。
    #[test]
    fn cancelling_shows_up_in_the_snapshot_without_a_frame() {
        let feed = TurnFeed::new("conv-1".to_string());
        feed.publish(delta("半段"));
        feed.mark_cancelling();

        let snapshot = feed.snapshot();
        assert_eq!(snapshot.phase, Phase::Cancelling);
        assert_eq!(snapshot.seq, 1, "阶段是状态不是事件，不占帧序号");
    }
}
