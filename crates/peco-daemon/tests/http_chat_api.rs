//! chat / artifact 两条子树的 HTTP 语义：会话按空间隔离、CRUD 往返、
//! 产物落盘根随空间走、SSE 路由在无可用 Agent 时不挂起。
//!
//! 与四个资源模块共用同一套前置：所有 handler 都要求 `LocalUser`，空间选择器
//! 缺失即 400，未打开即 409。

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use peco_core::artifacts::ArtifactDecl;
use peco_daemon::chat::ChatActiveRuns;
use peco_daemon::state::AppState;
use serde_json::{Value, json};
use support::upstream::{self, FakeUpstream, Reply};
use support::{call_in_space, fixture, install_team, new_env};

use axum::http::Method;

/// 建会话的完整路径；`{agent}` 用 `@master` —— 建会话不校验 Agent 是否在盘上
/// （历史可以先于 Agent 存在），这样夹具不必先造一个 agent.md。
fn conversations_uri(agent: &str) -> String {
    format!("/api/chat/{agent}/conversations")
}

/// 建会话的响应必须自报归属空间：前端据此断言列表没有跨空间串数据。
///
/// 变异方法：`create_conversation` 不再写 `workspace_id`（回到按 `user_id` 落行）
/// → 行的 `workspace_id` 为空串，本测试的相等断言变红。
#[tokio::test]
async fn create_conversation_reports_its_workspace() {
    let env = new_env(&["research"]).await;
    let ws_id = env.open_space("alpha", "research").await;

    let created = env
        .post_in(
            &ws_id,
            &conversations_uri("@master"),
            json!({"title": "第一个"}),
        )
        .await;
    assert_eq!(created.status, 201, "body={}", created.body);
    assert_eq!(
        created.body["workspace_id"],
        json!(ws_id),
        "body={}",
        created.body
    );
    assert_eq!(created.body["title"], json!("第一个"));
    assert_eq!(created.body["archived"], json!(false));

    let conv_id = created.body["id"].as_str().expect("响应必须带 id");

    let listed = env.get_in(&ws_id, &conversations_uri("@master")).await;
    assert_eq!(listed.status, 200, "body={}", listed.body);
    let items = listed.body.as_array().expect("列表必须是数组");
    assert_eq!(items.len(), 1, "body={}", listed.body);
    assert_eq!(items[0]["id"], json!(conv_id));
    assert_eq!(items[0]["workspace_id"], json!(ws_id));

    // 改名 + 归档 + 恢复：PATCH 的三个分支都要能命中本空间的会话。
    let renamed = env
        .patch_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}"),
            json!({"title": "改名后"}),
        )
        .await;
    assert_eq!(renamed.status, 200, "body={}", renamed.body);
    assert_eq!(renamed.body["title"], json!("改名后"));

    let archived = env
        .patch_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}"),
            json!({"archive": true}),
        )
        .await;
    assert_eq!(
        archived.body["archived"],
        json!(true),
        "body={}",
        archived.body
    );

    let active_only = env.get_in(&ws_id, &conversations_uri("@master")).await;
    assert!(
        active_only
            .body
            .as_array()
            .expect("列表必须是数组")
            .is_empty(),
        "默认只列活跃会话: {}",
        active_only.body
    );
    let with_archived = env
        .get_in(
            &ws_id,
            &format!("{}?status=all", conversations_uri("@master")),
        )
        .await;
    assert_eq!(
        with_archived.body.as_array().expect("列表必须是数组").len(),
        1,
        "status=all 必须带出已归档会话: {}",
        with_archived.body
    );

    // 删除后彻底消失，消息端点也随之 404。
    let deleted = env
        .delete_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}"),
        )
        .await;
    assert_eq!(deleted.status, 200, "body={}", deleted.body);
    assert_eq!(deleted.body["success"], json!(true));

    let gone = env
        .get_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}/messages"),
        )
        .await;
    assert_eq!(gone.status, 404, "body={}", gone.body);
}

