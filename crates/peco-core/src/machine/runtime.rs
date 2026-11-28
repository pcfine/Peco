use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use thiserror::Error;
use tracing::warn;

use crate::agent::{Agent, AgentError, LooperConfig, LooperHook};

use super::agent::{AgentMachine, AgentMachineConfig};
use super::hub::{HubConfig, TaskHub};
use super::machine::{Machine, MachineError};
use super::store::InMemoryStore;

/// `kind` 的前缀：Hub 的注册表以 `kind` 为键，同名前缀 + agent 名即可让多个 agent
/// 共处一个 Hub 而不撞 `register` 的重复拒绝。
pub(crate) const AGENT_KIND_PREFIX: &str = "agent:";

/// 会话模式执行体的 `kind` 前缀：与 `agent:` 分开，两种模式的注册互不覆盖。
///
/// 取消按 `ActiveMeta.kind` 现查注册表，共用 kind 的任何一次重装都会打断在飞
/// 任务的取消转发，故会话执行体必须有自己的一格。
///
/// 公开是给宿主侧的执行体拼自己的 `kind`：手写字面量等于把路由键复制一份，
/// 前缀一改就是「注册到一个没人用的键上」。
pub const CONVERSATION_KIND_PREFIX: &str = "conversation:";

/// 名字长度上界：`kind` 由名字派生，故这条同时约束路由键的长度。
pub(crate) const MAX_AGENT_NAME_BYTES: usize = 64;

/// 变体文案即对外错误描述：调用方直接用 `Display`，不再各自拼一遍（两处拼接必然漂移）。
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("machine runtime is unavailable: no tokio runtime in this context")]
    NoRuntime,
    #[error("invalid agent name '{agent_name}': {reason}")]
    InvalidAgentName { agent_name: String, reason: String },
    #[error("failed to load agent '{agent_name}': {reason}")]
    AgentLoad { agent_name: String, reason: String },
    #[error("failed to register machine kind '{kind}': {reason}")]
    Register { kind: String, reason: String },
}

/// 一个工作空间的 `TaskHub` 归属者：Hub 惰性建，machine 按 agent 名注册/替换。
///
/// 强引用只应由 `AgentManager` 持有；工具侧仅持 `Weak`（`ToolDependencies::machine_runtime`），
/// 否则 `Hub → AgentMachine → Agent → ToolExecutor → 工具 → runtime` 闭合，Hub 的后台
/// 扫描任务将随工作空间一起永不退出。
pub struct MachineRuntime {
    hub_config: HubConfig,
    /// 惰性建：`TaskHub::new` 要 tokio runtime，而本类型在 `AgentManager::new` 里同步构造
    /// （那里没有 runtime）。用 `Option` 而非 `OnceLock`：构造失败不得被缓存下来。
    hub: Mutex<Option<Arc<TaskHub>>>,
    /// agent 名（trim 后）→ 注册时那一份 `Arc<Agent>`：只服务 `Arc::ptr_eq` 判断，
    /// 决定要不要 `replace`。
    registered: Mutex<HashMap<String, Arc<Agent>>>,
    /// 注入给 machine 执行体的 looper hook：被派发的 `@master` 自己再派发出去的
    /// 异步任务同样要有人观察，否则它静默。
    ///
    /// 宿主在空间打开时注入一次。注入只影响**此后**注册的 machine ——
    /// `AgentMachineConfig` 在注册那一刻取快照，已注册的 machine 不回溯。
    /// 生产路径因此安全：打开时还没有任何 machine 注册。
    looper_hooks: RwLock<Vec<Arc<dyn LooperHook>>>,
}

impl Default for MachineRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl MachineRuntime {
    pub fn new() -> Self {
        Self::with_hub_config(HubConfig::default())
    }

    pub fn with_hub_config(config: HubConfig) -> Self {
        Self {
            hub_config: config,
            hub: Mutex::new(None),
            registered: Mutex::new(HashMap::new()),
            looper_hooks: RwLock::new(Vec::new()),
        }
    }

