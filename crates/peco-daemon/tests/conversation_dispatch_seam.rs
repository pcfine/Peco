//! 会话模式的注入缝必须在**调用时**解析。
//!
//! 空间句柄由 `open_inner` 一次性构造，被 Hub 缓存复用，此后不再重建；而
//! `ws_id → 已打开实例` 适配层只能更晚存在（它要 Hub 才能构造）。把依赖存在句柄
//! 里就等于给已经存在的句柄留了一个没有 setter 的槽 —— 于是开机即打开的空间
//! 永远报「宿主不支持会话模式」，与「宿主尚未装配完」不可区分。

mod support;

use std::sync::Arc;

use peco_daemon::space::registry::SpaceRegistry;
use support::new_env;

/// 复刻真实启动顺序：宿主 → Hub → 打开空间（模拟 `bootstrap_peco`，句柄被缓存）
/// → 之后才建实例表并注入。
///
/// 变异方法：在 `open_inner` 里构造 `DaemonConversationDispatch`（把依赖存进句柄）
/// → 第一条断言看着还是过，第二条立刻变红（那个句柄上没有实例表）。
#[tokio::test]
async fn a_handle_opened_before_the_registry_still_offers_the_seam() {
    let env = new_env(&["research"]).await;
    let work_dir = env.work_dir("alpha");
    let ws_id = env.resolve(&work_dir, "research").await.expect("索引空间");
    // 早于实例表打开：句柄进 Hub 缓存，之后 `open` 拿回的是同一个实例。
    let handle = env.open(&ws_id).await.expect("空间应能打开");

    assert!(
        env.env.space_registry().is_none(),
        "宿主此时确实还没装上实例表"
    );
    assert!(
        handle.conversation_dispatch().is_none(),
        "装配未完成与「宿主不支持」同形，这正是工具层报 InvalidArgument 的分支"
    );

    let spaces = Arc::new(SpaceRegistry::new(env.hub.clone(), env.env.clone()));
    env.env.attach_space_registry(&spaces);

    // 同一个句柄 —— 不是重新打开一次。
    assert!(
        env.env.space_registry().is_some(),
        "注入之后宿主必须能解析到实例表"
    );
    let dispatch = handle
        .conversation_dispatch()
        .expect("注入之后，早先打开的那个句柄也必须拿到注入缝");
    dispatch
        .admit_task()
        .await
        .expect("装配完成后 task 模式准入必须可用（空空间不构成拒绝）");
}
