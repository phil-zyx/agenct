use crate::common::*;

#[tokio::test]
async fn implicit_threads_session_resume_and_rolling_compaction_work() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // 1. Register a PC node.
    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "homelab", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    // 2. Dispatch first task -> automatically binds an implicit thread_id.
    let (st, chat1) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node check tmux"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let thread_id = chat1["thread_id"]
        .as_str()
        .expect("implicit thread_id created")
        .to_owned();
    assert!(thread_id.starts_with("thr_"));

    // 3. Node polls work, receives job with thread_id and no session yet, then submits with agent_session_id.
    let poll1 = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(poll1.status(), StatusCode::OK);
    let work1: Value =
        serde_json::from_slice(&poll1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(work1["job"]["thread_id"].as_str(), Some(thread_id.as_str()));
    assert!(work1["job"]["agent_session_id"].is_null());

    let tid1 = work1["job"]["task_id"].as_str().unwrap();
    let lease1 = work1["job"]["lease_token"].as_str().unwrap();
    let rev1 = work1["job"]["task_revision"].as_i64().unwrap();
    let sub1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/node/v1/tasks/{tid1}/submit"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "lease_token": lease1,
                        "request_id": "sub-1",
                        "expected_revision": rev1,
                        "status": "completed",
                        "content": "agy: 3 windows",
                        "agent_session_id": "ses_homelab_999"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub1.status(), StatusCode::OK);

    // 4. Brain routes follow-up into the same implicit thread -> node receives agent_session_id to resume!
    let (st, chat2) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("/node_thread {thread_id} inspect agy pane")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(chat2["thread_id"].as_str(), Some(thread_id.as_str()));

    let poll2 = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let work2: Value =
        serde_json::from_slice(&poll2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(work2["job"]["thread_id"].as_str(), Some(thread_id.as_str()));
    assert_eq!(
        work2["job"]["agent_session_id"].as_str(),
        Some("ses_homelab_999")
    );

    // 5. Rolling context compaction compresses older messages once threshold is exceeded.
    for i in 0..10 {
        let (st, _) = req_json(
            &router,
            "POST",
            "/api/chat",
            Some(&cookie),
            Some(&csrf),
            Some(json!({"message": format!("普通日常对话第 {i} 轮")})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }
    let compacted = agenct_hub::brain::compact_user_context(&hub, "u-alice")
        .await
        .unwrap();
    // Background task might already have compacted; either way rolling_summary & watermark must be populated.
    let (summary, watermark) = hub
        .db
        .read(|conn| agenct_hub::brain::read_compaction_state_sync(conn, "u-alice"))
        .await
        .unwrap();
    assert!(compacted || watermark > 0);
    assert!(summary.contains("已压缩历史摘要"));
    assert!(watermark > 0);

    // 6. Bootstrap exposes threads and PUT/DELETE /api/threads/{id} work cleanly.
    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(boot["threads"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"].as_str() == Some(thread_id.as_str()) && t["has_session"] == true));

    let (st, _) = req_json(
        &router,
        "PUT",
        &format!("/api/threads/{thread_id}"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"status": "archived"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/threads/{thread_id}"),
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn message_pagination_thread_filter_and_fts5_search_work() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let _ = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    hub.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO threads(id, user_id, title, status, summary, turn_count, updated_at)
                 VALUES ('thr_alpha', 'u-alice', '数据库排查', 'active', '', 2, 100)",
                [],
            )?;
            for (idx, (uid, thr, content)) in [
                ("u-alice", Some("thr_alpha"), "请排查数据库内存泄漏问题"),
                ("u-alice", None, "检查 err-502 错误日志"),
                ("u-alice", Some("thr_alpha"), "DB 连接池调优建议"),
                ("u-alice", None, "第四条日常对话"),
                ("u-alice", None, "第五条收尾记录"),
                ("u-bob", None, "数据库内存机密属于Bob"),
            ]
            .into_iter()
            .enumerate()
            {
                conn.execute(
                    "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                     VALUES (?1, ?2, 'user', ?3, 'complete', ?4)",
                    rusqlite::params![uid, thr, content, 1000 + idx as i64],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"memory_md": "- 偏好 DB 参数调优\n- 喜欢先看结论", "avatar_id": "buddy"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(boot["profile"]["avatar_id"], "buddy");
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"avatar_id": "invalid_avatar"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 1. Cursor pagination: page 1 (2 newest), page 2 (next 2), page 3 (last 1).
    let (st, p1) = req_json(
        &router,
        "GET",
        "/api/messages?limit=2",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let m1 = p1["messages"].as_array().unwrap();
    assert_eq!(m1.len(), 2);
    assert_eq!(m1[0]["content"], "第四条日常对话");
    assert_eq!(m1[1]["content"], "第五条收尾记录");
    assert_eq!(p1["has_more"], true);
    let before1 = p1["next_before_id"].as_i64().unwrap();

    let (st, p2) = req_json(
        &router,
        "GET",
        &format!("/api/messages?before_id={before1}&limit=2"),
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let m2 = p2["messages"].as_array().unwrap();
    assert_eq!(m2.len(), 2);
    assert_eq!(m2[0]["content"], "检查 err-502 错误日志");
    assert_eq!(m2[1]["content"], "DB 连接池调优建议");
    assert_eq!(p2["has_more"], true);
    let before2 = p2["next_before_id"].as_i64().unwrap();

    let (st, p3) = req_json(
        &router,
        "GET",
        &format!("/api/messages?before_id={before2}&limit=10"),
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let m3 = p3["messages"].as_array().unwrap();
    assert_eq!(m3.len(), 1);
    assert_eq!(m3[0]["content"], "请排查数据库内存泄漏问题");
    assert_eq!(p3["has_more"], false);

    // 2. Thread filter returns only thr_alpha messages.
    let (st, tf) = req_json(
        &router,
        "GET",
        "/api/messages?thread_id=thr_alpha",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let tm = tf["messages"].as_array().unwrap();
    assert_eq!(tm.len(), 2);
    assert!(tm.iter().all(|m| m["thread_id"] == "thr_alpha"));

    // 3. FTS5 trigram search (>=3 chars), hyphenated term, and <3-char fallback, strictly user-scoped.
    let (st, s_zh) = req_json(
        &router,
        "GET",
        "/api/search?q=%E6%95%B0%E6%8D%AE%E5%BA%93",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s_zh["messages"].as_array().unwrap().len(), 1);
    assert!(s_zh["messages"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("数据库内存泄漏"));

    let (st, s_hyph) = req_json(
        &router,
        "GET",
        "/api/search?q=err-502",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s_hyph["messages"].as_array().unwrap().len(), 1);

    let (st, s_short) = req_json(
        &router,
        "GET",
        "/api/search?q=DB",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s_short["messages"].as_array().unwrap().len(), 1);
    assert_eq!(s_short["memory_matches"].as_array().unwrap().len(), 1);
    assert!(s_short["memory_matches"][0]
        .as_str()
        .unwrap()
        .contains("DB 参数调优"));

    // 4. Both /api/bootstrap and /api/messages expose request_id for client optimistic deduplication.
    let (st, chat_resp) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "check req id", "request_id": "req-dedup-test-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat_resp}");
    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(boot["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["request_id"] == "req-dedup-test-1"));
    let (st, page) = req_json(
        &router,
        "GET",
        "/api/messages?limit=5",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["request_id"] == "req-dedup-test-1"));
}

#[tokio::test]
async fn chat_pinned_thread_id_persists_discussion_and_rejects_foreign_thread() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (st, _) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"name": "pc-1", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Alice starts a topic thread via /node dispatch.
    let (st, chat1) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "/node 排查移动端输入框布局"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let thr_id = chat1["thread_id"].as_str().unwrap().to_owned();

    // 2. Pure follow-up discussion in the pinned thread stays attached to thr_id.
    let (st, chat2) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "为什么窄屏要用双行布局？", "thread_id": thr_id})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat2}");
    assert_eq!(chat2["thread_id"].as_str(), Some(thr_id.as_str()));

    let (msg_count, turns): (i64, i64) = hub
        .db
        .read({
            let tid = thr_id.clone();
            move |conn| {
                let cnt: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE user_id='u-alice' AND thread_id=?1",
                    [&tid],
                    |r| r.get(0),
                )?;
                let tc: i64 = conn.query_row(
                    "SELECT turn_count FROM threads WHERE id=?1 AND user_id='u-alice'",
                    [&tid],
                    |r| r.get(0),
                )?;
                Ok((cnt, tc))
            }
        })
        .await
        .unwrap();
    assert_eq!(msg_count, 4);
    assert_eq!(turns, 2);

    // 3. Cross-user pinned thread_id is rejected (400 BAD_REQUEST).
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"message": "偷窥别人的话题", "thread_id": thr_id})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn thread_update_rename_and_stale_archive_hygiene() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, _) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-1", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node 检查 composer 高度"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let thr_id = chat["thread_id"].as_str().unwrap().to_owned();

    // 1. Rename via PUT /api/threads/{id}.
    let (st, _) = req_json(
        &router,
        "PUT",
        &format!("/api/threads/{thr_id}"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"title": "移动端输入框修复"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 2. Empty update is rejected.
    let (st, _) = req_json(
        &router,
        "PUT",
        &format!("/api/threads/{thr_id}"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 3. Bootstrap reflects updated title and turn_count.
    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let thr_view = boot["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == thr_id)
        .unwrap();
    assert_eq!(thr_view["title"], "移动端输入框修复");
    assert_eq!(thr_view["turn_count"], 1);

    // 4. Stale (>48h) active threads are archived and >10m empty shells are deleted by archive_stale_threads().
    let now = agenct_hub::config::now_unix();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO threads(id, user_id, title, status, summary, turn_count, updated_at)
                 VALUES ('thr_stale', 'u-alice', '陈年旧话题', 'active', 'old', 2, ?1),
                        ('thr_empty', 'u-alice', '空壳线程', 'active', '', 0, ?2)",
                rusqlite::params![now - 49 * 3600, now - 1200],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    agenct_hub::brain::archive_stale_threads(&hub).await;

    let (stale_status, empty_exists, fresh_status): (String, i64, String) = hub
        .db
        .read(move |conn| {
            let st: String =
                conn.query_row("SELECT status FROM threads WHERE id='thr_stale'", [], |r| {
                    r.get(0)
                })?;
            let emp: i64 = conn.query_row(
                "SELECT COUNT(*) FROM threads WHERE id='thr_empty'",
                [],
                |r| r.get(0),
            )?;
            let fr: String =
                conn.query_row("SELECT status FROM threads WHERE id=?1", [&thr_id], |r| {
                    r.get(0)
                })?;
            Ok((st, emp, fr))
        })
        .await
        .unwrap();
    assert_eq!(stale_status, "archived");
    assert_eq!(empty_exists, 0);
    assert_eq!(fresh_status, "active");
}

#[tokio::test]
async fn cron_and_ephemeral_dispatch_do_not_create_noise_threads() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, _) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-1", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 1. One-off dispatch with thread_id="none" creates a task without creating any thread.
    let (st, chat1) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --thread none 检查节点进程快照"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(chat1["thread_id"].is_null());
    assert_eq!(chat1["tasks"].as_array().unwrap().len(), 1);
    assert!(chat1["tasks"][0]["thread_id"].is_null());

    // 2. Headless cron dispatch does not create threads or attach cron report messages to threads.
    let _cron_id = create_due_cron(
        &router,
        &hub,
        &cookie,
        &csrf,
        "/node 每日巡检 homelab 状态",
        "cloud",
    )
    .await;
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );

    let (thr_cnt, cron_thr_msgs, total_tasks): (i64, i64, i64) = hub
        .db
        .read(|conn| {
            let tc: i64 = conn.query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))?;
            let cm: i64 = conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE content LIKE '%[定时汇报]%' AND thread_id IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            let tk: i64 = conn.query_row("SELECT COUNT(*) FROM tasks WHERE thread_id IS NULL", [], |r| r.get(0))?;
            Ok((tc, cm, tk))
        })
        .await
        .unwrap();
    assert_eq!(
        thr_cnt, 0,
        "ephemeral dispatch and cron must not create threads"
    );
    assert_eq!(cron_thr_msgs, 0);
    assert_eq!(total_tasks, 2);
}
