use crate::common::*;
use std::sync::Arc;
use tokio::sync::Mutex;

fn extract_goal_id(text: &str) -> Option<String> {
    let idx = text.find("gol_")?;
    let rest = &text[idx..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    Some(rest[..end].to_owned())
}

async fn wait_for_goal_status(
    router: &Router,
    cookie: &str,
    goal_id: &str,
    want_status: &str,
) -> Value {
    for _ in 0..120 {
        let (st, goals) = req_json(router, "GET", "/api/goals", Some(cookie), None, None).await;
        assert_eq!(st, StatusCode::OK);
        if let Some(g) = goals
            .as_array()
            .and_then(|arr| arr.iter().find(|item| item["id"].as_str() == Some(goal_id)))
        {
            if g["status"].as_str() == Some(want_status) {
                return g.clone();
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let (_, goals) = req_json(router, "GET", "/api/goals", Some(cookie), None, None).await;
    panic!("goal {goal_id} did not reach status '{want_status}'; current goals={goals}");
}

#[tokio::test]
async fn goal_kernel_wakeup_loop_and_done_contract_enforcement() {
    let call_num = Arc::new(AtomicUsize::new(0));
    let seen_tool_errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let call_num_srv = call_num.clone();
    let seen_err_srv = seen_tool_errors.clone();

    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let counter = call_num_srv.clone();
            let err_log = seen_err_srv.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                let all_text = msgs
                    .iter()
                    .filter_map(|m| m["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let last_role = msgs
                    .last()
                    .and_then(|m| m["role"].as_str())
                    .unwrap_or("");
                let last_content = msgs
                    .last()
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");

                if last_role == "tool" && last_content.contains("失败") {
                    err_log.lock().await.push(last_content.to_owned());
                }

                // 1) Initial chat turn -> create Goal bound to project `agenct`.
                if n == 1 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "好的，已启动自主推进目标。",
                                "tool_calls": [{
                                    "id": "call_create_goal",
                                    "type": "function",
                                    "function": {
                                        "name": "manage_goal",
                                        "arguments": json!({
                                            "action": "create",
                                            "title": "重构认证模块",
                                            "objective": "重构认证模块并确保门禁全绿",
                                            "done_criteria": "verify_cmd 全部通过",
                                            "project": "agenct",
                                            "risk_tier": 1
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }

                let gid = extract_goal_id(&all_text).expect("goal_id present in orchestration prompt");

                // 2) Wakeup #1 -> dispatch initial implementation work order.
                if n == 2 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_dispatch_1",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "title": "实施认证模块重构",
                                            "instruction": "Refactor auth module and run verify"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }

                // 3) Wakeup #2 (after code_verify failure): first attempt premature complete -> must be rejected!
                if n == 3 {
                    assert!(
                        all_text.contains("rust_test"),
                        "wakeup prompt must carry structured failing gate receipt: {all_text}"
                    );
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_premature_done",
                                    "type": "function",
                                    "function": {
                                        "name": "manage_goal",
                                        "arguments": json!({
                                            "action": "complete",
                                            "goal_id": gid,
                                            "summary": "试图在门禁失败时宣告完成"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }

                // 4) Follow-up inside Wakeup #2 after Control Plane rejected premature complete -> dispatch fix!
                if n == 4 {
                    assert_eq!(last_role, "tool");
                    assert!(
                        last_content.contains("最近一次代码门禁未通过"),
                        "control plane must reject premature complete: {last_content}"
                    );
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_dispatch_2",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "title": "修复认证单测",
                                            "instruction": "Fix failing rust_test assertion"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }

                // 5) Wakeup #3 (after passing receipt) -> complete succeeds!
                if n == 5 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_complete_ok",
                                    "type": "function",
                                    "function": {
                                        "name": "manage_goal",
                                        "arguments": json!({
                                            "action": "complete",
                                            "goal_id": gid,
                                            "summary": "认证模块重构完成，rust_test 门禁已通过并合入主分支。"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }

                axum::Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "已完成。" }
                    }]
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_llm).await;
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{addr}/v1/chat/completions"),
                "model": "mock-brain",
                "api_key": "sk-mock"
            }
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "homelab", "name": "HomeLab", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &node_token, Some("kind:pc | agent:codex")).await;

    let (st_p, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "name": "agenct",
            "scope": "group",
            "node_id": "homelab",
            "repo_path": "agenct",
            "base_branch": "master",
            "verify_cmd": "python3 scripts/verify.py --json"
        })),
    )
    .await;
    assert_eq!(st_p, StatusCode::OK);

    // Trigger chat turn -> creates Goal and automatically drives Wakeup #1 -> queues work order #1.
    let (st_chat, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "帮我重构 agenct 的认证模块并确保门禁全绿"})),
    )
    .await;
    assert_eq!(st_chat, StatusCode::OK);

    // Wait for Goal to park in `waiting` after Wakeup #1 dispatched work order #1.
    let mut goal_id = String::new();
    for _ in 0..120 {
        let (_, goals) = req_json(&router, "GET", "/api/goals", Some(&cookie), None, None).await;
        if let Some(g) = goals.as_array().and_then(|a| a.first()) {
            if g["status"].as_str() == Some("waiting") && g["work_orders_used"].as_i64() == Some(1)
            {
                goal_id = g["id"].as_str().unwrap().to_owned();
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        !goal_id.is_empty(),
        "Goal should have dispatched work order #1"
    );
    let expected_branch = format!("agenct/{goal_id}");

    // Node polls work order #1 -> verify Goal's project & persistent branch are auto-injected!
    let (_, w1) = node_poll_work(&router, &node_token, None).await;
    let task1 = w1["job"]["task_id"].as_str().unwrap().to_owned();
    let lease1 = w1["job"]["lease_token"].as_str().unwrap().to_owned();
    assert_eq!(w1["job"]["target_branch"], expected_branch);
    assert_eq!(w1["job"]["project"]["name"], "agenct");

    // Submit code_verify failure -> Goal auto-wakes (#2), rejects premature complete, dispatches fix #2!
    let (st_sub1, _) = node_submit_result(
        &router,
        &node_token,
        &task1,
        json!({
            "lease_token": lease1,
            "request_id": "goal-sub-1",
            "expected_revision": 1,
            "status": "failed",
            "content": "rust_test assertion failed",
            "receipt": {
                "outcome": "failed",
                "failure_kind": "code_verify",
                "repo": "agenct",
                "base_branch": "master",
                "branch": expected_branch,
                "branch_kept": true,
                "merged": false,
                "head_commit": "111aaaa",
                "files_changed": ["hub/src/auth.rs"],
                "gates": [{"name": "rust_test", "status": "fail", "secs": 2.1, "error": "assertion failed"}],
                "summary": "rust_test 失败"
            }
        }),
    )
    .await;
    assert_eq!(st_sub1, StatusCode::OK);

    // Wait for work order #2 to be dispatched on the SAME persistent branch.
    let mut w2 = Value::Null;
    for _ in 0..120 {
        let (_, pol) = node_poll_work(&router, &node_token, None).await;
        if !pol["job"].is_null() {
            w2 = pol;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        !w2["job"].is_null(),
        "Goal wakeup #2 should dispatch fix work order #2"
    );
    assert_eq!(w2["job"]["target_branch"], expected_branch);
    let task2 = w2["job"]["task_id"].as_str().unwrap().to_owned();
    let lease2 = w2["job"]["lease_token"].as_str().unwrap().to_owned();

    // Verify premature complete was indeed rejected by the Control Plane.
    {
        let errs = seen_tool_errors.lock().await;
        assert!(
            errs.iter().any(|e| e.contains("最近一次代码门禁未通过")),
            "expected Done Contract rejection in tool errors: {errs:?}"
        );
    }

    // Submit green receipt for work order #2 -> Goal wakes (#3) and transitions cleanly to `done`!
    let (st_sub2, _) = node_submit_result(
        &router,
        &node_token,
        &task2,
        json!({
            "lease_token": lease2,
            "request_id": "goal-sub-2",
            "expected_revision": 1,
            "status": "completed",
            "content": "All tests pass and merged.",
            "receipt": {
                "outcome": "ok",
                "failure_kind": "none",
                "repo": "agenct",
                "base_branch": "master",
                "branch": expected_branch,
                "branch_kept": false,
                "merged": true,
                "head_commit": "222bbbb",
                "files_changed": ["hub/src/auth.rs"],
                "gates": [{"name": "rust_test", "status": "pass", "secs": 1.8, "error": ""}],
                "summary": "全部门禁通过"
            }
        }),
    )
    .await;
    assert_eq!(st_sub2, StatusCode::OK);

    let done_goal = wait_for_goal_status(&router, &cookie, &goal_id, "done").await;
    assert_eq!(done_goal["work_orders_used"], 2);
    assert!(done_goal["facts"].as_array().unwrap().len() >= 4);

    let (_, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    let msgs = boot["messages"].as_array().unwrap();
    assert!(
        msgs.iter().any(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("[目标已完成 · 重构认证模块]"))
        }),
        "final delivery message should appear in chat"
    );

    server.abort();
}

#[tokio::test]
async fn goal_kernel_blocks_on_env_failure_without_wakeup_and_enforces_tier2_budget_cancel() {
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls_srv = llm_calls.clone();
    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let counter = llm_calls_srv.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                let last_role = msgs.last().and_then(|m| m["role"].as_str()).unwrap_or("");
                if last_role == "tool" {
                    return axum::Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "已收到工具反馈。" }
                        }]
                    }));
                }
                let all_text = msgs
                    .iter()
                    .filter_map(|m| m["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let gid = extract_goal_id(&all_text).unwrap_or_default();
                axum::Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_dispatch_over_budget",
                                "type": "function",
                                "function": {
                                    "name": "dispatch_node",
                                    "arguments": json!({
                                        "goal_id": gid,
                                        "title": "尝试派发工单",
                                        "instruction": "Run check"
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_llm).await;
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{addr}/v1/chat/completions"),
                "model": "mock-brain",
                "api_key": "sk-mock"
            }
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "homelab", "name": "HomeLab", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &node_token, Some("kind:pc | agent:codex")).await;

    // --- Part A: env failure immediately trips `blocked` with ZERO LLM wakeups, and budget=1 blocks 2nd dispatch ---
    let goal_a = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "环境熔断与预算验证".into(),
            objective: "验证 env 熔断与工单上限".into(),
            max_work_orders: Some(1),
            auto_start: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(goal_a.status, "waiting");

    // Approve Goal A -> triggers 1 LLM wakeup which dispatches work order #1 (reaches budget 1/1).
    let (st_app, _) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal_a.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "approve"})),
    )
    .await;
    assert_eq!(st_app, StatusCode::OK);

    let mut w1 = Value::Null;
    for _ in 0..120 {
        let (_, pol) = node_poll_work(&router, &node_token, None).await;
        if !pol["job"].is_null() {
            w1 = pol;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(!w1["job"].is_null());
    let calls_before_env_fail = llm_calls.load(Ordering::SeqCst);
    assert_eq!(calls_before_env_fail, 1);

    let task1 = w1["job"]["task_id"].as_str().unwrap().to_owned();
    let lease1 = w1["job"]["lease_token"].as_str().unwrap().to_owned();
    let (st_sub, _) = node_submit_result(
        &router,
        &node_token,
        &task1,
        json!({
            "lease_token": lease1,
            "request_id": "env-fail-1",
            "expected_revision": 1,
            "status": "failed",
            "content": "Playwright Chromium missing",
            "receipt": {
                "outcome": "failed",
                "failure_kind": "env",
                "branch": "agenct/env-test",
                "branch_kept": true,
                "summary": "缺少 Playwright 浏览器"
            }
        }),
    )
    .await;
    assert_eq!(st_sub, StatusCode::OK);

    // Give background tasks a moment; LLM call count MUST remain 1 (zero autonomous retries on env failure!).
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        llm_calls.load(Ordering::SeqCst),
        calls_before_env_fail,
        "env failure must NOT trigger autonomous LLM wakeup"
    );
    let blocked_a = wait_for_goal_status(&router, &cookie, &goal_a.id, "blocked").await;
    assert!(
        blocked_a["block_reason"]
            .as_str()
            .unwrap_or("")
            .contains("环境/依赖故障"),
        "block_reason should mention env failure: {blocked_a}"
    );

    // User manually resumes Goal A -> LLM tries to dispatch work order #2 -> hits max_work_orders=1 and blocks!
    let (st_res, _) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal_a.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "resume", "note": "已修复环境"})),
    )
    .await;
    assert_eq!(st_res, StatusCode::OK);
    let budget_blocked = wait_for_goal_status(&router, &cookie, &goal_a.id, "blocked").await;
    assert!(
        budget_blocked["block_reason"]
            .as_str()
            .unwrap_or("")
            .contains("工单预算上限"),
        "budget exhaustion should persist blocked state: {budget_blocked}"
    );

    // --- Part B: Tier 2 requires explicit human sign-off before transitioning to `done` ---
    let goal_b = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "高风险发布验证".into(),
            objective: "发布生产变更".into(),
            risk_tier: Some(2),
            auto_start: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    agenct_hub::goals::record_goal_fact_service(
        &hub,
        "u-alice",
        &goal_b.id,
        "evidence",
        "灰度巡检绿灯",
        json!({"ok": true}),
    )
    .await
    .unwrap();
    let (waiting_b, marked_done) = agenct_hub::goals::complete_goal_service(
        &hub,
        "u-alice",
        &goal_b.id,
        "所有指标正常，请人工最终确认",
        false,
    )
    .await
    .unwrap();
    assert!(!marked_done, "Tier 2 must not silently transition to done");
    assert_eq!(waiting_b.status, "waiting");

    let (st_done, done_b) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal_b.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "complete", "note": "确认交付"})),
    )
    .await;
    assert_eq!(st_done, StatusCode::OK);
    assert_eq!(done_b["status"], "done");

    // --- Part C: Cancel cascades to active child tasks ---
    let goal_c = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "可取消目标".into(),
            objective: "测试取消级联".into(),
            auto_start: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let gc_id = goal_c.id.clone();
    let (child_tid, _) = hub
        .db
        .write(move |conn| {
            agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                conn,
                "u-alice",
                "u-alice",
                "homelab",
                "子工单",
                "Run something",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&gc_id),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();

    let (st_can, canceled_c) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal_c.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "cancel"})),
    )
    .await;
    assert_eq!(st_can, StatusCode::OK);
    assert_eq!(canceled_c["status"], "canceled");

    let child_status: String = hub
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT status FROM tasks WHERE id = ?1",
                [&child_tid],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(child_status, "canceled");

    server.abort();
}

