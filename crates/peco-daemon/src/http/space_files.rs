//! `/api/spaces/{ws_id}/files` —— 空间工作目录的只读浏览。
//!
//! 只读是这一层的边界：预览要能回答「这个目录里有什么」，写入一律回到磁盘上
//! 的编辑器。因此这里没有 PUT / DELETE，也没有任何 mkdir。
//!
//! 路径校验只有一个判据：**规范化后是否仍落在 `work_dir` 内**。绝对路径、
//! `..` 越界、指向外部的符号链接都在这一条上收敛，不给每类各写一份判断。
//!
//! `files/content` 是二进制（图片 / 视频 / 音频）的取流端点：走 `ServeFile`
//! 而不是整块读入 —— 视频拖进度条依赖 `Range`，`<video>` 默认就发
//! `Range: bytes=0-`，自己实现容易漏掉 206 与 `Content-Range`。内联类型过
//! [`crate::media`] 白名单（svg / html 降级 octet-stream，防同源存储型 XSS）。
//! canonicalize 之后换符号链接可绕过（TOCTOU）：单用户同 OS 用户，与产物
//! 端点同一声明，这一层不是沙箱。

use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::HeaderValue;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::error::DaemonError;
use crate::media;
use crate::state::AppState;

/// 默认一次读这么多正文；够看一个源文件，又不至于把一张图片读进内存。
const DEFAULT_MAX_BYTES: u64 = 262_144;
/// 上限：再大就该走下载，不该走预览。
const MAX_MAX_BYTES: u64 = 1_048_576;
/// 单层条目上限；超出部分靠 `truncated` 告诉前端「还有」，不在一次响应里全给。
const MAX_ENTRIES: usize = 1000;