/// 同团队两个空间各建一条会话，彼此的列表与单条读取互不可见。
///
/// 变异方法：`list_conversations` 换回「按 user_id 列」的查询（或去掉
/// `workspace_id` 条件）→ 每个空间都能看到两条，断言变红。
#[tokio::test]
async fn conversations_are_isolated_between_spaces_of_one_team() {
    let env = new_env(&["research"]).await;
    let ws_a = env.open_space("alpha", "research").await;
    let ws_b = env.open_space("beta", "research").await;

    let conv_a = env
        .post_in(&ws_a, &conversations_uri("@master"), json!({"title": "A"}))
        .await;
    let conv_b = env
        .post_in(&ws_b, &conversations_uri("@master"), json!({"title": "B"}))
        .await;
    assert_eq!(conv_a.status, 201, "body={}", conv_a.body);
    assert_eq!(conv_b.status, 201, "body={}", conv_b.body);
    let id_a = conv_a.body["id"].as_str().unwrap().to_string();
    let id_b = conv_b.body["id"].as_str().unwrap().to_string();
    assert_ne!(id_a, id_b);

    let list_a = env.get_in(&ws_a, &conversations_uri("@master")).await;
    let ids_a: Vec<&str> = list_a
        .body
        .as_array()
        .expect("列表必须是数组")
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert_eq!(ids_a, vec![id_a.as_str()], "A 只应看到自己的会话");

    let list_b = env.get_in(&ws_b, &conversations_uri("@master")).await;
    let ids_b: Vec<&str> = list_b
        .body
        .as_array()
        .expect("列表必须是数组")
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert_eq!(ids_b, vec![id_b.as_str()], "B 只应看到自己的会话");

    // 单条读取同理：拿别的空间的会话 id 过来一律 404（不是 403 —— 不泄露存在性）。
    for suffix in ["messages", "session", "artifacts"] {
        let crossed = env
            .get_in(
                &ws_b,
                &format!("/api/chat/@master/conversations/{id_a}/{suffix}"),
            )
            .await;
        assert_eq!(crossed.status, 404, "{suffix} body={}", crossed.body);
    }
}

/// 缺空间选择器 ⇒ 400 `space_required`（chat 与 artifact 两条子树都是强制项）。
///
/// 变异方法：让 `LocalUser` 在两者皆缺时回退到任意已索引空间 → 变成 2xx/404，
/// 本测试的红线就没了。
#[tokio::test]
async fn chat_and_artifact_routes_require_a_space_selector() {
    let env = new_env(&["research"]).await;

    for (method, uri) in [
        (Method::GET, "/api/chat/@master/conversations".to_string()),
        (Method::POST, "/api/chat/@master/conversations".to_string()),
        (Method::GET, "/api/artifacts/art_1/content".to_string()),
        (Method::GET, "/api/artifacts/art_1/download".to_string()),
    ] {
        let reply = call_in_space(&env.router(), method.clone(), &uri, None, None).await;
        assert_eq!(reply.status, 400, "{method} {uri} body={}", reply.body);
        assert_eq!(reply.code(), "space_required", "{method} {uri}");
    }
}

/// 注册是顶替语义，但一个注定失败的请求不该把该会话在途的 run 挤掉。
///
/// 夹具里没有 agent、也没有 provider：请求在装配校验处失败（先自动打开空间，再加载
/// agent）。失败点落在哪一档不重要，判据是注册必须还没发生。
///
/// 变异方法：把注册挪回 `spawn_run` 之前（即 handler 里先 `register` 再校验）⇒
/// 占位 run 的条目被顶替后随失败的那次请求一起 drop，`pause` 变 false、通道收不到
/// 任何命令，两条断言同时变红。
#[tokio::test]
async fn a_failed_stream_request_does_not_supersede_the_running_turn() {
    let env = new_env(&["peco"]).await;
    // 只索引、不打开：打开是发消息的常规前置，agent 装不上才是这里的失败点。
    let dir = env.work_dir("closed_peco");
    let ws_id = env.resolve(&dir, "peco").await.unwrap();
    let created = env
        .post_in(&ws_id, &conversations_uri("@master"), json!({}))
        .await;
    assert_eq!(created.status, 201, "body={}", created.body);
    let conv_id = created.body["id"].as_str().unwrap().to_string();

    // 用户正开着这个会话：这条注册就是那个「在途的 run」。
    let chat_runs = Arc::new(ChatActiveRuns::new());
    let (mut control_rx, _placeholder_guard) = chat_runs.register(&conv_id);
    let router = peco_daemon::http::router(AppState {
        chat_runs: chat_runs.clone(),
        ..env.app_state()
    });

    let reply = call_in_space(
        &router,
        Method::GET,
        &format!("/api/chat/@master/conversations/{conv_id}/stream?message=hi"),
        None,
        Some(&ws_id),
    )
    .await;

    assert_eq!(reply.status, 500, "body={}", reply.body);
    assert_eq!(reply.code(), "provider_unconfigured", "body={}", reply.body);
    assert!(chat_runs.pause(&conv_id), "占位 run 的条目被顶替掉了");
    assert!(
        control_rx.try_recv().is_ok(),
        "控制命令必须仍落到占位 run 的通道"
    );
}