#[tokio::test]
async fn goal_kernel_rejects_headless_self_approve_and_enforces_elevated_work_order_budget() {
    let seen_tool_results: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = seen_tool_results.clone();

    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let log = seen_srv.clone();
            async move {
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                let last_role = msgs.last().and_then(|m| m["role"].as_str()).unwrap_or("");
                let last_content = msgs
                    .last()
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                if last_role == "tool" {
                    log.lock().await.push(last_content.to_owned());
                    return axum::Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "已停止自行批准尝试。" }
                        }]
                    }));
                }
                let all_text = msgs
                    .iter()
                    .filter_map(|m| m["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if all_text.contains("[GOAL_ORCHESTRATION_TURN]") {
                    let gid = extract_goal_id(&all_text).unwrap();
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_self_approve",
                                    "type": "function",
                                    "function": {
                                        "name": "manage_goal",
                                        "arguments": json!({
                                            "action": "approve",
                                            "goal_id": gid,
                                            "note": "模型试图伪造人工批准"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }
                // Interactive user turn: dispatch elevated task bound to Goal (`max_work_orders = 1`).
                let gid = extract_goal_id(&all_text).unwrap();
                axum::Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_elev_dispatch",
                                "type": "function",
                                "function": {
                                    "name": "dispatch_node",
                                    "arguments": json!({
                                        "goal_id": gid,
                                        "require_elevation": true,
                                        "title": "提权诊断工单",
                                        "instruction": "inspect host logs"
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_llm).await;
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{addr}/v1/chat/completions"),
                "model": "mock-brain",
                "api_key": "sk-mock"
            }
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "homelab", "name": "HomeLab", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | agent:codex | elevated:1"),
    )
    .await;

    // 1) Headless goal wakeup attempting `manage_goal(action="approve")` must be rejected.
    let g_headless = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "禁止后台自批".into(),
            objective: "测试后台回合调用approve被拒".into(),
            risk_tier: Some(2),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    agenct_hub::goals::drive_goal_turn(hub.clone(), "u-alice".into(), g_headless.id.clone()).await;
    {
        let results = seen_tool_results.lock().await;
        assert!(
            results
                .iter()
                .any(|r| r.contains("后台自主调度回合不允许自行执行 approve 或 resume")),
            "headless turn must reject self-approve: {results:?}"
        );
    }

    // 2) Interactive `require_elevation=true` dispatch binds `work_orders_used` (1/1) and transitions to `waiting`.
    let g_elev = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "提权工单预算测试".into(),
            objective: "测试require_elevation计入max_work_orders".into(),
            max_work_orders: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (st_chat, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("请对目标 {} 发起提权诊断", g_elev.id)})),
    )
    .await;
    assert_eq!(st_chat, StatusCode::OK);
    let waiting_elev = wait_for_goal_status(&router, &cookie, &g_elev.id, "waiting").await;
    assert_eq!(waiting_elev["work_orders_used"], 1);

    server.abort();
}

#[tokio::test]
async fn goal_add_fact_continues_same_turn_and_wait_human_exposes_structured_decision_options() {
    let step_num = Arc::new(AtomicUsize::new(0));
    let step_srv = step_num.clone();
    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let counter = step_srv.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                let all_text = msgs
                    .iter()
                    .filter_map(|m| m["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let gid = extract_goal_id(&all_text).unwrap();
                // Step 1: call `add_fact` with empty content — MUST get a follow-up step in the same turn!
                if n == 1 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_add_fact_first",
                                    "type": "function",
                                    "function": {
                                        "name": "manage_goal",
                                        "arguments": json!({
                                            "action": "add_fact",
                                            "goal_id": gid,
                                            "fact_kind": "evidence",
                                            "title": "改动已合入本地 master",
                                            "summary": "8 道门禁全绿，独立复核通过"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }
                // Step 2 (same wakeup turn!): call `wait_human` with concrete clickable options.
                axum::Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_wait_with_opts",
                                "type": "function",
                                "function": {
                                    "name": "manage_goal",
                                    "arguments": json!({
                                        "action": "wait_human",
                                        "goal_id": gid,
                                        "reason": "代码已通过 8 道门禁与独立复核，请选择落地方式：",
                                        "options": ["保留在本地 master 并完结", "拆到独立分支后再审查"]
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_llm).await;
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{addr}/v1/chat/completions"),
                "model": "mock-brain",
                "api_key": "sk-mock"
            }
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);

    let goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "清晰决策卡片回归测试".into(),
            objective: "验证 add_fact 后同回合继续并暴露结构化选项".into(),
            risk_tier: Some(2),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    agenct_hub::goals::drive_goal_turn(hub.clone(), "u-alice".into(), goal.id.clone()).await;

    let waiting = wait_for_goal_status(&router, &cookie, &goal.id, "waiting").await;
    assert_eq!(
        step_num.load(Ordering::SeqCst),
        2,
        "add_fact must trigger follow-up step within same turn"
    );
    assert_eq!(waiting["pending_decision"]["kind"], "decision");
    assert!(waiting["pending_decision"]["prompt"]
        .as_str()
        .unwrap_or("")
        .contains("请选择落地方式"));
    assert_eq!(
        waiting["pending_decision"]["options"],
        json!(["保留在本地 master 并完结", "拆到独立分支后再审查"])
    );

    // Tier 2 complete -> pending_decision.kind == "signoff" with full summary.
    let (signoff_view, marked_done) = agenct_hub::goals::complete_goal_service(
        &hub,
        "u-alice",
        &goal.id,
        "全部 8 道门禁通过，请确认验收交付。",
        false,
    )
    .await
    .unwrap();
    assert!(!marked_done);
    let pd = signoff_view
        .pending_decision
        .expect("Tier 2 signoff must populate pending_decision");
    assert_eq!(pd.kind, "signoff");
    assert!(pd.context.contains("全部 8 道门禁通过"));

    server.abort();
}

#[tokio::test]
async fn self_evolution_branch_isolation_single_active_circuit_breaker_and_long_options() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (_cookie, _csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;

    let proj = agenct_hub::projects::upsert_project_service(
        &hub,
        "u-alice",
        agenct_hub::projects::SaveProjectInput {
            name: "agenct".into(),
            scope: Some("group".into()),
            node_id: Some("homelab".into()),
            repo_path: "agenct".into(),
            base_branch: Some("master".into()),
            verify_cmd: Some("python3 scripts/verify.py --json".into()),
        },
    )
    .await
    .unwrap();

    // 1) target_branch without bound project is rejected.
    let err_no_proj = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "无项目指定分支".into(),
            objective: "应拒绝".into(),
            target_branch: Some("agenct/self-evolve".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err_no_proj.0, StatusCode::BAD_REQUEST);

    // 2) target_branch equal to project's base_branch (`master`) is rejected to protect main branch.
    let err_main = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "试图直接写主分支".into(),
            objective: "应拒绝".into(),
            project: Some(proj.name.clone()),
            target_branch: Some("master".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err_main.0, StatusCode::BAD_REQUEST);

    // 3) Valid evolution branch `agenct/self-evolve` succeeds.
    let g1 = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "自主演进第 1 轮".into(),
            objective: "在演进分支做边界加固".into(),
            project: Some(proj.name.clone()),
            target_branch: Some("agenct/self-evolve".into()),
            auto_start: Some(false),
            auto_triggered: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(g1.artifact_branch, "agenct/self-evolve");

    // 4) Concurrent goal on the SAME branch (even manual) is rejected.
    let err_branch_busy = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "并发写同分支".into(),
            objective: "应拒绝".into(),
            project: Some(proj.name.clone()),
            target_branch: Some("agenct/self-evolve".into()),
            auto_start: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err_branch_busy.0, StatusCode::BAD_REQUEST);

    // 5) Auto-triggered goal on the SAME project while g1 is `waiting` is rejected (single-active-per-project).
    let err_proj_busy = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "同项目并发自驱".into(),
            objective: "应拒绝".into(),
            project: Some(proj.name.clone()),
            auto_start: Some(false),
            auto_triggered: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err_proj_busy.0, StatusCode::BAD_REQUEST);

    // 6) Long Chinese decision options (>80 UTF-8 bytes, <=180 bytes) are preserved intact without mid-word truncation.
    let long_opt =
        "接受现状：改动留在演进分支 agenct/self-evolve（未合入 master、未 push），本轮按已交付结项";
    assert!(long_opt.len() > 80 && long_opt.len() <= 180);
    let paused = agenct_hub::goals::pause_or_block_goal_with_options_service(
        &hub,
        "u-alice",
        &g1.id,
        "waiting",
        "请确认本轮演进分支收口方式",
        &[long_opt.to_owned()],
    )
    .await
    .unwrap();
    assert_eq!(
        paused.pending_decision.unwrap().options,
        vec![long_opt.to_owned()]
    );

    // 7) Two consecutive blocked goals trip the auto-triggered circuit breaker.
    agenct_hub::goals::pause_or_block_goal_service(
        &hub,
        "u-alice",
        &g1.id,
        "blocked",
        "环境故障 1",
    )
    .await
    .unwrap();
    let g2 = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "自主演进第 2 轮".into(),
            objective: "重试演进".into(),
            project: Some(proj.name.clone()),
            target_branch: Some("agenct/self-evolve".into()),
            auto_start: Some(false),
            auto_triggered: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    agenct_hub::goals::pause_or_block_goal_service(
        &hub,
        "u-alice",
        &g2.id,
        "blocked",
        "环境故障 2",
    )
    .await
    .unwrap();

    let err_breaker = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "自主演进第 3 轮（应熔断）".into(),
            objective: "连续阻塞后不应盲目继续".into(),
            project: Some(proj.name.clone()),
            target_branch: Some("agenct/self-evolve".into()),
            auto_start: Some(false),
            auto_triggered: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err_breaker.0, StatusCode::BAD_REQUEST);
    assert!(err_breaker.1.contains("circuit breaker"));
}

#[tokio::test]
async fn cron_self_evolution_creates_branch_goal_and_silently_skips_when_busy() {
    let call_num = Arc::new(AtomicUsize::new(0));
    let call_srv = call_num.clone();
    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(_body): axum::Json<Value>| {
            let counter = call_srv.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_cron_create_1",
                                    "type": "function",
                                    "function": {
                                        "name": "manage_goal",
                                        "arguments": json!({
                                            "action": "create",
                                            "title": "自主演进巡检第 1 轮",
                                            "objective": "在演进分支做边界加固",
                                            "project": "agenct",
                                            "target_branch": "agenct/self-evolve",
                                            "auto_start": false
                                        }).to_string()
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    }));
                }
                axum::Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "[SKIP] 项目 agenct 已有未结束的演进目标，跳过本轮巡检。"
                        },
                        "finish_reason": "stop"
                    }]
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_llm).await;
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{addr}/v1/chat/completions"),
                "model": "mock-brain",
                "api_key": "sk-mock"
            }
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);

    agenct_hub::projects::upsert_project_service(
        &hub,
        "u-alice",
        agenct_hub::projects::SaveProjectInput {
            name: "agenct".into(),
            scope: Some("group".into()),
            node_id: Some("homelab".into()),
            repo_path: "agenct".into(),
            base_branch: Some("master".into()),
            verify_cmd: Some("python3 scripts/verify.py --json".into()),
        },
    )
    .await
    .unwrap();

    let cron = agenct_hub::automation::create_cron_service(
        &hub,
        "u-alice",
        agenct_hub::automation::CreateCronInput {
            interval_minutes: 60,
            daily_time_cst: None,
            instruction: "自主巡检 agenct 仓库并在 agenct/self-evolve 上开展一轮高价值小步演进"
                .into(),
            target: Some("cloud".into()),
            role: String::new(),
            on_complete: String::new(),
        },
    )
    .await
    .unwrap();

    // Mark cron immediately due for Run #1: Cron triggers brain -> creates evolution Goal on `agenct/self-evolve`.
    let cid0 = cron.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE cron_jobs SET last_run_at = 0 WHERE id = ?1",
                rusqlite::params![cid0],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let ran1 = agenct_hub::automation::run_due_crons(&hub).await.unwrap();
    assert_eq!(ran1, 1);

    let (st_g, gbody) = req_json(&router, "GET", "/api/goals", Some(&cookie), None, None).await;
    assert_eq!(st_g, StatusCode::OK);
    let goals = gbody.as_array().unwrap();
    assert_eq!(goals.len(), 1);
    assert_eq!(goals[0]["artifact_branch"], "agenct/self-evolve");

    let msg_count_after_run1: i64 = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE user_id = 'u-alice'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();

    // Reset last_run_at so cron is due again immediately -> Run #2 returns `[SKIP]` silently.
    let cid = cron.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE cron_jobs SET last_run_at = 0 WHERE id = ?1",
                rusqlite::params![cid],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let ran2 = agenct_hub::automation::run_due_crons(&hub).await.unwrap();
    assert_eq!(ran2, 1);

    let msg_count_after_run2: i64 = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE user_id = 'u-alice'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        msg_count_after_run2, msg_count_after_run1,
        "[SKIP] cron turn must NOT spam chat messages"
    );

    server.abort();
}

