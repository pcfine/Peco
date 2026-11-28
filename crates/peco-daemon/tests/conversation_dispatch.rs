//! 会话模式派发：准入的三条判据，以及主链 / 串行 / 暂停恢复三条端到端链路。
//!
//! 三条判据读的是「这个空间有没有会话在跑、有没有非终态任务、在途轮注册表里有没有
//! 条目」—— 三者都要空间真的打开、实例表真的装上才存在，所以判据只有集成用例能
//! 驱动。端到端那几条走 `dispatch_to_workspace` 的宿主入口（`WorkspaceHub::dispatch`，
//! 工具层只多做一层参数解析），上游是进程内的脚本化 provider，零真实模型调用。
//!
//! 每条用例自带空间与注册表，不共享状态：`cargo test` 默认并发跑，靠执行顺序传递
//! 状态的夹具在并行下必然翻车。

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::Method;
use chrono::Utc;
use futures::StreamExt;
use peco_core::artifacts::ARTIFACT_MARKER;
use peco_core::machine::{
    CONVERSATION_KIND_PREFIX, Machine, MachineDescriptor, MachineError, TaggedJson, Task,
    TaskContext, TaskHub, TaskId, TaskSink, TaskSnapshot, TaskSource, TaskState,
};
use peco_core::tools::{DispatchMode, WorkspaceHandle, WorkspaceToolError};
use peco_daemon::chat::ChatActiveRuns;
use peco_daemon::db::conversations;
use peco_daemon::db::messages::{self, MessageRow};
use peco_daemon::space::registry::SpaceRegistry;
use peco_daemon::state::AppState;
use serde_json::{Value, json};
use support::upstream::{FakeUpstream, Reply, has_tool_result, model_of};
use support::{TestEnv, fixture, install_team, new_env, stream_in_space};
use tokio::sync::oneshot;
use uuid::Uuid;

/// 每一步的等待上限：夹具全在本进程内，正常都在毫秒级；到点没有动静即失败，
/// 而不是让用例挂住。
const STEP_TIMEOUT: Duration = Duration::from_secs(15);

/// 空间会话的落点 agent：与 `chat::dispatch_machine` 的常量同值。
const SPACE_AGENT: &str = "@master";

/// 派发回执 labels 里的模式键：与 core 的 `LABEL_DISPATCH_MODE` 同值。
const LABEL_DISPATCH_MODE: &str = "dispatch_mode";

/// 派发轮写进历史的 user 行前缀（含完整 task_id）。
const DISPATCH_PREFIX: &str = "[peco-dispatch] task=";

// ============================================================================
// 夹具
// ============================================================================

/// 一个已打开、已装上实例表的空间，连同它的会话、实例表与执行体表。
struct Space {
    ws_id: String,
    work_dir: PathBuf,
    /// 空间会话（`scope='space'` 的那一条），会话模式的落点。
    conv_id: String,
    handle: Arc<dyn WorkspaceHandle>,
    hub: Arc<TaskHub>,
    /// 实例表必须活到用例结束：宿主只持弱引用，drop 掉它 `conversation_dispatch()`
    /// 就退回 "宿主未装配完"。
    _registry: Arc<SpaceRegistry>,
}

async fn open_space(env: &TestEnv) -> Space {
    let ws_id = env
        .resolve(&env.work_dir("alpha"), "research")
        .await
        .expect("索引空间");
    let registry = Arc::new(SpaceRegistry::new(env.hub.clone(), Arc::clone(&env.env)));
    env.env.attach_space_registry(&registry);
    let handle = env.open(&ws_id).await.expect("空间应能打开");
    let hub = handle
        .machine_runtime()
        .upgrade()
        .expect("打开之后 runtime 必须活着")
        .hub()
        .expect("task hub");
    let (conv_id, _created) = conversations::ensure_space_session(&env.pool, &ws_id, SPACE_AGENT)
        .await
        .expect("空间会话应能建出");
    let work_dir = env.work_dir_of(&ws_id).await;
    Space {
        ws_id,
        work_dir,
        conv_id,
        handle,
        hub,
        _registry: registry,
    }
}

/// 一条永不自结束的任务：它的存在就是「这个空间有东西在跑」。
struct HangingMachine {
    kind: String,
}

#[async_trait]
impl Machine for HangingMachine {
    fn descriptor(&self) -> MachineDescriptor {
        MachineDescriptor {
            kind: self.kind.clone(),
            state_tag: "hanging".to_string(),
            input_tag: "text".to_string(),
            description: "test double: stays active until the test ends".to_string(),
        }
    }

    async fn submit(&self, _task: Task, sink: TaskSink) -> Result<(), MachineError> {
        sink.begin()
            .await
            .map_err(|err| MachineError::Unavailable {
                reason: err.to_string(),
            })?;
        // future 的寿命就是执行体的寿命：返回会让 Hub 立刻判「执行体消失了」。
        std::future::pending::<()>().await;
        Ok(())
    }

    async fn cancel(&self, _id: &TaskId) -> Result<(), MachineError> {
        Ok(())
    }

    async fn snapshot(&self, id: &TaskId) -> Result<TaskSnapshot, MachineError> {
        Err(MachineError::NotFound { id: *id })
    }
}