/// 空间已索引但未打开 ⇒ 需要实例的端点 409 `space_not_open`。
///
/// 发消息不在此列：它会先把空间打开（这条断言在下方，成功的形态见
/// `sending_a_message_reopens_a_closed_space`）。
///
/// 变异方法：把 `SpaceRegistry::handle` 改成 `ensure_open`（顺手打开）→ 产物端点
/// 也变 200，第一条断言变红。
#[tokio::test]
async fn chat_routes_need_an_open_space() {
    let env = new_env(&["research"]).await;
    let ws_id = env.open_space("alpha", "research").await;

    let created = env
        .post_in(&ws_id, &conversations_uri("@master"), json!({}))
        .await;
    let conv_id = created.body["id"].as_str().unwrap().to_string();

    let closed = env
        .post(&format!("/api/spaces/{ws_id}/close"), json!({}))
        .await;
    assert_eq!(closed.status, 200, "body={}", closed.body);

    // 摘要与产物列表都要拿实例（前者只读库，后者要 stat 文件）：后者 409。
    let artifacts = env
        .get_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}/artifacts"),
        )
        .await;
    assert_eq!(artifacts.status, 409, "body={}", artifacts.body);
    assert_eq!(
        artifacts.code(),
        "space_not_open",
        "body={}",
        artifacts.body
    );

    // 发消息是唯一会自己打开空间的入口：这一轮随后会因「没有 agent」失败，
    // 但空间必须已经被打开。
    let stream = env
        .get_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}/stream?message=hi"),
        )
        .await;
    assert_ne!(
        stream.code(),
        "space_not_open",
        "发消息必须先自动打开空间，body={}",
        stream.body
    );
    assert!(env.is_open(&ws_id).await, "发消息之后空间必须开着");
}

/// 空间已关闭时发消息：自动打开它、照常跑完，并把 `closed_at` 清回 NULL。
///
/// 这是「HTTP 手打的一轮也算要用这个空间」的行为锁：空闲回收到点关掉的空间，用户
/// 再发一句话就该被打开，而不是收一个 409。副作用是 `last_opened_at` 被刷新 ——
/// 正是想要的：用户动作算一次工作事件，切页面不算。
///
/// 变异方法：删掉 `spawn_run` 的 `ensure_space_open` 前置 → 409 `space_not_open`，
/// 三条断言同时变红。
#[tokio::test]
async fn sending_a_message_reopens_a_closed_space() {
    let upstream = FakeUpstream::start(|request: Value| async move {
        if upstream::model_of(&request) != "master" {
            return Reply::Text(String::new());
        }
        Reply::Text("答完了".to_string())
    })
    .await;
    let env = new_env(&["research"]).await;
    install_team(
        &env,
        "research",
        &upstream,
        &[fixture("@master", "master", &[])],
    );
    let ws_id = env.open_space("alpha", "research").await;

    let created = env
        .post_in(&ws_id, &conversations_uri("@master"), json!({}))
        .await;
    assert_eq!(created.status, 201, "body={}", created.body);
    let conv_id = created.body["id"].as_str().expect("必须带 id").to_string();

    let closed = env
        .post(&format!("/api/spaces/{ws_id}/close"), json!({}))
        .await;
    assert_eq!(closed.status, 200, "body={}", closed.body);
    assert!(!env.is_open(&ws_id).await, "前置：空间必须真的关了");
    let closed_at: Option<String> =
        sqlx::query_scalar("SELECT closed_at FROM workspaces WHERE id = ?")
            .bind(&ws_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert!(closed_at.is_some(), "前置：closed_at 必须已落库");

    let reply = env
        .get_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}/stream?message=hi"),
        )
        .await;
    assert_eq!(reply.status, 200, "body={}", reply.body);
    assert!(env.is_open(&ws_id).await, "发消息必须把空间打开");

    let reopened_at: Option<String> =
        sqlx::query_scalar("SELECT closed_at FROM workspaces WHERE id = ?")
            .bind(&ws_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert!(reopened_at.is_none(), "打开必须把 closed_at 清回 NULL");
}