#[tokio::test]
async fn goal_task_abnormal_terminal_states_and_work_order_budget_recovery() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "homelab", "name": "HomeLab", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | agent:codex | elevated:1"),
    )
    .await;

    // Seed an unrelated Goal in `waiting` (`wait_human`) that happens to own an old `failed` task:
    // reaping an orphaned lease on another Goal MUST NOT collaterally clobber this Goal to `blocked`!
    let bystander = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "旁路待人工拍板目标".into(),
            objective: "不应被其他孤儿租约误伤熔断".into(),
            auto_start: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let bystander_id = bystander.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                 VALUES ('tsk_old_hist_fail', 'u-alice', 'u-alice', ?1, '历史失败单', 'noop', 'failed', 1, 1000, 1000)",
                rusqlite::params![bystander_id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let bystander = agenct_hub::goals::pause_or_block_goal_with_options_service(
        &hub,
        "u-alice",
        &bystander.id,
        "waiting",
        "等待用户确认方案",
        &["方案甲".into(), "方案乙".into()],
    )
    .await
    .unwrap();
    assert_eq!(bystander.status, "waiting");

    // 1) Pending elevated work order (`max_work_orders = 1`) canceled before approval -> refunds budget to 0!
    let goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "异常终态与预算恢复验证".into(),
            objective: "验证取消/中断不漏扣工单预算且终态严密收口".into(),
            max_work_orders: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let gid = goal.id.clone();
    let elev_code = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let b = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &gid,
                "tsk_elev_cancel",
                "待放行工单",
                2000,
            )?;
            assert!(matches!(
                b,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            let code = agenct_hub::nodes::create_pending_elevated_task_in_tx(
                &tx,
                "tsk_elev_cancel",
                "u-alice",
                "u-alice",
                "homelab",
                "待放行工单",
                "inspect protected resource",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&gid),
                    sandbox: "elevated",
                    ..Default::default()
                },
                2000,
            )?;
            tx.commit()?;
            Ok(code)
        })
        .await
        .unwrap();

    let (st_cancel, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_elev_cancel/action",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "cancel"})),
    )
    .await;
    assert_eq!(st_cancel, StatusCode::OK);
    // Consuming approval code after cancel must be rejected.
    assert!(
        agenct_hub::collab::consume_approval_code(&hub, "u-alice", &elev_code)
            .await
            .is_err()
    );

    let after_cancel = wait_for_goal_status(&router, &cookie, &goal.id, "blocked").await;
    assert_eq!(
        after_cancel["work_orders_used"], 0,
        "canceling unexecuted work order must refund work_orders_used"
    );
    assert!(
        after_cancel["facts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "receipt" && f["payload"]["failure_kind"] == "canceled"),
        "task cancel must append structured canceled receipt fact"
    );

    // 2) Resume Goal (manual `resume` without LLM by updating to active in service or binding replacement work order):
    //    Replacement work order succeeds within the SAME `max_work_orders = 1` budget!
    let gid2 = goal.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE goals SET status = 'active', block_reason = '' WHERE id = ?1",
                rusqlite::params![gid2],
            )?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let b = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &gid2,
                "tsk_lease_exp",
                "租约超时工单",
                2010,
            )?;
            assert!(
                matches!(b, agenct_hub::goals::GoalBindOutcome::Bound { .. }),
                "refunded budget slot must allow dispatching replacement work order"
            );
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_lease_exp",
                "u-alice",
                "u-alice",
                "homelab",
                "租约超时工单",
                "run build",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&gid2),
                    ..Default::default()
                },
                2010,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    // Node claims `tsk_lease_exp`, then its lease expires (`reap_expired_leases`).
    let (_, claimed) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(claimed["job"]["task_id"], "tsk_lease_exp");
    let mut rx = hub.events.subscribe("u-alice");
    hub.db
        .write(|conn| {
            conn.execute(
                "UPDATE node_jobs SET lease_until = 0 WHERE task_id = 'tsk_lease_exp'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    agenct_hub::nodes::reap_expired_leases(&hub).await;

    let after_orphan = wait_for_goal_status(&router, &cookie, &goal.id, "blocked").await;
    assert_eq!(
        after_orphan["work_orders_used"], 0,
        "interrupted/orphaned lease must refund work_orders_used"
    );
    let mut saw_goal_sse = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.kind == "goal" && ev.data.contains(&goal.id) {
            saw_goal_sse = true;
        }
    }
    assert!(saw_goal_sse, "reaping orphaned task must emit goal SSE");

    // Bystander `wait_human` Goal MUST remain `waiting` (zero collateral blocking!).
    let bystander_now = wait_for_goal_status(&router, &cookie, &bystander.id, "waiting").await;
    assert_eq!(bystander_now["pending_decision"]["kind"], "decision");

    // 3) Manual retry (`assign_node`) on orphaned `tsk_lease_exp` re-reserves `work_orders_used = 1` without double-charging!
    let (st_retry, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_lease_exp/action",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "homelab"})),
    )
    .await;
    assert_eq!(st_retry, StatusCode::OK);
    let after_retry = wait_for_goal_status(&router, &cookie, &goal.id, "waiting").await;
    assert_eq!(after_retry["work_orders_used"], 1);

    // 4) Pausing the Goal while `tsk_lease_exp` is running cancels the task, revokes lease, and refunds budget back to 0!
    let (_, claimed2) = node_poll_work(&router, &node_token, None).await;
    let lease2 = claimed2["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev2 = claimed2["job"]["task_revision"].as_i64().unwrap();
    let (st_pause, paused_goal) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "pause", "note": "人工暂停收口子工单"})),
    )
    .await;
    assert_eq!(st_pause, StatusCode::OK);
    assert_eq!(paused_goal["status"], "waiting");
    assert_eq!(paused_goal["work_orders_used"], 0);

    let renew_resp = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/node/v1/tasks/tsk_lease_exp/lease")
                .header(axum::http::header::HOST, "127.0.0.1:8080")
                .header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {node_token}"),
                )
                .header("x-agenct-node-protocol", "2")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(
                    json!({"lease_token": lease2, "expected_revision": rev2}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(renew_resp.status(), StatusCode::CONFLICT);

    // 5) Once Goal is completed (`done`), retrying any historical failed task under that Goal is rejected!
    let (st_done, _) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", bystander.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "complete", "note": "人工直接结项"})),
    )
    .await;
    assert_eq!(st_done, StatusCode::OK);
    let (st_zombie_retry, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_old_hist_fail/action",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "homelab"})),
    )
    .await;
    assert_eq!(
        st_zombie_retry,
        StatusCode::BAD_REQUEST,
        "done goal must reject child task retry resurrection"
    );

    // 6) Sandbox-blocked submitted task (`retry_elevated`) reuses existing slot without double-charging (`work_orders_used` stays 1),
    //    and resuming a work-order-budget-blocked Goal extends `max_work_orders` by +2!
    let gid_sb = goal.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE goals SET status = 'active', waiting_reason = '', block_reason = '' WHERE id = ?1",
                rusqlite::params![gid_sb],
            )?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let b = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &gid_sb,
                "tsk_sb_fail",
                "沙箱受阻工单",
                3000,
            )?;
            assert!(matches!(b, agenct_hub::goals::GoalBindOutcome::Bound { .. }));
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_sb_fail",
                "u-alice",
                "u-alice",
                "homelab",
                "沙箱受阻工单",
                "ssh prod",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&gid_sb),
                    ..Default::default()
                },
                3000,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, claimed_sb) = node_poll_work(&router, &node_token, None).await;
    let lease_sb = claimed_sb["job"]["lease_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let (st_sb_sub, _) = node_submit_result(
        &router,
        &node_token,
        "tsk_sb_fail",
        json!({
            "lease_token": lease_sb,
            "request_id": "sb-fail-1",
            "expected_revision": 1,
            "status": "failed",
            "blocked_reason": "SSH_AUTH_SOCK isolated",
            "content": "Permission denied (publickey)"
        }),
    )
    .await;
    assert_eq!(st_sb_sub, StatusCode::OK);
    let sb_blocked = wait_for_goal_status(&router, &cookie, &goal.id, "blocked").await;
    assert_eq!(sb_blocked["work_orders_used"], 1);

    let (st_elev_retry, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_sb_fail/action",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st_elev_retry, StatusCode::OK);
    let after_elev_retry = wait_for_goal_status(&router, &cookie, &goal.id, "waiting").await;
    assert_eq!(
        after_elev_retry["work_orders_used"], 1,
        "elevated retry on submitted-failed task must reuse existing slot without double-charging"
    );

    // Exhaust work-order budget explicitly and verify `resume` bumps `max_work_orders` from 1 -> 3.
    let (_, claimed_sb2) = node_poll_work(&router, &node_token, None).await;
    let lease_sb2 = claimed_sb2["job"]["lease_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let rev_sb2 = claimed_sb2["job"]["task_revision"].as_i64().unwrap();
    let (st_sb_sub2, _) = node_submit_result(
        &router,
        &node_token,
        "tsk_sb_fail",
        json!({
            "lease_token": lease_sb2,
            "request_id": "sb-fail-2",
            "expected_revision": rev_sb2,
            "status": "failed",
            "content": "unit test failed",
            "receipt": {
                "outcome": "failed",
                "failure_kind": "code_verify",
                "summary": "单测未过"
            }
        }),
    )
    .await;
    assert_eq!(st_sb_sub2, StatusCode::OK);
    let wo_blocked = wait_for_goal_status(&router, &cookie, &goal.id, "blocked").await;
    assert!(wo_blocked["block_reason"]
        .as_str()
        .unwrap_or("")
        .contains("工单预算"));
    let (st_res_wo, resumed_wo) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "resume", "note": "批准追加2单预算继续修复"})),
    )
    .await;
    assert_eq!(st_res_wo, StatusCode::OK);
    assert_eq!(resumed_wo["max_work_orders"], 3);
}