/// 把 [`HangingMachine`] 装到 `kind` 那一格上。
///
/// 打开空间时 `@master` 的真正执行体可能已经注册在同一格（`ensure_machine_named`），
/// 那时只能替换：判据看的是「这一格上有非终态任务」，换谁跑不影响结论。
fn register_hanging(hub: &TaskHub, kind: &str) {
    let machine: Arc<dyn Machine> = Arc::new(HangingMachine {
        kind: kind.to_string(),
    });
    match hub.register(Arc::clone(&machine)) {
        Ok(()) => {}
        Err(MachineError::Illegal { .. }) => hub
            .replace(kind, machine)
            .unwrap_or_else(|err| panic!("cannot replace machine {kind}: {err}")),
        Err(err) => panic!("cannot register machine {kind}: {err}"),
    }
}

/// 会话执行体的输入契约：tag 必须是 `prompt`（`ConversationMachine::submit` 认它）。
fn prompt_task(prompt: &str) -> Task {
    let mut task = text_task(prompt);
    task.input = TaggedJson {
        tag: "prompt".to_string(),
        payload: json!(prompt),
    };
    task
}

/// 一条「工具输出带 N 条产物声明」的 shell 命令。
///
/// 走真工具路径：声明行的剥离发生在 core 的工具执行点、由真 looper 收进
/// `ToolResult.artifacts` —— 自造假工具会绕过要测的那一环。
fn declaration_command(paths: &[&Path]) -> String {
    let args: Vec<String> = paths
        .iter()
        .map(|path| {
            let decl = json!({ "path": path.to_string_lossy() });
            // 前缀取自 core 的常量：手写一份字面量会在协议改名时静默失配。
            format!("'{ARTIFACT_MARKER} {decl}'")
        })
        .collect();
    format!("printf '%s\\n' {}", args.join(" "))
}

fn text_task(prompt: &str) -> Task {
    Task {
        // Hub 会覆盖 id 与 kind。
        id: TaskId(Uuid::nil()),
        kind: String::new(),
        input: TaggedJson {
            tag: "text".to_string(),
            payload: json!(prompt),
        },
        context: TaskContext {
            scope: None,
            data: None,
        },
        source: TaskSource::External {
            principal: "local".to_string(),
        },
        deadline: None,
        labels: BTreeMap::new(),
        created_at: Utc::now(),
    }
}

/// 假上游的「放行」闩：responder 在它上面等，测试决定何时让这一轮拿到响应。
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

// ============================================================================
// 等待辅助：到点即失败，而不是返回 `None` 让「什么都没发生」也变成可接受
// ============================================================================

