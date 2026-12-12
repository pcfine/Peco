//! 媒体内联返回的类型白名单与 Content-Disposition 编码。
//!
//! 两处消费：产物端点（`artifact::handler`，mime 来自 DB 声明）与空间文件
//! content 端点（`http::space_files`，mime 按路径猜测）。收窄必须共用同一份
//! 名单 —— 前端据 browse 下发的 `mime` 决定渲染分支，与服务端实际返回的
//! Content-Type 各说各话就会出现「前端当图片、后端回 octet-stream」。

use std::path::Path;

/// 内联返回的类型白名单。
///
/// skill 脚本可以声明任意 MIME：`text/html` 或 `image/svg+xml` 在同源内联返回
/// 就是存储型 XSS。名单外的类型一律降级为 `application/octet-stream`，
/// 浏览器只会下载不会渲染。文档类（PDF/文本）要预览时再单独放开。
pub(crate) fn inline_mime(mime: &str) -> &'static str {
    // 先截掉参数：`video/mp4; codecs=avc1` 是完全合法的声明，不能因为带参数
    // 就降级成二进制流（那样 <video> 永远播不了）。
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/jpeg" => "image/jpeg",
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        "image/gif" => "image/gif",
        "image/avif" => "image/avif",
        "image/bmp" => "image/bmp",
        "image/heic" => "image/heic",
        "video/mp4" => "video/mp4",
        "video/webm" => "video/webm",
        "video/quicktime" => "video/quicktime",
        "video/x-matroska" => "video/x-matroska",
        "audio/mpeg" => "audio/mpeg",
        "audio/mp4" | "audio/x-m4a" => "audio/mp4",
        "audio/wav" | "audio/x-wav" => "audio/wav",
        "audio/ogg" => "audio/ogg",
        "audio/webm" => "audio/webm",
        _ => "application/octet-stream",
    }
}

/// 按路径猜测 MIME 后过白名单 —— 文件端点的唯一入口。
pub(crate) fn inline_mime_for(path: &Path) -> &'static str {
    let guessed = mime_guess::from_path(path).first_raw().unwrap_or("");
    inline_mime(guessed)
}

/// RFC 5987 `attr-char` 之外一律百分号编码（中文标题走 `filename*=UTF-8''`）。
pub(crate) fn rfc5987_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let c = *byte as char;
        let allowed = c.is_ascii_alphanumeric()
            || matches!(
                c,
                '!' | '#' | '$' | '&' | '+' | '-' | '.' | '^' | '_' | '`' | '|' | '~'
            );
        if allowed {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_mime_rejects_renderable_active_content() {
        // 脚本可声明任意 MIME —— 这两种在同源内联就是存储型 XSS
        assert_eq!(inline_mime("text/html"), "application/octet-stream");
        assert_eq!(inline_mime("image/svg+xml"), "application/octet-stream");
        assert_eq!(
            inline_mime("application/javascript"),
            "application/octet-stream"
        );
        // 媒体保留，大小写与空白不影响
        assert_eq!(inline_mime("Image/JPEG"), "image/jpeg");
        assert_eq!(inline_mime(" video/mp4 "), "video/mp4");
        assert_eq!(inline_mime("audio/mpeg"), "audio/mpeg");
        // 带参数与常见变体不能被误拦
        assert_eq!(inline_mime("video/mp4; codecs=avc1,mp4a"), "video/mp4");
        assert_eq!(inline_mime("audio/webm"), "audio/webm");
        assert_eq!(inline_mime("audio/x-wav"), "audio/wav");
        assert_eq!(inline_mime("image/avif"), "image/avif");
    }

    #[test]
    fn encodes_non_ascii_title() {
        let encoded = rfc5987_encode("红狐狸.jpg");
        assert!(encoded.is_ascii(), "must be ASCII header-safe: {encoded}");
        assert!(encoded.starts_with("%E7%BA%A2"));
        assert!(encoded.ends_with(".jpg"));
    }

    #[test]
    fn keeps_attr_chars_and_encodes_spaces() {
        assert_eq!(rfc5987_encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(rfc5987_encode("a b"), "a%20b");
        // 分号与引号会破坏 header 语义，必须编码
        assert_eq!(rfc5987_encode("a;b"), "a%3Bb");
        assert_eq!(rfc5987_encode("a\"b"), "a%22b");
    }

    #[test]
    fn encode_output_is_header_value_safe() {
        // Content-Disposition 由它拼装：任何控制字符或非 ASCII 都会让
        // HeaderValue::from_str 失败，这里提前把该路径钉死。
        for raw in ["", "a\r\nb", "名字.mp4", "tab\there", "%", "\u{7f}"] {
            let encoded = rfc5987_encode(raw);
            assert!(encoded.is_ascii(), "{raw:?} → {encoded}");
            assert!(
                !encoded.bytes().any(|b| b < 0x20 || b == 0x7f),
                "{raw:?} → {encoded} 含控制字符"
            );
        }
    }

    #[test]
    fn inline_mime_for_guesses_from_path() {
        assert_eq!(inline_mime_for(Path::new("a/b/Photo.JPG")), "image/jpeg");
        assert_eq!(inline_mime_for(Path::new("clip.mp4")), "video/mp4");
        assert_eq!(inline_mime_for(Path::new("clip.MP3")), "audio/mpeg");
        // svg / html 名单外 —— 前端因此不会把它们当媒体渲染
        assert_eq!(
            inline_mime_for(Path::new("logo.svg")),
            "application/octet-stream"
        );
        assert_eq!(
            inline_mime_for(Path::new("page.html")),
            "application/octet-stream"
        );
        assert_eq!(
            inline_mime_for(Path::new("no-extension")),
            "application/octet-stream"
        );
    }
}
