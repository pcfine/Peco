//! 空间空闲回收：判定「这个空间还有没有活」，够格就按正常关闭语义关掉它。
//!
//! 判定只看 [`IdleFacts`]：它没有「观众 / 订阅者」这一类字段，因此「WebUI 是否还
//! 开着这一页」在编译期就进不了任何关闭决策。这是需求边界，不是约定。
//!
//! 豁免是遍历期策略（`reap_once` 决定谁进得了判定），`evaluate` 只认活动量。

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use peco_core::tools::WorkspaceHub;
use sqlx::SqlitePool;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::chat::active::ChatActiveRuns;
use crate::db::{conversations, dispatches, workspaces};
use crate::error::DaemonError;
use crate::shutdown::Shutdown;
use crate::space::SpaceEnv;
use crate::space::close::{self, close_workspace};

/// 没有活的空间空闲这么久就关。
pub const IDLE_CLOSE: Duration = Duration::from_secs(30 * 60);

/// 还有任务会投进来时放宽到 2 小时。
///
/// 与 `schedule::MAX_RUN` 数值相同但意义不同：那个是「掐一轮」的上限，这个是
/// 「关一个空间」的门槛。合成一份让改一处动两处，故各自独立定义。
pub const AWAITING_DELIVERY_IDLE: Duration = Duration::from_secs(2 * 60 * 60);

/// 一轮扫描的间隔。
pub const REAPER_TICK: Duration = Duration::from_secs(60);

/// 循环意外退出后的重启退避；与调度器同一套监督手法。
const RESTART_BACKOFF: Duration = Duration::from_secs(1);
const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// 关空间的全部输入。
pub struct IdleFacts {
    /// 距最近一次工作事件的时长；由 SQL 里的库时钟算出，不来自进程内计时器。
    pub silent: Duration,
    /// G1：该空间任一会话有在途轮。
    pub live_turns: bool,
    /// G2：`target_ws_id = 该空间` 的在飞台账数（与关闭门槛同源口径）。
    pub inflight_tasks: i64,
    /// 将投递到该空间的行数（`origin_ws_id = 该空间`、唤醒还没到终局）。
    pub awaiting_delivery: i64,
}

impl IdleFacts {
    /// 「有活」= G1 或 G2 成立。这是判定里唯一与时钟无关的那一半，两者优先于
    /// 一切计时：只要空间里真的在干活，就不存在「关掉它」这个选项。
    fn has_work(&self) -> bool {
        self.live_turns || self.inflight_tasks > 0
    }
}

/// 阈值。只由常量构造；测试直接给任意 `Duration`。
#[derive(Debug, Clone, Copy)]
pub struct IdlePolicy {
    pub idle: Duration,
    pub awaiting_delivery: Duration,
}

impl Default for IdlePolicy {
    fn default() -> Self {
        Self {
            idle: IDLE_CLOSE,
            awaiting_delivery: AWAITING_DELIVERY_IDLE,
        }
    }
}

/// 一个空间的处置结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Keep,
    Close {
        silent: Duration,
        threshold: Duration,
        awaiting_delivery: i64,
    },
}

/// 纯判定：无 IO、无时钟。`silent` 由调用方用库时钟算好，故单测不必注入 now。
pub fn evaluate(facts: &IdleFacts, policy: &IdlePolicy) -> Verdict {
    if facts.has_work() {
        return Verdict::Keep;
    }
    // 还有任务会投进来就换用宽限阈值。这里换的是阈值，不是计时起点：
    // `awaiting_delivery` 归零后 `silent` 仍是同一个值，于是立刻回到 30 分钟门槛
    // （真值表第 7 行）—— 若把它做成「归零则重新计时」，任务刚处理完的空间会多挂
    // 半小时到一小时半。
    let (threshold, awaiting_delivery) = if facts.awaiting_delivery > 0 {
        (policy.awaiting_delivery, facts.awaiting_delivery)
    } else {
        (policy.idle, 0)
    };
    if facts.silent >= threshold {
        Verdict::Close {
            silent: facts.silent,
            threshold,
            awaiting_delivery,
        }
    } else {
        Verdict::Keep
    }
}

