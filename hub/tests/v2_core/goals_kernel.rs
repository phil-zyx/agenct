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
