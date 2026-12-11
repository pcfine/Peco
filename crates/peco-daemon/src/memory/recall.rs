//! 记忆读路径：每次新用户 query 前召回本空间记忆并格式化注入。
//!
//! 隔离由「读的是哪个库」保证：调用方传进来的必须是本空间自己的记忆管理器
//! （`$PECO_HOME/memory/<ws_id>/`）。因此这里不再按文档标签过滤 —— 迁移过来的
//! 老记忆没有标签，过滤会把它们全部藏掉，而按库隔离已经覆盖了跨空间这一层。
//!
//! 已知限制（接受）：注入落在 instructions 尾部，内容随 query 变化会击穿
//! provider 前缀缓存；挪到 user 消息前缀需要改 core 的循环，不在本轮范围。

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use peco_core::agent::{DynamicContext, estimate_str_tokens};
use peco_core::knowledge::KnowledgeManager;
use tracing::{debug, warn};

use super::config::MemoryConfig;

/// 候选放大倍数：配额需要在 `top_k` 之外看到「被高相似事项挤下去的事实类」，
/// 只取 `top_k` 条时配额无从谈起 —— 事实类可能根本不在窗口里。
const CANDIDATE_MULTIPLIER: usize = 4;

/// 记忆召回读路径。
pub struct MemoryRecallContext {
    km: Arc<KnowledgeManager>,
    config: MemoryConfig,
    ws_id: String,
}

impl MemoryRecallContext {
    pub fn new(km: Arc<KnowledgeManager>, config: MemoryConfig, ws_id: impl Into<String>) -> Self {
        Self {
            km,
            config,
            ws_id: ws_id.into(),
        }
    }

    /// 本库里与 query 命中的候选（按 `top_k` 放大；截断在配额选取时发生）。
    async fn recall(&self, query: &str) -> Vec<knowledge_base::SearchResult> {
        match self
            .km
            .search_kb(
                &self.config.kb_name,
                query,
                self.config.top_k * CANDIDATE_MULTIPLIER,
            )
            .await
        {
            Ok(hits) => hits,
            // KB 缺失（还没建 / 被删）按无记忆处理，不影响对话
            Err(e) => {
                warn!(
                    ws_id = %self.ws_id,
                    kb = %self.config.kb_name,
                    error = %e,
                    "memory recall search failed; this turn runs without memory"
                );
                Vec::new()
            }
        }
    }
}

#[async_trait]
impl DynamicContext for MemoryRecallContext {
    async fn query(&self, query: &str) -> Option<String> {
        if !self.config.enabled {
            return None;
        }
        let normalized = normalize_recall_query(query);
        let hits = self.recall(&normalized).await;
        // 观测：只记条数与类别分布，不落正文（日志约定）
        let profile = hits
            .iter()
            .filter(|h| h.source_path == "ppa_profile")
            .count();
        let semantic = hits
            .iter()
            .filter(|h| h.source_path == "ppa_semantic")
            .count();
        let episodic = hits
            .iter()
            .filter(|h| h.source_path == "ppa_episodic")
            .count();
        debug!(
            ws_id = %self.ws_id,
            hits = hits.len(),
            profile,
            semantic,
            episodic,
            "memory recall candidates"
        );
        format_memories(
            &hits,
            self.config.top_k,
            self.config.fact_slots,
            self.config.token_cap,
        )
    }
}

/// 查询整形：`[peco-wake]` 回执不整段当召回查询。
///
/// 回执是台账渲染（头部 + `- task=` 元数据行），字段名与 id 占满文本、与用户
/// 真实问题几乎不相似 —— 整段拿去检索会让高相似的事项类记忆霸榜。剥掉头部与
/// 元数据，只留各项 `digest=` 正文；剥不出正文时退回原查询（整形只该变好，
/// 不该把查询变没）。
fn normalize_recall_query(query: &str) -> Cow<'_, str> {
    if !query.starts_with("[peco-wake]") {
        return Cow::Borrowed(query);
    }
    let mut digests: Vec<&str> = Vec::new();
    for line in query.lines() {
        let Some(rest) = line.strip_prefix("- task=") else {
            continue;
        };
        // 行格式：`<task_id> state=… target=… dir=… digest=<正文> full=<full|digest>`。
        // 正文是一行化的人话、可能自带 ` full=` 字样，所以从右侧剥尾部字段。
        let Some(after_digest) = rest.split_once(" digest=").map(|(_, body)| body) else {
            continue;
        };
        if let Some((digest, _)) = after_digest.rsplit_once(" full=") {
            let digest = digest.trim();
            if !digest.is_empty() {
                digests.push(digest);
            }
        }
    }
    if digests.is_empty() {
        Cow::Borrowed(query)
    } else {
        Cow::Owned(digests.join("\n"))
    }
}

