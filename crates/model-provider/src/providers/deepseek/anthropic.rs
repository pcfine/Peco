//! DeepSeek Anthropic 兼容端点适配器。
//!
//! [`DeepSeekAnthropicAdapter`] 是 [`AnthropicMessagesAdapter`] 的薄封装：共享层
//! 差异全部收在 [`DEEPSEEK_ANTHROPIC_PROFILE`] 里，本模块只额外保留 span 名字与
//! `provider` 字段 —— `info_span!` 的名字进 static callsite，只有各厂商模块自己
//! 能给出厂商专属名字，因此 span 由这一层构造后传给共享层。

use async_trait::async_trait;

use crate::logging;
use crate::providers::anthropic::{
    AnthropicMessagesAdapter, AnthropicProfile, AuthStyle, EndpointStyle,
};
use crate::response::{GenerateRequest, GenerateResult};
use crate::{GenerateStream, ModelProvider, ProviderError};

use super::chat::DEEPSEEK_API_BASE_URL;

/// DeepSeek 兼容端形态：带 `/anthropic` 路由段、`Bearer` 鉴权、`max_tokens` 继续省略。
pub const DEEPSEEK_ANTHROPIC_PROFILE: AnthropicProfile = AnthropicProfile {
    provider_name: "deepseek-anthropic",
    default_base_url: DEEPSEEK_API_BASE_URL,
    endpoint: EndpointStyle::DeepSeekCompat,
    auth: AuthStyle::Bearer,
    default_max_output_tokens: None,
    api_key_env: "DEEPSEEK_API_KEY",
};

/// DeepSeek Anthropic 兼容端点客户端，实现 [`ModelProvider`]。
///
/// 端点：`{base}/anthropic/v1/messages`。
pub struct DeepSeekAnthropicAdapter(AnthropicMessagesAdapter);

impl DeepSeekAnthropicAdapter {
    /// 使用给定的 API 密钥创建适配器。
    pub fn new(api_key: impl Into<String>) -> Result<Self, ProviderError> {
        Ok(Self(AnthropicMessagesAdapter::new_with_profile(
            &DEEPSEEK_ANTHROPIC_PROFILE,
            api_key,
        )?))
    }

    /// 通过读取 `DEEPSEEK_API_KEY` 环境变量创建。
    pub fn from_env() -> Result<Self, ProviderError> {
        let api_key = std::env::var(DEEPSEEK_ANTHROPIC_PROFILE.api_key_env)
            .map_err(|_| ProviderError::Request("DEEPSEEK_API_KEY 环境变量未设置".to_string()))?;
        Self::new(api_key)
    }

    /// 设置自定义基础 URL。
    pub fn with_base_url(self, base_url: impl Into<String>) -> Self {
        Self(self.0.with_base_url(base_url))
    }

    /// 开启严格特性校验：不支持的输入（如图片部件）直接报错而非宽松降级。
    pub fn strict_feature_validation(self, strict: bool) -> Self {
        Self(self.0.strict_feature_validation(strict))
    }

    /// 归一化后的端点（wire 级断言用）。
    #[cfg(test)]
    pub(crate) fn resolved_endpoint_for_test(&self) -> String {
        self.0.resolved_endpoint()
    }
}

#[async_trait]
impl ModelProvider for DeepSeekAnthropicAdapter {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn supports_server_web_search(&self) -> bool {
        self.0.supports_server_web_search()
    }

    fn supports_image_input(&self) -> bool {
        self.0.supports_image_input()
    }

    async fn generate_full(
        &self,
        request: &GenerateRequest,
    ) -> Result<GenerateResult, ProviderError> {
        let request_id = logging::next_request_id();
        let span = tracing::info_span!(
            "deepseek_anthropic_generate_full",
            provider = "deepseek-anthropic",
            endpoint = %self.0.resolved_endpoint(),
            model = %request.model,
            request_id = %request_id,
        );
        self.0
            .generate_full_with_span(request, request_id, span)
            .await
    }

