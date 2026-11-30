// ============================================================================
// workspace_tools — 工作空间的创建 / 打开 / 跨空间派发
// ============================================================================
//
// 一个 workspace 就是一个 agent team 的工作空间：目录里的 `.workspace.json`
// 记录它属于哪个团队、叫什么、要做什么；实例化后，跨空间派发永远只找该团队的
// `@master`，调用方不需要知道内部 agent / skill / MCP 的细节。
//
// 三个工具共享一个进程级 [`WorkspaceHub`]：按规范化绝对路径索引已打开的
// `WorkSpace`，同一目录只会实例化一次。工具只持 `Weak<WorkspaceHub>`，与
// `machine_runtime` 同一条纪律 —— 否则 Hub → WorkSpace → Agent → 工具 → Hub
// 会闭合，实例永远无法释放。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use model_provider::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;
use tracing::{debug, warn};
use uuid::Uuid;

use super::machine_tool::{
    LABEL_OUTPUT_RETENTION, LABEL_OUTPUT_TRUNCATED, LABEL_SOURCE, RETENTION_DIGEST_ONLY,
    RETENTION_FULL, RETENTION_NONE, SOURCE_LEDGER, SOURCE_LIVE, TRUNCATED_LABEL, build_task,
    render_cancel, render_task_await, render_task_status, text_output,
};
use super::task_id::{TaskIdScope, resolve_task_id};
use super::{Content, StringError, ToolDyn, ToolError};
use crate::agent::{Agent, AgentError, MASTER_AGENT_NAME};
use crate::config::{SystemConfig, system_config};
use crate::machine::runtime::RuntimeError;
use crate::machine::{
    Machine, MachineError, MachineRuntime, ObsStream, OutputView, Progress, TaggedJson, TaskFilter,
    TaskHub, TaskId, TaskOutcome, TaskSnapshot, TaskSource, TaskState,
};
use crate::workspace::manifest::{self, ManifestError, WorkspaceManifest};
use crate::workspace::{WorkDir, WorkSpace};

/// 派发任务在 Hub 台账里的来源标签。
const DISPATCH_ORIGIN: &str = "dispatch_to_workspace";
/// 会话模式任务自带的标签：观察侧与 UI 据此区分「这条任务在空间会话里跑」。
const LABEL_DISPATCH_MODE: &str = "dispatch_mode";
/// 回执正文上限：与 `run_machine_task` 的单任务预览同档。
const MAX_OUTPUT_CHARS: usize = 8 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 300;
const MAX_TIMEOUT_SECS: u64 = 3600;
/// `action=output` 的一页默认长度（字符）：一次给太多会顶掉调用方的上下文。
const DEFAULT_OUTPUT_LIMIT_CHARS: usize = 32_000;
/// 单页上限：正文本身可达 100 万字符，一页全塞进来就不再是分页。
const MAX_OUTPUT_LIMIT_CHARS: usize = 200_000;
const MAX_DEADLINE_SECS: u64 = 86_400;
const MAX_LABEL_CHARS: usize = 128;
const MAX_NAME_CHARS: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 8 * 1024;
const MAX_PROMPT_CHARS: usize = 64 * 1024;

// ============================================================================
// 错误
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceToolError {
    #[error("'{field}' must be an absolute path: {path}")]
    NotAbsolute { field: &'static str, path: String },
    #[error("workspace directory does not exist: {path}")]
    DirMissing { path: String },
    #[error("invalid label: {reason}")]
    InvalidLabel { reason: String },
    #[error("workspace '{dir}' is not open; pass a label to open it")]
    LabelRequired { dir: String },
    #[error("workspace '{dir}' is already open under a different label")]
    LabelMismatch { dir: String },
    #[error("workspace '{dir}' is not open; open_workspace it first")]
    NotOpen { dir: String },
    #[error("workspace '{dir}' is closing; retry after the close finishes")]
    Busy { dir: String },
    /// 与 [`Busy`](Self::Busy) 分开：那是空间正在关闭，这是空间里有东西在跑。
    /// `reason` 的形状是 `"<blocker>: <detail>"`，派发侧读第一个词就能决策。
    #[error("workspace '{dir}' is occupied: {reason}")]
    WorkspaceOccupied { dir: String, reason: String },
    #[error("team '{team}' does not exist or is not a directory")]
    TeamMissing { team: String },
    #[error("team '{team}' has no @master agent")]
    NoMasterAgent { team: String },
    #[error("workspace manifest not found at '{path}'")]
    ManifestMissing { path: String },
    #[error("process-level SystemConfig is not installed; call install_system_config at startup")]
    ConfigUnavailable,
    #[error("process-level workspace hub is gone")]
    HubGone,
    #[error("workspace runtime is gone")]
    RuntimeGone,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("workspace manifest error: {0}")]
    Manifest(#[from] ManifestError),
    #[error("workspace open failed: {0}")]
    Open(#[from] WorkspaceOpenError),
    #[error("machine runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("task hub error: {0}")]
    Machine(#[from] MachineError),
    #[error("task ledger query failed: {0}")]
    Ledger(String),
    #[error(
        "task '{id}' was orphaned: its workspace closed or was lost before it finished; no result can be recovered"
    )]
    TaskOrphaned { id: TaskId },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("background open task failed: {0}")]
    Join(String),
}

impl From<WorkspaceToolError> for ToolError {
    fn from(err: WorkspaceToolError) -> Self {
        ToolError::ToolCallError(Box::new(err))
    }
}

// ============================================================================
// 公开载荷
// ============================================================================

/// 一个已创建或已打开的工作空间。刻意不含 agent / skill / mcp 名单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceInfo {
    pub dir: String,
    pub name: String,
    pub description: String,
    pub team: String,
    pub session_id: String,
    pub created_at: String,
    pub already_open: bool,
}

/// 派发模式：同一份任务身份，两种执行体。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DispatchMode {
    /// 独立的临时 looper：与目标空间的会话无关，可并行。
    #[default]
    Task,
    /// 目标空间 `@master` 会话里的一轮对话：空间可见、可控制、有历史。
    Conversation,
}

impl DispatchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Conversation => "conversation",
        }
    }

    /// 非法值在这里就拒：交给下游只会变成「未知 mode」，错误点离原因更远。
    pub fn parse(raw: &str) -> Result<Self, WorkspaceToolError> {
        match raw {
            "task" => Ok(Self::Task),
            "conversation" => Ok(Self::Conversation),
            other => Err(WorkspaceToolError::InvalidArgument(format!(
                "mode must be \"{}\" or \"{}\", got \"{other}\"",
                Self::Task.as_str(),
                Self::Conversation.as_str()
            ))),
        }
    }
}

/// 回执里 `mode` 的缺省值：老回执（无此字段）读出来就是 task 模式。
fn default_mode_task() -> String {
    DispatchMode::Task.as_str().to_string()
}

/// 一次跨空间派发的回执。
///
/// `Deserialize` 供观察侧从工具结果原文还原：hook 只认这个形状，不猜其它包装。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchReceipt {
    pub dispatch_id: String,
    pub task_id: String,
    pub workspace: String,
    pub state: String,
    /// 仅 `wait=true` 且任务成功终态时非空。
    pub output: Option<String>,
    /// `wait=true` 到点仍未终态：任务没有取消，只是本次没等到。
    pub timed_out: bool,
    /// 本次派发用的模式，取值见 [`DispatchMode`]。
    #[serde(default = "default_mode_task")]
    pub mode: String,
}

// ============================================================================
// Handle / Opener — WorkspaceHub 的唯一实例来源
// ============================================================================

/// 已打开工作空间的公开能力面。
///
/// daemon 会持有本 trait 对象跑会话，`label` 是可覆盖的逻辑名字（默认等于
/// `user_id`）：`WorkSpace::open` 的 `user_id` 在 daemon 里是 team / kb_scope，
/// 而 `check_label` 需要的是对外展示的 label。
pub trait WorkspaceHandle: Send + Sync {
    /// 底层 `WorkSpace`。daemon 用它跑会话。
    fn workspace(&self) -> Arc<WorkSpace>;
    /// 传给 `WorkSpace::open` 的值（daemon 里是 team_id / kb_scope）。
    fn user_id(&self) -> &str;
    /// 逻辑 label，供 `check_label` 使用。daemon 可覆盖。
    fn label(&self) -> &str {
        self.user_id()
    }
    fn master_agent(&self) -> Result<Arc<Agent>, AgentError>;
    fn machine_runtime(&self) -> Weak<MachineRuntime>;
    /// 会话模式派发：宿主准入 + 执行体。`None` = 本宿主不支持会话模式
    /// （含「宿主尚未装配完」），此时另一模式与 `run_machine_task` 完全走原路。
    ///
    /// 每次调用返回一个新对象：调用方不缓存、不跨 dispatch 复用。
    fn conversation_dispatch(&self) -> Option<Arc<dyn ConversationDispatch>> {
        None
    }
}

/// 会话模式的宿主缝：准入（是否需要排队由宿主决定）与执行体都在宿主侧。
///
/// core 只保证守卫的 drop 时机 —— 准入锁的实现、空闲判据的数据源都不进 core。
#[async_trait]
pub trait ConversationDispatch: Send + Sync {
    /// task 模式准入：持准入锁查「本空间是否有会话任务在飞」，有则 `Err(reason)`。
    /// 返回的守卫**必须持有到 `hub.submit` 返回之后**再 drop。
    async fn admit_task(&self) -> Result<TaskAdmission, String>;

    /// 会话模式准入：持准入锁做空闲预检。
    /// `Err(reason)` = 忙，零副作用（不建会话、不建任务、不写任何表）。
    async fn admit_conversation(&self) -> Result<ConversationAdmission, String>;
}

/// 准入守卫：只负责「活到 submit 返回」。
///
/// 持 `OwnedMutexGuard`（`'static`，可跨 crate 传递、可跨 await 持有，unwind 时
/// 随栈展开释放，且 tokio 的 Mutex 不毒化）。
// 字段只为 Drop 时机而存在，本 crate 没有读它的地方。
#[allow(dead_code)]
pub struct TaskAdmission(OwnedMutexGuard<()>);

impl TaskAdmission {
    pub fn new(guard: OwnedMutexGuard<()>) -> Self {
        Self(guard)
    }
}

/// 会话模式的准入结果：一次性执行体 + 与 [`TaskAdmission`] 同一把锁的守卫。
pub struct ConversationAdmission {
    /// 一次性执行体，`kind` = `conversation:<name>`。
    pub machine: Arc<dyn Machine>,
    /// 只为 drop 而存在：`submit` 返回后由 core 随本结构体释放。
    _guard: OwnedMutexGuard<()>,
}

impl ConversationAdmission {
    pub fn new(machine: Arc<dyn Machine>, guard: OwnedMutexGuard<()>) -> Self {
        Self {
            machine,
            _guard: guard,
        }
    }
}

/// 一次打开请求。`dir` 必须已规范化（`ensure_open` 负责）。
pub struct OpenRequest {
    pub dir: PathBuf,
    pub label: Option<String>,
    pub config: Arc<SystemConfig>,
}

/// 打开失败的统一载体：opener 可以返回任意错误源，Hub 不关心种类。
#[derive(Debug, thiserror::Error)]
#[error("workspace open failed: {0}")]
pub struct WorkspaceOpenError(pub Box<dyn std::error::Error + Send + Sync>);

impl WorkspaceOpenError {
    fn new(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(err))
    }
}

/// `WorkSpace::open` 的唯一调用点，抽成 trait 让测试与 daemon 可替换实现。
#[async_trait]
pub trait WorkspaceOpener: Send + Sync {
    async fn open(&self, req: OpenRequest) -> Result<Arc<dyn WorkspaceHandle>, WorkspaceOpenError>;
}

/// 台账专有的失联态：行存在但结果再也拿不回来（空间被强制关闭 / 运行期失联）。
/// 不是 [`TaskState`]，快照模型表示不了，读取侧报 [`WorkspaceToolError::TaskOrphaned`]。
/// 字面量只在这里定义，daemon 的 `TASK_ORPHAN_STATE` 从这里取。
pub const LEDGER_ORPHAN_STATE: &str = "orphan";

/// 台账里一条终态任务的可读副本。
///
/// 在 `TaskHub` 不认识这个 id（上一个进程的任务）或空间根本没开时被读取：
/// `output` 是落库时的正文，`result_digest` 只在正文没留存时有值 —— 两者不可
/// 互相冒充。
#[derive(Clone)]
pub struct LedgerTask {
    pub task_id: String,
    pub state: String,
    pub output: Option<String>,
    /// `output` 自己就被落库上限截断过：它不是原文的完整副本。
    pub output_truncated: bool,
    pub result_digest: Option<String>,
    pub terminal_at: Option<String>,
    pub dispatch_id: Option<String>,
}

/// 台账里一条终态行的正文。分页只要正文与它的长度口径：其余列对它没有用处，
/// 而正文本身可达 100 万字符。
pub struct LedgerOutput {
    pub state: String,
    pub output: Option<String>,
    pub output_truncated: bool,
    pub result_digest: Option<String>,
}

/// 台账读端。`peco-core` 不感知 SQLite，实现由宿主注入（daemon 指向 `d_dispatches`）。
///
/// 手写 `Pin<Box<dyn Future>>` 而不是引入 `async-trait`：与本文件的 `ToolDyn::call`
/// 保持同一种形状，少一个只在少数 trait 上生效的宏。
pub trait TaskLedger: Send + Sync {
    /// 只返回终态行：运行中的任务没有可交付的正文，回退会把「本进程没有句柄」
    /// 谎报成「有」。
    fn find_terminal<'a>(
        &'a self,
        work_dir: &Path,
        task_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<LedgerTask>, String>> + Send + 'a>>;

    /// 按 task 取正文，`action=output` 的唯一来源。
    ///
    /// 与 [`Self::find_terminal`] 分开：呈现用的快照走预览，而分页要的是原样
    /// 正文，不该先经过那条路径。
    fn find_output<'a>(
        &'a self,
        work_dir: &Path,
        task_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<LedgerOutput>, String>> + Send + 'a>>;

    /// 该目录记过的全部终态 task_id，前缀解析的候选来源。
    ///
    /// 与 [`Self::find_terminal`] 守同一条纪律（只回终态行）：候选集合一旦宽于精确
    /// 查找能命中的集合，前缀就会解析出一个随后报「不存在」的 id。
    fn list_terminal_ids<'a>(
        &'a self,
        work_dir: &Path,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>>;
}

/// 默认实现：读 `.workspace.json`、校验团队，再在阻塞线程池里 `WorkSpace::open`。
struct RealOpener;

struct RealHandle {
    ws: Arc<WorkSpace>,
}

impl WorkspaceHandle for RealHandle {
    fn workspace(&self) -> Arc<WorkSpace> {
        self.ws.clone()
    }

    fn user_id(&self) -> &str {
        self.ws.user_id()
    }

    fn master_agent(&self) -> Result<Arc<Agent>, AgentError> {
        self.ws.get_master_agent()
    }

    fn machine_runtime(&self) -> Weak<MachineRuntime> {
        self.ws.machine_runtime()
    }
}

#[async_trait]
impl WorkspaceOpener for RealOpener {
    async fn open(&self, req: OpenRequest) -> Result<Arc<dyn WorkspaceHandle>, WorkspaceOpenError> {
        let label = req.label.ok_or_else(|| {
            WorkspaceOpenError::new(WorkspaceToolError::LabelRequired {
                dir: req.dir.display().to_string(),
            })
        })?;
        let dir = req.dir;
        let config = req.config;
        // `WorkSpace::open` 是同步文件 IO + 大量装配，必须离开 async 线程。
        let opened = tokio::task::spawn_blocking(move || -> Result<_, WorkspaceToolError> {
            let manifest = read_manifest(&dir)?;
            let team = validate_team(Path::new(&manifest.team))?;
            let ws = WorkSpace::open(team, label, &config, WorkDir::new(dir))
                .map_err(WorkspaceOpenError::new)?;
            let ws = Arc::new(ws);
            ws.inject_deps();
            if !ws.has_master_agent() {
                return Err(WorkspaceToolError::NoMasterAgent {
                    team: ws.root().display().to_string(),
                });
            }
            Ok(ws)
        })
        .await
        .map_err(|err| WorkspaceOpenError::new(WorkspaceToolError::Join(err.to_string())))?
        .map_err(WorkspaceOpenError::new)?;
        Ok(Arc::new(RealHandle { ws: opened }))
    }
}

// ============================================================================
// WorkspaceHub — 进程级已打开实例表
// ============================================================================

pub struct WorkspaceHub {
    /// `None` = 每次打开时从进程级 [`SystemConfig`] 读取（生产路径）。
    config: Option<Arc<SystemConfig>>,
    opener: Arc<dyn WorkspaceOpener>,
    /// `None` = 只认本进程的 Hub；测试与无台账宿主保持零侵入。
    ledger: Option<Arc<dyn TaskLedger>>,
    instances: RwLock<HashMap<PathBuf, Arc<dyn WorkspaceHandle>>>,
    /// 正在关闭的目录：`get` 返回 `None`，`ensure_open` 返回 `Busy`。
    /// 实例仍留在 `instances` 里，直到 `finish_close` 摘除并在锁外 drop。
    closing: RwLock<HashSet<PathBuf>>,
    /// 按目录的单飞锁：只串行同一目录的打开/关闭，不同目录互不阻塞。
    open_locks: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    /// 是否用 `label` 做隔离校验（默认 true）。
    ///
    /// 单用户 daemon 的 label 只是展示名，工具侧的 `"local"` 与 DB 里的
    /// team_id 会天然不一致；这类宿主可关闭校验，改为「路径即身份」。
    label_enforcement: bool,
}

impl Default for WorkspaceHub {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceHub {
    pub fn new() -> Self {
        Self {
            config: None,
            opener: Arc::new(RealOpener),
            ledger: None,
            instances: RwLock::new(HashMap::new()),
            closing: RwLock::new(HashSet::new()),
            open_locks: Mutex::new(HashMap::new()),
            label_enforcement: true,
        }
    }

    /// 显式绑定配置：测试与需要固定凭据的宿主使用。
    pub fn with_system_config(config: Arc<SystemConfig>) -> Self {
        Self {
            config: Some(config),
            ..Self::new()
        }
    }

    /// 替换 opener：测试注入与 daemon 自定义打开流程使用。
    pub fn with_opener(mut self, opener: Arc<dyn WorkspaceOpener>) -> Self {
        self.opener = opener;
        self
    }