/// 从 KB 文档的 source 标签（`ppa_{category}`）解析展示用类别名。
fn category_label(source_path: &str) -> &'static str {
    match source_path.strip_prefix("ppa_") {
        Some("profile") => "偏好",
        Some("semantic") => "事实",
        Some("episodic") => "事项",
        _ => "记忆",
    }
}

/// 事实类 source —— 配额的保底对象（与 `category_label` 同一套前缀约定）。
fn is_fact_source(source_path: &str) -> bool {
    matches!(source_path, "ppa_semantic" | "ppa_profile")
}

/// 分类配额选取：先给事实类保底 ≤`fact_slots` 席，余量按候选原序
/// （检索 score 降序）补齐；`fact_slots = 0` 退回纯 score 序（旧行为）。
///
/// 配额存在的理由：事项（episodic）与回执类长查询天然高相似、纯 score 序里
/// 霸榜，孤立的事实挤不进 `top_k` —— 读不到的记忆等于没记。选取结果按原序
/// 排回，展示与 token_cap 的优先级仍是 score 序。
fn select_with_quota(
    results: &[knowledge_base::SearchResult],
    top_k: usize,
    fact_slots: usize,
) -> Vec<&knowledge_base::SearchResult> {
    let fact_quota = fact_slots.min(top_k);
    let mut selected: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, result)| is_fact_source(&result.source_path))
        .take(fact_quota)
        .map(|(index, _)| index)
        .collect();
    for index in 0..results.len() {
        if selected.len() >= top_k {
            break;
        }
        if !selected.contains(&index) {
            selected.push(index);
        }
    }
    selected.sort_unstable();
    selected.into_iter().map(|index| &results[index]).collect()
}

