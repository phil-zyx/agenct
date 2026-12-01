use crate::common::*;

#[tokio::test]
async fn agent_loop_feeds_tool_results_back_to_the_model() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // Query tool without a GitLab PAT: the failure is observed by the model in a second step,
    // which writes the final reply (instead of hard-coded string patching).
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/gitlab 最近提交", "request_id": "req-gl"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let reply = chat["reply"].as_str().unwrap();
    assert!(reply.starts_with("已根据工具结果整理"), "{reply}");
    assert!(reply.contains("fetch_gitlab_commits"), "{reply}");
    assert!(reply.contains("未能拉取 GitLab 提交"), "{reply}");
    assert!(chat["tasks"].as_array().unwrap().is_empty());

    // Dispatch with no registered node: failure is fed back too.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node run cargo test"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let reply = chat["reply"].as_str().unwrap();
    assert!(reply.contains("派发失败"), "{reply}");

    // Every assistant reply is linked to its user message; no pending rows remain.
    let rows = message_rows(&hub, "u-alice").await;
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r.2 == "complete"));
    assert_eq!(rows[1].4, Some(rows[0].0));
    assert_eq!(rows[3].4, Some(rows[2].0));
}

#[tokio::test]
async fn failed_turns_are_marked_failed_retryable_and_replay_uses_reply_link() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // LLM failure: user message is kept but marked failed, no assistant reply is stored.
    for _ in 0..2 {
        let (st, _) = req_json(
            &router,
            "POST",
            "/api/chat",
            Some(&cookie),
            Some(&csrf),
            Some(json!({"message": "/stub_fail", "request_id": "req-f"})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_GATEWAY);
    }
    let rows = message_rows(&hub, "u-alice").await;
    assert_eq!(rows.len(), 1, "retry must reuse the failed row");
    assert_eq!(rows[0].1, "user");
    assert_eq!(rows[0].2, "failed");

    // Retrying the same request_id with a working turn revives the same row.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "hello again", "request_id": "req-f"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let reply = chat["reply"].as_str().unwrap().to_owned();
    let rows = message_rows(&hub, "u-alice").await;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].2.as_str(), rows[0].3.as_str()),
        ("complete", "hello again")
    );
    assert_eq!(rows[1].4, Some(rows[0].0));

    // An unrelated assistant message (e.g. a node result) lands afterwards; replay must still
    // return the linked reply, not "the next assistant message".
    hub.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO messages(user_id, role, content, status, created_at)
                 VALUES ('u-alice', 'assistant', 'node result noise', 'complete', 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (st, replay) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "hello again", "request_id": "req-f"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["reply"].as_str().unwrap(), reply);

    // Failed turns never leak into the model's history.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/stub_fail", "request_id": "req-f2"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    assert!(chat["error"].is_string());
    let (_, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    let last = boot["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["status"], "failed");
}

#[tokio::test]
async fn users_configure_their_own_brain_and_vision_models_safely() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, cur) = req_json(
        &router,
        "GET",
        "/api/settings/models",
        Some(&cookie),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(cur["brain"].is_null());
    assert_eq!(cur["server_default"]["brain_model"], "stub");

    // SSRF: private / plain-http / non-chat-completions URLs are rejected.
    for url in [
        "https://10.0.0.11/v1/chat/completions",
        "https://127.0.0.1/v1/chat/completions",
        "http://1.1.1.1/v1/chat/completions",
        "https://1.1.1.1/v1/models",
    ] {
        let (st, err) = req_json(
            &router,
            "PUT",
            "/api/settings/models",
            Some(&cookie),
            Some(&csrf),
            Some(json!({"brain": {"url": url, "model": "m", "api_key": "sk-test-123456789"}})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{url}: {err}");
    }
    // Key is required the first time.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"brain": {"url": "https://1.1.1.1/v1/chat/completions", "model": "m"}})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, saved) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "brain": {"url": "https://1.1.1.1/v1/chat/completions", "model": "qwen-vl-max",
                      "api_key": "sk-secret-abcdef123456", "supports_images": true},
            "vision": {"url": "https://1.1.1.1/v1/chat/completions", "model": "glm-4v", "api_key": "sk-vision-999999999"}
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{saved}");
    assert_eq!(saved["brain"]["model"], "qwen-vl-max");
    assert_eq!(saved["brain"]["supports_images"], true);
    assert_eq!(saved["brain"]["key_preview"], "****3456");
    assert!(
        !saved.to_string().contains("sk-secret"),
        "API key must never be echoed"
    );

    // Updating without a key keeps the stored key.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"brain": {"url": "https://1.1.1.1/v1/chat/completions", "model": "qwen-max"}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let stored = agenct_hub::models::load(&hub, "u-alice").await.unwrap();
    let brain = stored.brain.unwrap();
    assert_eq!(
        (brain.model.as_str(), brain.api_key.as_str()),
        ("qwen-max", "sk-secret-abcdef123456")
    );
    assert!(!brain.supports_images);

    // Clearing falls back to the server default.
    let (st, cleared) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"clear_brain": true, "clear_vision": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(cleared["brain"].is_null() && cleared["vision"].is_null());
    let (st, probe) = req_json(
        &router,
        "POST",
        "/api/settings/models/test",
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(probe["brain"]["ok"], true);
    assert!(probe["vision"].is_null());
}

#[tokio::test]
async fn images_reach_the_brain_inline_via_captions_or_with_an_honest_note() {
    // 1. Text-only brain, no vision model: the brain is told it cannot see the image.
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());
    let att = upload_png(&router, &cookie, &csrf).await;
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("看下这个 ![shot.png](/api/attachments/{att})")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        chat["reply"].as_str().unwrap().contains("没有配置识图模型"),
        "{chat}"
    );

    // 2. Vision model configured: caption is injected and persisted for follow-up turns.
    let mut cfg = test_config("https://git.example.com");
    cfg.vision_llm = Some(LlmConfig::Stub);
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());
    let att = upload_png(&router, &cookie, &csrf).await;
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("看下这个 ![shot.png](/api/attachments/{att})")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        chat["reply"]
            .as_str()
            .unwrap()
            .contains("connection refused"),
        "{chat}"
    );
    let context: String = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT context FROM messages WHERE role='user' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(context.contains("【图片 shot.png 内容"), "{context}");

    // 3. Image-capable brain: images are sent inline, no captioning.
    let mut cfg = test_config("https://git.example.com");
    cfg.llm_supports_images = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());
    let att = upload_png(&router, &cookie, &csrf).await;
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("![shot.png](/api/attachments/{att})")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        chat["reply"]
            .as_str()
            .unwrap()
            .starts_with("（看到 1 张图片）"),
        "{chat}"
    );
}