#[tokio::test]
async fn goal_wait_human_decision_resume_and_manual_task_deliver_closed_loop() {
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = seen_prompts.clone();
    let turn_seq = Arc::new(AtomicUsize::new(0));
    let turn_srv = turn_seq.clone();

    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let log = seen_srv.clone();
            let seq = turn_srv.clone();
            async move {
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                let last_role = msgs.last().and_then(|m| m["role"].as_str()).unwrap_or("");
                if last_role == "tool" {
                    return axum::Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": "已执行。"}}]
                    }));
                }
                let all_text = msgs
                    .iter()
                    .filter_map(|m| m["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                log.lock().await.push(all_text.clone());
                let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                let gid = extract_goal_id(&all_text).unwrap();

                // Turn 1: dispatch a work order (which human will manually `deliver`).
                if n == 1 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_wo_1",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "title": "采集线上核验结果",
                                            "instruction": "collect verification"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }
                // Turn 2 (woken by manual task `deliver`!): ask human via `wait_human` with options.
                if n == 2 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_wait_human",
                                    "type": "function",
                                    "function": {
                                        "name": "manage_goal",
                                        "arguments": json!({
                                            "action": "wait_human",
                                            "goal_id": gid,
                                            "reason": "核验回执已就绪，请拍板收口方式",
                                            "options": ["按当前核验结果结项", "追加一轮复测"]
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }
                // Turn 3 (woken by `wait_human` option click!): call `complete` (Tier 2 parks in `signoff`).
                axum::Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_complete",
                                "type": "function",
                                "function": {
                                    "name": "manage_goal",
                                    "arguments": json!({
                                        "action": "complete",
                                        "goal_id": gid,
                                        "summary": "已按人工拍板完成收口，请最终签收。"
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_llm).await;
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{addr}/v1/chat/completions"),
                "model": "mock-brain",
                "api_key": "sk-mock"
            }
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "homelab", "name": "HomeLab", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &node_token, Some("kind:pc | agent:codex")).await;

    let goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "人工交付与拍板恢复闭环".into(),
            objective: "验证手动 deliver 唤醒与 wait_human 拍板恢复及 Tier2 signoff approve".into(),
            risk_tier: Some(2),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    agenct_hub::goals::spawn_goal_driver(hub.clone(), "u-alice".into(), goal.id.clone());

    // Wait for Turn 1 to dispatch work order #1.
    let mut task_id = String::new();
    for _ in 0..120 {
        let (_, pol) = node_poll_work(&router, &node_token, None).await;
        if let Some(tid) = pol["job"]["task_id"].as_str() {
            task_id = tid.to_owned();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(!task_id.is_empty(), "Turn 1 must dispatch work order #1");

    // 1) Human manually delivers `task_id` via `/api/tasks/{id}/action` (`action = "deliver"`) ->
    //    writes `receipt` fact AND automatically wakes Turn 2 -> parks in `wait_human`!
    let (st_deliv, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "deliver", "result": "线上核验指标全部正常"})),
    )
    .await;
    assert_eq!(st_deliv, StatusCode::OK);
    // Duplicate `deliver` on an already-`done` task must be rejected.
    let (st_dup_deliv, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "deliver", "result": "重复交付"})),
    )
    .await;
    assert_eq!(st_dup_deliv, StatusCode::BAD_REQUEST);

    // Wait for Turn 2 (`wait_human` decision prompt) to settle.
    let mut wait_decision = Value::Null;
    for _ in 0..120 {
        let (_, goals) = req_json(&router, "GET", "/api/goals", Some(&cookie), None, None).await;
        if let Some(g) = goals
            .as_array()
            .and_then(|arr| arr.iter().find(|x| x["id"] == goal.id))
        {
            if g["pending_decision"]["kind"] == "decision" {
                wait_decision = g.clone();
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(wait_decision["pending_decision"]["kind"], "decision");

    // 2) Human clicks option `"按当前核验结果结项"` (`action = "resume"`, `note = ...`) ->
    //    records `approved: true` human decision fact, wakes Turn 3 -> Tier 2 parks in `signoff`!
    let (st_pick, _) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "resume", "note": "按当前核验结果结项"})),
    )
    .await;
    assert_eq!(st_pick, StatusCode::OK);

    let mut signoff_goal = Value::Null;
    for _ in 0..120 {
        let (_, goals) = req_json(&router, "GET", "/api/goals", Some(&cookie), None, None).await;
        if let Some(g) = goals
            .as_array()
            .and_then(|arr| arr.iter().find(|x| x["id"] == goal.id))
        {
            if g["pending_decision"]["kind"] == "signoff" {
                signoff_goal = g.clone();
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(signoff_goal["pending_decision"]["kind"], "signoff");
    assert!(
        signoff_goal["facts"].as_array().unwrap().iter().any(|f| {
            f["kind"] == "human"
                && f["payload"]["approved"] == true
                && f["payload"]["note"] == "按当前核验结果结项"
        }),
        "wait_human option selection must persist approved=true human decision fact"
    );
    {
        let prompts = seen_prompts.lock().await;
        assert!(
            prompts.last().is_some_and(|p| p
                .contains("针对「核验回执已就绪，请拍板收口方式」人工拍板：按当前核验结果结项")),
            "wakeup prompt must carry formatted wait_human decision: {prompts:?}"
        );
    }

    // 3) Calling `approve` on a Tier 2 `signoff` Goal finalizes delivery to `done` without looping!
    let (st_signoff, final_goal) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", goal.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "approve", "note": "批准最终交付"})),
    )
    .await;
    assert_eq!(st_signoff, StatusCode::OK);
    assert_eq!(final_goal["status"], "done");

    server.abort();
}

#[tokio::test]
async fn manual_deliver_recovers_abnormal_terminal_states_and_replays_idempotently() {
    let turn_seq = Arc::new(AtomicUsize::new(0));
    let turn_srv = turn_seq.clone();

    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let seq = turn_srv.clone();
            async move {
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                let last_role = msgs.last().and_then(|m| m["role"].as_str()).unwrap_or("");
                if last_role == "tool" {
                    return axum::Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": "已收口。"}}]
                    }));
                }
                let all_text = msgs
                    .iter()
                    .filter_map(|m| m["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                let gid = extract_goal_id(&all_text).unwrap();
                if n == 1 {
                    return axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_wo_deadlock",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "title": "门禁构建与回归",
                                            "instruction": "cargo test"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }));
                }
                axum::Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_goal_done",
                                "type": "function",
                                "function": {
                                    "name": "manage_goal",
                                    "arguments": json!({
                                        "action": "complete",
                                        "goal_id": gid,
                                        "summary": "人工补跑交付已闭环验收。"
                                    }).to_string()
                                }
                            }]
                        }
                    }]
                }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_llm).await;
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{addr}/v1/chat/completions"),
                "model": "mock-brain",
                "api_key": "sk-mock"
            }
        })),
    )
    .await;
    assert_eq!(st_m, StatusCode::OK);

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"id": "devbox", "name": "DevBox", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &node_token, Some("kind:pc | agent:codex")).await;

    let (_, proj_body) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"name": "core-svc", "scope": "personal", "repo_path": "/tmp/core-svc"})),
    )
    .await;
    let proj_id = proj_body["id"].as_str().unwrap().to_owned();

    // 1) Deadlock scenario A: code-project Goal with `max_iterations = 1, max_work_orders = 1`
    //    hits non-recoverable `sandbox` + failed gate receipt -> Task `failed`, Goal `blocked` at exhausted budget.
    let goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "异常终态手动交付破除死锁".into(),
            objective: "自动路径失败熔断后由人工交付确定性收口到 done".into(),
            project: Some(proj_id.clone()),
            risk_tier: Some(1),
            max_iterations: Some(1),
            max_work_orders: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    agenct_hub::goals::spawn_goal_driver(hub.clone(), "u-alice".into(), goal.id.clone());

    let mut failed_tid = String::new();
    let mut lease_fail = String::new();
    for _ in 0..120 {
        let (_, pol) = node_poll_work(&router, &node_token, None).await;
        if let Some(tid) = pol["job"]["task_id"].as_str() {
            failed_tid = tid.to_owned();
            lease_fail = pol["job"]["lease_token"].as_str().unwrap().to_owned();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(!failed_tid.is_empty());

    let (st_fail_sub, _) = node_submit_result(
        &router,
        &node_token,
        &failed_tid,
        json!({
            "lease_token": lease_fail,
            "request_id": "deadlock-fail-1",
            "expected_revision": 1,
            "status": "failed",
            "blocked_reason": "sandbox network restricted",
            "content": "gate failed",
            "receipt": {
                "outcome": "blocked",
                "failure_kind": "sandbox",
                "files_changed": ["src/lib.rs"],
                "gates": [{"name": "rust_test", "status": "fail", "secs": 1.2, "error": "network denied"}],
                "summary": "沙箱阻断导致门禁失败"
            }
        }),
    )
    .await;
    assert_eq!(st_fail_sub, StatusCode::OK);
    let blocked_g = wait_for_goal_status(&router, &alice_c, &goal.id, "blocked").await;
    assert_eq!(blocked_g["status"], "blocked");
    assert_eq!(blocked_g["iterations_used"], 1);

    // Human manually delivers `failed_tid`: must unblock Goal, extend wakeup budget by 1,
    // supersede the failed gate receipt with `manual_deliver: pass`, and converge Goal -> `done`!
    let (st_recov, recov_body) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{failed_tid}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "deliver", "result": "宿主机离线复测全绿并确认通过"})),
    )
    .await;
    assert_eq!(st_recov, StatusCode::OK);
    assert_eq!(recov_body["status"], "done");

    let converged_g = wait_for_goal_status(&router, &alice_c, &goal.id, "done").await;
    assert_eq!(converged_g["status"], "done");

    // Repeated manual `deliver` calls with the SAME result (even after Goal reached `done`) MUST be idempotent!
    let pre_rev: i64 = hub
        .db
        .read({
            let tid = failed_tid.clone();
            move |conn| {
                Ok(
                    conn.query_row("SELECT revision FROM tasks WHERE id = ?1", [&tid], |r| {
                        r.get(0)
                    })?,
                )
            }
        })
        .await
        .unwrap();
    let pre_fact_cnt = converged_g["facts"].as_array().unwrap().len();
    for _ in 0..2 {
        let (st_idem, idem_body) = req_json(
            &router,
            "POST",
            &format!("/api/tasks/{failed_tid}/action"),
            Some(&alice_c),
            Some(&alice_csrf),
            Some(json!({"action": "deliver", "result": "宿主机离线复测全绿并确认通过"})),
        )
        .await;
        assert_eq!(st_idem, StatusCode::OK);
        assert_eq!(idem_body["status"], "done");
        assert_eq!(idem_body["replayed"], true);
    }
    let post_rev: i64 = hub
        .db
        .read({
            let tid = failed_tid.clone();
            move |conn| {
                Ok(
                    conn.query_row("SELECT revision FROM tasks WHERE id = ?1", [&tid], |r| {
                        r.get(0)
                    })?,
                )
            }
        })
        .await
        .unwrap();
    assert_eq!(
        post_rev, pre_rev,
        "idempotent replay must not bump task revision"
    );
    let (_, goals_after) = req_json(&router, "GET", "/api/goals", Some(&alice_c), None, None).await;
    let g_after = goals_after
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == goal.id)
        .unwrap();
    assert_eq!(
        g_after["facts"].as_array().unwrap().len(),
        pre_fact_cnt,
        "idempotent replay must not append duplicate goal_facts"
    );

    // 2) Deadlock scenario B: Lease-expired refunded task at hard ceiling `iterations_used = 12`
    //    AND unconverged cross-user `done` task without peer delivery.
    let ceil_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "硬上限12轮与租约中断手动收口".into(),
            objective: "即使达自治轮数硬上限且租约过期退回预算，手动交付仍直接收口为 done".into(),
            risk_tier: Some(1),
            max_iterations: Some(12),
            max_work_orders: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ceil_gid = ceil_goal.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE goals SET iterations_used = 12 WHERE id = ?1",
                [&ceil_gid],
            )?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let b = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &ceil_gid,
                "tsk_ceil_exp",
                "上限收尾单",
                4000,
            )?;
            assert!(matches!(
                b,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_ceil_exp",
                "u-alice",
                "u-alice",
                "devbox",
                "上限收尾单",
                "verify final",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&ceil_gid),
                    ..Default::default()
                },
                4000,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, w_ceil) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(w_ceil["job"]["task_id"], "tsk_ceil_exp");
    hub.db
        .write(|conn| {
            conn.execute(
                "UPDATE node_jobs SET lease_until = 0 WHERE task_id = 'tsk_ceil_exp'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    agenct_hub::nodes::reap_expired_leases(&hub).await;
    let ceil_blocked = wait_for_goal_status(&router, &alice_c, &ceil_goal.id, "blocked").await;
    assert_eq!(ceil_blocked["work_orders_used"], 0);

    let (st_ceil_deliv, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_ceil_exp/action",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "deliver", "result": "12轮上限工单由人工核验兜底收口"})),
    )
    .await;
    assert_eq!(st_ceil_deliv, StatusCode::OK);
    let ceil_done = wait_for_goal_status(&router, &alice_c, &ceil_goal.id, "done").await;
    assert_eq!(ceil_done["status"], "done");
    assert_eq!(ceil_done["work_orders_used"], 1);

    // Unconverged legacy cross-user `done` row (no peer delivery message/audit yet):
    // manual `deliver` deterministically completes peer delivery and replays idempotently.
    hub.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, title, instruction, status, result, revision, created_at, updated_at)
                 VALUES ('tsk_unconv_done', 'u-alice', 'u-bob', '来自 Alice 的协作：核查延迟', 'check p99', 'done', 'internal raw', 1, 5000, 5000)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, alice_pre_boot) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    let unconv_view = alice_pre_boot["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "tsk_unconv_done")
        .unwrap();
    assert_eq!(unconv_view["status"], "pending");
    assert!(unconv_view["result"].is_null());

    for idx in 0..2 {
        let (st_u, body_u) = req_json(
            &router,
            "POST",
            "/api/tasks/tsk_unconv_done/action",
            Some(&bob_c),
            Some(&bob_csrf),
            Some(json!({"action": "deliver", "result": "P99 已回落至 42ms"})),
        )
        .await;
        assert_eq!(st_u, StatusCode::OK);
        if idx == 1 {
            assert_eq!(body_u["replayed"], true);
        }
    }
    let (_, alice_post_boot) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    let conv_view = alice_post_boot["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "tsk_unconv_done")
        .unwrap();
    assert_eq!(conv_view["status"], "done");
    assert_eq!(conv_view["result"], "P99 已回落至 42ms");

    // Cross-user task anomalously carrying requester's `goal_id` MUST NEVER inject executor's receipts/notes into requester's Goal!
    let iso_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "跨人任务隔离护栏".into(),
            objective: "他人执行的跨人任务不得污染发起人自主目标账本".into(),
            auto_start: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let iso_gid = iso_goal.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                 VALUES ('tsk_cross_goal_spoof', 'u-alice', 'u-bob', ?1, '跨人伪造目标关联', 'noop', 'pending', 0, 6000, 6000)",
                [&iso_gid],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (st_cg, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_cross_goal_spoof/action",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"action": "deliver", "result": "bob-private-goal-fact-attempt"})),
    )
    .await;
    assert_eq!(st_cg, StatusCode::OK);
    let (_, alice_goals_iso) =
        req_json(&router, "GET", "/api/goals", Some(&alice_c), None, None).await;
    let iso_after = alice_goals_iso
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == iso_goal.id)
        .unwrap();
    assert_eq!(iso_after["status"], "waiting");
    assert!(
        iso_after["facts"].as_array().unwrap().is_empty(),
        "cross-user task delivery must never write facts into requester's Goal"
    );

    server.abort();
}

#[tokio::test]
async fn startup_recovery_reaps_leases_refunds_budget_and_preserves_bystander_goals() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "agenct-r6-startup-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("agenct.sqlite3");

    let mut cfg1 = test_config("https://git.example.com");
    cfg1.data_dir = tmp_dir.clone();
    cfg1.database_path = db_path.clone();

    let (
        cookie,
        csrf,
        node_token,
        live_lease,
        exp_goal_id,
        live_goal_id,
        bystander_id,
        active_goal_id,
        orphan_wait_id,
    ) = {
        let hub1 = Hub::open(cfg1).unwrap();
        let (cookie, csrf) = seed_user(&hub1, "u-alice", "alice", "Alice", true).await;
        let _ = seed_user(&hub1, "u-bob", "bob", "Bob", false).await;
        let router1 = app(hub1.clone());

        let (_, node_body) = req_json(
            &router1,
            "POST",
            "/api/nodes",
            Some(&cookie),
            Some(&csrf),
            Some(json!({"id": "node-exp", "name": "NodeExp", "kind": "pc"})),
        )
        .await;
        let exp_node_token = node_body["token"].as_str().unwrap().to_owned();
        let _ = node_poll_work(
            &router1,
            &exp_node_token,
            Some("kind:pc | agent:codex | elevated:1"),
        )
        .await;

        let (_, live_node_body) = req_json(
            &router1,
            "POST",
            "/api/nodes",
            Some(&cookie),
            Some(&csrf),
            Some(json!({"id": "node-live", "name": "NodeLive", "kind": "pc"})),
        )
        .await;
        let live_node_token = live_node_body["token"].as_str().unwrap().to_owned();
        let _ = node_poll_work(&router1, &live_node_token, Some("kind:pc | agent:codex")).await;

        // 1) Goal with running task whose lease expires across restart (`max_work_orders = 1`) + unused approval code.
        let exp_goal = agenct_hub::goals::create_goal_service(
            &hub1,
            "u-alice",
            agenct_hub::goals::CreateGoalInput {
                title: "重启过期租约目标".into(),
                objective: "启动恢复须退回工单预算并写入中断回执".into(),
                max_work_orders: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let exp_gid = exp_goal.id.clone();

        // 2) Goal with running task holding a valid unexpired future lease across restart.
        let live_goal = agenct_hub::goals::create_goal_service(
            &hub1,
            "u-alice",
            agenct_hub::goals::CreateGoalInput {
                title: "重启存活租约目标".into(),
                objective: "未过期租约在快速重启后必须继续有效".into(),
                max_work_orders: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let live_gid = live_goal.id.clone();

        // 3) Bystander `wait_human` Goal owning an old historical `failed` task + cross-user failed task.
        let bystander = agenct_hub::goals::create_goal_service(
            &hub1,
            "u-alice",
            agenct_hub::goals::CreateGoalInput {
                title: "重启旁路待拍板目标".into(),
                objective: "历史失败单不得在重启时把待人工拍板目标误伤为 blocked".into(),
                auto_start: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let bystander = agenct_hub::goals::pause_or_block_goal_with_options_service(
            &hub1,
            "u-alice",
            &bystander.id,
            "waiting",
            "请确认部署窗口",
            &["今晚发布".into(), "明早发布".into()],
        )
        .await
        .unwrap();
        let bys_gid = bystander.id.clone();

        // 4) Active Goal whose in-memory orchestration turn is interrupted by Hub restart.
        let active_goal = agenct_hub::goals::create_goal_service(
            &hub1,
            "u-alice",
            agenct_hub::goals::CreateGoalInput {
                title: "重启中断调度回合目标".into(),
                objective: "无在途工单的 active 目标在重启后应收口为可恢复的 blocked".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 5) Node-waiting Goal whose child task already terminated without a `receipt` fact (orphaned budget slot).
        let orphan_wait = agenct_hub::goals::create_goal_service(
            &hub1,
            "u-alice",
            agenct_hub::goals::CreateGoalInput {
                title: "遗留孤儿等待节点目标".into(),
                objective: "启动时收敛无在途工单的等待态并退回未平账工单额度".into(),
                max_work_orders: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let orp_gid = orphan_wait.id.clone();

        let exp_gid_db = exp_gid.clone();
        let live_gid_db = live_gid.clone();
        let bys_gid_db = bys_gid.clone();
        let orp_gid_db = orp_gid.clone();
        hub1.db
            .write(move |conn| {
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let b1 = agenct_hub::goals::bind_work_order_in_tx(
                    &tx,
                    "u-alice",
                    &exp_gid_db,
                    "tsk_r6_exp",
                    "跨重启过期工单",
                    1500,
                )?;
                assert!(matches!(
                    b1,
                    agenct_hub::goals::GoalBindOutcome::Bound { .. }
                ));
                agenct_hub::nodes::create_task_and_enqueue_in_tx(
                    &tx,
                    "tsk_r6_exp",
                    "u-alice",
                    "u-alice",
                    "node-exp",
                    "跨重启过期工单",
                    "cargo check",
                    "manual",
                    agenct_hub::nodes::EnqueueOptions {
                        goal_id: Some(&exp_gid_db),
                        ..Default::default()
                    },
                    1500,
                )?;

                let b2 = agenct_hub::goals::bind_work_order_in_tx(
                    &tx,
                    "u-alice",
                    &live_gid_db,
                    "tsk_r6_live",
                    "跨重启存活工单",
                    1500,
                )?;
                assert!(matches!(
                    b2,
                    agenct_hub::goals::GoalBindOutcome::Bound { .. }
                ));
                agenct_hub::nodes::create_task_and_enqueue_in_tx(
                    &tx,
                    "tsk_r6_live",
                    "u-alice",
                    "u-alice",
                    "node-live",
                    "跨重启存活工单",
                    "cargo test",
                    "manual",
                    agenct_hub::nodes::EnqueueOptions {
                        goal_id: Some(&live_gid_db),
                        ..Default::default()
                    },
                    1500,
                )?;

                let b5 = agenct_hub::goals::bind_work_order_in_tx(
                    &tx,
                    "u-alice",
                    &orp_gid_db,
                    "tsk_r6_raw_fail",
                    "未写回执的历史异常失败单",
                    1500,
                )?;
                assert!(matches!(
                    b5,
                    agenct_hub::goals::GoalBindOutcome::Bound { .. }
                ));
                tx.execute(
                    "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                     VALUES ('tsk_r6_raw_fail', 'u-alice', 'u-alice', ?1, '未写回执的历史异常失败单', 'noop', 'failed', 1, 1500, 1500)",
                    [&orp_gid_db],
                )?;

                tx.execute(
                    "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                     VALUES ('tsk_r6_bys_hist', 'u-alice', 'u-alice', ?1, '历史失败单', 'noop', 'failed', 1, 1200, 1200)",
                    [&bys_gid_db],
                )?;
                tx.execute(
                    "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                     VALUES ('tsk_r6_bys_cross', 'u-alice', 'u-bob', ?1, '跨人失败单', 'noop', 'failed', 1, 1200, 1200)",
                    [&bys_gid_db],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();

        let (_, w_exp) = node_poll_work(&router1, &exp_node_token, None).await;
        assert_eq!(w_exp["job"]["task_id"], "tsk_r6_exp");
        let (_, w_live) = node_poll_work(&router1, &live_node_token, None).await;
        assert_eq!(w_live["job"]["task_id"], "tsk_r6_live");
        let live_lease = w_live["job"]["lease_token"].as_str().unwrap().to_owned();

        let code_hash = agenct_hub::collab::approval_code_hash("u-alice", "R6EX01");
        hub1.db
            .write(move |conn| {
                conn.execute(
                    "UPDATE node_jobs SET lease_until = 1 WHERE task_id = 'tsk_r6_exp'",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO elevate_approvals(task_id, user_id, code_hash, expires_at, used_at, created_at)
                     VALUES ('tsk_r6_exp', 'u-alice', ?1, 9999999999, NULL, 1500)",
                    [&code_hash],
                )?;
                conn.execute(
                    "INSERT INTO cron_jobs(id, user_id, interval_minutes, instruction, last_status, fail_count, created_at)
                     VALUES ('crn_r6_ok', 'u-alice', 60, 'digest', 'running', 0, 1000),
                            ('crn_r6_cap', 'u-alice', 60, 'exhausted', 'running', ?1, 1000)",
                    [agenct_hub::automation::CRON_MAX_RETRIES],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        drop(router1);
        drop(hub1);
        (
            cookie,
            csrf,
            live_node_token,
            live_lease,
            exp_gid,
            live_gid,
            bys_gid,
            active_goal.id,
            orp_gid,
        )
    };

    // Reopen Hub on the SAME file-backed SQLite store (exercising WAL writer + reader connections).
    let mut cfg2 = test_config("https://git.example.com");
    cfg2.data_dir = tmp_dir.clone();
    cfg2.database_path = db_path.clone();
    let hub2 = Hub::open(cfg2).unwrap();
    let router2 = app(hub2.clone());

    let (st_g, goals_val) =
        req_json(&router2, "GET", "/api/goals", Some(&cookie), None, None).await;
    assert_eq!(st_g, StatusCode::OK);
    let goals_arr = goals_val.as_array().unwrap();
    let find_goal = |id: &str| goals_arr.iter().find(|g| g["id"] == id).unwrap();

    // 1) Expired-lease Goal: blocked, `work_orders_used` refunded to 0, `timeout` receipt recorded, approval invalidated.
    let g_exp = find_goal(&exp_goal_id);
    assert_eq!(g_exp["status"], "blocked");
    assert_eq!(
        g_exp["work_orders_used"], 0,
        "startup lease expiry must refund work_orders_used: {g_exp}"
    );
    assert!(
        g_exp["facts"].as_array().unwrap().iter().any(|f| {
            f["kind"] == "receipt"
                && f["source_id"] == "tsk_r6_exp"
                && f["payload"]["failure_kind"] == "timeout"
                && f["payload"]["budget_refunded"] == true
        }),
        "startup lease expiry must append structured refunded receipt fact: {g_exp}"
    );
    assert!(
        agenct_hub::collab::consume_approval_code(&hub2, "u-alice", "R6EX01")
            .await
            .is_err(),
        "startup orphan recovery must invalidate dangling elevate_approvals"
    );

    // Retrying `tsk_r6_exp` after restart cleanly re-reserves 1 slot within `max_work_orders = 1`!
    let (st_retry, _) = req_json(
        &router2,
        "POST",
        "/api/tasks/tsk_r6_exp/action",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "node-exp"})),
    )
    .await;
    assert_eq!(st_retry, StatusCode::OK);
    let after_retry = wait_for_goal_status(&router2, &cookie, &exp_goal_id, "waiting").await;
    assert_eq!(after_retry["work_orders_used"], 1);

    // 2) Unexpired live-lease Goal: stays `waiting`, task stays `running`, and node submits cleanly after restart.
    let g_live = find_goal(&live_goal_id);
    assert_eq!(g_live["status"], "waiting");
    assert_eq!(g_live["work_orders_used"], 1);
    let (st_live_sub, _) = node_submit_result(
        &router2,
        &node_token,
        "tsk_r6_live",
        json!({
            "lease_token": live_lease,
            "request_id": "live-after-restart",
            "expected_revision": 1,
            "status": "completed",
            "content": "survived hub restart cleanly"
        }),
    )
    .await;
    assert_eq!(st_live_sub, StatusCode::OK);

    // 3) Bystander `wait_human` Goal with historical failed tasks: MUST stay `waiting` with options intact!
    let g_bys = find_goal(&bystander_id);
    assert_eq!(
        g_bys["status"], "waiting",
        "bystander wait_human goal must not be clobbered on restart: {g_bys}"
    );
    assert_eq!(g_bys["pending_decision"]["kind"], "decision");
    assert_eq!(
        g_bys["pending_decision"]["options"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 4) Interrupted `active` Goal: converged to `blocked` and recoverable via `resume`.
    let g_act = find_goal(&active_goal_id);
    assert_eq!(g_act["status"], "blocked");
    assert_eq!(g_act["pending_decision"]["kind"], "blocked");
    let (st_res_act, _) = req_json(
        &router2,
        "POST",
        &format!("/api/goals/{active_goal_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "resume", "note": "重启后恢复调度"})),
    )
    .await;
    assert_eq!(st_res_act, StatusCode::OK);

    // 5) Orphaned node-waiting Goal with unclosed failed task: converged to `blocked` and budget refunded to 0.
    let g_orp = find_goal(&orphan_wait_id);
    assert_eq!(g_orp["status"], "blocked");
    assert_eq!(g_orp["work_orders_used"], 0);

    // 6) Cron restart retry respects `CRON_MAX_RETRIES`.
    let (retry_ok, retry_cap): (Option<i64>, Option<i64>) = hub2
        .db
        .read(|conn| {
            let r1: Option<i64> = conn.query_row(
                "SELECT next_retry_at FROM cron_jobs WHERE id = 'crn_r6_ok'",
                [],
                |r| r.get(0),
            )?;
            let r2: Option<i64> = conn.query_row(
                "SELECT next_retry_at FROM cron_jobs WHERE id = 'crn_r6_cap'",
                [],
                |r| r.get(0),
            )?;
            Ok((r1, r2))
        })
        .await
        .unwrap();
    assert!(retry_ok.is_some());
    assert!(
        retry_cap.is_none(),
        "cron exceeding CRON_MAX_RETRIES on restart must clear next_retry_at"
    );

    drop(router2);
    drop(hub2);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn goal_task_terminal_edge_cases_cross_user_isolation_and_sibling_reap() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (_, alice_node) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"id": "alice-box", "name": "AliceBox", "kind": "pc"})),
    )
    .await;
    let alice_tok = alice_node["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(
        &router,
        &alice_tok,
        Some("kind:pc | agent:codex | elevated:1"),
    )
    .await;

    let (_, bob_node) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"id": "bob-box", "name": "BobBox", "kind": "pc"})),
    )
    .await;
    let bob_tok = bob_node["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &bob_tok, Some("kind:pc | agent:codex")).await;

    // 1) Cross-user running task anomalously referencing Alice's `goal_id`:
    //    - MUST NOT block Alice from `wait_human`, `complete`, or `pause`/`cancel`!
    //    - Alice pausing/canceling her Goal MUST NOT cancel Bob's task or revoke Bob's lease!
    let iso_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "跨人异常挂载隔离目标".into(),
            objective: "跨人 running 工单绝不可死锁目标或被目标暂停误取消".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let iso_gid = iso_goal.id.clone();
    hub.db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_bob_spoof_run",
                "u-alice",
                "u-bob",
                "bob-box",
                "Bob执行的协作单",
                "check metrics",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&iso_gid),
                    ..Default::default()
                },
                2000,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, bob_claimed) = node_poll_work(&router, &bob_tok, None).await;
    assert_eq!(bob_claimed["job"]["task_id"], "tsk_bob_spoof_run");
    let bob_lease = bob_claimed["job"]["lease_token"]
        .as_str()
        .unwrap()
        .to_owned();

    // Alice can pause and complete her Goal despite Bob's running task; Bob's lease stays valid!
    let paused_iso = agenct_hub::goals::pause_or_block_goal_service(
        &hub,
        "u-alice",
        &iso_goal.id,
        "waiting",
        "等待人工确认",
    )
    .await
    .unwrap();
    assert_eq!(paused_iso.status, "waiting");
    let (st_p_iso, _) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", iso_goal.id),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "pause", "note": "暂停自身目标"})),
    )
    .await;
    assert_eq!(st_p_iso, StatusCode::OK);
    let (st_bob_renew, _) = node_renew_lease(
        &router,
        &bob_tok,
        "tsk_bob_spoof_run",
        json!({"lease_token": bob_lease, "expected_revision": 1, "stage": "still running"}),
    )
    .await;
    assert_eq!(
        st_bob_renew,
        StatusCode::OK,
        "pausing Alice's goal must never revoke Bob's cross-user task lease"
    );
    let (st_c_iso, _) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", iso_goal.id),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "complete", "note": "人工直接结项"})),
    )
    .await;
    assert_eq!(st_c_iso, StatusCode::OK);

    // 2) Parallel sibling tasks: `tsk_sib_exp` lease expires while `tsk_sib_ok` is manually delivered:
    //    `tsk_sib_exp`'s budget slot is refunded (`2 -> 1`) with a `timeout` receipt, and parallel-wait
    //    `pending_decision` is suppressed while a live sibling runs, then surfaces recovery if none remain!
    let sib_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "并行子单过期与手动交付收口".into(),
            objective: "手动交付须回收过期兄弟工单预算并保持账本一致".into(),
            max_iterations: Some(12),
            max_work_orders: Some(2),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let sib_gid = sib_goal.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE goals SET iterations_used = 12 WHERE id = ?1",
                [&sib_gid],
            )?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let b1 = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &sib_gid,
                "tsk_sib_exp",
                "过期兄弟单",
                3000,
            )?;
            assert!(matches!(
                b1,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_sib_exp",
                "u-alice",
                "u-alice",
                "alice-box",
                "过期兄弟单",
                "run a",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&sib_gid),
                    ..Default::default()
                },
                3000,
            )?;
            tx.execute(
                "UPDATE node_jobs SET status = 'running', lease_hash = 'dead', lease_until = 1 WHERE task_id = 'tsk_sib_exp'",
                [],
            )?;
            agenct_hub::goals::append_fact_in_tx(
                &tx,
                &sib_gid,
                "work_order",
                "tsk_sib_manual",
                "手动交付兄弟单",
                &json!({"task_id": "tsk_sib_manual"}),
                3001,
            )?;
            tx.execute(
                "UPDATE goals SET work_orders_used = 2 WHERE id = ?1",
                [&sib_gid],
            )?;
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_sib_manual",
                "u-alice",
                "u-alice",
                "alice-box",
                "手动交付兄弟单",
                "run b",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&sib_gid),
                    ..Default::default()
                },
                3001,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    let (st_sib_deliv, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_sib_manual/action",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "deliver", "result": "手动交付主单并自动回收过期兄弟单"})),
    )
    .await;
    assert_eq!(st_sib_deliv, StatusCode::OK);
    let sib_done = wait_for_goal_status(&router, &alice_c, &sib_goal.id, "done").await;
    assert_eq!(
        sib_done["work_orders_used"], 1,
        "expired sibling slot must be refunded during manual_deliver: {sib_done}"
    );
    assert!(
        sib_done["facts"].as_array().unwrap().iter().any(|f| {
            f["kind"] == "receipt"
                && f["source_id"] == "tsk_sib_exp"
                && f["payload"]["budget_refunded"] == true
        }),
        "expired sibling must leave structured refunded receipt fact"
    );

    // Verify `derive_pending_decision` suppresses human prompt while a parallel sibling is live,
    // and surfaces a `blocked` recovery prompt if node-waiting has zero in-flight tasks left.
    let pw_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "节点等待态决策提示核验".into(),
            objective: "核验并行等待与空转等待态的决策提示".into(),
            auto_start: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let pw_gid = pw_goal.id.clone();
    let (pd_while_running, pd_when_stranded) = hub
        .db
        .write(move |conn| {
            conn.execute(
                "UPDATE goals SET status = 'waiting', waiting_reason = '人工已交付受阻工单，等待其余并行工单完成' WHERE id = ?1",
                [&pw_gid],
            )?;
            conn.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                 VALUES ('tsk_pw_live', 'u-alice', 'u-alice', ?1, '并行运行单', 'noop', 'running', 1, 3500, 3500)",
                [&pw_gid],
            )?;
            let v1 = agenct_hub::goals::get_goal_sync(conn, "u-alice", &pw_gid)?.unwrap();
            conn.execute("UPDATE tasks SET status = 'failed' WHERE id = 'tsk_pw_live'", [])?;
            let v2 = agenct_hub::goals::get_goal_sync(conn, "u-alice", &pw_gid)?.unwrap();
            Ok((v1.pending_decision, v2.pending_decision))
        })
        .await
        .unwrap();
    assert!(
        pd_while_running.is_none(),
        "parallel sibling wait must not emit false paused prompt while sibling runs"
    );
    assert_eq!(
        pd_when_stranded.as_ref().map(|d| d.kind.as_str()),
        Some("blocked"),
        "stranded node-wait with zero in-flight tasks must expose recovery prompt"
    );

    // 3) Auto-reaping expired lease on `resume`, stale `elevate_approvals` invalidation on normal retry
    //    completion & terminal Goal actions, and `i64::MAX` revision saturation on `cancel_task`!
    let edge_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "直接恢复过期单与审批码清理".into(),
            objective: "无需等后台定时器即可直接恢复过期租约目标并清理悬挂审批码".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let edge_gid = edge_goal.id.clone();
    hub.db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let _ = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &edge_gid,
                "tsk_edge_1",
                "待验证工单",
                4000,
            )?;
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_edge_1",
                "u-alice",
                "u-alice",
                "alice-box",
                "待验证工单",
                "ssh restricted",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&edge_gid),
                    ..Default::default()
                },
                4000,
            )?;
            tx.execute(
                "UPDATE node_jobs SET status = 'running', lease_hash = 'exp', lease_until = 1 WHERE task_id = 'tsk_edge_1'",
                [],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    // Without calling `reap_expired_leases`, user clicks `resume` directly: auto-reaps `tsk_edge_1` and succeeds!
    let (st_res_exp, res_exp_body) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", edge_goal.id),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "resume", "note": "无需等30s定时器直接恢复"})),
    )
    .await;
    assert_eq!(st_res_exp, StatusCode::OK, "{res_exp_body}");
    assert_eq!(res_exp_body["work_orders_used"], 0);

    // Retry `tsk_edge_1`, fail with `blocked_reason` (issues `/approve <code>`), then retry normally & complete:
    // the old `/approve` row MUST be marked `used_at IS NOT NULL` upon normal completion!
    let (st_re1, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_edge_1/action",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "assign_node", "node_id": "alice-box"})),
    )
    .await;
    assert_eq!(st_re1, StatusCode::OK);
    let (_, w_e1) = node_poll_work(&router, &alice_tok, None).await;
    let l_e1 = w_e1["job"]["lease_token"].as_str().unwrap().to_owned();
    let r_e1 = w_e1["job"]["task_revision"].as_i64().unwrap();
    let (st_fb, _) = node_submit_result(
        &router,
        &alice_tok,
        "tsk_edge_1",
        json!({
            "lease_token": l_e1,
            "request_id": "edge-sb-1",
            "expected_revision": r_e1,
            "status": "failed",
            "blocked_reason": "sandbox blocked",
            "content": "denied"
        }),
    )
    .await;
    assert_eq!(st_fb, StatusCode::OK);

    let (st_re2, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_edge_1/action",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "assign_node", "node_id": "alice-box"})),
    )
    .await;
    assert_eq!(st_re2, StatusCode::OK);
    let (_, w_e2) = node_poll_work(&router, &alice_tok, None).await;
    let l_e2 = w_e2["job"]["lease_token"].as_str().unwrap().to_owned();
    let r_e2 = w_e2["job"]["task_revision"].as_i64().unwrap();
    let (st_ok2, _) = node_submit_result(
        &router,
        &alice_tok,
        "tsk_edge_1",
        json!({
            "lease_token": l_e2,
            "request_id": "edge-ok-2",
            "expected_revision": r_e2,
            "status": "completed",
            "content": "completed without elevation"
        }),
    )
    .await;
    assert_eq!(st_ok2, StatusCode::OK);
    let unused_after_ok: i64 = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM elevate_approvals WHERE task_id = 'tsk_edge_1' AND used_at IS NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        unused_after_ok, 0,
        "normal task completion must invalidate prior unused elevate_approvals"
    );

    // Goal cancel invalidates unused `elevate_approvals` even on already-failed tasks, and `cancel`
    // on a task with `revision = i64::MAX` saturates cleanly without overflow!
    let edge_gid2 = edge_goal.id.clone();
    let c2_hash = agenct_hub::collab::approval_code_hash("u-alice", "R6CN02");
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                 VALUES ('tsk_failed_with_code', 'u-alice', 'u-alice', ?1, '失败残留审批单', 'noop', 'failed', 1, 5000, 5000),
                        ('tsk_cancel_max_rev', 'u-alice', 'u-alice', NULL, '极大修订号取消单', 'noop', 'running', ?2, 5000, 5000)",
                rusqlite::params![edge_gid2, i64::MAX],
            )?;
            conn.execute(
                "INSERT INTO elevate_approvals(task_id, user_id, code_hash, expires_at, used_at, created_at)
                 VALUES ('tsk_failed_with_code', 'u-alice', ?1, 9999999999, NULL, 5000)",
                [&c2_hash],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (st_can_goal, _) = req_json(
        &router,
        "POST",
        &format!("/api/goals/{}/action", edge_goal.id),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "cancel"})),
    )
    .await;
    assert_eq!(st_can_goal, StatusCode::OK);
    assert!(
        agenct_hub::collab::consume_approval_code(&hub, "u-alice", "R6CN02")
            .await
            .is_err(),
        "canceling Goal must invalidate unused elevate_approvals on failed child tasks"
    );

    let (st_max_can, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_cancel_max_rev/action",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "cancel"})),
    )
    .await;
    assert_eq!(
        st_max_can,
        StatusCode::OK,
        "canceling task at i64::MAX revision must saturate without overflow"
    );
}

