// ============================================================================
// Agent — 从 agent.md 配置文件组装完整的 Agent 实例
// ============================================================================

use std::collections::HashSet;
use std::sync::Arc;

use crate::agent::agent_config::{
    AgentProfile, ModelConfig, ModelConfigBuilder, resolve_api_key, split_frontmatter,
};
use crate::agent::error::AgentError;
use model_provider::{
    AnthropicMessagesAdapter, DeepSeek, DeepSeekAnthropicAdapter, DeepSeekResponsesAdapter,
    GenerateRequest, GenerateResult, GenerateStream, InputItem, ModelProvider, OpenAI,
    OpenAiResponsesAdapter, QwenChatCompletionsAdapter, QwenResponsesAdapter, ReasoningConfig,
    ReasoningEffort, SERVER_TOOL_WEB_SEARCH, SERVER_WEB_SEARCH_WIRE_NAME, ToolChoice,
    ToolDefinition, Usage,
};

use serde::{Deserialize, Serialize};

use crate::config::{McpServerConfig, ProviderEntry, UserConfig};
use crate::mcp::McpManager;
use crate::skills::SkillRegister;
use crate::tools::ToolDependencies;
use crate::tools::ToolExecutor;

/// The response from a completed agent run.
///
/// Carries aggregate usage and turn count. Per-turn text output is delivered
/// via the `outcome` field of [`LooperEvent::TurnComplete`] ([`TurnOutcome`]),
/// and messages are managed by [`Session`].
///
/// [`LooperEvent::TurnComplete`]: crate::agent::agent_looper::LooperEvent::TurnComplete
/// [`TurnOutcome`]: crate::agent::agent_looper::TurnOutcome
/// [`Session`]: crate::session::Session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelResponse {
    /// Aggregated token usage across all model calls.
    pub usage: Usage,
    /// Number of model calls made.
    pub turns: usize,
}

// ── Agent ───────────────────────────────────────────────────────────────────────

// ── MessageFilter ─────────────────────────────────────────────────────────────

/// Agent 层消息过滤器。
///
/// 在上下文构建**之前**对 Session 中的 [`AnnotatedMessage`] 引用列表进行过滤。
/// System prompt 和动态上下文由 [`build_context`](super::context::build_context)
/// 单独注入，不经过此过滤器，因此不会被误修改或误删除。
///
/// 典型用途包括：按 turn 过滤历史消息、脱敏、注入提醒等。
///
/// 与 [`ContextFilter`](super::context::ContextFilter) 的区别：
/// - `ContextFilter` 从 Session 历史中选择*哪些*消息进入上下文（替代 build_context 内部策略）
/// - `MessageFilter` 在 build_context **之前**对消息做预处理（system prompt 不可见）
///
/// 默认为 `None`（不过滤），可通过外部注入 `dyn` trait 对象覆盖。
pub trait MessageFilter: Send + Sync {
    /// 对 AnnotatedMessage 引用列表进行过滤/转换，返回处理后的结果。
    ///
    /// # 图片部件契约
    ///
    /// 消息内容可为纯文本或文本 + 图片部件混排（[`model_provider::Content`]）。
    /// 只处理文本的实现应将含图消息**整体透传**；需要删除或变换图片的过滤器
    /// 自行处理 image 部件。调用方在过滤器输入含图片部件时会发出 `warn!` 日志
    ///（含计数），保证"图片未经本过滤器处理"对排障始终可见 — 脱敏类过滤器
    /// 不允许静默旁路图片。
    fn filter(
        &self,
        messages: &[&crate::session::AnnotatedMessage],
    ) -> Vec<crate::session::AnnotatedMessage>;
}

/// 一个从 `agent.md` 配置文件加载的完整 Agent 实例。
///
/// 包含 LLM provider（已注册工具和 MCP 工具）、Skill 引用等全部组件。
/// 通过 [`Agent::from_file`] 创建。
///
/// # 字段说明
///
/// - `model` — 已注册全部工具的 LLM provider，可直接调用
///   [`ModelProvider::chat`] 等方法
/// - `tool_names` / `mcp_server_names` / `skills` — 用于内省和日志记录
pub struct Agent {
    /// agent.md 文件路径（用于日志和错误信息）。
    md_path: std::path::PathBuf,
    /// 解析后的 YAML frontmatter 配置。
    profile: AgentProfile,
    /// Markdown body（用作 system prompt / preamble）。
    preamble: String,

    /// LLM provider（已注册工具，可直接调用）
    model: Arc<dyn ModelProvider>,

    /// agent.md 中声明的模型配置和 provider 默认值的合并结果
    model_config: ModelConfig,
    /// 注册的内置工具名称（用于内省）
    tool_executor: Arc<dyn ToolExecutor>,

    /// 根据profile.mcp构建的MCP管理器，用于管理MCP连接
    mcp_manager: Arc<McpManager>,

    /// Skill 注册表（从 WorkSpace 注入）。None 表示此 Agent 不使用 Skill。
    skill_registry: Option<Arc<SkillRegister>>,
}

