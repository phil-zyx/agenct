use crate::common::*;

#[test]
fn cron_retry_backoff_is_exponential_and_capped() {
    use agenct_hub::automation::retry_delay_secs;
    assert_eq!(retry_delay_secs(1), 60);
    assert_eq!(retry_delay_secs(2), 120);
    assert_eq!(retry_delay_secs(3), 240);
    assert_eq!(retry_delay_secs(10), 1800);
}

#[tokio::test]
async fn cloud_cron_runs_through_agent_loop_with_restricted_tools() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // No keyword routing: the brain calls fetch_gitlab_commits and reports on the real result.
    let gl = create_due_cron(
        &router,
        &hub,
        &cookie,
        &csrf,
        "/gitlab 每日提交汇总",
        "cloud",
    )
    .await;
    // A cron must not be able to create more crons.
    let sneaky = create_due_cron(&router, &hub, &cookie, &csrf, "/cron 再建一个", "cloud").await;

    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        2
    );
    // Already ran: nothing is due right after.
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        0
    );

    for id in [&gl, &sneaky] {
        let row = cron_row(&hub, id).await;
        assert_eq!(row.last_status, "ok", "{row:?}");
        assert_eq!(row.fail_count, 0);
    }
    let rows = message_rows(&hub, "u-alice").await;
    assert!(
        rows.iter().all(|r| r.1 == "assistant"),
        "cron must not fake user messages"
    );
    let gl_report = rows
        .iter()
        .find(|r| r.3.contains("每日提交汇总"))
        .expect("gitlab report");
    assert!(gl_report.3.starts_with("**[定时汇报]**"));
    assert!(
        gl_report.3.contains("已根据工具结果整理"),
        "{}",
        gl_report.3
    );
    assert!(gl_report.3.contains("fetch_gitlab_commits"));
    let sneaky_report = rows.iter().find(|r| r.3.contains("再建一个")).unwrap();
    assert!(
        sneaky_report.3.contains("manage_cron"),
        "{}",
        sneaky_report.3
    );

    let crons: i64 = hub
        .db
        .read(|conn| Ok(conn.query_row("SELECT count(*) FROM cron_jobs", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(crons, 2, "blocked manage_cron must not add a cron");
}

#[tokio::test]
async fn failing_crons_back_off_retry_and_give_up_once() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let id = create_due_cron(&router, &hub, &cookie, &csrf, "/stub_fail", "cloud").await;
    let before = agenct_hub::config::now_unix();
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );
    let row = cron_row(&hub, &id).await;
    assert_eq!((row.last_status.as_str(), row.fail_count), ("failed", 1));
    assert!(!row.last_error.is_empty());
    let retry_at = row.next_retry_at.expect("retry scheduled");
    assert!(retry_at >= before + 60 && retry_at <= before + 62);

    // Not due again until the backoff elapses.
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        0
    );

    for expected in 2..=4 {
        force_retry_now(&hub, &id).await;
        assert_eq!(
            agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
            1
        );
        assert_eq!(cron_row(&hub, &id).await.fail_count, expected);
    }
    let row = cron_row(&hub, &id).await;
    assert_eq!(row.next_retry_at, None, "retries exhausted");
    let give_ups = message_rows(&hub, "u-alice")
        .await
        .into_iter()
        .filter(|r| r.3.starts_with("**[定时任务失败]**"))
        .count();
    assert_eq!(give_ups, 1);

    // Node-targeted cron with no registered node fails (and is retried) instead of silently vanishing.
    let node_cron = create_due_cron(&router, &hub, &cookie, &csrf, "跑一下备份", "auto").await;
    agenct_hub::automation::run_due_crons(&hub).await.unwrap();
    let row = cron_row(&hub, &node_cron).await;
    assert_eq!(row.last_status, "failed");
    assert!(row.last_error.contains("没有可用的执行节点"), "{row:?}");
    assert!(row.next_retry_at.is_some());
}

