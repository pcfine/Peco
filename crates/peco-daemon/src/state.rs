//! 进程内共享状态：HTTP 处理函数与启动链路的唯一依赖入口。
//!
//! 打包成一个 `Clone` 结构体而不是让 handler 各取所需：`AppState` 是
//! `Router::with_state` 的唯一参数，加依赖时只改这里，不必改每个 handler 签名。
//!
//! 已打开实例表只有一张：`peco_core::tools::WorkspaceHub`。daemon 不再维护
//! `ws_id → 实例` 的第二份缓存；ws_id 与目录的映射只存在 `workspaces.work_dir`。

use std::path::PathBuf;
use std::sync::Arc;

use peco_core::agent::LooperConfig;
use peco_core::agent::hooks::DispatchWatchHook;
use peco_core::tools::WorkspaceHub;
use sqlx::SqlitePool;

use crate::chat::active::ChatActiveRuns;
use crate::chat::run::RunLimits;
use crate::config::DaemonConfig;
use crate::schedule::scheduler::Scheduler;
use crate::shutdown::Shutdown;
use crate::space::SpaceEnv;
use crate::space::reaper::SpaceReaper;
use crate::space::registry::SpaceRegistry;
use crate::space::tasks::TaskObserver;
use crate::wake::pump::WakePump;
use crate::web_auth::WebAuth;

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub hub: Arc<WorkspaceHub>,
    pub env: Arc<SpaceEnv>,
    pub config: Arc<DaemonConfig>,
    /// 跨空间任务台账 sink + 广播（HTTP 查询与未来 SSE 共用）。
    pub tasks: Arc<TaskObserver>,
    /// 资源模块（agent / skill / knowledge / mcp）把团队变成实例的唯一入口。
    pub spaces: Arc<SpaceRegistry>,
    /// 会话级 chat 控制注册表：暂停/恢复必须从**另一条请求**触达在途 looper，
    /// 而 looper 由 SSE 请求任务独占持有，故只能在这里留一个会话 → 控制通道的表。
    pub chat_runs: Arc<ChatActiveRuns>,
    /// 唤醒轮的时长上限。三个起轮入口都传这一份值 —— HTTP 直接取这里，投递端与
    /// 调度器在装配时各自拿一份拷贝。生产值即 `RunLimits::default()`；端到端用例
    /// 换掉它就能把「上限到点」压到毫秒级。
    pub run_limits: RunLimits,
    /// 任务终态 → 派发方会话的投递泵。观察者叫醒它，它按台账逐目标分组投递。
    pub wake: Arc<WakePump>,
    /// 定时任务的调度器：手动运行的入口在它身上，列表与历史只读库里那两张表。
    pub schedules: Arc<Scheduler>,
    /// 空间空闲回收器：只有一个长驻循环，不对外提供接口。
    pub reaper: Arc<SpaceReaper>,
    /// 停机闩：长驻循环与永久 SSE 都 select 它。
    pub shutdown: Shutdown,
    /// Web 访问身份：Bearer 令牌与会话 cookie 的判定都从这里取。
    pub web_auth: Arc<WebAuth>,
}

impl AppState {
    /// 为一次 AgentLooper 会话组装派发观察 hook。
    ///
    /// 只是转调 [`SpaceEnv::dispatch_hook`]：空间打开时的 machine 执行体走同一条
    /// 构造路径，两处各写一份会让 `origin_dir` / `principal` 的取值漂移。
    pub fn dispatch_hook(
        &self,
        origin_ws_id: String,
        principal: String,
        origin_dir: PathBuf,
        conversation_id: Option<String>,
    ) -> Arc<DispatchWatchHook> {
        self.env
            .dispatch_hook(origin_ws_id, principal, origin_dir, conversation_id)
    }

    /// 为一次 `AgentLooper` 会话组装配置。
    ///
    /// 只是转调 [`SpaceEnv::looper_config`]：无 HTTP 客户端的会话运行只拿得到
    /// [`SpaceEnv`]，两条入口各写一份会让 hook 链与动态清单在两个方向上漂移。
    pub fn looper_config(&self, ws_id: &str, team_id: &str, work_dir: PathBuf) -> LooperConfig {
        self.env.looper_config(ws_id, team_id, work_dir)
    }
}
