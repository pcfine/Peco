//! 空间空闲回收：判定输入取自库与运行注册表，关闭走正常关闭语义（不 cancel 任何轮）。
//!
//! 阈值与折算口径由 `space::reaper` 的纯函数单测覆盖；这里只验「SQL 算出的静默时长
//! 对不对」与「关闭真的落库、实例真的析构」。

mod support;

use std::sync::Arc;

use peco_daemon::chat::{ChatActiveRuns, RunLimits};
use peco_daemon::db::conversations;
use peco_daemon::space::bootstrap::bootstrap_peco;
use peco_daemon::space::peco::PecoIdentity;
use peco_daemon::wake::deliver::WakeDelivery;
use peco_daemon::wake::pump::WakePump;
use serde_json::Value;
use support::upstream::{FakeUpstream, Reply};
use support::{TestEnv, fixture, install_team, new_env};

/// 建出一个打开着的空间；团队目录空着即可 —— 回收只关心空间本身。
async fn open_space(env: &TestEnv, name: &str) -> String {
    env.open_space(name, "research").await
}

/// 把「最近一次工作事件」推到 `minutes` 分钟之前。
///
/// `created_at` 一并推：静默时长取的是全部时间戳的 `MAX`，而刚建出来的空间行
/// `created_at` 就是「现在」，只改 `last_opened_at` 等于什么都没改。
async fn backdate(env: &TestEnv, ws_id: &str, minutes: i64) {
    let offset = format!("-{minutes} minutes");
    sqlx::query(
        "UPDATE workspaces SET last_opened_at = datetime('now', ?1), \
         created_at = datetime('now', ?1) WHERE id = ?2",
    )
    .bind(&offset)
    .bind(ws_id)
    .execute(&env.pool)
    .await
    .unwrap();
}

async fn closed_at(env: &TestEnv, ws_id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT closed_at FROM workspaces WHERE id = ?")
        .bind(ws_id)
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

/// 播一行台账：`created_at` 放在 `minutes` 分钟之前，`last_opened_at` 不会再盖过它。
async fn seed_dispatch(
    env: &TestEnv,
    task_id: &str,
    origin_ws_id: &str,
    target_ws_id: &str,
    task_state: &str,
    wake_state: &str,
    minutes: i64,
) {
    sqlx::query(
        "INSERT INTO d_dispatches (id, task_id, target_ws_id, target_work_dir, target_team_id, \
         origin_ws_id, agent_name, origin_kind, task_state, wake_state, result_digest, created_at) \
         VALUES (?, ?, ?, '/tmp/work', 'research', ?, '@master', 'run_machine_task', ?, ?, \
         '重构完成，12 个测试通过', datetime('now', ?))",
    )
    .bind(format!("d_{task_id}"))
    .bind(task_id)
    .bind(target_ws_id)
    .bind(origin_ws_id)
    .bind(task_state)
    .bind(wake_state)
    .bind(format!("-{minutes} minutes"))
    .execute(&env.pool)
    .await
    .unwrap();
}

// ============================================================================
// 只索引、没打开的空间不进判定
// ============================================================================

/// `closed_at IS NULL` 不等于这里有实例：daemon 刚重启时每一行都是空的，去关一个
/// 不存在的实例只会白写 `closed_at` 并污染审计。
///
/// 变异方法：删掉 `reap_once` 里 `if !close::is_open(&self.hub, row) { continue; }`
/// ⇒ 这一行进了判定、判定结果又是「该关」，`scanned` / `closed` / `closed_at`
/// 三条断言全红。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_that_was_only_indexed_is_not_reaped() {
    let env = new_env(&["research"]).await;
    // 只建索引行，不打开实例 —— 这正是 daemon 重启后的形态。
    let ws_id = env
        .resolve(&env.work_dir("alpha"), "research")
        .await
        .expect("索引应能建出空间行");
    assert!(!env.is_open(&ws_id).await, "夹具里这个空间必须没被打开过");
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    backdate(&env, &ws_id, 31).await;

    let report = reaper.reap_once().await;
    assert_eq!(report.scanned, 0, "没有实例的空间不该进判定：{report:?}");
    assert_eq!(report.closed, 0, "更不该去关它：{report:?}");
    assert_eq!(
        closed_at(&env, &ws_id).await,
        None,
        "不得给没打开过的空间写 closed_at（审计里会凭空多出一次关闭）"
    );
}

// ============================================================================
// B1：没有活的打开空间，30 分钟一到按正常关闭关闭
// ============================================================================