#[derive(Debug, Default, Deserialize)]
pub struct BrowseQuery {
    pub path: Option<String>,
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct EntryView {
    pub name: String,
    /// `dir` 或 `file`。符号链接按其目标分类，浏览者看到的就是它指向的东西。
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DirListing {
    /// 被列出目录的相对路径（根目录为空串）。
    pub path: String,
    pub entries: Vec<EntryView>,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct FileView {
    pub path: String,
    pub kind: &'static str,
    pub size_bytes: u64,
    /// 二进制时缺省 —— 前端据 `binary` 决定渲染分支（媒体内联 / 原文文案）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub truncated: bool,
    pub binary: bool,
    /// 走 `files/content` 内联返回时的 Content-Type（白名单收窄后）。
    /// browse 与 content 共用 [`media::inline_mime_for`]，前端据它选
    /// `<img>`/`<video>`/`<audio>`，与服务端实际下发的类型不会漂移。
    pub mime: String,
    pub modified_at: Option<String>,
}

/// 两种响应共用一个返回类型：`path` 指向目录就列条目，指向文件就回正文。
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum FilesResponse {
    Listing(DirListing),
    File(FileView),
}

pub async fn browse(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<FilesResponse>, DaemonError> {
    // 浏览磁盘要有活着的实例：与其它空间作用域接口同一个门槛，避免关闭后
    // 还能读到别人正在写的目录。
    state.spaces.handle(&ws_id).await?;
    let work_dir = state.spaces.work_dir(&ws_id).await?;
    let rel = query.path.unwrap_or_default();
    let target = resolve_within(&work_dir, &rel)?;

    let meta = std::fs::metadata(&target).map_err(|e| DaemonError::InvalidPath {
        path: rel.clone(),
        reason: e.to_string(),
    })?;

    if meta.is_dir() {
        Ok(Json(FilesResponse::Listing(list_dir(&target, &rel)?)))
    } else {
        let max_bytes = query
            .max_bytes
            .unwrap_or(DEFAULT_MAX_BYTES)
            .clamp(1, MAX_MAX_BYTES);
        // 非普通文件（FIFO / 设备）由 read_file 里的 ensure_regular 拒绝。
        Ok(Json(FilesResponse::File(read_file(
            &target, &rel, &meta, max_bytes,
        )?)))
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ContentQuery {
    pub path: Option<String>,
    /// `1` / `true` 触发 attachment。serde 的 `bool` 不认 `"1"`，按字符串收。
    pub download: Option<String>,
}

/// 二进制取流：图片 / 视频 / 音频的 `<img>`/`<video>`/`<audio>` src 落点。
pub async fn content(
    State(state): State<AppState>,
    UrlPath(ws_id): UrlPath<String>,
    Query(query): Query<ContentQuery>,
    req: Request,
) -> Result<Response, DaemonError> {
    state.spaces.handle(&ws_id).await?;
    let work_dir = state.spaces.work_dir(&ws_id).await?;
    let rel = query.path.unwrap_or_default();
    let target = resolve_within(&work_dir, &rel)?;

    let meta = std::fs::metadata(&target).map_err(|e| DaemonError::InvalidPath {
        path: rel.clone(),
        reason: e.to_string(),
    })?;
    ensure_regular(&meta, &rel)?;

    let attachment = matches!(query.download.as_deref(), Some("1" | "true"));
    serve_media(&target, attachment, req).await
}

/// 只放行普通文件：FIFO / 设备文件被 `File::open` 挂住的是 runtime 线程。
fn ensure_regular(meta: &std::fs::Metadata, rel: &str) -> Result<(), DaemonError> {
    if meta.is_file() {
        Ok(())
    } else {
        Err(DaemonError::InvalidPath {
            path: rel.to_string(),
            reason: "not a regular file".to_string(),
        })
    }
}

/// 把一个已校验过的普通文件回给客户端。
///
/// 不碰 state：Range / 头部语义全在这里，也是后端测试的落点。
async fn serve_media(
    target: &Path,
    attachment: bool,
    req: Request,
) -> Result<Response, DaemonError> {
    let internal = |e: String| DaemonError::Internal {
        message: format!("file serve failed: {e}"),
    };

    let res = ServeFile::new(target)
        .oneshot(req)
        .await
        .map_err(|e| internal(e.to_string()))?;
    let mut res = res.map(Body::new);
    let headers = res.headers_mut();

    // attachment 保留真实猜测类型（浏览器不渲染，只需落盘）；内联过白名单 ——
    // `.html` 内联返回就是同源存储型 XSS。
    let mime = if attachment {
        mime_guess::from_path(target)
            .first_raw()
            .unwrap_or("application/octet-stream")
    } else {
        media::inline_mime_for(target)
    };
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_str(mime).map_err(|e| internal(e.to_string()))?,
    );
    // 即便 MIME 被降级为 octet-stream，也禁止浏览器自作主张嗅探。
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // 鉴权资源：共享缓存不得按启发式缓存存储。
    headers.insert("cache-control", HeaderValue::from_static("private"));

    let filename = target
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let disposition = format!(
        "{}; filename*=UTF-8''{}",
        if attachment { "attachment" } else { "inline" },
        media::rfc5987_encode(&filename),
    );
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).map_err(|e| internal(e.to_string()))?,
    );

    Ok(res.into_response())
}

/// 目录条目：目录在前，同类按名称升序。
///
/// 排序在这里做而不是交给前端：分页截断（1000 项）之前必须已经有序，
/// 否则被截掉的可能是排在后面却更该出现的目录。
fn list_dir(dir: &Path, rel: &str) -> Result<DirListing, DaemonError> {
    let read = std::fs::read_dir(dir).map_err(|e| DaemonError::InvalidPath {
        path: rel.to_string(),
        reason: e.to_string(),
    })?;
    let mut entries: Vec<EntryView> = Vec::new();
    for entry in read {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                // 单个条目读失败不该让整层列不出来（权限位会在遍历时才炸）。
                tracing::warn!(dir = %dir.display(), error = %e, "cannot stat a directory entry");
                continue;
            }
        };
        // `metadata` 跟随符号链接：链接指向目录就按目录处理，与浏览者的直觉一致。
        let meta = match std::fs::metadata(entry.path()) {
            Ok(meta) => meta,
            Err(e) => {
                tracing::warn!(path = %entry.path().display(), error = %e, "cannot stat a directory entry");
                continue;
            }
        };
        let is_dir = meta.is_dir();
        entries.push(EntryView {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind: if is_dir { "dir" } else { "file" },
            size_bytes: if is_dir { None } else { Some(meta.len()) },
            modified_at: if is_dir { None } else { mtime_utc(&meta) },
        });
    }
    entries.sort_by(|a, b| {
        (a.kind != "dir")
            .cmp(&(b.kind != "dir"))
            .then_with(|| a.name.cmp(&b.name))
    });
    let truncated = entries.len() > MAX_ENTRIES;
    entries.truncate(MAX_ENTRIES);
    Ok(DirListing {
        path: rel.to_string(),
        entries,
        truncated,
    })
}

fn read_file(
    target: &Path,
    rel: &str,
    meta: &std::fs::Metadata,
    max_bytes: u64,
) -> Result<FileView, DaemonError> {
    use std::io::Read as _;

    ensure_regular(meta, rel)?;

    let inline = media::inline_mime_for(target);
    let is_media = inline.starts_with("image/")
        || inline.starts_with("video/")
        || inline.starts_with("audio/");
    let modified_at = mtime_utc(meta);

    // 媒体短路：分类只看扩展名，不读正文 —— 否则每次轮询都会为一个 2GB 视频
    // 白读 1MB。判定来自路径而非内容，`.mp4` 里装纯文本也按媒体处理。
    if is_media {
        return Ok(FileView {
            path: rel.to_string(),
            kind: "file",
            size_bytes: meta.len(),
            text: None,
            truncated: false,
            binary: true,
            mime: inline.to_string(),
            modified_at,
        });
    }

    let io_error = |e: std::io::Error| DaemonError::InvalidPath {
        path: rel.to_string(),
        reason: e.to_string(),
    };
    let mut buf = Vec::new();
    let file = std::fs::File::open(target).map_err(io_error)?;
    // 多读一个字节：只靠 `meta.len()` 判断截断会在文件同时增长时撒谎。
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(io_error)?;
    let truncated = buf.len() as u64 > max_bytes;
    buf.truncate(max_bytes as usize);

    // 含 NUL 或不是合法 UTF-8 就是二进制：两者都用内容判断，不看扩展名，
    // 因为 `data` 目录里的 `.bin` 与无扩展名的可执行文件都真实存在。
    let binary = buf.contains(&0) || std::str::from_utf8(&buf).is_err();
    Ok(FileView {
        path: rel.to_string(),
        kind: "file",
        size_bytes: meta.len(),
        text: if binary {
            None
        } else {
            Some(String::from_utf8_lossy(&buf).into_owned())
        },
        truncated,
        binary,
        mime: inline.to_string(),
        modified_at,
    })
}

/// 把请求里的相对路径解析成 `work_dir` 内的真实路径。
///
/// 唯一判据是规范化后的前缀：`canonicalize` 会同时解掉 `..` 与符号链接，
/// 因此越界只有一种表现 —— 结果不在根之下。
fn resolve_within(work_dir: &Path, rel: &str) -> Result<PathBuf, DaemonError> {
    let invalid = |reason: &str| DaemonError::InvalidPath {
        path: rel.to_string(),
        reason: reason.to_string(),
    };
    if rel.contains('\0') {
        return Err(invalid("path contains a NUL byte"));
    }
    if Path::new(rel).is_absolute() {
        return Err(invalid("path must be relative to the space work dir"));
    }
    let root = work_dir
        .canonicalize()
        .map_err(|e| invalid(&format!("work dir unusable: {e}")))?;
    let target = root.join(rel).canonicalize().map_err(|e| {
        // 不存在的路径同样是「这个空间里没有这个东西」，与越界归一类，
        // 免得给前端多一个需要分支的错误码。
        invalid(&e.to_string())
    })?;
    if !target.starts_with(&root) {
        return Err(invalid("path escapes the space work dir"));
    }
    Ok(target)
}

/// 时间串与库里的 `datetime('now')` 同形（UTC，无时区标记）：前端的
/// `parseServerTimestamp` 只认这一种，多一套格式就多一处会静默变 `Invalid Date`。
fn mtime_utc(meta: &std::fs::Metadata) -> Option<String> {
    meta.modified()
        .ok()
        .map(chrono::DateTime::<chrono::Utc>::from)
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::http::header::{ACCEPT_RANGES, CONTENT_RANGE, LAST_MODIFIED};

    fn temp_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(path, bytes).expect("write");
    }

