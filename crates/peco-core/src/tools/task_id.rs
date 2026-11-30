use std::future::Future;

use uuid::Uuid;

use super::{StringError, ToolError};
use crate::machine::TaskId;

/// 前缀下限：4 位十六进制在单个空间的任务量级里几乎不会撞，又短到模型肯照抄。
pub(crate) const MIN_PREFIX_CHARS: usize = 4;

/// 错误文案里的完整 id 样本：完整 id 唯一载体是那条工具输出，被上下文驱逐后
/// 模型手上只剩自己写的缩写，文案得让它看见该抄成什么样。
pub(crate) const EXAMPLE_TASK_ID: &str = "81176edc-6d80-498e-b33a-bda4903084ac";

/// 文案里的作用域口径。两侧的差异只在「回执出自哪个工具」与「在哪个范围找」，
/// 匹配语义与文案骨架共用，否则两套实现必然漂移。
pub(crate) struct TaskIdScope<'a> {
    /// 发放 id 的工具名：模型据此回去抄那份回执。
    pub receipt: &'a str,
    /// 在哪个范围里找，例如 `this workspace`、`workspace '/a/b'`。
    pub scope: &'a str,
}

fn tool_error(message: String) -> ToolError {
    ToolError::ToolCallError(Box::new(StringError(message)))
}

/// 解析一个任务 id 入参。
///
/// 完整 uuid 直接返回且**不调用 `candidates`**：候选集合只影响前缀命中，精确入参的
/// 代价与错误文案由此保持独立。其余形态先 trim，再按大小写敏感的前缀匹配候选
/// （大小写不敏感会把两个不同任务合成一次歧义，而 uuid 是小写十六进制，抄错大小写
/// 该报错而不是猜）。
pub(crate) async fn resolve_task_id<F, Fut>(
    raw: &str,
    scope: TaskIdScope<'_>,
    candidates: F,
) -> Result<TaskId, ToolError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<TaskId>, ToolError>>,
{
    let trimmed = raw.trim();
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        return Ok(TaskId(uuid));
    }
    // 过短的前缀在枚举之前就拒：否则一次调用要扫全空间，而它命中多条的概率极高。
    if trimmed.chars().count() < MIN_PREFIX_CHARS {
        return Err(tool_error(format!(
            "invalid task_id \"{trimmed}\": a task id prefix needs at least {MIN_PREFIX_CHARS} \
             characters; copy the full id verbatim from the {} receipt (e.g. {EXAMPLE_TASK_ID})",
            scope.receipt
        )));
    }

    let mut hits: Vec<TaskId> = candidates()
        .await?
        .into_iter()
        .filter(|id| id.to_string().starts_with(trimmed))
        .collect();
    hits.sort_by(|a, b| a.0.cmp(&b.0));

    match hits.as_slice() {
        [] => Err(tool_error(format!(
            "invalid task_id \"{trimmed}\": no task in {} starts with it; copy the full id \
             verbatim from the {} receipt (e.g. {EXAMPLE_TASK_ID})",
            scope.scope, scope.receipt
        ))),
        [only] => Ok(*only),
        many => {
            let listed = many
                .iter()
                .map(TaskId::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            Err(tool_error(format!(
                "ambiguous task_id \"{trimmed}\": {} matches: {listed}; use more characters of \
                 the full id to pick one",
                many.len()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> TaskIdScope<'static> {
        TaskIdScope {
            receipt: "dispatch_to_workspace",
            scope: "this workspace",
        }
    }

    #[tokio::test]
    async fn a_full_uuid_resolves_without_consulting_candidates() {
        let consulted = std::cell::Cell::new(false);
        let raw = "81176edc-6d80-498e-b33a-bda4903084ac";
        let got = resolve_task_id(raw, scope(), || {
            consulted.set(true);
            async { Ok(Vec::<TaskId>::new()) }
        })
        .await
        .expect("a full id resolves on its own");
        assert_eq!(got.to_string(), raw);
        assert!(
            !consulted.get(),
            "a full id must not pay for, or depend on, the candidate set"
        );
    }
}