/// 配额选取 + 格式化为注入文本；超出 token 上限时整行丢弃。
///
/// 整行而不是截断：半条记忆比没有记忆更容易误导模型。返回 `None` 表示没有
/// 可注入的内容。
fn format_memories(
    results: &[knowledge_base::SearchResult],
    top_k: usize,
    fact_slots: usize,
    token_cap: usize,
) -> Option<String> {
    const HEADER: &str = "关于用户的相关记忆:";
    if results.is_empty() {
        return None;
    }
    let selected = select_with_quota(results, top_k, fact_slots);
    let mut lines: Vec<String> = Vec::with_capacity(selected.len());
    let mut total = estimate_str_tokens(HEADER);
    for result in selected {
        let snippet = result.snippet.trim();
        if snippet.is_empty() {
            continue;
        }
        let line = format!("- [{}] {}", category_label(&result.source_path), snippet);
        let cost = estimate_str_tokens(&line) + 1; // +1 换行
        if total + cost > token_cap {
            continue; // 后续更短的行仍可入选
        }
        total += cost;
        lines.push(line);
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!("{HEADER}\n{}", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::WS_ID_TAG;
    use crate::memory::test_support::memory_kb;
    use knowledge_base::DocumentMetadata;

    fn config() -> MemoryConfig {
        MemoryConfig::default()
    }

    /// 写入一条带空间标签的记忆（升级前写路径的形态）。
    async fn seed(km: &KnowledgeManager, ws_id: &str, text: &str, source: &str) {
        let mut metadata = DocumentMetadata::default();
        metadata
            .extra
            .insert(WS_ID_TAG.to_string(), ws_id.to_string());
        km.add_text_to_kb_with_metadata("@private_memory", "memory", text, source, metadata)
            .await
            .unwrap();
    }

    /// 隔离由「读哪个库」决定，不由文档标签决定 ⇒ 本库里的一切都能召回，
    /// 包括迁移过来、没有标签的老记忆。按标签过滤会让这些记忆永远读不到。
    #[tokio::test]
    async fn recall_reads_everything_in_the_given_library() {
        let (km, _dir) = memory_kb().await;
        // 一条带标签（升级前写法），一条没有标签（迁移过来的形态）。
        seed(&km, "ws_a", "用户的主开发语言是 Rust", "ppa_semantic").await;
        km.add_text_to_kb(
            "@private_memory",
            "memory_legacy",
            "用户偏好简洁的回答",
            "ppa_profile",
        )
        .await
        .unwrap();

        let out = MemoryRecallContext::new(Arc::clone(&km), config(), "ws_a")
            .query("用户的主开发语言是什么")
            .await
            .expect("本库里有记忆就必须召回");
        assert!(out.contains("Rust"), "带标签的记忆要召回: {out}");

        let legacy = MemoryRecallContext::new(Arc::clone(&km), config(), "ws_a")
            .query("用户偏好什么样的回答")
            .await
            .expect("没有标签的老记忆同样在库里，也必须召回");
        assert!(legacy.contains("简洁"), "迁移来的记忆必须召回: {legacy}");
    }

    /// 空库不产出空壳文本（`Some("")` 会让 core 注入一段空标题）。
    #[tokio::test]
    async fn an_empty_library_yields_none() {
        let (km, _dir) = memory_kb().await;

        let out = MemoryRecallContext::new(Arc::clone(&km), config(), "ws_a")
            .query("用户的主开发语言是什么")
            .await;
        assert!(out.is_none(), "没有可注入的记忆时应返回 None: {out:?}");
    }

    /// 总开关关闭时读路径也不注入：关掉记忆的用户不该在 prompt 里看到旧记忆。
    #[tokio::test]
    async fn disabled_config_yields_none() {
        let (km, _dir) = memory_kb().await;
        seed(&km, "ws_a", "用户的主开发语言是 Rust", "ppa_semantic").await;

        let out = MemoryRecallContext::new(
            Arc::clone(&km),
            MemoryConfig {
                enabled: false,
                ..config()
            },
            "ws_a",
        )
        .query("用户的主开发语言是什么")
        .await;
        assert!(out.is_none(), "关闭记忆后不得注入: {out:?}");
    }

    #[tokio::test]
    async fn missing_kb_yields_none() {
        let dir = tempfile::tempdir().unwrap();
        let km = Arc::new(KnowledgeManager::new(dir.path().to_path_buf()));
        km.ensure_loaded().await.unwrap();

        let out = MemoryRecallContext::new(km, config(), "ws_a")
            .query("这是一个需要检索记忆的正常提问")
            .await;
        assert!(out.is_none(), "KB 缺失按无记忆处理，不得报错");
    }

    #[test]
    fn formatting_respects_the_token_cap() {
        let results = vec![
            hit("第一条记忆内容", "ppa_profile"),
            hit("第二条记忆内容", "ppa_semantic"),
            hit("第三条记忆内容", "ppa_episodic"),
        ];

        let all = format_memories(&results, 5, 2, 10_000).unwrap();
        assert_eq!(all.lines().count(), 4, "标题 + 3 行");
        assert!(all.contains("- [偏好] 第一条记忆内容"));
        assert!(all.contains("- [事实] 第二条记忆内容"));
        assert!(all.starts_with("关于用户的相关记忆:"));

        assert!(
            format_memories(&results, 5, 2, 1).is_none(),
            "一行都放不下时返回 None"
        );
        let partial = format_memories(&results, 5, 2, 20).unwrap();
        let lines = partial.lines().count();
        assert!((2..=3).contains(&lines), "cap=20 应留 1~2 行，实际 {lines}");
    }

    /// 构造一条按 score 降序排列的候选（向量序 = 分数序）。
    fn hit(snippet: &str, source: &str) -> knowledge_base::SearchResult {
        knowledge_base::SearchResult {
            document_id: format!("d_{snippet}"),
            title: "t".into(),
            snippet: snippet.into(),
            score: 1.0,
            source_path: source.into(),
            match_sources: vec![],
            confidence: knowledge_base::ConfidenceLevel::High,
            diagnostic: None,
        }
    }

    /// 配额核心：事实类在纯 score 序里被高相似事项挤出 top_k 时必须仍有席位；
    /// `fact_slots = 0` 一键退回旧行为（纯 score 序）。
    #[test]
    fn quota_reserves_fact_seats_and_zero_disables_it() {
        let results = vec![
            hit("催问 GitHub URL", "ppa_episodic"),
            hit("二维码仍待提供", "ppa_episodic"),
            hit("logo 矢量件仍待提供", "ppa_episodic"),
            hit(
                "Peco 的 GitHub 仓库地址是 https://github.com/pcfine/Peco",
                "ppa_semantic",
            ),
        ];

        let without = select_with_quota(&results, 3, 0);
        assert_eq!(without.len(), 3);
        assert!(
            without.iter().all(|r| r.source_path == "ppa_episodic"),
            "fact_slots=0 必须退回纯 score 序（旧行为）"
        );

        let with = select_with_quota(&results, 3, 2);
        assert_eq!(with.len(), 3, "总量仍受 top_k 约束");
        assert!(
            with.iter().any(|r| r.source_path == "ppa_semantic"),
            "semantic 必须占到保底席位"
        );
        // 选取后按原序排回：展示与 token_cap 仍是 score 序
        let semantic_pos = with
            .iter()
            .position(|r| r.source_path == "ppa_semantic")
            .unwrap();
        assert_eq!(semantic_pos, 3 - 1, "semantic 按原 score 序落在末位");
    }

    /// 配额与 token_cap 的交互：条数先由 top_k/配额定，行数再受 cap 削减；
    /// cap 极小时返回 None 而不是炸出半行。
    #[test]
    fn quota_and_token_cap_compose_without_panicking() {
        let results = vec![
            hit("事项一", "ppa_episodic"),
            hit("事项二", "ppa_episodic"),
            hit("事实一条", "ppa_semantic"),
        ];

        let bounded = format_memories(&results, 3, 2, 10_000).unwrap();
        assert_eq!(bounded.lines().count(), 4, "标题 + top_k 行");
        assert!(bounded.contains("[事实]"), "配额保住的事实要出现在注入文本");

        assert!(
            format_memories(&results, 3, 2, 1).is_none(),
            "cap 极小时返回 None，不截断出半行"
        );
    }

    /// 端到端：库里 1 条事实 + 多条与查询高相似的事项，事实不得被挤出注入文本。
    #[tokio::test]
    async fn quota_keeps_a_lone_fact_injected_among_similar_episodics() {
        let (km, _dir) = memory_kb().await;
        seed(
            &km,
            "ws_a",
            "Peco 的 GitHub 仓库地址是 https://github.com/pcfine/Peco",
            "ppa_semantic",
        )
        .await;
        seed(&km, "ws_a", "GitHub URL 仍待用户提供", "ppa_episodic").await;
        seed(&km, "ws_a", "二维码仍待用户提供", "ppa_episodic").await;
        seed(&km, "ws_a", "logo 矢量件仍待用户提供", "ppa_episodic").await;

        let out = MemoryRecallContext::new(Arc::clone(&km), config(), "ws_a")
            .query("哪些事项仍待用户提供？GitHub URL 二维码")
            .await
            .expect("库非空必须注入");

        assert!(
            out.contains("github.com/pcfine/Peco"),
            "孤立事实不得被事项洪流挤出: {out}"
        );
        assert!(out.contains("[事实]"), "事实类以「事实」标签注入: {out}");
    }

    /// wake 回执整段当查询词时元数据字段会稀释相似度；整形取 digest 正文后仍召回。
    #[tokio::test]
    async fn a_wake_receipt_query_is_shaped_and_still_recalls() {
        let (km, _dir) = memory_kb().await;
        seed(&km, "ws_a", "重构完成，12 个测试通过", "ppa_episodic").await;

        let wake = "[peco-wake] 后台任务结果（1 项）\n\
                    - task=t-1 state=completed target=ws_a dir=/tmp/work \
                    digest=重构完成，12 个测试通过 full=digest";
        let out = MemoryRecallContext::new(Arc::clone(&km), config(), "ws_a")
            .query(wake)
            .await
            .expect("整形后的 digest 正文必须召回记忆");
        assert!(out.contains("重构完成，12 个测试通过"), "{out}");
    }

    /// 整形纯函数：wake 剥成 digest 正文；普通查询原样；剥不出正文退回原文。
    #[test]
    fn wake_queries_are_shaped_to_digest_bodies() {
        let wake = "[peco-wake] 后台任务结果（2 项）\n\
                    - task=t-1 state=completed target=ws_a dir=/tmp/work digest=重构完成，12 个测试通过 full=digest\n\
                    - task=t-2 state=failed target=ws_b dir=/tmp/other digest=编译错误 full=digest";
        let shaped = normalize_recall_query(wake);
        assert!(!shaped.contains("[peco-wake]"), "头部必须剥掉: {shaped}");
        assert!(!shaped.contains("task="), "元数据必须剥掉: {shaped}");
        assert!(!shaped.contains("state="), "状态字段不得残留: {shaped}");
        assert!(shaped.contains("重构完成，12 个测试通过"), "{shaped}");
        assert!(shaped.contains("编译错误"), "{shaped}");

        let plain = "用户的主开发语言是什么";
        assert_eq!(normalize_recall_query(plain), plain, "普通查询原样通过");

        let empty_digest = "[peco-wake] 后台任务结果（1 项）\n\
                            - task=t-1 state=completed target=ws dir=/x digest= full=digest";
        assert_eq!(
            normalize_recall_query(empty_digest),
            empty_digest,
            "剥不出正文时退回原查询，不能把查询变没"
        );
    }
}
