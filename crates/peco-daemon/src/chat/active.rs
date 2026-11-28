// ============================================================================
// ChatActiveRuns — 活跃 chat 运行的控制注册表
// ============================================================================
//
// 一轮 chat 的 looper 由 run 任务独占持有（见 `chat::run`），请求之外无从触达；
// 暂停 / 恢复 / 取消 / 在途注入都必须从**另一条 HTTP 请求**里施加到在途 looper 上，
// 故这里给出「会话 → 控制通道」的注册表：
//
//   POST .../pause   ─┐
//   POST .../resume  ─┼─→ ChatActiveRuns ──mpsc──→ run 任务 ──→ LooperHandle
//   POST .../cancel  ─┤                                       ├ pause() / resume() / cancel()
//   POST .../steer   ─┘                                       └ send_query_content()
//
// 条目与 run 任务同寿命（任务结束由 [`ChatRunGuard`] 移除），条目里同时挂着这一轮
// 的 [`TurnFeed`]：两者必须同寿命，否则会出现「feed 还在、控制没了」或反之。
//
// 断连不是事件 —— 连接只是这一轮的一个出口，不是它的所有权。所以 HTTP 入口与
// 唤醒入口都用 [`ChatActiveRuns::try_register`]：有在途轮就是忙（409），不再有
// 「新连接顺手挤掉旧连接」的顶替语义。[`ChatActiveRuns::register`] 保留顶替形态，
// 供注册表自身的守卫与 token 保护被单测直接驱动。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use model_provider::Content;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use super::feed::{LiveFrames, TurnFeed};

/// 控制命令 —— run 任务转译为 `LooperHandle` 上的同名操作。
#[derive(Debug, Clone, PartialEq)]
pub enum ChatControl {
    Pause,
    Resume,
    /// 会话级取消：收尾在 looper 的步进边界，可能晚于 HTTP 响应。
    Cancel,
    /// 停机取消：走 core 既有的取消，再补一帧说明；历史措辞由停机序列统一改写。
    Shutdown,
    /// 在途注入：内容进当前轮的 pending，下一次模型请求前才并入。
    Query(Content),
}

/// 控制通道容量。命令在 SSE 任务的 `select!` 上即时消费，容量只作背压缓冲。
const CONTROL_CHANNEL_CAPACITY: usize = 8;

struct Entry {
    /// 注册代次标识 —— 同会话两代条目并存时，旧守卫不得误删新条目。
    token: u64,
    tx: mpsc::Sender<ChatControl>,
    /// 这一轮的帧扇出。与条目同寿命：条目在就说明这一轮在跑（或刚刚跑完、行已落库）。
    feed: Arc<TurnFeed>,
    /// 这一轮「有人接手」的时刻。与条目同寿命：并到同一轮上的订阅者都要能 touch 到它。
    pulse: Arc<RunPulse>,
}

/// 一轮的注意力信号：谁在什么时候看过这一轮。
///
/// 唤醒轮没人可救，需要一个绝对上限；而「真的有人打开过」是唯一能把上限往后推的
/// 事实。信号来自 [`ChatActiveRuns::attach`]（打开 / 刷新 / 重连），它是 spawn 之后
/// 唯一还能影响这一轮的入口，且只延长、永不缩短。
pub(crate) struct RunPulse {
    /// 这一轮的起点（注册时刻）：无注意力时的上限从这里算。
    started: Instant,
    /// 最近一次有人接手这一轮的时刻。锁内只有内存操作，故用 `std::sync::Mutex`。
    last_attention: Mutex<Option<Instant>>,
    /// 唤醒 run 任务重算上限；不承载任何数值 —— 数值只在 `last_attention` 里。
    notify: Notify,
}

impl RunPulse {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            last_attention: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    /// 这一轮的起点。
    pub(crate) fn started(&self) -> Instant {
        self.started
    }

    /// 记下一次注意力。`notify_one` 而不是 `notify_waiters`：run 任务可能正卡在
    /// looper 事件上，等到下一次进 `select!` 才来等信号；`notify_waiters` 不存许可，
    /// 那次注意力会被吞掉。
    pub(crate) fn touch(&self) {
        *self
            .last_attention
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
        self.notify.notify_one();
    }