    /// 注入台账读端：跨重启查终态任务的正文靠它，缺省时只认本进程的 Hub。
    pub fn with_ledger(mut self, ledger: Arc<dyn TaskLedger>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// 事后注入：Hub 已经进了 `Arc` 的宿主走这条（`with_ledger` 拿不到所有权）。
    pub fn set_ledger(&mut self, ledger: Arc<dyn TaskLedger>) {
        self.ledger = Some(ledger);
    }

    /// 关闭 `label` 一致性校验（默认开启）。
    ///
    /// 单用户 daemon 的隔离维度是路径而不是 label：工具侧可能传 `"local"`，
    /// 而 DB 行里存的是 team_id，两者永远不相等；此时应关闭校验，否则每次
    /// 复用已打开实例都会误报 `LabelMismatch`。
    pub fn with_label_enforcement(mut self, enforce: bool) -> Self {
        self.label_enforcement = enforce;
        self
    }

    /// 创建记录文件。不打开实例 —— 打开由 `open_workspace` / 首次派发负责。
    pub fn create(
        &self,
        dir: &Path,
        team: &Path,
        name: &str,
        description: &str,
    ) -> Result<WorkspaceInfo, WorkspaceToolError> {
        let dir = create_dir(dir)?;
        let team = validate_team(team)?;
        let name = required_text(name, "name", MAX_NAME_CHARS)?;
        let description = required_text(description, "description", MAX_DESCRIPTION_CHARS)?;

        let manifest = manifest::new_manifest(&name, &description, &team);
        manifest::write_exclusive(&dir, &manifest)?;
        Ok(WorkspaceInfo::from_manifest(&dir, &manifest, false))
    }

    /// 读取 `.workspace.json` 并实例化；已打开时直接复用。
    pub async fn open(
        &self,
        dir: &Path,
        label: Option<&str>,
    ) -> Result<WorkspaceInfo, WorkspaceToolError> {
        let dir = existing_dir(dir)?;
        let (_handle, already_open) = self.ensure_open_with_status(&dir, label).await?;
        let manifest = read_manifest(&dir)?;
        Ok(WorkspaceInfo::from_manifest(&dir, &manifest, already_open))
    }

    /// 向目标工作空间的 `@master` 派发一个任务。
    ///
    /// `wait=false` 只提交并返回 task_id；`wait=true` 等到终态或 `timeout_secs`。
    /// 等待超时不是取消：任务继续在目标 workspace 的 Hub 里运行。
    ///
    /// `mode` 决定任务在哪跑：独立临时 looper（可并行、空间不可见），或目标空间
    /// `@master` 会话里的一轮对话（要求该空间空闲，否则同步报错）。
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch(
        &self,
        dir: &Path,
        prompt: &str,
        wait: bool,
        deadline_secs: Option<u64>,
        timeout_secs: Option<u64>,
        mode: DispatchMode,
        label: Option<&str>,
    ) -> Result<DispatchReceipt, WorkspaceToolError> {
        let prompt = required_text(prompt, "prompt", MAX_PROMPT_CHARS)?;
        if let Some(secs) = deadline_secs
            && !(1..=MAX_DEADLINE_SECS).contains(&secs)
        {
            return Err(WorkspaceToolError::InvalidArgument(format!(
                "deadline_secs must be in 1..={MAX_DEADLINE_SECS}"
            )));
        }
        let timeout = Duration::from_secs(match timeout_secs {
            Some(secs) if (1..=MAX_TIMEOUT_SECS).contains(&secs) => secs,
            Some(secs) => {
                return Err(WorkspaceToolError::InvalidArgument(format!(
                    "timeout_secs must be in 1..={MAX_TIMEOUT_SECS}, got {secs}"
                )));
            }
            None => DEFAULT_TIMEOUT_SECS,
        });

        let dir = existing_dir(dir)?;
        let handle = self.ensure_open(&dir, label).await?;

        // 两个模式各自完成准入与提交：放锁点必须落在 submit 之后，写成一处才看得出持有期。
        let (hub, task_id) = match mode {
            DispatchMode::Task => {
                self.submit_task_mode(&dir, &handle, &prompt, deadline_secs, wait)
                    .await?
            }
            DispatchMode::Conversation => {
                self.submit_conversation_mode(&dir, &handle, &prompt, deadline_secs, wait)
                    .await?
            }
        };

        let snapshot = if wait {
            match hub.await_terminal(&task_id, Some(timeout)).await {
                Ok(snapshot) => snapshot,
                // 超时与订阅失败都归为 Unavailable：补一次快照判真实状态。
                Err(err) => {
                    debug!(task_id = %task_id, error = %err, "wait ended without a terminal snapshot");
                    hub.snapshot(&task_id).await?
                }
            }
        } else {
            hub.snapshot(&task_id).await?
        };

        Ok(DispatchReceipt {
            dispatch_id: Uuid::new_v4().simple().to_string(),
            task_id: task_id.to_string(),
            workspace: dir.display().to_string(),
            state: snapshot.state.as_str().to_string(),
            output: output_of(&snapshot),
            timed_out: wait && !snapshot.state.is_terminal(),
            mode: mode.as_str().to_string(),
        })
    }

    /// task 模式：宿主提供注入缝时多一道准入（会话任务在飞就同步拒绝），
    /// 没有注入缝时不多任何一步。
    async fn submit_task_mode(
        &self,
        dir: &Path,
        handle: &Arc<dyn WorkspaceHandle>,
        prompt: &str,
        deadline_secs: Option<u64>,
        wait: bool,
    ) -> Result<(Arc<TaskHub>, TaskId), WorkspaceToolError> {
        let admission = match handle.conversation_dispatch() {
            Some(dispatch) => Some(dispatch.admit_task().await.map_err(|reason| {
                WorkspaceToolError::WorkspaceOccupied {
                    dir: dir.display().to_string(),
                    reason,
                }
            })?),
            None => None,
        };

        let runtime = handle
            .machine_runtime()
            .upgrade()
            .ok_or(WorkspaceToolError::RuntimeGone)?;
        let kind = runtime.ensure_machine_named(MASTER_AGENT_NAME, || handle.master_agent())?;
        let hub = runtime.hub()?;

        let task = build_task(
            &kind,
            prompt,
            deadline_secs,
            handle.user_id(),
            !wait,
            DISPATCH_ORIGIN,
        );
        let task_id = hub.submit(&kind, task).await?;
        // 放锁点：submit 返回后 Hub 已收下这条任务，「谁在跑」的判据从此看得见它。
        drop(admission);
        Ok((hub, task_id))
    }

    /// 会话模式：任务成为目标空间 `@master` 会话里的一轮对话。
    ///
    /// 宿主没提供注入缝时与「宿主尚未装配完」同形，一律报不支持 —— 不确定能否
    /// 执行时不该悄悄退化成另一模式。
    async fn submit_conversation_mode(
        &self,
        dir: &Path,
        handle: &Arc<dyn WorkspaceHandle>,
        prompt: &str,
        deadline_secs: Option<u64>,
        wait: bool,
    ) -> Result<(Arc<TaskHub>, TaskId), WorkspaceToolError> {
        let dispatch = handle.conversation_dispatch().ok_or_else(|| {
            WorkspaceToolError::InvalidArgument(
                "conversation mode is not supported by this host".to_string(),
            )
        })?;
        // 准入守卫活到 submit 之后：预检与提交之间的窗口由它闭合。
        let admission = dispatch.admit_conversation().await.map_err(|reason| {
            WorkspaceToolError::WorkspaceOccupied {
                dir: dir.display().to_string(),
                reason,
            }
        })?;

        let runtime = handle
            .machine_runtime()
            .upgrade()
            .ok_or(WorkspaceToolError::RuntimeGone)?;
        // 独立 kind：会话执行体替换多少次都不动 `agent:<name>` 那一格。
        let kind =
            runtime.ensure_machine_instance(MASTER_AGENT_NAME, Arc::clone(&admission.machine))?;
        let hub = runtime.hub()?;

        let mut task = build_task(
            &kind,
            prompt,
            deadline_secs,
            handle.user_id(),
            !wait,
            DISPATCH_ORIGIN,
        );
        task.labels.insert(
            LABEL_DISPATCH_MODE.to_string(),
            DispatchMode::Conversation.as_str().to_string(),
        );
        let task_id = hub.submit(&kind, task).await?;
        // 放锁点：submit 返回后 Hub 已收下这条任务，反向排他的判据从此看得见它。
        drop(admission);
        Ok((hub, task_id))
    }

    // ── A 类查询：跨空间任务（事后取结果） ──────────────────────────────

    /// 读取任务快照，不自动打开空间：开着时活 Hub 优先；Hub 不认识这个 id、
    /// 或空间没开但装了台账时走台账终态行（关闭门槛保证关闭的空间没有在飞行）。
    /// 台账也没有才报「不存在」；没装台账时空间没开仍报 `NotOpen`。
    pub async fn task_snapshot(
        &self,
        dir: &Path,
        id: TaskId,
    ) -> Result<TaskSnapshot, WorkspaceToolError> {
        let hub = match self.runtime_for(dir) {
            Ok(runtime) => runtime.hub()?,
            Err(WorkspaceToolError::NotOpen { .. }) if self.ledger.is_some() => {
                return self.ledger_fallback(dir, id).await;
            }
            Err(err) => return Err(err),
        };
        match hub.snapshot(&id).await {
            Ok(snapshot) => Ok(snapshot),
            Err(MachineError::NotFound { .. }) => self.ledger_fallback(dir, id).await,
            Err(err) => Err(err.into()),
        }
    }

    /// 台账回退统一出口：命中即快照，orphan 行在 `ledger_snapshot` 里报错，无行报不存在。
    async fn ledger_fallback(
        &self,
        dir: &Path,
        id: TaskId,
    ) -> Result<TaskSnapshot, WorkspaceToolError> {
        match self.ledger_snapshot(dir, id).await? {
            Some(snapshot) => Ok(snapshot),
            None => Err(MachineError::NotFound { id }.into()),
        }
    }

    /// 台账里这条任务的终态快照；台账读不到或没有终态行时 `None`。
    /// orphan 行专门报错：报「不存在」会把「任务来过但结果没了」谎报成「没来过」。
    async fn ledger_snapshot(
        &self,
        dir: &Path,
        id: TaskId,
    ) -> Result<Option<TaskSnapshot>, WorkspaceToolError> {
        let Some(ledger) = self.ledger.as_ref() else {
            return Ok(None);
        };
        let row = ledger
            .find_terminal(&canonical(dir), &id.to_string())
            .await
            .map_err(WorkspaceToolError::Ledger)?;
        match row {
            Some(row) if row.state == LEDGER_ORPHAN_STATE => {
                Err(WorkspaceToolError::TaskOrphaned { id })
            }
            row => Ok(row.and_then(|row| snapshot_from_ledger(id, row))),
        }
    }

    /// 前缀解析的候选：本进程活 Hub ∪ 台账，两侧用同一个作用域键（目录）。
    ///
    /// 并集而非二选一：重启过的空间 Hub 里没有任何槽，而台账里有；活着的空间里
    /// 也有台账才记得的终态任务。同一个 id 两边都在时只留一份，否则它会被自己
    /// 变成一次假的歧义。
    async fn candidate_task_ids(&self, dir: &Path) -> Result<Vec<TaskId>, WorkspaceToolError> {
        let mut ids: Vec<TaskId> = match self.runtime_for(dir) {
            Ok(runtime) => runtime.hub()?.list(&TaskFilter::default()).await?,
            Err(WorkspaceToolError::NotOpen { .. }) if self.ledger.is_some() => Vec::new(),
            Err(err) => return Err(err),
        };
        if let Some(ledger) = self.ledger.as_ref() {
            let raw_ids = ledger
                .list_terminal_ids(&canonical(dir))
                .await
                .map_err(WorkspaceToolError::Ledger)?;
            // 台账里的 id 是文本列，历史行可能不是 uuid：这类行连精确查找都够不着
            // （入参必须先过 uuid 解析），故不进候选。
            for raw in raw_ids {
                let Ok(uuid) = Uuid::parse_str(&raw) else {
                    continue;
                };
                let id = TaskId(uuid);
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// `action=output` 的取数：本进程的活任务优先，其次台账。
    ///
    /// 与 [`Self::task_snapshot`] 同一条回退纪律，但给的是原样正文 ——
    /// 分页要的是原文，不是裁过的呈现预览。
    async fn task_output(&self, dir: &Path, id: TaskId) -> Result<TaskOutput, WorkspaceToolError> {
        let hub = match self.runtime_for(dir) {
            Ok(runtime) => runtime.hub()?,
            Err(WorkspaceToolError::NotOpen { .. }) if self.ledger.is_some() => {
                return self.ledger_output(dir, id).await;
            }
            Err(err) => return Err(err),
        };
        let snapshot = match hub.snapshot(&id).await {
            Ok(snapshot) => snapshot,
            Err(MachineError::NotFound { .. }) => return self.ledger_output(dir, id).await,
            Err(err) => return Err(err.into()),
        };
        if !snapshot.state.is_terminal() {
            return Ok(TaskOutput {
                source: SOURCE_LIVE,
                retention: None,
                body: None,
                digest: None,
                note: Some(format!(
                    "任务尚未终态（{}），没有可交付的正文；用 action=status 查看进度",
                    snapshot.state.as_str()
                )),
            });
        }
        let body = text_output(&snapshot);
        let note = match snapshot
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.output.as_ref())
        {
            Some(tagged) if body.is_none() => Some(format!(
                "正文不是文本载荷（tag={}），无法按字符分页",
                tagged.tag
            )),
            Some(_) => None,
            None => Some("任务终态但没有正文载荷".to_string()),
        };
        Ok(TaskOutput {
            source: SOURCE_LIVE,
            retention: Some(if body.is_some() {
                RETENTION_FULL
            } else {
                RETENTION_NONE
            }),
            body: body.map(str::to_string),
            digest: None,
            note,
        })
    }

    /// 台账里这条终态行的正文；与 [`Self::ledger_snapshot`] 一样，没有终态行
    /// 即不存在，orphan 行专门报错。
    async fn ledger_output(
        &self,
        dir: &Path,
        id: TaskId,
    ) -> Result<TaskOutput, WorkspaceToolError> {
        let Some(ledger) = self.ledger.as_ref() else {
            return Err(MachineError::NotFound { id }.into());
        };
        let row = ledger
            .find_output(&canonical(dir), &id.to_string())
            .await
            .map_err(WorkspaceToolError::Ledger)?;
        let Some(LedgerOutput {
            state,
            output,
            output_truncated,
            result_digest,
        }) = row
        else {
            return Err(MachineError::NotFound { id }.into());
        };
        if state == LEDGER_ORPHAN_STATE {
            return Err(WorkspaceToolError::TaskOrphaned { id });
        }
        if ledger_terminal_state(id, &state).is_none() {
            return Err(MachineError::NotFound { id }.into());
        }
        let (body, digest, note) = match (output, result_digest) {
            (Some(output), _) => {
                let note = output_truncated.then(|| {
                    "台账正文在落库时已按上限截断，原文更长；这里读到的是已留存部分".to_string()
                });
                (Some(output), None, note)
            }
            (None, Some(digest)) => (
                None,
                Some(digest),
                Some("全文未留存（任务早于 v11）：下面是摘要，原文长度不可考".to_string()),
            ),
            (None, None) => (
                None,
                None,
                Some("台账里既没有正文也没有摘要，这次输出无法取回".to_string()),
            ),
        };
        let retention = match (&body, &digest) {
            (Some(_), _) => RETENTION_FULL,
            (None, Some(_)) => RETENTION_DIGEST_ONLY,
            (None, None) => RETENTION_NONE,
        };
        Ok(TaskOutput {
            source: SOURCE_LEDGER,
            retention: Some(retention),
            body,
            digest,
            note,
        })
    }

    /// 列出目标空间里当前可观察的任务快照。
    ///
    /// 与 [`Self::task_snapshot`] 同一条纪律：不自动打开空间 —— 新建的 Hub 里
    /// 任务是空的，自动打开会把「这个空间没有在飞任务」与「空间本来就没开」
    /// 混成同一个答复。
    pub async fn list_tasks(
        &self,
        dir: &Path,
        filter: &TaskFilter,
    ) -> Result<Vec<TaskSnapshot>, WorkspaceToolError> {
        let hub = self.runtime_for(dir)?.hub()?;
        let ids = hub.list(filter).await?;
        let mut snapshots = Vec::with_capacity(ids.len());
        for id in ids {
            snapshots.push(hub.snapshot(&id).await?);
        }
        Ok(snapshots)
    }

    /// 等待任务进入终态。超时只返回错误，不取消任务。台账命中即视为终态，不再等；
    /// 空间没开但装了台账时没有可等的活任务：命中即终态，未命中立即报错，不阻塞。
    pub async fn await_task(
        &self,
        dir: &Path,
        id: TaskId,
        timeout: Option<Duration>,
    ) -> Result<TaskSnapshot, WorkspaceToolError> {
        let hub = match self.runtime_for(dir) {
            Ok(runtime) => runtime.hub()?,
            Err(WorkspaceToolError::NotOpen { .. }) if self.ledger.is_some() => {
                return self.ledger_fallback(dir, id).await;
            }
            Err(err) => return Err(err),
        };
        match hub.await_terminal(&id, timeout).await {
            Ok(snapshot) => Ok(snapshot),
            Err(MachineError::NotFound { .. }) => self.ledger_fallback(dir, id).await,
            Err(err) => Err(err.into()),
        }
    }

    /// 请求取消目标空间里的任务（幂等，只记录请求）。
    pub async fn cancel_task(&self, dir: &Path, id: TaskId) -> Result<(), WorkspaceToolError> {
        let hub = self.runtime_for(dir)?.hub()?;
        hub.cancel(&id).await?;
        Ok(())
    }

    /// 订阅目标空间里的任务观察流（首帧快照，随后增量）。
    pub async fn subscribe_task(
        &self,
        dir: &Path,
        id: TaskId,
    ) -> Result<ObsStream, WorkspaceToolError> {
        let hub = self.runtime_for(dir)?.hub()?;
        Ok(hub.subscribe(&id)?)
    }

    /// 目标空间已打开时返回其 runtime；**不自动打开**。
    fn runtime_for(&self, dir: &Path) -> Result<Arc<MachineRuntime>, WorkspaceToolError> {
        let dir = canonical(dir);
        let handle = self.get(&dir).ok_or_else(|| WorkspaceToolError::NotOpen {
            dir: dir.display().to_string(),
        })?;
        handle
            .machine_runtime()
            .upgrade()
            .ok_or(WorkspaceToolError::RuntimeGone)
    }

    // ── 单表读写 / 生命周期 ─────────────────────────────────────────────

    /// 已打开的实例；关闭中或未打开返回 `None`。
    pub fn get(&self, dir: &Path) -> Option<Arc<dyn WorkspaceHandle>> {
        let dir = canonical(dir);
        if self.is_closing(&dir) {
            return None;
        }
        let handle = self
            .instances
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&dir)
            .cloned();
        // `begin_close` 可能在两次读之间落地：再查一次，避免把关闭中的实例交出去。
        if self.is_closing(&dir) { None } else { handle }
    }

    /// 该目录当前是否处于打开状态（关闭中不算）。
    pub fn is_open(&self, dir: &Path) -> bool {
        self.get(dir).is_some()
    }

    /// 确保目录已打开，返回实例；`label` 只在冷打开时必需。
    pub async fn ensure_open(
        &self,
        dir: &Path,
        label: Option<&str>,
    ) -> Result<Arc<dyn WorkspaceHandle>, WorkspaceToolError> {
        self.ensure_open_with_status(dir, label)
            .await
            .map(|(handle, _)| handle)
    }

    /// 进入关闭态：此后 `get` 返回 `None`、`ensure_open` 返回 `Busy`。
    ///
    /// 实例不在这里 drop —— 真正的析构发生在 `finish_close`，且必须在锁外。
    pub async fn begin_close(&self, dir: &Path) -> Result<(), WorkspaceToolError> {
        let dir = canonical(dir);
        let lock = self.lock_for(&dir);
        let _guard = lock.lock().await;
        self.closing
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(dir);
        Ok(())
    }

    /// 摘除实例并允许重新打开。实例的 drop 在释放全部锁之后执行。
    pub async fn finish_close(&self, dir: &Path) {
        let dir = canonical(dir);
        let lock = self.lock_for(&dir);
        let removed = {
            let _guard = lock.lock().await;
            self.closing
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&dir);
            self.instances
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&dir)
        };
        // `Arc<WorkSpace>` 析构会连带 AgentManager / Hub，可能很慢：不得持锁。
        drop(removed);
    }

