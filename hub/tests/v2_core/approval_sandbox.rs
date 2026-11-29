use crate::common::*;

#[tokio::test]
async fn sandbox_blocked_task_and_one_shot_manual_elevation_enforce_boundaries() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"name": "pc-sb", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    // 1. LLM cannot self-escalate via sandbox="elevated".
    let (st, bad_sb) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "/node --sandbox elevated 尝试自我提权"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(bad_sb["tasks"].as_array().unwrap().is_empty());

    // 2. Dispatch a normal task; node polls WITHOUT elevated:1 advertised.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "/node --agent opencode 查进程快照"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let work1 = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(
                    "x-agenct-node-env",
                    "kind:pc | os:linux | host:lab | agent:opencode | agents:opencode | sandbox:workspace-write",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(work1.status(), StatusCode::OK);
    let w1: Value =
        serde_json::from_slice(&work1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(w1["job"]["authorization"], "manual");
    let lease1 = w1["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev1 = w1["job"]["task_revision"].as_i64().unwrap();

    // Submit failure with blocked_reason -> persisted on task and exposed via /api/bootstrap.
    let sub1 = router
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
                        "lease_token": lease1,
                        "request_id": "sub-blk-1",
                        "expected_revision": rev1,
                        "status": "failed",
                        "content": "! permission requested: external_directory (/proc/*); auto-rejecting",
                        "agent": "opencode",
                        "blocked_reason": "permission requested: external_directory (/proc/*); auto-rejecting"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub1.status(), StatusCode::OK);

    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let tv = boot["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == task_id)
        .unwrap();
    assert_eq!(
        tv["blocked_reason"],
        "permission requested: external_directory (/proc/*); auto-rejecting"
    );

    // 3. retry_elevated fails while node does not advertise elevated:1.
    let (st, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Node heartbeats with elevated:1; retry_elevated succeeds once and clears blocked_reason.
    let work_poll_elev = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(
                    "x-agenct-node-env",
                    "kind:pc | os:linux | host:lab | agent:opencode | agents:opencode | sandbox:workspace-write | elevated:1",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(work_poll_elev.status(), StatusCode::OK);

    // Cross-user cannot elevate Alice's task.
    let (st, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, elev_res) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{elev_res}");
    assert_eq!(elev_res["sandbox"], "elevated");

    let work2 = router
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
    assert_eq!(work2.status(), StatusCode::OK);
    let w2: Value =
        serde_json::from_slice(&work2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(w2["job"]["sandbox"], "elevated");
    assert_eq!(w2["job"]["authorization"], "manual");
    let lease2 = w2["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev2 = w2["job"]["task_revision"].as_i64().unwrap();

    // Submit failure again, then normal assign_node must reset sandbox back to normal (None).
    let sub2 = router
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
                        "lease_token": lease2,
                        "request_id": "sub-blk-2",
                        "expected_revision": rev2,
                        "status": "failed",
                        "content": "still failed"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub2.status(), StatusCode::OK);

    let (st, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "assign_node"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let work3 = router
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
    let w3: Value =
        serde_json::from_slice(&work3.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(w3["job"]["sandbox"].is_null());
    let lease3 = w3["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev3 = w3["job"]["task_revision"].as_i64().unwrap();

    // Running task cannot be elevated mid-flight.
    let (st_run, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st_run, StatusCode::BAD_REQUEST);

    // Completed task CAN be elevated on demand by owner (e.g., to finish skipped `git push`).
    let sub3 = router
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
                        "lease_token": lease3,
                        "request_id": "sub-done-3",
                        "expected_revision": rev3,
                        "status": "completed",
                        "content": "local commit done, push skipped due to sandbox"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub3.status(), StatusCode::OK);

    let (st_done_elev, done_elev_res) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st_done_elev, StatusCode::OK, "{done_elev_res}");
    assert_eq!(done_elev_res["sandbox"], "elevated");

    let elev_audits: i64 = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM audit_logs WHERE action = 'task_elevate' AND user_id = 'u-alice'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(elev_audits, 2);
}

#[tokio::test]
async fn im_and_chat_approve_code_elevates_blocked_task_once_without_llm() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (_bob_c, _bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    // Local mock WeCom AI Bot WebSocket server.
    let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let (to_ws_tx, mut to_ws_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (from_ws_tx, mut from_ws_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let Ok((stream, _)) = ws_listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let sub_msg = ws.next().await.unwrap().unwrap();
        let sub_val: Value = serde_json::from_str(sub_msg.to_text().unwrap()).unwrap();
        assert_eq!(sub_val["cmd"], "aibot_subscribe");
        ws.send(Message::Text(
            json!({"headers": sub_val["headers"], "errcode": 0, "errmsg": "ok"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        loop {
            tokio::select! {
                Some(out) = to_ws_rx.recv() => {
                    if ws.send(Message::Text(out.to_string().into())).await.is_err() {
                        break;
                    }
                }
                incoming = ws.next() => {
                    let Some(Ok(frame)) = incoming else { break };
                    if let Message::Text(t) = frame {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            let _ = from_ws_tx.send(v);
                        }
                    }
                }
            }
        }
    });

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"name": "pc-im", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    let (st, im_cfg) = req_json(
        &router,
        "PUT",
        "/api/integrations/im",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "wecom": {
                "enabled": true,
                "bot_id": "bot-im-approve",
                "secret": "sec-im-approve",
                "ws_url": format!("ws://{ws_addr}")
            },
            "issue_bind_code": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{im_cfg}");
    let bind_code = im_cfg["bind_code"].as_str().unwrap().to_owned();

    // Bind Alice's WeCom user via `/bind <code>` over WebSocket.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (_, boot_im) = req_json(
                &router,
                "GET",
                "/api/integrations/im",
                Some(&alice_c),
                None,
                None,
            )
            .await;
            if boot_im["wecom"]["status"]["state"] == "connected" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("wecom ws connected");

    to_ws_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "wc_bind_1"},
            "body": {
                "msgid": "msg_bind_1",
                "chattype": "single",
                "chatid": "",
                "from": {"userid": "alice_wx"},
                "msgtype": "text",
                "text": {"content": format!("/bind {bind_code}")}
            }
        }))
        .unwrap();
    let bind_reply = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let f = from_ws_rx.recv().await.unwrap();
            if f["cmd"] == "aibot_respond_msg" && f["body"]["stream"]["finish"] == true {
                break f;
            }
        }
    })
    .await
    .unwrap();
    assert!(bind_reply["body"]["stream"]["content"]
        .as_str()
        .unwrap()
        .contains("已成功绑定"));

    // Dispatch a task to Alice's node.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "/node --agent opencode 推送发布分支"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let w1_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(
                    "x-agenct-node-env",
                    "kind:pc | os:linux | host:lab | agent:opencode | agents:opencode | sandbox:workspace-write | isolation:bwrap | elevated:1",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(w1_resp.status(), StatusCode::OK);
    let w1: Value =
        serde_json::from_slice(&w1_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let lease1 = w1["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev1 = w1["job"]["task_revision"].as_i64().unwrap();

    // Node submits failure with blocked_reason -> approval code issued and appended to assistant message.
    let sub1 = router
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
                        "lease_token": lease1,
                        "request_id": "sub-im-blk-1",
                        "expected_revision": rev1,
                        "status": "failed",
                        "content": "Host key verification failed.",
                        "agent": "opencode",
                        "blocked_reason": "Host key verification failed`，实际 `OUT_ERR`）。"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub1.status(), StatusCode::OK);

    let last_msg: String = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT content FROM messages WHERE user_id='u-alice' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    let marker = "`/approve ";
    let idx = last_msg.find(marker).expect("approval command emitted");
    let code = last_msg[idx + marker.len()..idx + marker.len() + 6].to_owned();
    assert_eq!(code.len(), 6);
    assert!(code.bytes().all(|b| b.is_ascii_alphanumeric()));
    assert!(
        last_msg.contains(&format!("`/approve {code}`")),
        "unmatched backticks corrupted approval markdown: {last_msg}"
    );
    assert!(
        !last_msg.contains("）。）。"),
        "duplicate trailing punctuation in footer: {last_msg}"
    );

    // Normal Chinese sentence starting with "放行" must NOT be treated as an approval command.
    let (st, chat_normal) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "放行这个是交付的时候权限授权是不"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        !chat_normal["reply"].as_str().unwrap().contains("单次放行"),
        "natural sentence unexpectedly intercepted: {chat_normal}"
    );

    // Bob cannot consume Alice's code.
    let err_bob = agenct_hub::collab::consume_approval_code(&hub, "u-bob", &code)
        .await
        .err()
        .expect("cross-user code must fail");
    assert_eq!(err_bob.0, StatusCode::BAD_REQUEST);

    // Alice approves via WeCom long-connection using lowercase /approve <code> -> elevated job queued!
    to_ws_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "wc_approve_1"},
            "body": {
                "msgid": "msg_approve_1",
                "chattype": "single",
                "chatid": "",
                "from": {"userid": "alice_wx"},
                "msgtype": "text",
                "text": {"content": format!(" /approve {} ", code.to_ascii_lowercase())}
            }
        }))
        .unwrap();
    let app_reply = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let f = from_ws_rx.recv().await.unwrap();
            if f["cmd"] == "aibot_respond_msg"
                && f["headers"]["req_id"] == "wc_approve_1"
                && f["body"]["stream"]["finish"] == true
            {
                break f;
            }
        }
    })
    .await
    .unwrap();
    assert!(
        app_reply["body"]["stream"]["content"]
            .as_str()
            .unwrap()
            .contains("已授权单次放行重试"),
        "{app_reply}"
    );

    let w2_resp = router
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
    let w2: Value =
        serde_json::from_slice(&w2_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(w2["job"]["task_id"], task_id);
    assert_eq!(w2["job"]["sandbox"], "elevated");
    assert_eq!(w2["job"]["authorization"], "manual");

    // Replaying the same approval code via Web chat must be rejected as already used.
    let (st, replay_res) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": format!("放行 {code}")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        replay_res["reply"]
            .as_str()
            .unwrap()
            .contains("单次放行未生效"),
        "{replay_res}"
    );

    let audit_cnt: i64 = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM audit_logs WHERE action = 'task_elevate' AND detail LIKE '%chat_approve%'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(audit_cnt, 1);

    // Finish w2 first so the node queue is idle before testing proactive require_elevation.
    let lease2 = w2["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev2 = w2["job"]["task_revision"].as_i64().unwrap();
    let sub2 = router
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
                        "lease_token": lease2,
                        "request_id": "sub-im-done-2",
                        "expected_revision": rev2,
                        "status": "completed",
                        "content": "pushed ok"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub2.status(), StatusCode::OK);

    // Proactive Chat-First `require_elevation=true`: creates `pending` task + `/approve` code,
    // NEVER executes before human approval, and runs `elevated` right after `/approve`.
    let (st, req_elev_chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "/node --require-elevation true git push origin master"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{req_elev_chat}");
    assert_eq!(req_elev_chat["tasks"][0]["status"], "pending");
    assert_eq!(req_elev_chat["tasks"][0]["sandbox"], "elevated");
    let pending_tid = req_elev_chat["tasks"][0]["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let reply2 = req_elev_chat["reply"].as_str().unwrap();
    let idx2 = reply2
        .find("`/approve ")
        .expect("guaranteed approval prompt in chat reply");
    let code2 = reply2[idx2 + "`/approve ".len()..idx2 + "`/approve ".len() + 6].to_owned();

    // Node polling BEFORE human approval MUST receive null job.
    let poll_before = router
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
    let pb: Value =
        serde_json::from_slice(&poll_before.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert!(
        pb["job"].is_null(),
        "pending elevated task leaked to node before approval: {pb}"
    );

    // Human approves via Web chat `/approve <code>` -> task enters queue with sandbox="elevated".
    let (st_app, app_res) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": format!("/approve {code2}")})),
    )
    .await;
    assert_eq!(st_app, StatusCode::OK, "{app_res}");

    let poll_after = router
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
    let pa: Value =
        serde_json::from_slice(&poll_after.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(pa["job"]["task_id"], pending_tid);
    assert_eq!(pa["job"]["sandbox"], "elevated");
    assert_eq!(pa["job"]["authorization"], "manual");

    // Web-initiated require_elevation also proactively notified Alice on her bound WeCom bot.
    let pushed = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let f = from_ws_rx.recv().await.unwrap();
            if f["cmd"] == "aibot_send_msg"
                && f["body"]["markdown"]["content"]
                    .as_str()
                    .is_some_and(|c| c.contains(&code2))
            {
                break f;
            }
        }
    })
    .await
    .expect("elevation approval code should push proactively to bound IM");
    assert_eq!(pushed["body"]["chatid"], "alice_wx");
}