#[tokio::test]
async fn native_tool_calling_and_streaming_work() {
    let mock_calls = Arc::new(AtomicUsize::new(0));
    let mock_calls_stream = mock_calls.clone();
    let mock_app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let calls = mock_calls_stream.clone();
                async move {
                    let step = calls.fetch_add(1, Ordering::SeqCst);
                    if step == 0 {
                        assert_eq!(body["stream"], true);
                        assert!(body["tools"].is_array());
                        let chunks = vec![
                            Ok::<_, std::convert::Infallible>(
                                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_mem_1\",\"type\":\"function\",\"function\":{\"name\":\"update_memory\",\"arguments\":\"{\\\"memory_ap\"}}]}}]}\n\n".to_owned(),
                            ),
                            Ok(
                                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"pend\\\":\\\"偏爱简洁直接的汇报\\\"}\"}},{\"index\":1,\"id\":\"call_gl_1\",\"type\":\"function\",\"function\":{\"name\":\"fetch_gitlab_commits\",\"arguments\":\"{}\"}}]}}]}\n\n".to_owned(),
                            ),
                            Ok("data: [DONE]\n\n".to_owned()),
                        ];
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from_stream(futures_util::stream::iter(chunks)))
                            .unwrap()
                    } else {
                        let msgs = body["messages"].as_array().unwrap();
                        assert!(msgs
                            .iter()
                            .any(|m| m["role"] == "assistant" && m["tool_calls"].is_array()));
                        assert!(msgs
                            .iter()
                            .any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_gl_1"));
                        let chunks = vec![
                            Ok::<_, std::convert::Infallible>(
                                "data: {\"choices\":[{\"delta\":{\"content\":\"<thi\"}}]}\n\n"
                                    .to_owned(),
                            ),
                            Ok(
                                "data: {\"choices\":[{\"delta\":{\"content\":\"nk>hidden\"}}]}\n\n"
                                    .to_owned(),
                            ),
                            Ok(
                                "data: {\"choices\":[{\"delta\":{\"content\":\" reasoning</think>已更新记忆并\"}}]}\n\n"
                                    .to_owned(),
                            ),
                            Ok(
                                "data: {\"choices\":[{\"delta\":{\"content\":\"完成汇总！\"}}]}\n\n"
                                    .to_owned(),
                            ),
                            Ok("data: [DONE]\n\n".to_owned()),
                        ];
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from_stream(futures_util::stream::iter(chunks)))
                            .unwrap()
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    cfg.llm = LlmConfig::OpenAi {
        url: format!("http://127.0.0.1:{}/v1/chat/completions", addr.port()),
        api_key: "sk-mock-123456".into(),
        model: "gpt-test".into(),
    };
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let mut rx = hub.events.subscribe("u-alice");
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "记住我偏爱简洁直接的汇报，并查下提交"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat}");
    assert_eq!(chat["reply"], "已更新记忆并完成汇总！");
    assert_eq!(mock_calls.load(Ordering::SeqCst), 2);

    let mut streamed = String::new();
    let mut deltas = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if ev.kind == "delta" {
            let v: Value = serde_json::from_str(&ev.data).unwrap();
            if let Some(txt) = v["text"].as_str() {
                streamed.push_str(txt);
            }
            deltas.push(v);
        }
    }
    assert!(!deltas.is_empty(), "expected streaming delta events");
    assert!(!streamed.contains("hidden") && !streamed.contains("<think>"));
    assert_eq!(streamed, "已更新记忆并完成汇总！");
    assert_eq!(deltas.last().unwrap()["done"], true);

    let memory: String = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT memory_md FROM agent_profiles WHERE user_id='u-alice'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(memory.contains("偏爱简洁直接的汇报"), "{memory}");

    server.abort();
}

