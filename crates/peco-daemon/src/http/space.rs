//! `/api/spaces` —— 空间列表、创建、详情、运行属性修改、打开与关闭、删除。
//!
//! 每个 handler 只做三件事：取参数、调领域函数、拼响应；门槛与决策表都在
//! `space::close` 与 `space::open` 里，这里重复一遍就会有两份定义。

use std::path::Path;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::config::resolve_exit_policy;
use crate::db::dispatches;
use crate::db::workspaces::{self, WorkspaceRow};
use crate::error::DaemonError;
use crate::space::close as space_close;
use crate::space::manifest;
use crate::space::open;
use crate::space::peco::PECO_TEAM_ID;
use crate::space::trash as space_trash;
use crate::state::AppState;

const STATUS_OPEN: &str = "open";
const STATUS_CLOSED: &str = "closed";

/// `SpaceView.state` 的三种取值：前端的三个分组读它，不再从 `closed_at` 猜。
const STATE_ACTIVE: &str = "active";
const STATE_CLOSED: &str = "closed";
const STATE_TRASHED: &str = "trashed";

/// marker 的身份字段；`exit_policy` / `label` 属于 DB，不在这里出现。
///
/// `team` 是团队目录末段（团队路径的 id），`user_id` 是单用户 daemon 的固定值
/// —— 记录文件本身不再保存创建者。
#[derive(Debug, Serialize)]
pub struct MarkerInfo {
    pub team: String,
    pub user_id: String,
    pub session_id: String,
    /// 人读名称；刻意不落 `workspaces` 列 —— 名字的事实来源是 marker，DB 只是
    /// 可重建的索引，抄一份进来就多出「改名后信谁」的第二份定义。
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct SpaceView {
    pub ws_id: String,
    pub work_dir: String,
    pub team_id: String,
    pub label: Option<String>,
    pub exit_policy: String,
    /// 两级配置解析后的有效退出策略，仅供 UI 展示与将来自动关闭使用。
    /// 本期关闭动作由 UI 显式触发，`POST /close` 无条件执行。
    pub effective_exit_policy: String,
    /// `open`（实例在注册表里）或 `closed`。
    ///
    /// 只说明「本次进程里开没开」，回答不了「是否曾经被显式关闭」——
    /// 三组划分（进行中 / 已存在 / 已关闭）需要下面的两个时刻列。
    pub status: &'static str,
    /// `active` / `closed` / `trashed`：比 `status` 多一个「在回收站里」。
    ///
    /// 回收站行不在 `GET /api/spaces` 的清单里，但详情仍然回它（前端恢复流程
    /// 要读），靠这个字段区分，不必再从 `closed_at` 反推。
    pub state: &'static str,
    /// 显式关闭的时刻；重新打开会清空。
    pub closed_at: Option<String>,
    /// 最近一次成功打开的时刻；从未打开过为 `null`。
    pub last_opened_at: Option<String>,
    /// Peco 默认空间既不可关闭也不可删除（`POST /close` 与 `DELETE` 都返回 400
    /// `reserved_space`）：前端据此同时隐藏关闭与删除两个按钮。
    pub reserved: bool,
    /// 门槛口径的两个计数，与 close 返回的 409 同一来源。
    pub inflight_dispatch: i64,
    pub inflight_foreign: i64,
    /// 与下面的 `marker` 出自同一次读盘；marker 缺失或损坏时为 `null`。
    pub name: Option<String>,
    pub marker: Option<MarkerInfo>,
}

/// 打开空间后的响应：`agents` 来自刚打开实例的定义清单。
#[derive(Debug, Serialize)]
pub struct SpaceOpened {
    pub ws_id: String,
    pub work_dir: String,
    pub team_id: String,
    pub agents: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    pub work_dir: String,
    pub team_id: String,
    pub label: Option<String>,
    /// 人读名称，写进 marker；空白视同未传，由打开路径兜底。
    pub name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateRequest {
    pub team_id: Option<String>,
    pub label: Option<String>,
    pub exit_policy: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CloseRequest {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    pub include_closed: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PurgeQuery {
    /// 越过在飞任务门槛（回收站与永久销毁共用）。
    pub force: Option<bool>,
    /// `true` = 永久销毁；缺省 = 移入回收站。
    pub purge: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct CloseResponse {
    pub stopped: bool,
}

#[derive(Debug, Serialize)]
pub struct PurgeResponse {
    pub purged: bool,
}

#[derive(Debug, Serialize)]
pub struct TrashResponse {
    pub trashed: bool,
}

#[derive(Debug, Serialize)]
pub struct RestoreResponse {
    pub restored: bool,
    pub ws_id: String,
}

/// 回收站清单的一行：只回答「叫什么、哪个团队、什么时候进去的」。
#[derive(Debug, Serialize)]
pub struct TrashItem {
    pub ws_id: String,
    /// marker 里的人类可读名称；marker 已随删除摘掉，因此实际取自 `label`
    /// 再退回目录末段。
    pub name: String,
    pub team_id: String,
    pub work_dir: String,
    pub trashed_at: String,
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<SpaceView>>, DaemonError> {
    let include_closed = query.include_closed.unwrap_or(true);
    let mut views = Vec::new();
    for row in workspaces::list(&state.pool).await? {
        let view = space_view(&state, row).await?;
        if !include_closed && view.status != STATUS_OPEN {
            continue;
        }
        views.push(view);
    }
    Ok(Json(views))
}

pub async fn detail(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
) -> Result<Json<SpaceView>, DaemonError> {
    let row = by_id(&state, &ws_id).await?;
    Ok(Json(space_view(&state, row).await?))
}

pub async fn create(
    State(state): State<AppState>,
    Json(request): Json<CreateRequest>,
) -> Result<Response, DaemonError> {
    // Peco 只有 `$PECO_HOME/spaces/peco/work` 一个保留空间，不再由用户建第二个。
    // 这道门槛必须早于任何 I/O：`resolve_ws_id` 会补索引行、`create_dir_all` 会
    // 留下目录，拒绝时两者都不该发生。
    if request.team_id == PECO_TEAM_ID {
        return Err(DaemonError::InvalidArgument {
            message: format!("team '{PECO_TEAM_ID}' cannot own new spaces"),
        });
    }
    let work_dir = open::normalize_work_dir(Path::new(&request.work_dir))?;
    let key = work_dir.to_string_lossy().into_owned();
    // `work_dir` 有 UNIQUE 约束，回收站行会一直占着它。同一目录重建前必须先按
    // 销毁语义清掉那一行（会话 + 记忆 + marker）：新空间是新身份，旧身份的会话
    // 留在库里只会变成一条谁也打不开的历史。
    //
    // 这条路径 `force`：能进回收站就说明它已经不在服务中，残下的在飞台账行
    // 不该挡住用户把目录用起来。
    if let Some(row) = workspaces::by_work_dir(&state.pool, &key).await?
        && row.is_trashed()
    {
        space_trash::purge_workspace(&state.env, &state.hub, &row.id, true).await?;
        tracing::info!(ws_id = %row.id, work_dir = %key, "trashed space destroyed to reuse its directory");
    }
    let existed = workspaces::by_work_dir(&state.pool, &key).await?.is_some();

    // 团队校验发生在 resolve_ws_id 内部，且先于任何建目录动作：team 不存在时
    // work_dir 不该被留下来。
    let ws_id = open::resolve_ws_id(&state.env, &work_dir, &request.team_id).await?;
    if let Some(label) = request.label.as_deref()
        && !existed
    {
        workspaces::set_label(&state.pool, &ws_id, Some(label)).await?;
    }

    // 团队校验已通过；Hub 的 `ensure_open` 要求目录存在，旧路径的
    // `open_workspace` 也会在打开前 `create_dir_all`，这里保持同一语义。
    std::fs::create_dir_all(&work_dir).map_err(|e| DaemonError::WorkDirUnusable {
        work_dir: key.clone(),
        reason: e.to_string(),
    })?;

    // 名称只落 marker：须在 `create_dir_all` 之后（独占写要先在目录里建临时文件）、
    // `ensure_open` 之前（打开路径见已有 marker 就不再补写兜底名）；已有记录读回
    // 原值，不会因此改名。
    if let Some(name) = request
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        manifest::ensure_for(
            &work_dir,
            &ws_id,
            &state.env.team_root(&request.team_id),
            name,
        )?;
    }
    let handle = state
        .hub
        .ensure_open(&work_dir, None)
        .await
        .map_err(|e| open::map_tool_error(e, &ws_id))?;
    let ws = handle.workspace();
    let row = by_id(&state, &ws_id).await?;
    let body = SpaceOpened {
        ws_id: row.id.clone(),
        work_dir: row.work_dir.clone(),
        team_id: row.team_id.clone(),
        agents: ws.agent_manager().list_names(),
    };

    let status = if existed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(body)).into_response())
}

pub async fn update(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
    Json(request): Json<UpdateRequest>,
) -> Result<Json<SpaceView>, DaemonError> {
    let row = by_id(&state, &ws_id).await?;

    // 全部校验先于任何写入：改绑失败时 marker 与 DB 都必须保持原样。
    if let Some(exit_policy) = request.exit_policy.as_deref()
        && !matches!(exit_policy, "inherit" | "keep" | "stop")
    {
        return Err(DaemonError::InvalidArgument {
            message: format!("unknown exit_policy '{exit_policy}'"),
        });
    }
    if let Some(team_id) = request.team_id.as_deref() {
        // 换根要重建实例，而保留空间永不关闭：改绑出去就再也没有纠正的窗口。
        if state.env.peco.is_peco_space(&ws_id) && row.team_id != team_id {
            return Err(DaemonError::InvalidArgument {
                message: format!("space '{ws_id}' is reserved; its team is managed by bootstrap"),
            });
        }
        // 改绑到 Peco 同样被拒：保留空间的身份由引导独占，接管的目录会跟它抢
        // 同一个团队能力根。
        if team_id == PECO_TEAM_ID {
            return Err(DaemonError::InvalidArgument {
                message: format!("team '{PECO_TEAM_ID}' is reserved"),
            });
        }
        // 目录不存在 ⇒ `team_missing`（此时什么都没写）；目录存在但缺索引行 ⇒ 先补行。
        open::ensure_team_indexed(&state.env, team_id).await?;
    }

    if let Some(team_id) = request.team_id.as_deref()
        && row.team_id != team_id
    {
        crate::space::rebind_team(&state.env, &row, team_id).await?;
        if state.hub.is_open(Path::new(&row.work_dir)) {
            // 已打开的实例持有旧团队的能力根；换根要重建实例，不能在请求里悄悄做。
            tracing::warn!(
                ws_id = %row.id,
                team_id,
                "team rebound while the space is open; the live instance keeps the old team until reopened"
            );
        }
    }
    if let Some(label) = request.label.as_deref() {
        workspaces::set_label(&state.pool, &row.id, Some(label)).await?;
    }
    if let Some(exit_policy) = request.exit_policy.as_deref() {
        workspaces::set_exit_policy(&state.pool, &row.id, exit_policy).await?;
    }

    let row = by_id(&state, &row.id).await?;
    Ok(Json(space_view(&state, row).await?))
}

/// 打开一个已索引的空间；不重建实例，已经打开就原样返回。
///
/// 打开动作会改 `closed_at` 与 `last_opened_at`，所以视图基于打开之后重读的那一行，
/// 不是打开之前取到的快照。
pub async fn open(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
) -> Result<Json<SpaceView>, DaemonError> {
    // 停机序列会关掉所有已打开空间，此时再开一个只会立刻被丢下。
    if state.shutdown.is_cancelled() {
        return Err(DaemonError::ShuttingDown);
    }
    // 未知 id 在 opener 之前就拒掉：路径错的请求不该走一遍目录判定。
    let row = by_id(&state, &ws_id).await?;
    // 实例活着就已经是「打开」，目录在不在只影响下一次打开：这里放行，
    // 否则删掉一个正在跑的目录会把活着的实例报成 409。
    if state.hub.is_open(Path::new(&row.work_dir)) {
        return Ok(Json(space_view(&state, row).await?));
    }
    open::ensure_open_indexed(&state.env, &state.hub, &ws_id).await?;
    let row = by_id(&state, &ws_id).await?;
    Ok(Json(space_view(&state, row).await?))
}

pub async fn close(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
    Json(request): Json<CloseRequest>,
) -> Result<Json<CloseResponse>, DaemonError> {
    let outcome =
        space_close::close_workspace(&state.env, &state.hub, &ws_id, request.force).await?;
    tracing::info!(
        ws_id,
        force = request.force,
        orphaned = outcome.orphaned,
        "space closed"
    );
    Ok(Json(CloseResponse { stopped: true }))
}

/// `DELETE /api/spaces/{ws_id}`：缺省移入回收站，`?purge=true` 永久销毁。
///
/// 两条分支共用一个路由：它们是同一个资源上的两种删除强度，分成两个 URL 会让
/// 调用方以为「回收站里的空间」是另一种资源。
pub async fn remove(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
    Query(query): Query<PurgeQuery>,
) -> Result<Response, DaemonError> {
    let force = query.force.unwrap_or(false);
    if query.purge.unwrap_or(false) {
        let outcome = space_trash::purge_workspace(&state.env, &state.hub, &ws_id, force).await?;
        tracing::info!(
            ws_id,
            force,
            orphaned = outcome.orphaned,
            "space row purged; ledger and work_dir files kept"
        );
        return Ok(Json(PurgeResponse { purged: true }).into_response());
    }

    let outcome = space_trash::trash_workspace(&state.env, &state.hub, &ws_id, force).await?;
    tracing::info!(
        ws_id,
        force,
        evicted = outcome.evicted,
        "space moved to trash; conversations and memories kept"
    );
    Ok(Json(TrashResponse { trashed: true }).into_response())
}

/// 回收站清单，最近移入的在前。
pub async fn trash(State(state): State<AppState>) -> Result<Json<Vec<TrashItem>>, DaemonError> {
    let rows = workspaces::trashed(&state.pool).await?;
    Ok(Json(
        rows.into_iter()
            .map(|row| TrashItem {
                name: trash_name(&row),
                ws_id: row.id,
                team_id: row.team_id,
                work_dir: row.work_dir,
                trashed_at: row.deleted_at.unwrap_or_default(),
            })
            .collect(),
    ))
}

/// `POST /api/spaces/{ws_id}/restore`：出回收站。
pub async fn restore(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
) -> Result<Json<RestoreResponse>, DaemonError> {
    let restored = space_trash::restore_workspace(&state.env, &ws_id).await?;
    Ok(Json(RestoreResponse { restored, ws_id }))
}

/// 回收站里的展示名：marker → `label` → 目录末段。
///
/// marker 在移入回收站时就被摘掉了，因此实际走的是后两级；先读 marker 是为了
/// 手工把记录文件放回去的人也能看到原来的名字。
fn trash_name(row: &WorkspaceRow) -> String {
    match manifest::read(Path::new(&row.work_dir)) {
        Ok(Some(found)) if !found.name.trim().is_empty() => found.name,
        _ => space_trash::display_name(row),
    }
}

async fn by_id(state: &AppState, ws_id: &str) -> Result<WorkspaceRow, DaemonError> {
    workspaces::by_id(&state.pool, ws_id)
        .await?
        .ok_or_else(|| DaemonError::SpaceNotFound {
            ws_id: ws_id.to_string(),
        })
}

async fn space_view(state: &AppState, row: WorkspaceRow) -> Result<SpaceView, DaemonError> {
    let is_open = state.hub.is_open(Path::new(&row.work_dir));
    let reserved = state.env.peco.is_peco_space(&row.id);
    let inflight = dispatches::inflight_counts(&state.pool, &row.id, &state.env.peco.ws_id).await?;
    let effective_exit_policy = resolve_exit_policy(&row.exit_policy, state.config.exit_policy);
    // 坏 marker 只降级这一行（列表不整体失败）；只读一次，`name` 与 `marker` 同源。
    let marker = marker_info(Path::new(&row.work_dir));
    let state = if row.is_trashed() {
        STATE_TRASHED
    } else if is_open {
        STATE_ACTIVE
    } else {
        STATE_CLOSED
    };
    Ok(SpaceView {
        ws_id: row.id,
        work_dir: row.work_dir.clone(),
        team_id: row.team_id,
        label: row.label,
        exit_policy: row.exit_policy,
        effective_exit_policy: effective_exit_policy.as_str().to_string(),
        status: if is_open { STATUS_OPEN } else { STATUS_CLOSED },
        state,
        closed_at: row.closed_at,
        last_opened_at: row.last_opened_at,
        reserved,
        inflight_dispatch: inflight.dispatch,
        inflight_foreign: inflight.foreign,
        name: marker.as_ref().map(|found| found.name.clone()),
        marker,
    })
}

fn marker_info(work_dir: &Path) -> Option<MarkerInfo> {
    match manifest::read(work_dir) {
        Ok(Some(found)) => Some(MarkerInfo {
            team: manifest::team_id_of(&found).unwrap_or_default(),
            user_id: crate::LOCAL_USER_ID.to_string(),
            session_id: found.session_id,
            name: found.name,
        }),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(
                work_dir = %work_dir.display(),
                code = e.code(),
                error = %e,
                "marker unusable; reporting the space without marker fields"
            );
            None
        }
    }
}