/// 需求 1。反例同在一条用例里：只静了 29 分钟必须留着（比较是 `>=`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b1_a_space_idle_for_thirty_minutes_is_closed() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));

    backdate(&env, &ws_id, 29).await;
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "29 分钟不该关：{report:?}");
    assert_eq!(report.skipped_activity, 1, "{report:?}");
    assert!(env.is_open(&ws_id).await, "反例里空间必须还开着");

    backdate(&env, &ws_id, 31).await;
    let report = reaper.reap_once().await;
    assert_eq!(report.scanned, 1, "只该扫到这一个打开着的空间：{report:?}");
    assert_eq!(report.closed, 1, "{report:?}");
    assert!(!env.is_open(&ws_id).await, "关闭要真的析构实例");
    assert!(
        closed_at(&env, &ws_id).await.is_some(),
        "关闭要落 closed_at（正常关闭语义，不是 cancel 一轮）"
    );
}

/// 静默时长的读模型要覆盖「空间里有消息」这一路：一条 5 分钟前的消息就是最近
/// 一次工作事件，哪怕这个空间是三小时前打开的。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b1_a_recent_message_keeps_the_space_awake() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    let (conversation_id, _) = conversations::ensure_space_session(&env.pool, &ws_id, "@master")
        .await
        .unwrap();
    backdate(&env, &ws_id, 180).await;
    sqlx::query(
        "INSERT INTO messages (id, conversation_id, role, content, created_at) \
         VALUES ('m1', ?, 'user', '在吗', datetime('now', '-5 minutes'))",
    )
    .bind(&conversation_id)
    .execute(&env.pool)
    .await
    .unwrap();

    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "5 分钟前刚有消息：{report:?}");
    assert!(env.is_open(&ws_id).await);

    // 把那条消息也推到过去：同一空间就该关 —— 证明上一拍确实是被它挡住的。
    sqlx::query("UPDATE messages SET created_at = datetime('now', '-190 minutes') WHERE id = 'm1'")
        .execute(&env.pool)
        .await
        .unwrap();
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 1, "{report:?}");
}

/// 台账行的 `created_at` / `terminal_at` 也必须是计时来源：只有这两列记得住「这个
/// 空间上一次因为派发被碰过」。少一路，一个刚收到任务的空间会在 30 分钟门槛上被
/// 判空闲关掉 —— 任务结果还没投递出去。
///
/// 变异方法：从 `SILENT_SECONDS_SQL` 删掉 `created_at` 那一路 ⇒ 第一段断言变红；
/// 删掉 `terminal_at` 那一路 ⇒ 第二段断言变红。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b1_a_recent_ledger_timestamp_keeps_the_space_awake() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    sqlx::query(
        "INSERT INTO d_dispatches (id, task_id, target_ws_id, target_work_dir, target_team_id, \
         origin_ws_id, agent_name, origin_kind, task_state, wake_state, result_digest, \
         created_at, delivered_at, terminal_at) \
         VALUES ('d_t-clock', 't-clock', 'ws_elsewhere', '/tmp/work', 'research', ?, '@master', \
         'run_machine_task', 'completed', 'delivered', '重构完成，12 个测试通过', \
         datetime('now'), datetime('now', '-190 minutes'), datetime('now', '-190 minutes'))",
    )
    .bind(&ws_id)
    .execute(&env.pool)
    .await
    .unwrap();
    backdate(&env, &ws_id, 180).await;

    // 台账行的 created_at 是唯一近期时间戳：不关。
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "台账刚写：{report:?}");
    assert!(env.is_open(&ws_id).await);

    // created_at 推到过去，terminal_at 换成现在：另一路同样要算数。
    sqlx::query(
        "UPDATE d_dispatches SET created_at = datetime('now', '-190 minutes'), \
         terminal_at = datetime('now') WHERE id = 'd_t-clock'",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "台账刚终态：{report:?}");
    assert!(env.is_open(&ws_id).await);

    // 两路都推到 31 分钟之前：关。
    sqlx::query(
        "UPDATE d_dispatches SET terminal_at = datetime('now', '-31 minutes') \
         WHERE id = 'd_t-clock'",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 1, "台账两路都过期了：{report:?}");
    assert!(!env.is_open(&ws_id).await);
}

// ============================================================================
// B2：还有任务会投进来，宽限到 2 小时；行终态后阈值回落到 30 分钟
// ============================================================================

