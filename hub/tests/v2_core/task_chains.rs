use crate::common::*;
use agenct_hub::chains::{create_chain_service, CreateChainInput, CreateChainStepInput};

#[tokio::test]
async fn task_chain_auto_advances_pauses_at_human_gate_retries_and_completes() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // Register a PC node supporting claude & codex.
    let (st_node, node_body) = req_json(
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
    assert_eq!(st_node, StatusCode::OK, "{node_body}");
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let node_id = "homelab".to_owned();

    // Bring node online with both engines.
    let (st_w0, w0) = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | agent:codex | agents:codex,claude | sandbox:workspace-write | worktree:1"),
    )
    .await;
    assert_eq!(st_w0, StatusCode::OK);
    assert!(w0["job"].is_null());

    // Seed planner (readonly), executor (workspace-write), reviewer (readonly).
    for (name, agent, sandbox, prompt) in [
        ("planner", "claude", "readonly", "只读出方案"),
        ("executor", "codex", "workspace-write", "最小改动实现"),
        ("reviewer", "claude", "readonly", "独立只读审 diff"),
    ] {
        let (st, _) = req_json(
            &router,
            "PUT",
            &format!("/api/roles/{name}"),
            Some(&cookie),
            Some(&csrf),
            Some(json!({
                "description": name,
                "agent": agent,
                "sandbox": sandbox,
                "node_id": node_id,
                "prompt": prompt
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Create a 4-step chain: Step 1 starts immediately, Step 2 has gate="human", Steps 3 & 4 are auto.
    let chain = create_chain_service(
        &hub,
        "u-alice",
        CreateChainInput {
            title: "全自动实现新模块".into(),
            thread_id: None,
            node_id: Some(node_id.clone()),
            auto_start: None, // default true -> Step 1 starts immediately
            steps: vec![
                CreateChainStepInput {
                    title: "方案设计".into(),
                    instruction: "只读输出模块拆分方案".into(),
                    role: Some("planner".into()),
                    gate: Some("auto".into()),
                    ..Default::default()
                },
                CreateChainStepInput {
                    title: "核心实现".into(),
                    instruction: "按方案实现核心逻辑".into(),
                    role: Some("executor".into()),
                    gate: Some("human".into()),
                    ..Default::default()
                },
                CreateChainStepInput {
                    title: "补齐回归测试".into(),
                    instruction: "补充核心单测与集成测试".into(),
                    role: Some("executor".into()),
                    gate: Some("auto".into()),
                    ..Default::default()
                },
                CreateChainStepInput {
                    title: "独立复核".into(),
                    instruction: "只读审查本轮改动 diff".into(),
                    role: Some("reviewer".into()),
                    gate: Some("auto".into()),
                    ..Default::default()
                },
            ],
        },
    )
    .await
    .unwrap();

    assert_eq!(chain.status, "running");
    assert_eq!(chain.total_steps, 4);
    assert_eq!(chain.steps[0].status, "running");
    assert_eq!(chain.steps[1].status, "pending");
    assert_eq!(chain.steps[1].gate, "human");
    assert!(chain.thread_id.is_some());

    // Step 1: Node claims planner job (Steps 2-4 cannot be claimed).
    let (st_w1, w1) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_w1, StatusCode::OK);
    assert_eq!(w1["job"]["task_id"], chain.steps[0].task_id);
    assert_eq!(w1["job"]["role"], "planner");
    assert_eq!(w1["job"]["sandbox"], "readonly");
    let s1_tid = w1["job"]["task_id"].as_str().unwrap().to_owned();
    let s1_lease = w1["job"]["lease_token"].as_str().unwrap().to_owned();

    // Complete Step 1 -> pauses before Step 2 because Step 2 has gate="human".
    let (st_sub1, _) = node_submit_result(
        &router,
        &node_token,
        &s1_tid,
        json!({
            "lease_token": s1_lease,
            "request_id": "chain-s1-done",
            "expected_revision": 1,
            "status": "completed",
            "content": "方案：拆分为 parser 与 runner 两层。"
        }),
    )
    .await;
    assert_eq!(st_sub1, StatusCode::OK);

    // Node must NOT receive Step 2 yet while paused at human gate.
    let (_, w_paused) = node_poll_work(&router, &node_token, None).await;
    assert!(w_paused["job"].is_null());

    // Bootstrap exposes paused chain with human gate reason.
    let (st_boot, boot) =
        req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st_boot, StatusCode::OK);
    let boot_chain = boot["chains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == chain.id)
        .expect("chain present in bootstrap");
    assert_eq!(boot_chain["status"], "paused");
    assert!(boot_chain["pause_reason"]
        .as_str()
        .unwrap()
        .contains("等待确认后继续第 2 步"));

    // User approves / resumes Step 2 via HTTP action.
    let (st_res, res_chain) = req_json(
        &router,
        "POST",
        &format!("/api/chains/{}/action", chain.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "resume"})),
    )
    .await;
    assert_eq!(st_res, StatusCode::OK);
    assert_eq!(res_chain["status"], "running");

    // Step 2: Node claims executor job and receives Step 1 context prepended deterministically.
    let (_, w2) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(w2["job"]["task_id"], chain.steps[1].task_id);
    assert_eq!(w2["job"]["role"], "executor");
    assert_eq!(w2["job"]["agent"], "codex");
    let s2_instr = w2["job"]["instruction"].as_str().unwrap();
    assert!(s2_instr.contains("[前序步骤结果 · 第 1 步「方案设计」]"));
    assert!(s2_instr.contains("拆分为 parser 与 runner 两层"));
    let s2_tid = w2["job"]["task_id"].as_str().unwrap().to_owned();
    let s2_lease = w2["job"]["lease_token"].as_str().unwrap().to_owned();

    let msg_count_before_s2 = message_rows(&hub, "u-alice").await.len();

    // Complete Step 2 -> automatically & quietly advances to Step 3 (no intermediate chat spam).
    let (st_sub2, _) = node_submit_result(
        &router,
        &node_token,
        &s2_tid,
        json!({
            "lease_token": s2_lease,
            "request_id": "chain-s2-done",
            "expected_revision": 1,
            "status": "completed",
            "content": "核心逻辑已实现，commit 111aaaa"
        }),
    )
    .await;
    assert_eq!(st_sub2, StatusCode::OK);
    assert_eq!(
        message_rows(&hub, "u-alice").await.len(),
        msg_count_before_s2,
        "auto-advancing intermediate step must not spam chat messages"
    );

    // Step 3 is immediately claimable with Step 2 context injected.
    let (_, w3) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(w3["job"]["task_id"], chain.steps[2].task_id);
    assert!(w3["job"]["instruction"]
        .as_str()
        .unwrap()
        .contains("commit 111aaaa"));
    let s3_tid = w3["job"]["task_id"].as_str().unwrap().to_owned();
    let s3_lease = w3["job"]["lease_token"].as_str().unwrap().to_owned();

    // Step 3 fails -> chain pauses, Step 4 stays pending and unclaimable.
    let (st_sub3_fail, _) = node_submit_result(
        &router,
        &node_token,
        &s3_tid,
        json!({
            "lease_token": s3_lease,
            "request_id": "chain-s3-fail",
            "expected_revision": 1,
            "status": "failed",
            "content": "cargo test 失败：1 个用例未通过"
        }),
    )
    .await;
    assert_eq!(st_sub3_fail, StatusCode::OK);
    let (_, w_after_fail) = node_poll_work(&router, &node_token, None).await;
    assert!(w_after_fail["job"].is_null());

    // Calling resume while a step is failed is rejected with clear guidance.
    let (st_bad_res, _) = req_json(
        &router,
        "POST",
        &format!("/api/chains/{}/action", chain.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "resume"})),
    )
    .await;
    assert_eq!(st_bad_res, StatusCode::BAD_REQUEST);

    // Retry Step 3 -> preserves executor role & codex engine, bumps revision to 2 -> succeeds!
    let (st_retry, retry_chain) = req_json(
        &router,
        "POST",
        &format!("/api/chains/{}/action", chain.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "retry_step"})),
    )
    .await;
    assert_eq!(st_retry, StatusCode::OK);
    assert_eq!(retry_chain["status"], "running");

    let (_, w3_retry) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(w3_retry["job"]["task_id"], s3_tid);
    assert_eq!(w3_retry["job"]["role"], "executor");
    assert_eq!(w3_retry["job"]["agent"], "codex");
    let s3_rev = w3_retry["job"]["task_revision"].as_i64().unwrap();
    assert!(s3_rev >= 2);
    let s3_lease2 = w3_retry["job"]["lease_token"].as_str().unwrap().to_owned();

    let (st_sub3_ok, _) = node_submit_result(
        &router,
        &node_token,
        &s3_tid,
        json!({
            "lease_token": s3_lease2,
            "request_id": "chain-s3-ok",
            "expected_revision": s3_rev,
            "status": "completed",
            "content": "全部 12 项回归单测通过"
        }),
    )
    .await;
    assert_eq!(st_sub3_ok, StatusCode::OK);

    // Step 4 (reviewer, readonly) automatically activates and completes -> chain done!
    let (_, w4) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(w4["job"]["task_id"], chain.steps[3].task_id);
    assert_eq!(w4["job"]["role"], "reviewer");
    assert_eq!(w4["job"]["sandbox"], "readonly");
    let s4_tid = w4["job"]["task_id"].as_str().unwrap().to_owned();
    let s4_lease = w4["job"]["lease_token"].as_str().unwrap().to_owned();

    let (st_sub4, _) = node_submit_result(
        &router,
        &node_token,
        &s4_tid,
        json!({
            "lease_token": s4_lease,
            "request_id": "chain-s4-done",
            "expected_revision": 1,
            "status": "completed",
            "content": "LGTM，未发现回归风险。"
        }),
    )
    .await;
    assert_eq!(st_sub4, StatusCode::OK);

    // Final chain state is done and posts a consolidated delivery summary to chat.
    let (_, boot_done) =
        req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    let done_chain = boot_done["chains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == chain.id)
        .unwrap();
    assert_eq!(done_chain["status"], "done");
    assert_eq!(done_chain["completed_steps"], 4);

    let msgs = message_rows(&hub, "u-alice").await;
    assert!(
        msgs.iter()
            .any(|m| m.3.contains("**[计划完成 · 全自动实现新模块]**") && m.3.contains("独立复核")),
        "expected consolidated chain completion summary in chat: {msgs:?}"
    );
}