/// 一个 tick 的结果。每个空间落进其中一格，便于用例从计数上断言。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReapReport {
    /// 本进程真的打开着、因而被判定过的空间数。
    pub scanned: usize,
    pub closed: usize,
    /// 因 G1/G2（或关闭时的在飞台账）而跳过的空间数。
    pub skipped_inflight: usize,
    /// 因静默时长没到点（或确认期里又动了）而跳过的空间数。
    pub skipped_activity: usize,
    /// 因是保留空间、按身份就不进判定的空间数。
    pub skipped_reserved: usize,
}

/// 惰性关闭的判定与执行。
///
/// 只有 `AppState` 持有它：它不对外提供任何接口，关闭空间的三条入口仍是用户
/// `POST /close`、停机 `drain` 与这里的 tick。
pub struct SpaceReaper {
    pool: SqlitePool,
    hub: Arc<WorkspaceHub>,
    /// 只持弱引用：与 [`crate::schedule::scheduler::Scheduler`] 同理，
    /// `reaper → env → hub → 实例 → 工具` 若成强引用，关掉的空间会随回收器留在内存里。
    env: Weak<SpaceEnv>,
    chat_runs: Arc<ChatActiveRuns>,
    shutdown: Shutdown,
    policy: IdlePolicy,
    /// `Mutex` 是因为 `spawn` 拿 `&Arc<Self>`，而 `stop` 要移出句柄。
    task: Mutex<Option<JoinHandle<()>>>,
}

impl SpaceReaper {
    pub fn new(
        pool: SqlitePool,
        hub: Arc<WorkspaceHub>,
        env: Weak<SpaceEnv>,
        chat_runs: Arc<ChatActiveRuns>,
        shutdown: Shutdown,
    ) -> Self {
        Self {
            pool,
            hub,
            env,
            chat_runs,
            shutdown,
            policy: IdlePolicy::default(),
            task: Mutex::new(None),
        }
    }