    pub(crate) fn last_attention(&self) -> Option<Instant> {
        *self
            .last_attention
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 等到下一次注意力。已在等待之前发生的 touch 也能被收到（许可被存下来）。
    pub(crate) async fn touched(&self) {
        self.notify.notified().await;
    }
}

type Registry = Arc<Mutex<HashMap<String, Entry>>>;

/// 一次运行的控制端：控制接收端 + 清理守卫。
///
/// 由注册表产出，因为两者（通道与条目生命周期）必须同源：谁注册的条目就该由谁
/// 的守卫移除，否则顶替后新旧两代守卫会互相删除。
pub(crate) struct RunRegistration {
    pub(crate) control_rx: mpsc::Receiver<ChatControl>,
    pub(crate) guard: ChatRunGuard,
    /// 这一轮的出口；由注册表创建，故条目与运行侧拿到的是同一个 `Arc`。
    pub(crate) feed: Arc<TurnFeed>,
    /// 这一轮的注意力信号；同上，注册表与运行侧共用一个 `Arc`。
    pub(crate) pulse: Arc<RunPulse>,
}

/// 会话级控制注册表（每会话至多一个在途 run）。
pub struct ChatActiveRuns {
    inner: Registry,
    next_token: AtomicU64,
}

impl Default for ChatActiveRuns {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatActiveRuns {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            next_token: AtomicU64::new(1),
        }
    }

    /// 顶替形态的注册：返回控制接收端与清理守卫。
    ///
    /// 同一 `conversation_id` 重复注册会顶替旧条目：旧发送端随旧 `Entry` 一起
    /// 丢弃，旧任务据此从 `control_rx` 收到 `None` 并退出。两条产品入口都不走
    /// 它（见文件头），这里保留的是注册表自身的原语 —— [`ChatRunGuard`] 的
    /// token 校验只有在两代条目可能并存时才有意义。
    pub fn register(&self, conversation_id: &str) -> (mpsc::Receiver<ChatControl>, ChatRunGuard) {
        let reg = self.insert_locked(&mut self.inner.lock().unwrap(), conversation_id);
        (reg.control_rx, reg.guard)
    }

    /// 无客户端的运行注册：该会话已有**活的**在途运行时返回 `None`，**不顶替**。
    ///
    /// 「查 + 插」必须在同一把锁内完成：分成两步做，两个投递者会同时看到空闲，
    /// 后一个把前一个刚起的运行顶掉。
    ///
    /// 判据与 [`Self::is_active`] 同源（控制发送端未关闭）：条目要到守卫 drop 才
    /// 移除，把守卫尚未回收的死条目当成在跑的，会让会话一直 409。
    pub(crate) fn try_register(&self, conversation_id: &str) -> Option<RunRegistration> {
        let mut map = self.inner.lock().unwrap();
        if map
            .get(conversation_id)
            .is_some_and(|entry| !entry.tx.is_closed())
        {
            return None;
        }
        Some(self.insert_locked(&mut map, conversation_id))
    }

    /// 会话是否有在途运行：条目存在且控制发送端未关闭。
    ///
    /// 语义是「这一轮真的在跑，与连接无关」：run 任务把一轮跑完才 drop 守卫，
    /// 客户端断连不影响它。页面开着而本轮已结束的会话在这里不算忙 —— 唤醒队列
    /// 因此不会为一条已经关掉的连接永久让路。
    ///
    /// 表里有条目不等于跑着：条目要到守卫 drop 才移除，而任务可能早已退出。
    /// 据此判「忙」会把已死的运行当成在跑的。
    pub fn is_active(&self, conversation_id: &str) -> bool {
        let map = self.inner.lock().unwrap();
        map.get(conversation_id)
            .is_some_and(|entry| !entry.tx.is_closed())
    }

    /// 持有锁的前提下写入新条目，调用方负责决定「顶替」还是「已存在即放弃」。
    fn insert_locked(
        &self,
        map: &mut HashMap<String, Entry>,
        conversation_id: &str,
    ) -> RunRegistration {
        let (tx, control_rx) = mpsc::channel(CONTROL_CHANNEL_CAPACITY);
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let feed = Arc::new(TurnFeed::new(conversation_id.to_string()));
        // 代次随帧流一起交给起轮的一方：任务侧取消按它比对，只杀自己那一轮。
        feed.set_run_token(token);
        let pulse = Arc::new(RunPulse::new());
        map.insert(
            conversation_id.to_string(),
            Entry {
                token,
                tx,
                feed: Arc::clone(&feed),
                pulse: Arc::clone(&pulse),
            },
        );
        RunRegistration {
            control_rx,
            guard: ChatRunGuard {
                inner: Arc::clone(&self.inner),
                conversation_id: conversation_id.to_string(),
                token,
            },
            feed,
            pulse,
        }
    }