/// 需求 2 的门槛。台账行的 `origin_ws_id` 就是投递目标（不是 `target_ws_id`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b2_a_space_waiting_for_delivery_gets_two_hours() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    seed_dispatch(
        &env,
        "t-waiting",
        &ws_id,
        "ws_elsewhere",
        "working",
        "awaiting",
        200,
    )
    .await;

    // 宽限期内（119 分钟）：连扫两轮都不该关，否则等于「每 tick 重新计时」。
    backdate(&env, &ws_id, 119).await;
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "宽限期内的判定错了一格：{report:?}");
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "多扫一轮不该改变结论：{report:?}");
    assert!(env.is_open(&ws_id).await);

    // 宽限期到（121 分钟）：关。
    backdate(&env, &ws_id, 121).await;
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 1, "{report:?}");
    assert!(!env.is_open(&ws_id).await);
}

/// 需求 2 的第 7 格：`awaiting_delivery` 归零不是「重新计时」，而是阈值从严。
///
/// 静默时长一直是 200 分钟，只有台账行的唤醒态变了；若把归零做成重新计 30 分钟，
/// 这里就不会关。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b2_a_delivered_row_falls_back_to_the_thirty_minute_threshold() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    seed_dispatch(
        &env,
        "t-delivered",
        &ws_id,
        "ws_elsewhere",
        "working",
        "awaiting",
        200,
    )
    .await;

    backdate(&env, &ws_id, 200).await;
    // 200 分钟 > 2 小时，这一拍本来就该关；先把它做成「刚送达」再看回落。
    sqlx::query(
        "UPDATE d_dispatches SET wake_state = 'delivered', delivered_at = datetime('now', ?) \
         WHERE task_id = 't-delivered'",
    )
    .bind("-31 minutes")
    .execute(&env.pool)
    .await
    .unwrap();

    let report = reaper.reap_once().await;
    assert_eq!(
        report.closed, 1,
        "送达之后阈值回落到 30 分钟，静默 31 分钟就该关：{report:?}"
    );
    assert!(!env.is_open(&ws_id).await);
}

/// 需求 2 的另一半（既有行为锁）：台账投递时空间没开会自动打开。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b2_a_delivery_reopens_a_closed_space() {
    let env = new_env(&["research"]).await;
    let upstream =
        FakeUpstream::start(|_: Value| std::future::ready(Reply::Text("收到，我去核对".into())))
            .await;
    install_team(
        &env,
        "research",
        &upstream,
        &[fixture("@master", "master", &[])],
    );
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));

    // 三小时没动过，且有一行等着投递：这一拍会把它关掉。
    seed_dispatch(
        &env,
        "t-reopen",
        &ws_id,
        "ws_elsewhere",
        "completed",
        "pending",
        200,
    )
    .await;
    backdate(&env, &ws_id, 200).await;
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 1, "{report:?}");
    assert!(!env.is_open(&ws_id).await);

    let peco = Arc::new(PecoIdentity {
        ws_id: ws_id.clone(),
        work_dir: env.work_dir_of(&ws_id).await,
        team_id: "research".to_string(),
        from_marker: true,
    });
    let pump = Arc::new(WakePump::new(env.pool.clone(), peco, env.shutdown.clone()));
    pump.attach_delivery(Arc::new(WakeDelivery::new(
        env.pool.clone(),
        env.spaces(),
        Arc::new(ChatActiveRuns::new()),
        Arc::downgrade(&env.env),
        RunLimits::default(),
    )));
    pump.tick().await;

    assert!(
        env.is_open(&ws_id).await,
        "投递遇到关着的空间必须自己打开（既有行为）"
    );
    let wake_state: String =
        sqlx::query_scalar("SELECT wake_state FROM d_dispatches WHERE task_id = 't-reopen'")
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert_eq!(wake_state, "delivered");
}

// ============================================================================
// B3：有活在跑时永不关（G1 在途轮 / G2 在飞台账）
// ============================================================================

/// 需求 3 的 G1。会话是 `scope='space'`（唤醒轮的落点）：只按 agent 会话列举的实现
/// 会漏掉它，于是这条用例会红。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b3_a_live_turn_keeps_the_space_open() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let runs = Arc::new(ChatActiveRuns::new());
    let (conversation_id, created) =
        conversations::ensure_space_session(&env.pool, &ws_id, "@master")
            .await
            .unwrap();
    assert!(created);
    let (_control, guard) = runs.register(&conversation_id);
    assert!(runs.is_active(&conversation_id));
    let reaper = env.reaper(&runs);

    backdate(&env, &ws_id, 300).await;
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "有轮在跑就不许关：{report:?}");
    assert_eq!(report.skipped_inflight, 1, "{report:?}");
    assert!(env.is_open(&ws_id).await);

    // 一轮跑完（守卫 drop）：同一个空间立刻该关 —— 证明上面的跳过来自 G1 而非别的。
    drop(guard);
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 1, "{report:?}");
    assert!(!env.is_open(&ws_id).await);
}