impl Agent {
    /// 从组件直接构造 Agent（供 Web 层程序化创建，替代 [`from_file`](Agent::from_file)）。
    ///
    /// 所有依赖（ModelProvider、ToolExecutor、McpManager）由调用方构建后传入，
    /// Agent 本身不再执行 I/O 或配置解析。
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        md_path: std::path::PathBuf,
        profile: AgentProfile,
        preamble: String,
        model: Arc<dyn ModelProvider>,
        model_config: ModelConfig,
        tool_executor: Arc<dyn ToolExecutor>,
        mcp_manager: Arc<McpManager>,
        skill_registry: Option<Arc<SkillRegister>>,
    ) -> Self {
        let agent = Agent {
            md_path,
            profile,
            preamble,
            model,
            model_config,
            tool_executor,
            mcp_manager,
            skill_registry,
        };
        agent.warn_if_server_web_search_inactive();
        agent
    }

    /// 从 `agent.md` 文件创建 Agent（新签名：显式依赖注入，同步）。
    ///
    /// 接收显式依赖作为参数，内部完成：
    /// 1. 解析 agent.md → profile + preamble
    /// 2. 从 `profile.skills` 推导是否注入 SkillRegister（非空时从 tool_deps 取）
    /// 3. 通过 ToolRegister 构建 tool_executor
    /// 4. 通过 user_config 构建 ModelProvider
    /// 5. 构建 McpManager（MCP 连接延迟到首次使用时建立）
    pub fn from_file(
        path: impl AsRef<std::path::Path>,
        user_config: &UserConfig,
        tool_deps: &ToolDependencies,
    ) -> Result<Self, AgentError> {
        let path = path.as_ref();
        // ── 解析 agent.md ──────────────────────────────────────────────
        let raw = std::fs::read_to_string(path).map_err(|source| AgentError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        tracing::info!("read agent file: {}", path.to_string_lossy());
        let (frontmatter_str, body) =
            split_frontmatter(&raw).map_err(AgentError::InvalidFrontmatter)?;
        let profile: AgentProfile = serde_yaml::from_str(frontmatter_str)?;
        let preamble = crate::config::resolve_env_vars(body);

        // 从 profile.skills 推导是否需要 SkillRegister：非空时从 tool_deps 注入
        let skill_registry = if profile.skills.is_empty() {
            None
        } else {
            Some(tool_deps.skill_provider.skill_registry().clone())
        };

        // 构建最终生效的模型配置：agent.md 覆盖 → 合并 UserConfig
        let model_config = build_model_config_with_user(&profile, user_config);

        tracing::debug!(
            provider = ?model_config.provider_name,
            model = ?model_config.model_name,
            temperature = ?model_config.temperature,
            "Model config resolved"
        );

        // ── 1. 构建 ModelProvider ──────────────────────────────────────────
        let model = build_provider_with_user(&model_config, user_config)?;

        tracing::info!(
            provider = %model.name(),
            agent = %profile.agent.name,
            "Agent assembled successfully"
        );

        // ── 2. 构建 ToolExecutor（通过 ToolRegister，依赖注入）────────────
        // 从 agent profile 覆盖 KB 白名单（按 Agent 隔离）
        let mut tool_deps = tool_deps.clone();
        tool_deps.allowed_kbs = profile.knowledge_bases.clone();
        let tool_executor = crate::tools::ToolRegister::build(&profile.tools, &tool_deps);

        tracing::info!(
            tool_count = tool_executor.definitions().len(),
            tools = ?profile.tools,
            "Built-in tools registered for agent"
        );

        // ── 3. 构建 McpManager（lazy connect）─────────────────────────────
        let mcp_servers: Vec<(String, McpServerConfig)> = profile
            .mcp
            .iter()
            .filter_map(|name| {
                user_config
                    .mcp
                    .get_server(name)
                    .filter(|c| c.enabled)
                    .map(|c| (name.clone(), c.clone()))
            })
            .collect();

        for name in &profile.mcp {
            if user_config.mcp.get_server(name).is_none() {
                tracing::warn!(
                    server = %name,
                    "MCP server declared in agent.md but not found in mcpconfig.json"
                );
            }
        }

        let mcp_manager = Arc::new(McpManager::new_lazy(&mcp_servers, tool_executor.clone()));

        tracing::info!(
            mcp_count = mcp_manager.server_count(),
            mcp_names = ?mcp_manager.server_names(),
            "MCP manager created (connections lazy)"
        );

        let agent = Agent {
            md_path: path.to_path_buf(),
            profile,
            preamble,
            model,
            model_config,
            tool_executor,
            mcp_manager,
            skill_registry,
        };
        agent.warn_if_server_web_search_inactive();
        Ok(agent)
    }

    /// 服务端网页搜索开关开着、但当前适配器不实现它时提示一次。
    ///
    /// 注入点（[`Self::build_generate_request`]）对不满足条件的组合静默跳过，
    /// agent.md 写了 `web_search: true` 却没有搜索行为时，这条日志是唯一线索。
    /// 判定放在构造期而非请求期：一次组装一条，不随每轮模型调用刷屏。
    fn warn_if_server_web_search_inactive(&self) {
        if self.model_config.web_search == Some(true) && !self.model.supports_server_web_search() {
            tracing::warn!(
                agent = %self.profile.agent.name,
                provider = %self.model.name(),
                model = ?self.model_config.model_name,
                "web_search is enabled in agent.md but this provider has no server-side web search; \
                 the switch takes no effect"
            );
        }
    }

    /// 返回内部 [`ModelProvider`] 的引用。
    pub fn provider(&self) -> &Arc<dyn ModelProvider> {
        &self.model
    }

    /// 返回 Agent 的解析配置（从 agent.md 解析）。
    pub fn config(&self) -> &AgentProfile {
        &self.profile
    }

    /// 返回 agent.md 文件路径。
    pub fn path(&self) -> &std::path::Path {
        &self.md_path
    }

    /// 返回合并后的模型配置。
    pub fn model_config(&self) -> &ModelConfig {
        &self.model_config
    }

    /// 返回 MCP 管理器的引用。
    pub fn mcp_manager(&self) -> &Arc<McpManager> {
        &self.mcp_manager
    }

    /// 返回 ToolExecutor 的引用（用于运行时动态添加/移除工具）。
    pub fn tool_executor(&self) -> &Arc<dyn ToolExecutor> {
        &self.tool_executor
    }

    /// 返回此 Agent 单个对话轮次内的最大 ReAct 迭代次数。
    pub fn max_iterations(&self) -> usize {
        self.profile.max_iterations
    }

    /// 综合前缀和 skill 描述，返回完整的 system prompt。
    pub fn system_prompt(&self) -> String {
        let mut prompt = self.preamble.clone();
        if !self.profile.skills.is_empty()
            && let Some(ref skill_registry) = self.skill_registry
        {
            let all_meta = skill_registry.all_meta();

            let mut section = String::from("\n\n## Available Skills\n\n");
            for skill_name in &self.profile.skills {
                match all_meta.iter().find(|m| m.name == *skill_name) {
                    Some(meta) => {
                        section.push_str(&format!("- **{}**: {}\n", meta.name, meta.description));
                    }
                    None => {
                        tracing::warn!(
                            skill = %skill_name,
                            "Skill declared in agent.md but not found in SkillRegister"
                        );
                    }
                }
            }
            prompt.push_str(&section);
        }
        prompt
    }

    // ── 请求发送方法 ───────────────────────────────────────────────────────────

    /// 构造中立 [`GenerateRequest`]。
    ///
    /// `instructions` 承载 system prompt（含动态上下文），`input` 为历史 [`InputItem`]。
    ///
    /// `customize` 在请求构建完成后应用，可修改 [`GenerateRequest`] 的任意字段
    /// （temperature、reasoning 等）—— 需求字段增长时调用方传不同的闭包，
    /// 此处签名不再随字段扩张。不需修改时传 `|_| {}`；输出预算的一次性覆盖
    /// 见 [`override_output_budget`]。
    fn build_generate_request(
        &self,
        input: Vec<Arc<InputItem>>,
        instructions: Option<String>,
        tools: Vec<ToolDefinition>,
        customize: impl FnOnce(&mut GenerateRequest),
    ) -> GenerateRequest {
        let server_web_search =
            self.model_config.web_search == Some(true) && self.model.supports_server_web_search();
        let tools = merge_server_web_search(tools, server_web_search);
        let mut request = GenerateRequest {
            model: self.model_config.model_name.clone().unwrap_or_default(),
            instructions,
            input: input.into(),
            tools,
            tool_choice: Some(ToolChoice::Auto),
            temperature: self.model_config.temperature.map(|t| t as f64),
            top_p: None,
            max_output_tokens: self.model_config.max_tokens,
            reasoning: reasoning_effort_to_config(self.model_config.reasoning_effort.as_deref()),
            text: None,
            additional_params: None,
        };
        customize(&mut request);
        request
    }

    /// 发送非流式生成请求。
    ///
    /// 调用方提供历史 `input`（不含 system prompt）；system prompt 由
    /// `self.system_prompt()` 承载为 `instructions`。
    pub(crate) async fn generate_full(
        &self,
        input: Vec<Arc<InputItem>>,
        customize: impl FnOnce(&mut GenerateRequest),
    ) -> Result<GenerateResult, AgentError> {
        let tools = self.tool_executor.definitions();
        let instructions = Some(self.system_prompt());
        let request = self.build_generate_request(input, instructions, tools, customize);
        Ok(self.model.generate_full(&request).await?)
    }

    /// 发送流式生成请求。
    pub(crate) async fn generate_stream(
        &self,
        input: Vec<Arc<InputItem>>,
        instructions: Option<String>,
        customize: impl FnOnce(&mut GenerateRequest),
    ) -> Result<GenerateStream, AgentError> {
        let tools = self.tool_executor.definitions();
        let request = self.build_generate_request(input, instructions, tools, customize);
        Ok(self.model.generate_stream(&request).await?)
    }

    /// 发送非流式生成请求，使用指定的 tool 定义。
    ///
    /// 由 `SimpleAgentLooper` 在 tool_executor_override 场景下使用，
    /// 允许调用方提供自定义 tool 列表（如包含 `__submit_output__`）。
    pub(crate) async fn generate_with_tools(
        &self,
        input: Vec<Arc<InputItem>>,
        instructions: Option<String>,
        tools: Vec<ToolDefinition>,
        customize: impl FnOnce(&mut GenerateRequest),
    ) -> Result<GenerateResult, AgentError> {
        let request = self.build_generate_request(input, instructions, tools, customize);
        Ok(self.model.generate_full(&request).await?)
    }
}

