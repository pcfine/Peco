//! Anthropic 协议的厂商差异描述。
//!
//! 端点形态、鉴权头、`max_tokens` 缺省值这三件事在厂商之间不一致，
//! 其余报文（消息分组、工具声明、SSE 解析）完全共用。

/// Anthropic messages 协议在某个厂商侧的差异项。
pub struct AnthropicProfile {
    /// provider 标识：进 `name()` 与 span 的 `provider` 字段。
    pub provider_name: &'static str,
    /// 未配置 `base_url` 时使用的根地址。
    pub default_base_url: &'static str,
    pub endpoint: EndpointStyle,
    pub auth: AuthStyle,
    /// `None` = 省略 `max_tokens`（DeepSeek 侧靠省略工作）。
    pub default_max_output_tokens: Option<u32>,
    /// [`crate::providers::anthropic::AnthropicMessagesAdapter::from_env`] 读取的变量名。
    pub api_key_env: &'static str,
}

/// 端点形态。
pub enum EndpointStyle {
    /// 官方与百炼：`{root}/v1/messages`；输入已是完整端点则原样。
    Standard,
    /// DeepSeek 兼容端：`{root}/anthropic/v1/messages`（不做完整端点短路）。
    DeepSeekCompat,
}

/// 鉴权头形态。
pub enum AuthStyle {
    /// `x-api-key: {key}`，不发 `Authorization`。
    XApiKey,
    /// `Authorization: Bearer {key}`。
    Bearer,
}