#[tokio::test]
async fn same_tx_reap_on_dispatch_and_manual_retry_preserves_accurate_work_orders_used() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "atomic-box", "name": "AtomicBox", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | agent:codex | elevated:1"),
    )
    .await;

    // --- (a.1) Same-transaction dispatch (`bind_work_order_in_tx`):
    //     1 completed task (1 slot) + 1 expired running task (1 slot, `work_orders_used = 2`)
    //     + rolled-back mid-tx failed dispatch attempt -> subsequent dispatch reaps expired slot
    //     first (`2 -> 1`) and atomically reserves `+1` (`1 -> 2`), never overwriting with stale `3`!
    let disp_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "同事务派发回收防覆盖".into(),
            objective: "验证 bind_work_order_in_tx 先退费再原子+1，绝不写回陈旧快照".into(),
            max_work_orders: Some(3),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let disp_gid = disp_goal.id.clone();
    let used_after_same_tx_disp: i64 = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let b1 = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &disp_gid,
                "tsk_disp_done1",
                "已完成前置单",
                1000,
            )?;
            assert!(matches!(
                b1,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_disp_done1",
                "u-alice",
                "u-alice",
                "atomic-box",
                "已完成前置单",
                "echo ok",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&disp_gid),
                    ..Default::default()
                },
                1000,
            )?;
            tx.execute(
                "UPDATE tasks SET status = 'done' WHERE id = 'tsk_disp_done1'",
                [],
            )?;
            let _ = agenct_hub::goals::on_task_finished_in_tx(
                &tx,
                "u-alice",
                "tsk_disp_done1",
                "已完成前置单",
                "done",
                None,
                "ok",
                1001,
            )?;

            let b2 = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &disp_gid,
                "tsk_disp_exp2",
                "同事务待回收过期单",
                1002,
            )?;
            assert!(matches!(
                b2,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_disp_exp2",
                "u-alice",
                "u-alice",
                "atomic-box",
                "同事务待回收过期单",
                "sleep 999",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&disp_gid),
                    ..Default::default()
                },
                1002,
            )?;
            // Simulate expired lease while Goal is `active` for next dispatch (before 30s background reap).
            tx.execute(
                "UPDATE node_jobs SET status = 'running', lease_hash = 'exp', lease_until = 1 WHERE task_id = 'tsk_disp_exp2'",
                [],
            )?;
            tx.execute(
                "UPDATE goals SET status = 'active', waiting_reason = '' WHERE id = ?1",
                [&disp_gid],
            )?;

            // Mid-tx failed dispatch inside a nested savepoint rolls back cleanly; next bind in the
            // same transaction reaps `tsk_disp_exp2` (`2 -> 1`) and reserves `tsk_disp_ok3` (`1 -> 2`).
            tx.execute_batch("SAVEPOINT aborted_dispatch;")?;
            let b_abort = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &disp_gid,
                "tsk_disp_aborted",
                "中途失败回滚单",
                1003,
            )?;
            assert!(matches!(
                b_abort,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            tx.execute_batch(
                "ROLLBACK TO SAVEPOINT aborted_dispatch; RELEASE SAVEPOINT aborted_dispatch;",
            )?;

            let b3 = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &disp_gid,
                "tsk_disp_ok3",
                "新派发有效单",
                1004,
            )?;
            assert!(matches!(
                b3,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_disp_ok3",
                "u-alice",
                "u-alice",
                "atomic-box",
                "新派发有效单",
                "cargo check",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&disp_gid),
                    ..Default::default()
                },
                1004,
            )?;
            let used: i64 = tx.query_row(
                "SELECT work_orders_used FROM goals WHERE id = ?1",
                [&disp_gid],
                |r| r.get(0),
            )?;
            tx.commit()?;
            Ok(used)
        })
        .await
        .unwrap();
    assert_eq!(
        used_after_same_tx_disp, 2,
        "same-tx expired reap + dispatch must leave work_orders_used = 2 (not stale 3)"
    );

    // --- (c) Tight `max_work_orders = 1`: expired task refunded in-tx NEVER misjudges `BudgetExhausted`
    //     on either `bind_work_order_in_tx` (dispatch) OR `assign_node` / `retry_elevated` (manual retry)!
    let tight_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "单额度退费再派发与重试".into(),
            objective: "退费后计数为0，紧接着派单与重试均不得误判预算耗尽".into(),
            max_work_orders: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let tight_gid = tight_goal.id.clone();
    hub.db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let b1 = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &tight_gid,
                "tsk_tight_exp1",
                "首单过期",
                2000,
            )?;
            assert!(matches!(
                b1,
                agenct_hub::goals::GoalBindOutcome::Bound { .. }
            ));
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_tight_exp1",
                "u-alice",
                "u-alice",
                "atomic-box",
                "首单过期",
                "run 1",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&tight_gid),
                    ..Default::default()
                },
                2000,
            )?;
            tx.execute(
                "UPDATE node_jobs SET status = 'running', lease_hash = 'exp1', lease_until = 1 WHERE task_id = 'tsk_tight_exp1'",
                [],
            )?;
            tx.execute(
                "UPDATE goals SET status = 'active', waiting_reason = '' WHERE id = ?1",
                [&tight_gid],
            )?;
            // Without pre-reaping, dispatching #2 inside the same tx must reap #1 (`1 -> 0`) and bind #2 (`0 -> 1`)!
            let b2 = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &tight_gid,
                "tsk_tight_ok2",
                "退费后紧接再派单",
                2001,
            )?;
            assert!(
                matches!(b2, agenct_hub::goals::GoalBindOutcome::Bound { .. }),
                "refunded tight budget must NOT misjudge BudgetExhausted on re-dispatch"
            );
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_tight_ok2",
                "u-alice",
                "u-alice",
                "atomic-box",
                "退费后紧接再派单",
                "run 2",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&tight_gid),
                    ..Default::default()
                },
                2001,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    let tight_view = wait_for_goal_status(&router, &cookie, &tight_goal.id, "waiting").await;
    assert_eq!(tight_view["work_orders_used"], 1);

    // --- (a.2) Manual retry (`assign_node` & `retry_elevated` -> `mark_goal_waiting_for_task_in_tx`):
    //     1) When `tsk_tight_ok2` is expired (`lease_until = 1`, `work_orders_used = 1` on `max_work_orders = 1`)
    //        and user retries previously refunded `tsk_tight_exp1` (`!holds_slot && was_refunded`),
    //        `mark_goal_waiting_for_task_in_tx` reaps `tsk_tight_ok2` (`1 -> 0`) FIRST and reserves `0 -> 1`!
    hub.db
        .write(|conn| {
            conn.execute(
                "UPDATE node_jobs SET status = 'running', lease_hash = 'exp2', lease_until = 1 WHERE task_id = 'tsk_tight_ok2'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (st_retry_tight, retry_tight_body) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_tight_exp1/action",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node", "node_id": "atomic-box"})),
    )
    .await;
    assert_eq!(
        st_retry_tight,
        StatusCode::OK,
        "manual retry after sibling expiry must not fail with stale budget exhaustion: {retry_tight_body}"
    );
    let after_tight_retry = wait_for_goal_status(&router, &cookie, &tight_goal.id, "waiting").await;
    assert_eq!(after_tight_retry["work_orders_used"], 1);

    //     2) When retrying a task that STILL holds its slot (`holds_slot == true`, `slot_delta == 0`)
    //        while an expired sibling task is reaped in the same tx (`2 -> 1`), `work_orders_used`
    //        must stay `1` (never overwritten back to stale `2` via `assign_node` or `retry_elevated`)!
    let retry_hold_goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "重试保位工单防覆盖退费".into(),
            objective: "holds_slot=true 重试同事务回收过期兄弟单后计数必须为1而非陈旧2".into(),
            max_work_orders: Some(3),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let rh_gid = retry_hold_goal.id.clone();
    hub.db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let _ = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &rh_gid,
                "tsk_rh_main",
                "待提权重试主单",
                3000,
            )?;
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_rh_main",
                "u-alice",
                "u-alice",
                "atomic-box",
                "待提权重试主单",
                "ssh box",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&rh_gid),
                    ..Default::default()
                },
                3000,
            )?;
            tx.execute(
                "UPDATE tasks SET status = 'failed' WHERE id = 'tsk_rh_main'",
                [],
            )?;
            agenct_hub::goals::append_fact_in_tx(
                &tx,
                &rh_gid,
                "receipt",
                "tsk_rh_main",
                "待提权重试主单",
                &json!({"outcome": "failed", "failure_kind": "sandbox", "summary": "denied"}),
                3001,
            )?;
            // Seed a parallel expired sibling holding a 2nd slot (`work_orders_used = 2`).
            agenct_hub::goals::append_fact_in_tx(
                &tx,
                &rh_gid,
                "work_order",
                "tsk_rh_exp_sib",
                "过期兄弟单",
                &json!({"task_id": "tsk_rh_exp_sib"}),
                3002,
            )?;
            tx.execute(
                "UPDATE goals SET status = 'blocked', work_orders_used = 2 WHERE id = ?1",
                [&rh_gid],
            )?;
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_rh_exp_sib",
                "u-alice",
                "u-alice",
                "atomic-box",
                "过期兄弟单",
                "hang",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&rh_gid),
                    ..Default::default()
                },
                3002,
            )?;
            tx.execute(
                "UPDATE node_jobs SET status = 'running', lease_hash = 'exp_sib', lease_until = 1 WHERE task_id = 'tsk_rh_exp_sib'",
                [],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    let (st_elev_rh, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_rh_main/action",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "retry_elevated", "node_id": "atomic-box"})),
    )
    .await;
    assert_eq!(st_elev_rh, StatusCode::OK);
    let rh_after = wait_for_goal_status(&router, &cookie, &retry_hold_goal.id, "waiting").await;
    assert_eq!(
        rh_after["work_orders_used"], 1,
        "retry_elevated must preserve sibling refund (2 -> 1) instead of overwriting with stale 2"
    );
}