    /// 起后台循环；调用即返回。
    ///
    /// 停机分支**先等这一拍结束**再返回：`tokio::spawn` 出的 `run` 被 drop 掉句柄
    /// 只是脱管，任务照旧跑完手里的 `reap_once`，与随后的 `drain` 抢同一个目录。
    pub fn spawn(self: &Arc<Self>) {
        let reaper = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut backoff = RESTART_BACKOFF;
            loop {
                let mut inner = tokio::spawn(Arc::clone(&reaper).run());
                let outcome = tokio::select! {
                    _ = reaper.shutdown.cancelled() => {
                        let _ = inner.await;
                        return;
                    }
                    outcome = &mut inner => outcome,
                };
                // 停机时 `run` 正常返回不是故障：不判一下 journal 里会留一句「正在重启它」。
                if reaper.shutdown.is_cancelled() {
                    return;
                }
                match outcome {
                    Ok(()) => warn!("space reaper loop returned; restarting it"),
                    Err(e) => warn!(error = %e, "space reaper loop died; restarting it"),
                }
                tokio::select! {
                    _ = reaper.shutdown.cancelled() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
            }
        });
        *self.task.lock().unwrap() = Some(task);
    }

    /// 停机：等监督任务退出。调用前闩应已置位，否则这个 tick 会等到下一次睡眠结束。
    pub async fn stop(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// 循环体：**先睡再 tick**。
    ///
    /// 启动时只有 Peco 空间是打开的，而它的 `last_opened_at` 刚被写入 —— 立即扫一遍
    /// 没有任何可判的东西，只会与启动对账的查询挤在一起。
    async fn run(self: Arc<Self>) {
        info!(tick_secs = REAPER_TICK.as_secs(), "space reaper started");
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = tokio::time::sleep(REAPER_TICK) => {}
            }
            self.reap_once().await;
        }
    }

    /// 一个 tick：遍历 → 判定 → 确认 → 关闭。
    pub async fn reap_once(&self) -> ReapReport {
        let mut report = ReapReport::default();
        // 闩置位之后 `drain` 负责关掉所有打开的空间：这时再动手只会从它手里抢同一个
        // 目录，换回一个 Busy。
        if self.shutdown.is_cancelled() {
            return report;
        }
        let Some(env) = self.env.upgrade() else {
            // 环境已析构（进程收尾）：判定没依据，也就不关。
            return report;
        };
        let rows = match workspaces::list(&self.pool).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(error = %e, "cannot enumerate the spaces to reap");
                return report;
            }
        };

        for row in &rows {
            // 只处理本进程真的打开着的实例：`closed_at IS NULL` 不等于这里有实例
            // （daemon 刚重启时每一行都是空的），去关一个不存在的实例只会白写
            // `closed_at` 并污染审计。与 drain 的 close_open_spaces 同一判据。
            if !close::is_open(&self.hub, row) {
                continue;
            }
            // 真正的守卫在 `close_workspace`：这里 skip 只为不把它计进 `scanned`，也不让它每拍刷 `warn!`。
            if env.peco.is_peco_space(&row.id) {
                report.skipped_reserved += 1;
                debug!(
                    ws_id = row.id.as_str(),
                    reason = "reserved_space",
                    "space skipped by the reaper"
                );
                continue;
            }
            report.scanned += 1;
            let ws_id = row.id.as_str();

            let facts = match self.facts(&env, ws_id).await {
                Ok(facts) => facts,
                Err(e) => {
                    warn!(ws_id, error = %e, "cannot read the idle facts");
                    continue;
                }
            };
            if facts.has_work() {
                report.skipped_inflight += 1;
                debug!(
                    ws_id,
                    live_turns = facts.live_turns,
                    inflight_tasks = facts.inflight_tasks,
                    "space has work in flight; keeping it"
                );
                continue;
            }
            if evaluate(&facts, &self.policy) == Verdict::Keep {
                report.skipped_activity += 1;
                debug!(
                    ws_id,
                    silent_secs = facts.silent.as_secs(),
                    "space is not idle long enough; keeping it"
                );
                continue;
            }

            // 确认期：注册表在内存、`closed_at` 在库里，两者不在同一个原子域，所以
            // 「判定过了」与「真的关掉」之间有一个窗口。用户动作的第一步是写
            // `last_opened_at`（发消息与投递都会先自动打开空间），因此关之前再读一次
            // facts 就能看见刚刚发生的事，残余窗口被压到一次查询的宽度；代价是用户
            // 恰在这一瞬发消息会收到一次 `SpaceNotOpen`，重发即可。
            let confirmed = match self.facts(&env, ws_id).await {
                Ok(facts) => facts,
                Err(e) => {
                    warn!(ws_id, error = %e, "cannot confirm the idle facts");
                    continue;
                }
            };
            let Verdict::Close {
                silent,
                threshold,
                awaiting_delivery,
            } = evaluate(&confirmed, &self.policy)
            else {
                report.skipped_activity += 1;
                debug!(ws_id, "space has activity again; keeping it");
                continue;
            };

            // 关闭前再看一眼闩：置位之后整 tick 让给 drain。
            if self.shutdown.is_cancelled() {
                return report;
            }
            // 绝不 force：`force` 会把在飞台账 `orphan` 化，那是人主动做的决定，
            // 自动关闭遇到在飞台账只有跳过一条路。
            match close_workspace(&env, &self.hub, ws_id, false).await {
                Ok(_) => {
                    info!(
                        ws_id,
                        reason = if awaiting_delivery > 0 {
                            "awaiting_delivery_2h"
                        } else {
                            "idle_30m"
                        },
                        silent_secs = silent.as_secs(),
                        threshold_secs = threshold.as_secs(),
                        awaiting_delivery,
                        "space closed after idle timeout"
                    );
                    report.closed += 1;
                }
                // 判定与关闭之间新落了在飞台账：下一 tick 再来。
                Err(DaemonError::InflightTasks { .. }) => {
                    report.skipped_inflight += 1;
                    debug!(ws_id, "space has inflight tasks; not closing it");
                }
                Err(e) => warn!(ws_id, error = %e, "cannot close the idle space"),
            }
        }
        report
    }

    /// 判定所需的全部事实。
    async fn facts(&self, env: &SpaceEnv, ws_id: &str) -> Result<IdleFacts, sqlx::Error> {
        Ok(IdleFacts {
            silent: self.silent(ws_id).await?,
            live_turns: self.has_live_turn(ws_id).await?,
            inflight_tasks: dispatches::inflight_counts(&self.pool, ws_id, &env.peco.ws_id)
                .await?
                .total(),
            awaiting_delivery: dispatches::count_awaiting_delivery(&self.pool, ws_id).await?,
        })
    }

    /// 静默时长 = 现在 − 最近一次工作事件。
    ///
    /// 不用进程内的活动计时器：那至少要在 5 个写入点 touch（打开、轮开始、轮结束、
    /// 台账创建、投递送达），漏一处就早关；而且进程一重启计数器清零，会把「这空间
    /// 已经静了两天」读成「刚活动过」。库推导不会漏 touch，只会漏计（`steer`、
    /// pause 这类不落带 `ws_id` 时间戳的动作），后果是 `silent` 偏大 —— 只会早关，
    /// 而早关是安全的：下一次投递或发消息会自动把空间打开。
    async fn silent(&self, ws_id: &str) -> Result<Duration, sqlx::Error> {
        let secs = sqlx::query_scalar::<_, Option<i64>>(SILENT_SECONDS_SQL)
            .bind(ws_id)
            .fetch_one(&self.pool)
            .await?;
        // 读不出来（行都消失了）与负数（时钟回拨）都按「刚活动」处理：判不出来就不关。
        Ok(Duration::from_secs(
            u64::try_from(secs.unwrap_or(0).max(0)).unwrap_or(0),
        ))
    }

    /// G1：该空间任一会话有在途轮。
    ///
    /// 不按 `scope` 选会话：唤醒轮跑在 `scope='space'` 的会话里，漏掉这一类就等于
    /// 漏掉一个正在干活的轮。暂停中的轮也算有活 —— 暂停若会自己到点取消，用户回来
    /// 看到的就是一句悄悄消失的对话。
    async fn has_live_turn(&self, ws_id: &str) -> Result<bool, sqlx::Error> {
        let ids = conversations::ids_by_workspace(&self.pool, ws_id).await?;
        Ok(ids.iter().any(|id| self.chat_runs.is_active(id)))
    }
}