#[tokio::test]
async fn domain_write_services_unify_http_and_brain_tools() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let step = Arc::new(AtomicUsize::new(0));
    let seen_tool_obs = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let step_c = step.clone();
    let obs_c = seen_tool_obs.clone();

    let mock_app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let step = step_c.clone();
            let obs = obs_c.clone();
            async move {
                let idx = step.fetch_add(1, Ordering::SeqCst);
                if idx == 1 {
                    if let Some(msgs) = body["messages"].as_array() {
                        let mut guard = obs.lock().await;
                        for m in msgs {
                            if m["role"] == "tool" {
                                if let Some(c) = m["content"].as_str() {
                                    guard.push(c.to_owned());
                                }
                            }
                        }
                    }
                }
                let chunks: Vec<std::result::Result<String, std::convert::Infallible>> = if idx == 0
                {
                    let calls = json!([
                        {
                            "index": 0,
                            "id": "c_bad_cron",
                            "type": "function",
                            "function": {
                                "name": "manage_cron",
                                "arguments": "{\"action\":\"add\",\"daily_time_cst\":\"25:99\",\"instruction\":\"invalid daily\"}"
                            }
                        },
                        {
                            "index": 1,
                            "id": "c_bad_del",
                            "type": "function",
                            "function": {
                                "name": "manage_cron",
                                "arguments": "{\"action\":\"delete\",\"cron_id\":\"crn_missing\"}"
                            }
                        },
                        {
                            "index": 2,
                            "id": "c_bad_rule",
                            "type": "function",
                            "function": {
                                "name": "manage_rule",
                                "arguments": "{\"action\":\"add\",\"keyword\":\"   \",\"node_id\":\"cloud\"}"
                            }
                        },
                        {
                            "index": 3,
                            "id": "c_ok_cron",
                            "type": "function",
                            "function": {
                                "name": "manage_cron",
                                "arguments": "{\"action\":\"add\",\"daily_time_cst\":\"09:30\",\"instruction\":\"每日巡检\",\"target\":\"  \"}"
                            }
                        },
                        {
                            "index": 4,
                            "id": "c_ok_rule",
                            "type": "function",
                            "function": {
                                "name": "manage_rule",
                                "arguments": "{\"action\":\"add\",\"keyword\":\"deploy\",\"node_id\":\"  \"}"
                            }
                        },
                        {
                            "index": 5,
                            "id": "c_ok_mem",
                            "type": "function",
                            "function": {
                                "name": "update_memory",
                                "arguments": "{\"memory_append\":\"默认用中文汇报\"}"
                            }
                        }
                    ]);
                    vec![
                        Ok(format!(
                            "data: {}\n\n",
                            json!({"choices": [{"delta": {"tool_calls": calls}}]})
                        )),
                        Ok("data: [DONE]\n\n".to_owned()),
                    ]
                } else {
                    vec![
                        Ok("data: {\"choices\":[{\"delta\":{\"content\":\"已完成校验与更新。\"}}]}\n\n".to_owned()),
                        Ok("data: [DONE]\n\n".to_owned()),
                    ]
                };
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                    .body(axum::body::Body::from_stream(futures_util::stream::iter(chunks)))
                    .unwrap()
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

    // 1. HTTP profile strict validation & SSE event.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "   "})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"avatar_id": "not-an-avatar"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, prof) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "Muse"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{prof}");
    assert_eq!(prof["name"], "Muse");

    // 2. HTTP cron & rule create/delete emit "automation" SSE events.
    let (st, cron) = req_json(
        &router,
        "POST",
        "/api/automation/crons",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"daily_time_cst": "08:00", "instruction": "早报", "target": "   "})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cron}");
    assert_eq!(cron["target"], "cloud");
    let cron_id = cron["id"].as_str().unwrap().to_owned();

    let (st, rule) = req_json(
        &router,
        "POST",
        "/api/automation/rules",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"keyword": "ci", "target_node_id": "   "})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rule}");
    assert_eq!(rule["target_node_id"], "cloud");
    let rule_id = rule["id"].as_str().unwrap().to_owned();

    let (st, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/automation/crons/{cron_id}"),
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/automation/rules/{rule_id}"),
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let mut brain_events = 0;
    let mut auto_events = 0;
    while let Ok(ev) = rx.try_recv() {
        if ev.kind == "brain" {
            brain_events += 1;
        } else if ev.kind == "automation" {
            auto_events += 1;
        }
    }
    assert_eq!(brain_events, 1, "HTTP profile update must emit brain SSE");
    assert_eq!(
        auto_events, 4,
        "HTTP cron/rule create+delete must emit 4 automation SSE events"
    );

    // 3. Brain tools share the exact same validators & write services as HTTP.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "测试定时任务、规则与记忆统一写服务"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat}");
    assert_eq!(chat["reply"], "已完成校验与更新。");

    let obs = seen_tool_obs.lock().await;
    assert!(
        obs.iter()
            .any(|s| s.contains("daily_time_cst must be HH:MM")),
        "invalid daily_time_cst via tool must fail: {obs:?}"
    );
    assert!(
        obs.iter().any(|s| s.contains("删除定时任务失败")),
        "deleting missing cron via tool must fail: {obs:?}"
    );
    assert!(
        obs.iter()
            .any(|s| s.contains("keyword must be 1..64 bytes")),
        "empty rule keyword via tool must fail: {obs:?}"
    );

    struct DbSnapshot {
        crons: Vec<(String, String)>,
        rules: Vec<(String, String)>,
        memory_md: String,
        audit_cnt: i64,
    }
    let snap: DbSnapshot = hub
        .db
        .read(|conn| {
            let mut st_c = conn
                .prepare("SELECT instruction, target FROM cron_jobs WHERE user_id = 'u-alice'")?;
            let crons = st_c
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut st_r = conn.prepare(
                "SELECT keyword, target_node_id FROM automation_rules WHERE user_id = 'u-alice'",
            )?;
            let rules = st_r
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let memory_md: String = conn.query_row(
                "SELECT memory_md FROM agent_profiles WHERE user_id = 'u-alice'",
                [],
                |r| r.get(0),
            )?;
            let audit_cnt: i64 = conn.query_row(
                "SELECT count(*) FROM audit_logs WHERE user_id = 'u-alice' AND action = 'update_memory'",
                [],
                |r| r.get(0),
            )?;
            Ok(DbSnapshot {
                crons,
                rules,
                memory_md,
                audit_cnt,
            })
        })
        .await
        .unwrap();

    assert_eq!(
        snap.crons,
        vec![("每日巡检".to_owned(), "cloud".to_owned())]
    );
    assert_eq!(snap.rules, vec![("deploy".to_owned(), "cloud".to_owned())]);
    assert!(
        snap.memory_md.contains("- 默认用中文汇报"),
        "{}",
        snap.memory_md
    );
    assert_eq!(snap.audit_cnt, 1);

    server.abort();
}