    /// 设置 machine 执行体的 looper hook；传空 vec 即清除。
    ///
    /// 幂等。晚于某次注册调用不会影响那台 machine —— 注册时已取快照，
    /// 若要让新 hook 生效需重新注册（换一份 `Arc<Agent>`）。
    pub fn set_looper_hooks(&self, hooks: Vec<Arc<dyn LooperHook>>) {
        let mut slot = self.looper_hooks.write().unwrap_or_else(|poisoned| {
            warn!(
                table = "looper_hooks",
                "machine runtime lock poisoned; continuing with recovered state"
            );
            poisoned.into_inner()
        });
        *slot = hooks;
    }

    /// 注册 machine 时的装配参数：hook 在这一刻快照进 `looper_config`。
    fn machine_config(&self, kind: String) -> AgentMachineConfig {
        let hooks = self
            .looper_hooks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        AgentMachineConfig {
            kind,
            looper_config: LooperConfig {
                hooks,
                ..LooperConfig::default()
            },
            ..AgentMachineConfig::default()
        }
    }

    pub fn hub(&self) -> Result<Arc<TaskHub>, RuntimeError> {
        let mut slot = lock(&self.hub, "hub");
        if let Some(hub) = slot.as_ref() {
            return Ok(Arc::clone(hub));
        }
        // `TaskHub::new` 内部 spawn 两个后台任务，没有 tokio runtime 时会死在半路。
        // 判定放在写入之前 ⇒ 失败不留缓存，下次进入仍可重试。
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(RuntimeError::NoRuntime);
        }
        let hub = TaskHub::new(self.hub_config.clone(), Arc::new(InMemoryStore::new()));
        *slot = Some(Arc::clone(&hub));
        Ok(hub)
    }

    /// 保证 `agent:<name>` 这个 kind 指向本次加载出来的 agent，返回该 kind。
    ///
    /// 三分支由 `Arc::ptr_eq` 划分：同一份 agent 已注册过就什么都不做（热路径），
    /// 换了一份就 `replace`，从未注册过就走 `register`（重复即拒绝可被观测）。
    pub fn ensure_machine<F>(&self, agent_name: &str, load: F) -> Result<String, RuntimeError>
    where
        F: FnOnce() -> Result<Arc<Agent>, AgentError>,
    {
        let name = validate_agent_name(agent_name)?;
        self.ensure_machine_named(name, load)
    }

    /// 与 [`ensure_machine`](Self::ensure_machine) 相同，但 `name` 视为内部可信值，
    /// 不做工具入参的字符集校验。
    ///
    /// 只供 crate 内部按保留名（如 `@master`）注册使用：`@` 不在
    /// [`validate_agent_name`] 的允许字符集里，而放宽字符集会让
    /// `run_machine_task` 的外部入参也接受它们。
    pub(crate) fn ensure_machine_named<F>(
        &self,
        name: &str,
        load: F,
    ) -> Result<String, RuntimeError>
    where
        F: FnOnce() -> Result<Arc<Agent>, AgentError>,
    {
        let kind = Self::kind_for(name);
        // Hub 先于加载：没有 runtime 时不该白读一次 agent.md 与工具装配。
        let hub = self.hub()?;
        // 锁外加载：`Agent::from_file` 是同步文件 IO + 工具装配，持锁会把同 runtime 上
        // 的所有提交排在它后面。
        let agent = load().map_err(|err| RuntimeError::AgentLoad {
            agent_name: name.to_string(),
            reason: err.to_string(),
        })?;

        let machine: Arc<dyn Machine> = Arc::new(AgentMachine::new(
            Arc::clone(&agent),
            self.machine_config(kind.clone()),
        ));

        let previous = {
            let mut registered = lock(&self.registered, "registered");
            match registered.get(name) {
                // 配置没变：重装 machine 只会让在飞任务失去取消转发。
                Some(known) if Arc::ptr_eq(known, &agent) => return Ok(kind),
                Some(_) => {
                    hub.replace(&kind, machine)
                        .map_err(|err| register_error(&kind, err))?;
                    registered.insert(name.to_string(), agent)
                }
                None => {
                    hub.register(machine)
                        .map_err(|err| register_error(&kind, err))?;
                    registered.insert(name.to_string(), agent)
                }
            }
        };
        // 旧 agent 带着 provider / 工具图，析构不在注册表锁内做。
        drop(previous);
        Ok(kind)
    }

    /// 按 `conversation:<name>` 注册/替换一个现成 machine，返回注册用的 `kind`。
    ///
    /// 与 [`ensure_machine`](Self::ensure_machine) 的差别是执行体由调用方提供：
    /// 会话模式的执行体是一轮桥接到空间会话的对话，core 无从装配。因此这里不加载
    /// agent、不写 agent 索引表 —— 那张表按 `Arc<Agent>` 判重，这里没有 agent。
    ///
    /// 不另存「已注册实例」表：Hub 的注册表就是唯一真源，重复注册由 `register`
    /// 拒绝、由 `replace` 覆盖。
    pub fn ensure_machine_instance(
        &self,
        name: &str,
        machine: Arc<dyn Machine>,
    ) -> Result<String, RuntimeError> {
        let kind = format!("{CONVERSATION_KIND_PREFIX}{name}");
        let described = machine.descriptor().kind;
        if described != kind {
            // 注册键取自 name，而 Hub 的路由键取自 descriptor：不一致就会注册到
            // 一个没人会用的键上，提交时才报 UnknownKind，错误点离原因很远。
            return Err(RuntimeError::Register {
                kind,
                reason: format!("machine descriptor kind mismatch: {described}"),
            });
        }
        // Hub 先于注册：没有 runtime 时不必走到 replace 才发现。
        let hub = self.hub()?;
        match hub.register(Arc::clone(&machine)) {
            Ok(()) => {}
            // 已注册：会话执行体是一次性实例，相邻两次派发之间必须换掉上一个。
            Err(MachineError::Illegal { .. }) => {
                hub.replace(&kind, machine)
                    .map_err(|err| register_error(&kind, err))?;
            }
            Err(err) => return Err(register_error(&kind, err)),
        }
        Ok(kind)
    }

    fn kind_for(name: &str) -> String {
        format!("{AGENT_KIND_PREFIX}{name}")
    }
}