    /// 只取消该会话里注册代次为 `token` 的那一轮；代次不匹配是 no-op（返回 `false`）。
    ///
    /// 锁内比对再投递：本任务的 run 已终态、用户新轮已经注册时，凭旧代次取消不得
    /// 误杀用户那一轮。
    pub fn cancel_generation(&self, conversation_id: &str, token: u64) -> bool {
        let map = self.inner.lock().unwrap();
        map.get(conversation_id)
            .filter(|entry| entry.token == token)
            .is_some_and(|entry| entry.tx.try_send(ChatControl::Cancel).is_ok())
    }

    /// 请求暂停；`false` 表示该会话当前无在途运行（或控制通道已关闭）。
    pub fn pause(&self, conversation_id: &str) -> bool {
        self.send(conversation_id, ChatControl::Pause)
    }

    /// 请求恢复；语义同 [`Self::pause`]。
    pub fn resume(&self, conversation_id: &str) -> bool {
        self.send(conversation_id, ChatControl::Resume)
    }

    /// 请求取消这一轮；语义同 [`Self::pause`]（返回 `false` 表示无在途轮）。
    pub fn cancel(&self, conversation_id: &str) -> bool {
        self.send(conversation_id, ChatControl::Cancel)
    }

    /// 停机：给每个在途会话投一条 [`ChatControl::Shutdown`]，返回投递成功的会话 id。
    ///
    /// 返回 id 而不是条数：停机序列要按 id 改写历史里的中断措辞。
    pub fn cancel_all_for_shutdown(&self) -> Vec<String> {
        let map = self.inner.lock().unwrap();
        map.iter()
            .filter(|(_, entry)| entry.tx.try_send(ChatControl::Shutdown).is_ok())
            .map(|(conversation_id, _)| conversation_id.clone())
            .collect()
    }

    /// 仍有活控制端的条目数 —— 停机等着它归零（守卫 drop 时条目才移除）。
    pub fn active_count(&self) -> usize {
        let map = self.inner.lock().unwrap();
        map.values().filter(|entry| !entry.tx.is_closed()).count()
    }

    /// 向在途轮注入一段用户输入；`false` 表示该会话无在途轮（或控制通道已关闭）。
    ///
    /// `true` 只说明内容进了这一轮的 pending 队列 —— 它在下一次模型请求前才并入，
    /// 不是在途轮的即时打断。
    pub fn steer(&self, conversation_id: &str, content: Content) -> bool {
        self.send(conversation_id, ChatControl::Query(content))
    }

    /// 加入该会话在途轮的帧流；无在途轮、或这一轮已进入终态时返回 `None`
    /// （调用方据此回 204：历史已是权威）。
    ///
    /// 先克隆 `Arc` 再放注册表锁：`attach` 的原子性由 feed 内部那把锁保证，
    /// 没必要持着外层的锁去拿里层的。
    pub(crate) fn attach(&self, conversation_id: &str) -> Option<LiveFrames> {
        let (feed, pulse) = {
            let map = self.inner.lock().unwrap();
            let entry = map.get(conversation_id)?;
            (Arc::clone(&entry.feed), Arc::clone(&entry.pulse))
        };
        let frames = feed.attach()?;
        // 只有真的接上了一个在跑的轮才算一次注意力：`attach` 返回 `None` 说明这一轮
        // 已经收尾，那不是「有人看着」，把上限往后推只会拖住一个早该结束的轮。
        pulse.touch();
        Some(frames)
    }

    fn send(&self, conversation_id: &str, cmd: ChatControl) -> bool {
        let map = self.inner.lock().unwrap();
        map.get(conversation_id)
            .is_some_and(|entry| entry.tx.try_send(cmd).is_ok())
    }
}

/// 注册表条目的生命周期守卫 —— 随 run 任务 drop 时移除。
///
/// 只在条目**仍属于本次注册**（token 相同）时移除：同会话两代条目可能短暂并存
/// （顶替形态的注册），旧守卫不得删掉新条目，否则新的运行会失去控制端。
pub struct ChatRunGuard {
    inner: Registry,
    conversation_id: String,
    token: u64,
}

