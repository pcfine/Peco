//! 各厂商的 [`ModelProvider`] 实现，按厂商分目录组织。
//!
//! 跨厂商共享的 SSE/流式基础设施位于 crate 顶层 `streaming` 模块，
//! 新增厂商时在此处添加对应子模块即可。

mod chat_common;
mod responses_common;

pub mod anthropic;
pub mod deepseek;
pub mod openai;
pub mod qwen;

pub use anthropic::{
    ANTHROPIC_API_BASE_URL, ANTHROPIC_PROFILE, AnthropicMessagesAdapter, AnthropicProfile,
    AuthStyle, CLAUDE_HAIKU_4_5, CLAUDE_OPUS_4_5, CLAUDE_SONNET_4_5, EndpointStyle,
};
pub use deepseek::{
    DeepSeek, DeepSeekAnthropicAdapter, DeepSeekChatCompletionsAdapter, DeepSeekResponsesAdapter,
};
pub use openai::{
    OPENAI_GPT5_1, OPENAI_GPT5_2, OPENAI_GPT5_MINI, OpenAI, OpenAiChatCompletionsAdapter,
    OpenAiResponsesAdapter,
};
pub use qwen::{
    QWEN_FLASH, QWEN_MAX, QWEN_PLUS, Qwen, QwenChatCompletionsAdapter, QwenResponsesAdapter,
};