#[tokio::test]
async fn cron_failure_retry_counter_and_recovery_reset() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // Target a specific node id that does not exist yet so runs fail deterministically.
    let cron_id = create_due_cron(&router, &hub, &cookie, &csrf, "巡检节点健康", "cron-node").await;

    // Failure 1 and 2 increment fail_count and schedule backoff retries.
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );
    let r1 = cron_row(&hub, &cron_id).await;
    assert_eq!(r1.last_status, "failed");
    assert_eq!(r1.fail_count, 1);
    assert!(r1.next_retry_at.is_some());

    force_retry_now(&hub, &cron_id).await;
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );
    let r2 = cron_row(&hub, &cron_id).await;
    assert_eq!(r2.fail_count, 2);
    assert!(r2.next_retry_at.is_some());

    // Register the targeted node so the next retry succeeds and resets fail_count to 0.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "cron-node", "name": "Cron Node", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    force_retry_now(&hub, &cron_id).await;
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );
    let recovered = cron_row(&hub, &cron_id).await;
    assert_eq!(recovered.last_status, "ok");
    assert_eq!(recovered.last_error, "");
    assert_eq!(recovered.fail_count, 0);
    assert!(recovered.next_retry_at.is_none());

    // Remove the node and drive consecutive failures past CRON_MAX_RETRIES (3):
    // retries stop after attempt 4 (fail_count=4) and only one give-up message is emitted.
    let (st_del, _) = req_json(
        &router,
        "DELETE",
        "/api/nodes/cron-node",
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st_del, StatusCode::OK);

    let cid = cron_id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE cron_jobs SET last_run_at = 1, next_retry_at = NULL WHERE id = ?1",
                [&cid],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    for expected_fail in 1..=5 {
        if expected_fail > 1 && expected_fail <= 4 {
            force_retry_now(&hub, &cron_id).await;
        } else if expected_fail == 5 {
            let cid5 = cron_id.clone();
            hub.db
                .write(move |conn| {
                    conn.execute(
                        "UPDATE cron_jobs SET last_run_at = 1 WHERE id = ?1",
                        [&cid5],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        assert_eq!(
            agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
            1
        );
        let row = cron_row(&hub, &cron_id).await;
        assert_eq!(row.fail_count, expected_fail);
        if expected_fail <= 3 {
            assert!(row.next_retry_at.is_some());
        } else {
            assert!(row.next_retry_at.is_none());
        }
    }

    let alerts: Vec<_> = message_rows(&hub, "u-alice")
        .await
        .into_iter()
        .filter(|(_, _, _, content, _)| content.contains("[定时任务失败]"))
        .collect();
    assert_eq!(alerts.len(), 1);
}

#[tokio::test]
async fn task_retry_revision_counter_and_state_guards() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "retry-node", "name": "Retry Node", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    let (task_id, _) = hub
        .db
        .write(|conn| {
            agenct_hub::nodes::create_task_and_enqueue_sync(
                conn,
                "u-alice",
                "u-alice",
                "retry-node",
                "flaky-job",
                "run flaky script",
                "manual",
            )
        })
        .await
        .unwrap();

    // Claim attempt 1 (revision 1).
    let (st_w1, w1) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_w1, StatusCode::OK);
    assert_eq!(w1["job"]["task_revision"], 1);
    let lease1 = w1["job"]["lease_token"].as_str().unwrap().to_owned();

    // Cannot retry/reassign while the task is currently running.
    let (st_busy, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "retry-node"})),
    )
    .await;
    assert_eq!(st_busy, StatusCode::BAD_REQUEST);

    // Attempt 1 fails -> retry via assign_node bumps revision to 2.
    let (st_f1, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": lease1,
            "request_id": "retry-fail-1",
            "expected_revision": 1,
            "status": "failed",
            "content": "transient failure 1"
        }),
    )
    .await;
    assert_eq!(st_f1, StatusCode::OK);

    let (st_r1, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "retry-node"})),
    )
    .await;
    assert_eq!(st_r1, StatusCode::OK);

    // Claim attempt 2 (submit_result bumped 1 -> 2, assign_node bumped 2 -> 3) -> fail -> retry.
    let (st_w2, w2) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_w2, StatusCode::OK);
    assert_eq!(w2["job"]["task_revision"], 3);
    let lease2 = w2["job"]["lease_token"].as_str().unwrap().to_owned();

    let (st_f2, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": lease2,
            "request_id": "retry-fail-2",
            "expected_revision": 3,
            "status": "failed",
            "content": "transient failure 2"
        }),
    )
    .await;
    assert_eq!(st_f2, StatusCode::OK);

    let (st_r2, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "retry-node"})),
    )
    .await;
    assert_eq!(st_r2, StatusCode::OK);

    // Claim attempt 3 (revision 5) -> succeeds -> task becomes done and rejects assign_node.
    let (st_w3, w3) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_w3, StatusCode::OK);
    assert_eq!(w3["job"]["task_revision"], 5);
    let lease3 = w3["job"]["lease_token"].as_str().unwrap().to_owned();

    let (st_ok, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": lease3,
            "request_id": "retry-ok-3",
            "expected_revision": 5,
            "status": "completed",
            "content": "succeeded on attempt 3"
        }),
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK);

    let (st_done_retry, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "retry-node"})),
    )
    .await;
    assert_eq!(st_done_retry, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn long_multiline_cron_preserves_full_instruction_and_clean_node_title() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_node, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "homelab", "name": "HomeLab", "kind": "pc"})),
    )
    .await;
    assert_eq!(st_node, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    // Instructions exceeding 8,000 bytes are still rejected cleanly.
    let too_long = "a".repeat(8001);
    let (st_too_long, _) = req_json(
        &router,
        "POST",
        "/api/automation/crons",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"interval_minutes": 30, "instruction": too_long, "target": "homelab"})),
    )
    .await;
    assert_eq!(st_too_long, StatusCode::BAD_REQUEST);

    let full_instruction = format!(
        "agenct 自动迭代巡检（每 30 分钟，完整版）：\n1) 前置检查：确认节点在线、无并发任务在跑、工作树干净。\n2) 读取 backlog 并挑一条零依赖任务。\n3) 派 executor 落地实现并跑全套门禁。\n4) 补充细则：{}",
        "核对全部检查项并保留完整执行上下文。".repeat(25)
    );
    assert!(full_instruction.len() > 1200);

    create_due_cron(&router, &hub, &cookie, &csrf, &full_instruction, "homelab").await;

    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );

    let (st_poll, work) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_poll, StatusCode::OK);
    let title = work["job"]["title"].as_str().unwrap();
    assert_eq!(title, "定时：agenct 自动迭代巡检（每 30 分钟，完整版）");
    assert!(!title.contains('\n'));
    assert_eq!(work["job"]["instruction"], full_instruction);
}