#[tokio::test]
async fn approval_code_state_machine_transitions_and_guards() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (_bob_c, _bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"id": "elev-node", "name": "Elevated Node", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    // Advertise elevated:1 capability via heartbeat poll.
    let (st_env, _) = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | os:linux | host:lab | agent:codex | agents:codex | elevated:1"),
    )
    .await;
    assert_eq!(st_env, StatusCode::OK);

    // Stage a pending elevated task with an approval code.
    let (task_id, code) = hub
        .db
        .write(|conn| {
            agenct_hub::nodes::create_pending_elevated_task_sync(
                conn,
                "u-alice",
                "u-alice",
                "elev-node",
                "deploy-prod",
                "restart systemd service",
                agenct_hub::nodes::EnqueueOptions {
                    agent: "codex",
                    role: "ops",
                    model: "gpt-5.4",
                    effort: "high",
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(code.len(), 6);

    // While pending approval, the node cannot claim the task.
    let (st_pre, pre_work) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_pre, StatusCode::OK);
    assert!(pre_work["job"].is_null());

    // 1. Malformed code rejected and audited.
    let bad_fmt = agenct_hub::collab::consume_approval_code(&hub, "u-alice", "NO")
        .await
        .err()
        .expect("short code must fail");
    assert_eq!(bad_fmt.0, StatusCode::BAD_REQUEST);

    // 2. Another user cannot consume Alice's approval code.
    let wrong_user = agenct_hub::collab::consume_approval_code(&hub, "u-bob", &code)
        .await
        .err()
        .expect("foreign user must not consume Alice's code");
    assert_eq!(wrong_user.0, StatusCode::BAD_REQUEST);

    // 3. Expired approval code is rejected and task stays pending.
    let tid_exp = task_id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE elevate_approvals SET expires_at = 1 WHERE task_id = ?1",
                [&tid_exp],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let expired = agenct_hub::collab::consume_approval_code(&hub, "u-alice", &code)
        .await
        .err()
        .expect("expired code must fail");
    assert_eq!(expired.0, StatusCode::BAD_REQUEST);

    // Restore expiry and approve with lowercase code (case-insensitive check).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let tid_res = task_id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE elevate_approvals SET expires_at = ?2 WHERE task_id = ?1",
                rusqlite::params![tid_res, now + 300],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let outcome =
        agenct_hub::collab::consume_approval_code(&hub, "u-alice", &code.to_ascii_lowercase())
            .await
            .expect("valid approval code should transition pending -> running");
    assert_eq!(outcome.task_id, task_id);
    assert_eq!(outcome.node_id, "elev-node");

    // Verify DB state: approval marked used, task running @ rev 1, elevated job queued.
    let tid_chk = task_id.clone();
    let (t_status, t_rev, j_status, j_sandbox, used_at): (
        String,
        i64,
        String,
        String,
        Option<i64>,
    ) = hub
        .db
        .read(move |conn| {
            let (ts, tr, js, jsb): (String, i64, String, String) = conn.query_row(
                "SELECT t.status, t.revision, j.status, j.sandbox
                 FROM tasks t JOIN node_jobs j ON j.task_id = t.id
                 WHERE t.id = ?1",
                [&tid_chk],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            let ua: Option<i64> = conn.query_row(
                "SELECT used_at FROM elevate_approvals WHERE task_id = ?1",
                [&tid_chk],
                |r| r.get(0),
            )?;
            Ok((ts, tr, js, jsb, ua))
        })
        .await
        .unwrap();
    assert_eq!(t_status, "running");
    assert_eq!(t_rev, 1);
    assert_eq!(j_status, "queued");
    assert_eq!(j_sandbox, "elevated");
    assert!(used_at.is_some());

    // 4. Replaying the already-used approval code is rejected.
    let replay = agenct_hub::collab::consume_approval_code(&hub, "u-alice", &code)
        .await
        .err()
        .expect("used approval code must not replay");
    assert_eq!(replay.0, StatusCode::BAD_REQUEST);

    // 5. While task is running, manual retry_elevated is rejected.
    let (st_run_elev, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st_run_elev, StatusCode::BAD_REQUEST);

    // Node now claims the approved elevated job with preserved role/model/effort and completes it.
    let (st_w, w) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_w, StatusCode::OK);
    assert_eq!(w["job"]["task_id"], task_id);
    assert_eq!(w["job"]["task_revision"], 1);
    assert_eq!(w["job"]["sandbox"], "elevated");
    assert_eq!(w["job"]["role"], "ops");
    assert_eq!(w["job"]["model"], "gpt-5.4");
    assert_eq!(w["job"]["effort"], "high");
    let lease = w["job"]["lease_token"].as_str().unwrap().to_owned();

    let (st_sub, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": lease,
            "request_id": "elev-done-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "service restarted"
        }),
    )
    .await;
    assert_eq!(st_sub, StatusCode::OK);

    // 6. From done state, retry_elevated transitions back to running @ revision 2;
    // after canceling, retry_elevated is rejected.
    let (st_re, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st_re, StatusCode::OK);

    let (st_can, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "cancel"})),
    )
    .await;
    assert_eq!(st_can, StatusCode::OK);

    let (st_can_elev, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"action": "retry_elevated"})),
    )
    .await;
    assert_eq!(st_can_elev, StatusCode::BAD_REQUEST);
}