#[tokio::test]
async fn task_chain_skip_step_and_cancel_freeze_remaining_steps() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (_, node_body) = req_json(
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
            "allowed_agents": ["codex"]
        })),
    )
    .await;
    let node_token = node_body["token"].as_str().unwrap().to_owned();
    let node_id = "homelab".to_owned();
    let _ = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | agent:codex | agents:codex"),
    )
    .await;

    // Create a 3-step chain with auto_start=false (starts pending_approval).
    let chain = create_chain_service(
        &hub,
        "u-alice",
        CreateChainInput {
            title: "跳过与取消验证".into(),
            thread_id: None,
            node_id: Some(node_id),
            auto_start: Some(false),
            steps: vec![
                CreateChainStepInput {
                    title: "第一步".into(),
                    instruction: "do 1".into(),
                    ..Default::default()
                },
                CreateChainStepInput {
                    title: "第二步".into(),
                    instruction: "do 2".into(),
                    ..Default::default()
                },
                CreateChainStepInput {
                    title: "第三步".into(),
                    instruction: "do 3".into(),
                    ..Default::default()
                },
            ],
        },
    )
    .await
    .unwrap();
    assert_eq!(chain.status, "pending_approval");
    let (_, w_none) = node_poll_work(&router, &node_token, None).await;
    assert!(w_none["job"].is_null());

    // Skip Step 1 directly -> Step 1 becomes canceled, Step 2 automatically activates!
    let (st_skip, skipped) = req_json(
        &router,
        "POST",
        &format!("/api/chains/{}/action", chain.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "skip_step"})),
    )
    .await;
    assert_eq!(st_skip, StatusCode::OK);
    assert_eq!(skipped["status"], "running");
    assert_eq!(skipped["steps"][0]["status"], "canceled");
    assert_eq!(skipped["steps"][1]["status"], "running");

    // Cancel the chain -> cancels Steps 2 and 3 and leaves nothing claimable.
    let (st_cancel, canceled) = req_json(
        &router,
        "POST",
        &format!("/api/chains/{}/action", chain.id),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "cancel"})),
    )
    .await;
    assert_eq!(st_cancel, StatusCode::OK);
    assert_eq!(canceled["status"], "canceled");
    assert_eq!(canceled["steps"][1]["status"], "canceled");
    assert_eq!(canceled["steps"][2]["status"], "canceled");

    let (_, w_after_cancel) = node_poll_work(&router, &node_token, None).await;
    assert!(w_after_cancel["job"].is_null());
}