#[tokio::test]
async fn async_task_callback_feeds_node_result_back_to_brain_with_depth_cap() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-cb", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node_cb 验收测试结果并更新记忆 :: run tests"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let (on_cb, cb_depth): (String, i64) = hub
        .db
        .read({
            let tid = task_id.clone();
            move |conn| {
                Ok(conn.query_row(
                    "SELECT on_complete, callback_depth FROM tasks WHERE id = ?1",
                    [&tid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            }
        })
        .await
        .unwrap();
    assert_eq!(on_cb, "验收测试结果并更新记忆");
    assert_eq!(cb_depth, 0);

    let poll = router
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
    let work_json: Value =
        serde_json::from_slice(&poll.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let lease = work_json["job"]["lease_token"].as_str().unwrap();
    let rev = work_json["job"]["task_revision"].as_i64().unwrap();

    let mut rx = hub.events.subscribe("u-alice");
    let sub = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/node/v1/tasks/{task_id}/submit"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "lease_token": lease,
                        "request_id": "sub-cb-1",
                        "expected_revision": rev,
                        "status": "completed",
                        "content": "All 25 tests passed."
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub.status(), StatusCode::OK);

    // Wait for async brain callback completion event.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let ev = rx.recv().await.unwrap();
            if ev.kind == "message" && ev.data.contains("\"callback\":true") {
                break;
            }
        }
    })
    .await
    .expect("async task callback should emit message event");

    let (msgs, memory_md, audit_cnt, saved_result): (Vec<String>, String, i64, Option<String>) =
        hub.db
            .read({
                let tid = task_id.clone();
                move |conn| {
                    let mut ms = conn.prepare(
                        "SELECT content FROM messages WHERE user_id='u-alice' ORDER BY id",
                    )?;
                    let msgs = ms
                        .query_map([], |r| r.get(0))?
                        .collect::<rusqlite::Result<Vec<String>>>()?;
                    let memory_md: String = conn.query_row(
                        "SELECT memory_md FROM agent_profiles WHERE user_id='u-alice'",
                        [],
                        |r| r.get(0),
                    )?;
                    let audit_cnt: i64 = conn.query_row(
                        "SELECT count(*) FROM audit_logs WHERE user_id='u-alice' AND action='task_callback' AND status='ok'",
                        [],
                        |r| r.get(0),
                    )?;
                    let saved_result: Option<String> = conn.query_row(
                        "SELECT result FROM tasks WHERE id=?1",
                        [&tid],
                        |r| r.get(0),
                    )?;
                    Ok((msgs, memory_md, audit_cnt, saved_result))
                }
            })
            .await
            .unwrap();

    assert_eq!(saved_result.as_deref(), Some("All 25 tests passed."));
    assert!(msgs.iter().any(
        |m| m.contains("**[自动跟进 · run tests]**") && m.contains("已验收节点结果并完成跟进")
    ));
    // Tasks with `on_complete` must not spam chat with a duplicate raw node essay alongside the callback digest.
    assert!(!msgs.iter().any(|m| m.starts_with("**[节点 ")));
    assert!(memory_md.contains("自动跟进事项：节点已返回结果并完成验收"));
    assert_eq!(audit_cnt, 1);

    // Evidence attachment links from node output are preserved inside the concise callback message.
    agenct_hub::brain::run_task_callback(
        hub.clone(),
        "u-alice".into(),
        task_id.clone(),
        "capture ui".into(),
        "pc-cb".into(),
        "done".into(),
        "Captured.\n\n![ev](/api/attachments/att_0123456789abcdef0123456789abcdef)".into(),
        "总结截图结论".into(),
        None,
        0,
        None,
        None,
    )
    .await;
    let att_msg: String = hub
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT content FROM messages WHERE user_id='u-alice' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(att_msg.contains("**[自动跟进 · capture ui]**"));
    assert!(att_msg.contains("![ev](/api/attachments/att_0123456789abcdef0123456789abcdef)"));

    // Depth cap: running callback at MAX_CALLBACK_DEPTH must be a no-op.
    let before_msgs: i64 = hub
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM messages WHERE user_id='u-alice'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    agenct_hub::brain::run_task_callback(
        hub.clone(),
        "u-alice".into(),
        task_id,
        "run tests".into(),
        "pc-cb".into(),
        "done".into(),
        "ok".into(),
        "再触发".into(),
        None,
        agenct_hub::brain::MAX_CALLBACK_DEPTH,
        None,
        None,
    )
    .await;
    let after_msgs: i64 = hub
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM messages WHERE user_id='u-alice'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(after_msgs, before_msgs);

    // Callback failure fallback: if the brain LLM fails during callback, post the raw node output instead of dropping it.
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let mut err_cfg = test_config("https://git.example.com");
    err_cfg.allow_private_outbound = true;
    let err_hub = Hub::open(err_cfg).unwrap();
    let (err_c, err_csrf) = seed_user(&err_hub, "u-alice", "alice", "Alice", true).await;
    let err_router = app(err_hub.clone());
    let (st, _) = req_json(
        &err_router,
        "PUT",
        "/api/settings/models",
        Some(&err_c),
        Some(&err_csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{dead_addr}/v1/chat/completions"),
                "model": "broken-brain",
                "api_key": "sk-broken"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    agenct_hub::brain::run_task_callback(
        err_hub.clone(),
        "u-alice".into(),
        "tsk_fb".into(),
        "fallback task".into(),
        "pc-cb (codex)".into(),
        "done".into(),
        "RAW_NODE_RESULT_SAFE".into(),
        "总结".into(),
        None,
        0,
        None,
        None,
    )
    .await;
    let fb_msg: String = err_hub
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT content FROM messages WHERE user_id='u-alice' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(fb_msg.contains("**[节点 pc-cb (codex) · fallback task]**"));
    assert!(fb_msg.contains("RAW_NODE_RESULT_SAFE"));
}

#[tokio::test]
async fn chat_turn_completes_when_caller_future_is_dropped() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(160)).await;
            let body = serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "后台继续完成后持久化成功"
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.llm = LlmConfig::OpenAi {
        url: format!("http://{addr}/v1/chat/completions"),
        api_key: "test".into(),
        model: "mock".into(),
    };
    let hub = Hub::open(cfg).unwrap();
    let _ = seed_user(&hub, "u-alice", "alice", "Alice", true).await;

    // Simulate HTTP client aborting after 40ms while the mock LLM responds at 160ms.
    let timed = tokio::time::timeout(
        Duration::from_millis(40),
        agenct_hub::brain::run_turn(
            &hub,
            "u-alice",
            "hello detached",
            Some("req-detach-1"),
            None,
        ),
    )
    .await;
    assert!(timed.is_err(), "caller must drop before mock LLM replies");

    let mut completed_msg: Option<(i64, String)> = None;
    for _ in 0..80 {
        let row: Option<(i64, String)> = hub
            .db
            .read(|conn| {
                Ok(rusqlite::OptionalExtension::optional(conn.query_row(
                    "SELECT id, status FROM messages WHERE user_id='u-alice' AND request_id='req-detach-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                ))?)
            })
            .await
            .unwrap();
        if let Some((mid, status)) = row {
            if status == "complete" {
                completed_msg = Some((mid, status));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let (user_msg_id, status) = completed_msg.expect("detached turn must complete in background");
    assert_eq!(status, "complete");

    let reply: String = hub
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT content FROM messages WHERE user_id='u-alice' AND reply_to=?1 AND role='assistant'",
                [user_msg_id],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(reply, "后台继续完成后持久化成功");

    // Replaying the same request_id returns the persisted reply instead of 409 Conflict.
    let replay = agenct_hub::brain::run_turn(
        &hub,
        "u-alice",
        "hello detached",
        Some("req-detach-1"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["reply"], "后台继续完成后持久化成功");

    let _ = server.await;
}

#[tokio::test]
async fn chat_turn_marks_failed_on_upstream_error_and_allows_retry() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let _ = seed_user(&hub, "u-alice", "alice", "Alice", true).await;

    let err = agenct_hub::brain::run_turn(
        &hub,
        "u-alice",
        "/stub_fail",
        Some("req-fail-retry-1"),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_GATEWAY);

    let status: String = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT status FROM messages WHERE user_id='u-alice' AND request_id='req-fail-retry-1'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(status, "failed");

    let ok = agenct_hub::brain::run_turn(
        &hub,
        "u-alice",
        "retry works now",
        Some("req-fail-retry-1"),
        None,
    )
    .await
    .unwrap();
    assert!(ok["reply"].as_str().is_some_and(|s| !s.is_empty()));

    let status_after: String = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT status FROM messages WHERE user_id='u-alice' AND request_id='req-fail-retry-1'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(status_after, "complete");
}

#[tokio::test]
async fn chat_endpoint_returns_202_immediately_and_delivers_via_sse() {
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let body = serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "202 真异步 SSE 交付成功"
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.llm = LlmConfig::OpenAi {
        url: format!("http://{addr}/v1/chat/completions"),
        api_key: "test".into(),
        model: "mock".into(),
    };
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());
    let mut sse_rx = hub.events.subscribe("u-alice");

    let started = Instant::now();
    let (st, acc) = req_json_raw(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "async ping", "request_id": "req-async-202"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{acc}");
    assert!(
        started.elapsed() < Duration::from_millis(150),
        "/api/chat should return 202 immediately without waiting for 200ms LLM"
    );
    assert_eq!(acc["status"], "accepted");
    assert_eq!(acc["request_id"], "req-async-202");
    let msg_id = acc["message_id"].as_i64().unwrap();
    assert!(msg_id > 0);

    // Same request_id while in-flight rejects with 409; concurrent turn also rejects with 409.
    let (st_dup, _) = req_json_raw(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "async ping", "request_id": "req-async-202"})),
    )
    .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);

    let (st_other, _) = req_json_raw(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "concurrent msg", "request_id": "req-async-concurrent"})),
    )
    .await;
    assert_eq!(st_other, StatusCode::CONFLICT);

    // Wait for SSE completion event.
    let mut saw_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), sse_rx.recv()).await {
            if ev.kind == "message" {
                let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                if data["done"] == true && data["message_id"] == msg_id {
                    assert_eq!(data["request_id"], "req-async-202");
                    saw_done = true;
                    break;
                }
            }
        }
    }
    assert!(saw_done, "must emit SSE message done event with message_id");

    let (bst, boot) =
        req_json_raw(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(bst, StatusCode::OK);
    let msgs = boot["messages"].as_array().unwrap();
    let u_row = msgs
        .iter()
        .find(|m| m["id"].as_i64() == Some(msg_id))
        .unwrap();
    assert_eq!(u_row["status"], "complete");
    let a_row = msgs
        .iter()
        .find(|m| m["role"] == "assistant" && m["reply_to"].as_i64() == Some(msg_id))
        .unwrap();
    assert_eq!(a_row["content"], "202 真异步 SSE 交付成功");

    // Replaying the same request_id returns 200 OK with cached reply.
    let (st_replay, replay) = req_json_raw(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "async ping", "request_id": "req-async-202"})),
    )
    .await;
    assert_eq!(st_replay, StatusCode::OK);
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["reply"], "202 真异步 SSE 交付成功");

    let _ = server.await;
}

#[tokio::test]
async fn chat_endpoint_async_failure_emits_sse_error_and_marks_failed() {
    use std::time::Duration;

    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());
    let mut sse_rx = hub.events.subscribe("u-alice");

    let (st, acc) = req_json_raw(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/stub_fail", "request_id": "req-async-fail"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{acc}");
    let msg_id = acc["message_id"].as_i64().unwrap();

    let mut failed_err: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), sse_rx.recv()).await {
            if ev.kind == "message" {
                let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                if data["failed"] == true && data["message_id"] == msg_id {
                    assert_eq!(data["request_id"], "req-async-fail");
                    failed_err = data["error"].as_str().map(str::to_owned);
                    break;
                }
            }
        }
    }
    let err_str = failed_err.expect("must emit SSE message failed event");
    assert!(!err_str.is_empty());

    let db_status: String = hub
        .db
        .read(move |conn| {
            Ok(
                conn.query_row("SELECT status FROM messages WHERE id = ?1", [msg_id], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(db_status, "failed");
}