/// 最近一次工作事件距今的秒数（单标量）。
///
/// 查询留在这里而不下沉到 `db/*`：它是这个策略自己的读模型（跨两张表、只有一个
/// 消费者），下沉会让 `db/workspaces.rs` 认识 `d_dispatches` 的投递口径。
///
/// 时间戳都是定宽的 `YYYY-MM-DD HH:MM:SS` UTC 文本，字典序即时序，故 `MAX` 直接
/// 给出最近一次事件；`julianday` 差值换成秒。`created_at` 那一路是兜底（该列恒非空）。
const SILENT_SECONDS_SQL: &str = "\
SELECT CAST((julianday('now') - julianday(MAX(ts))) * 86400 AS INTEGER) FROM (\
  SELECT last_opened_at AS ts FROM workspaces WHERE id = ?1 \
  UNION ALL SELECT created_at FROM workspaces WHERE id = ?1 \
  UNION ALL SELECT created_at FROM d_dispatches \
            WHERE origin_ws_id = ?1 OR target_ws_id = ?1 \
  UNION ALL SELECT terminal_at FROM d_dispatches \
            WHERE origin_ws_id = ?1 OR target_ws_id = ?1 \
  UNION ALL SELECT delivered_at FROM d_dispatches WHERE origin_ws_id = ?1 \
  UNION ALL SELECT m.created_at FROM messages m \
            JOIN conversations c ON c.id = m.conversation_id \
            WHERE c.workspace_id = ?1\
)";

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    fn policy() -> IdlePolicy {
        IdlePolicy::default()
    }

    fn facts(live_turns: bool, inflight_tasks: i64, awaiting: i64, silent: Duration) -> IdleFacts {
        IdleFacts {
            silent,
            live_turns,
            inflight_tasks,
            awaiting_delivery: awaiting,
        }
    }

    /// 真值表逐行：G1/G2 优先于一切计时，宽限期与 30 分钟门槛按 `>=` 关。
    #[test]
    fn the_truth_table_holds_row_by_row() {
        let p = policy();
        // 1：有轮在跑，永不关。
        assert_eq!(evaluate(&facts(true, 0, 0, 200 * MIN), &p), Verdict::Keep);
        // 2：本空间有在飞台账，永不关（哪怕还等着投递）。
        assert_eq!(evaluate(&facts(false, 1, 5, 200 * MIN), &p), Verdict::Keep);
        // 3：等着投递，宽限期内保留。
        assert_eq!(evaluate(&facts(false, 0, 1, 119 * MIN), &p), Verdict::Keep);
        // 4：等着投递，宽限期到。
        assert_eq!(
            evaluate(&facts(false, 0, 1, 121 * MIN), &p),
            Verdict::Close {
                silent: 121 * MIN,
                threshold: AWAITING_DELIVERY_IDLE,
                awaiting_delivery: 1,
            }
        );
        // 5：没有活，空闲未到点。
        assert_eq!(evaluate(&facts(false, 0, 0, 29 * MIN), &p), Verdict::Keep);
        // 6：没有活，空闲到点。
        assert_eq!(
            evaluate(&facts(false, 0, 0, 31 * MIN), &p),
            Verdict::Close {
                silent: 31 * MIN,
                threshold: IDLE_CLOSE,
                awaiting_delivery: 0,
            }
        );
        // 7：同一份静默时长下，等待投递的行刚送达（`awaiting_delivery` 归零）——
        // 阈值从严而不是重新计时，于是立刻落回 30 分钟门槛。
        assert_eq!(evaluate(&facts(false, 0, 1, 31 * MIN), &p), Verdict::Keep);
        assert_eq!(
            evaluate(&facts(false, 0, 0, 31 * MIN), &p),
            Verdict::Close {
                silent: 31 * MIN,
                threshold: IDLE_CLOSE,
                awaiting_delivery: 0,
            }
        );
    }

    /// `silent == threshold` 就关：比较是 `>=`，差一秒不关。
    #[test]
    fn both_thresholds_close_exactly_at_the_boundary() {
        let p = policy();
        assert_eq!(
            evaluate(&facts(false, 0, 0, IDLE_CLOSE), &p),
            Verdict::Close {
                silent: IDLE_CLOSE,
                threshold: IDLE_CLOSE,
                awaiting_delivery: 0,
            }
        );
        assert_eq!(
            evaluate(&facts(false, 0, 2, AWAITING_DELIVERY_IDLE), &p),
            Verdict::Close {
                silent: AWAITING_DELIVERY_IDLE,
                threshold: AWAITING_DELIVERY_IDLE,
                awaiting_delivery: 2,
            }
        );
        assert_eq!(
            evaluate(&facts(false, 0, 0, IDLE_CLOSE - Duration::from_secs(1)), &p),
            Verdict::Keep
        );
    }

    /// 护栏优先于计时：静默一百年也不关一个还有活的（或还在跑一轮的）空间。
    #[test]
    fn work_in_flight_beats_any_elapsed_time() {
        let p = policy();
        let century = Duration::from_secs(100 * 365 * 24 * 60 * 60);
        assert_eq!(evaluate(&facts(true, 0, 0, century), &p), Verdict::Keep);
        // G2 盖过 2 小时宽限：在飞台账比「等着投递」更硬。
        assert_eq!(evaluate(&facts(false, 1, 5, century), &p), Verdict::Keep);
    }

    /// 阈值可注入：判定不认常量，只认传进来的 `IdlePolicy`。
    #[test]
    fn the_policy_thresholds_are_the_only_numbers_that_matter() {
        let tight = IdlePolicy {
            idle: Duration::from_secs(1),
            awaiting_delivery: Duration::from_secs(2),
        };
        assert_eq!(
            evaluate(&facts(false, 0, 1, Duration::from_secs(2)), &tight),
            Verdict::Close {
                silent: Duration::from_secs(2),
                threshold: Duration::from_secs(2),
                awaiting_delivery: 1,
            }
        );
        assert_eq!(
            evaluate(&facts(false, 0, 0, Duration::from_secs(1)), &tight),
            Verdict::Close {
                silent: Duration::from_secs(1),
                threshold: Duration::from_secs(1),
                awaiting_delivery: 0,
            }
        );
    }
}