fn register_error(kind: &str, err: MachineError) -> RuntimeError {
    RuntimeError::Register {
        kind: kind.to_string(),
        reason: err.to_string(),
    }
}

/// 返回 trim 后的名字：调用方必须用它拼 kind、也用它回显，否则 `" a "` 会拼出
/// `agent:a` 却回显 `" a "`，模型对不上自己提交的东西。
///
/// 字符集收紧到 `[A-Za-z0-9_-]` 后，结构上排除了 `/`、`\`、`.`、`..`、空格与 `:` ——
/// 唯一消费点是 `agents_dir.join(name).join("agent.md")`。
pub fn validate_agent_name(raw: &str) -> Result<&str, RuntimeError> {
    let name = raw.trim();
    let reason = if name.is_empty() {
        Some("must not be empty")
    } else if name.len() > MAX_AGENT_NAME_BYTES {
        Some("must be at most 64 bytes")
    } else if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        Some("only ASCII letters, digits, '_' or '-'")
    } else {
        None
    };
    reason.map_or(Ok(name), |reason| {
        Err(RuntimeError::InvalidAgentName {
            agent_name: raw.to_string(),
            reason: reason.to_string(),
        })
    })
}

/// 中毒不致命：两张表里都是普通数据，沿用中毒前的状态比让整个 runtime 失效更接近真实。
fn lock<'a, T>(mutex: &'a Mutex<T>, what: &str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        warn!(
            table = what,
            "machine runtime lock poisoned; continuing with recovered state"
        );
        poisoned.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use chrono::Utc;
    use model_provider::ToolCall;
    use uuid::Uuid;

    use super::*;
    use crate::agent::test_support::{
        StaticTool, completed, scripted_agent, scripted_agent_with_tools, tool_call_response,
    };
    use crate::machine::model::{
        TaggedJson, Task, TaskContext, TaskId, TaskOutcome, TaskSnapshot, TaskSource,
    };
    use crate::machine::{MachineDescriptor, SinkError, TaskSink, TaskState};
    use crate::tools::Content;

    fn test_config() -> HubConfig {
        HubConfig {
            emit_min_interval: Duration::ZERO,
            scan_interval: Duration::from_millis(10),
            terminal_grace: Duration::from_millis(50),
            cancel_grace: Duration::from_millis(50),
            ..HubConfig::default()
        }
    }

    fn prompt_task() -> Task {
        Task {
            // Hub 会覆盖 id 与 kind。
            id: TaskId(Uuid::nil()),
            kind: String::new(),
            input: TaggedJson {
                tag: "prompt".to_string(),
                payload: serde_json::Value::String("hi".to_string()),
            },
            context: TaskContext {
                scope: None,
                data: None,
            },
            source: TaskSource::External {
                principal: "tester".to_string(),
            },
            deadline: None,
            labels: BTreeMap::new(),
            created_at: Utc::now(),
        }
    }

    /// 跑一单并取回终态文本：`ensure_machine` 的效果只有「路由到哪台 machine」可观测。
    async fn run_once(runtime: &MachineRuntime, kind: &str) -> String {
        let hub = runtime
            .hub()
            .expect("the hub is available inside a runtime");
        let id = hub.submit(kind, prompt_task()).await.expect("submit");
        let snapshot = hub
            .await_terminal(&id, Some(Duration::from_secs(2)))
            .await
            .expect("the task reaches a terminal state");
        snapshot
            .outcome
            .and_then(|outcome| outcome.output)
            .and_then(|output| output.payload.as_str().map(str::to_string))
            .expect("a successful turn carries a text output")
    }

    /// 没有 tokio runtime 时必须报错，而不是把 `tokio::spawn` 的 panic 交给调用方；
    /// 失败不得被缓存 —— 之后进入 runtime 仍要能建出来，且只建一次。
    #[test]
    fn hub_failure_is_reported_and_never_cached() {
        let runtime = MachineRuntime::new();
        assert!(
            matches!(runtime.hub(), Err(RuntimeError::NoRuntime)),
            "a hub cannot be built without a tokio runtime"
        );

        let tokio_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build a tokio runtime");
        let (first, second) = tokio_runtime.block_on(async { (runtime.hub(), runtime.hub()) });
        let first = first.expect("the hub is built once a runtime is available");
        let second = second.expect("the second call reuses the cached hub");
        assert!(
            Arc::ptr_eq(&first, &second),
            "a successful build must be cached, not repeated"
        );
    }

    /// 每次 `load()` 都给新的 `Arc<Agent>`（生产路径就是这样）：必须 `replace`，
    /// 否则 `save_agent` 之后的任务仍跑旧配置。
    #[tokio::test]
    async fn a_new_agent_instance_replaces_the_registered_machine() {
        let runtime = Arc::new(MachineRuntime::with_hub_config(test_config()));
        let (old_agent, _old_provider) = scripted_agent(vec![completed("old")]);
        let (new_agent, _new_provider) = scripted_agent(vec![completed("new")]);

        let loaded = Arc::clone(&old_agent);
        let kind = runtime
            .ensure_machine("worker", || Ok(Arc::clone(&loaded)))
            .expect("the first submission registers the machine");
        assert_eq!(kind, "agent:worker");
        assert_eq!(run_once(&runtime, &kind).await, "old");

        // 同一份 Arc 已注册：什么都不该重装。
        let loaded = Arc::clone(&old_agent);
        assert_eq!(
            runtime
                .ensure_machine("worker", || Ok(Arc::clone(&loaded)))
                .expect("re-registering the same agent is a no-op"),
            kind
        );

        let loaded = Arc::clone(&new_agent);
        assert_eq!(
            runtime
                .ensure_machine("worker", || Ok(Arc::clone(&loaded)))
                .expect("a new agent instance replaces the machine"),
            kind,
            "the kind is derived from the name, so it must not change on replace"
        );
        assert_eq!(
            run_once(&runtime, &kind).await,
            "new",
            "the submitted task must run on the freshly loaded agent"
        );
    }

    /// 非法名一律在加载 agent 之前就被拒：既不白读文件，也不留下 machine。
    #[test]
    fn names_outside_the_allowed_charset_are_rejected_before_loading() {
        let runtime = MachineRuntime::new();
        let mut rejected = vec![
            "",
            "  ",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "a b",
            "a:b",
            "agent:name",
        ];
        let too_long = "x".repeat(MAX_AGENT_NAME_BYTES + 1);
        rejected.push(&too_long);

        for raw in rejected {
            let result =
                runtime.ensure_machine(raw, || panic!("no agent may be loaded for {raw:?}"));
            assert!(
                matches!(result, Err(RuntimeError::InvalidAgentName { .. })),
                "name {raw:?} must be rejected before the agent is loaded: {result:?}"
            );
        }
    }

    /// 记录经过 `on_after_tool` 的工具名 —— 只证明「hook 真的挂到了执行体上」。
    #[derive(Default)]
    struct ToolRecordingHook {
        tools: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl LooperHook for ToolRecordingHook {
        async fn on_after_tool(
            &self,
            _turn_index: usize,
            tool_call: &ToolCall,
            _result: &str,
            _is_error: bool,
        ) {
            self.tools
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(tool_call.function.name.clone());
        }
    }

    /// 注入的 hook 必须进到注册参数里；未注入时不得凭空带 hook
    /// （没有 hook 就没有观察，被派发的 agent 再派发出去的任务会静默）。
    ///
    /// 变异方法：`machine_config` 里写 `..AgentMachineConfig::default()`
    /// 而不填 `looper_config` ⇒ 已注入时长度断言变红。
    #[test]
    fn machine_config_carries_the_installed_looper_hooks() {
        let runtime = MachineRuntime::new();
        assert!(
            runtime
                .machine_config("agent:a".to_string())
                .looper_config
                .hooks
                .is_empty(),
            "no hook was installed, so none may be injected"
        );

        runtime.set_looper_hooks(vec![Arc::new(ToolRecordingHook::default())]);
        assert_eq!(
            runtime
                .machine_config("agent:a".to_string())
                .looper_config
                .hooks
                .len(),
            1,
            "the injected hook must reach the machine config"
        );
    }

    /// 端到端：注册的 machine 跑一轮带工具调用的 turn，注入的 hook 收到
    /// `on_after_tool`。这是「machine 执行体也带 hook」的可判红形态 ——
    /// 只比长度挡不住「配置被快照但没交给 looper」。
    ///
    /// 变异方法：`ensure_machine_named` 改回 `AgentMachineConfig { kind, ..Default }`
    /// ⇒ 工具调用一次都不会被记录。
    #[tokio::test]
    async fn an_installed_hook_observes_the_tool_calls_of_registered_machines() {
        let runtime = Arc::new(MachineRuntime::with_hub_config(test_config()));
        let hook = Arc::new(ToolRecordingHook::default());
        runtime.set_looper_hooks(vec![hook.clone()]);

        let (agent, _provider) = scripted_agent_with_tools(
            vec![
                tool_call_response("c1", "noop", serde_json::json!({})),
                completed("done"),
            ],
            vec![Box::new(StaticTool::new(
                "noop",
                Content::Text("ok".into()),
            ))],
        );
        let kind = runtime
            .ensure_machine("worker", || Ok(Arc::clone(&agent)))
            .expect("register the machine");

        assert_eq!(run_once(&runtime, &kind).await, "done");
        assert_eq!(
            *hook
                .tools
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec!["noop".to_string()],
            "the injected hook must be invoked by the machine's looper"
        );
    }

    /// 会话执行体替身：接单即交付一段固定文本（用来分辨新旧实例）。
    struct TextMachine {
        kind: String,
        text: String,
    }

    fn conversation_kind() -> String {
        format!("{CONVERSATION_KIND_PREFIX}@master")
    }

    fn text_machine(text: &str) -> Arc<dyn Machine> {
        Arc::new(TextMachine {
            kind: conversation_kind(),
            text: text.to_string(),
        })
    }

    #[async_trait::async_trait]
    impl Machine for TextMachine {
        fn descriptor(&self) -> MachineDescriptor {
            MachineDescriptor {
                kind: self.kind.clone(),
                state_tag: "text".to_string(),
                input_tag: "prompt".to_string(),
                description: "test double for the conversation machine".to_string(),
            }
        }

        async fn submit(&self, _task: Task, sink: TaskSink) -> Result<(), MachineError> {
            sink.begin().await.map_err(sink_unavailable)?;
            sink.finish(
                TaskState::Completed,
                TaskOutcome {
                    output: Some(TaggedJson {
                        tag: "text".to_string(),
                        payload: serde_json::Value::String(self.text.clone()),
                    }),
                    error: None,
                },
            )
            .await
            .map_err(sink_unavailable)
        }

        async fn cancel(&self, _id: &TaskId) -> Result<(), MachineError> {
            Ok(())
        }

        async fn snapshot(&self, id: &TaskId) -> Result<TaskSnapshot, MachineError> {
            Err(MachineError::NotFound { id: *id })
        }
    }

    fn sink_unavailable(err: SinkError) -> MachineError {
        MachineError::Unavailable {
            reason: err.to_string(),
        }
    }

    /// 会话执行体按独立 kind 注册/替换：重复注册换掉实例，`agent:<name>` 那一格
    /// 不受任何影响 —— 取消按 kind 现查，共用的 kind 会打断在飞任务的取消转发。
    #[tokio::test]
    async fn instance_registration_uses_its_own_kind_and_never_touches_the_agent_kind() {
        let runtime = Arc::new(MachineRuntime::with_hub_config(test_config()));
        // 两轮剧本：替换会话执行体前后各跑一轮，证明两次都跑在 agent machine 上。
        let (agent, _provider) = scripted_agent(vec![completed("done"), completed("again")]);
        let agent_kind = runtime
            .ensure_machine_named("@master", || Ok(Arc::clone(&agent)))
            .expect("register the agent machine");
        assert_eq!(agent_kind, "agent:@master");

        let kind = runtime
            .ensure_machine_instance("@master", text_machine("old"))
            .expect("the first registration succeeds");
        assert_eq!(kind, conversation_kind());
        assert_eq!(run_once(&runtime, &kind).await, "old");
        assert_eq!(run_once(&runtime, &agent_kind).await, "done");

        // 换一份执行体：相邻两次派发之间替换是常态。
        assert_eq!(
            runtime
                .ensure_machine_instance("@master", text_machine("new"))
                .expect("a fresh instance replaces the previous one"),
            kind,
            "the kind is derived from the name, so it must not change on replace"
        );
        assert_eq!(
            run_once(&runtime, &kind).await,
            "new",
            "the submitted task must run on the freshly registered instance"
        );
        assert_eq!(
            run_once(&runtime, &agent_kind).await,
            "again",
            "replacing the conversation instance must not disturb the agent machine"
        );
    }

    /// 注册键与描述符不一致一律拒绝：否则会注册到一个没人会用的 key 上，
    /// 提交时才报 UnknownKind，错误点离原因很远。
    #[tokio::test]
    async fn an_instance_whose_kind_disagrees_with_its_name_is_rejected() {
        let runtime = MachineRuntime::with_hub_config(test_config());
        let machine: Arc<dyn Machine> = Arc::new(TextMachine {
            kind: "conversation:someone-else".to_string(),
            text: "x".to_string(),
        });
        let err = runtime
            .ensure_machine_instance("@master", machine)
            .expect_err("a mismatched descriptor must not register");
        assert!(
            matches!(err, RuntimeError::Register { .. }),
            "register failures carry the kind: {err}"
        );
    }

    /// 返回值必须是 trim 后的名字：调用方要拿它拼 kind，也要拿它回显。
    #[test]
    fn agent_names_are_trimmed_and_byte_bounded() {
        assert_eq!(
            validate_agent_name(" ok_agent-1 ").expect("the name is valid"),
            "ok_agent-1"
        );
        let longest = "y".repeat(MAX_AGENT_NAME_BYTES);
        assert_eq!(
            validate_agent_name(&longest).expect("64 bytes is still valid"),
            longest
        );
        assert!(
            matches!(
                validate_agent_name(&format!("{longest}y")),
                Err(RuntimeError::InvalidAgentName { .. })
            ),
            "65 bytes exceeds the bound"
        );
    }
}