/// 把服务端 web 搜索标记并入工具列表，并按 [`ToolDefinition::name`] 去重（保留首次出现）。
///
/// 标记启用时先移除同名的客户端 web 搜索工具：服务端搜索接管该名字后，客户端那条
/// 既无法被端点接受（同名工具会被整条拒掉）、也不再是调用方想要的检索路径。
fn merge_server_web_search(
    mut tools: Vec<ToolDefinition>,
    server_marker_enabled: bool,
) -> Vec<ToolDefinition> {
    if server_marker_enabled {
        tools.retain(|tool| {
            if tool.name != SERVER_WEB_SEARCH_WIRE_NAME {
                return true;
            }
            tracing::warn!(
                tool = %tool.name,
                reason = "server_web_search",
                "client tool superseded by server-side web search"
            );
            false
        });
        tools.push(ToolDefinition {
            name: SERVER_TOOL_WEB_SEARCH.to_string(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
        });
    }

    let mut seen = HashSet::new();
    tools.retain(|tool| {
        if seen.insert(tool.name.clone()) {
            return true;
        }
        tracing::warn!(
            tool = %tool.name,
            reason = "duplicate_name",
            "dropping duplicate tool definition"
        );
        false
    });
    tools
}

/// 生成「一次性覆盖输出预算」的请求定制闭包：`Some(b)` 时覆写
/// [`GenerateRequest::max_output_tokens`]，`None` = 不修改（沿用
/// [`ModelConfig::max_tokens`]，其自身为 `None` 时交由 provider 服务端默认）。
///
/// 用于截断重试时抬高输出预算 —— 推理 token 与可见输出共用这一个预算，
/// 预算不足时推理会把可见输出挤没（见 `AgentLooper::resolve_response` 的失败日志字段）。
pub(crate) fn override_output_budget(budget: Option<u32>) -> impl FnOnce(&mut GenerateRequest) {
    move |request| {
        if let Some(b) = budget {
            request.max_output_tokens = Some(b);
        }
    }
}

/// 将 agent.md 的 `reasoning_effort` 字符串（`Option<String>`）映射为中立 [`ReasoningConfig`]。
///
/// 规则对齐旧 chat 适配器的 `thinking` 映射：
/// - `None` → 返回 `None`（适配器按 provider 默认启用 high）；
/// - `"disabled"`/`"none"` → `enabled: false`；
/// - `"low"`/`"medium"`/`"high"`/`"max"` → `enabled: true` + 对应 effort；
/// - 其它（含空串/未知值）→ `enabled: true` + effort `None`（provider 默认）。
fn reasoning_effort_to_config(effort: Option<&str>) -> Option<ReasoningConfig> {
    let effort = effort?;
    let lower = effort.to_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower == "disabled" || lower == "none" {
        return Some(ReasoningConfig {
            enabled: false,
            effort: None,
        });
    }
    let effort = match lower.as_str() {
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "max" => Some(ReasoningEffort::Max),
        _ => None,
    };
    Some(ReasoningConfig {
        enabled: true,
        effort,
    })
}

// ── 辅助函数 ────────────────────────────────────────────────────────────────────

/// 从 AgentProfile 构建 ModelConfig（使用 UserConfig 替代 GlobalHandler）。
pub fn build_model_config_with_user(
    profile: &AgentProfile,
    user_config: &UserConfig,
) -> ModelConfig {
    let mut builder = ModelConfigBuilder::new();

    if let Some(ref llm) = profile.llm {
        if let Some(ref provider) = llm.provider {
            builder = builder.provider_name(provider.clone());
        }
        if let Some(ref model) = llm.model {
            builder = builder.model_name(model.clone());
        }
        if let Some(t) = llm.temperature {
            builder = builder.temperature(t as f32);
        }
        if let Some(m) = llm.max_tokens {
            builder = builder.max_tokens(m);
        }
        if let Some(s) = llm.stream {
            builder = builder.stream(s);
        }
        if let Some(ref e) = llm.reasoning_effort {
            builder = builder.reasoning_effort(e.clone());
        }
        if let Some(w) = llm.web_search {
            builder = builder.web_search(w);
        }
    }

    let model_config = builder.build();

    let provider_name = model_config
        .provider_name
        .as_deref()
        .unwrap_or_else(|| user_config.default_provider_name())
        .to_string();

    let model_config = ModelConfig {
        provider_name: Some(provider_name.clone()),
        ..model_config
    };

    let defaults = user_config
        .provider_entry(Some(&provider_name))
        .and_then(|e| e.default.as_ref());

    model_config.merge_defaults(defaults)
}

/// 提取 provider 条目的 `api` 模式：去除首尾空白，空串视同未配置。
fn api_mode_of(entry: &ProviderEntry) -> Option<&str> {
    entry
        .api
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// 解析 provider（未实例化）的用户消息图片输入能力。
///
/// 与 [`build_provider_with_user`] 的适配器分派同源：openai 两 API 皆支持；
/// qwen 仅 chat completions；deepseek 仅 anthropic 兼容端点
///（responses / chat 保守剥离）；anthropic 类型缺省即 anthropic 协议，手改的
/// 其它档位不冒认能力；未知 provider 名或类型不支持。
/// 仅反映用户消息维度 — 工具输出图片是另一维度，各适配器另有矩阵。
///
/// 注意：本判定落在 provider + API 风格这一层，不含模型能力。文本模态模型
///（如 `deepseek-v4-pro`）走 anthropic 端点时同样返回 true，图片会被服务端
/// 忽略而非报错。部署所用 `deepseek-flash` 为视觉模型。
pub fn supports_image_input_for(user_config: &UserConfig, provider_name: Option<&str>) -> bool {
    let provider_name = provider_name.unwrap_or_else(|| user_config.default_provider_name());
    match user_config.provider_entry(Some(provider_name)) {
        Some(entry) => match entry.provider_type.as_str() {
            "openai" => true,
            "qwen" => api_mode_of(entry).is_some_and(|a| a.eq_ignore_ascii_case("chat")),
            "deepseek" => api_mode_of(entry).is_some_and(|a| a.eq_ignore_ascii_case("anthropic")),
            "anthropic" => api_mode_of(entry).is_none_or(|a| a.eq_ignore_ascii_case("anthropic")),
            _ => false,
        },
        None => false,
    }
}

/// 解析 provider（未实例化）的服务端网页搜索能力。
///
/// 与 [`build_provider_with_user`] 的适配器分派同源：只有 Anthropic 协议那一族
/// （deepseek 的 anthropic 兼容适配器、anthropic 类型）实现了服务端 `web_search`，
/// 其余适配器拿不到这个工具，开关开了也不生效。
pub fn supports_server_web_search_for(
    user_config: &UserConfig,
    provider_name: Option<&str>,
) -> bool {
    let provider_name = provider_name.unwrap_or_else(|| user_config.default_provider_name());
    match user_config.provider_entry(Some(provider_name)) {
        Some(entry) => match entry.provider_type.as_str() {
            "deepseek" => api_mode_of(entry).is_some_and(|a| a.eq_ignore_ascii_case("anthropic")),
            "anthropic" => api_mode_of(entry).is_none_or(|a| a.eq_ignore_ascii_case("anthropic")),
            _ => false,
        },
        None => false,
    }
}

/// 从 ModelConfig 构建 ModelProvider（使用 UserConfig 替代 GlobalHandler）。
pub fn build_provider_with_user(
    model_config: &ModelConfig,
    user_config: &UserConfig,
) -> Result<Arc<dyn ModelProvider>, AgentError> {
    let provider_name = model_config
        .provider_name
        .as_deref()
        .unwrap_or_else(|| user_config.default_provider_name());

    let entry = user_config
        .provider_entry(Some(provider_name))
        .ok_or_else(|| {
            AgentError::Config(format!(
                "provider '{provider_name}' not found in providers.toml"
            ))
        })?;

    let api_key = match &entry.api_key {
        Some(key) => resolve_api_key(key)?,
        None => {
            return Err(AgentError::Config(format!(
                "no api_key configured for provider '{provider_name}'"
            )));
        }
    };

    match entry.provider_type.as_str() {
        "deepseek" => {
            // 按 `api` 字段选择适配器：默认（含 None）→ 原生 /responses，
            // `"anthropic"` → Anthropic 兼容端点（服务端 web_search），
            // `"chat"` → chat completions，`"responses"` → 原生 /responses，
            // 其它值显式报错，避免拼写错误静默落到 responses 难排错。
            let mode = match api_mode_of(entry) {
                Some(api) if api.eq_ignore_ascii_case("anthropic") => "anthropic",
                Some(api) if api.eq_ignore_ascii_case("chat") => "chat",
                Some(api) if api.eq_ignore_ascii_case("responses") => "responses",
                None => "responses",
                Some(other) => {
                    return Err(AgentError::Config(format!(
                        "unsupported api mode '{other}' for provider '{provider_name}'. \
                         Expected 'anthropic', 'chat' or 'responses'"
                    )));
                }
            };

            match mode {
                "anthropic" => {
                    let mut provider = DeepSeekAnthropicAdapter::new(api_key)?;
                    if let Some(ref url) = entry.base_url {
                        provider = provider.with_base_url(url.clone());
                    }
                    Ok(Arc::new(provider))
                }
                "chat" => {
                    let mut provider = DeepSeek::new(api_key)?;
                    if let Some(ref url) = entry.base_url {
                        provider = provider.with_base_url(url.clone());
                    }
                    Ok(Arc::new(provider))
                }
                _ => {
                    let mut provider = DeepSeekResponsesAdapter::new(api_key)?;
                    if let Some(ref url) = entry.base_url {
                        provider = provider.with_base_url(url.clone());
                    }
                    Ok(Arc::new(provider))
                }
            }
        }
        "qwen" => {
            // 按 `api` 字段选择适配器：默认（含 None）→ OpenAI 兼容 /responses，
            // `"chat"` → chat completions（显式选择时保留），其它值显式报错。
            let api_mode = api_mode_of(entry);

            let use_responses = match api_mode {
                Some(api) if api.eq_ignore_ascii_case("chat") => false,
                Some(api) if api.eq_ignore_ascii_case("responses") => true,
                None => true,
                Some(other) => {
                    return Err(AgentError::Config(format!(
                        "unsupported api mode '{other}' for provider '{provider_name}'. \
                         Expected 'chat' or 'responses'"
                    )));
                }
            };

            if use_responses {
                let mut provider = QwenResponsesAdapter::new(api_key)?;
                if let Some(ref url) = entry.base_url {
                    provider = provider.with_base_url(url.clone());
                }
                Ok(Arc::new(provider))
            } else {
                let mut provider = QwenChatCompletionsAdapter::new(api_key)?;
                if let Some(ref url) = entry.base_url {
                    provider = provider.with_base_url(url.clone());
                }
                Ok(Arc::new(provider))
            }
        }
        "openai" => {
            // 按 `api` 字段选择适配器：默认（含 None）与 `"chat"` → chat completions
            // （存量默认不变更，兼容网关也走 chat）；`"responses"` → OpenAI 原生
            // /responses（显式 opt-in）；其它值显式报错。
            let api_mode = api_mode_of(entry);

            match api_mode {
                Some(api) if api.eq_ignore_ascii_case("responses") => {
                    let mut provider = OpenAiResponsesAdapter::new(api_key)?;
                    if let Some(ref url) = entry.base_url {
                        provider = provider.with_base_url(url.clone());
                    }
                    Ok(Arc::new(provider))
                }
                Some(api) if api.eq_ignore_ascii_case("chat") => {
                    let mut provider = OpenAI::new(api_key)?;
                    if let Some(ref url) = entry.base_url {
                        provider = provider.with_base_url(url.clone());
                    }
                    Ok(Arc::new(provider))
                }
                None => {
                    let mut provider = OpenAI::new(api_key)?;
                    if let Some(ref url) = entry.base_url {
                        provider = provider.with_base_url(url.clone());
                    }
                    Ok(Arc::new(provider))
                }
                Some(other) => Err(AgentError::Config(format!(
                    "unsupported api mode '{other}' for provider '{provider_name}'. \
                         Expected 'chat' or 'responses'"
                ))),
            }
        }
        "anthropic" => {
            // 只有一种协议实现：`api` 缺省即 anthropic；写盘期 daemon 已拒绝其它
            // 档位，手改 toml 走到这里显式报错，避免拼写错误静默落到缺失实现。
            match api_mode_of(entry) {
                Some(api) if !api.eq_ignore_ascii_case("anthropic") => {
                    return Err(AgentError::Config(format!(
                        "unsupported api mode '{api}' for provider '{provider_name}'. \
                         Expected 'anthropic'"
                    )));
                }
                _ => {}
            }
            let mut provider = AnthropicMessagesAdapter::new(api_key)?;
            if let Some(ref url) = entry.base_url {
                provider = provider.with_base_url(url.clone());
            }
            Ok(Arc::new(provider))
        }
        other => Err(AgentError::Config(format!(
            "unsupported provider type: '{other}'. Currently supported: deepseek, qwen, openai, \
             anthropic"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{McpConfig, ProviderEntry, ProvidersConfig};
    use crate::session::{AnnotatedMessage, MessageId, MessageSource};
    use model_provider::{
        Content, ContentPart, FinishReason, InputItem, ProviderError, ResponseStatus, Role,
    };
    use std::collections::HashMap;

    /// 只处理文本的过滤器：纯文本消息被替换为占位符（模拟脱敏逻辑），
    /// 含图消息整体透传 — 只懂文本的实现不允许拆散部件数组。
    struct TextOnlyFilter;

    impl MessageFilter for TextOnlyFilter {
        fn filter(
            &self,
            messages: &[&crate::session::AnnotatedMessage],
        ) -> Vec<crate::session::AnnotatedMessage> {
            messages
                .iter()
                .map(|am| {
                    let replaced = match am.message.as_ref() {
                        InputItem::Message { role, content } if content.is_plain_text() => {
                            InputItem::Message {
                                role: *role,
                                content: Content::Text(format!(
                                    "[filtered] {}",
                                    content.text_view()
                                )),
                            }
                        }
                        other => other.clone(),
                    };
                    AnnotatedMessage::new(am.id, am.turn_index, replaced, am.source.clone())
                })
                .collect()
        }
    }

    /// MessageFilter 图片部件契约：只处理文本的过滤器把含图消息整体透传，
    /// 图片部件不被静默旁路（旁路本身由调用方的 warn! 日志保证可见）。
    #[test]
    fn test_message_filter_text_only_passes_parts_through_intact() {
        let parts = Content::Parts(vec![
            ContentPart::Text {
                text: "机密文件截图".to_string(),
            },
            ContentPart::Image {
                url: "https://example.com/secret.png".to_string(),
                detail: None,
            },
        ]);
        let annotated = AnnotatedMessage::new(
            MessageId(0),
            0,
            InputItem::Message {
                role: Role::User,
                content: parts.clone(),
            },
            MessageSource::UserInput,
        );
        let plain = AnnotatedMessage::new(
            MessageId(1),
            0,
            InputItem::Message {
                role: Role::User,
                content: Content::Text("纯文本消息".to_string()),
            },
            MessageSource::UserInput,
        );
        let refs = vec![&annotated, &plain];

        let out = TextOnlyFilter.filter(&refs);
        assert_eq!(out.len(), 2);
        // 含图消息原样通过
        match out[0].message.as_ref() {
            InputItem::Message { content, .. } => {
                assert_eq!(content, &parts);
                assert_eq!(content.image_count(), 1);
            }
            other => panic!("expected message, got {other:?}"),
        }
        // 纯文本消息被过滤器改写
        match out[1].message.as_ref() {
            InputItem::Message { content, .. } => {
                assert_eq!(content.text_view(), "[filtered] 纯文本消息");
            }
            other => panic!("expected message, got {other:?}"),
        }
    }

    /// 构造一个仅含指定 provider 条目的最小 UserConfig。
    fn user_config(name: &str, entry: ProviderEntry) -> UserConfig {
        let mut providers = HashMap::new();
        providers.insert(name.to_string(), entry);
        UserConfig {
            providers: ProvidersConfig {
                default_provider: name.to_string(),
                providers,
                web_search: None,
            },
            mcp: McpConfig::empty(),
        }
    }

    fn model_config(provider_name: &str) -> ModelConfig {
        ModelConfig {
            provider_name: Some(provider_name.to_string()),
            model_name: None,
            temperature: None,
            max_tokens: None,
            stream: None,
            reasoning_effort: None,
            web_search: None,
        }
    }

    fn qwen_entry() -> ProviderEntry {
        ProviderEntry {
            provider_type: "qwen".to_string(),
            api_key: Some("sk-test-qwen".to_string()),
            base_url: None,
            api: None,
            default: None,
        }
    }

    /// 未配置 `api` 时默认走 OpenAI 兼容 /responses。
    fn entry_of(provider_type: &str, api: Option<&str>) -> ProviderEntry {
        ProviderEntry {
            provider_type: provider_type.to_string(),
            api_key: Some("sk-test".to_string()),
            base_url: None,
            api: api.map(str::to_string),
            default: None,
        }
    }

    #[test]
    fn test_supports_image_input_openai_both_apis() {
        for api in [None, Some("chat"), Some("responses")] {
            let config = user_config("openai", entry_of("openai", api));
            assert!(
                supports_image_input_for(&config, Some("openai")),
                "openai api={api:?} 应支持用户图片输入"
            );
        }
    }

    #[test]
    fn test_supports_image_input_qwen_chat_only() {
        let responses = user_config("qwen", entry_of("qwen", None));
        assert!(!supports_image_input_for(&responses, Some("qwen")));

        let chat = user_config("qwen", entry_of("qwen", Some("chat")));
        assert!(supports_image_input_for(&chat, Some("qwen")));
    }

    #[test]
    fn test_supports_image_input_deepseek_anthropic_only() {
        // 仅 anthropic 兼容端点支持用户图片；responses / chat / 缺省一律不支持。
        for api in [None, Some("responses"), Some("chat")] {
            let config = user_config("deepseek", entry_of("deepseek", api));
            assert!(
                !supports_image_input_for(&config, Some("deepseek")),
                "deepseek api={api:?} 不应支持用户图片输入"
            );
        }
        let anthropic = user_config("deepseek", entry_of("deepseek", Some("anthropic")));
        assert!(supports_image_input_for(&anthropic, Some("deepseek")));
    }

    #[test]
    fn test_supports_image_input_unsupported_and_unknown() {
        let deepseek = user_config("deepseek", entry_of("deepseek", None));
        assert!(!supports_image_input_for(&deepseek, Some("deepseek")));

        // provider 名在配置中不存在 → 不支持
        assert!(!supports_image_input_for(&deepseek, Some("nope")));
    }

    #[test]
    fn test_supports_image_input_falls_back_to_default_provider() {
        let config = user_config("qwen", entry_of("qwen", Some("chat")));
        assert!(supports_image_input_for(&config, None));
    }

    /// 能力矩阵：四种类型 × `api` 档位的完整真值表。
    ///
    /// `anthropic` 的 `api=None` 必须算支持（缺省即 `api_modes[0]`），而手改的
    /// `api="chat"` 不得冒认能力。
    #[test]
    fn capability_arms_table() {
        // (type, api, 图片输入, 服务端 web_search)
        let cases: [(&str, Option<&str>, bool, bool); 12] = [
            ("deepseek", Some("anthropic"), true, true),
            ("deepseek", Some("ANTHROPIC"), true, true),
            ("deepseek", Some("responses"), false, false),
            ("deepseek", Some("chat"), false, false),
            ("deepseek", None, false, false),
            ("anthropic", None, true, true),
            ("anthropic", Some("anthropic"), true, true),
            ("anthropic", Some("ANTHROPIC"), true, true),
            ("anthropic", Some("chat"), false, false),
            ("qwen", Some("chat"), true, false),
            ("qwen", None, false, false),
            ("openai", None, true, false),
        ];

        for (provider_type, api, image, web_search) in cases {
            let config = user_config(provider_type, entry_of(provider_type, api));
            assert_eq!(
                supports_image_input_for(&config, Some(provider_type)),
                image,
                "{provider_type} api={api:?} 图片输入判定错误"
            );
            assert_eq!(
                supports_server_web_search_for(&config, Some(provider_type)),
                web_search,
                "{provider_type} api={api:?} 服务端搜索判定错误"
            );
        }
    }

    /// 图片维度的漂移安全网：预判必须与 dispatch 真正构造出的适配器一致。
    ///
    /// 只测 [`supports_image_input_for`] 自身会漏掉「适配器支持、预判忘了改」：
    /// UI 显示不支持，而图片其实能直通。
    #[test]
    fn test_supports_image_input_matches_built_adapter() {
        let cases: [(&str, Option<&str>); 8] = [
            ("deepseek", Some("anthropic")),
            ("deepseek", None),
            ("deepseek", Some("chat")),
            ("deepseek", Some("responses")),
            ("anthropic", None),
            ("anthropic", Some("ANTHROPIC")),
            ("qwen", Some("chat")),
            ("openai", None),
        ];

        for (provider_type, api) in cases {
            let config = user_config(provider_type, entry_of(provider_type, api));
            let built = build_provider_with_user(&model_config(provider_type), &config)
                .unwrap_or_else(|e| panic!("{provider_type} api={api:?} 应能构造适配器: {e}"));
            assert_eq!(
                supports_image_input_for(&config, Some(provider_type)),
                built.supports_image_input(),
                "{provider_type} api={api:?}：预判与适配器实际能力不一致"
            );
        }
    }

    /// 兜底文案必须列全目录里的每个类型：新增类型时漏改文案在这里变红。
    #[test]
    fn unsupported_type_message_lists_every_catalog_type() {
        use crate::config::PROVIDER_TYPES;

        let config = user_config("no-such-provider", entry_of("no-such-provider", None));
        let Err(err) = build_provider_with_user(&model_config("no-such-provider"), &config) else {
            panic!("未知类型不应构造出适配器");
        };
        let AgentError::Config(message) = &err else {
            panic!("未知类型必须是配置错误，实际：{err:?}");
        };

        assert!(message.contains("no-such-provider"), "{message}");
        for meta in PROVIDER_TYPES {
            assert!(
                message.contains(meta.provider_type),
                "兜底文案漏了 '{}'：{message}",
                meta.provider_type
            );
        }
    }

    // ── 服务端网页搜索能力判定 ────────────────────────────────────────────

    #[test]
    fn test_supports_server_web_search_deepseek_anthropic_only() {
        // 只有 deepseek 的 anthropic 适配器实现服务端 web_search；api 值大小写不敏感。
        for api in [Some("anthropic"), Some("Anthropic"), Some("ANTHROPIC")] {
            let config = user_config("deepseek", entry_of("deepseek", api));
            assert!(
                supports_server_web_search_for(&config, Some("deepseek")),
                "deepseek api={api:?} 应支持服务端网页搜索"
            );
        }
        // responses / chat / 缺省分支不是 anthropic 适配器
        for api in [None, Some("responses"), Some("chat")] {
            let config = user_config("deepseek", entry_of("deepseek", api));
            assert!(
                !supports_server_web_search_for(&config, Some("deepseek")),
                "deepseek api={api:?} 不应支持服务端网页搜索"
            );
        }
    }

    #[test]
    fn test_supports_server_web_search_other_and_unknown_provider() {
        let openai = user_config("openai", entry_of("openai", Some("chat")));
        assert!(!supports_server_web_search_for(&openai, Some("openai")));

        let qwen = user_config("qwen", entry_of("qwen", Some("chat")));
        assert!(!supports_server_web_search_for(&qwen, Some("qwen")));

        // provider 名在配置中不存在 → 不支持
        assert!(!supports_server_web_search_for(&qwen, Some("nope")));

        // 未指定 provider 名时回落到默认 provider
        let deepseek = user_config("deepseek", entry_of("deepseek", Some("anthropic")));
        assert!(supports_server_web_search_for(&deepseek, None));
    }

    /// UI 的预判与 dispatch 真正构造出的适配器能力必须同源一致。
    ///
    /// 只断言 [`supports_server_web_search_for`] 自身会漏掉「新增适配器支持服务端
    /// 搜索、却忘了改预判」：UI 显示「不支持」，而开关其实生效。
    #[test]
    fn test_supports_server_web_search_matches_built_adapter() {
        let cases: [(&str, Option<&str>); 7] = [
            ("deepseek", Some("anthropic")),
            ("deepseek", None),
            ("deepseek", Some("chat")),
            ("deepseek", Some("responses")),
            ("openai", None),
            ("anthropic", None),
            ("anthropic", Some("Anthropic")),
        ];

        for (provider_type, api) in cases {
            let config = user_config(provider_type, entry_of(provider_type, api));
            let built = build_provider_with_user(&model_config(provider_type), &config)
                .unwrap_or_else(|e| panic!("{provider_type} api={api:?} 应能构造适配器: {e}"));
            assert_eq!(
                supports_server_web_search_for(&config, Some(provider_type)),
                built.supports_server_web_search(),
                "{provider_type} api={api:?}：预判与适配器实际能力不一致"
            );
        }

        // provider 名不在配置里：预判不支持，`build_provider_with_user` 直接报配置错误，
        // 拿不到适配器，这条组合没有可比对象，只断言两侧都不支持。
        let config = user_config("deepseek", entry_of("deepseek", Some("anthropic")));
        assert!(!supports_server_web_search_for(&config, Some("nope")));
        assert!(
            build_provider_with_user(&model_config("nope"), &config).is_err(),
            "未知 provider 名不应构造出适配器"
        );
    }

    // ── 「开关开着但不生效」的告警 ────────────────────────────────────────

    /// 告警正文里可定位的一句：条数断言只认它，不看日志前缀。
    const WEB_SEARCH_WARN: &str = "the switch takes no effect";

    /// 服务端网页搜索能力的桩适配器：只用来观察构造期告警，不发请求。
    struct WebSearchStub {
        supports: bool,
    }

    #[async_trait::async_trait]
    impl ModelProvider for WebSearchStub {
        fn name(&self) -> &str {
            "stub-anthropic"
        }

        fn supports_server_web_search(&self) -> bool {
            self.supports
        }

        async fn generate_full(
            &self,
            _request: &GenerateRequest,
        ) -> Result<GenerateResult, ProviderError> {
            Ok(GenerateResult {
                id: "r-stub".into(),
                output: Vec::new(),
                usage: Usage::default(),
                status: ResponseStatus::Completed,
                finish_reason: Some(FinishReason::Stop),
                error: None,
            })
        }

        async fn generate_stream(
            &self,
            _request: &GenerateRequest,
        ) -> Result<GenerateStream, ProviderError> {
            Err(ProviderError::Request("stream unused in stub".into()))
        }
    }

    fn agent_with_web_search(web_search: Option<bool>, adapter_supports: bool) -> Arc<Agent> {
        let profile: AgentProfile = serde_yaml::from_str(
            "agent:\n  name: search-agent\n  description: d\nllm:\n  provider: stub\n  model: stub-model\n",
        )
        .unwrap();
        let executor: Arc<dyn ToolExecutor> =
            Arc::new(crate::tools::DefaultToolsExecutor::new(Vec::new()));
        let mut builder = ModelConfigBuilder::new().model_name("stub-model");
        if let Some(enabled) = web_search {
            builder = builder.web_search(enabled);
        }
        Arc::new(Agent::from_parts(
            std::path::PathBuf::from("/tmp/agent.md"),
            profile,
            "sys".to_string(),
            Arc::new(WebSearchStub {
                supports: adapter_supports,
            }),
            builder.build(),
            Arc::clone(&executor),
            Arc::new(McpManager::empty(executor)),
            None,
        ))
    }

    /// 采集日志的 writer：`warn!` 条数断言靠它，不用真实 stderr。
    ///
    /// 必须跑在 `#[tokio::test]` 默认的单线程运行时上：默认 subscriber 是线程
    /// 局部的，多线程会把异步段里的日志写到别的线程，断言恒红。
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    fn capture_logs() -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
        let writer = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (writer, guard)
    }

    /// 开关开着但适配器不支持：构造期一条告警，含 agent / provider / model 三项，
    /// 且后续模型调用不再追加。
    ///
    /// 变异点：把这个判定搬回 `build_generate_request` ⇒ 条数变 2；不判能力一律
    /// 告警 ⇒ 第二条用例变红；告警里任一字段写死 ⇒ 对应断言变红。
    #[tokio::test]
    async fn test_web_search_warns_once_when_adapter_lacks_it() {
        let (logs, _guard) = capture_logs();
        let agent = agent_with_web_search(Some(true), false);

        let after_build = logs.text();
        assert_eq!(
            after_build.matches(WEB_SEARCH_WARN).count(),
            1,
            "{after_build}"
        );
        assert!(after_build.contains("search-agent"), "{after_build}");
        assert!(after_build.contains("stub-anthropic"), "{after_build}");
        assert!(after_build.contains("stub-model"), "{after_build}");

        agent
            .generate_full(Vec::new(), |_| {})
            .await
            .expect("stub provider completes");
        agent
            .generate_full(Vec::new(), |_| {})
            .await
            .expect("stub provider completes");

        let text = logs.text();
        assert_eq!(text.matches(WEB_SEARCH_WARN).count(), 1, "{text}");
    }

    /// 开关没开、或适配器本来就支持时，一条告警都不该有。
    #[tokio::test]
    async fn test_web_search_silent_when_off_or_supported() {
        let (logs, _guard) = capture_logs();
        let _off = agent_with_web_search(None, false);
        let supported = agent_with_web_search(Some(true), true);
        supported
            .generate_full(Vec::new(), |_| {})
            .await
            .expect("stub provider completes");

        let text = logs.text();
        assert!(!text.contains(WEB_SEARCH_WARN), "{text}");
    }

    #[test]
    fn test_qwen_branch_defaults_to_responses_adapter() {
        let entry = qwen_entry();
        assert!(entry.api.is_none());
        let config = user_config("qwen", entry);
        let provider =
            build_provider_with_user(&model_config("qwen"), &config).expect("qwen must build");
        assert_eq!(provider.name(), "qwen-responses");
    }

    #[test]
    fn test_qwen_branch_builds_chat_adapter() {
        let entry = ProviderEntry {
            api: Some("chat".to_string()),
            ..qwen_entry()
        };
        let config = user_config("qwen", entry);
        let provider = build_provider_with_user(&model_config("qwen"), &config)
            .expect("qwen api = 'chat' must build");
        assert_eq!(provider.name(), "qwen");
    }

    #[test]
    fn test_qwen_branch_applies_base_url() {
        let entry = ProviderEntry {
            api: Some("chat".to_string()),
            base_url: Some("https://dashscope.aliyuncs.com/compatible-mode/v1".to_string()),
            ..qwen_entry()
        };
        let config = user_config("qwen", entry);
        let provider = build_provider_with_user(&model_config("qwen"), &config)
            .expect("qwen api = 'chat' must build");
        assert_eq!(provider.name(), "qwen");
    }

    #[test]
    fn test_qwen_branch_builds_responses_adapter() {
        let entry = ProviderEntry {
            api: Some("responses".to_string()),
            ..qwen_entry()
        };
        let config = user_config("qwen", entry);
        let provider = build_provider_with_user(&model_config("qwen"), &config)
            .expect("qwen api = 'responses' must build");
        assert_eq!(provider.name(), "qwen-responses");
    }

    #[test]
    fn test_qwen_branch_applies_base_url_to_responses_adapter() {
        let entry = ProviderEntry {
            api: Some("responses".to_string()),
            base_url: Some("https://dashscope.aliyuncs.com/compatible-mode/v1".to_string()),
            ..qwen_entry()
        };
        let config = user_config("qwen", entry);
        let provider = build_provider_with_user(&model_config("qwen"), &config)
            .expect("qwen api = 'responses' must build");
        assert_eq!(provider.name(), "qwen-responses");
    }

    #[test]
    fn test_qwen_branch_rejects_unknown_api_mode() {
        let entry = ProviderEntry {
            api: Some("native".to_string()),
            ..qwen_entry()
        };
        let config = user_config("qwen", entry);
        let err = build_provider_with_user(&model_config("qwen"), &config)
            .err()
            .expect("unknown api mode must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("unsupported api mode 'native'"),
            "unexpected message: {msg}"
        );
    }

    fn openai_entry() -> ProviderEntry {
        ProviderEntry {
            provider_type: "openai".to_string(),
            api_key: Some("sk-test-openai".to_string()),
            base_url: None,
            api: None,
            default: None,
        }
    }

    /// 未配置 `api` 时默认走 chat completions（存量默认不变更，兼容网关也走 chat）。
    #[test]
    fn test_openai_branch_defaults_to_chat_adapter() {
        let entry = openai_entry();
        assert!(entry.api.is_none());
        let config = user_config("openai", entry);
        let provider =
            build_provider_with_user(&model_config("openai"), &config).expect("openai must build");
        assert_eq!(provider.name(), "openai");
    }

    #[test]
    fn test_openai_branch_builds_chat_adapter() {
        let entry = ProviderEntry {
            api: Some("chat".to_string()),
            ..openai_entry()
        };
        let config = user_config("openai", entry);
        let provider = build_provider_with_user(&model_config("openai"), &config)
            .expect("openai api = 'chat' must build");
        assert_eq!(provider.name(), "openai");
    }

    #[test]
    fn test_openai_branch_applies_base_url() {
        let entry = ProviderEntry {
            api: Some("chat".to_string()),
            base_url: Some("https://openrouter.ai/api/v1".to_string()),
            ..openai_entry()
        };
        let config = user_config("openai", entry);
        let provider = build_provider_with_user(&model_config("openai"), &config)
            .expect("openai with base_url must build");
        assert_eq!(provider.name(), "openai");
    }

    #[test]
    fn test_openai_branch_builds_responses_adapter() {
        let entry = ProviderEntry {
            api: Some("responses".to_string()),
            ..openai_entry()
        };
        let config = user_config("openai", entry);
        let provider = build_provider_with_user(&model_config("openai"), &config)
            .expect("openai api = 'responses' must build");
        assert_eq!(provider.name(), "openai-responses");
    }

    #[test]
    fn test_openai_branch_applies_base_url_to_responses_adapter() {
        let entry = ProviderEntry {
            api: Some("responses".to_string()),
            base_url: Some("https://openrouter.ai/api/v1".to_string()),
            ..openai_entry()
        };
        let config = user_config("openai", entry);
        let provider = build_provider_with_user(&model_config("openai"), &config)
            .expect("openai api = 'responses' must build");
        assert_eq!(provider.name(), "openai-responses");
    }

    #[test]
    fn test_openai_branch_rejects_unknown_api_mode() {
        let entry = ProviderEntry {
            api: Some("native".to_string()),
            ..openai_entry()
        };
        let config = user_config("openai", entry);
        let err = build_provider_with_user(&model_config("openai"), &config)
            .err()
            .expect("unknown api mode must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("unsupported api mode 'native'"),
            "unexpected message: {msg}"
        );
    }

    #[test]
    fn test_unknown_provider_type_lists_supported() {
        let entry = ProviderEntry {
            provider_type: "groq".to_string(),
            api_key: Some("sk-test".to_string()),
            base_url: None,
            api: None,
            default: None,
        };
        let config = user_config("groq", entry);
        let err = build_provider_with_user(&model_config("groq"), &config)
            .err()
            .expect("unknown provider type must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("Currently supported: deepseek, qwen, openai"),
            "unexpected message: {msg}"
        );
    }

    // ── DeepSeek Anthropic 端点分派 ────────────────────────────────────────

    #[test]
    fn test_deepseek_branch_builds_anthropic_adapter() {
        let config = user_config("deepseek", entry_of("deepseek", Some("anthropic")));
        let provider = build_provider_with_user(&model_config("deepseek"), &config)
            .expect("anthropic api mode must dispatch");
        assert_eq!(provider.name(), "deepseek-anthropic");
        assert!(provider.supports_server_web_search());
    }

    #[test]
    fn test_deepseek_branch_defaults_stay_responses() {
        let config = user_config("deepseek", entry_of("deepseek", None));
        let provider = build_provider_with_user(&model_config("deepseek"), &config)
            .expect("default must dispatch");
        assert_eq!(provider.name(), "deepseek-responses");
        assert!(!provider.supports_server_web_search());
    }

    #[test]
    fn test_deepseek_branch_rejects_unknown_api_mode() {
        let config = user_config("deepseek", entry_of("deepseek", Some("bogus")));
        let err = build_provider_with_user(&model_config("deepseek"), &config)
            .err()
            .expect("unknown api mode must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("Expected 'anthropic', 'chat' or 'responses'"),
            "unexpected message: {msg}"
        );
    }

    // ── 服务端 web_search 标记注入 ─────────────────────────────────────────

    /// 用指定 provider 与 `web_search` 开关构造 Agent（只测请求构建，无 I/O）。
    fn web_search_agent(provider: Arc<dyn ModelProvider>, web_search: Option<bool>) -> Agent {
        let profile: AgentProfile =
            serde_yaml::from_str("agent:\n  name: t\n  description: d\n").unwrap();
        let executor: Arc<dyn crate::tools::ToolExecutor> =
            Arc::new(crate::tools::DefaultToolsExecutor::new(Vec::new()));
        let mut builder = ModelConfigBuilder::new();
        if let Some(w) = web_search {
            builder = builder.web_search(w);
        }
        Agent::from_parts(
            std::path::PathBuf::from("/tmp/agent.md"),
            profile,
            "sys".to_string(),
            provider,
            builder.build(),
            Arc::clone(&executor),
            Arc::new(crate::mcp::McpManager::empty(executor)),
            None,
        )
    }

    #[test]
    fn test_web_search_marker_injection() {
        let shell = || ToolDefinition {
            name: "shell".to_string(),
            description: "d".to_string(),
            parameters: serde_json::json!({"type": "object"}),
        };

        // provider 支持 + 开关 true → 注入标记
        let agent = web_search_agent(
            Arc::new(DeepSeekAnthropicAdapter::new("sk").unwrap()),
            Some(true),
        );
        let request = agent.build_generate_request(vec![], None, vec![shell()], |_| {});
        let markers: Vec<_> = request
            .tools
            .iter()
            .filter(|t| t.name == SERVER_TOOL_WEB_SEARCH)
            .collect();
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].description, "");
        assert_eq!(markers[0].parameters, serde_json::json!({"type": "object"}));

        // 开关缺省 / 显式 false → 不注入
        for flag in [None, Some(false)] {
            let agent =
                web_search_agent(Arc::new(DeepSeekAnthropicAdapter::new("sk").unwrap()), flag);
            let request = agent.build_generate_request(vec![], None, vec![shell()], |_| {});
            assert!(
                request
                    .tools
                    .iter()
                    .all(|t| t.name != SERVER_TOOL_WEB_SEARCH),
                "flag={flag:?} 应不注入标记"
            );
        }

        // provider 不支持 → 开关打开也不注入（legacy 路径逐字节不变）
        let agent = web_search_agent(
            Arc::new(DeepSeekResponsesAdapter::new("sk").unwrap()),
            Some(true),
        );
        let request = agent.build_generate_request(vec![], None, vec![shell()], |_| {});
        assert!(
            request
                .tools
                .iter()
                .all(|t| t.name != SERVER_TOOL_WEB_SEARCH),
            "不支持的 provider 不得注入标记"
        );
    }

    // ── 工具名去重 ────────────────────────────────────────────────────────

    /// 去重告警里可定位的一句：条数断言只认它，不看日志前缀。
    const DROP_DUP_WARN: &str = "dropping duplicate tool definition";
    const SUPERSEDED_WARN: &str = "client tool superseded by server-side web search";

    /// 客户端工具名与适配器声明服务端搜索时用的名字是同一个。
    const CLIENT_WEB_SEARCH: &str = "web_search";

    fn tool_def(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: description.to_string(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    /// 服务端标记接管名字后，同名客户端工具必须让位：两者都进请求就会被端点
    /// 以 “Tool names must be unique” 整条拒掉。断言按报文名比，不看中立层命名。
    #[test]
    fn test_client_web_search_superseded_by_server_marker() {
        let agent = web_search_agent(
            Arc::new(DeepSeekAnthropicAdapter::new("sk").unwrap()),
            Some(true),
        );
        let request = agent.build_generate_request(
            vec![],
            None,
            vec![
                tool_def("shell", "d"),
                tool_def(CLIENT_WEB_SEARCH, "client"),
            ],
            |_| {},
        );

        let names: Vec<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["shell", SERVER_TOOL_WEB_SEARCH],
            "客户端 web_search 应被服务端搜索取代，shell 保留"
        );

        let marker = request.tools.last().expect("标记位于末尾");
        assert_eq!(marker.name, SERVER_TOOL_WEB_SEARCH);
        assert_eq!(marker.description, "");
        assert_eq!(marker.parameters, serde_json::json!({"type": "object"}));
    }

    /// 开关关着、或适配器没有服务端搜索时客户端工具仍是唯一可用的检索路径，
    /// 不得被去重顺手删掉。
    fn assert_client_web_search_kept(agent: &Agent, case: &str) {
        let request = agent.build_generate_request(
            vec![],
            None,
            vec![
                tool_def("shell", "d"),
                tool_def(CLIENT_WEB_SEARCH, "client"),
            ],
            |_| {},
        );
        let client = request
            .tools
            .iter()
            .find(|t| t.name == CLIENT_WEB_SEARCH)
            .unwrap_or_else(|| panic!("{case}: 客户端 web_search 被误删"));
        assert_eq!(client.description, "client", "{case}");
        assert!(
            request
                .tools
                .iter()
                .all(|t| t.name != SERVER_TOOL_WEB_SEARCH),
            "{case}: 不该注入标记"
        );
    }

    #[test]
    fn test_client_web_search_kept_when_switch_off() {
        for flag in [None, Some(false)] {
            let agent =
                web_search_agent(Arc::new(DeepSeekAnthropicAdapter::new("sk").unwrap()), flag);
            assert_client_web_search_kept(&agent, &format!("flag={flag:?}"));
        }
    }

    #[test]
    fn test_client_web_search_kept_when_provider_lacks_server_search() {
        let agent = web_search_agent(
            Arc::new(DeepSeekResponsesAdapter::new("sk").unwrap()),
            Some(true),
        );
        assert_client_web_search_kept(&agent, "responses 适配器");
    }

    #[test]
    fn test_duplicate_tool_names_keep_first() {
        let agent = web_search_agent(Arc::new(DeepSeekAnthropicAdapter::new("sk").unwrap()), None);
        let request = agent.build_generate_request(
            vec![],
            None,
            vec![tool_def("shell", "a"), tool_def("shell", "b")],
            |_| {},
        );

        let names: Vec<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["shell"], "重名只保留首次出现");
        assert_eq!(request.tools[0].description, "a", "保留的是首次出现的那条");
    }

    /// 丢弃要留痕：线上只能靠这两条 warn 知道工具有没有少、为什么少。
    #[test]
    fn test_merge_server_web_search_warns_per_dropped_tool() {
        let (logs, _guard) = capture_logs();
        let tools = merge_server_web_search(
            vec![
                tool_def("shell", "a"),
                tool_def("shell", "b"),
                tool_def(CLIENT_WEB_SEARCH, "client"),
            ],
            true,
        );

        assert_eq!(tools.len(), 2, "只剩一个 shell 与服务端标记");
        let text = logs.text();
        assert_eq!(text.matches(DROP_DUP_WARN).count(), 1, "{text}");
        assert_eq!(text.matches(SUPERSEDED_WARN).count(), 1, "{text}");
        assert!(text.contains("tool=shell"), "{text}");
        assert!(text.contains("tool=web_search"), "{text}");
    }

    // ── agent.md web_search 配置透传 ───────────────────────────────────────

    #[test]
    fn test_build_model_config_carries_web_search() {
        let config = user_config("deepseek", entry_of("deepseek", None));

        let profile: AgentProfile = serde_yaml::from_str(
            "agent:\n  name: a\n  description: d\nllm:\n  provider: deepseek\n  web_search: true\n",
        )
        .unwrap();
        let model_config = build_model_config_with_user(&profile, &config);
        assert_eq!(model_config.web_search, Some(true));

        let profile: AgentProfile = serde_yaml::from_str(
            "agent:\n  name: a\n  description: d\nllm:\n  provider: deepseek\n",
        )
        .unwrap();
        let model_config = build_model_config_with_user(&profile, &config);
        assert_eq!(model_config.web_search, None);
    }
}
