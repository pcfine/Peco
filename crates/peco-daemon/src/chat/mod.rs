//! Agent 作用域对话管理 + SSE 流式聊天。
//!
//! 会话按空间隔离：`{agentId}` 只定位 Agent，历史归属由请求的空间选择器决定
//! （[`LocalUser`](crate::auth::LocalUser)）。单用户 daemon 没有 `/api/conversations`
//! 那层多用户兼容路由 —— 它的取参方式（按 `user_id` 查会话）在单用户语义下没有
//! 对应物，留着只会造出「同一会话在哪个空间」说不清的第二条路径。

pub(crate) mod active;
pub(crate) mod conversation;
pub(crate) mod dispatch_machine;
pub(crate) mod feed;
pub(crate) mod handler;
pub(crate) mod images;
pub(crate) mod interrupt;
pub(crate) mod run;
pub(crate) mod sse;

pub use active::ChatActiveRuns;
pub use dispatch_machine::AdmissionTable;
pub use run::RunLimits;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, patch, post};

use crate::state::AppState;

/// 对话管理路由；每个 handler 都要求 `LocalUser`，空间选择器因此是强制项。
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/{agent_id}/conversations",
            get(handler::list_conversations).post(handler::create_conversation),
        )
        .route(
            "/{agent_id}/conversations/{id}",
            patch(handler::update_conversation).delete(handler::delete_conversation),
        )
        .route(
            "/{agent_id}/conversations/{id}/messages",
            get(handler::get_messages),
        )
        .route(
            "/{agent_id}/conversations/{id}/session",
            get(handler::get_session_snapshot),
        )
        .route(
            "/{agent_id}/conversations/{id}/images",
            // layer 加在 MethodRouter 上，只作用于本路由（Router 级 layer 会
            // 波及之前已注册的所有路由）
            post(images::upload_conversation_image)
                .layer(DefaultBodyLimit::max(images::MAX_UPLOAD_BODY_BYTES)),
        )
        .route(
            "/{agent_id}/conversations/{id}/artifacts",
            get(crate::artifact::list),
        )
        .route(
            "/{agent_id}/conversations/{id}/stream",
            get(handler::stream_chat),
        )
        // 只订阅在途轮（不新开一轮）：204 = 没有在途轮，历史即权威。
        .route(
            "/{agent_id}/conversations/{id}/stream/live",
            get(handler::subscribe_chat),
        )
        .route(
            "/{agent_id}/conversations/{id}/cancel",
            post(handler::cancel_chat),
        )
        .route(
            "/{agent_id}/conversations/{id}/steer",
            post(handler::steer_chat),
        )
        .route(
            "/{agent_id}/conversations/{id}/pause",
            post(handler::pause_chat),
        )
        .route(
            "/{agent_id}/conversations/{id}/resume",
            post(handler::resume_chat),
        )
        .route(
            "/{agent_id}/conversations/{id}/export",
            get(handler::export_conversation),
        )
}