#[tokio::test]
async fn cron_role_and_on_complete_chains_executor_into_readonly_reviewer() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let cb_calls = Arc::new(AtomicUsize::new(0));
    let seen_prompts = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let cb_c = cb_calls.clone();
    let seen_c = seen_prompts.clone();

    let mock_app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let cb_calls = cb_c.clone();
            let seen = seen_c.clone();
            async move {
                let idx = cb_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(msgs) = body["messages"].as_array() {
                    if let Some(last_user) = msgs.iter().rev().find(|m| m["role"] == "user") {
                        if let Some(txt) = last_user["content"].as_str() {
                            seen.lock().await.push(txt.to_owned());
                        }
                    }
                }
                let resp = if idx == 0 {
                    // First callback step: chain into readonly reviewer role via dispatch_node.
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "执行已完成，已派发 reviewer 独立复核。",
                                "tool_calls": [{
                                    "id": "call_review_1",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": "{\"role\":\"reviewer\",\"title\":\"只读复核最新提交\",\"instruction\":\"git show --stat HEAD && 审查改动风险\"}"
                                    }
                                }]
                            }
                        }]
                    })
                } else {
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "复核已通过，未发现回归风险。"
                            }
                        }]
                    })
                };
                axum::Json(resp)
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
        api_key: "sk-mock-cron-cb".into(),
        model: "gpt-test".into(),
    };
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // Register a node supporting both codex and claude.
    let (st_node, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "id": "homelab",
            "name": "HomeLab",
            "kind": "pc",
            "default_agent": "codex",
            "allowed_agents": ["codex", "claude"]
        })),
    )
    .await;
    assert_eq!(st_node, StatusCode::OK, "{created}");
    let node_token = created["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | agent:codex | agents:codex,claude | repos:agenct"),
    )
    .await;

    // Configure executor & readonly reviewer squad roles.
    let (st_exec, _) = req_json(
        &router,
        "PUT",
        "/api/roles/executor",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "description": "自动推进执行者",
            "agent": "codex",
            "model": "gpt-5.3",
            "effort": "high",
            "sandbox": "workspace-write",
            "node_id": "homelab",
            "prompt": "严格通过 harness.py 在隔离 worktree 执行并跑全套门禁"
        })),
    )
    .await;
    assert_eq!(st_exec, StatusCode::OK);

    let (st_rev, _) = req_json(
        &router,
        "PUT",
        "/api/roles/reviewer",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "description": "独立只读审查者",
            "agent": "claude",
            "model": "claude-opus-4-6",
            "effort": "high",
            "sandbox": "readonly",
            "node_id": "homelab",
            "prompt": "只读审查最新提交 diff，指出回归与安全隐患"
        })),
    )
    .await;
    assert_eq!(st_rev, StatusCode::OK);

    // Validation guards: missing role, cloud target with role/on_complete, oversized on_complete.
    let (st_bad_role, _) = req_json(
        &router,
        "POST",
        "/api/automation/crons",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"instruction": "巡检", "role": "ghost"})),
    )
    .await;
    assert_eq!(st_bad_role, StatusCode::BAD_REQUEST);

    let (st_bad_cloud, _) = req_json(
        &router,
        "POST",
        "/api/automation/crons",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"instruction": "巡检", "target": "cloud", "role": "executor"})),
    )
    .await;
    assert_eq!(st_bad_cloud, StatusCode::BAD_REQUEST);

    let (st_bad_cb, _) = req_json(
        &router,
        "POST",
        "/api/automation/crons",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"instruction": "巡检", "target": "auto", "on_complete": "x".repeat(1001)})),
    )
    .await;
    assert_eq!(st_bad_cb, StatusCode::BAD_REQUEST);

    // Omitting target with a role automatically picks the role's preferred node (`homelab`).
    let (st_cron, cron) = req_json(
        &router,
        "POST",
        "/api/automation/crons",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "interval_minutes": 30,
            "instruction": "agenct 自动迭代巡检\n执行 harness claim/verify",
            "role": "executor",
            "on_complete": "若落地新提交，立即派只读 reviewer 审查 diff"
        })),
    )
    .await;
    assert_eq!(st_cron, StatusCode::OK, "{cron}");
    assert_eq!(cron["target"], "homelab");
    assert_eq!(cron["role"], "executor");
    assert_eq!(
        cron["on_complete"],
        "若落地新提交，立即派只读 reviewer 审查 diff"
    );
    let cron_id = cron["id"].as_str().unwrap().to_owned();

    // Mark cron due and trigger scheduler execution.
    let cid_due = cron_id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE cron_jobs SET created_at = 1, last_run_at = NULL WHERE id = ?1",
                [&cid_due],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );

    // 1. Node claims the executor cron job with full role spec & injected prompt.
    let (st_w1, w1) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_w1, StatusCode::OK);
    assert_eq!(w1["job"]["role"], "executor");
    assert_eq!(w1["job"]["agent"], "codex");
    assert_eq!(w1["job"]["model"], "gpt-5.3");
    assert_eq!(w1["job"]["effort"], "high");
    assert_eq!(w1["job"]["sandbox"], "workspace-write");
    assert_eq!(w1["job"]["authorization"], "cron");
    assert!(w1["job"]["instruction"]
        .as_str()
        .unwrap()
        .contains("【角色规范 · executor】"));
    let exec_tid = w1["job"]["task_id"].as_str().unwrap().to_owned();
    let exec_lease = w1["job"]["lease_token"].as_str().unwrap().to_owned();

    // 2. Submitting executor result triggers async on_complete callback -> dispatches readonly reviewer.
    let (st_sub, _) = node_submit_result(
        &router,
        &node_token,
        &exec_tid,
        json!({
            "lease_token": exec_lease,
            "request_id": "cron-exec-done-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "PASS RF-010 -> landed commit abc1234"
        }),
    )
    .await;
    assert_eq!(st_sub, StatusCode::OK);

    // Poll until the async callback dispatches the chained reviewer job.
    let mut review_job = Value::Null;
    for _ in 0..40 {
        let (st_w2, w2) = node_poll_work(&router, &node_token, None).await;
        assert_eq!(st_w2, StatusCode::OK);
        if !w2["job"].is_null() {
            review_job = w2["job"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        !review_job.is_null(),
        "expected on_complete callback to enqueue readonly reviewer job"
    );
    assert_eq!(review_job["role"], "reviewer");
    assert_eq!(review_job["agent"], "claude");
    assert_eq!(review_job["model"], "claude-opus-4-6");
    assert_eq!(review_job["sandbox"], "readonly");
    assert!(review_job["instruction"]
        .as_str()
        .unwrap()
        .contains("【角色规范 · reviewer】"));

    let rev_tid = review_job["task_id"].as_str().unwrap().to_owned();
    let rev_depth: i64 = hub
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT callback_depth FROM tasks WHERE id = ?1",
                [&rev_tid],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(rev_depth, 1);

    let prompts = seen_prompts.lock().await;
    assert!(
        prompts
            .iter()
            .any(|p| p.contains("若落地新提交，立即派只读 reviewer 审查 diff")),
        "callback prompt should include cron on_complete goal: {prompts:?}"
    );

    // 3. Deleting the referenced role causes subsequent cron runs to fail explicitly rather than silently downgrading.
    let (st_del_role, _) = req_json(
        &router,
        "DELETE",
        "/api/roles/executor",
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st_del_role, StatusCode::OK);
    let cid_again = cron_id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE cron_jobs SET last_run_at = 1, next_retry_at = NULL WHERE id = ?1",
                [&cid_again],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        agenct_hub::automation::run_due_crons(&hub).await.unwrap(),
        1
    );
    let failed_row = cron_row(&hub, &cron_id).await;
    assert_eq!(failed_row.last_status, "failed");
    assert!(
        failed_row.last_error.contains("军团角色 `executor` 不存在"),
        "{failed_row:?}"
    );

    server.abort();
}