    /// 立即释放一个已打开实例（不经过 Closing 状态）。
    ///
    /// 实例的 drop 在释放 `instances` 写锁之后执行，理由同 `finish_close`。
    pub fn forget(&self, dir: &Path) -> bool {
        let dir = canonical(dir);
        let removed = self
            .instances
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&dir);
        let found = removed.is_some();
        drop(removed);
        found
    }

    /// 已打开实例的数量（测试与诊断）。
    pub fn open_count(&self) -> usize {
        self.instances
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, dir: &Path, handle: Arc<dyn WorkspaceHandle>) {
        let dir = canonical(dir);
        self.instances
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(dir, handle);
    }

    async fn ensure_open_with_status(
        &self,
        dir: &Path,
        label: Option<&str>,
    ) -> Result<(Arc<dyn WorkspaceHandle>, bool), WorkspaceToolError> {
        let dir = existing_dir(dir)?;
        let label = normalize_label(label)?;

        if let Some(handle) = self.get(&dir) {
            self.check_label(&handle, label.as_deref(), &dir)?;
            return Ok((handle, true));
        }

        // 同一目录的单飞：锁内二次查缓存，避免并发各建一份实例。
        let lock = self.lock_for(&dir);
        let _guard = lock.lock().await;
        if let Some(handle) = self.get(&dir) {
            self.check_label(&handle, label.as_deref(), &dir)?;
            return Ok((handle, true));
        }
        if self.is_closing(&dir) {
            return Err(WorkspaceToolError::Busy {
                dir: dir.display().to_string(),
            });
        }

        // 校验全部交给 opener：daemon 的 DB 行可能先于 marker 存在，label 语义也不同，
        // Hub 只负责路径规范化、缓存、关闭态与配置注入。
        let config = self.config()?;

        let handle = self
            .opener
            .open(OpenRequest {
                dir: dir.clone(),
                label,
                config,
            })
            .await
            .map_err(unwrap_open_error)?;

        self.instances
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(dir.clone(), handle.clone());
        Ok((handle, false))
    }

    fn config(&self) -> Result<Arc<SystemConfig>, WorkspaceToolError> {
        self.config
            .clone()
            .or_else(system_config)
            .ok_or(WorkspaceToolError::ConfigUnavailable)
    }

    fn check_label(
        &self,
        handle: &Arc<dyn WorkspaceHandle>,
        label: Option<&str>,
        dir: &Path,
    ) -> Result<(), WorkspaceToolError> {
        if self.label_enforcement {
            check_label(handle, label, dir)?;
        }
        Ok(())
    }

    fn is_closing(&self, dir: &Path) -> bool {
        self.closing
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(dir)
    }

    fn lock_for(&self, dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .open_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks
            .entry(dir.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

static HUB: OnceLock<Arc<WorkspaceHub>> = OnceLock::new();

/// 安装进程级 Hub。只能成功一次：已初始化时返回被拒的 `Arc`，调用方须自行处理。
///
/// daemon 在启动时先安装带自定义 opener 的 Hub；之后所有工具与
/// [`workspace_hub`] 都复用同一张实例表。
pub fn install_workspace_hub(hub: Arc<WorkspaceHub>) -> Result<(), Arc<WorkspaceHub>> {
    HUB.set(hub)
}

/// 进程级 Hub：所有工具共享同一张已打开实例表。未安装时惰性创建默认实现。
pub fn workspace_hub() -> Arc<WorkspaceHub> {
    HUB.get_or_init(|| Arc::new(WorkspaceHub::new())).clone()
}

impl WorkspaceInfo {
    fn from_manifest(dir: &Path, manifest: &WorkspaceManifest, already_open: bool) -> Self {
        Self {
            dir: dir.display().to_string(),
            name: manifest.name.clone(),
            description: manifest.description.clone(),
            team: manifest.team.clone(),
            session_id: manifest.session_id.clone(),
            created_at: manifest.created_at.clone(),
            already_open,
        }
    }
}

// ============================================================================
// 参数与路径校验
// ============================================================================

fn required_text(raw: &str, field: &str, max_chars: usize) -> Result<String, WorkspaceToolError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(WorkspaceToolError::InvalidArgument(format!(
            "{field} must not be empty"
        )));
    }
    if text.chars().count() > max_chars {
        return Err(WorkspaceToolError::InvalidArgument(format!(
            "{field} exceeds {max_chars} characters"
        )));
    }
    Ok(text.to_string())
}

fn normalize_label(label: Option<&str>) -> Result<Option<String>, WorkspaceToolError> {
    let Some(raw) = label else {
        return Ok(None);
    };
    let text = raw.trim();
    if text.is_empty() {
        return Err(WorkspaceToolError::InvalidLabel {
            reason: "must not be empty".to_string(),
        });
    }
    if text.chars().count() > MAX_LABEL_CHARS {
        return Err(WorkspaceToolError::InvalidLabel {
            reason: format!("must be at most {MAX_LABEL_CHARS} characters"),
        });
    }
    Ok(Some(text.to_string()))
}

fn check_label(
    handle: &Arc<dyn WorkspaceHandle>,
    label: Option<&str>,
    dir: &Path,
) -> Result<(), WorkspaceToolError> {
    if let Some(label) = label
        && label != handle.label()
    {
        return Err(WorkspaceToolError::LabelMismatch {
            dir: dir.display().to_string(),
        });
    }
    Ok(())
}

/// 创建目录并规范化；用于 `create_workspace`（目录允许不存在）。
fn create_dir(dir: &Path) -> Result<PathBuf, WorkspaceToolError> {
    if !dir.is_absolute() {
        return Err(WorkspaceToolError::NotAbsolute {
            field: "dir",
            path: dir.display().to_string(),
        });
    }
    std::fs::create_dir_all(dir)?;
    Ok(std::fs::canonicalize(dir)?)
}

/// 表键的规范化：失败时退回原路径（目录消失只影响 `get` 是否命中）。
fn canonical(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// 已存在的目录必须规范化成唯一路径：`/a/b`、`/a/b/`、`/a/c/../b` 是同一个空间。
fn existing_dir(dir: &Path) -> Result<PathBuf, WorkspaceToolError> {
    if !dir.is_absolute() {
        return Err(WorkspaceToolError::NotAbsolute {
            field: "dir",
            path: dir.display().to_string(),
        });
    }
    let canonical = std::fs::canonicalize(dir).map_err(|_| WorkspaceToolError::DirMissing {
        path: dir.display().to_string(),
    })?;
    if !canonical.is_dir() {
        return Err(WorkspaceToolError::DirMissing {
            path: dir.display().to_string(),
        });
    }
    Ok(canonical)
}

/// 团队能力根：必须是已存在的绝对目录，且装有 `@master`。
///
/// 先校验再 `WorkSpace::open` —— 后者会无条件 `create_dir_all`，拼错路径
/// 会静默造出一个空团队。
fn validate_team(team: &Path) -> Result<PathBuf, WorkspaceToolError> {
    if !team.is_absolute() {
        return Err(WorkspaceToolError::NotAbsolute {
            field: "team",
            path: team.display().to_string(),
        });
    }
    let canonical = std::fs::canonicalize(team).map_err(|_| WorkspaceToolError::TeamMissing {
        team: team.display().to_string(),
    })?;
    if !canonical.is_dir() {
        return Err(WorkspaceToolError::TeamMissing {
            team: team.display().to_string(),
        });
    }
    if !master_path(&canonical).is_file() {
        return Err(WorkspaceToolError::NoMasterAgent {
            team: canonical.display().to_string(),
        });
    }
    Ok(canonical)
}

fn master_path(team: &Path) -> PathBuf {
    team.join("agents").join(MASTER_AGENT_NAME).join("agent.md")
}

fn read_manifest(dir: &Path) -> Result<WorkspaceManifest, WorkspaceToolError> {
    manifest::read(dir)?.ok_or_else(|| WorkspaceToolError::ManifestMissing {
        path: manifest::manifest_path(dir).display().to_string(),
    })
}

/// opener 错误回到工具错误域。
///
/// `RealOpener` 抛出的就是 [`WorkspaceToolError`]（`LabelRequired` / `ManifestMissing` /
/// `NoMasterAgent` 等），解包后原样归还，既有工具与测试看到的变体不变；daemon 自定义
/// opener 的错误源不是本类型，包成 `Open` 保留原始错误链，由 Phase 3 自行 downcast。
fn unwrap_open_error(err: WorkspaceOpenError) -> WorkspaceToolError {
    let WorkspaceOpenError(boxed) = err;
    match boxed.downcast::<WorkspaceToolError>() {
        Ok(inner) => *inner,
        Err(boxed) => WorkspaceToolError::Open(WorkspaceOpenError(boxed)),
    }
}

fn output_of(snapshot: &crate::machine::TaskSnapshot) -> Option<String> {
    if snapshot.state != TaskState::Completed {
        return None;
    }
    let output = snapshot.outcome.as_ref()?.output.as_ref()?;
    if output.tag != "text" {
        return None;
    }
    output
        .payload
        .as_str()
        .map(|text| truncate_chars(text, MAX_OUTPUT_CHARS))
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max).collect();
    truncated.push('…');
    truncated
}

// ============================================================================
// create_workspace
// ============================================================================

pub struct CreateWorkspace {
    hub: Weak<WorkspaceHub>,
}

impl CreateWorkspace {
    pub fn new(hub: Weak<WorkspaceHub>) -> Self {
        Self { hub }
    }
}

impl ToolDyn for CreateWorkspace {
    fn name(&self) -> String {
        "create_workspace".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "create_workspace".to_string(),
            description: "Create a workspace record at dir/.workspace.json. A workspace is one \
                agent team's working space: the file records the team root, the workspace name, \
                its task description, a session id and the creation time. The directory is created \
                when missing; an existing .workspace.json is never overwritten. This only writes \
                the record — use open_workspace to instantiate it."
                .to_string(),
            parameters: json!({
                "type": "object",
                "required": ["dir", "team", "name", "description"],
                "properties": {
                    "dir": {
                        "type": "string",
                        "description": "Absolute path of the workspace directory. Created when missing."
                    },
                    "team": {
                        "type": "string",
                        "description": "Absolute path of the team root (contains agents/, skills/, knowledge/, workflows/ and agents/@master/agent.md)."
                    },
                    "name": {
                        "type": "string",
                        "description": "Short human-readable workspace name."
                    },
                    "description": {
                        "type": "string",
                        "description": "The concrete task this workspace is meant to accomplish."
                    }
                }
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                dir: String,
                team: String,
                name: String,
                description: String,
            }

            let parsed: Args = serde_json::from_str(&args).map_err(ToolError::JsonError)?;
            let hub = self.hub.upgrade().ok_or(WorkspaceToolError::HubGone)?;
            let info = hub.create(
                Path::new(&parsed.dir),
                Path::new(&parsed.team),
                &parsed.name,
                &parsed.description,
            )?;
            Ok(Content::Text(serde_json::to_string(&info)?))
        })
    }
}

// ============================================================================
// open_workspace
// ============================================================================

pub struct OpenWorkspace {
    hub: Weak<WorkspaceHub>,
    /// 宿主的身份（daemon 里就是 kb_scope）：模型不传 label 时的兜底。
    user_id: String,
}

impl OpenWorkspace {
    pub fn new(hub: Weak<WorkspaceHub>, user_id: String) -> Self {
        Self { hub, user_id }
    }
}

impl ToolDyn for OpenWorkspace {
    fn name(&self) -> String {
        "open_workspace".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "open_workspace".to_string(),
            description: "Read dir/.workspace.json and instantiate that workspace, returning its \
                record. label is optional: when omitted the host falls back to its own identity, \
                so a daemon host ignores this parameter (it already knows the kb_scope) while a \
                standalone host uses it as the workspace user id / knowledge scope on the first \
                open. A different label for an already-open workspace is rejected. The instance \
                stays open in this process until forgotten."
                .to_string(),
            parameters: json!({
                "type": "object",
                "required": ["dir"],
                "properties": {
                    "dir": {
                        "type": "string",
                        "description": "Absolute path of the workspace directory containing .workspace.json."
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional acting user id (external label). A daemon host ignores this parameter; a standalone host uses it as the workspace user id / knowledge scope on the first open. When omitted the host identity is used."
                    }
                }
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                dir: String,
                label: Option<String>,
            }

            let parsed: Args = serde_json::from_str(&args).map_err(ToolError::JsonError)?;
            // 缺省用宿主身份：daemon 的 kb_scope 就是它认的那个作用域，模型不必复述。
            let label = parsed.label.as_deref().unwrap_or(&self.user_id);
            let hub = self.hub.upgrade().ok_or(WorkspaceToolError::HubGone)?;
            let info = hub.open(Path::new(&parsed.dir), Some(label)).await?;
            Ok(Content::Text(serde_json::to_string(&info)?))
        })
    }
}

// ============================================================================
// dispatch_to_workspace
// ============================================================================

pub struct DispatchToWorkspace {
    hub: Weak<WorkspaceHub>,
}

impl DispatchToWorkspace {
    pub fn new(hub: Weak<WorkspaceHub>) -> Self {
        Self { hub }
    }
}

impl ToolDyn for DispatchToWorkspace {
    fn name(&self) -> String {
        "dispatch_to_workspace".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "dispatch_to_workspace".to_string(),
            description:
                "Hand a task to a workspace's team master (@master) and return a receipt. \
                The target is addressed by its directory; it is opened automatically when needed, \
                in which case label is required. By default the task runs in an independent \
                ephemeral looper (mode=task): it is invisible to the target space's conversation. \
                With mode=conversation the task runs as one turn inside the target space's \
                @master space conversation, so the history there is what the target sees. By \
                default this does not wait: it returns dispatch_id and task_id right after \
                submission. Set wait=true to block until the task is terminal or timeout_secs \
                (default 300) elapses; a wait timeout never cancels the task. Callers cannot \
                choose internal agents."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "required": ["dir", "prompt"],
                "properties": {
                    "dir": {
                        "type": "string",
                        "description": "Absolute path of the target workspace directory."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The complete task description handed to the team master as one user message. In task mode it cannot see this conversation. In conversation mode it becomes your message in the target space's @master conversation, which does see that space's history."
                    },
                    "wait": {
                        "type": "boolean",
                        "default": false,
                        "description": "false (default): return right after submission. true: block until the task is terminal or timeout_secs elapses."
                    },
                    "deadline_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_DEADLINE_SECS,
                        "description": "Optional wall-clock budget for the dispatched task."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TIMEOUT_SECS,
                        "default": DEFAULT_TIMEOUT_SECS,
                        "description": "Upper bound for the wait phase when wait=true. Expiry is not a cancellation."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["task", "conversation"],
                        "default": "task",
                        "description": "task: independent ephemeral looper (parallel, invisible to the space conversation). conversation: run as one turn inside the target space's @master space conversation; requires the target space to be fully idle, otherwise fails immediately. Cannot target the space you are currently running in (your own turn/task keeps it busy) — inside your own turn use delegate_sub_agent or run_machine_task instead. When a conversation task is running in a space, dispatching to that space in task mode is refused."
                    },
                    "label": {
                        "type": "string",
                        "description": "Acting user id; only needed when the target workspace is not open yet."
                    }
                }
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                dir: String,
                prompt: String,
                #[serde(default)]
                wait: bool,
                deadline_secs: Option<u64>,
                timeout_secs: Option<u64>,
                #[serde(default = "default_mode_task")]
                mode: String,
                label: Option<String>,
            }

            let parsed: Args = serde_json::from_str(&args).map_err(ToolError::JsonError)?;
            let mode = DispatchMode::parse(&parsed.mode)?;
            let hub = self.hub.upgrade().ok_or(WorkspaceToolError::HubGone)?;
            let receipt = hub
                .dispatch(
                    Path::new(&parsed.dir),
                    &parsed.prompt,
                    parsed.wait,
                    parsed.deadline_secs,
                    parsed.timeout_secs,
                    mode,
                    parsed.label.as_deref(),
                )
                .await?;
            Ok(Content::Text(serde_json::to_string(&receipt)?))
        })
    }
}

// ============================================================================
// 台账回退 — 换进程之后唯一能重建的副本
// ============================================================================

/// 台账行 → 快照。
///
/// `None` 表示这一行在快照模型里无法表示（状态串不认识，或它不是终态）：宁可
/// 报「不存在」，也不编一个终态 —— 编出来的状态会被下游当成事实使用。
fn snapshot_from_ledger(id: TaskId, row: LedgerTask) -> Option<TaskSnapshot> {
    let state = ledger_terminal_state(id, &row.state)?;
    // 台账只记终态时间，创建时间已不可考：用它比用「现在」更接近事实。
    let at = row
        .terminal_at
        .as_deref()
        .and_then(parse_ledger_time)
        .unwrap_or_else(Utc::now);
    let mut labels = BTreeMap::new();
    labels.insert(LABEL_SOURCE.to_string(), SOURCE_LEDGER.to_string());
    // 摘要只在确实存在时才是「只剩摘要」：两样都没有时说成摘要，
    // 读取侧就会把空正文报成有损。
    let retention = if row.output.is_some() {
        RETENTION_FULL
    } else if row.result_digest.is_some() {
        RETENTION_DIGEST_ONLY
    } else {
        RETENTION_NONE
    };
    labels.insert(LABEL_OUTPUT_RETENTION.to_string(), retention.to_string());
    if row.output_truncated {
        // 落库上限截断过：手上这份不是原文的完整副本，长度也就不是总长。
        labels.insert(
            LABEL_OUTPUT_TRUNCATED.to_string(),
            TRUNCATED_LABEL.to_string(),
        );
    }
    Some(TaskSnapshot {
        id,
        // 台账不存 machine `kind`：它是 Hub 内部概念，编一个会被当成真的。
        kind: String::new(),
        state,
        state_detail: None,
        progress: Progress {
            phase: None,
            current: None,
            total: None,
        },
        // 正文走 `outcome.output` 一条路：尾窗是 Hub 的观察缓冲，台账里没有。
        output: OutputView {
            tail: Vec::new(),
            start_offset: 0,
            end_offset: 0,
        },
        outcome: Some(TaskOutcome {
            output: row.output.or(row.result_digest).map(|text| TaggedJson {
                tag: "text".to_string(),
                payload: Value::String(text),
            }),
            error: None,
        }),
        artifacts: Vec::new(),
        deadline: None,
        // 提交人不在台账里：这是系统从台账读回的副本，不冒充某个 principal。
        source: TaskSource::System {
            component: "task_ledger".to_string(),
        },
        labels,
        scope: None,
        created_at: at,
        updated_at: at,
        last_seq: 0,
    })
}