#[tokio::test]
async fn concurrent_and_repeated_reap_never_underflows_or_loses_work_order_updates() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "race-box", "name": "RaceBox", "kind": "pc"})),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &node_token, Some("kind:pc | agent:codex")).await;

    let goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "并发与重复回收防丢更新防负值".into(),
            objective: "验证并发/重复过期回收只退费一次且绝不把计数减成负数".into(),
            max_work_orders: Some(4),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let gid = goal.id.clone();
    hub.db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let _ = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &gid,
                "tsk_race_done",
                "已完成占槽单",
                1000,
            )?;
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_race_done",
                "u-alice",
                "u-alice",
                "race-box",
                "已完成占槽单",
                "echo done",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&gid),
                    ..Default::default()
                },
                1000,
            )?;
            tx.execute(
                "UPDATE tasks SET status = 'done' WHERE id = 'tsk_race_done'",
                [],
            )?;
            let _ = agenct_hub::goals::on_task_finished_in_tx(
                &tx,
                "u-alice",
                "tsk_race_done",
                "已完成占槽单",
                "done",
                None,
                "ok",
                1001,
            )?;

            let _ = agenct_hub::goals::bind_work_order_in_tx(
                &tx,
                "u-alice",
                &gid,
                "tsk_race_exp",
                "并发回收目标单",
                1002,
            )?;
            agenct_hub::nodes::create_task_and_enqueue_in_tx(
                &tx,
                "tsk_race_exp",
                "u-alice",
                "u-alice",
                "race-box",
                "并发回收目标单",
                "sleep 999",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    goal_id: Some(&gid),
                    ..Default::default()
                },
                1002,
            )?;
            tx.execute(
                "UPDATE node_jobs SET status = 'running', lease_hash = 'race', lease_until = 1 WHERE task_id = 'tsk_race_exp'",
                [],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

    // Fire 6 concurrent `reap_expired_leases` tasks racing against direct repeated `on_task_interrupted_sync`.
    let mut handles = Vec::new();
    for _ in 0..6 {
        let h = hub.clone();
        handles.push(tokio::spawn(async move {
            agenct_hub::nodes::reap_expired_leases(&h).await;
        }));
    }
    for idx in 0..2 {
        let h = hub.clone();
        handles.push(tokio::spawn(async move {
            h.db.write(move |conn| {
                agenct_hub::goals::on_task_interrupted_sync(
                    conn,
                    "tsk_race_exp",
                    "重复回收幂等校验",
                    2000 + idx,
                )
            })
            .await
            .unwrap();
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    let blocked = wait_for_goal_status(&router, &cookie, &goal.id, "blocked").await;
    assert_eq!(
        blocked["work_orders_used"], 1,
        "tsk_race_done slot (1) must be preserved while tsk_race_exp is refunded exactly once: {blocked}"
    );
    let refunded_receipt_cnt = blocked["facts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| {
            f["kind"] == "receipt"
                && f["source_id"] == "tsk_race_exp"
                && f["payload"]["budget_refunded"] == true
        })
        .count();
    assert_eq!(
        refunded_receipt_cnt, 1,
        "concurrent/repeated reap must emit exactly one budget_refunded receipt"
    );

    // Force `work_orders_used = 0` with another refundable task and run repeated reaps: must clamp at 0 (>= 0).
    let gid_zero = goal.id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE goals SET status = 'waiting', work_orders_used = 0 WHERE id = ?1",
                [&gid_zero],
            )?;
            agenct_hub::goals::append_fact_in_tx(
                conn,
                &gid_zero,
                "work_order",
                "tsk_zero_clamp",
                "零基线防下溢单",
                &json!({"task_id": "tsk_zero_clamp"}),
                3000,
            )?;
            conn.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                 VALUES ('tsk_zero_clamp', 'u-alice', 'u-alice', ?1, '零基线防下溢单', 'noop', 'running', 1, 3000, 3000)",
                [&gid_zero],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    agenct_hub::nodes::reap_expired_leases(&hub).await;
    let gid_zero_chk = goal.id.clone();
    let clamped_zero: i64 = hub
        .db
        .write(move |conn| {
            let _ = agenct_hub::goals::on_task_interrupted_sync(
                conn,
                "tsk_zero_clamp",
                "二次调用防负值",
                3002,
            )?;
            Ok(conn.query_row(
                "SELECT work_orders_used FROM goals WHERE id = ?1",
                [&gid_zero_chk],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        clamped_zero, 0,
        "work_orders_used must never underflow below 0"
    );
}

#[tokio::test]
async fn goal_single_timeout_wakes_once_and_two_consecutive_timeouts_block() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (_cookie, _csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;

    let goal = agenct_hub::goals::create_goal_service(
        &hub,
        "u-alice",
        agenct_hub::goals::CreateGoalInput {
            title: "单次超时续跑与连续两次超时熔断".into(),
            objective: "验证 timeout 允许一次续跑，连续两次熔断".into(),
            max_iterations: Some(6),
            max_work_orders: Some(6),
            auto_start: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let gid = goal.id.clone();
    let (tr1, tr2) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = 1_700_000_100i64;
            tx.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                 VALUES ('tsk_to_1', 'u-alice', 'u-alice', ?1, '工单 1', 'do step 1', 'failed', 1, ?2, ?2)",
                rusqlite::params![gid, now],
            )?;
            let timeout_rec = agenct_hub::receipt::TaskReceipt {
                outcome: "failed".into(),
                failure_kind: "timeout".into(),
                branch: "agenct/self-evolve".into(),
                branch_kept: true,
                head_commit: "abc1234".into(),
                summary: "[timeout] Execution timed out after 600s".into(),
                ..Default::default()
            };
            // 1st timeout -> MUST wake back to `active` so brain can resume from checkpoint.
            let t1 = agenct_hub::goals::on_task_finished_in_tx(
                &tx,
                "u-alice",
                "tsk_to_1",
                "工单 1",
                "failed",
                Some(&timeout_rec),
                "timeout 1",
                now,
            )?;

            tx.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                 VALUES ('tsk_to_2', 'u-alice', 'u-alice', ?1, '工单 2', 'resume step 1', 'failed', 1, ?2, ?2)",
                rusqlite::params![gid, now + 10],
            )?;
            // 2nd consecutive timeout -> MUST trip `blocked` circuit breaker.
            let t2 = agenct_hub::goals::on_task_finished_in_tx(
                &tx,
                "u-alice",
                "tsk_to_2",
                "工单 2",
                "failed",
                Some(&timeout_rec),
                "timeout 2",
                now + 10,
            )?;
            tx.commit()?;
            Ok((t1, t2))
        })
        .await
        .unwrap();

    assert!(
        matches!(
            tr1,
            Some(agenct_hub::goals::GoalTaskTransition::WakeActive { .. })
        ),
        "single timeout should wake goal for checkpoint resume, got {tr1:?}"
    );
    match tr2 {
        Some(agenct_hub::goals::GoalTaskTransition::Blocked { block_reason, .. }) => {
            assert!(
                block_reason.contains("连续 2 次执行超时"),
                "unexpected block_reason: {block_reason}"
            );
        }
        other => panic!("two consecutive timeouts must block, got {other:?}"),
    }
}