/// 产物的 `rel_path` 相对各自空间的 work 根：同团队两个空间不共享落盘根。
///
/// 变异方法：落盘根换回全局 `data_dir/work/<user_id>` → 两行的 `rel_path`
/// 相同、且拼出的绝对路径落不进各自的 work 根，前缀断言变红。
#[tokio::test]
async fn artifact_rel_path_is_relative_to_each_space_work_dir() {
    let env = new_env(&["research"]).await;
    let ws_a = env.open_space("alpha", "research").await;
    let ws_b = env.open_space("beta", "research").await;

    let conv_a = env
        .post_in(&ws_a, &conversations_uri("@master"), json!({}))
        .await;
    let conv_b = env
        .post_in(&ws_b, &conversations_uri("@master"), json!({}))
        .await;
    let conv_a_id = conv_a.body["id"].as_str().unwrap().to_string();
    let conv_b_id = conv_b.body["id"].as_str().unwrap().to_string();

    let mut persisted = Vec::new();
    for ws_id in [&ws_a, &ws_b] {
        let handle = env.open(ws_id).await.expect("空间必须已打开");
        let ws = handle.workspace();
        let output = ws.work_dir().output().to_path_buf();
        std::fs::create_dir_all(&output).unwrap();
        let file = output.join("report.txt");
        std::fs::write(&file, b"hello").unwrap();
        persisted.push((ws, file));
    }

    let mut rel_paths = Vec::new();
    for (index, (ws, file)) in persisted.iter().enumerate() {
        let conv_id = if index == 0 { &conv_a_id } else { &conv_b_id };
        let decl = ArtifactDecl {
            path: file.to_string_lossy().into_owned(),
            title: Some("report.txt".into()),
            mime: None,
        };
        let item = peco_daemon::artifact::persist_declaration(
            &env.pool,
            ws.work_dir(),
            conv_id,
            peco_daemon::LOCAL_USER_ID,
            &decl,
        )
        .await
        .expect("落库不得失败")
        .expect("首次声明必须登记成功");

        assert_eq!(item.kind, "document");
        assert_eq!(item.title, "report.txt");
        let row = peco_daemon::db::artifacts::find_by_id_and_user(
            &env.pool,
            &item.id,
            peco_daemon::LOCAL_USER_ID,
        )
        .await
        .unwrap()
        .expect("登记后必须能读回行");
        assert_eq!(row.rel_path, "output/report.txt");
        assert!(
            row.rel_path.starts_with("output/"),
            "产物必须相对 work 根: {}",
            row.rel_path
        );
        let resolved = ws.work_dir().root().join(&row.rel_path);
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(file).unwrap(),
            "rel_path 必须在自己的 work 根下解析回原文件"
        );
        rel_paths.push(resolved);
    }

    let (a, b) = (rel_paths[0].clone(), rel_paths[1].clone());
    assert_ne!(a, b, "两个空间的产物绝对路径不得相同");
    assert!(
        !a.starts_with(Path::new(b.parent().unwrap())),
        "A 的产物的落点是 {}，不该在 B 的目录里",
        a.display()
    );

    // 取流端点必须能把 `rel_path` 解析回本空间的文件：落盘根一旦换成全局目录，
    // 这里就从 200 变成 404。
    let artifact_id = peco_daemon::db::artifacts::list_by_conversation(&env.pool, &conv_a_id)
        .await
        .unwrap()[0]
        .id
        .clone();
    let served = env
        .get_in(&ws_a, &format!("/api/artifacts/{artifact_id}/content"))
        .await;
    assert_eq!(
        served.status, 200,
        "内容端点必须在本空间的 work 根下找到文件: {}",
        served.body
    );
    let crossed_content = env
        .get_in(&ws_b, &format!("/api/artifacts/{artifact_id}/content"))
        .await;
    assert_eq!(
        crossed_content.status, 404,
        "别的空间不得取到本空间的产物: {}",
        crossed_content.body
    );

    // HTTP 面同样按空间过滤：拿 A 的会话 id 走 B 的空间选择器 ⇒ 404。
    let crossed = env
        .get_in(
            &ws_b,
            &format!("/api/chat/@master/conversations/{conv_a_id}/artifacts"),
        )
        .await;
    assert_eq!(crossed.status, 404, "body={}", crossed.body);

    let own = env
        .get_in(
            &ws_a,
            &format!("/api/chat/@master/conversations/{conv_a_id}/artifacts"),
        )
        .await;
    assert_eq!(own.status, 200, "body={}", own.body);
    let items = own.body.as_array().expect("列表必须是数组");
    assert_eq!(items.len(), 1, "body={}", own.body);
    assert_eq!(items[0]["title"], json!("report.txt"));
    assert_eq!(items[0]["available"], json!(true));
    assert!(
        items[0]["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("/api/artifacts/")),
        "取流地址必须指回本模块: {}",
        own.body
    );
}