/// 台账行的状态串 → 终态。
///
/// 认不出的串与「不是终态」都返回 `None`：`terminal_at` 非空只是写入侧的动作，
/// 不能拿它反推状态机里的终态，否则一个写入侧的错误就会变成「有结果可读」。
fn ledger_terminal_state(id: TaskId, raw: &str) -> Option<TaskState> {
    let Some(state) = TaskState::parse(raw) else {
        warn!(
            task_id = %id,
            state = %raw,
            "ledger row has no matching task state; ignored"
        );
        return None;
    };
    if !state.is_terminal() {
        warn!(
            task_id = %id,
            state = %raw,
            "ledger row is not terminal; ignored"
        );
        return None;
    }
    Some(state)
}

/// 台账时间戳是 SQLite 的 `datetime('now')`：UTC，无时区后缀。
fn parse_ledger_time(text: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc())
}

// ============================================================================
// inspect_workspace_task
// ============================================================================

/// `action=output` 的一次取数：原样正文，以及「取不到时为什么」。
#[derive(Debug)]
struct TaskOutput {
    /// `live` 是本进程的 Hub，`ledger` 是台账。
    source: &'static str,
    /// 留存口径：与 `status` 同名同值，调用方不必从 `body` / `digest` 的有无反推。
    /// 任务未终态时还谈不上留存，给 `None`。
    retention: Option<&'static str>,
    /// 原样正文；`None` 表示这条任务给不出可读正文（原因在 `note`）。
    body: Option<String>,
    /// 只剩摘要的行才有：台账摘要，不是正文。
    digest: Option<String>,
    note: Option<String>,
}

/// 一页正文 + 下一页的位置。
///
/// `offset` / `limit` 都按字符：切在字节上会把一个汉字劈成两半，取回来的正文
/// 本身就坏了。
fn render_task_output(
    task_id: TaskId,
    page: TaskOutput,
    offset: usize,
    limit: usize,
) -> Result<String, WorkspaceToolError> {
    let (body, next_offset, total_chars) = match page.body.as_deref() {
        Some(text) => {
            let total = text.chars().count();
            if offset > total {
                return Err(WorkspaceToolError::InvalidArgument(format!(
                    "offset {offset} is past the end of the body ({total} chars)"
                )));
            }
            let end = offset.saturating_add(limit).min(total);
            let chunk: String = text.chars().skip(offset).take(end - offset).collect();
            let next = if end < total { json!(end) } else { Value::Null };
            (json!(chunk), next, json!(total))
        }
        // 没有正文可给时长度也只在摘要这一种情形下可知。
        None => {
            let total = page
                .digest
                .as_deref()
                .map_or(Value::Null, |digest| json!(digest.chars().count()));
            (Value::Null, Value::Null, total)
        }
    };
    let report = json!({
        "action": "output",
        "task_id": task_id.to_string(),
        "source": page.source,
        "output_retention": page.retention,
        "offset": offset,
        "limit": limit,
        "total_chars": total_chars,
        "next_offset": next_offset,
        "body": body,
        "digest": page.digest,
        "note": page.note,
    });
    Ok(serde_json::to_string_pretty(&report).expect("an output report is always serializable"))
}

/// 跨空间任务的事后查询：`status` / `await` / `cancel` / `output`。
pub struct InspectWorkspaceTask {
    hub: Weak<WorkspaceHub>,
}

impl InspectWorkspaceTask {
    pub fn new(hub: Weak<WorkspaceHub>) -> Self {
        Self { hub }
    }
}

impl ToolDyn for InspectWorkspaceTask {
    fn name(&self) -> String {
        "inspect_workspace_task".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "inspect_workspace_task".to_string(),
            description: "Observe a task previously submitted with dispatch_to_workspace in \
                another workspace. dir is the workspace path from the dispatch receipt. \
                action=status reads the current state and, once terminal, the final answer. \
                action=await waits until the task is terminal or timeout_secs (default 300) \
                elapses; a wait timeout never cancels the task. action=cancel requests \
                cancellation; it is idempotent and returns once the request is recorded, not \
                when the task converged. Tasks submitted with wait=false are not canceled by \
                the parent turn ending. status, output and await also work when the target \
                workspace is closed: they then read the task ledger, which keeps terminal \
                results only (a closed workspace has no running tasks), and await returns \
                immediately instead of waiting. Live progress and action=cancel require the \
                workspace to be open in this process; use open_workspace first if needed. \
                status and await only carry an 8 KB tail preview; action=output is the only \
                way to read the stored body of a terminal task, paged by offset and limit in \
                characters, and it says so when the ledger kept only a digest or the body was \
                truncated at persistence."
                .to_string(),
            parameters: json!({
                "type": "object",
                "required": ["dir", "task_id", "action"],
                "properties": {
                    "dir": {
                        "type": "string",
                        "description": "Absolute path of the target workspace (the `workspace` field of the dispatch receipt). status/output/await also work on a closed workspace (ledger only); cancel requires it to be open."
                    },
                    "task_id": {
                        "type": "string",
                        "description": "The task id returned by dispatch_to_workspace, or a unique prefix of it (at least 4 characters); an ambiguous prefix is an error listing every match."
                    },
                    "action": {
                        "type": "string",
                        "enum": ["status", "await", "cancel", "output"],
                        "description": "status: read the current state. await: wait for a terminal state or timeout. cancel: request cancellation. output: page the raw body of a terminal task."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TIMEOUT_SECS,
                        "default": DEFAULT_TIMEOUT_SECS,
                        "description": "Upper bound for action=await. Expiry is not a cancellation."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "action=output only: character offset of the first character to return."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_OUTPUT_LIMIT_CHARS,
                        "default": DEFAULT_OUTPUT_LIMIT_CHARS,
                        "description": "action=output only: characters per page. Raise it only when the remaining body is known to be short."
                    }
                }
            }),
        }
    }

    fn call<'a>(
        &'a self,
        args: String,
    ) -> Pin<Box<dyn Future<Output = Result<Content, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                dir: String,
                task_id: String,
                action: String,
                timeout_secs: Option<u64>,
                offset: Option<usize>,
                limit: Option<usize>,
            }

            let parsed: Args = serde_json::from_str(&args).map_err(ToolError::JsonError)?;
            let action = parsed.action.as_str();
            if !matches!(action, "status" | "await" | "cancel" | "output") {
                return Err(ToolError::ToolCallError(Box::new(StringError(
                    "action must be one of: status, await, cancel, output".to_string(),
                ))));
            }
            // 静默忽略一个改错行为的入参，比报错更难查：分页参数只属于 output。
            if action != "output" && (parsed.offset.is_some() || parsed.limit.is_some()) {
                return Err(WorkspaceToolError::InvalidArgument(
                    "offset and limit only apply to action=output".to_string(),
                )
                .into());
            }
            let offset = parsed.offset.unwrap_or(0);
            let limit = parsed.limit.unwrap_or(DEFAULT_OUTPUT_LIMIT_CHARS);
            if !(1..=MAX_OUTPUT_LIMIT_CHARS).contains(&limit) {
                return Err(WorkspaceToolError::InvalidArgument(format!(
                    "limit must be in 1..={MAX_OUTPUT_LIMIT_CHARS}, got {limit}"
                ))
                .into());
            }
            let timeout = match parsed.timeout_secs {
                Some(secs) if (1..=MAX_TIMEOUT_SECS).contains(&secs) => Duration::from_secs(secs),
                Some(secs) => {
                    return Err(ToolError::ToolCallError(Box::new(StringError(format!(
                        "timeout_secs must be in 1..={MAX_TIMEOUT_SECS}, got {secs}"
                    )))));
                }
                None => Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            };

            let dir = PathBuf::from(&parsed.dir);
            let hub = self.hub.upgrade().ok_or(WorkspaceToolError::HubGone)?;
            let scope = format!("workspace '{}'", dir.display());
            let id = resolve_task_id(
                &parsed.task_id,
                TaskIdScope {
                    receipt: DISPATCH_ORIGIN,
                    scope: &scope,
                },
                || async { hub.candidate_task_ids(&dir).await.map_err(ToolError::from) },
            )
            .await?;

            match action {
                "status" => {
                    let snapshot = hub
                        .task_snapshot(&dir, id)
                        .await
                        .map_err(|err| task_error(&dir, id, err))?;
                    Ok(Content::Text(render_task_status(&snapshot)))
                }
                "await" => {
                    let (snapshot, timed_out) = match hub.await_task(&dir, id, Some(timeout)).await
                    {
                        Ok(snapshot) => (snapshot, false),
                        // 超时与订阅失效都归为 Unavailable：补一次快照判真实状态。
                        Err(WorkspaceToolError::Machine(MachineError::Unavailable { reason })) => {
                            debug!(task_id = %id, error = %reason, "await ended without a terminal snapshot");
                            let snapshot = hub
                                .task_snapshot(&dir, id)
                                .await
                                .map_err(|err| task_error(&dir, id, err))?;
                            let timed_out = !snapshot.state.is_terminal();
                            (snapshot, timed_out)
                        }
                        Err(err) => return Err(task_error(&dir, id, err)),
                    };
                    Ok(Content::Text(render_task_await(&snapshot, timed_out)))
                }
                "output" => {
                    let page = hub
                        .task_output(&dir, id)
                        .await
                        .map_err(|err| task_error(&dir, id, err))?;
                    Ok(Content::Text(render_task_output(id, page, offset, limit)?))
                }
                _ => {
                    // 请求前快照是 `already_terminal` 的唯一判据。
                    let before = hub
                        .task_snapshot(&dir, id)
                        .await
                        .map_err(|err| task_error(&dir, id, err))?;
                    hub.cancel_task(&dir, id)
                        .await
                        .map_err(|err| task_error(&dir, id, err))?;
                    Ok(Content::Text(render_cancel(id, before.state)))
                }
            }
        })
    }
}

/// 任务不存在时给出本工具自己的文案；空间未打开等其余错误原样透出。
fn task_error(dir: &Path, id: TaskId, err: WorkspaceToolError) -> ToolError {
    match err {
        WorkspaceToolError::Machine(MachineError::NotFound { .. }) => {
            ToolError::ToolCallError(Box::new(StringError(format!(
                "task '{id}' not found in workspace '{}'",
                dir.display()
            ))))
        }
        other => other.into(),
    }
}