    async fn generate_stream(
        &self,
        request: &GenerateRequest,
    ) -> Result<GenerateStream, ProviderError> {
        let request_id = logging::next_request_id();
        let span = tracing::info_span!(
            "deepseek_anthropic_stream",
            provider = "deepseek-anthropic",
            endpoint = %self.0.resolved_endpoint(),
            model = %request.model,
            request_id = %request_id,
        );
        self.0
            .generate_stream_with_span(request, request_id, span)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::test_support::{capture_logs, spawn_once_401};
    use crate::providers::anthropic::build_request_body;
    use crate::response::{Content, ContentPart, InputItem, Role};
    use std::sync::Arc;
    use tracing_subscriber::layer::SubscriberExt;

    /// 一请求三态：裸 base / 带 `/v1` / 带尾斜杠 + 空 base 走 profile 默认值。
    #[test]
    fn deepseek_endpoint_table() {
        const ENDPOINT: &str = "https://api.deepseek.com/anthropic/v1/messages";
        let cases: [&str; 6] = [
            // step 0：空 / 全空白 → profile 默认地址（不是相对 URL）
            "",
            "   ",
            "https://api.deepseek.com",
            "https://api.deepseek.com/",
            "https://api.deepseek.com/v1",
            "https://api.deepseek.com/v1/",
        ];
        for base_url in cases {
            let client = DeepSeekAnthropicAdapter::new("sk-test")
                .unwrap()
                .with_base_url(base_url);
            assert_eq!(
                client.resolved_endpoint_for_test(),
                ENDPOINT,
                "base_url={base_url:?}"
            );
        }

        // 未调用 `with_base_url` 时取自 profile 默认值
        let client = DeepSeekAnthropicAdapter::new("sk-test").unwrap();
        assert_eq!(client.resolved_endpoint_for_test(), ENDPOINT);

        // 兼容端不做「完整端点」短路：地址会被再拼一段（历史语义，不做优化）
        let client = DeepSeekAnthropicAdapter::new("sk-test")
            .unwrap()
            .with_base_url(ENDPOINT);
        assert_eq!(
            client.resolved_endpoint_for_test(),
            format!("{ENDPOINT}/anthropic/v1/messages")
        );
    }

    #[test]
    fn name_reports_deepseek_anthropic() {
        let client = DeepSeekAnthropicAdapter::new("sk-test").unwrap();
        assert_eq!(client.name(), "deepseek-anthropic");
    }

    fn make_request() -> crate::response::GenerateRequest {
        crate::response::GenerateRequest {
            model: "deepseek-flash".to_string(),
            instructions: None,
            input: Arc::from([Arc::new(InputItem::Message {
                role: Role::User,
                content: Content::Text("你好".to_string()),
            })]),
            tools: vec![],
            tool_choice: None,
            temperature: None,
            top_p: None,
            max_output_tokens: None,
            reasoning: None,
            text: None,
            additional_params: None,
        }
    }

    fn golden_body() -> Vec<u8> {
        build_request_body(&make_request(), false, false, &DEEPSEEK_ANTHROPIC_PROFILE).unwrap()
    }

    /// 线上报文逐字节锁：URL、`Authorization: Bearer`（且无 `x-api-key`）、
    /// `anthropic-version`、body（含省略 `max_tokens`）。
    #[test]
    fn deepseek_nonstream_request_bytes() {
        const GOLDEN: &str =
            r#"{"messages":[{"content":"你好","role":"user"}],"model":"deepseek-flash"}"#;

        let client = DeepSeekAnthropicAdapter::new("sk-x")
            .unwrap()
            .with_base_url("https://api.deepseek.com");
        let endpoint = client.resolved_endpoint_for_test();
        let body = golden_body();
        assert_eq!(std::str::from_utf8(&body).unwrap(), GOLDEN);

        let request = client
            .0
            .build_http_request(&endpoint, body.clone())
            .unwrap();
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(request.url().as_str(), endpoint);
        assert_eq!(
            request.url().as_str(),
            "https://api.deepseek.com/anthropic/v1/messages"
        );

        let headers = request.headers();
        assert_eq!(
            headers.get("authorization").unwrap().to_str().unwrap(),
            "Bearer sk-x"
        );
        assert!(headers.get("x-api-key").is_none(), "不得同时发 x-api-key");
        assert_eq!(
            headers.get("anthropic-version").unwrap().to_str().unwrap(),
            "2023-06-01"
        );
        assert_eq!(
            headers.get("content-type").unwrap().to_str().unwrap(),
            "application/json"
        );
        assert_eq!(
            request.body().and_then(|b| b.as_bytes()),
            Some(body.as_slice())
        );
    }

    /// DeepSeek profile 缺省 `max_tokens`：显式没配就整键省略。
    #[test]
    fn deepseek_omits_max_tokens() {
        let request = make_request();
        assert!(request.max_output_tokens.is_none());
        let body = build_request_body(&request, false, false, &DEEPSEEK_ANTHROPIC_PROFILE).unwrap();
        assert!(
            !std::str::from_utf8(&body).unwrap().contains("max_tokens"),
            "body 不得含 max_tokens：{}",
            String::from_utf8_lossy(&body)
        );
    }

    /// 共享层的文案随 profile 变色：DeepSeek 侧必须自称 `deepseek-anthropic`。
    #[test]
    fn tool_image_strip_warn_names_deepseek_anthropic() {
        let (captured, _guard) = capture_logs("model_provider=warn");

        let mut request = make_request();
        request.input = Arc::from([
            Arc::new(InputItem::FunctionCall {
                call_id: "c1".to_string(),
                name: "f".to_string(),
                arguments: "{}".to_string(),
            }),
            Arc::new(InputItem::FunctionCallOutput {
                call_id: "c1".to_string(),
                output: Content::Parts(vec![
                    ContentPart::Text {
                        text: "截图".to_string(),
                    },
                    ContentPart::Image {
                        url: "data:image/png;base64,BBBB".to_string(),
                        detail: None,
                    },
                ]),
            }),
        ]);

        build_request_body(&request, false, false, &DEEPSEEK_ANTHROPIC_PROFILE).unwrap();

        let logs = captured.contents();
        assert!(
            logs.contains("deepseek-anthropic: tool output images stripped"),
            "剥离告警未取本 profile 的 provider 名：\n{logs}"
        );
    }

    /// 同上，非 2xx 分支。
    #[tokio::test]
    async fn nonstream_error_warn_names_deepseek_anthropic() {
        let (captured, _guard) = capture_logs("model_provider=warn");

        let base_url = spawn_once_401().await;
        let client = DeepSeekAnthropicAdapter::new("sk-test")
            .unwrap()
            .with_base_url(&base_url);

        let err = client
            .generate_full(&make_request())
            .await
            .expect_err("假端点固定返回 401");
        assert!(matches!(err, ProviderError::Api { status: 401, .. }));

        let logs = captured.contents();
        assert!(
            logs.contains("deepseek-anthropic API returned error status"),
            "错误告警未取本 profile 的 provider 名：\n{logs}"
        );
    }

    // ── span 身份 ──
    //
    // 必须用 current-thread（默认 flavor）的 `#[tokio::test]` + thread-local
    // `set_default`：multi_thread 下 span 可能在别的线程创建，抓不到 → 假红。

    /// 一条 span 记录：`(名字, target, [(字段名, 字段 debug 值)])`。
    type CapturedSpan = (String, String, Vec<(String, String)>);

    #[derive(Clone, Default)]
    struct SpanRecorder(Arc<std::sync::Mutex<Vec<CapturedSpan>>>);

    struct RecordLayer(SpanRecorder);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RecordLayer {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Fields(Vec<(String, String)>);
            impl tracing::field::Visit for Fields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0
                        .push((field.name().to_string(), format!("{value:?}")));
                }
            }
            let mut visitor = Fields(Vec::new());
            attrs.record(&mut visitor);
            self.0.0.lock().unwrap().push((
                attrs.metadata().name().to_string(),
                attrs.metadata().target().to_string(),
                visitor.0,
            ));
        }
    }

    fn captured_spans() -> (SpanRecorder, tracing::subscriber::DefaultGuard) {
        let recorder = SpanRecorder::default();
        let subscriber = tracing_subscriber::registry().with(RecordLayer(recorder.clone()));
        let guard = tracing::subscriber::set_default(subscriber);
        (recorder, guard)
    }

    /// span 名字与 `provider` 字段是日志检索口径，抽取后必须逐字不变；
    /// target 已按设计让步到共享模块的 module_path，这里显式断言新值。
    #[tokio::test]
    async fn deepseek_anthropic_span_identity() {
        let (recorder, _guard) = captured_spans();
        // 端口 9 不可达：只为驱动 span 构造，网络错误不参与断言。
        let client = DeepSeekAnthropicAdapter::new("sk-test")
            .unwrap()
            .with_base_url("http://127.0.0.1:9");
        let _ = client.generate_full(&make_request()).await;
        let _ = client.generate_stream(&make_request()).await;

        let spans = recorder.0.lock().unwrap().clone();
        let names: Vec<&str> = spans.iter().map(|s| s.0.as_str()).collect();
        assert!(
            names.contains(&"deepseek_anthropic_generate_full"),
            "spans={names:?}"
        );
        assert!(
            names.contains(&"deepseek_anthropic_stream"),
            "spans={names:?}"
        );

        for (name, target, fields) in &spans {
            assert!(
                name.starts_with("deepseek_anthropic_"),
                "unexpected span {name}"
            );
            assert_eq!(target, "model_provider::providers::deepseek::anthropic");
            let provider = fields
                .iter()
                .find(|(k, _)| k == "provider")
                .map(|(_, v)| v.as_str());
            assert_eq!(
                provider,
                Some("\"deepseek-anthropic\""),
                "span {name} 字段={fields:?}"
            );
        }
    }
}