/// 无可用 provider 时 SSE 路由必须给出确定的失败，而不是挂着不返回。
///
/// 「不挂住」是本测试的主判据：夹具里的 Agent 指向一个 providers.toml 里不存在
/// 的 provider，实例加载即失败，流式请求应在握手前变成 5xx。若将来改成先建流再
/// 报错，响应体里必须出现 `event: error` —— 两种形态都算「明确」，`timeout` 是
/// 唯一的红/绿分界。
///
/// 变异方法：把 handler 里的 Agent 加载挪进 `tokio::spawn`（响应先 200、错误只
/// 打到日志）→ 本测试拿到 200 且体里没有 error 事件，两条断言同时变红。
#[tokio::test]
async fn stream_without_a_usable_provider_fails_fast() {
    let env = new_env(&["research"]).await;
    let ws_id = env.open_space("alpha", "research").await;

    let agent = env
        .post_in(
            &ws_id,
            "/api/agents",
            json!({"name": "reviewer", "provider": "no-such-provider"}),
        )
        .await;
    assert_eq!(agent.status, 201, "body={}", agent.body);

    let conv = env
        .post_in(&ws_id, &conversations_uri("reviewer"), json!({}))
        .await;
    assert_eq!(conv.status, 201, "body={}", conv.body);
    let conv_id = conv.body["id"].as_str().unwrap();

    let uri = format!("/api/chat/reviewer/conversations/{conv_id}/stream?message=hi");
    let reply = tokio::time::timeout(
        Duration::from_secs(10),
        call_in_space(&env.router(), Method::GET, &uri, None, Some(&ws_id)),
    )
    .await
    .expect("流式请求不得挂住");

    if reply.status.is_success() {
        let body = reply.body.to_string();
        assert!(
            body.contains("event: error"),
            "2xx 必须带明确的 error 事件，实际: {body}"
        );
    } else {
        assert!(
            reply.status.is_server_error(),
            "失败必须是 5xx，实际 {} body={}",
            reply.status,
            reply.body
        );
        // 非 `Coded` 变体不带 `code` 字段：类别走 `error`，细分文案在 `details`。
        assert_eq!(
            reply.body["error"],
            json!("internal"),
            "body={}",
            reply.body
        );
        assert!(
            reply.body["details"]
                .as_str()
                .is_some_and(|details| details.contains("no-such-provider")),
            "错误文案要点明是哪个 provider 不可用: {}",
            reply.body
        );
    }
}

// ── 在途注入（steer）────────────────────────────────────────────────────────