// ============================================================================
// 测试 — marker / Hub 单飞 / label / 派发（脚本化 provider，零真实模型调用）
// ============================================================================

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::agent::hooks::MAX_DIGEST_CHARS;
    use crate::agent::test_support::{
        GateTool, completed, scripted_agent, scripted_agent_with_tools, tool_call_response,
    };
    use crate::config::{McpConfig, ProvidersConfig};
    use crate::machine::{
        HubConfig, MachineDescriptor, SinkError, Task, TaskId, TaskSink, TaskState,
    };
    use crate::tools::task_id::EXAMPLE_TASK_ID;
    use crate::workspace::manifest::{MANIFEST_FILE, MANIFEST_FORMAT};

    fn test_config() -> SystemConfig {
        SystemConfig {
            providers: ProvidersConfig {
                default_provider: "deepseek".to_string(),
                providers: HashMap::new(),
                web_search: None,
            },
            mcp: McpConfig::empty(),
        }
    }

    /// 最小团队：`agents/@master/agent.md` 存在即可满足打开前的校验。
    fn make_team() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_master(dir.path());
        dir
    }

    fn write_master(team: &Path) {
        let master = team.join("agents").join(MASTER_AGENT_NAME);
        std::fs::create_dir_all(&master).unwrap();
        std::fs::write(
            master.join("agent.md"),
            "---\nagent:\n  name: \"@master\"\n  description: \"d\"\nllm:\n  provider: \"deepseek\"\n  model: \"m\"\n---\n# master\n",
        )
        .unwrap();
    }

    fn test_runtime() -> Arc<MachineRuntime> {
        Arc::new(MachineRuntime::with_hub_config(HubConfig {
            emit_min_interval: Duration::ZERO,
            scan_interval: Duration::from_millis(10),
            terminal_grace: Duration::from_millis(50),
            cancel_grace: Duration::from_millis(50),
            ..HubConfig::default()
        }))
    }

    struct FakeHandle {
        user_id: String,
        agent: Arc<Agent>,
        runtime: Arc<MachineRuntime>,
        /// `None` = 宿主没有会话模式，正是「没有注入缝」的宿主。
        conversation: Option<Arc<dyn ConversationDispatch>>,
        /// 准入锁探针：`machine_runtime()` 落在准入之后、提交之前，锁那时不该空闲。
        admit_probe: Option<Arc<tokio::sync::Mutex<()>>>,
    }

    impl WorkspaceHandle for FakeHandle {
        fn workspace(&self) -> Arc<WorkSpace> {
            unimplemented!("fake handles have no real WorkSpace")
        }

        fn user_id(&self) -> &str {
            &self.user_id
        }

        fn master_agent(&self) -> Result<Arc<Agent>, AgentError> {
            Ok(self.agent.clone())
        }

        fn machine_runtime(&self) -> Weak<MachineRuntime> {
            if let Some(probe) = &self.admit_probe {
                assert!(
                    probe.try_lock().is_err(),
                    "the admission guard must still be held here"
                );
            }
            Arc::downgrade(&self.runtime)
        }

        fn conversation_dispatch(&self) -> Option<Arc<dyn ConversationDispatch>> {
            self.conversation.clone()
        }
    }

    fn fake_handle(
        user_id: &str,
        agent: Arc<Agent>,
        runtime: Arc<MachineRuntime>,
    ) -> Arc<dyn WorkspaceHandle> {
        fake_handle_with_seam(user_id, agent, runtime, None, None)
    }

    fn fake_handle_with_seam(
        user_id: &str,
        agent: Arc<Agent>,
        runtime: Arc<MachineRuntime>,
        conversation: Option<Arc<dyn ConversationDispatch>>,
        admit_probe: Option<Arc<tokio::sync::Mutex<()>>>,
    ) -> Arc<dyn WorkspaceHandle> {
        runtime
            .ensure_machine_named(MASTER_AGENT_NAME, || Ok(agent.clone()))
            .expect("register the master machine");
        Arc::new(FakeHandle {
            user_id: user_id.to_string(),
            agent,
            runtime,
            conversation,
            admit_probe,
        })
    }

    struct FakeOpener {
        calls: AtomicUsize,
        agent: Arc<Agent>,
        runtime: Arc<MachineRuntime>,
        /// 命中目录的打开会被卡住，直到 `release`：用于验证不同目录互不阻塞。
        gate: Option<(PathBuf, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    impl FakeOpener {
        fn new(agent: Arc<Agent>, runtime: Arc<MachineRuntime>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                agent,
                runtime,
                gate: None,
            })
        }

        fn gated(
            agent: Arc<Agent>,
            runtime: Arc<MachineRuntime>,
            dir: PathBuf,
        ) -> (
            Arc<Self>,
            Arc<tokio::sync::Notify>,
            Arc<tokio::sync::Notify>,
        ) {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let opener = Arc::new(Self {
                calls: AtomicUsize::new(0),
                agent,
                runtime,
                gate: Some((dir, entered.clone(), release.clone())),
            });
            (opener, entered, release)
        }
    }

    #[async_trait]
    impl WorkspaceOpener for FakeOpener {
        async fn open(
            &self,
            req: OpenRequest,
        ) -> Result<Arc<dyn WorkspaceHandle>, WorkspaceOpenError> {
            // label 是 opener 的职责（Hub 不再代做）：与 RealOpener 同语义，
            // 同时让 Hub 的 downcast 解包路径被用例覆盖。
            let Some(label) = req.label else {
                return Err(WorkspaceOpenError::new(WorkspaceToolError::LabelRequired {
                    dir: req.dir.display().to_string(),
                }));
            };
            // 只数真正被接受的打开：冷开缺 label 的拒绝不算一次打开。
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some((dir, entered, release)) = &self.gate
                && *dir == req.dir
            {
                entered.notify_one();
                release.notified().await;
            }
            Ok(fake_handle(
                &label,
                self.agent.clone(),
                self.runtime.clone(),
            ))
        }
    }

    fn fake_hub(
        agent: Arc<Agent>,
        runtime: Arc<MachineRuntime>,
    ) -> (Arc<WorkspaceHub>, Arc<FakeOpener>) {
        let opener = FakeOpener::new(agent, runtime);
        let hub = Arc::new(
            WorkspaceHub::with_system_config(Arc::new(test_config()))
                .with_opener(opener.clone() as Arc<dyn WorkspaceOpener>),
        );
        (hub, opener)
    }

    /// 返回 team / dir 两个 tempdir：它们必须活到用例结束，否则打开时路径已消失。
    fn create_workspace(
        hub: &WorkspaceHub,
    ) -> (tempfile::TempDir, tempfile::TempDir, WorkspaceInfo) {
        let team = make_team();
        let dir = tempfile::tempdir().unwrap();
        let info = hub
            .create(dir.path(), team.path(), "demo", "把迁移做完")
            .expect("create");
        (team, dir, info)
    }

    #[test]
    fn create_writes_the_manifest_and_rejects_a_second_create() {
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let team = make_team();
        let dir = tempfile::tempdir().unwrap();

        let info = hub
            .create(dir.path(), team.path(), "demo", "把迁移做完")
            .expect("create");
        assert_eq!(info.name, "demo");
        assert_eq!(info.description, "把迁移做完");
        assert!(!info.already_open);

        let raw = std::fs::read_to_string(dir.path().join(MANIFEST_FILE)).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["format"], json!(MANIFEST_FORMAT));
        assert_eq!(value["team"], json!(info.team));
        assert!(!raw.contains("work_dir"));

        let err = hub
            .create(dir.path(), team.path(), "again", "another")
            .expect_err("an existing manifest must be rejected");
        assert!(
            matches!(
                err,
                WorkspaceToolError::Manifest(ManifestError::AlreadyExists { .. })
            ),
            "{err}"
        );
    }

    #[test]
    fn create_requires_absolute_paths_and_a_team_with_master() {
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        let team = make_team();

        let relative = Path::new("relative/dir");
        assert!(matches!(
            hub.create(relative, team.path(), "n", "d"),
            Err(WorkspaceToolError::NotAbsolute { field: "dir", .. })
        ));
        assert!(matches!(
            hub.create(dir.path(), Path::new("relative/team"), "n", "d"),
            Err(WorkspaceToolError::NotAbsolute { field: "team", .. })
        ));

        let empty_team = tempfile::tempdir().unwrap();
        assert!(matches!(
            hub.create(dir.path(), empty_team.path(), "n", "d"),
            Err(WorkspaceToolError::NoMasterAgent { .. })
        ));
        assert!(matches!(
            hub.create(dir.path(), Path::new("/definitely/missing"), "n", "d"),
            Err(WorkspaceToolError::TeamMissing { .. })
        ));
    }

    #[tokio::test]
    async fn open_is_single_flight_and_reuses_one_instance() {
        let (agent, _provider) = scripted_agent(vec![]);
        let (hub, opener) = fake_hub(agent, test_runtime());
        let (_team, _dir, info) = create_workspace(&hub);
        let dir = Path::new(&info.dir);

        let first = hub.open(dir, Some("alice")).await.expect("open");
        assert!(!first.already_open);
        assert_eq!(opener.calls.load(Ordering::SeqCst), 1);

        let second = hub.open(dir, Some("alice")).await.expect("reopen");
        assert!(second.already_open);
        assert_eq!(opener.calls.load(Ordering::SeqCst), 1);

        // 不传 label 复用；换 label 报错，不静默改知识作用域。
        assert!(
            hub.open(dir, None)
                .await
                .expect("open without label")
                .already_open
        );
        assert!(matches!(
            hub.open(dir, Some("bob")).await,
            Err(WorkspaceToolError::LabelMismatch { .. })
        ));

        // 并发打开同一目录：opener 只调用一次。
        let (_team2, _dir2, info2) = create_workspace(&hub);
        let dir2 = Path::new(&info2.dir);
        let (a, b) = tokio::join!(hub.open(dir2, Some("u")), hub.open(dir2, Some("u")));
        a.expect("first concurrent open");
        b.expect("second concurrent open");
        assert_eq!(
            opener.calls.load(Ordering::SeqCst),
            2,
            "one call per workspace"
        );
    }

    #[tokio::test]
    async fn a_cold_open_requires_a_label() {
        let (agent, _provider) = scripted_agent(vec![]);
        let (hub, opener) = fake_hub(agent, test_runtime());
        let (_team, _dir, info) = create_workspace(&hub);

        let err = hub
            .open(Path::new(&info.dir), None)
            .await
            .expect_err("a cold open without label must be rejected");
        assert!(
            matches!(err, WorkspaceToolError::LabelRequired { .. }),
            "{err}"
        );
        assert_eq!(opener.calls.load(Ordering::SeqCst), 0);
    }

    /// 委托边界：Hub 不读 marker、不强制 label，opener 说了算；非本域错误包成 `Open`。
    #[tokio::test]
    async fn a_custom_opener_owns_validation_and_errors() {
        struct CustomOpener {
            agent: Arc<Agent>,
            runtime: Arc<MachineRuntime>,
            fail: bool,
        }

        #[async_trait]
        impl WorkspaceOpener for CustomOpener {
            async fn open(
                &self,
                req: OpenRequest,
            ) -> Result<Arc<dyn WorkspaceHandle>, WorkspaceOpenError> {
                if self.fail {
                    return Err(WorkspaceOpenError::new(std::io::Error::other(
                        "daemon marker is missing",
                    )));
                }
                Ok(fake_handle(
                    req.label.as_deref().unwrap_or("daemon"),
                    self.agent.clone(),
                    self.runtime.clone(),
                ))
            }
        }

        let (agent, _provider) = scripted_agent(vec![]);
        let runtime = test_runtime();
        let dir = tempfile::tempdir().unwrap();

        // 没有 .workspace.json、也没有 label：默认 opener 会拒，自定义 opener 可以接受。
        let opener = Arc::new(CustomOpener {
            agent: agent.clone(),
            runtime: runtime.clone(),
            fail: false,
        });
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()))
            .with_opener(opener.clone() as Arc<dyn WorkspaceOpener>);
        let handle = hub
            .ensure_open(dir.path(), None)
            .await
            .expect("the opener decides what a valid open is");
        assert_eq!(handle.label(), "daemon");

        // 非 WorkspaceToolError 的错误源原样保留在 `Open` 里。
        let dir2 = tempfile::tempdir().unwrap();
        let failing = Arc::new(CustomOpener {
            agent,
            runtime,
            fail: true,
        });
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()))
            .with_opener(failing as Arc<dyn WorkspaceOpener>);
        let err = match hub.ensure_open(dir2.path(), Some("alice")).await {
            Ok(_) => panic!("the opener failure must surface"),
            Err(err) => err,
        };
        match err {
            WorkspaceToolError::Open(WorkspaceOpenError(inner)) => {
                assert!(
                    inner.to_string().contains("daemon marker is missing"),
                    "{inner}"
                );
            }
            other => panic!("expected a wrapped Open error, got {other}"),
        }
    }

    #[tokio::test]
    async fn open_rejects_a_manifest_without_master() {
        let team = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(team.path().join("agents")).unwrap();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        let manifest = manifest::new_manifest("demo", "task", team.path());
        manifest::write(dir.path(), &manifest).unwrap();

        let err = hub
            .open(dir.path(), Some("alice"))
            .await
            .expect_err("a team without @master must not open");
        assert!(
            matches!(err, WorkspaceToolError::NoMasterAgent { .. }),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_real_opener_instantiates_a_workspace_once() {
        let team = make_team();
        let dir = tempfile::tempdir().unwrap();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let info = hub
            .create(dir.path(), team.path(), "demo", "task")
            .expect("create");

        let opened = hub
            .open(Path::new(&info.dir), Some("alice"))
            .await
            .expect("open");
        assert!(!opened.already_open);
        assert_eq!(hub.open_count(), 1);

        let again = hub
            .open(Path::new(&info.dir), Some("alice"))
            .await
            .expect("reopen");
        assert!(again.already_open);
    }

    #[tokio::test]
    async fn dispatch_wait_true_returns_the_master_output() {
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime));

        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");

        assert_eq!(
            receipt.state, "completed",
            "the receipt state is the model-facing name, not Debug"
        );
        assert_eq!(receipt.output.as_deref(), Some("done"));
        assert!(!receipt.timed_out);
        assert!(!receipt.task_id.is_empty());
        assert_eq!(
            receipt.workspace,
            std::fs::canonicalize(dir.path())
                .unwrap()
                .display()
                .to_string()
        );
    }

    #[tokio::test]
    async fn dispatch_without_wait_returns_a_task_id_and_keeps_running() {
        let gate = GateTool::new("echo", Content::Text("x".to_string()));
        let entered = gate.entered.clone();
        let release = gate.release.clone();
        let (agent, _provider) = scripted_agent_with_tools(
            vec![
                tool_call_response("c1", "echo", json!({})),
                completed("done"),
            ],
            vec![Box::new(gate)],
        );
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));

        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        assert!(!receipt.task_id.is_empty());
        assert_eq!(receipt.output, None);
        assert!(
            !receipt.timed_out,
            "wait=false never reports a wait timeout"
        );

        // 释放门闸后任务仍能跑完：异步提交不取消。
        entered.notified().await;
        release.notify_one();
        let task_id = TaskId(receipt.task_id.parse().expect("task id is a uuid"));
        let snapshot = runtime
            .hub()
            .expect("hub")
            .await_terminal(&task_id, Some(Duration::from_secs(2)))
            .await
            .expect("terminal snapshot");
        assert_eq!(snapshot.state, TaskState::Completed);
    }

    #[tokio::test]
    async fn a_wait_timeout_does_not_cancel_the_task() {
        let gate = GateTool::new("echo", Content::Text("x".to_string()));
        let entered = gate.entered.clone();
        let release = gate.release.clone();
        let (agent, _provider) = scripted_agent_with_tools(
            vec![
                tool_call_response("c1", "echo", json!({})),
                completed("done"),
            ],
            vec![Box::new(gate)],
        );
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));

        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(1),
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        assert!(
            receipt.timed_out,
            "the task was still gated when the wait expired"
        );
        assert_eq!(
            receipt.state, "working",
            "a task gated on a tool call is still working, and the receipt must say so in lowercase"
        );

        entered.notified().await;
        release.notify_one();
        let task_id = TaskId(receipt.task_id.parse().expect("task id is a uuid"));
        let snapshot = runtime
            .hub()
            .expect("hub")
            .await_terminal(&task_id, Some(Duration::from_secs(2)))
            .await
            .expect("terminal snapshot");
        assert_eq!(snapshot.state, TaskState::Completed);
    }

    #[tokio::test]
    async fn dispatch_auto_opens_with_a_label() {
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let (hub, opener) = fake_hub(agent, test_runtime());
        let (_team, _dir, info) = create_workspace(&hub);
        let dir = Path::new(&info.dir);

        let err = hub
            .dispatch(dir, "hi", true, None, Some(5), DispatchMode::Task, None)
            .await
            .expect_err("a cold dispatch without label must be rejected");
        assert!(
            matches!(err, WorkspaceToolError::LabelRequired { .. }),
            "{err}"
        );

        let receipt = hub
            .dispatch(
                dir,
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Task,
                Some("alice"),
            )
            .await
            .expect("dispatch with auto-open");
        assert_eq!(receipt.output.as_deref(), Some("done"));
        assert_eq!(opener.calls.load(Ordering::SeqCst), 1);
    }

    /// 卡在第一次工具调用上的 @master：`release` 之前任务停在 `Working`。
    fn gated_master_agent() -> (
        Arc<Agent>,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        let gate = GateTool::new("echo", Content::Text("x".to_string()));
        let entered = gate.entered.clone();
        let release = gate.release.clone();
        let (agent, _provider) = scripted_agent_with_tools(
            vec![
                tool_call_response("c1", "echo", json!({})),
                completed("done"),
            ],
            vec![Box::new(gate)],
        );
        (agent, entered, release)
    }

    #[tokio::test]
    async fn different_directories_do_not_block_each_other() {
        let (agent, _provider) = scripted_agent(vec![]);
        let runtime = test_runtime();
        let setup = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let (_team, _dir_a, info_a) = create_workspace(&setup);
        let (_team_b, _dir_b, info_b) = create_workspace(&setup);
        let dir_a = canonical(Path::new(&info_a.dir));
        let dir_b = canonical(Path::new(&info_b.dir));

        let (opener, entered, release) = FakeOpener::gated(agent, runtime, dir_a.clone());
        let hub = Arc::new(
            WorkspaceHub::with_system_config(Arc::new(test_config()))
                .with_opener(opener as Arc<dyn WorkspaceOpener>),
        );

        // A 卡在 opener 里：B 仍必须能完成，证明锁是按目录分片的。
        let opening_a = {
            let hub = Arc::clone(&hub);
            let dir = dir_a.clone();
            tokio::spawn(async move { hub.open(&dir, Some("u")).await })
        };
        entered.notified().await;
        tokio::time::timeout(Duration::from_secs(1), hub.open(&dir_b, Some("u")))
            .await
            .expect("opening a different directory must not wait for the gated one")
            .expect("open B");

        release.notify_one();
        opening_a
            .await
            .expect("the gated open must not panic")
            .expect("open A");
    }

    #[tokio::test]
    async fn closing_hides_the_instance_until_it_finishes() {
        let (agent, _provider) = scripted_agent(vec![]);
        let (hub, opener) = fake_hub(agent, test_runtime());
        let (_team, _dir, info) = create_workspace(&hub);
        let dir = Path::new(&info.dir);

        hub.open(dir, Some("alice")).await.expect("open");
        assert!(hub.is_open(dir));
        assert_eq!(opener.calls.load(Ordering::SeqCst), 1);

        hub.begin_close(dir).await.expect("begin close");
        assert!(!hub.is_open(dir), "a closing space is not observable");
        assert!(hub.get(dir).is_none());
        assert!(
            matches!(
                hub.ensure_open(dir, Some("alice")).await,
                Err(WorkspaceToolError::Busy { .. })
            ),
            "ensure_open must not resurrect a closing instance"
        );
        assert_eq!(
            opener.calls.load(Ordering::SeqCst),
            1,
            "a closing space must not be reopened"
        );

        hub.finish_close(dir).await;
        assert!(hub.get(dir).is_none());
        let reopened = hub
            .open(dir, Some("alice"))
            .await
            .expect("reopen after finish_close");
        assert!(!reopened.already_open);
        assert_eq!(opener.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn task_snapshot_and_await_cross_the_hub() {
        let (agent, entered, release) = gated_master_agent();
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));

        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        let id = TaskId(receipt.task_id.parse().expect("task id"));

        let live = hub.task_snapshot(dir.path(), id).await.expect("snapshot");
        assert!(
            matches!(live.state, TaskState::Submitted | TaskState::Working),
            "unexpected state: {:?}",
            live.state
        );

        entered.notified().await;
        release.notify_one();
        let terminal = hub
            .await_task(dir.path(), id, Some(Duration::from_secs(2)))
            .await
            .expect("terminal snapshot");
        assert_eq!(terminal.state, TaskState::Completed);
        assert_eq!(
            terminal
                .outcome
                .and_then(|outcome| outcome.output)
                .and_then(|output| output.payload.as_str().map(str::to_string))
                .as_deref(),
            Some("done")
        );
    }

    /// 列表只含该空间自己的任务（未终态也在内）；未打开的空间是错误，不是空列表。
    ///
    /// 变异点：`list_tasks` 改成返回空 Vec ⇒ 条数断言红；改成不校验打开状态、
    /// 靠一个默认 Hub 兜底 ⇒ 未打开那条从 `NotOpen` 退化成空列表，断言红。
    #[tokio::test]
    async fn list_tasks_returns_the_snapshots_of_that_workspace_only() {
        let (agent, _entered, _release) = gated_master_agent();
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));

        let filter = TaskFilter::default();
        assert!(
            hub.list_tasks(dir.path(), &filter)
                .await
                .expect("empty list")
                .is_empty(),
            "刚打开的空间没有任务"
        );

        let first = TaskId(
            hub.dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch")
            .task_id
            .parse()
            .expect("task id"),
        );
        let second = TaskId(
            hub.dispatch(
                dir.path(),
                "hello",
                false,
                None,
                None,
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch")
            .task_id
            .parse()
            .expect("task id"),
        );

        let snapshots = hub.list_tasks(dir.path(), &filter).await.expect("list");
        let ids: Vec<TaskId> = snapshots.iter().map(|snapshot| snapshot.id).collect();
        assert_eq!(ids, vec![first, second], "该目录自己的两条任务，按创建顺序");
        for snapshot in &snapshots {
            assert!(
                !snapshot.state.is_terminal(),
                "两条都被 gate 卡住：{}",
                snapshot.state.as_str()
            );
        }

        // 另一个空间是另一个 Hub 实例，任务不相干。
        let (other_agent, _entered, _release) = gated_master_agent();
        let other_hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let other = tempfile::tempdir().unwrap();
        other_hub.insert_for_test(
            other.path(),
            fake_handle("bob", other_agent, test_runtime()),
        );
        assert!(
            other_hub
                .list_tasks(other.path(), &filter)
                .await
                .expect("the other space lists its own")
                .is_empty(),
            "别的空间不该看到这些任务"
        );

        // 未打开的空间是错误，不是空列表：空列表会让「空间没开」看起来像
        // 「空间开着但没有任务」。
        let closed = tempfile::tempdir().unwrap();
        let err = hub
            .list_tasks(closed.path(), &filter)
            .await
            .expect_err("an unopened space must be reported");
        assert!(matches!(err, WorkspaceToolError::NotOpen { .. }), "{err}");
    }

    #[tokio::test]
    async fn cancel_task_reaches_the_target_workspace() {
        let (agent, entered, _release) = gated_master_agent();
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));

        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        let id = TaskId(receipt.task_id.parse().expect("task id"));
        entered.notified().await;

        hub.cancel_task(dir.path(), id)
            .await
            .expect("cancel request");
        let terminal = hub
            .await_task(dir.path(), id, Some(Duration::from_secs(2)))
            .await
            .expect("cancel converges");
        assert_eq!(terminal.state, TaskState::Canceled);
    }

    /// 没装台账时空间没开仍报 NotOpen；装了台账的关闭空间见 `a_closed_workspace_*`。
    #[tokio::test]
    async fn task_queries_without_a_ledger_require_an_open_workspace() {
        let (agent, _provider) = scripted_agent(vec![]);
        let (hub, _opener) = fake_hub(agent, test_runtime());
        let closed = tempfile::tempdir().unwrap();
        let unknown = TaskId(Uuid::new_v4());

        let err = hub
            .task_snapshot(closed.path(), unknown)
            .await
            .expect_err("an unopened space must be reported");
        assert!(matches!(err, WorkspaceToolError::NotOpen { .. }), "{err}");

        let (_team, _dir, info) = create_workspace(&hub);
        hub.open(Path::new(&info.dir), Some("alice"))
            .await
            .expect("open");
        let err = hub
            .task_snapshot(Path::new(&info.dir), unknown)
            .await
            .expect_err("an id this workspace never issued must be NotFound");
        assert!(
            matches!(
                err,
                WorkspaceToolError::Machine(MachineError::NotFound { .. })
            ),
            "{err}"
        );
    }

    // ── inspect_workspace_task ──────────────────────────────────────────

    async fn inspect_text(tool: &InspectWorkspaceTask, args: Value) -> String {
        match tool.call(args.to_string()).await {
            Ok(Content::Text(text)) => text,
            other => panic!("expected plain text, got {other:?}"),
        }
    }

    fn report_json(text: &str) -> Value {
        let (body, _) = crate::artifacts::strip_artifact_lines(text);
        serde_json::from_str(&body).expect("the report body must be JSON")
    }

    #[tokio::test]
    async fn inspect_workspace_task_reports_status_await_and_cancel() {
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let runtime = test_runtime();
        let hub = Arc::new(WorkspaceHub::with_system_config(Arc::new(test_config())));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));
        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");

        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let status = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "status"
                }),
            )
            .await,
        );
        assert_eq!(status["action"], json!("status"));
        assert_eq!(status["found"], json!(true));
        assert_eq!(status["task"]["state"], json!("completed"));
        assert_eq!(status["task"]["output"], json!("done"));
        assert_eq!(
            status["task"]["source"],
            json!("live"),
            "本进程的活任务必须自报 live"
        );
        assert_eq!(
            status["task"]["output_retention"],
            json!("full"),
            "活任务有正文就是 full：这里没有台账可查，恒置 none 会撒谎"
        );
        assert_eq!(
            status["task"]["note"],
            Value::Null,
            "全文在手上时不该有缺失提示"
        );

        let awaited = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "await",
                    "timeout_secs": 2
                }),
            )
            .await,
        );
        assert_eq!(awaited["action"], json!("await"));
        assert_eq!(awaited["timed_out"], json!(false));
        assert_eq!(awaited["task"]["state"], json!("completed"));

        let cancel = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "cancel"
                }),
            )
            .await,
        );
        assert_eq!(cancel["accepted"], json!(true));
        assert_eq!(cancel["already_terminal"], json!(true));
        assert_eq!(cancel["state"], json!("completed"));
    }

    /// 唯一前缀与完整 id 给出同一份报告。
    #[tokio::test]
    async fn inspect_workspace_task_resolves_a_unique_prefix() {
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let runtime = test_runtime();
        let hub = Arc::new(WorkspaceHub::with_system_config(Arc::new(test_config())));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));
        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let args = |task_id: String| json!({ "dir": receipt.workspace, "task_id": task_id, "action": "status" });

        let full = report_json(&inspect_text(&tool, args(receipt.task_id.clone())).await);
        let prefix: String = receipt.task_id.chars().take(8).collect();
        let short = report_json(&inspect_text(&tool, args(prefix)).await);

        assert_eq!(short, full, "前缀与完整 id 必须给出同一份报告");
        assert_eq!(short["task"]["task_id"], json!(receipt.task_id));
        assert_eq!(short["task"]["state"], json!("completed"));
    }

    /// 台账侧：目录作用域内的唯一前缀解析成功，别的目录的同前缀不参与比较。
    #[tokio::test]
    async fn a_closed_workspace_resolves_a_prefix_from_its_own_ledger_rows() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let id = TaskId(
            Uuid::parse_str("81176edc-6d80-498e-b33a-bda4903084ac").expect("valid fixed uuid"),
        );
        let twin = TaskId(
            Uuid::parse_str("81176edc-1111-2222-3333-444455556666").expect("valid fixed uuid"),
        );
        let ledger =
            FakeLedger::with_row(dir.path(), ledger_row(id, "completed", Some("正文"), None));
        ledger.insert(
            elsewhere.path(),
            ledger_row(twin, "completed", Some("别的空间"), None),
        );
        let hub = unopened_hub(ledger);
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let report = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": "81176edc",
                    "action": "status"
                }),
            )
            .await,
        );
        assert_eq!(report["task"]["task_id"], json!(id.to_string()));
        assert_eq!(report["task"]["source"], json!("ledger"));
        assert_eq!(report["task"]["output"], json!("正文"));
    }

    /// 命中多条：报歧义、列出全部完整 id、一个都不挑。
    #[tokio::test]
    async fn an_ambiguous_prefix_lists_every_match_and_picks_none() {
        let dir = tempfile::tempdir().unwrap();
        let first = TaskId(
            Uuid::parse_str("81176edc-6d80-498e-b33a-bda4903084ac").expect("valid fixed uuid"),
        );
        let second = TaskId(
            Uuid::parse_str("81176edc-1111-2222-3333-444455556666").expect("valid fixed uuid"),
        );
        let ledger =
            FakeLedger::with_row(dir.path(), ledger_row(first, "completed", Some("一"), None));
        ledger.insert(
            dir.path(),
            ledger_row(second, "completed", Some("二"), None),
        );
        let hub = unopened_hub(ledger);
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let err = tool
            .call(
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": "81176edc",
                    "action": "status"
                })
                .to_string(),
            )
            .await
            .expect_err("an ambiguous prefix must not pick a task");
        let message = err.to_string();
        assert!(
            message.contains("ambiguous task_id \"81176edc\""),
            "{message}"
        );
        assert!(message.contains("2 matches"), "{message}");
        assert!(message.contains(&first.to_string()), "{message}");
        assert!(message.contains(&second.to_string()), "{message}");
        assert!(message.contains("use more characters"), "{message}");
    }

    /// 同一条任务既在活 Hub 也在台账：并集去重之后仍是唯一命中。
    #[tokio::test]
    async fn a_task_in_both_the_hub_and_the_ledger_stays_unambiguous() {
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let dir = tempfile::tempdir().unwrap();
        let ledger: Arc<FakeLedger> = Arc::new(FakeLedger::default());
        let hub = Arc::new(
            WorkspaceHub::with_system_config(Arc::new(test_config()))
                .with_ledger(Arc::clone(&ledger) as Arc<dyn TaskLedger>),
        );
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, test_runtime()));
        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        let id = TaskId(receipt.task_id.parse().expect("task id"));
        ledger.insert(dir.path(), ledger_row(id, "completed", Some("done"), None));

        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let prefix: String = receipt.task_id.chars().take(8).collect();
        let report = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": prefix,
                    "action": "status"
                }),
            )
            .await,
        );
        assert_eq!(report["task"]["task_id"], json!(id.to_string()));
        assert_eq!(report["task"]["source"], json!("live"));
    }

    /// 过短与无命中的前缀都被拒，文案回显长度下限与完整 id 的形态。
    #[tokio::test]
    async fn prefix_errors_name_the_minimum_length_and_the_full_id_shape() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(
            Uuid::parse_str("0f0f0f0f-1111-2222-3333-444455556666").expect("valid fixed uuid"),
        );
        let ledger =
            FakeLedger::with_row(dir.path(), ledger_row(id, "completed", Some("正文"), None));
        let hub = unopened_hub(ledger);
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let call = |task_id: &str| {
            tool.call(
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": task_id,
                    "action": "status"
                })
                .to_string(),
            )
        };

        for raw in ["", "   ", "811"] {
            let err = call(raw)
                .await
                .expect_err("a short prefix must be rejected");
            let message = err.to_string();
            assert!(
                message.contains("at least 4 characters"),
                "the message must name the minimum: {message}"
            );
            assert!(
                message.contains(EXAMPLE_TASK_ID),
                "the message must show the shape of a full id: {message}"
            );
        }

        let err = call("ffffffff").await.expect_err("no task carries it");
        let message = err.to_string();
        assert!(
            message.contains("invalid task_id \"ffffffff\""),
            "{message}"
        );
        assert!(message.contains("copy the full id verbatim"), "{message}");
        assert!(message.contains(EXAMPLE_TASK_ID), "{message}");
    }

    #[tokio::test]
    async fn inspect_workspace_task_cancel_stops_a_running_task() {
        let (agent, entered, _release) = gated_master_agent();
        let runtime = test_runtime();
        let hub = Arc::new(WorkspaceHub::with_system_config(Arc::new(test_config())));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));
        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        let id = TaskId(receipt.task_id.parse().expect("task id"));
        entered.notified().await;

        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let cancel = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "cancel"
                }),
            )
            .await,
        );
        assert_eq!(cancel["accepted"], json!(true));
        assert_eq!(cancel["already_terminal"], json!(false));

        let terminal = hub
            .await_task(dir.path(), id, Some(Duration::from_secs(2)))
            .await
            .expect("cancel converges");
        assert_eq!(terminal.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn inspect_workspace_task_rejects_closed_spaces_and_unknown_ids() {
        let (agent, _provider) = scripted_agent(vec![]);
        let (hub, _opener) = fake_hub(agent, test_runtime());
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let closed = tempfile::tempdir().unwrap();
        let unknown = Uuid::new_v4();

        let err = tool
            .call(
                json!({
                    "dir": closed.path().display().to_string(),
                    "task_id": unknown.to_string(),
                    "action": "status"
                })
                .to_string(),
            )
            .await
            .expect_err("an unopened space must be an error");
        assert!(
            err.to_string().contains("is not open"),
            "an unopened space must name itself: {err}"
        );

        let (_team, _dir, info) = create_workspace(&hub);
        hub.open(Path::new(&info.dir), Some("alice"))
            .await
            .expect("open");
        let err = tool
            .call(
                json!({
                    "dir": info.dir,
                    "task_id": unknown.to_string(),
                    "action": "status"
                })
                .to_string(),
            )
            .await
            .expect_err("an unknown task must be an error");
        assert!(
            err.to_string().contains("not found in workspace"),
            "an unknown id must say where it was looked up: {err}"
        );

        let err = tool
            .call(
                json!({
                    "dir": info.dir,
                    "task_id": unknown.to_string(),
                    "action": "list"
                })
                .to_string(),
            )
            .await
            .expect_err("unknown actions must be rejected");
        assert_eq!(
            err.to_string(),
            "action must be one of: status, await, cancel, output"
        );
    }

    // ── 台账回退：换进程之后正文只能从 d_dispatches 那一侧重建 ──────────────

    /// 台账读端的替身，与 SQL 实现守同一条纪律：只回终态行。
    #[derive(Default)]
    struct FakeLedger {
        rows: Mutex<Vec<(PathBuf, LedgerTask)>>,
    }

    impl FakeLedger {
        fn insert(&self, dir: &Path, row: LedgerTask) {
            self.rows.lock().unwrap().push((canonical(dir), row));
        }

        fn with_row(dir: &Path, row: LedgerTask) -> Arc<Self> {
            let ledger = Arc::new(Self::default());
            ledger.insert(dir, row);
            ledger
        }
    }

    impl TaskLedger for FakeLedger {
        fn find_terminal<'a>(
            &'a self,
            work_dir: &Path,
            task_id: &str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<LedgerTask>, String>> + Send + 'a>> {
            let hit = self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|(dir, row)| {
                    dir == work_dir && row.task_id == task_id && row.terminal_at.is_some()
                })
                .map(|(_, row)| row.clone());
            Box::pin(async move { Ok(hit) })
        }

        fn find_output<'a>(
            &'a self,
            work_dir: &Path,
            task_id: &str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<LedgerOutput>, String>> + Send + 'a>>
        {
            let hit = self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|(dir, row)| {
                    dir == work_dir && row.task_id == task_id && row.terminal_at.is_some()
                })
                .map(|(_, row)| LedgerOutput {
                    state: row.state.clone(),
                    output: row.output.clone(),
                    output_truncated: row.output_truncated,
                    result_digest: row.result_digest.clone(),
                });
            Box::pin(async move { Ok(hit) })
        }

        fn list_terminal_ids<'a>(
            &'a self,
            work_dir: &Path,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>> {
            let ids: Vec<String> = self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|(dir, row)| dir == work_dir && row.terminal_at.is_some())
                .map(|(_, row)| row.task_id.clone())
                .collect();
            Box::pin(async move { Ok(ids) })
        }
    }

    fn ledger_row(
        id: TaskId,
        state: &str,
        output: Option<&str>,
        digest: Option<&str>,
    ) -> LedgerTask {
        LedgerTask {
            task_id: id.to_string(),
            state: state.to_string(),
            output: output.map(str::to_string),
            output_truncated: false,
            result_digest: digest.map(str::to_string),
            terminal_at: Some("2026-01-01 00:00:00".to_string()),
            dispatch_id: Some("disp-1".to_string()),
        }
    }

    /// 一个「重启过」的 Hub：空间刚打开，没有任何任务槽，台账里躺着终态行。
    fn restarted_hub(dir: &Path, ledger: Arc<FakeLedger>) -> Arc<WorkspaceHub> {
        let (agent, _provider) = scripted_agent(vec![]);
        let hub = unopened_hub(ledger);
        hub.insert_for_test(dir, fake_handle("alice", agent, test_runtime()));
        hub
    }

    /// 一个没开任何空间的 Hub：只有台账。
    fn unopened_hub(ledger: Arc<FakeLedger>) -> Arc<WorkspaceHub> {
        Arc::new(
            WorkspaceHub::with_system_config(Arc::new(test_config()))
                .with_ledger(ledger as Arc<dyn TaskLedger>),
        )
    }

    /// 台账全文：正文与总长都完整，`status` 与 `await` 都走这条路。
    ///
    /// 变异点：删掉 `task_snapshot` / `await_task` 的台账回退 ⇒ 两条断言一起退化成
    /// "not found in workspace"。
    #[tokio::test]
    async fn a_new_hub_serves_the_terminal_body_from_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        // 纯 ASCII：切点必然落在字符边界上，缺口量可以逐字节对上。
        let body = format!("{}TAIL-MARK-UNIQUE", "x".repeat(12_000));
        let digest: String = body.chars().take(MAX_DIGEST_CHARS).collect();
        let ledger = FakeLedger::with_row(
            dir.path(),
            ledger_row(id, "completed", Some(&body), Some(&digest)),
        );
        let hub = restarted_hub(dir.path(), ledger);
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let args = |action: &str| {
            json!({
                "dir": dir.path().display().to_string(),
                "task_id": id.to_string(),
                "action": action
            })
        };

        let status = report_json(&inspect_text(&tool, args("status")).await);
        let task = &status["task"];
        assert_eq!(task["state"], json!("completed"));
        assert_eq!(task["source"], json!("ledger"), "必须自报来自台账");
        assert_eq!(
            task["output_retention"],
            json!("full"),
            "有正文就是 full，不能靠 note 文案让调用方猜"
        );
        assert_eq!(task["terminal"], json!(true));
        let output = task["output"].as_str().expect("正文必须可读");
        assert!(
            output.ends_with("TAIL-MARK-UNIQUE"),
            "尾部必须在：{output:?}"
        );
        assert!(
            output.chars().count() > MAX_DIGEST_CHARS,
            "给的是全文而不是 512 字摘要"
        );
        assert_eq!(task["output_total_bytes"], json!(body.len()));
        assert_eq!(
            task["output_omitted_head_bytes"],
            json!(body.len() - output.len()),
            "丢掉的头部长必须等于实测的缺口"
        );
        assert_eq!(task["output_bytes"], json!(output.len()));
        let note = task["note"].as_str().expect("尾窗之外还有正文时必须给取法");
        assert!(note.contains("action=output"), "{note}");
        assert!(
            note.contains(&body.chars().count().to_string()),
            "提示里的 N 必须是全文的字符数：{note}"
        );

        let awaited = report_json(&inspect_text(&tool, args("await")).await);
        assert_eq!(awaited["action"], json!("await"));
        assert_eq!(awaited["timed_out"], json!(false), "台账命中即视为终态");
        assert_eq!(awaited["task"]["source"], json!("ledger"));
        assert_eq!(awaited["task"]["state"], json!("completed"));
        assert_eq!(
            awaited["task"]["output_retention"],
            json!("full"),
            "await 与 status 同口径"
        );
    }

    /// 历史行（`output IS NULL`）只剩摘要：必须如实标注，不能用摘要冒充全文。
    ///
    /// 变异点：`digest_only` 不置 `output_truncated` / `note` ⇒ 断言红。
    #[tokio::test]
    async fn a_legacy_ledger_row_is_reported_as_a_digest_not_as_the_body() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let digest = "摘".repeat(MAX_DIGEST_CHARS);
        let ledger =
            FakeLedger::with_row(dir.path(), ledger_row(id, "completed", None, Some(&digest)));
        let hub = restarted_hub(dir.path(), ledger);
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let labels = hub
            .task_snapshot(dir.path(), id)
            .await
            .expect("台账命中")
            .labels;
        assert_eq!(labels.get("source").map(String::as_str), Some("ledger"));
        assert_eq!(
            labels.get("output_retention").map(String::as_str),
            Some("digest_only")
        );

        let status = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": id.to_string(),
                    "action": "status"
                }),
            )
            .await,
        );
        let task = &status["task"];
        assert_eq!(task["output"], json!(digest));
        assert_eq!(
            task["output_retention"],
            json!("digest_only"),
            "摘要代原文必须自报 digest_only"
        );
        assert_eq!(task["output_truncated"], json!(true));
        assert_eq!(
            task["output_lossy"],
            json!(true),
            "摘要不是原文，正文本身就是有损的"
        );
        assert_eq!(
            task["output_total_bytes"],
            Value::Null,
            "原文总长不可知，不能拿摘要长度顶替"
        );
        let note = task["note"].as_str().expect("摘要必须自带提示");
        assert!(note.contains("全文未留存"), "{note}");
        assert!(note.contains(&MAX_DIGEST_CHARS.to_string()), "{note}");
    }

    /// 认不出的留存口径给 `null`（键仍在），而不是猜一个值。
    ///
    /// 变异点：缺标签时默认 `full` / 干脆不插字段 ⇒ 断言红。
    #[test]
    fn a_ledger_snapshot_without_a_retention_label_reports_null() {
        let id = TaskId(Uuid::new_v4());
        let mut snapshot =
            snapshot_from_ledger(id, ledger_row(id, "completed", Some("正文"), None))
                .expect("终态行必须能重建快照");
        snapshot.labels.remove(LABEL_OUTPUT_RETENTION);
        snapshot.labels.remove(LABEL_OUTPUT_TRUNCATED);

        let report = report_json(&render_task_status(&snapshot));
        assert_eq!(
            report["task"].get("output_retention"),
            Some(&Value::Null),
            "口径未知时必须给 null，且键不能消失"
        );
    }

    /// 落库时被上限截断过的正文：长度不再是原文总长，必须报「不可知」。
    ///
    /// 变异点：`output_truncated` 不进 labels / 读取侧不看它 ⇒ 这里会报一个
    /// 比原文小的总长度，读者据此以为任务只产出了这么多。
    #[tokio::test]
    async fn a_persist_truncated_body_reports_an_unknown_total() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let mut row = ledger_row(id, "completed", Some(&"x".repeat(20_000)), None);
        row.output_truncated = true;
        let hub = restarted_hub(dir.path(), FakeLedger::with_row(dir.path(), row));

        let snapshot = hub.task_snapshot(dir.path(), id).await.expect("台账命中");
        assert_eq!(
            snapshot.labels.get("output_retention").map(String::as_str),
            Some("full"),
            "正文仍然在，只是被截断过"
        );
        assert_eq!(
            snapshot.labels.get("output_truncated").map(String::as_str),
            Some("true")
        );

        let report = report_json(&render_task_status(&snapshot));
        let task = &report["task"];
        assert_eq!(task["output_total_bytes"], Value::Null);
        assert_eq!(task["output_omitted_head_bytes"], Value::Null);
        assert_eq!(task["output_truncated"], json!(true));
    }

    /// 空间没开也能查台账终态；cancel 与 list 仍要求空间打开。
    ///
    /// 变异点：去掉 `NotOpen` 分支的台账回退 ⇒ 前三条断言红；
    /// cancel/list 误加回退 ⇒ 后两条红。
    #[tokio::test]
    async fn a_closed_workspace_serves_terminal_results_from_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let ledger =
            FakeLedger::with_row(dir.path(), ledger_row(id, "completed", Some("正文"), None));
        let hub = unopened_hub(ledger);
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let args = |action: &str| {
            json!({
                "dir": dir.path().display().to_string(),
                "task_id": id.to_string(),
                "action": action
            })
        };

        let status = report_json(&inspect_text(&tool, args("status")).await);
        assert_eq!(status["task"]["state"], json!("completed"));
        assert_eq!(status["task"]["source"], json!("ledger"));

        // await 命中即终态：不阻塞，也不报超时。
        let awaited = report_json(&inspect_text(&tool, args("await")).await);
        assert_eq!(awaited["timed_out"], json!(false));
        assert_eq!(awaited["task"]["source"], json!("ledger"));

        let output = report_json(&inspect_text(&tool, args("output")).await);
        assert_eq!(output["source"], json!("ledger"));
        assert_eq!(output["body"], json!("正文"));

        // cancel 没有可取消的活实例，仍报 NotOpen。
        let err = tool
            .call(args("cancel").to_string())
            .await
            .expect_err("cancel requires an open workspace");
        assert!(err.to_string().contains("not open"), "{err}");
        let err = hub
            .list_tasks(dir.path(), &TaskFilter::default())
            .await
            .expect_err("list requires an open workspace");
        assert!(matches!(err, WorkspaceToolError::NotOpen { .. }), "{err}");
    }

    /// 空间没开、台账也没有这条任务：报「不存在」而不是「空间没开」；await 同样立即报错。
    #[tokio::test]
    async fn a_closed_workspace_without_a_ledger_row_reports_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let hub = unopened_hub(Arc::new(FakeLedger::default()));

        let err = hub
            .task_snapshot(dir.path(), id)
            .await
            .expect_err("no ledger row means not found");
        assert!(
            matches!(
                err,
                WorkspaceToolError::Machine(MachineError::NotFound { .. })
            ),
            "{err}"
        );
        // 给一个长超时：未命中必须立即报错，而不是等满超时。
        let err = hub
            .await_task(dir.path(), id, Some(Duration::from_secs(30)))
            .await
            .expect_err("no ledger row means not found");
        assert!(
            matches!(
                err,
                WorkspaceToolError::Machine(MachineError::NotFound { .. })
            ),
            "{err}"
        );
    }

    /// orphan 行给专门文案，不能报「不存在」；空间开着与没开同口径。
    ///
    /// 变异点：台账回退不认 orphan ⇒ 退化成 NotFound。
    #[tokio::test]
    async fn an_orphan_ledger_row_reports_orphaned_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let row = ledger_row(id, LEDGER_ORPHAN_STATE, None, None);
        let hubs = [
            restarted_hub(dir.path(), FakeLedger::with_row(dir.path(), row.clone())),
            unopened_hub(FakeLedger::with_row(dir.path(), row)),
        ];
        for hub in hubs {
            let err = hub
                .task_snapshot(dir.path(), id)
                .await
                .expect_err("orphan rows must not pass as snapshots");
            assert!(
                matches!(err, WorkspaceToolError::TaskOrphaned { .. }),
                "{err}"
            );
            assert!(err.to_string().contains("orphaned"), "{err}");

            let err = hub
                .await_task(dir.path(), id, Some(Duration::from_secs(2)))
                .await
                .expect_err("orphan rows must not pass as snapshots");
            assert!(
                matches!(err, WorkspaceToolError::TaskOrphaned { .. }),
                "{err}"
            );

            let err = hub
                .task_output(dir.path(), id)
                .await
                .expect_err("orphan rows have no recoverable body");
            assert!(
                matches!(err, WorkspaceToolError::TaskOrphaned { .. }),
                "{err}"
            );

            // 工具层原样透出专门文案，不被 "not found" 顶替。
            let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
            let err = tool
                .call(
                    json!({
                        "dir": dir.path().display().to_string(),
                        "task_id": id.to_string(),
                        "action": "status"
                    })
                    .to_string(),
                )
                .await
                .expect_err("orphan rows must surface their own message");
            assert!(err.to_string().contains("orphaned"), "{err}");
        }
    }

    /// 活任务的全文出口：按字符分页，`next_offset` 到位即 `null`。
    ///
    /// 变异点：分页退化成「一次返整段」⇒ 第一页的 `body` 与 `next_offset` 断言红；
    /// 把 `offset` 当字节用 ⇒ 汉字被劈开、拼回来的正文与原文不等（CJK 正文那条）。
    #[tokio::test]
    async fn action_output_pages_the_live_body_by_characters() {
        let (agent, _provider) = scripted_agent(vec![completed("重构完成")]);
        let runtime = test_runtime();
        let hub = Arc::new(WorkspaceHub::with_system_config(Arc::new(test_config())));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));
        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let first = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "output",
                    "limit": 3
                }),
            )
            .await,
        );
        assert_eq!(first["action"], json!("output"));
        assert_eq!(first["source"], json!("live"));
        assert_eq!(
            first["output_retention"],
            json!("full"),
            "有正文可取就是 full"
        );
        assert_eq!(first["offset"], json!(0));
        assert_eq!(first["limit"], json!(3));
        assert_eq!(first["total_chars"], json!(4));
        assert_eq!(first["body"], json!("重构完"), "按字符切，不按字节");
        assert_eq!(first["next_offset"], json!(3));
        assert_eq!(first["note"], Value::Null, "正文在手上时不该有缺失提示");

        let second = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "output",
                    "offset": 3,
                    "limit": 3
                }),
            )
            .await,
        );
        assert_eq!(second["body"], json!("成"));
        assert_eq!(
            second["next_offset"],
            Value::Null,
            "没有更多时必须给 null，而不是总长"
        );

        // 越界不是「空页」：静默给空串会让调用方以为读完了。
        let err = tool
            .call(
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "output",
                    "offset": 5
                })
                .to_string(),
            )
            .await
            .expect_err("offset past the end must be rejected");
        assert!(err.to_string().contains("past the end"), "{err}");
    }

    /// `action=output` 给的是原样正文：声明行照旧在，只有呈现用的预览才剥它。
    ///
    /// 变异点：正文改走 `snapshot_text`（预览那条路）⇒ 声明行从 body 里消失。
    #[tokio::test]
    async fn action_output_keeps_the_body_verbatim() {
        let decl = format!(r#"@@PECO_ARTIFACT {{"path":"{}"}}"#, "/ws/output/a.jpg");
        let body = format!("开头\n{decl}\n结尾");
        let (agent, _provider) = scripted_agent(vec![completed(&body)]);
        let runtime = test_runtime();
        let hub = Arc::new(WorkspaceHub::with_system_config(Arc::new(test_config())));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));
        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let status = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "status"
                }),
            )
            .await,
        );
        let preview = status["task"]["output"].as_str().expect("预览必须有正文");
        assert!(
            !preview.contains("@@PECO_ARTIFACT"),
            "声明行不该进模型上下文：{preview:?}"
        );

        let page = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "output"
                }),
            )
            .await,
        );
        assert_eq!(page["body"], json!(body), "分页给的必须是原样正文");
        assert_eq!(page["total_chars"], json!(body.chars().count()));
    }

    /// 分页参数只属于 `output`：其它 action 传了必须报错，不能静默忽略。
    #[tokio::test]
    async fn action_output_rejects_paging_parameters_on_other_actions() {
        let tool = InspectWorkspaceTask::new(Weak::new());
        let err = tool
            .call(
                json!({
                    "dir": "/tmp/anywhere",
                    "task_id": Uuid::nil().to_string(),
                    "action": "status",
                    "offset": 10
                })
                .to_string(),
            )
            .await
            .expect_err("offset on status must be rejected");
        assert!(
            err.to_string().contains("only apply to action=output"),
            "{err}"
        );

        let err = tool
            .call(
                json!({
                    "dir": "/tmp/anywhere",
                    "task_id": Uuid::nil().to_string(),
                    "action": "await",
                    "limit": 10
                })
                .to_string(),
            )
            .await
            .expect_err("limit on await must be rejected");
        assert!(
            err.to_string().contains("only apply to action=output"),
            "{err}"
        );

        let err = tool
            .call(
                json!({
                    "dir": "/tmp/anywhere",
                    "task_id": Uuid::nil().to_string(),
                    "action": "output",
                    "limit": MAX_OUTPUT_LIMIT_CHARS + 1
                })
                .to_string(),
            )
            .await
            .expect_err("limit above the cap must be rejected");
        assert!(err.to_string().contains("limit must be in"), "{err}");
    }

    /// 在飞的任务没有可交付正文：`body=null` + 提示，而不是报错。
    ///
    /// 变异点：不判终态、直接按 `outcome.output` 取 ⇒ `body` 断言红；改成报错 ⇒
    /// 调用方把「还没跑完」当成「取不到」。
    #[tokio::test]
    async fn action_output_on_a_running_task_reports_no_body() {
        let (agent, entered, _release) = gated_master_agent();
        let runtime = test_runtime();
        let hub = Arc::new(WorkspaceHub::with_system_config(Arc::new(test_config())));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));
        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Task,
                None,
            )
            .await
            .expect("dispatch");
        entered.notified().await;

        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let report = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": receipt.workspace,
                    "task_id": receipt.task_id,
                    "action": "output"
                }),
            )
            .await,
        );
        assert_eq!(report["source"], json!("live"));
        assert_eq!(
            report.get("output_retention"),
            Some(&Value::Null),
            "还没终态就谈不上留存：键必须在，值是 null"
        );
        assert_eq!(report["body"], Value::Null, "未完的任务没有正文可给");
        assert_eq!(report["next_offset"], Value::Null);
        assert_eq!(report["total_chars"], Value::Null);
        let note = report["note"].as_str().expect("必须说清为什么没有正文");
        assert!(note.contains("尚未终态"), "{note}");
    }

    /// 只剩摘要的行：`body` 必须是 `null`，摘要走 `digest`，长度注明不可考。
    ///
    /// 变异点：把摘要塞进 `body` ⇒ `body` 断言红；`total_chars` 填 0 / null ⇒
    /// 长度断断言红（摘要长度是已知的，原文长度才是不可考的）。
    #[tokio::test]
    async fn action_output_refuses_to_invent_a_body_for_a_digest_only_row() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let digest = "摘".repeat(MAX_DIGEST_CHARS);
        let hub = restarted_hub(
            dir.path(),
            FakeLedger::with_row(dir.path(), ledger_row(id, "completed", None, Some(&digest))),
        );
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let report = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": id.to_string(),
                    "action": "output"
                }),
            )
            .await,
        );
        assert_eq!(report["source"], json!("ledger"));
        assert_eq!(
            report["output_retention"],
            json!("digest_only"),
            "摘要代原文必须自报 digest_only"
        );
        assert_eq!(report["body"], Value::Null, "摘要不是正文，不得塞进 body");
        assert_eq!(report["digest"], json!(digest));
        assert_eq!(report["total_chars"], json!(MAX_DIGEST_CHARS));
        assert_eq!(report["next_offset"], Value::Null);
        let note = report["note"].as_str().expect("必须说清这是摘要");
        assert!(note.contains("原文长度不可考"), "{note}");
    }

    /// 台账正文分页：CJK 正文逐字符拼回来必须与原文逐字相等。
    #[tokio::test]
    async fn action_output_pages_the_ledger_body_across_pages() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let body = format!(
            "HEAD{}MID{}TAIL{}",
            "中".repeat(7_000),
            "文".repeat(7_000),
            "尾".repeat(6_000)
        );
        let hub = restarted_hub(
            dir.path(),
            FakeLedger::with_row(dir.path(), ledger_row(id, "completed", Some(&body), None)),
        );
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let total_chars = body.chars().count();

        let mut offset = 0usize;
        let mut assembled = String::new();
        loop {
            let page = report_json(
                &inspect_text(
                    &tool,
                    json!({
                        "dir": dir.path().display().to_string(),
                        "task_id": id.to_string(),
                        "action": "output",
                        "offset": offset,
                        "limit": 8_000
                    }),
                )
                .await,
            );
            assert_eq!(page["source"], json!("ledger"));
            assert_eq!(page["total_chars"], json!(total_chars));
            assembled.push_str(page["body"].as_str().expect("body 必须是原文"));
            match page["next_offset"].as_u64() {
                Some(next) => {
                    assert!(next > offset as u64, "next_offset 必须前进：{next}");
                    offset = next as usize;
                }
                None => break,
            }
        }

        assert_eq!(assembled, body, "分页拼回来必须与原文逐字相等");
        assert!(assembled.contains("HEAD"), "头段标记必须在");
        assert!(assembled.contains("MID"), "中段标记必须在");
        assert!(assembled.contains("TAIL"), "尾段标记必须在");
    }

    /// 既无正文又无摘要：不得报成有损或截断，只说「无法取回」。
    ///
    /// 变异点：缺摘要也标 `digest_only` ⇒
    /// `output_truncated` / `output_lossy` 两条断言红。
    #[tokio::test]
    async fn a_ledger_row_without_body_or_digest_reports_nothing_retained() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let hub = restarted_hub(
            dir.path(),
            FakeLedger::with_row(dir.path(), ledger_row(id, "completed", None, None)),
        );
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let snapshot = hub.task_snapshot(dir.path(), id).await.expect("台账命中");
        assert_eq!(
            snapshot.labels.get("output_retention").map(String::as_str),
            Some("none"),
            "两样都没有就不是 digest_only"
        );

        let status = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": id.to_string(),
                    "action": "status"
                }),
            )
            .await,
        );
        let task = &status["task"];
        assert_eq!(task["output"], Value::Null);
        assert_eq!(
            task["output_truncated"],
            json!(false),
            "什么都没有留存，不能声称被截断"
        );
        assert_eq!(task["output_lossy"], json!(false));
        assert_eq!(
            task["output_retention"],
            json!("none"),
            "两样都没有是 none，不是 digest_only"
        );
        assert_eq!(task["kind"], Value::Null, "台账不存 kind：给 null");
        let note = task["note"].as_str().expect("必须说清没有留存");
        assert!(note.contains("无法取回"), "{note}");

        let output = report_json(
            &inspect_text(
                &tool,
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": id.to_string(),
                    "action": "output"
                }),
            )
            .await,
        );
        assert_eq!(output["body"], Value::Null);
        assert_eq!(output["digest"], Value::Null);
        assert_eq!(output["total_chars"], Value::Null);
        assert_eq!(
            output["output_retention"],
            json!("none"),
            "action=output 与 status 同口径"
        );
    }

    /// `terminal_at` 非空但状态不是终态：库外不变式不能当判据。
    ///
    /// 变异点：删掉 `state.is_terminal()` 断言 ⇒ 这条从 NotFound 变成一个编出来的
    /// 快照，`action=output` 也会给出正文。
    #[tokio::test]
    async fn a_terminal_timestamp_without_a_terminal_state_is_not_served() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let hub = restarted_hub(
            dir.path(),
            FakeLedger::with_row(dir.path(), ledger_row(id, "working", Some("正文"), None)),
        );

        let err = hub
            .task_snapshot(dir.path(), id)
            .await
            .expect_err("非终态行不得变成快照");
        assert!(
            matches!(
                err,
                WorkspaceToolError::Machine(MachineError::NotFound { .. })
            ),
            "{err}"
        );

        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));
        let err = tool
            .call(
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": id.to_string(),
                    "action": "output"
                })
                .to_string(),
            )
            .await
            .expect_err("非终态行没有正文可取");
        assert!(err.to_string().contains("not found in workspace"), "{err}");
    }

    /// 台账读不出来时如实报错，不伪装成「任务不存在」。
    #[tokio::test]
    async fn a_failing_ledger_surfaces_its_own_error() {
        struct BrokenLedger;

        impl TaskLedger for BrokenLedger {
            fn find_terminal<'a>(
                &'a self,
                _work_dir: &Path,
                _task_id: &str,
            ) -> Pin<Box<dyn Future<Output = Result<Option<LedgerTask>, String>> + Send + 'a>>
            {
                Box::pin(async move { Err("database is locked".to_string()) })
            }

            fn find_output<'a>(
                &'a self,
                _work_dir: &Path,
                _task_id: &str,
            ) -> Pin<Box<dyn Future<Output = Result<Option<LedgerOutput>, String>> + Send + 'a>>
            {
                Box::pin(async move { Err("database is locked".to_string()) })
            }

            fn list_terminal_ids<'a>(
                &'a self,
                _work_dir: &Path,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send + 'a>>
            {
                Box::pin(async move { Err("database is locked".to_string()) })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (agent, _provider) = scripted_agent(vec![]);
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()))
            .with_ledger(Arc::new(BrokenLedger));
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, test_runtime()));

        let err = hub
            .task_snapshot(dir.path(), TaskId(Uuid::new_v4()))
            .await
            .expect_err("台账故障必须显形");
        assert_eq!(
            err.to_string(),
            "task ledger query failed: database is locked",
            "{err}"
        );
    }

    /// 台账里还有在飞的行时不得回退：本进程没有句柄，就不是「有」。
    ///
    /// 变异点：回退改判 `terminal_at` ⇒ 这条从 NotFound 变成一个编出来的快照。
    #[tokio::test]
    async fn a_running_ledger_row_is_not_served_as_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let mut row = ledger_row(id, "working", Some("半截正文"), None);
        row.terminal_at = None;
        let hub = restarted_hub(dir.path(), FakeLedger::with_row(dir.path(), row));
        let tool = InspectWorkspaceTask::new(Arc::downgrade(&hub));

        let err = hub
            .task_snapshot(dir.path(), id)
            .await
            .expect_err("在飞的行不得回退");
        assert!(
            matches!(
                err,
                WorkspaceToolError::Machine(MachineError::NotFound { .. })
            ),
            "{err}"
        );

        let err = tool
            .call(
                json!({
                    "dir": dir.path().display().to_string(),
                    "task_id": id.to_string(),
                    "action": "status"
                })
                .to_string(),
            )
            .await
            .expect_err("在飞的行仍要报不存在");
        assert!(err.to_string().contains("not found in workspace"), "{err}");
    }

    /// 状态串认不出来时不编一个终态（orphan 是认得的失联态，另有专门报错）。
    #[tokio::test]
    async fn an_unrepresentable_ledger_state_is_not_invented() {
        let dir = tempfile::tempdir().unwrap();
        let id = TaskId(Uuid::new_v4());
        let hub = restarted_hub(
            dir.path(),
            FakeLedger::with_row(dir.path(), ledger_row(id, "meltdown", Some("正文"), None)),
        );

        let err = hub
            .task_snapshot(dir.path(), id)
            .await
            .expect_err("未知状态不得变成快照");
        assert!(
            matches!(
                err,
                WorkspaceToolError::Machine(MachineError::NotFound { .. })
            ),
            "{err}"
        );
    }

    #[test]
    fn inspect_workspace_task_definition_matches_the_contract() {
        let definition = InspectWorkspaceTask::new(Weak::new()).definition();
        assert_eq!(definition.name, "inspect_workspace_task");
        assert_eq!(
            definition.parameters["required"],
            json!(["dir", "task_id", "action"])
        );
        assert_eq!(
            definition.parameters["properties"]["action"]["enum"],
            json!(["status", "await", "cancel", "output"])
        );
        assert_eq!(
            definition.parameters["properties"]["limit"]["default"],
            json!(DEFAULT_OUTPUT_LIMIT_CHARS)
        );
        assert_eq!(
            definition.parameters["properties"]["limit"]["maximum"],
            json!(MAX_OUTPUT_LIMIT_CHARS)
        );
        assert_eq!(
            definition.parameters["properties"]["offset"]["default"],
            json!(0)
        );
        assert_eq!(
            definition.parameters["properties"]["timeout_secs"]["maximum"],
            json!(MAX_TIMEOUT_SECS)
        );
    }

    #[test]
    fn dispatch_definition_hides_internal_agents() {
        let tool = DispatchToWorkspace::new(Weak::new());
        let def = tool.definition();

        assert_eq!(def.name, "dispatch_to_workspace");
        assert_eq!(def.parameters["required"], json!(["dir", "prompt"]));
        assert!(
            def.parameters["properties"].get("agent_name").is_none(),
            "callers must not choose internal agents"
        );
        assert_eq!(
            def.parameters["properties"]["wait"]["default"],
            json!(false)
        );

        let text =
            tool.call(r#"{"dir":"/tmp/ws","prompt":"go","agent_name":"@coder"}"#.to_string());
        let err = futures::executor::block_on(text).expect_err("unknown fields must be rejected");
        assert!(matches!(err, ToolError::JsonError(_)), "{err}");
    }

    #[test]
    fn create_and_open_definitions_match_the_contract() {
        let create = CreateWorkspace::new(Weak::new());
        assert_eq!(
            create.definition().parameters["required"],
            json!(["dir", "team", "name", "description"])
        );

        let open = OpenWorkspace::new(Weak::new(), "alice".to_string());
        let definition = open.definition();
        assert_eq!(definition.parameters["required"], json!(["dir"]));
        assert!(
            definition.parameters["properties"].get("label").is_some(),
            "label stays offered as an optional parameter"
        );
        assert!(
            definition.description.contains("daemon"),
            "the description must say which host ignores label: {}",
            definition.description
        );
    }

    /// 不传 label 也要能走到执行路径：参数校验只要求 dir。
    #[tokio::test]
    async fn open_workspace_accepts_arguments_without_a_label() {
        let tool = OpenWorkspace::new(Weak::new(), "alice".to_string());
        let err = tool
            .call(json!({ "dir": "/tmp/anywhere" }).to_string())
            .await
            .expect_err("a dropped hub is an error, not a JSON error");
        assert!(
            matches!(&err, ToolError::ToolCallError(inner) if inner.to_string().contains("hub is gone")),
            "{err}"
        );
    }

    /// label 缺省时用宿主身份（daemon 的 kb_scope）打开，而不是空值或直接拒绝。
    #[tokio::test]
    async fn open_workspace_falls_back_to_the_host_identity() {
        let (agent, _provider) = scripted_agent(vec![]);
        let (hub, opener) = fake_hub(agent, test_runtime());
        let (_team, _dir, info) = create_workspace(&hub);
        let tool = OpenWorkspace::new(Arc::downgrade(&hub), "alice".to_string());

        let content = tool
            .call(json!({ "dir": info.dir.clone() }).to_string())
            .await
            .expect("a workspace opens without a label");
        assert!(matches!(content, Content::Text(_)));
        assert_eq!(opener.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            hub.get(Path::new(&info.dir)).expect("opened").label(),
            "alice",
            "the host identity becomes the label"
        );

        // 显式 label 仍然生效：与已打开实例不同即拒绝，不静默改绑作用域。
        let other = OpenWorkspace::new(Arc::downgrade(&hub), "alice".to_string());
        let err = other
            .call(json!({ "dir": info.dir, "label": "bob" }).to_string())
            .await
            .expect_err("a different label must not silently rebind the scope");
        assert!(err.to_string().contains("already open"), "{err}");
    }

    // ── 会话模式：注入缝、准入持有期、labels ────────────────────────────

    /// 准入锁探针挂在 `descriptor()` 上：`hub.submit` 之前 core 最后一次调进执行体
    /// 就是这里，锁提前放了立刻看得见。
    struct ProbedMachine {
        kind: String,
        probe: Arc<tokio::sync::Mutex<()>>,
        text: String,
    }

    impl ProbedMachine {
        fn new(kind: &str, probe: Arc<tokio::sync::Mutex<()>>, text: &str) -> Self {
            Self {
                kind: kind.to_string(),
                probe,
                text: text.to_string(),
            }
        }
    }

    fn sink_unavailable(err: SinkError) -> MachineError {
        MachineError::Unavailable {
            reason: err.to_string(),
        }
    }

    #[async_trait]
    impl Machine for ProbedMachine {
        fn descriptor(&self) -> MachineDescriptor {
            assert!(
                self.probe.try_lock().is_err(),
                "the admission guard must still be held before submit"
            );
            MachineDescriptor {
                kind: self.kind.clone(),
                state_tag: "text".to_string(),
                input_tag: "prompt".to_string(),
                description: "test double standing in for the conversation machine".to_string(),
            }
        }

        async fn submit(&self, _task: Task, sink: TaskSink) -> Result<(), MachineError> {
            sink.begin().await.map_err(sink_unavailable)?;
            sink.finish(
                TaskState::Completed,
                TaskOutcome {
                    output: Some(TaggedJson {
                        tag: "text".to_string(),
                        payload: Value::String(self.text.clone()),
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

    /// 注入缝替身：一把真锁 + 预置的准入结论。拒绝时不取锁，与契约的
    /// 「Err(reason) = 忙，零副作用」同形。
    struct FakeDispatch {
        lock: Arc<tokio::sync::Mutex<()>>,
        deny_task: Option<String>,
        deny_conversation: Option<String>,
        machine: Arc<dyn Machine>,
    }

    impl FakeDispatch {
        fn admitting(lock: Arc<tokio::sync::Mutex<()>>, machine: Arc<dyn Machine>) -> Self {
            Self {
                lock,
                deny_task: None,
                deny_conversation: None,
                machine,
            }
        }
    }

    #[async_trait]
    impl ConversationDispatch for FakeDispatch {
        async fn admit_task(&self) -> Result<TaskAdmission, String> {
            if let Some(reason) = &self.deny_task {
                return Err(reason.clone());
            }
            Ok(TaskAdmission::new(self.lock.clone().lock_owned().await))
        }

        async fn admit_conversation(&self) -> Result<ConversationAdmission, String> {
            if let Some(reason) = &self.deny_conversation {
                return Err(reason.clone());
            }
            let guard = self.lock.clone().lock_owned().await;
            Ok(ConversationAdmission::new(Arc::clone(&self.machine), guard))
        }
    }

    /// 缺省 mode = task，且宿主没有注入缝时执行路径一步不多：回执只多一个字段、
    /// labels 一个键都不多、任务仍跑在 `agent:@master` 上。
    ///
    /// 变异方法：task 模式也插 `dispatch_mode` ⇒ labels 键集断言变红。
    #[tokio::test]
    async fn task_mode_is_the_default_and_keeps_the_original_path() {
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let runtime = test_runtime();
        let hub = Arc::new(WorkspaceHub::with_system_config(Arc::new(test_config())));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));

        // 走工具层且不带 mode：缺省值、参数解析、回执序列化一起覆盖。
        let tool = DispatchToWorkspace::new(Arc::downgrade(&hub));
        let out = tool
            .call(
                json!({
                    "dir": dir.path().display().to_string(),
                    "prompt": "hi",
                    "wait": true
                })
                .to_string(),
            )
            .await
            .expect("dispatch");
        let Content::Text(text) = out else {
            panic!("the receipt is a text payload");
        };
        let receipt: Value = serde_json::from_str(&text).expect("the receipt is json");

        let baseline: HashSet<&str> = [
            "dispatch_id",
            "task_id",
            "workspace",
            "state",
            "output",
            "timed_out",
        ]
        .into_iter()
        .collect();
        let now: HashSet<&str> = receipt
            .as_object()
            .expect("the receipt is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            now.difference(&baseline).copied().collect::<HashSet<_>>(),
            HashSet::from(["mode"]),
            "mode is the only new receipt field"
        );
        assert!(
            baseline.difference(&now).next().is_none(),
            "no baseline field may disappear: {now:?}"
        );
        assert_eq!(receipt["mode"], json!("task"));

        let task_id = TaskId(receipt["task_id"].as_str().unwrap().parse().unwrap());
        let snapshot = runtime.hub().expect("hub");
        let snapshot = snapshot.snapshot(&task_id).await.expect("snapshot");
        assert_eq!(
            snapshot.kind, "agent:@master",
            "the default mode still runs on the registered agent machine"
        );
        assert_eq!(snapshot.state, TaskState::Completed);
        assert!(
            snapshot.state_detail.is_none(),
            "both modes leave state_detail empty"
        );
        assert_eq!(
            snapshot.labels.keys().cloned().collect::<Vec<_>>(),
            vec!["origin".to_string()],
            "task mode adds no label"
        );
    }

    /// 宿主没有注入缝（含尚未装配完）：conversation 模式同步报不支持，且零副作用 ——
    /// 不注册执行体、不留活跃任务。
    #[tokio::test]
    async fn conversation_mode_is_rejected_when_the_host_offers_no_seam() {
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(dir.path(), fake_handle("alice", agent, runtime.clone()));

        let err = hub
            .dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Conversation,
                None,
            )
            .await
            .expect_err("a host without the seam cannot run conversation mode");
        assert!(
            matches!(err, WorkspaceToolError::InvalidArgument(_)),
            "an unsupported host is an input error, not a busy workspace: {err}"
        );
        assert!(
            err.to_string().contains("not supported by this host"),
            "{err}"
        );

        let task_hub = runtime.hub().expect("hub");
        assert!(
            task_hub.active_tasks().is_empty(),
            "nothing may be submitted"
        );
        let probe = build_task(
            "conversation:@master",
            "hi",
            None,
            "alice",
            true,
            DISPATCH_ORIGIN,
        );
        assert!(
            matches!(
                task_hub.submit("conversation:@master", probe).await,
                Err(MachineError::UnknownKind { .. })
            ),
            "the conversation machine must never be registered"
        );
    }

    /// conversation 模式：执行体按 `conversation:@master` 注册、任务带模式标签、
    /// `agent:@master` 那一格不受影响。
    #[tokio::test]
    async fn conversation_mode_registers_its_own_kind_and_labels_the_task() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let machine = Arc::new(ProbedMachine::new(
            "conversation:@master",
            Arc::clone(&lock),
            "from conversation",
        ));
        let dispatch = Arc::new(FakeDispatch::admitting(Arc::clone(&lock), machine));
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(
            dir.path(),
            fake_handle_with_seam(
                "alice",
                agent,
                runtime.clone(),
                Some(dispatch),
                Some(Arc::clone(&lock)),
            ),
        );

        let receipt = hub
            .dispatch(
                dir.path(),
                "hi",
                true,
                None,
                Some(5),
                DispatchMode::Conversation,
                None,
            )
            .await
            .expect("dispatch");
        assert_eq!(receipt.mode, "conversation");
        assert_eq!(receipt.output.as_deref(), Some("from conversation"));

        let task_hub = runtime.hub().expect("hub");
        let task_id = TaskId(receipt.task_id.parse().expect("task id is a uuid"));
        let snapshot = task_hub.snapshot(&task_id).await.expect("snapshot");
        assert_eq!(snapshot.kind, "conversation:@master");
        assert_eq!(
            snapshot.labels.get(LABEL_DISPATCH_MODE).map(String::as_str),
            Some("conversation"),
            "the observation side must be able to tell the modes apart"
        );
        assert!(snapshot.state_detail.is_none());

        let probe = build_task(
            "agent:@master",
            "again",
            None,
            "alice",
            true,
            DISPATCH_ORIGIN,
        );
        assert!(
            task_hub.submit("agent:@master", probe).await.is_ok(),
            "the agent kind keeps its registration; the two modes never overwrite each other"
        );
    }

    /// 准入守卫在宿主回调期间一直被持有，`dispatch` 返回时已经放掉。提前 drop 会把
    /// 「预检 → 提交」的窗口重新打开，反向排他就漏了。
    ///
    /// 两个模式各有一条持锁期内必经的探针：句柄的 `machine_runtime()`（准入之后
    /// 立刻调用）与会话执行体的 `descriptor()`（提交之前最后一次调进执行体）。
    ///
    /// 探针覆盖不到最后一段：`ensure_machine_instance` 之后到 `hub.submit` 返回之间
    /// 不再有回调进执行体，要在那一格里观测就得在业务代码里加测试钩子 —— 这条用例
    /// 因此证明的是「宿主回调期间仍持锁 + 返回时已放锁」，不是整段持有期逐点成立。
    #[tokio::test]
    async fn the_admission_guard_is_held_at_host_callbacks_and_released_on_return() {
        for mode in [DispatchMode::Task, DispatchMode::Conversation] {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            let machine = Arc::new(ProbedMachine::new(
                "conversation:@master",
                Arc::clone(&lock),
                "done",
            ));
            let dispatch = Arc::new(FakeDispatch::admitting(Arc::clone(&lock), machine));
            let (agent, _provider) = scripted_agent(vec![completed("done")]);
            let runtime = test_runtime();
            let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
            let dir = tempfile::tempdir().unwrap();
            hub.insert_for_test(
                dir.path(),
                fake_handle_with_seam(
                    "alice",
                    agent,
                    runtime.clone(),
                    Some(dispatch),
                    Some(Arc::clone(&lock)),
                ),
            );

            hub.dispatch(dir.path(), "hi", false, None, None, mode, None)
                .await
                .expect("dispatch");
            assert!(
                lock.try_lock().is_ok(),
                "{} mode must have released the guard by the time dispatch returns",
                mode.as_str()
            );
        }
    }

    /// 准入拿到之后、提交之前失败（执行体的 `descriptor().kind` 与注册键不一致）：错误
    /// 必须原样返回，且那把锁已经放掉 —— 守卫被错误路径吞掉，反向排他就会从此永久拒绝
    /// 该空间的一切派发。
    ///
    /// 变异方法：把 `admission` 的可变所有权挪进一个活得比函数久的容器（错误路径不再
    /// 由栈展开释放）→ 「锁已释放」断言变红。
    #[tokio::test]
    async fn a_failing_registration_releases_the_admission_guard() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        // 注册键取自 agent 名，`descriptor().kind` 来自执行体自己：两者不一致时
        // `ensure_machine_instance` 在提交之前就拒绝。
        let machine = Arc::new(ProbedMachine::new(
            "conversation:someone-else",
            Arc::clone(&lock),
            "never submitted",
        ));
        let dispatch = Arc::new(FakeDispatch::admitting(Arc::clone(&lock), machine));
        let (agent, _provider) = scripted_agent(vec![completed("done")]);
        let runtime = test_runtime();
        let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
        let dir = tempfile::tempdir().unwrap();
        hub.insert_for_test(
            dir.path(),
            fake_handle_with_seam(
                "alice",
                agent,
                runtime.clone(),
                Some(dispatch),
                Some(Arc::clone(&lock)),
            ),
        );

        let err = hub
            .dispatch(
                dir.path(),
                "hi",
                false,
                None,
                None,
                DispatchMode::Conversation,
                None,
            )
            .await
            .expect_err("an instance whose kind disagrees with its register key must be rejected");
        match &err {
            WorkspaceToolError::Runtime(RuntimeError::Register { kind, reason }) => {
                assert_eq!(kind, "conversation:@master");
                assert!(reason.contains("conversation:someone-else"), "{reason}");
            }
            other => panic!("注册失败必须按运行时错误原样返回: {other}"),
        }
        assert!(
            lock.try_lock().is_ok(),
            "失败路径必须已经把准入守卫放掉，否则该空间从此再也派发不进来"
        );
        assert!(
            runtime.hub().expect("hub").active_tasks().is_empty(),
            "失败的派发不得留下任何任务"
        );
    }

    /// 忙的判据在宿主侧：core 只把 reason 原样带出去，且此时一个任务都没提交。
    #[tokio::test]
    async fn a_busy_workspace_reports_the_blocker_verbatim() {
        for (mode, reason, denied_task) in [
            (
                DispatchMode::Task,
                "conversation-task: 7d1c9d4e-0000-4000-8000-000000000000",
                true,
            ),
            (
                DispatchMode::Conversation,
                "conversation-turn: conv-7",
                false,
            ),
        ] {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            let machine = Arc::new(ProbedMachine::new(
                "conversation:@master",
                Arc::clone(&lock),
                "done",
            ));
            let dispatch = Arc::new(FakeDispatch {
                lock: Arc::clone(&lock),
                deny_task: denied_task.then(|| reason.to_string()),
                deny_conversation: (!denied_task).then(|| reason.to_string()),
                machine,
            });
            let (agent, _provider) = scripted_agent(vec![completed("done")]);
            let runtime = test_runtime();
            let hub = WorkspaceHub::with_system_config(Arc::new(test_config()));
            let dir = tempfile::tempdir().unwrap();
            hub.insert_for_test(
                dir.path(),
                fake_handle_with_seam(
                    "alice",
                    agent,
                    runtime.clone(),
                    Some(dispatch),
                    Some(Arc::clone(&lock)),
                ),
            );

            let err = hub
                .dispatch(dir.path(), "hi", false, None, None, mode, None)
                .await
                .expect_err("a busy workspace must be rejected synchronously");
            match err {
                WorkspaceToolError::WorkspaceOccupied {
                    dir: got,
                    reason: why,
                } => {
                    assert_eq!(why, reason, "the blocker text is passed through unchanged");
                    assert_eq!(
                        got,
                        std::fs::canonicalize(dir.path())
                            .unwrap()
                            .display()
                            .to_string()
                    );
                }
                other => panic!("expected WorkspaceOccupied, got {other}"),
            }
            assert!(
                runtime.hub().expect("hub").active_tasks().is_empty(),
                "a rejected admission submits nothing"
            );
            assert!(
                lock.try_lock().is_ok(),
                "a rejected admission takes no lock"
            );
        }
    }

    /// 新参数必须出现在 definition 里，且默认值与取值集合与契约一致。
    #[test]
    fn dispatch_definition_offers_the_mode_parameter() {
        let tool = DispatchToWorkspace::new(Weak::new());
        let mode = &tool.definition().parameters["properties"]["mode"];
        assert_eq!(mode["enum"], json!(["task", "conversation"]));
        assert_eq!(mode["default"], json!("task"));
        let text = mode["description"]
            .as_str()
            .expect("the parameter explains itself");
        assert!(
            text.contains("Cannot target the space you are currently running in"),
            "self-targeting is structurally impossible, say so up front: {text}"
        );
    }

    /// 非法 mode 在入口就被拒，文案列出允许值：让调用方自己纠正，不靠猜。
    #[test]
    fn an_unknown_mode_lists_the_allowed_values() {
        assert_eq!(DispatchMode::default(), DispatchMode::Task);
        assert_eq!(DispatchMode::default().as_str(), "task");
        assert_eq!(DispatchMode::Conversation.as_str(), "conversation");
        assert_eq!(DispatchMode::parse("task").unwrap(), DispatchMode::Task);
        assert_eq!(
            DispatchMode::parse("conversation").unwrap(),
            DispatchMode::Conversation
        );

        let err = DispatchMode::parse("Conversation").expect_err("the value is case sensitive");
        let text = err.to_string();
        assert!(text.contains("Conversation"), "{text}");
        assert!(text.contains("\"task\""), "{text}");
        assert!(text.contains("\"conversation\""), "{text}");
    }

    /// 老回执（没有 `mode` 字段）读出来就是 task 模式：观察侧跨版本不炸。
    #[test]
    fn a_receipt_without_mode_reads_as_task() {
        let receipt: DispatchReceipt = serde_json::from_str(
            r#"{"dispatch_id":"d","task_id":"t","workspace":"w","state":"submitted","output":null,"timed_out":false}"#,
        )
        .expect("an old receipt still parses");
        assert_eq!(receipt.mode, "task");
    }
}
