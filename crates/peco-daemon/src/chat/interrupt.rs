//! 中断轮成因的改写：core 只会写「用户取消」，而停机与轮级上限都不是用户停的。
//!
//! 两个发起方共用这一份：说法由 daemon 决定，core 不必知道存在停机或上限这回事。
//! 各写一份会让「改哪条、改到什么程度」在两处长出不同口径 —— 一条历史最终读到
//! 什么措辞，取决于它是被谁改的，而不是取决于事实。

use std::sync::Arc;

use model_provider::{Content, InputItem};
use peco_core::session::{AnnotatedMessage, MessageSource, SessionPersister};
use sqlx::SqlitePool;

use crate::db::conversations;
use crate::session_store::SqliteSessionPersister;

/// core 取消路径写进成因与正文的那句旧措辞。
///
/// 改写只认它：成因已经是别的说法（模型故障、迭代超限）说明这一轮不是被取消收的
/// 尾，把那些说法换成调用方给的新原因就是篡改真实的失败原因。
pub(crate) const CANCELLED_LABEL: &str = "cancelled by user";

/// 把**最后一轮**的中断成因从 [`CANCELLED_LABEL`] 改写成 `new_reason`。
///
/// 只动最后一轮：更早的轮次已经结束，它们的成因属于当时的事实。轮次结构与
/// `turn_index` 一律不变 —— 在途检查点是否陈旧全靠后者判定。返回是否真的改了库。
///
/// 调用前提：那一轮的 looper 已经收尾并落盘。早一步调用读到的是旧快照，改写会
/// 落在一个还没有中断标记的轮次上。
pub(crate) async fn relabel_last_interrupted_turn(
    pool: &SqlitePool,
    conversation_id: &str,
    new_reason: &str,
) -> Result<bool, String> {
    let persister = SqliteSessionPersister::new(pool.clone());
    let Some((mut snapshot, meta)) = persister
        .load(conversation_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    let Some(turn) = snapshot.committed_turns.last_mut() else {
        return Ok(false);
    };

    let mut changed = false;
    for message in turn.iter_mut() {
        let MessageSource::InterruptedTurn { reason } = &mut message.source else {
            continue;
        };
        if reason != CANCELLED_LABEL {
            continue;
        }
        *reason = new_reason.to_string();
        retitle_interrupted_text(message, new_reason);
        changed = true;
    }
    if !changed {
        return Ok(false);
    }

    // `save` 整行覆盖描述与创建时间，故两者都得按原值带上：描述取会话标题，
    // 创建时间取快照行里已有的值。
    let description = conversations::find_by_id(pool, conversation_id)
        .await
        .map_err(|e| e.to_string())?
        .map_or(meta.description, |row| row.title);
    persister
        .save(&snapshot, conversation_id, &description, meta.created_at)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// 正文里的旧措辞一并改：只动纯文本，图文混排原样保留。
///
/// 成因串是给机器看的事实，正文是用户直接读到的那句 —— 只改前者，这一轮看起来
/// 仍然是用户自己停的。
fn retitle_interrupted_text(message: &mut AnnotatedMessage, new_reason: &str) {
    let InputItem::Message {
        role,
        content: Content::Text(text),
    } = &*message.message
    else {
        return;
    };
    if !text.contains(CANCELLED_LABEL) {
        return;
    }
    message.message = Arc::new(InputItem::Message {
        role: *role,
        content: Content::Text(text.replace(CANCELLED_LABEL, new_reason)),
    });
}

#[cfg(test)]
mod tests {
    use model_provider::Role;
    use peco_core::session::{MessageId, SessionSnapshot};

    use super::*;

    /// 改写后的成因：与 daemon 的两条调用路径各自传入的值一致。
    const CAP_REASON: &str = "wake turn run limit";

    async fn test_pool() -> (SqlitePool, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}/test.db?mode=rwc", dir.path().display());
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        (pool, dir)
    }

    fn message(
        turn_index: usize,
        role: Role,
        text: &str,
        source: MessageSource,
    ) -> AnnotatedMessage {
        AnnotatedMessage::new(
            MessageId(turn_index as u64),
            turn_index,
            InputItem::Message {
                role,
                content: Content::Text(text.to_string()),
            },
            source,
        )
    }

    fn cancelled_text() -> String {
        format!("[interrupted] this turn was interrupted before completion: {CANCELLED_LABEL}")
    }

    /// 两轮历史：第一轮正常跑完，第二轮被取消（core 写的是 [`CANCELLED_LABEL`]）。
    fn snapshot_with_a_cancelled_last_turn() -> SessionSnapshot {
        SessionSnapshot {
            committed_turns: vec![
                vec![
                    message(0, Role::User, "先问一句", MessageSource::UserInput),
                    message(0, Role::Assistant, "答完了", MessageSource::ModelGeneration),
                ],
                vec![
                    message(1, Role::User, "跑个长任务", MessageSource::UserInput),
                    message(
                        1,
                        Role::Assistant,
                        &cancelled_text(),
                        MessageSource::InterruptedTurn {
                            reason: CANCELLED_LABEL.to_string(),
                        },
                    ),
                ],
            ],
            turn_index: 2,
            ..snapshot_without_turns()
        }
    }

    fn snapshot_without_turns() -> SessionSnapshot {
        SessionSnapshot {
            committed_turns: Vec::new(),
            turn_index: 0,
            total_usage: Default::default(),
            next_message_id: 0,
            pending_inputs: Vec::new(),
            pinned_summary: None,
        }
    }

    async fn persisted(
        pool: &SqlitePool,
        conversation_id: &str,
        snapshot: &SessionSnapshot,
    ) -> SqliteSessionPersister {
        crate::db::conversations::insert(
            pool,
            &crate::db::conversations::CreateConversationParams {
                id: conversation_id.to_string(),
                workspace_id: "ws-1".to_string(),
                agent_id: None,
                agent_name: "master".to_string(),
                title: "长任务会话".to_string(),
            },
        )
        .await
        .unwrap();
        let persister = SqliteSessionPersister::new(pool.clone());
        persister
            .save(snapshot, conversation_id, "旧描述", 1_700_000_000)
            .await
            .unwrap();
        persister
    }

    fn text_of(message: &AnnotatedMessage) -> String {
        match &*message.message {
            InputItem::Message {
                content: Content::Text(text),
                ..
            } => text.clone(),
            other => panic!("夹具必须是纯文本消息，实际 {other:?}"),
        }
    }

    /// 最后一轮的成因串与正文一起改；更早的轮次与轮次结构不动。
    ///
    /// 变异方法：把 `*reason = new_reason...` 去掉 → 「必须报告改过」的断言变红；
    /// 遍历所有轮次 → 第一轮的中断标记也被改写，那条断言变红。
    #[tokio::test]
    async fn relabels_the_last_turn_and_leaves_the_earlier_one_alone() {
        let (pool, _dir) = test_pool().await;
        let mut snapshot = snapshot_with_a_cancelled_last_turn();
        // 第一轮也塞一条中断标记：证明改写不会越界到更早的轮次。
        snapshot.committed_turns[0].push(message(
            0,
            Role::Assistant,
            &cancelled_text(),
            MessageSource::InterruptedTurn {
                reason: CANCELLED_LABEL.to_string(),
            },
        ));
        persisted(&pool, "conv-1", &snapshot).await;

        assert!(
            relabel_last_interrupted_turn(&pool, "conv-1", CAP_REASON)
                .await
                .unwrap(),
            "有可改写的成因串时必须报告改过"
        );

        let reloaded = SqliteSessionPersister::new(pool.clone())
            .load("conv-1")
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(reloaded.committed_turns.len(), 2, "轮数不得变");
        assert_eq!(reloaded.turn_index, 2, "轮次编号不得变");
        assert_eq!(
            reloaded.committed_turns[0].last().unwrap().source,
            MessageSource::InterruptedTurn {
                reason: CANCELLED_LABEL.to_string()
            },
            "更早的轮次不属于这一次收尾，成因不得改写"
        );

        let last_turn = reloaded.committed_turns[1].as_slice();
        assert_eq!(last_turn.len(), 2, "最后一轮的消息条数不得变");
        assert_eq!(
            last_turn.last().unwrap().source,
            MessageSource::InterruptedTurn {
                reason: CAP_REASON.to_string()
            },
            "成因串必须就是调用方给的说法"
        );
        let text = text_of(last_turn.last().unwrap());
        assert!(
            text.contains(CAP_REASON) && !text.contains(CANCELLED_LABEL),
            "正文措辞必须一并改写，实际 {text:?}"
        );
    }

    /// 成因已经是别的说法（不是用户取消）时一个字都不动：换掉它就等于抹掉这一轮
    /// 真实的失败原因。
    #[tokio::test]
    async fn a_turn_interrupted_for_another_reason_is_left_alone() {
        let (pool, _dir) = test_pool().await;
        let mut snapshot = snapshot_with_a_cancelled_last_turn();
        let last = snapshot.committed_turns[1].last_mut().unwrap();
        last.source = MessageSource::InterruptedTurn {
            reason: "model unavailable".to_string(),
        };
        persisted(&pool, "conv-2", &snapshot).await;

        assert!(
            !relabel_last_interrupted_turn(&pool, "conv-2", CAP_REASON)
                .await
                .unwrap(),
            "不是用户取消收的尾，没有可改写的成因"
        );
        let reloaded = SqliteSessionPersister::new(pool.clone())
            .load("conv-2")
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(
            reloaded.committed_turns[1].last().unwrap().source,
            MessageSource::InterruptedTurn {
                reason: "model unavailable".to_string()
            }
        );
    }

    /// 没有快照（会话没落过盘）或根本没有轮次：不动库、不报错。
    #[tokio::test]
    async fn relabel_is_a_no_op_without_a_turn() {
        let (pool, _dir) = test_pool().await;
        assert!(
            !relabel_last_interrupted_turn(&pool, "conv-absent", CAP_REASON)
                .await
                .unwrap(),
            "没有快照的会话不必改写"
        );

        persisted(&pool, "conv-empty", &snapshot_without_turns()).await;
        assert!(
            !relabel_last_interrupted_turn(&pool, "conv-empty", CAP_REASON)
                .await
                .unwrap(),
            "没有轮次就没有可改写的成因串"
        );
    }
}
