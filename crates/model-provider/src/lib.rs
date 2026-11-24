//! # model-provider
//!
//! 通过 `#[async_trait]` 支持 `dyn ModelProvider` 用法的可替代模型提供商抽象。
//!
//! `ModelProvider` 使用 `async-trait` 将 future 装箱，
//! 使得提供商可以作为 `Box<dyn ModelProvider>` 存储和传递。
//!
//! ## 用法
//!
//! ```ignore
//! use std::sync::Arc;
//!
//! use model_provider::{DeepSeek, GenerateRequest, InputItem, ModelProvider, Role};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let provider = DeepSeek::from_env()?;
//!
//!     let request = GenerateRequest {
//!         model: "deepseek-flash".to_string(),
//!         instructions: Some("你是一个乐于助人的助手。".to_string()),
//!         input: vec![Arc::new(InputItem::Message {
//!             role: Role::User,
//!             content: "你好！".into(),
//!         })]
//!         .into(),
//!         tools: vec![],
//!         tool_choice: None,
//!         temperature: None,
//!         top_p: None,
//!         max_output_tokens: None,
//!         reasoning: None,
//!         text: None,
//!         additional_params: None,
//!     };
//!
//!     let result = provider.generate_full(&request).await?;
//!     println!("{:?}", result.status);
//!     Ok(())
//! }
//! ```

mod error;
mod generate_stream;
mod logging;
pub mod providers;
mod response;
mod streaming;
mod types;

use async_trait::async_trait;

pub use error::{ApiErrorKind, ClassifiedError, ProviderError, classify_api_error};
pub use generate_stream::GenerateStream;
pub use providers::anthropic::{
    ANTHROPIC_API_BASE_URL, ANTHROPIC_PROFILE, AnthropicMessagesAdapter, AnthropicProfile,
    AuthStyle, CLAUDE_HAIKU_4_5, CLAUDE_OPUS_4_5, CLAUDE_SONNET_4_5, EndpointStyle,
};
pub use providers::deepseek::{
    DEEPSEEK_API_BASE_URL, DeepSeek, DeepSeekAnthropicAdapter, DeepSeekChatCompletionsAdapter,
    DeepSeekResponsesAdapter,
};
pub use providers::openai::{
    OPENAI_API_BASE_URL, OPENAI_GPT5_1, OPENAI_GPT5_2, OPENAI_GPT5_MINI, OpenAI,
    OpenAiChatCompletionsAdapter, OpenAiResponsesAdapter,
};
pub use providers::qwen::{
    QWEN_API_BASE_URL, QWEN_FLASH, QWEN_MAX, QWEN_PLUS, Qwen, QwenChatCompletionsAdapter,
    QwenResponsesAdapter,
};
pub use response::{
    BlockAssembler, BlockType, Content, ContentBlock, ContentPart, FinishReason, GenerateRequest,
    GenerateResult, ImageDetail, InputItem, ReasoningConfig, ReasoningEffort, ResponseError,
    ResponseStatus, Role, SERVER_TOOL_WEB_SEARCH, SERVER_WEB_SEARCH_WIRE_NAME, StreamChunk,
    TextConfig, TextFormat, ToolChoice, text_of_blocks,
};
pub use types::{ToolCall, ToolCallFunction, ToolDefinition, Usage};

/// 支持中立生成与流式传输的模型提供商。
///
/// 此 trait 使用 `#[async_trait]`，支持 `dyn ModelProvider` 用法：
///
/// ```ignore
/// let provider: Box<dyn ModelProvider> = Box::new(DeepSeek::from_env()?);
/// let result = provider.generate_full(&request).await?;
/// ```
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// 返回提供商标识（例如 `"deepseek"`、`"openai"`）。
    fn name(&self) -> &str;

    /// 用户消息是否承载图片部件（适配器级能力矩阵）。
    ///
    /// 默认不支持；支持者（openai chat/responses、qwen chat、deepseek anthropic）
    /// 用户消息部件直通进请求体，不支持者映射前剥离（宽松 warn / 严格报错）。
    /// 工具输出图片是另一维度，不在此反映。
    fn supports_image_input(&self) -> bool {
        false
    }

    /// 是否支持服务端 `web_search` 工具（Anthropic 兼容端点）。
    ///
    /// 为 true 时，引擎在请求工具列表里追加以 [`SERVER_TOOL_WEB_SEARCH`] 命名的
    /// 标记 `ToolDefinition`，由适配器翻译成服务端工具声明。
    fn supports_server_web_search(&self) -> bool {
        false
    }

    /// 发送中立非流式生成请求。
    ///
    /// 返回有序 [`ContentBlock`] 列表 + 状态 + 用量。
    async fn generate_full(
        &self,
        request: &GenerateRequest,
    ) -> Result<GenerateResult, ProviderError>;

    /// 发送中立流式生成请求。
    ///
    /// 返回一个 [`GenerateStream`]，产出 [`StreamChunk`]，由 [`BlockAssembler`] 折叠。
    async fn generate_stream(
        &self,
        request: &GenerateRequest,
    ) -> Result<GenerateStream, ProviderError>;
}

#[cfg(test)]
mod tests {
    use tokio as _;
}