/// 等这一轮真的注册进在途轮表（执行体已起跑，不是「任务刚提交」）。
async fn wait_until_active(runs: &ChatActiveRuns, conv_id: &str) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    while !runs.is_active(conv_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{STEP_TIMEOUT:?} 内这一轮必须注册进在途轮表，否则本用例什么都没测到"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 等这一轮从在途轮表里消失。
async fn wait_until_idle(runs: &ChatActiveRuns, conv_id: &str) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    while runs.is_active(conv_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{STEP_TIMEOUT:?} 内这一轮必须收尾（否则该会话的派发永久被拒）"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 等这条任务离开活跃表 —— 反向排他自动放行的直接判据。
async fn wait_until_not_active(hub: &TaskHub, task_id: TaskId) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    while hub.active_tasks().iter().any(|task| task.id == task_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{STEP_TIMEOUT:?} 内终态任务必须离开活跃表（否则该空间此后的派发永久被拒）"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 等会话里攒够 `count` 条消息（助手行由 run 任务自己落库，与终态帧有先后）。
async fn wait_for_messages(env: &TestEnv, conv_id: &str, count: usize) -> Vec<MessageRow> {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    loop {
        let stored = messages::list_by_conversation(&env.pool, conv_id, 0, 200)
            .await
            .expect("读 messages 不得失败");
        if stored.len() >= count {
            return stored;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{STEP_TIMEOUT:?} 内会话里必须攒够 {count} 条消息，实际 {stored:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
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

    /// 下一帧；流正常结束返回 `None`，超时直接 panic。
    async fn next_frame(&mut self, what: &str) -> Option<Frame> {
        loop {
            if let Some(index) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..index + 2).collect();
                // keep-alive 是注释行，解析不出帧就继续。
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
// 判据 1：空间里任何会话有在途轮
// ============================================================================

/// 空间里有一条在途轮时，会话模式准入必须同步拒绝，并**逐字点名**那条会话。
///
/// 变异方法：
/// * 把 `ids_by_workspace` 换成空表（或判据 1 整段删掉）⇒ 准入返回 `Ok`，第一条
///   断言变红 —— 这条用例同时证明忙因不是硬编码常量，它带着会话来历；
/// * 忙因写成 `format!("busy: {ws_id}")` ⇒ 前缀断言变红；
/// * 准入在拒绝之前顺手建会话 / 提交任务 ⇒ 三条「零副作用」断言各有一条变红。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inflight_turn_makes_the_workspace_busy() {
    let env = new_env(&["research"]).await;
    let space = open_space(&env).await;
    let dispatch = space
        .handle
        .conversation_dispatch()
        .expect("实例表装上之后句柄必须给出注入缝");

    // 夹具替身：在途轮的唯一真相就是这张注册表。
    let (_control, guard) = env.env.chat_runs.register(&space.conv_id);
    assert!(
        env.env.chat_runs.is_active(&space.conv_id),
        "夹具必须真的注册出一条在途轮"
    );

    let conversations_before = conversations::ids_by_workspace(&env.pool, &space.ws_id)
        .await
        .expect("列会话不得失败")
        .len();
    let runs_before = env.env.chat_runs.active_count();

    let reason = match dispatch.admit_conversation().await {
        Ok(_) => panic!("空间会话有在途轮时必须拒绝会话模式准入"),
        Err(reason) => reason,
    };
    assert!(
        reason.starts_with(&format!("conversation-turn: {}", space.conv_id)),
        "忙因必须逐字点名在途轮所在的会话，实际 {reason}"
    );

    assert_eq!(
        conversations::ids_by_workspace(&env.pool, &space.ws_id)
            .await
            .expect("列会话不得失败")
            .len(),
        conversations_before,
        "被拒的准入不得建会话"
    );
    assert!(
        space.hub.active_tasks().is_empty(),
        "被拒的准入不得留下任何任务，实际 {:?}",
        space.hub.active_tasks()
    );
    assert_eq!(
        env.env.chat_runs.active_count(),
        runs_before,
        "被拒的准入不得注册新的一轮"
    );

    drop(guard);
}

// ============================================================================
// 判据 2：空间里有非终态任务
// ============================================================================

/// 会话任务在飞：两个方向都被拒（反向排他的同步面）。
///
/// 变异方法：
/// * `busy_reason` 只认 `agent:` 前缀（或漏掉 `conversation_task_reason`）⇒ 这里
///   会报 `machine-task:`，第一条断言变红；
/// * 删掉 `admit_task` 里的 `conversation_task_reason` 复查 ⇒ 第二条断言变红
///   （两个模式会并行占用同一条空间会话）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_task_makes_the_workspace_busy() {
    let env = new_env(&["research"]).await;
    let space = open_space(&env).await;
    let dispatch = space
        .handle
        .conversation_dispatch()
        .expect("实例表装上之后句柄必须给出注入缝");

    let kind = format!("{CONVERSATION_KIND_PREFIX}{SPACE_AGENT}");
    register_hanging(&space.hub, &kind);
    let task_id = space
        .hub
        .submit(&kind, text_task("永远不结束的会话任务"))
        .await
        .expect("提交任务");
    assert!(
        space
            .hub
            .active_tasks()
            .iter()
            .any(|task| task.id == task_id),
        "夹具必须真的留下一条非终态任务"
    );

    let reason = match dispatch.admit_conversation().await {
        Ok(_) => panic!("会话任务在飞时必须拒绝会话模式准入"),
        Err(reason) => reason,
    };
    assert!(
        reason.starts_with(&format!("conversation-task: {task_id}")),
        "会话任务必须单独报（派发侧据此决定等它还是改投），实际 {reason}"
    );

    let reason = match dispatch.admit_task().await {
        Ok(_) => panic!("会话任务在飞时 task 模式也必须被拒"),
        Err(reason) => reason,
    };
    assert!(
        reason.starts_with(&format!("conversation-task: {task_id}")),
        "反向排他：task 模式的忙因同样要附 task_id，实际 {reason}"
    );
}

/// 普通任务（`agent:@master`）在飞：只拒会话模式，task 模式放行。
///
/// 这一条是两种准入唯一的分歧证据 —— 变异方法：
/// * `admit_task` 也走完整的 `busy_reason` ⇒ 第一条断言（`machine-task:`）之后，
///   `admit_task` 会 `Err`，第二条断言变红；
/// * `busy_reason` 只报 conversation 前缀 ⇒ 第一条断言变红（判据 2 漏了普通任务）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_machine_task_makes_a_conversation_admission_busy() {
    let env = new_env(&["research"]).await;
    let space = open_space(&env).await;
    let dispatch = space
        .handle
        .conversation_dispatch()
        .expect("实例表装上之后句柄必须给出注入缝");

    let kind = format!("agent:{SPACE_AGENT}");
    register_hanging(&space.hub, &kind);
    let task_id = space
        .hub
        .submit(&kind, text_task("跑很久的普通任务"))
        .await
        .expect("提交任务");
    assert!(
        space
            .hub
            .active_tasks()
            .iter()
            .any(|task| task.id == task_id),
        "夹具必须真的留下一条非终态任务"
    );

    let reason = match dispatch.admit_conversation().await {
        Ok(_) => panic!("空间里有非终态任务时必须拒绝会话模式准入"),
        Err(reason) => reason,
    };
    assert!(
        reason.starts_with(&format!("machine-task: {task_id}")),
        "普通任务的忙因必须带 task_id，实际 {reason}"
    );

    let admission = dispatch
        .admit_task()
        .await
        .expect("task 模式不需要全空间空闲：只拒会话任务");
    drop(admission);
}

// ============================================================================
// 主链：一轮真的跑在空间会话里
// ============================================================================

/// 一次完整的会话模式派发：一轮真的跑在空间会话里、历史看得见、任务终态收敛。
///
/// 变异方法：
/// * `submit_conversation_mode` 漏掉 `LABEL_DISPATCH_MODE` ⇒ labels 断言变红；
/// * 执行体把任务当成 task 模式的临时 looper（不写会话历史）⇒ 消息断言变红；
/// * 执行体不落终态、或把正文写成别的 output tag ⇒ `state` / `output` 断言变红；
/// * 终态之后不摘活跃表 ⇒ 反向排他永不解除，「派发结束后活跃表不含它」变红。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_conversation_dispatch_runs_one_turn_in_the_space_session() {
    const REPLY: &str = "台账重构完成，12 个用例通过";
    let upstream = FakeUpstream::start(|request: Value| async move {
        // 元任务（记忆提取等）跑在另一档模型上，不该拿到这一轮的正文。
        if model_of(&request) != "master" {
            return Reply::Text(String::new());
        }
        Reply::Text(REPLY.to_string())
    })
    .await;
    let env = new_env(&["research"]).await;
    install_team(
        &env,
        "research",
        &upstream,
        &[fixture("@master", "master", &[])],
    );
    let space = open_space(&env).await;
    env.use_in_memory_memory_backend(&space.ws_id);

    let receipt = env
        .hub
        .dispatch(
            &space.work_dir,
            "把台账重构一下",
            true,
            None,
            Some(30),
            DispatchMode::Conversation,
            None,
        )
        .await
        .expect("空间空闲时会话模式派发必须成功");

    assert_eq!(receipt.mode, "conversation", "回执必须写明本次是哪种模式");
    assert_eq!(receipt.state, "completed", "这一轮必须跑到完成");
    assert_eq!(
        receipt.output.as_deref(),
        Some(REPLY),
        "回执的 output 必须是这一轮的模型输出"
    );
    assert!(!receipt.timed_out, "已经终态的任务不该被报成等待超时");

    let task_id = TaskId(Uuid::parse_str(&receipt.task_id).expect("回执里的 task_id 必须是 uuid"));
    let snapshot = space
        .hub
        .snapshot(&task_id)
        .await
        .expect("终态之后快照仍然可读");
    assert_eq!(snapshot.state, TaskState::Completed);
    assert_eq!(
        snapshot.labels.get(LABEL_DISPATCH_MODE).map(String::as_str),
        Some("conversation"),
        "labels 必须带上模式：台账侧靠它区分两种执行体"
    );
    assert!(
        snapshot.state_detail.is_none(),
        "失败细节全部落 TaskOutcome.error，state_detail 恒为 None"
    );
    wait_until_not_active(&space.hub, task_id).await;

    let rows = wait_for_messages(&env, &space.conv_id, 2).await;
    assert_eq!(
        rows.len(),
        2,
        "一次派发只该在空间会话里留一轮问答，实际 {rows:?}"
    );
    assert_eq!(rows[0].role, "user", "第一条必须是这一轮的输入行");
    assert!(
        rows[0].content.starts_with(DISPATCH_PREFIX),
        "派发轮的 user 行必须以任务头开头，实际 {}",
        rows[0].content
    );
    assert!(
        rows[0].content.contains(&receipt.task_id),
        "任务头必须带完整 task_id，实际 {}",
        rows[0].content
    );
    assert_eq!(rows[1].role, "assistant");
    assert_eq!(
        rows[1].content, REPLY,
        "assistant 行必须就是这一轮的模型输出"
    );
}

// ============================================================================
// 串行：第一条在飞时第二次派发同步被拒
// ============================================================================

/// 会话任务在飞时再派发一次会话模式：**同步**被拒，第一条跑完之后放行。
///
/// 变异方法：
/// * 准入不持锁、也不查活跃表（改成「提交了再说」）⇒ 第二次派发会拿到 `Ok`，
///   第一条断言变红；
/// * 忙因只写 `busy` ⇒ 前缀断言变红；
/// * 终态之后不摘活跃表 / 不释放准入锁 ⇒ 第一条跑完后的那次派发仍被拒，第二条
///   断言变红（放行不是「看起来放行」）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_conversation_dispatch_is_rejected_while_the_first_runs() {
    let (gate, release) = gate();
    let upstream = FakeUpstream::start(move |request: Value| {
        let gate = Arc::clone(&gate);
        async move {
            if model_of(&request) != "master" {
                return Reply::Text(String::new());
            }
            wait_for_gate(&gate).await;
            Reply::Text("第一条跑完了".to_string())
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
    let space = open_space(&env).await;
    env.use_in_memory_memory_backend(&space.ws_id);

    let first = env
        .hub
        .dispatch(
            &space.work_dir,
            "第一条",
            false,
            None,
            None,
            DispatchMode::Conversation,
            None,
        )
        .await
        .expect("空空间的第一条派发必须成功");
    // 等到这一轮真的起跑（模型请求被闩卡住）：此后「空间在忙」是既成事实，
    // 不是提交与起跑之间的窗口。
    wait_until_active(&env.env.chat_runs, &space.conv_id).await;

    let second = env
        .hub
        .dispatch(
            &space.work_dir,
            "第二条",
            false,
            None,
            None,
            DispatchMode::Conversation,
            None,
        )
        .await;
    let reason = match second {
        Ok(receipt) => panic!("第一条还在飞时第二次派发必须同步被拒，却拿到 {receipt:?}"),
        Err(WorkspaceToolError::WorkspaceOccupied { reason, .. }) => reason,
        Err(other) => panic!("必须是同步的 WorkspaceOccupied，实际 {other}"),
    };
    // 判据 1 先于判据 2：会话任务跑起来之后它自己就在这个会话里注册了一轮，因此
    // 后来者拿到的忙因点名的是那条在途轮（判据 2 的 conversation-task 见上一条用例）。
    assert!(
        reason.starts_with(&format!("conversation-turn: {}", space.conv_id)),
        "忙因必须点名占用空间的那一轮，实际 {reason}"
    );

    release.send(()).expect("放行闩必须还在");

    let first_id = TaskId(Uuid::parse_str(&first.task_id).expect("回执里的 task_id 必须是 uuid"));
    let snapshot = space
        .hub
        .await_terminal(&first_id, Some(STEP_TIMEOUT))
        .await
        .expect("第一条必须收敛到终态");
    assert_eq!(snapshot.state, TaskState::Completed);
    wait_until_idle(&env.env.chat_runs, &space.conv_id).await;

    let third = env
        .hub
        .dispatch(
            &space.work_dir,
            "第三条",
            true,
            None,
            Some(30),
            DispatchMode::Conversation,
            None,
        )
        .await
        .expect("第一条跑完之后必须真的放行");
    assert_eq!(third.state, "completed", "放行之后这一条要能跑完");
    assert_eq!(third.mode, "conversation");
}

// ============================================================================
// 控制：派发轮可暂停 / 恢复
// ============================================================================

/// 派发进会话的一轮能被 HTTP 暂停、恢复，并照常跑完。
///
/// 首轮回复带一次工具调用：暂停落在「执行工具之前」那个挂起点（模型请求在飞时
/// 收到 Pause 只记意图，边界到了才落地），因此暂停态是真实存在的中间态，
/// 不是「等这一轮跑完顺带看到的」。
///
/// 变异方法：
/// * `RunAudience::ignores_pause` 把 Dispatch 也算进去 ⇒ looper 从不暂停，
///   `looper_state(paused=true)` 那一帧永远不来，第一条断言超时变红；
/// * Resume 不转发给 looper ⇒ 这一轮停在暂停态，`done` 帧等不到，第二条断言
///   超时变红。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatch_turn_can_be_paused_and_resumed() {
    let (gate, release) = gate();
    let upstream = FakeUpstream::start(move |request: Value| {
        let gate = Arc::clone(&gate);
        async move {
            if model_of(&request) != "master" {
                return Reply::Text(String::new());
            }
            if has_tool_result(&request) {
                return Reply::Text("恢复之后的答复".to_string());
            }
            wait_for_gate(&gate).await;
            Reply::tool_call("list_tools", json!({}))
        }
    })
    .await;
    let env = new_env(&["research"]).await;
    install_team(
        &env,
        "research",
        &upstream,
        &[fixture("@master", "master", &["list_tools"])],
    );
    let space = open_space(&env).await;
    env.use_in_memory_memory_backend(&space.ws_id);
    // 路由必须看与派发同一份在途轮注册表：换成新建的一份，pause 会落进空表。
    let runs = Arc::clone(&env.env.chat_runs);
    let router = peco_daemon::http::router(AppState {
        chat_runs: Arc::clone(&runs),
        ..env.app_state()
    });

    let receipt = env
        .hub
        .dispatch(
            &space.work_dir,
            "跑一轮再暂停",
            false,
            None,
            None,
            DispatchMode::Conversation,
            None,
        )
        .await
        .expect("空空间的派发必须成功");
    wait_until_active(&runs, &space.conv_id).await;

    // 先接上帧流再暂停：暂停的落地事件只在这一轮自己的事件流上可见。
    let live = format!(
        "/api/chat/{SPACE_AGENT}/conversations/{}/stream/live",
        space.conv_id
    );
    let response = stream_in_space(&router, Method::GET, &live, Some(&space.ws_id)).await;
    assert_eq!(response.status(), 200, "在途轮必须能接上帧流");
    let mut reader = SseReader::new(response);

    let paused = support::call_in_space(
        &router,
        Method::POST,
        &format!(
            "/api/chat/{SPACE_AGENT}/conversations/{}/pause",
            space.conv_id
        ),
        None,
        Some(&space.ws_id),
    )
    .await;
    assert_eq!(paused.status, 200, "暂停命令必须被接住: {}", paused.body);

    // 放行模型请求：响应带工具调用，暂停在「执行工具之前」落地。
    release.send(()).expect("放行闩必须还在");

    let mut saw_paused = false;
    while let Some(frame) = reader.next_frame("暂停落地").await {
        if frame.event == "looper_state" && frame.payload["paused"] == json!(true) {
            saw_paused = true;
            break;
        }
        assert_ne!(
            frame.event, "done",
            "暂停还没落地这一轮就收尾了：要么 Pause 被忽略，要么工具调用的挂起点没生效"
        );
    }
    assert!(
        saw_paused,
        "暂停必须真的让这一轮进入暂停态，而不是只被注册表收下"
    );

    let resumed = support::call_in_space(
        &router,
        Method::POST,
        &format!(
            "/api/chat/{SPACE_AGENT}/conversations/{}/resume",
            space.conv_id
        ),
        None,
        Some(&space.ws_id),
    )
    .await;
    assert_eq!(resumed.status, 200, "恢复命令必须被接住: {}", resumed.body);

    let mut done = false;
    while let Some(frame) = reader.next_frame("恢复之后收尾").await {
        if frame.event == "done" {
            done = true;
            break;
        }
    }
    assert!(done, "恢复之后这一轮必须走到收尾");

    let task_id = TaskId(Uuid::parse_str(&receipt.task_id).expect("回执里的 task_id 必须是 uuid"));
    let snapshot = space
        .hub
        .await_terminal(&task_id, Some(STEP_TIMEOUT))
        .await
        .expect("暂停再恢复的一轮也必须收敛到终态");
    assert_eq!(
        snapshot.state,
        TaskState::Completed,
        "暂停不该让派发任务失败"
    );
}

// ============================================================================
// 产物：会话轮的声明要同时进任务快照
// ============================================================================

/// 派发轮里工具声明的产物必须出现在**任务快照**上：`artifacts` 表只服务前端的
/// 会话面板，台账与 `inspect_machine_task` 读的是 `TaskSnapshot::artifacts`。
///
/// 同一条用例顺带钉住另一面：HTTP 聊天入口（Live 受众）走的是同一段 run.rs，
/// 但它没有任务可写 —— 那一轮不产出任何任务，声明只落 `artifacts` 表。
///
/// 变异方法：
/// * `ConversationMachine::submit` 传 `artifacts: None`（或 run.rs 不消费那个
///   sink）⇒ 快照里的条数从 2 变成 0，第一条断言变红（已实测）；
/// * 上限/去重口径写错（例如按事件而非任务累计、或同一 path 写成两条）⇒ 同一条
///   条数断言变红。
///
/// Live 那一半钉的是它的两条可观测面 ——「不产生任务」与「声明照旧只落
/// `artifacts` 表」：那条路径没有任务，所以「它的任务快照为空」没有可判定的对象。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatch_turn_publishes_its_artifact_declarations() {
    let env = new_env(&["research"]).await;
    let work = env.work_dir("alpha");
    let output = work.join("output");
    std::fs::create_dir_all(&output).expect("建出 output 目录");
    let report = output.join("report.md");
    let chart = output.join("chart.png");
    let live = output.join("live.md");
    for (path, body) in [(&report, "# 报告\n"), (&chart, "png"), (&live, "# 活轮\n")] {
        std::fs::write(path, body).expect("写出会被声明的文件");
    }

    // 上游按「本轮该跑哪条声明命令」下发：派发轮与活轮用不同的路径，产物互不覆盖。
    let dispatch_command = declaration_command(&[&report, &chart]);
    let live_command = declaration_command(&[&live]);
    let scripted = Arc::new(Mutex::new(dispatch_command.clone()));
    let command_of = Arc::clone(&scripted);
    let upstream = FakeUpstream::start(move |request: Value| {
        let command = command_of.lock().unwrap().clone();
        async move {
            // 元任务（记忆提取等）跑在另一档模型上，不该拿到这一轮的正文。
            if model_of(&request) != "master" {
                return Reply::Text(String::new());
            }
            if has_tool_result(&request) {
                return Reply::Text("产物都登记好了".to_string());
            }
            Reply::tool_call("shell", json!({ "command": command }))
        }
    })
    .await;
    install_team(
        &env,
        "research",
        &upstream,
        &[fixture("@master", "master", &["shell"])],
    );
    let space = open_space(&env).await;
    env.use_in_memory_memory_backend(&space.ws_id);

    let receipt = env
        .hub
        .dispatch(
            &space.work_dir,
            "生成报告和图表",
            true,
            None,
            Some(30),
            DispatchMode::Conversation,
            None,
        )
        .await
        .expect("空间空闲时会话模式派发必须成功");
    assert_eq!(receipt.state, "completed", "这一轮必须跑到完成");

    let task_id = TaskId(Uuid::parse_str(&receipt.task_id).expect("回执里的 task_id 必须是 uuid"));
    let snapshot = space
        .hub
        .snapshot(&task_id)
        .await
        .expect("终态之后快照仍然可读");
    let declared: Vec<&str> = snapshot
        .artifacts
        .iter()
        .map(|artifact| artifact.id.0.as_str())
        .collect();
    assert_eq!(
        declared.len(),
        2,
        "两条声明必须都进任务快照，实际 {declared:?}"
    );
    for expected in [&report, &chart] {
        assert!(
            declared.contains(&expected.to_string_lossy().as_ref()),
            "任务快照必须按声明路径逐条登记，缺 {}（实际 {declared:?}）",
            expected.display()
        );
    }

    // ── Live 入口：同一段 run.rs，但没有任务 ────────────────────────────
    *scripted.lock().unwrap() = live_command;
    let reply = env
        .get_in(
            &space.ws_id,
            &format!(
                "/api/chat/{SPACE_AGENT}/conversations/{}/stream?message=live-turn",
                space.conv_id
            ),
        )
        .await;
    assert_eq!(reply.status, 200, "HTTP 聊天必须照常跑完");
    wait_for_messages(&env, &space.conv_id, 4).await;

    let stored = peco_daemon::db::artifacts::list_by_conversation(&env.pool, &space.conv_id)
        .await
        .expect("读产物行不得失败");
    assert_eq!(
        stored.len(),
        3,
        "Live 入口的声明照旧只落 `artifacts` 表（派发轮 2 条 + 活轮 1 条），实际 {stored:?}"
    );

    // Live 入口不产生任务，因此没有任务快照能承载它的声明：这条路径上「快照
    // artifacts 为空」的可判定形式就是「空间里没有任务」，加上派发任务的快照
    // 没有被它写进第三条。
    assert!(
        space.hub.active_tasks().is_empty(),
        "HTTP 聊天不是机器任务，跑完不该留下任何任务，实际 {:?}",
        space.hub.active_tasks()
    );
    let after = space.hub.snapshot(&task_id).await.expect("快照仍然可读");
    assert_eq!(
        after.artifacts.len(),
        2,
        "Live 轮的声明不得写进派发任务的快照"
    );
}

// ============================================================================
// 兜底：执行体的两条「忙」收敛路径
// ============================================================================

/// 执行体的提交后复查（T7）：准入通过之后才出现的普通任务必须让这一轮拒跑。
///
/// 准入判据读的是「提交那一刻的活跃表」，而准入锁只覆盖「预检 → 提交」，一个在
/// 那之后抢进来的任务只有执行体自己看得见 —— 没有这条复查，两个执行体会并行占用
/// 同一条空间会话。
///
/// 变异方法：删掉 `submit` 里的 `others` 复查（只信准入）⇒ 这一轮照样起跑，
/// 终态不再是 `Failed{workspace_busy}`（实测在 `error.kind` 那一行变红）；上游
/// 可用时它还会真的跑完并在会话里留下派发消息。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_submitted_after_admission_fails_the_conversation_turn_as_busy() {
    let env = new_env(&["research"]).await;
    let space = open_space(&env).await;
    let dispatch = space
        .handle
        .conversation_dispatch()
        .expect("实例表装上之后句柄必须给出注入缝");
    let admission = dispatch
        .admit_conversation()
        .await
        .expect("空空间的会话准入必须通过");

    // 准入之后、会话任务提交之前抢进来的普通任务：准入看不见它。
    let agent_kind = format!("agent:{SPACE_AGENT}");
    register_hanging(&space.hub, &agent_kind);
    let blocker = space
        .hub
        .submit(&agent_kind, text_task("跑很久的普通任务"))
        .await
        .expect("提交占位任务");

    space
        .hub
        .register(Arc::clone(&admission.machine))
        .expect("会话执行体按自己的 kind 注册");
    let conversations_before = conversations::ids_by_workspace(&env.pool, &space.ws_id)
        .await
        .expect("列会话不得失败")
        .len();
    let kind = format!("{CONVERSATION_KIND_PREFIX}{SPACE_AGENT}");
    let task_id = space
        .hub
        .submit(&kind, prompt_task("会话轮"))
        .await
        .expect("提交会话任务");
    drop(admission);

    let snapshot = space
        .hub
        .await_terminal(&task_id, Some(STEP_TIMEOUT))
        .await
        .expect("任务必须收敛到终态");
    assert_eq!(
        snapshot.state,
        TaskState::Failed,
        "空间里有别的东西在跑时这一轮必须失败，实际 {snapshot:?}"
    );
    let error = snapshot
        .outcome
        .as_ref()
        .and_then(|outcome| outcome.error.as_ref())
        .expect("失败必须带 error");
    assert_eq!(
        error.kind, "workspace_busy",
        "复查拒跑的成因必须是 workspace_busy，实际 {error:?}"
    );
    assert!(
        error.message.contains(&blocker.to_string()),
        "失败细节必须点名占住空间的任务 {blocker}，实际 {}",
        error.message
    );
    assert!(
        snapshot.state_detail.is_none(),
        "失败细节全部落 TaskOutcome.error，state_detail 恒为 None"
    );

    assert_eq!(
        conversations::ids_by_workspace(&env.pool, &space.ws_id)
            .await
            .expect("列会话不得失败")
            .len(),
        conversations_before,
        "被复查拒掉的轮不得建会话"
    );
    let stored = messages::list_by_conversation(&env.pool, &space.conv_id, 0, 200)
        .await
        .expect("读 messages 不得失败");
    assert!(
        stored.is_empty(),
        "被复查拒掉的轮不得往会话里写 {DISPATCH_PREFIX} 消息，实际 {stored:?}"
    );
}

/// 竞态降级（T6）：准入之后用户抢先占了空间会话 → `spawn_run` 返回 `Busy` →
/// 任务终态 `Failed{workspace_busy}`，而用户那一轮原样在跑。
///
/// 「忙」在这里是注册表给的，不是准入判据给的：准入那一刻会话确实空着。
///
/// 变异方法：
/// * `run_error_outcome` 漏掉 `RunError::Busy` 这一臂（或退化成
///   `agent_unavailable`）⇒ `error.kind` 断言变红；
/// * `ChatActiveRuns::try_register` 丢掉「已有活的在途轮」那道判断（即顶替语义）
///   ⇒ 派发轮会顶替用户那一轮并跑完，`state` 断言变红（已实测）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_user_turn_that_wins_the_race_degrades_the_dispatch_to_workspace_busy() {
    let upstream = FakeUpstream::start(|request: Value| async move {
        if model_of(&request) != "master" {
            return Reply::Text(String::new());
        }
        Reply::Text("用户那一轮的答复".to_string())
    })
    .await;
    let env = new_env(&["research"]).await;
    install_team(
        &env,
        "research",
        &upstream,
        &[fixture("@master", "master", &[])],
    );
    let space = open_space(&env).await;
    env.use_in_memory_memory_backend(&space.ws_id);
    let dispatch = space
        .handle
        .conversation_dispatch()
        .expect("实例表装上之后句柄必须给出注入缝");
    let admission = dispatch
        .admit_conversation()
        .await
        .expect("空空间的会话准入必须通过");

    // 用户在准入之后抢先起了一轮：这条在途轮就是 `spawn_run` 会撞上的 `Busy`。
    let (mut user_control, user_guard) = env.env.chat_runs.register(&space.conv_id);

    space
        .hub
        .register(Arc::clone(&admission.machine))
        .expect("会话执行体按自己的 kind 注册");
    let kind = format!("{CONVERSATION_KIND_PREFIX}{SPACE_AGENT}");
    let task_id = space
        .hub
        .submit(&kind, prompt_task("会话轮"))
        .await
        .expect("提交会话任务");
    drop(admission);

    let snapshot = space
        .hub
        .await_terminal(&task_id, Some(STEP_TIMEOUT))
        .await
        .expect("任务必须收敛到终态");
    assert_eq!(
        snapshot.state,
        TaskState::Failed,
        "输给用户轮的那一轮必须失败，实际 {snapshot:?}"
    );
    let error = snapshot
        .outcome
        .as_ref()
        .and_then(|outcome| outcome.error.as_ref())
        .expect("失败必须带 error");
    assert_eq!(
        error.kind, "workspace_busy",
        "注册被抢的成因必须是 workspace_busy，实际 {error:?}"
    );
    assert!(
        error.message.contains("registered concurrently"),
        "失败细节必须说明是并发注册，实际 {}",
        error.message
    );
    assert!(
        snapshot.state_detail.is_none(),
        "失败细节全部落 TaskOutcome.error，state_detail 恒为 None"
    );

    // 用户那一轮不受影响：条目还在，控制通道仍然指向它。
    assert!(
        env.env.chat_runs.is_active(&space.conv_id),
        "用户那一轮不得被派发轮顶替或清掉"
    );
    assert!(
        env.env.chat_runs.pause(&space.conv_id),
        "控制端必须还是用户那一轮的"
    );
    assert!(
        user_control.try_recv().is_ok(),
        "命令必须落进用户那一轮的通道，而不是某个派发轮留下的空条目"
    );
    drop(user_guard);
}

// ============================================================================
// 取消早于起跑
// ============================================================================

/// 取消早于 `begin()`：不起跑、不建会话、不往会话里塞派发消息，终态直接是取消。
///
/// `cancel()` 在「未起跑」分支没有 run 可转发，只能自己落终态；起跑侧靠
/// `submit` 里的 `cancel_requested` 复查收敛 —— 少了它，一个已经落了 `Canceled`
/// 的任务仍会起跑，会话里多一条 `[peco-dispatch]` user 行。
///
/// 单线程运行时让顺序确定：`TaskHub::submit` 直到返回都没有 await 点，spawn 出的
/// 执行体要等本用例下一次 await 才被首次 poll，因此 `cancel()` 严格早于
/// `begin()`。取消若落在「`begin()` 之后、`spawn_run` 之前」那一格（见 `submit`
/// 里 `canceled_since_launch` 的两处复查），本用例的三条断言同样成立；那一格没有
/// 确定性注入点，只有静态证据。
#[tokio::test(flavor = "current_thread")]
async fn a_cancel_before_the_turn_starts_leaves_no_session_and_no_message() {
    let env = new_env(&["research"]).await;
    let space = open_space(&env).await;
    let dispatch = space
        .handle
        .conversation_dispatch()
        .expect("实例表装上之后句柄必须给出注入缝");
    let admission = dispatch
        .admit_conversation()
        .await
        .expect("空空间的会话准入必须通过");
    space
        .hub
        .register(Arc::clone(&admission.machine))
        .expect("会话执行体按自己的 kind 注册");

    let conversations_before = conversations::ids_by_workspace(&env.pool, &space.ws_id)
        .await
        .expect("列会话不得失败")
        .len();
    let kind = format!("{CONVERSATION_KIND_PREFIX}{SPACE_AGENT}");
    let task_id = space
        .hub
        .submit(&kind, prompt_task("已经取消的一轮"))
        .await
        .expect("提交会话任务");
    // 执行体还没被 poll：这次取消落进的是「未起跑」分支。
    admission
        .machine
        .cancel(&task_id)
        .await
        .expect("取消一个未起跑的任务不得报错");
    drop(admission);

    let snapshot = space
        .hub
        .await_terminal(&task_id, Some(STEP_TIMEOUT))
        .await
        .expect("任务必须收敛到终态");
    assert_eq!(
        snapshot.state,
        TaskState::Canceled,
        "未起跑的取消也是正规取消，实际 {snapshot:?}"
    );
    let error = snapshot
        .outcome
        .as_ref()
        .and_then(|outcome| outcome.error.as_ref())
        .expect("取消必须带 error");
    assert_eq!(error.kind, "canceled", "取消的成因词表只有一份");

    assert_eq!(
        conversations::ids_by_workspace(&env.pool, &space.ws_id)
            .await
            .expect("列会话不得失败")
            .len(),
        conversations_before,
        "取消早于起跑的轮不得建会话"
    );
    let stored = messages::list_by_conversation(&env.pool, &space.conv_id, 0, 200)
        .await
        .expect("读 messages 不得失败");
    assert!(
        stored.is_empty(),
        "取消早于起跑的轮不得往会话里写 {DISPATCH_PREFIX} 消息，实际 {stored:?}"
    );
}