/// 需求 3 的 G2：`input_required` 也算在飞（等用户输入，不是终态）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b3_an_inflight_ledger_keeps_the_space_open() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    seed_dispatch(
        &env,
        "t-waiting-input",
        "ws_elsewhere",
        &ws_id,
        "input_required",
        "skipped",
        400,
    )
    .await;

    backdate(&env, &ws_id, 400).await;
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "本空间有在飞台账就不许关：{report:?}");
    assert_eq!(report.skipped_inflight, 1, "{report:?}");
    assert!(env.is_open(&ws_id).await);
}

// ============================================================================
// B6：与停机不抢目录
// ============================================================================

/// 需求 1 与停机的交界：闩一置位，回收器的这一拍整体让给 `drain`。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b6_a_set_latch_stops_the_tick() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));

    backdate(&env, &ws_id, 31).await;
    env.shutdown.cancel();
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "闩已置位就不该再关：{report:?}");
    assert_eq!(report.scanned, 0, "整拍早退，连扫都不扫：{report:?}");
    assert!(env.is_open(&ws_id).await, "关闭由 drain 负责");
}

/// `stop()` 必须能收敛：停机序列在 `close_open_spaces` 之前等它，等不到就是整条
/// 序列超预算退出。
///
/// 变异方法：`spawn` 的停机分支改成「丢掉内层句柄直接 return」再把这句 await 换成
/// 等待内层任务 ⇒ 这里仍会返回，故本用例钉的是「能收敛」，不钉「等到了谁」；
/// 若 `run` 的循环不 select 停机闩，则这一等会到超时，本用例变红。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_joins_the_loop_after_the_latch() {
    let env = new_env(&["research"]).await;
    open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    reaper.spawn();
    // 让监督任务先真的把内层循环拉起来。
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    env.shutdown.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), reaper.stop())
        .await
        .expect("停机后 stop() 必须在限时内返回");
}

/// 关闭与 `drain` 的次序无关：闩先置位时回收器整拍让路，随后由 drain 拆掉实例。
///
/// 注意 drain 关完会关库：之后的判据只能走实例表，读库要另开连接。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b6_the_reaper_and_the_drain_converge_without_fighting() {
    let env = new_env(&["research"]).await;
    let ws_id = open_space(&env, "alpha").await;
    let work_dir = env.work_dir_of(&ws_id).await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    let state = env.app_state();

    backdate(&env, &ws_id, 31).await;
    env.shutdown.cancel();
    let report = reaper.reap_once().await;
    assert_eq!(report.closed, 0, "闩已置位，这一拍不许动手：{report:?}");

    peco_daemon::shutdown::drain(&state).await;
    assert!(!env.hub.is_open(&work_dir), "drain 必须拆掉这个实例");
}

/// 对照组：同拍的普通空间必须照常被关掉，否则「一律不关」的实现也通过。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reserved_peco_space_is_never_reaped() {
    let env = new_env(&["research"]).await;
    bootstrap_peco(&env.env).await;
    let peco_ws = env.env.peco.ws_id.clone();
    assert_eq!(peco_ws, "ws_peco", "引导写下的 marker 必须派生出保留 id");
    assert!(env.is_open(&peco_ws).await, "引导必须把 Peco 空间打开");

    let normal = open_space(&env, "alpha").await;
    let reaper = env.reaper(&Arc::new(ChatActiveRuns::new()));
    backdate(&env, &peco_ws, 31).await;
    backdate(&env, &normal, 31).await;

    let report = reaper.reap_once().await;
    assert_eq!(report.skipped_reserved, 1, "保留空间按身份跳过：{report:?}");
    assert_eq!(report.scanned, 1, "只有对照组进了判定：{report:?}");
    assert_eq!(report.closed, 1, "对照组必须照常被关：{report:?}");

    assert!(
        closed_at(&env, &normal).await.is_some(),
        "对照组要真的落 closed_at"
    );
    assert!(!env.is_open(&normal).await, "对照组要真的析构实例");
    assert!(env.is_open(&peco_ws).await, "保留空间实例必须还活着");
    assert_eq!(
        closed_at(&env, &peco_ws).await,
        None,
        "回收器不得给保留空间写 closed_at"
    );
}
