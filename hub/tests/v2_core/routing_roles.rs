use crate::common::*;

#[tokio::test]
async fn repo_aware_routing_picks_online_node_matching_repo() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st1, n1) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "FrontNode", "kind": "pc"})),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    let tok1 = n1["token"].as_str().unwrap().to_owned();

    let (st2, n2) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "BackNode", "kind": "pc"})),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let tok2 = n2["token"].as_str().unwrap().to_owned();
    let back_id = n2["node"]["id"].as_str().unwrap().to_owned();

    for (tok, env_hdr) in [
        (&tok1, "kind:pc | os:linux | agent:codex | repos:frontend"),
        (
            &tok2,
            "kind:pc | os:linux | agent:codex | repos:billing-api,agenct",
        ),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/node/v1/work")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header("x-agenct-node-protocol", "2")
                    .header("x-agenct-node-env", env_hdr)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node inspect agenct repo status"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(chat["tasks"][0]["node_id"].as_str(), Some(back_id.as_str()));

    let claim = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {tok2}"))
                .header("x-agenct-node-protocol", "2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(claim.status(), StatusCode::OK);
    let claim_json: Value =
        serde_json::from_slice(&claim.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        claim_json["job"]["task_id"].as_str(),
        chat["tasks"][0]["task_id"].as_str()
    );
}

#[tokio::test]
async fn multi_engine_node_config_routing_and_session_isolation() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, multi_created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "id": "pc-multi",
            "name": "PC Multi",
            "kind": "pc",
            "default_agent": "opencode",
            "allowed_agents": ["claude", "codex", "opencode"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{multi_created}");
    assert!(multi_created["install_unix"]
        .as_str()
        .unwrap()
        .contains("--agent opencode --agents claude,codex,opencode"));
    let multi_tok = multi_created["token"].as_str().unwrap().to_owned();

    let (st, oc_created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "id": "pc-only-oc",
            "name": "PC Only OC",
            "kind": "pc"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{oc_created}");
    assert!(oc_created["install_unix"]
        .as_str()
        .unwrap()
        .contains("--agents auto"));
    let oc_tok = oc_created["token"].as_str().unwrap().to_owned();

    let poll_work = |tok: String, env_hdr: String| {
        let r = router.clone();
        async move {
            let resp = r
                .oneshot(
                    Request::builder()
                        .uri("/node/v1/work")
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                        .header("x-agenct-node-protocol", "2")
                        .header("x-agenct-node-kind", "pc")
                        .header("x-agenct-node-env", env_hdr)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            serde_json::from_slice::<Value>(&resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap()
        }
    };

    // Nodes advertise installed engines; pc-multi filters 4 detected down to 3 Hub-allowed.
    let w1 = poll_work(
        multi_tok.clone(),
        "kind:pc | os:linux | agent:opencode | agents:claude,codex,agy,opencode".into(),
    )
    .await;
    assert!(w1["job"].is_null());
    let w2 = poll_work(
        oc_tok.clone(),
        "kind:pc | os:linux | agent:opencode | agents:opencode".into(),
    )
    .await;
    assert!(w2["job"].is_null());

    let (st, nodes_val) = req_json(&router, "GET", "/api/nodes", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let nodes = nodes_val.as_array().unwrap();
    let multi = nodes.iter().find(|n| n["id"] == "pc-multi").unwrap();
    assert_eq!(
        multi["detected_agents"],
        json!(["claude", "codex", "agy", "opencode"])
    );
    assert_eq!(
        multi["effective_agents"],
        json!(["claude", "codex", "opencode"])
    );
    assert_eq!(multi["effective_default_agent"], "opencode");

    // Reconfigure pc-multi from Web API: switch default engine to claude and narrow allowlist.
    let (st, upd) = req_json(
        &router,
        "PUT",
        "/api/nodes/pc-multi",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "default_agent": "claude",
            "allowed_agents": ["claude", "opencode"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{upd}");
    assert_eq!(upd["effective_default_agent"], "claude");
    assert_eq!(upd["effective_agents"], json!(["claude", "opencode"]));

    // Explicitly request claude -> must route to pc-multi (not pc-only-oc) and deliver agent="claude".
    let (st, chat1) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --agent claude fix auth"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat1}");
    assert_eq!(chat1["tasks"][0]["node_id"], "pc-multi");
    assert_eq!(chat1["tasks"][0]["agent"], "claude");
    let thr_id = chat1["thread_id"].as_str().unwrap().to_owned();

    let job1 = poll_work(
        multi_tok.clone(),
        "kind:pc | os:linux | agent:opencode | agents:claude,codex,agy,opencode".into(),
    )
    .await;
    assert_eq!(job1["job"]["agent"], "claude");
    assert!(job1["job"]["agent_session_id"].is_null());

    let submit_job = |tok: String, job: &Value, sid: &str, agent: &str| {
        let r = router.clone();
        let tid = job["task_id"].as_str().unwrap().to_owned();
        let rev = job["task_revision"].as_i64().unwrap();
        let lease = job["lease_token"].as_str().unwrap().to_owned();
        let sid = sid.to_owned();
        let agent = agent.to_owned();
        async move {
            let resp = r
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/node/v1/tasks/{tid}/submit"))
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                        .header("x-agenct-node-protocol", "2")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "lease_token": lease,
                                "request_id": format!("req-{tid}-{sid}"),
                                "expected_revision": rev,
                                "status": "completed",
                                "content": format!("ok from {agent}"),
                                "agent": agent,
                                "agent_session_id": sid,
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
    };
    submit_job(multi_tok.clone(), &job1["job"], "cl_sid_001", "claude").await;

    // Follow-up in the same thread using the same engine (`claude`) resumes `cl_sid_001`.
    let (tid2, _) = hub
        .db
        .write({
            let thr = thr_id.clone();
            move |conn| {
                agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                    conn,
                    "u-alice",
                    "u-alice",
                    "pc-multi",
                    "same-engine claude resume",
                    "continue with claude",
                    "manual",
                    agenct_hub::nodes::EnqueueOptions {
                        thread_id: Some(&thr),
                        on_complete: "",
                        callback_depth: 0,
                        agent: "claude",
                        ..Default::default()
                    },
                )
            }
        })
        .await
        .unwrap();
    let cl_poll = poll_work(
        multi_tok.clone(),
        "kind:pc | os:linux | agent:opencode | agents:claude,codex,agy,opencode".into(),
    )
    .await;
    assert_eq!(cl_poll["job"]["task_id"], tid2);
    assert_eq!(cl_poll["job"]["agent"], "claude");
    assert_eq!(cl_poll["job"]["agent_session_id"], "cl_sid_001");
    submit_job(multi_tok.clone(), &cl_poll["job"], "cl_sid_001", "claude").await;

    // Switching engines on the same thread (`claude` -> `opencode`) must NOT leak `cl_sid_001`.
    let (tid_oc, _) = hub
        .db
        .write({
            let thr = thr_id.clone();
            move |conn| {
                agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                    conn,
                    "u-alice",
                    "u-alice",
                    "pc-multi",
                    "switch engine to opencode",
                    "continue with opencode",
                    "manual",
                    agenct_hub::nodes::EnqueueOptions {
                        thread_id: Some(&thr),
                        on_complete: "",
                        callback_depth: 0,
                        agent: "opencode",
                        ..Default::default()
                    },
                )
            }
        })
        .await
        .unwrap();
    let oc_job_poll = poll_work(
        multi_tok.clone(),
        "kind:pc | os:linux | agent:opencode | agents:claude,codex,agy,opencode".into(),
    )
    .await;
    assert_eq!(oc_job_poll["job"]["task_id"], tid_oc);
    assert_eq!(oc_job_poll["job"]["agent"], "opencode");
    assert!(
        oc_job_poll["job"]["agent_session_id"].is_null(),
        "switching engine must start a fresh session instead of passing claude session_id"
    );
    submit_job(
        multi_tok.clone(),
        &oc_job_poll["job"],
        "oc_sid_002",
        "opencode",
    )
    .await;

    // Subsequent opencode turn on the same thread resumes `oc_sid_002`.
    let (tid_oc2, _) = hub
        .db
        .write({
            let thr = thr_id.clone();
            move |conn| {
                agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                    conn,
                    "u-alice",
                    "u-alice",
                    "pc-multi",
                    "resume opencode session",
                    "next opencode turn",
                    "manual",
                    agenct_hub::nodes::EnqueueOptions {
                        thread_id: Some(&thr),
                        on_complete: "",
                        callback_depth: 0,
                        agent: "opencode",
                        ..Default::default()
                    },
                )
            }
        })
        .await
        .unwrap();
    let oc_poll2 = poll_work(
        multi_tok.clone(),
        "kind:pc | os:linux | agent:opencode | agents:claude,codex,agy,opencode".into(),
    )
    .await;
    assert_eq!(oc_poll2["job"]["task_id"], tid_oc2);
    assert_eq!(oc_poll2["job"]["agent"], "opencode");
    assert_eq!(oc_poll2["job"]["agent_session_id"], "oc_sid_002");
    submit_job(
        multi_tok.clone(),
        &oc_poll2["job"],
        "oc_sid_002",
        "opencode",
    )
    .await;

    // Dispatching disabled engine `agy` must fail cleanly without queuing a broken job.
    let (st, rejected) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --agent agy unsupported check"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(rejected["tasks"].as_array().unwrap().is_empty());
    assert!(rejected["reply"].as_str().unwrap().contains("agy"));
}

#[tokio::test]
async fn chat_managed_roles_model_dispatch_and_session_isolation() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "name": "PC Multi",
            "kind": "pc",
            "allowed_agents": ["claude", "codex", "opencode"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    let tok = created["token"].as_str().unwrap().to_owned();

    let poll_work = || {
        let r = router.clone();
        let t = tok.clone();
        async move {
            let resp = r
                .oneshot(
                    Request::builder()
                        .uri("/node/v1/work")
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {t}"))
                        .header("x-agenct-node-protocol", "2")
                        .header("x-agenct-node-kind", "pc")
                        .header(
                            "x-agenct-node-env",
                            "kind:pc | os:linux | agent:codex | agents:claude,codex,opencode",
                        )
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            serde_json::from_slice::<Value>(&resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap()
        }
    };
    let submit_job = |job: &Value, sid: &str, agent: &str| {
        let r = router.clone();
        let t = tok.clone();
        let tid = job["task_id"].as_str().unwrap().to_owned();
        let rev = job["task_revision"].as_i64().unwrap();
        let lease = job["lease_token"].as_str().unwrap().to_owned();
        let sid = sid.to_owned();
        let agent = agent.to_owned();
        async move {
            let resp = r
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/node/v1/tasks/{tid}/submit"))
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {t}"))
                        .header("x-agenct-node-protocol", "2")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "lease_token": lease,
                                "request_id": format!("req-{tid}-{sid}"),
                                "expected_revision": rev,
                                "status": "completed",
                                "content": format!("ok from {agent}"),
                                "agent": agent,
                                "agent_session_id": sid,
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
    };

    assert!(poll_work().await["job"].is_null());

    // Create planner + executor roles purely through chat.
    let (st, r1) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "message": "/role planner agent=claude model=opus-5.5 effort=high sandbox=readonly desc=\"Architecture planner\" prompt=\"Analyze only; never modify files\""
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{r1}");
    let (st, r2) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "message": "/role executor agent=codex model=gpt-6.2-sol effort=medium sandbox=workspace-write"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{r2}");

    let (st, roles_val) = req_json(&router, "GET", "/api/roles", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let roles = roles_val.as_array().unwrap();
    assert_eq!(roles.len(), 2);
    assert_eq!(roles[0]["name"], "executor");
    assert_eq!(roles[1]["name"], "planner");

    // Partial update via chat swaps model while preserving engine/effort/sandbox/prompt.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/role planner model=claude-opus-4-6"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let planner = boot["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "planner")
        .unwrap();
    assert_eq!(planner["agent"], "claude");
    assert_eq!(planner["model"], "claude-opus-4-6");
    assert_eq!(planner["effort"], "high");
    assert_eq!(planner["sandbox"], "readonly");
    assert_eq!(planner["prompt"], "Analyze only; never modify files");

    // Security guards: disallow unsafe-full sandbox escalation and unsafe model flags.
    let (st, bad_sb) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/role hacker agent=claude sandbox=unsafe-full"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(bad_sb["reply"].as_str().unwrap().contains("readonly"));
    let (st, bad_model) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/role planner model=\"-bad flag\""})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(bad_model["reply"]
        .as_str()
        .unwrap()
        .contains("模型名称无效"));

    let (st, roles_after_bad) =
        req_json(&router, "GET", "/api/roles", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(roles_after_bad.as_array().unwrap().len(), 2);
    assert_eq!(
        roles_after_bad
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "planner")
            .unwrap()["model"],
        "claude-opus-4-6"
    );

    // Dispatch with --role planner: attaches role prompt, model, effort, readonly sandbox.
    let (st, c1) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --role planner inspect repo layout"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{c1}");
    assert_eq!(c1["tasks"][0]["role"], "planner");
    assert_eq!(c1["tasks"][0]["agent"], "claude");
    assert_eq!(c1["tasks"][0]["model"], "claude-opus-4-6");
    let thr_id = c1["thread_id"].as_str().unwrap().to_owned();

    let w1 = poll_work().await;
    assert_eq!(w1["job"]["role"], "planner");
    assert_eq!(w1["job"]["agent"], "claude");
    assert_eq!(w1["job"]["model"], "claude-opus-4-6");
    assert_eq!(w1["job"]["effort"], "high");
    assert_eq!(w1["job"]["sandbox"], "readonly");
    assert!(w1["job"]["instruction"]
        .as_str()
        .unwrap()
        .contains("Analyze only; never modify files"));
    assert!(w1["job"]["instruction"]
        .as_str()
        .unwrap()
        .contains("inspect repo layout"));
    submit_job(&w1["job"], "plan_sid_1", "claude").await;

    // Follow-up in same thread with same role & model resumes `plan_sid_1`.
    let (st, c2) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("/node --thread {thr_id} --role planner inspect tests")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{c2}");
    let w2 = poll_work().await;
    assert_eq!(w2["job"]["agent_session_id"], "plan_sid_1");
    submit_job(&w2["job"], "plan_sid_1", "claude").await;

    // Per-call model override in same thread/role isolates session (agent_session_id must be null).
    let (st, c3) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "message": format!("/node --thread {thr_id} --role planner --model sonnet-4 --effort low quick check")
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{c3}");
    let w3 = poll_work().await;
    assert_eq!(w3["job"]["role"], "planner");
    assert_eq!(w3["job"]["model"], "sonnet-4");
    assert_eq!(w3["job"]["effort"], "low");
    assert_eq!(w3["job"]["sandbox"], "readonly");
    assert!(w3["job"]["agent_session_id"].is_null());
    submit_job(&w3["job"], "plan_sid_sonnet", "claude").await;

    // Switching role in same thread (`planner` -> `executor`) also isolates session.
    let (st, c4) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("/node --thread {thr_id} --role executor implement fix")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{c4}");
    let w4 = poll_work().await;
    assert_eq!(w4["job"]["role"], "executor");
    assert_eq!(w4["job"]["agent"], "codex");
    assert_eq!(w4["job"]["model"], "gpt-6.2-sol");
    assert_eq!(w4["job"]["effort"], "medium");
    assert_eq!(w4["job"]["sandbox"], "workspace-write");
    assert!(w4["job"]["agent_session_id"].is_null());
    submit_job(&w4["job"], "exec_sid_1", "codex").await;

    // Repeating executor in the same thread resumes `exec_sid_1`.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": format!("/node --thread {thr_id} --role executor run cargo test")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let w5 = poll_work().await;
    assert_eq!(w5["job"]["agent_session_id"], "exec_sid_1");
    submit_job(&w5["job"], "exec_sid_1", "codex").await;

    // Receipt formatting shows role/engine/model cleanly in chat history.
    let (st, boot_after) =
        req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let contents: Vec<&str> = boot_after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(contents
        .iter()
        .any(|c| c.contains("PC Multi (planner / claude / claude-opus-4-6)")));
    assert!(contents
        .iter()
        .any(|c| c.contains("PC Multi (executor / codex / gpt-6.2-sol)")));

    // Delete via HTTP requires CSRF, and delete via chat works seamlessly.
    let (st, _) = req_json(
        &router,
        "DELETE",
        "/api/roles/executor",
        Some(&cookie),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, del_http) = req_json(
        &router,
        "DELETE",
        "/api/roles/executor",
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{del_http}");

    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/role delete planner"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, final_roles) = req_json(&router, "GET", "/api/roles", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(final_roles.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn chat_manage_node_switches_default_agent_and_persists_for_dispatch() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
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
            "allowed_agents": ["codex", "agy", "opencode"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    // Online handshake so node is eligible for /node dispatch.
    let handshake = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header("x-agenct-node-kind", "pc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(handshake.status(), StatusCode::OK);

    // 1. Chat triggers manage_node to switch homelab default_agent -> agy.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/nodecfg homelab default=agy"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, nodes_after_agy) =
        req_json(&router, "GET", "/api/nodes", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(nodes_after_agy[0]["default_agent"], "agy");
    assert_eq!(nodes_after_agy[0]["effective_default_agent"], "agy");

    // 2. Subsequent /node dispatch without explicit agent inherits the persisted default ("agy").
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node inspect status"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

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
    assert_eq!(poll.status(), StatusCode::OK);
    let claimed: Value =
        serde_json::from_slice(&poll.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(claimed["job"]["agent"], "agy");

    // 3. Omitting node_id auto-resolves single/sole-online node -> switches to opencode.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/nodecfg default=opencode"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, nodes_after_oc) =
        req_json(&router, "GET", "/api/nodes", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(nodes_after_oc[0]["default_agent"], "opencode");

    // 4. Invalid engine name fails gracefully without corrupting persisted default_agent.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/nodecfg homelab default=invalid_engine"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, nodes_after_err) =
        req_json(&router, "GET", "/api/nodes", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(nodes_after_err[0]["default_agent"], "opencode");
}

#[tokio::test]
async fn dispatch_node_engine_override_does_not_leak_role_model() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, node_res) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-ov", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = node_res["token"].as_str().unwrap().to_owned();

    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "message": "/role executor agent=agy model=gemini-4-neon-high effort=high sandbox=workspace-write"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Overriding role's agent (agy -> opencode) without explicit model must drop role's agy model & effort.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --role executor --agent opencode 修复抽屉 z-index"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 2. Explicit model alongside engine override is honored.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --role executor --agent opencode --model deepseek/deepseek-flash 带显式模型"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 3. Same engine keeps role's configured model & effort.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --role executor 同引擎沿用角色模型"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let mut polled = Vec::new();
    for idx in 0..3 {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/node/v1/work")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                    .header("x-agenct-node-protocol", "2")
                    .header(
                        "x-agenct-node-env",
                        "kind:pc | os:linux | host:lab | agent:opencode | agents:agy,opencode",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let job = body["job"].clone();
        assert!(!job.is_null());
        let (st_sub, _) = node_submit_result(
            &router,
            &node_token,
            job["task_id"].as_str().unwrap(),
            json!({
                "lease_token": job["lease_token"],
                "request_id": format!("override-done-{idx}"),
                "expected_revision": job["task_revision"],
                "status": "completed",
                "content": "ok"
            }),
        )
        .await;
        assert_eq!(st_sub, StatusCode::OK);
        polled.push(job);
    }

    assert_eq!(polled[0]["agent"], "opencode");
    assert!(
        polled[0]["model"].is_null(),
        "leaked model: {:?}",
        polled[0]
    );
    assert!(
        polled[0]["effort"].is_null(),
        "leaked effort: {:?}",
        polled[0]
    );

    assert_eq!(polled[1]["agent"], "opencode");
    assert_eq!(polled[1]["model"], "deepseek/deepseek-flash");

    assert_eq!(polled[2]["agent"], "agy");
    assert_eq!(polled[2]["model"], "gemini-4-neon-high");
    assert_eq!(polled[2]["effort"], "high");
}

#[tokio::test]
async fn visual_role_put_api_and_bootstrap_context_stats() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // 1. PUT /api/roles/{name} requires CSRF.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/roles/reviewer",
        Some(&cookie),
        None,
        Some(json!({
            "description": "只读审查",
            "agent": "claude",
            "effort": "high",
            "sandbox": "readonly",
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 2. Valid PUT creates/updates role and persists in /api/roles and /api/bootstrap.
    let (st, created) = req_json(
        &router,
        "PUT",
        "/api/roles/reviewer",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "description": "只读代码审查",
            "agent": "claude",
            "model": "claude-opus-4-6",
            "effort": "high",
            "sandbox": "readonly",
            "node_id": "",
            "prompt": "只读检查 diff，不改文件",
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    assert_eq!(created["name"], "reviewer");
    assert_eq!(created["agent"], "claude");
    assert_eq!(created["effort"], "high");
    assert_eq!(created["sandbox"], "readonly");

    // 3. Rejects sandbox escalation, invalid model flag, and unknown node_id.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/roles/reviewer",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"sandbox": "unsafe-full"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/roles/reviewer",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"model": "-bad-flag"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/roles/reviewer",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"node_id": "nonexistent-node"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 4. /api/bootstrap exposes honest context_stats and reflects chat turns.
    let (st, boot0) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let stats0 = &boot0["context_stats"];
    assert!(stats0["soul_bytes"].as_u64().unwrap() > 0);
    assert!(stats0["memory_bytes"].as_u64().unwrap() > 0);
    assert_eq!(stats0["compact_trigger_messages"], 18);
    assert_eq!(stats0["uncompacted_messages"], 0);
    assert_eq!(stats0["has_rolling_summary"], false);

    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "hello context meter"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, boot1) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let stats1 = &boot1["context_stats"];
    assert_eq!(stats1["uncompacted_messages"], 2);
    assert!(stats1["uncompacted_bytes"].as_u64().unwrap() > 0);
    assert_eq!(boot1["roles"].as_array().unwrap().len(), 1);
    assert_eq!(boot1["roles"][0]["name"], "reviewer");

    let heatmap = &boot1["activity_heatmap"];
    assert_eq!(heatmap["days"].as_array().unwrap().len(), 84);
    assert!(heatmap["total_chats"].as_u64().unwrap() >= 1);
    assert!(heatmap["active_days"].as_u64().unwrap() >= 1);
    assert!(heatmap["streak_days"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn normal_and_elevated_retry_preserve_agent_role_model_effort_and_role_defaults() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // Node default_agent is `codex`, while role `reviewer` uses `claude` + model + effort + readonly.
    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "id": "pc-retry-params",
            "name": "PC Retry Params",
            "kind": "pc",
            "default_agent": "codex",
            "allowed_agents": ["codex", "claude", "opencode"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{created}");
    let node_token = created["token"].as_str().unwrap().to_owned();
    let env_hdr = "kind:pc | os:linux | host:lab | agent:codex | agents:codex,claude,opencode | sandbox:workspace-write | elevated:1";
    let (st_hb, _) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_hb, StatusCode::OK);

    let (st_role, _) = req_json(
        &router,
        "PUT",
        "/api/roles/reviewer",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "description": "Strict code reviewer",
            "agent": "claude",
            "model": "claude-opus-4-6",
            "effort": "high",
            "sandbox": "readonly",
            "prompt": "Read-only review"
        })),
    )
    .await;
    assert_eq!(st_role, StatusCode::OK);

    // 1. Dispatch with --role reviewer -> fail -> normal retry (`assign_node`) must preserve
    // agent="claude" (not clobber to node default "codex"), role, model, effort, and sandbox.
    let (st_chat, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --role reviewer audit auth changes"})),
    )
    .await;
    assert_eq!(st_chat, StatusCode::OK, "{chat}");
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let (st_w1, w1) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_w1, StatusCode::OK);
    assert_eq!(w1["job"]["agent"], "claude");
    assert_eq!(w1["job"]["role"], "reviewer");
    assert_eq!(w1["job"]["model"], "claude-opus-4-6");
    assert_eq!(w1["job"]["effort"], "high");
    assert_eq!(w1["job"]["sandbox"], "readonly");

    let (st_f1, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": w1["job"]["lease_token"],
            "request_id": "retry-params-fail-1",
            "expected_revision": w1["job"]["task_revision"],
            "status": "failed",
            "content": "transient timeout"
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
        Some(json!({"action": "assign_node"})),
    )
    .await;
    assert_eq!(st_r1, StatusCode::OK);

    let (st_w2, w2) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_w2, StatusCode::OK);
    assert_eq!(w2["job"]["task_id"], task_id);
    assert_eq!(w2["job"]["agent"], "claude");
    assert_eq!(w2["job"]["role"], "reviewer");
    assert_eq!(w2["job"]["model"], "claude-opus-4-6");
    assert_eq!(w2["job"]["effort"], "high");
    assert_eq!(w2["job"]["sandbox"], "readonly");

    // 2. Fail again -> `retry_elevated` keeps agent/role/model/effort with sandbox="elevated",
    // then a subsequent normal `assign_node` resets sandbox back to role's "readonly".
    let (st_f2, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": w2["job"]["lease_token"],
            "request_id": "retry-params-fail-2",
            "expected_revision": w2["job"]["task_revision"],
            "status": "failed",
            "content": "blocked by sandbox"
        }),
    )
    .await;
    assert_eq!(st_f2, StatusCode::OK);

    let (st_elev, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st_elev, StatusCode::OK);

    let (st_w3, w3) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_w3, StatusCode::OK);
    assert_eq!(w3["job"]["agent"], "claude");
    assert_eq!(w3["job"]["role"], "reviewer");
    assert_eq!(w3["job"]["model"], "claude-opus-4-6");
    assert_eq!(w3["job"]["effort"], "high");
    assert_eq!(w3["job"]["sandbox"], "elevated");

    let (st_f3, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": w3["job"]["lease_token"],
            "request_id": "retry-params-fail-3",
            "expected_revision": w3["job"]["task_revision"],
            "status": "failed",
            "content": "failed again"
        }),
    )
    .await;
    assert_eq!(st_f3, StatusCode::OK);

    let (st_r3, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node"})),
    )
    .await;
    assert_eq!(st_r3, StatusCode::OK);

    let (st_w4, w4) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_w4, StatusCode::OK);
    assert_eq!(w4["job"]["agent"], "claude");
    assert_eq!(w4["job"]["role"], "reviewer");
    assert_eq!(w4["job"]["model"], "claude-opus-4-6");
    assert_eq!(w4["job"]["effort"], "high");
    assert_eq!(w4["job"]["sandbox"], "readonly");

    let (st_ok4, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": w4["job"]["lease_token"],
            "request_id": "retry-params-ok-4",
            "expected_revision": w4["job"]["task_revision"],
            "status": "completed",
            "content": "done"
        }),
    )
    .await;
    assert_eq!(st_ok4, StatusCode::OK);

    // 3. A failed task whose node_jobs row only stored `role` (empty agent/model/effort/sandbox)
    // inherits the role's configured engine/model/effort/sandbox on retry.
    let role_only_tid = hub
        .db
        .write(|conn| {
            let (tid, _) = agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                conn,
                "u-alice",
                "u-alice",
                "pc-retry-params",
                "role-backfill",
                "inspect diff",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    role: "reviewer",
                    ..Default::default()
                },
            )?;
            conn.execute("UPDATE tasks SET status='failed' WHERE id=?1", [&tid])?;
            conn.execute(
                "UPDATE node_jobs SET status='failed' WHERE task_id=?1",
                [&tid],
            )?;
            Ok(tid)
        })
        .await
        .unwrap();

    let (st_rb, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{role_only_tid}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node"})),
    )
    .await;
    assert_eq!(st_rb, StatusCode::OK);

    let (st_wb, wb) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_wb, StatusCode::OK);
    assert_eq!(wb["job"]["task_id"], role_only_tid);
    assert_eq!(wb["job"]["agent"], "claude");
    assert_eq!(wb["job"]["role"], "reviewer");
    assert_eq!(wb["job"]["model"], "claude-opus-4-6");
    assert_eq!(wb["job"]["effort"], "high");
    assert_eq!(wb["job"]["sandbox"], "readonly");

    let (st_okb, _) = node_submit_result(
        &router,
        &node_token,
        &role_only_tid,
        json!({
            "lease_token": wb["job"]["lease_token"],
            "request_id": "retry-role-backfill-ok",
            "expected_revision": wb["job"]["task_revision"],
            "status": "completed",
            "content": "done"
        }),
    )
    .await;
    assert_eq!(st_okb, StatusCode::OK);

    // 4. Engine override (--role reviewer --agent opencode) keeps opencode + reviewer on retry
    // without leaking reviewer's claude model/effort.
    let (st_ov, chat_ov) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node --role reviewer --agent opencode check logs"})),
    )
    .await;
    assert_eq!(st_ov, StatusCode::OK, "{chat_ov}");
    let ov_tid = chat_ov["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let (st_wo1, wo1) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_wo1, StatusCode::OK);
    assert_eq!(wo1["job"]["agent"], "opencode");
    assert_eq!(wo1["job"]["role"], "reviewer");
    assert!(wo1["job"]["model"].is_null());
    assert!(wo1["job"]["effort"].is_null());

    let (st_fo1, _) = node_submit_result(
        &router,
        &node_token,
        &ov_tid,
        json!({
            "lease_token": wo1["job"]["lease_token"],
            "request_id": "retry-ov-fail",
            "expected_revision": wo1["job"]["task_revision"],
            "status": "failed",
            "content": "transient error"
        }),
    )
    .await;
    assert_eq!(st_fo1, StatusCode::OK);

    let (st_ro, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{ov_tid}/action"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({"action": "assign_node"})),
    )
    .await;
    assert_eq!(st_ro, StatusCode::OK);

    let (st_wo2, wo2) = node_poll_work(&router, &node_token, Some(env_hdr)).await;
    assert_eq!(st_wo2, StatusCode::OK);
    assert_eq!(wo2["job"]["task_id"], ov_tid);
    assert_eq!(wo2["job"]["agent"], "opencode");
    assert_eq!(wo2["job"]["role"], "reviewer");
    assert!(wo2["job"]["model"].is_null());
    assert!(wo2["job"]["effort"].is_null());
    assert_eq!(wo2["job"]["sandbox"], "readonly");
}