/// 注入的空 message 是 400：校验在会话归属之前，不需要夹具先造会话。
#[tokio::test]
async fn steer_rejects_an_empty_message() {
    let env = new_env(&["research"]).await;
    let ws_id = env.open_space("alpha", "research").await;

    let created = env
        .post_in(&ws_id, &conversations_uri("@master"), json!({}))
        .await;
    let conv_id = created.body["id"].as_str().unwrap().to_string();

    let reply = env
        .post_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}/steer"),
            json!({"message": "   "}),
        )
        .await;
    assert_eq!(reply.status, 400, "body={}", reply.body);
    // 未分类的 400 不带 `code`（只有 `Coded` 才追加），类别走 `error`。
    assert_eq!(
        reply.body["error"],
        json!("bad_request"),
        "body={}",
        reply.body
    );
    assert!(
        reply.body["details"]
            .as_str()
            .is_some_and(|details| details.contains("message is required")),
        "body={}",
        reply.body
    );
}

/// 别的空间 / 不存在的会话一律 404（不泄露存在性）。
#[tokio::test]
async fn steer_requires_an_owned_conversation() {
    let env = new_env(&["research"]).await;
    let ws_a = env.open_space("alpha", "research").await;
    let ws_b = env.open_space("beta", "research").await;

    let created = env
        .post_in(&ws_a, &conversations_uri("@master"), json!({}))
        .await;
    let conv_id = created.body["id"].as_str().unwrap().to_string();

    for (ws, id) in [(&ws_a, "no-such-conv"), (&ws_b, conv_id.as_str())] {
        let reply = env
            .post_in(
                ws,
                &format!("/api/chat/@master/conversations/{id}/steer"),
                json!({"message": "插一句"}),
            )
            .await;
        assert_eq!(reply.status, 404, "{ws}/{id} body={}", reply.body);
    }
}

/// 没有在途轮时是 409 `no_running_task` —— 前端按这个 code 回退成普通发送。
///
/// 变异方法：`steer` 返回 `false` 时照样回 200 → 前端会把一段再也不会被模型看到的
/// 输入当成本轮的一部分，断言变红。
#[tokio::test]
async fn steer_without_a_running_turn_is_coded_conflict() {
    let env = new_env(&["research"]).await;
    let ws_id = env.open_space("alpha", "research").await;

    let created = env
        .post_in(&ws_id, &conversations_uri("@master"), json!({}))
        .await;
    let conv_id = created.body["id"].as_str().unwrap().to_string();

    let reply = env
        .post_in(
            &ws_id,
            &format!("/api/chat/@master/conversations/{conv_id}/steer"),
            json!({"message": "插一句"}),
        )
        .await;
    assert_eq!(reply.status, 409, "body={}", reply.body);
    assert_eq!(reply.code(), "no_running_task", "body={}", reply.body);
}

/// 有在途轮：命令落到通道。
///
/// 落库由 run 任务负责（单写者），见 `chat_turn_detach` 的端到端用例 —— 这里用
/// 占位 run（注册表直接登记，真起一轮要 provider）拿不到那条行，也不该由 handler 写。
///
/// 占位 run 与 `a_failed_stream_request_does_not_supersede_the_running_turn` 同一手法。
#[tokio::test]
async fn steer_into_a_running_turn_is_delivered_to_the_control_channel() {
    let env = new_env(&["research"]).await;
    let ws_id = env.open_space("alpha", "research").await;

    let created = env
        .post_in(&ws_id, &conversations_uri("@master"), json!({}))
        .await;
    let conv_id = created.body["id"].as_str().unwrap().to_string();

    let chat_runs = Arc::new(ChatActiveRuns::new());
    let (mut control_rx, _placeholder_guard) = chat_runs.register(&conv_id);
    let router = peco_daemon::http::router(AppState {
        chat_runs: chat_runs.clone(),
        ..env.app_state()
    });

    let reply = call_in_space(
        &router,
        Method::POST,
        &format!("/api/chat/@master/conversations/{conv_id}/steer"),
        Some(json!({"message": "顺便看一下日志"})),
        Some(&ws_id),
    )
    .await;
    assert_eq!(reply.status, 200, "body={}", reply.body);
    assert_eq!(reply.body["success"], json!(true));

    assert!(
        control_rx.try_recv().is_ok(),
        "注入必须落进在途轮的控制通道"
    );
}
