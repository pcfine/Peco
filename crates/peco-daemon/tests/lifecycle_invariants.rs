//! 生命周期判定不得读「有没有人看」。
//!
//! 需求边界是「读不到」而不是「记得别读」：关空间的输入里没有观众字段，轮的收尾
//! 也不看订阅者。这条用例是源码级兜底 —— 字段边界挡在类型上，字符串边界挡在这里。

/// 关空间与收尾一轮都不许再出现观看者判据的入口名。
///
/// 检查面覆盖决策本身（`chat/run.rs`、`space/reaper.rs`）与它们唯一能读到订阅者
/// 数的地方（`chat/feed.rs` 的扇出、`chat/active.rs` 的注册表）：只查前者时，
/// 判据可以从这两个文件里被重新引进来。`chat/active.rs` 本来就有「注意力」这个
/// 概念，它指的是「有人接手过这一轮」而不是「此刻有几个订阅者」，故只禁这两个
/// 标识符。
///
/// 断言字符串只写在**本文件**里：写进被检文件会让它自我命中，用例永远绿。
#[test]
fn lifecycle_decisions_never_read_watchers() {
    let sources = [
        ("chat/run.rs", include_str!("../src/chat/run.rs")),
        ("chat/feed.rs", include_str!("../src/chat/feed.rs")),
        ("chat/active.rs", include_str!("../src/chat/active.rs")),
        ("space/reaper.rs", include_str!("../src/space/reaper.rs")),
    ];

    for (file, source) in sources {
        for needle in ["has_subscribers", "receiver_count"] {
            assert!(
                !source.contains(needle),
                "{file} 不得再出现 {needle}：轮与空间的生命周期都不参与「有没有人看」"
            );
        }
    }
}