    fn file_view(path: &Path, rel: &str, max_bytes: u64) -> FileView {
        let meta = std::fs::metadata(path).expect("meta");
        read_file(path, rel, &meta, max_bytes).expect("read_file")
    }

    fn request(headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().uri("/");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).expect("request")
    }

    async fn serve(target: &Path, attachment: bool, headers: &[(&str, &str)]) -> Response {
        serve_media(target, attachment, request(headers))
            .await
            .expect("serve_media")
    }

    async fn body_bytes(res: Response) -> Vec<u8> {
        axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec()
    }

    // ---- resolve_within：content 端点的唯一安全边界 ----

    #[test]
    fn resolve_within_accepts_nested_relative_path() {
        let root = temp_root();
        write(&root.path().join("a/b.txt"), b"x");
        let target = resolve_within(root.path(), "a/b.txt").expect("ok");
        assert!(target.ends_with("a/b.txt"));
    }

    #[test]
    fn resolve_within_rejects_escape_absolute_missing_and_nul() {
        let root = temp_root();
        write(&root.path().join("inside.txt"), b"x");
        let outside = temp_root();
        write(&outside.path().join("secret.txt"), b"x");

        assert!(resolve_within(root.path(), "../outside/secret.txt").is_err());
        assert!(resolve_within(root.path(), "/etc/passwd").is_err());
        assert!(resolve_within(root.path(), "no/such/file").is_err());
        assert!(resolve_within(root.path(), "a\0b").is_err());
        // 符号链接指向根外：canonicalize 解掉链接后前缀不匹配
        let link = root.path().join("leak");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), &link).expect("symlink");
        #[cfg(unix)]
        assert!(resolve_within(root.path(), "leak/secret.txt").is_err());
    }

    // ---- read_file：媒体短路与内容嗅探 ----

    #[test]
    fn media_files_short_circuit_without_reading_content() {
        let root = temp_root();
        // `.mp4` 里装纯文本：判定必须来自扩展名分类而非内容
        let mp4 = root.path().join("clip.mp4");
        write(&mp4, b"definitely not a video");
        let view = file_view(&mp4, "clip.mp4", 1024);
        assert!(view.binary);
        assert!(view.text.is_none());
        assert!(!view.truncated);
        assert_eq!(view.mime, "video/mp4");
        assert!(view.modified_at.is_some());

        let png = root.path().join("photo.png");
        write(&png, b"also not really a png");
        let view = file_view(&png, "photo.png", 1024);
        assert!(view.binary);
        assert_eq!(view.mime, "image/png");
    }

    #[test]
    fn svg_is_not_media_and_mime_is_narrowed() {
        let root = temp_root();
        let svg = root.path().join("logo.svg");
        write(&svg, b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>");
        let view = file_view(&svg, "logo.svg", 1024);
        // 白名单外 → octet-stream → 前端不会当图片渲染
        assert!(!view.binary, "svg 是合法 UTF-8，走文本分支");
        assert_eq!(view.mime, "application/octet-stream");
        assert!(view.text.is_some());
    }

    #[test]
    fn binary_text_and_truncation_follow_content_sniffing() {
        let root = temp_root();
        let zip = root.path().join("data.zip");
        write(&zip, b"PK\x00\x03binary-ish");
        let view = file_view(&zip, "data.zip", 1024);
        assert!(view.binary);
        assert!(view.text.is_none());
        assert_eq!(view.mime, "application/octet-stream");

        let txt = root.path().join("notes.txt");
        write(&txt, b"hello world");
        let view = file_view(&txt, "notes.txt", 5);
        assert!(!view.binary);
        assert_eq!(view.text.as_deref(), Some("hello"));
        assert!(view.truncated);
    }

    #[test]
    fn ensure_regular_rejects_directory_and_fifo() {
        let root = temp_root();
        let dir = root.path().join("sub");
        std::fs::create_dir(&dir).expect("mkdir");
        let meta = std::fs::metadata(&dir).expect("meta");
        assert!(ensure_regular(&meta, "sub").is_err());

        let fifo = root.path().join("pipe");
        let c_path = std::ffi::CString::new(fifo.to_str().expect("utf8")).expect("cstring");
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
        assert_eq!(rc, 0, "mkfifo failed");
        let meta = std::fs::metadata(&fifo).expect("meta");
        assert!(ensure_regular(&meta, "pipe").is_err());
    }

    // ---- serve_media：Range 与头部语义 ----

    #[tokio::test]
    async fn range_request_returns_partial_content() {
        let root = temp_root();
        let clip = root.path().join("clip.mp4");
        write(&clip, b"0123456789");

        let res = serve(&clip, false, &[("range", "bytes=0-3")]).await;
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            res.headers().get(CONTENT_RANGE).expect("content-range"),
            "bytes 0-3/10"
        );
        assert!(res.headers().get(ACCEPT_RANGES).is_some());
        assert_eq!(body_bytes(res).await, b"0123");
    }

    #[tokio::test]
    async fn inline_png_keeps_image_type_and_nosniff() {
        let root = temp_root();
        let png = root.path().join("photo.png");
        write(&png, b"\x89PNG\r\n\x1a\n");

        let res = serve(&png, false, &[]).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(CONTENT_TYPE).expect("content-type"),
            "image/png"
        );
        assert_eq!(
            res.headers().get(X_CONTENT_TYPE_OPTIONS).expect("nosniff"),
            "nosniff"
        );
        let disposition = res
            .headers()
            .get(CONTENT_DISPOSITION)
            .expect("disposition")
            .to_str()
            .expect("ascii");
        assert!(disposition.starts_with("inline; "), "{disposition}");
        assert_eq!(
            res.headers().get("cache-control").expect("cache-control"),
            "private"
        );
    }

    #[tokio::test]
    async fn html_is_narrowed_inline_but_kept_for_attachment() {
        let root = temp_root();
        let page = root.path().join("page.html");
        write(&page, b"<script>alert(1)</script>");

        let inline = serve(&page, false, &[]).await;
        assert_eq!(
            inline.headers().get(CONTENT_TYPE).expect("content-type"),
            "application/octet-stream"
        );

        let download = serve(&page, true, &[]).await;
        assert_eq!(
            download.headers().get(CONTENT_TYPE).expect("content-type"),
            "text/html"
        );
        let disposition = download
            .headers()
            .get(CONTENT_DISPOSITION)
            .expect("disposition")
            .to_str()
            .expect("ascii");
        assert!(disposition.starts_with("attachment; "), "{disposition}");
    }

    #[tokio::test]
    async fn chinese_filename_is_percent_encoded_in_disposition() {
        let root = temp_root();
        let pic = root.path().join("红狐狸.png");
        write(&pic, b"\x89PNG\r\n\x1a\n");

        let res = serve(&pic, false, &[]).await;
        let disposition = res
            .headers()
            .get(CONTENT_DISPOSITION)
            .expect("disposition")
            .to_str()
            .expect("ascii header");
        assert!(
            disposition.contains("UTF-8''%E7%BA%A2%E7%8B%90%E7%8B%B8.png"),
            "{disposition}"
        );
    }

    #[tokio::test]
    async fn if_modified_since_yields_304_still_with_nosniff() {
        let root = temp_root();
        let png = root.path().join("photo.png");
        write(&png, b"\x89PNG\r\n\x1a\n");

        let first = serve(&png, false, &[]).await;
        let last_modified = first
            .headers()
            .get(LAST_MODIFIED)
            .expect("last-modified")
            .clone();

        let revalidate = serve(
            &png,
            false,
            &[("if-modified-since", last_modified.to_str().expect("ascii"))],
        )
        .await;
        assert_eq!(revalidate.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            revalidate
                .headers()
                .get(X_CONTENT_TYPE_OPTIONS)
                .expect("nosniff"),
            "nosniff"
        );
    }
}
