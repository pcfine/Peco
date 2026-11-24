//! Anthropic messages 协议实现（官方 / 百炼 / DeepSeek 兼容端共用）。
//!
//! [`AnthropicMessagesAdapter`] 承载完整协议逻辑，差异项由
//! [`AnthropicProfile`] 描述；DeepSeek 那一份是它的薄封装
//! （`providers::deepseek::DeepSeekAnthropicAdapter`）。

mod messages;
mod profile;

pub use messages::AnthropicMessagesAdapter;
#[cfg(test)]
pub(crate) use messages::build_request_body;
pub use profile::{AnthropicProfile, AuthStyle, EndpointStyle};

/// Anthropic 官方 API 基址（`base_url` 留空时的默认值）。
pub const ANTHROPIC_API_BASE_URL: &str = "https://api.anthropic.com";
/// 旗舰档模型名。
pub const CLAUDE_OPUS_4_5: &str = "claude-opus-4-5";
/// 均衡档模型名（新建条目的默认模型）。
pub const CLAUDE_SONNET_4_5: &str = "claude-sonnet-4-5";
/// 轻量档模型名。
pub const CLAUDE_HAIKU_4_5: &str = "claude-haiku-4-5";

/// 未显式配置 `max_tokens` 时注入的默认值。
///
/// Anthropic 协议要求 `max_tokens` 必填（百炼省略即 400 `InvalidParameter`），
/// 与 DeepSeek 兼容端的「省略可用」相反，因此默认值只能按 profile 声明。
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 4096;

/// Anthropic 官方（及百炼等标准形态网关）的差异描述。
pub const ANTHROPIC_PROFILE: AnthropicProfile = AnthropicProfile {
    provider_name: "anthropic",
    default_base_url: ANTHROPIC_API_BASE_URL,
    endpoint: EndpointStyle::Standard,
    auth: AuthStyle::XApiKey,
    default_max_output_tokens: Some(DEFAULT_MAX_OUTPUT_TOKENS),
    api_key_env: "ANTHROPIC_API_KEY",
};
