//! 唤醒轮的上限到点：取消、收尾、成因改写与帧数，一条链路跑到底。
//!
//! 上限是注入的（[`RunLimits`]）：生产值是 90 分钟 + 30 分钟宽限，端到端等不到，
//! 于是「到点 → cancel → settle → relabel」这条链只有可注入才测得出来。起轮走的是
//! 唤醒投递这条真实入口，不是直接调 `spawn_run`。

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::Method;
use futures::StreamExt;
use peco_core::session::{MessageSource, SessionPersister};
use peco_daemon::chat::{ChatActiveRuns, RunLimits};
use peco_daemon::db::conversations;
use peco_daemon::session_store::SqliteSessionPersister;
use peco_daemon::space::peco::PecoIdentity;
use peco_daemon::state::AppState;
use peco_daemon::wake::deliver::WakeDelivery;
use peco_daemon::wake::pump::WakePump;
use serde_json::{Value, json};
use support::upstream::{FakeUpstream, Reply, model_of};
use support::{TestEnv, fixture, install_team, new_env, stream_in_space};
use tokio::sync::oneshot;

/// 上限到这之后的每一步的等待上限。夹具是本进程内的假上游，正常都在毫秒级；到点
/// 没有动静即失败，而不是让用例挂住。
const STEP_TIMEOUT: Duration = Duration::from_secs(15);

/// 上限写进历史的中断成因（与 `chat::run` 的 `WAKE_CAP_CANCEL_REASON` 同值）。
const CAP_REASON: &str = "wake turn run limit";

// ============================================================================
// 夹具
// ============================================================================

/// 假上游的「放行」闩：responder 在它上面等，测试决定何时返回。
type Gate = Arc<Mutex<Option<oneshot::Receiver<()>>>>;

fn gate() -> (Gate, oneshot::Sender<()>) {
    let (tx, rx) = oneshot::channel();
    (Arc::new(Mutex::new(Some(rx))), tx)
}

async fn wait_for_gate(gate: &Gate) {
    let rx = { gate.lock().unwrap().take() };
    if let Some(rx) = rx {
        let _ = rx.await;
    }
}

async fn peco_identity(env: &TestEnv, ws_id: &str) -> Arc<PecoIdentity> {
    Arc::new(PecoIdentity {
        ws_id: ws_id.to_string(),
        work_dir: env.work_dir_of(ws_id).await,
        team_id: "research".to_string(),
        from_marker: true,
    })
}

/// 播种一条待唤醒的台账行：发起方与落点都是这一个空间会话。
async fn seed_pending_for(env: &TestEnv, ws_id: &str, conversation_id: &str) {
    sqlx::query(
        "INSERT INTO d_dispatches (id, task_id, target_ws_id, target_work_dir, \
         target_team_id, origin_ws_id, origin_conversation_id, agent_name, origin_kind, \
         task_state, wake_state, result_digest, created_at) \
         VALUES ('d_t-cap', 't-cap', ?, '/tmp/work', 'research', ?, ?, '@master', \
         'run_machine_task', 'completed', 'pending', '重构完成，12 个测试通过', \
         '2026-01-01 00:00:01')",
    )
    .bind(ws_id)
    .bind(ws_id)
    .bind(conversation_id)
    .execute(&env.pool)
    .await
    .unwrap();
}

/// 一帧：事件名 + `data` 里的载荷。
struct Frame {
    event: String,
    payload: Value,
}

/// SSE 帧读取器：把响应体的字节流切成帧。
struct SseReader {
    stream: axum::body::BodyDataStream,
    buffer: String,
}

impl SseReader {
    fn new(response: axum::response::Response) -> Self {
        Self {
            stream: response.into_body().into_data_stream(),
            buffer: String::new(),
        }
    }

    /// 下一帧；流正常结束返回 `None`，超时直接 panic（用例里没有「等这么久」的
    /// 合法场景）。
    async fn next_frame(&mut self, what: &str) -> Option<Frame> {
        loop {
            if let Some(index) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..index + 2).collect();
                // keep-alive 是注释行（`: keep-alive`），解析不出帧就继续。
                if let Some(frame) = parse_block(&block) {
                    return Some(frame);
                }
                continue;
            }
            match tokio::time::timeout(STEP_TIMEOUT, self.stream.next()).await {
                Ok(Some(Ok(chunk))) => self.buffer.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(Some(Err(e))) => panic!("{what}: SSE 帧读取失败: {e}"),
                Ok(None) => return None,
                Err(_) => panic!(
                    "{what}: {STEP_TIMEOUT:?} 内没有等到下一帧，已收到的残片 = {:?}",
                    self.buffer
                ),
            }
        }
    }
}