impl Drop for ChatRunGuard {
    fn drop(&mut self) {
        let mut map = self.inner.lock().unwrap();
        if map
            .get(&self.conversation_id)
            .is_some_and(|e| e.token == self.token)
        {
            map.remove(&self.conversation_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn register_is_exclusive_and_guard_cleans_up() {
        let registry = ChatActiveRuns::new();
        let (_rx, guard) = registry.register("c1");
        assert!(registry.pause("c1"), "已注册条目可接收控制");

        drop(guard);
        assert!(!registry.pause("c1"), "守卫 drop 清理条目");
        assert!(!registry.pause("c2"), "其他会话不受影响");
    }

    #[tokio::test]
    async fn try_register_refuses_a_live_run() {
        let registry = ChatActiveRuns::new();
        let first = registry.try_register("c1").expect("空闲会话可注册");
        assert!(registry.is_active("c1"));

        assert!(registry.try_register("c1").is_none(), "在途运行不得被顶替");

        drop(first);
        assert!(!registry.is_active("c1"), "守卫 drop 后不再算在途");
        assert!(registry.try_register("c1").is_some(), "清理后可再注册");
    }

    #[tokio::test]
    async fn is_active_needs_a_live_control_channel() {
        let registry = ChatActiveRuns::new();
        let (rx, _guard) = registry.register("c1");
        assert!(registry.is_active("c1"));

        drop(rx);
        assert!(!registry.is_active("c1"), "接收端已 drop 的运行不算在途");
    }

    #[tokio::test]
    async fn a_dead_entry_does_not_block_the_next_run() {
        let registry = ChatActiveRuns::new();
        let (rx, guard) = registry.register("c1");
        drop(rx);
        assert!(!registry.is_active("c1"), "接收端已 drop 的运行不算在途");

        let next = registry.try_register("c1");
        assert!(next.is_some(), "死条目不得让会话一直忙");

        // 旧守卫 drop 时 token 已不匹配：不得删掉新条目。
        drop(guard);
        assert!(registry.is_active("c1"), "旧守卫不得误删新条目");
    }

    #[tokio::test]
    async fn user_register_supersedes_an_unowned_run() {
        let registry = ChatActiveRuns::new();
        let mut wake = registry.try_register("c1").expect("空闲会话可注册");
        assert!(registry.is_active("c1"), "唤醒侧持有条目期间算在途");

        let (_rx, _guard) = registry.register("c1");
        assert_eq!(
            wake.control_rx.recv().await,
            None,
            "用户侧顶替唤醒侧后旧通道关闭"
        );
    }

    #[tokio::test]
    async fn cancel_all_for_shutdown_reaches_every_live_entry() {
        let registry = ChatActiveRuns::new();
        assert!(
            registry.cancel_all_for_shutdown().is_empty(),
            "空表投递空表"
        );

        let (mut rx_a, _guard_a) = registry.register("c1");
        let (mut rx_b, _guard_b) = registry.register("c2");
        // 死条目（接收端已 drop）不算投递成功，否则停机等待会被一个幽灵条目卡住。
        let (rx_dead, _guard_dead) = registry.register("c3");
        drop(rx_dead);

        let mut delivered = registry.cancel_all_for_shutdown();
        delivered.sort();
        assert_eq!(
            delivered,
            vec!["c1".to_string(), "c2".to_string()],
            "返回的必须是真正收到命令的会话 id（改写措辞要用它逐个查库）"
        );
        assert_eq!(rx_a.recv().await, Some(ChatControl::Shutdown));
        assert_eq!(rx_b.recv().await, Some(ChatControl::Shutdown));
        assert_eq!(registry.active_count(), 2);
    }

    #[tokio::test]
    async fn active_count_tracks_live_entries_only() {
        let registry = ChatActiveRuns::new();
        assert_eq!(registry.active_count(), 0);

        let (rx, guard) = registry.register("c1");
        assert_eq!(registry.active_count(), 1);

        drop(rx);
        assert_eq!(registry.active_count(), 0, "接收端已 drop 的条目不算在途");

        drop(guard);
        assert_eq!(registry.active_count(), 0);
    }

    #[tokio::test]
    async fn pause_and_resume_deliver_commands() {
        let registry = ChatActiveRuns::new();
        let (mut rx, _guard) = registry.register("c1");

        assert!(!registry.pause("c2"), "无 run 时暂停失败");

        assert!(registry.pause("c1"));
        assert_eq!(rx.recv().await, Some(ChatControl::Pause));
        assert!(registry.resume("c1"));
        assert_eq!(rx.recv().await, Some(ChatControl::Resume));
    }

    #[tokio::test]
    async fn steer_reaches_the_running_turn() {
        let registry = ChatActiveRuns::new();

        assert!(
            !registry.steer("c2", Content::Text("插一句".to_string())),
            "无在途轮时注入失败（调用方据此回退成普通发送）"
        );

        let (mut rx, _guard) = registry.register("c1");
        assert!(registry.steer("c1", Content::Text("插一句".to_string())));
        match rx.recv().await {
            Some(ChatControl::Query(content)) => {
                assert_eq!(content, Content::Text("插一句".to_string()))
            }
            other => panic!("在途轮必须收到注入的内容，实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn re_register_supersedes_old_channel() {
        let registry = ChatActiveRuns::new();
        let (mut old_rx, _old_guard) = registry.register("c1");
        let (mut new_rx, _new_guard) = registry.register("c1");

        assert_eq!(old_rx.recv().await, None, "顶替后旧通道关闭");

        assert!(registry.pause("c1"), "控制落到新条目");
        assert_eq!(new_rx.recv().await, Some(ChatControl::Pause));
    }

    /// 注意力只由成功的 `attach` 记下：接上在途轮是一次注意力，轮已收尾时的
    /// `attach`（返回 `None`）不是。
    #[tokio::test]
    async fn only_a_successful_attach_counts_as_attention() {
        let registry = ChatActiveRuns::new();
        let reg = registry.try_register("c1").expect("空闲会话可注册");
        assert_eq!(reg.pulse.last_attention(), None, "刚注册时还没有人接手");

        let frames = registry.attach("c1").expect("在途轮可订阅");
        let after_attach = reg.pulse.last_attention().expect("接上在途轮必须记下时刻");
        drop(frames);

        Arc::clone(&reg.feed).finish();
        let before = reg.pulse.last_attention();
        assert!(registry.attach("c1").is_none(), "已收尾的轮不再接受订阅");
        assert_eq!(
            reg.pulse.last_attention(),
            before,
            "接不上就没有人看着，不得再续上限"
        );
        assert!(after_attach <= Instant::now());
    }

    /// 等待之前发生的 touch 不能被吞掉：run 任务可能正卡在 looper 事件上，
    /// 等它回到 `select!` 时那次注意力仍然要生效。
    #[tokio::test]
    async fn a_touch_before_waiting_is_not_lost() {
        let registry = ChatActiveRuns::new();
        let reg = registry.try_register("c1").expect("空闲会话可注册");

        reg.pulse.touch();
        tokio::time::timeout(Duration::from_millis(200), reg.pulse.touched())
            .await
            .expect("先前的 touch 必须能被等到");
    }

    /// 按代次取消只落在自己那一代上：同会话的下一轮是另一个代次，凭旧凭据取消不得
    /// 碰到它。
    ///
    /// 变异方法：去掉 `entry.token == token` 的比对 → 第二条「旧代次 no-op」变红，
    /// 用户那一轮会被上一代的任务取消掉。
    #[tokio::test]
    async fn cancel_generation_only_reaches_the_matching_generation() {
        let registry = ChatActiveRuns::new();
        let mut run = registry.try_register("c1").expect("空闲会话可注册");
        let token = run.guard.token;

        assert!(
            !registry.cancel_generation("c2", token),
            "别的会话不得被这一代命中"
        );
        assert!(
            !registry.cancel_generation("c1", token + 1),
            "代次不匹配是 no-op"
        );
        assert!(run.control_rx.try_recv().is_err(), "no-op 不得投递任何命令");

        assert!(
            registry.cancel_generation("c1", token),
            "命中的代次收到取消"
        );
        assert_eq!(run.control_rx.recv().await, Some(ChatControl::Cancel));

        // 这一轮结束后用户起了新的一轮：旧代次彻底失效。
        drop(run);
        let mut next = registry.try_register("c1").expect("前一轮结束后可再注册");
        assert!(
            !registry.cancel_generation("c1", token),
            "旧代次不得碰新条目"
        );
        assert!(next.control_rx.try_recv().is_err());
        assert_ne!(next.guard.token, token, "新一代必须是另一个代次");
        assert!(
            registry.cancel_generation("c1", next.guard.token),
            "新条目自己的代次能命中它"
        );
        assert_eq!(next.control_rx.recv().await, Some(ChatControl::Cancel));
    }

    #[tokio::test]
    async fn stale_guard_does_not_remove_new_entry() {
        let registry = ChatActiveRuns::new();
        let (_old_rx, old_guard) = registry.register("c1");
        let (mut new_rx, _new_guard) = registry.register("c1");

        drop(old_guard);
        assert!(registry.resume("c1"), "旧守卫不得删除新条目");
        assert_eq!(new_rx.recv().await, Some(ChatControl::Resume));
    }
}
