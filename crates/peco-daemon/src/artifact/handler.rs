//! 产物内容 / 下载端点。
//!
//! 走 `ServeFile` 而不是整块读入：视频拖进度条依赖 `Range`，前端 `<video>`
//! 默认就会发 `Range: bytes=0-`，自己实现容易漏掉 206 与 `Content-Range`。

use std::path::PathBuf;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::HeaderValue;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::LOCAL_USER_ID;
use crate::api_error::ApiError;
use crate::auth::LocalUser;
use crate::db::artifacts as db_artifacts;
use crate::db::artifacts::ArtifactRow;
use crate::db::conversations;
use crate::media::{inline_mime, rfc5987_encode};
use crate::state::AppState;

/// 内联返回。
pub async fn content(
    State(state): State<AppState>,
    LocalUser { ws_id }: LocalUser,
    Path(id): Path<String>,
    req: Request,
) -> Result<Response, ApiError> {
    let (row, path) = lookup(&state, &ws_id, &id).await?;
    serve(&path, &row, req, false).await
}

/// 下载返回（`Content-Disposition: attachment`，强制落盘不渲染）。
pub async fn download(
    State(state): State<AppState>,
    LocalUser { ws_id }: LocalUser,
    Path(id): Path<String>,
    req: Request,
) -> Result<Response, ApiError> {
    let (row, path) = lookup(&state, &ws_id, &id).await?;
    serve(&path, &row, req, true).await
}

/// 归属校验 + 路径定位。
///
/// 产物行的 `user_id` 恒为单用户身份，空间边界只体现在会话上：鉴权因此查
/// 产物所属会话的 `workspace_id`，别的空间的产物一律 404（不泄露存在性）。
async fn lookup(
    state: &AppState,
    ws_id: &str,
    id: &str,
) -> Result<(ArtifactRow, PathBuf), ApiError> {
    let not_found = || ApiError::NotFound(format!("artifact '{id}' not found"));
    let row = db_artifacts::find_by_id_and_user(&state.pool, id, LOCAL_USER_ID)
        .await?
        .ok_or_else(not_found)?;

    conversations::find_by_id_and_workspace(&state.pool, &row.conversation_id, ws_id)
        .await?
        .ok_or_else(not_found)?;

    let ws = state.spaces.workspace(ws_id).await?;
    let path = super::artifact_path(&ws, &row.rel_path);

    if !path.is_file() {
        // 文件被清理但登记还在 —— 与列表端点的 `available: false` 对齐。
        return Err(ApiError::NotFound(format!(
            "artifact '{id}' file is no longer available"
        )));
    }
    Ok((row, path))
}

async fn serve(
    path: &PathBuf,
    row: &ArtifactRow,
    req: Request,
    attachment: bool,
) -> Result<Response, ApiError> {
    let res = ServeFile::new(path)
        .oneshot(req)
        .await
        .map_err(|e| ApiError::Internal(format!("artifact serve failed: {e}")))?;

    let mut res = res.map(Body::new);
    let headers = res.headers_mut();

    // DB 里的 MIME 优先于按扩展名嗅探（声明可覆盖）；内联时再按白名单收窄。
    // 下载走 attachment，浏览器不渲染，保留真实类型即可。
    let mime = if attachment {
        row.mime.as_str()
    } else {
        inline_mime(&row.mime)
    };
    if let Ok(value) = HeaderValue::from_str(mime) {
        headers.insert(CONTENT_TYPE, value);
    }
    // 即便 MIME 被降级为 octet-stream，也禁止浏览器自作主张嗅探。
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    let disposition = if attachment {
        format!(
            "attachment; filename*=UTF-8''{}",
            rfc5987_encode(&row.title)
        )
    } else {
        format!("inline; filename*=UTF-8''{}", rfc5987_encode(&row.title))
    };
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(CONTENT_DISPOSITION, value);
    }

    Ok(res.into_response())
}