fn parse_block(block: &str) -> Option<Frame> {
    let mut event = None;
    let mut data = String::new();
    for line in block.lines() {
        if let Some(value) = line.strip_prefix("event: ") {
            event = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix("data: ") {
            data.push_str(value);
        }
    }
    let data: Value = serde_json::from_str(&data).ok()?;
    Some(Frame {
        event: event?,
        payload: data["data"].clone(),
    })
}

// ============================================================================
// 验收
// ============================================================================

/// 上限到点：这一轮被取消收尾、历史成因改写成「上限」、取消帧只出现一次。
///
/// 变异方法：
/// * `cap_settle` 设成 0 ⇒ 收尾预算早于 looper 的冻结落盘，历史里没有可改写的
///   成因串，成因断言变红；
/// * 去掉 `spawn_run` 收尾里的 `relabel_last_interrupted_turn` ⇒ 成因仍是 core 的
///   `cancelled by user`，同上变红；
/// * 去掉 `TurnComplete` 分支里的 `capping` 抑制 ⇒ 取消帧出现两次，帧数断言变红。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_headless_run_over_its_cap_is_cancelled_settled_and_relabelled() {
    // 假上游挂住不回：这一轮只能靠上限收掉，不会自己跑完。
    let (gate, release) = gate();
    let upstream = FakeUpstream::start(move |request: Value| {
        let gate = Arc::clone(&gate);
        async move {
            // 元任务（记忆提取等）不参与这条判据：它们跑在另一档模型上。
            if model_of(&request) != "master" {
                return Reply::Text(String::new());
            }
            wait_for_gate(&gate).await;
            Reply::Text("迟到的一段正文".to_string())
        }
    })
    .await;

    let env = new_env(&["research"]).await;
    install_team(
        &env,
        "research",
        &upstream,
        &[fixture("@master", "master", &[])],
    );
    let ws_id = env
        .resolve(&env.work_dir("alpha"), "research")
        .await
        .expect("索引应能建出空间行");
    // 生产口径的记忆库要连外部服务：换成 InMemory，落点与读写路径不变。
    env.use_in_memory_memory_backend(&ws_id);
    env.open(&ws_id).await.expect("空间应能打开");

    let (conv_id, created) = conversations::ensure_space_session(&env.pool, &ws_id, "@master")
        .await
        .unwrap();
    assert!(created, "夹具要先真的建出唤醒落点会话");

    // 注册表与投递端共用同一份：泵的「忙不忙」与下面的断言必须看同一个条目。
    let runs = Arc::new(ChatActiveRuns::new());
    let state = AppState {
        // 生产值的 90 分钟 / 30 分钟在端到端里等不到：换成毫秒级，这条链才跑得完。
        run_limits: RunLimits {
            headless_run: Duration::from_millis(100),
            headless_grace: Duration::from_millis(50),
            cap_settle: Duration::from_secs(2),
        },
        chat_runs: Arc::clone(&runs),
        ..env.app_state()
    };
    let router = peco_daemon::http::router(state.clone());

    let pump = Arc::new(WakePump::new(
        env.pool.clone(),
        peco_identity(&env, &ws_id).await,
        env.shutdown.clone(),
    ));
    pump.attach_delivery(Arc::new(WakeDelivery::new(
        env.pool.clone(),
        state.spaces.clone(),
        Arc::clone(&state.chat_runs),
        Arc::downgrade(&env.env),
        state.run_limits,
    )));

    seed_pending_for(&env, &ws_id, &conv_id).await;

    // 走唤醒投递这条真实入口起一条无客户端的轮。
    pump.tick().await;
    assert!(
        runs.is_active(&conv_id),
        "这一轮必须真的跑起来了，否则本用例什么都没测到"
    );

    // 接上帧流：唤醒轮没有前端在看，但帧照样进 feed —— 这条流就是它的观察窗。
    let uri = format!("/api/chat/@master/conversations/{conv_id}/stream/live");
    let response = stream_in_space(&router, Method::GET, &uri, Some(&ws_id)).await;
    assert_eq!(response.status(), 200, "在途轮必须能接上帧流");
    let mut reader = SseReader::new(response);

    // 读到 `done` 为止：途经的 `cancelled` 帧要恰好一条。取消帧一到就放行假上游 ——
    // 收尾（冻结 + 落盘）必须在 `cap_settle` 之内发生，晚一步就没有可改写的成因串。
    let mut release = Some(release);
    let mut cancelled_frames = 0;
    let mut done = false;
    while let Some(frame) = reader.next_frame("上限到点与收尾").await {
        match frame.event.as_str() {
            "error" if frame.payload["cancelled"] == json!(true) => {
                cancelled_frames += 1;
                if let Some(release) = release.take() {
                    release.send(()).expect("放行闩必须还在");
                }
            }
            "done" => {
                done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        release.is_none(),
        "上限必须真的到点：没有取消帧就说明注入的上限没生效"
    );
    assert_eq!(
        cancelled_frames, 1,
        "取消只说明一次：收尾再补一条「已取消」只会让历史与帧流互相矛盾"
    );
    assert!(done, "这一轮必须自己走到收尾，不能靠帧流断开");

    // 注册条目必须释放：一个到点的轮若永久占住会话，该会话此后的每次唤醒都只能让路。
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    while runs.is_active(&conv_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{STEP_TIMEOUT:?} 内注册条目必须释放"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 历史里读到的必须是「上限到点」，而不是 core 取消路径写的「用户取消」。
    let (snapshot, _meta) = SqliteSessionPersister::new(env.pool.clone())
        .load(&conv_id)
        .await
        .expect("读快照不得失败")
        .expect("这一轮必须落过盘");
    let last_turn = snapshot.committed_turns.last().expect("必须留下这一轮");
    let reason = last_turn
        .iter()
        .find_map(|message| match &message.source {
            MessageSource::InterruptedTurn { reason } => Some(reason.clone()),
            _ => None,
        })
        .expect("这一轮必须以中断轮收尾");
    assert_eq!(
        reason, CAP_REASON,
        "上限中止不是用户取消：历史里的成因必须改写成上限"
    );
}
