use crate::common::*;

#[tokio::test]
async fn unified_node_lease_protocol_and_brain_tools_work() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub);

    // Create a cloud node and a pc node.
    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "cloud-1", "name": "Cloud Runner", "kind": "cloud"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();
    assert!(created["install_unix"]
        .as_str()
        .unwrap()
        .contains("http://127.0.0.1:8080/node/install.sh"));

    // Node without protocol 2 header is rejected with 426.
    let bad_proto = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/node/v1/work")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_proto.status(), StatusCode::UPGRADE_REQUIRED);

    // Dispatch a job via single-brain chat (/node stub command).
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
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    // Node polls and receives exclusive lease.
    let work_resp = router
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
    assert_eq!(work_resp.status(), StatusCode::OK);
    let work_json: Value =
        serde_json::from_slice(&work_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(work_json["job"]["task_id"], task_id);
    let lease = work_json["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev = work_json["job"]["task_revision"].as_i64().unwrap();

    let events = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/events")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::COOKIE, format!("agenct-local-session={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(events.status(), StatusCode::OK);
    let mut events = events.into_body();
    let connected = events.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(connected.starts_with(b"event: connected\n"));

    // Renew lease with live progress.
    let renew = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/node/v1/tasks/{task_id}/lease"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "lease_token": lease,
                        "expected_revision": rev,
                        "stage": "Running tests",
                        "log_tail": "test ok",
                        "elapsed_secs": 3
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(renew.status(), StatusCode::OK);
    let progress = tokio::time::timeout(std::time::Duration::from_secs(1), events.frame())
        .await
        .expect("lease renewal emits SSE progress")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let frame = std::str::from_utf8(&progress).unwrap();
    let data = frame
        .strip_prefix("event: task\ndata: ")
        .unwrap()
        .trim_end();
    assert_eq!(
        serde_json::from_str::<Value>(data).unwrap(),
        json!({
            "task_id": task_id,
            "status": "running",
            "stage": "Running tests",
            "log_tail": "test ok",
            "elapsed_secs": 3
        })
    );

    // Submit result with PNG evidence attachment + idempotent replay.
    let png_b64 = STANDARD.encode(b"\x89PNG\r\n\x1a\nfake-png-body");
    let submit_payload = json!({
        "lease_token": lease,
        "request_id": "sub-1",
        "expected_revision": rev,
        "status": "completed",
        "content": "All tests passed.",
        "attachments": [{"name": "proof.png", "mime_type": "image/png", "data_base64": png_b64}]
    });
    for _ in 0..2 {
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
                    .body(Body::from(submit_payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sub.status(), StatusCode::OK);
    }

    // Check bootstrap shows completed task & attachment link in message.
    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(boot["tasks"][0]["status"], "done");
    assert!(boot["tasks"][0]["result"]
        .as_str()
        .unwrap()
        .contains("/api/attachments/att_"));
}

#[tokio::test]
async fn node_submit_prevalidates_lease_and_replay_before_storing_attachments() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-1", "kind": "pc"})),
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
        Some(json!({"message": "/node capture screenshot"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let work_resp = router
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
    assert_eq!(work_resp.status(), StatusCode::OK);
    let work_json: Value =
        serde_json::from_slice(&work_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let lease = work_json["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev = work_json["job"]["task_revision"].as_i64().unwrap();

    let png_b64 = STANDARD.encode(b"\x89PNG\r\n\x1a\nfake-evidence");
    let att_count = || {
        let db = hub.db.clone();
        async move {
            db.read(|c| {
                Ok(c.query_row("SELECT count(*) FROM attachments", [], |r| {
                    r.get::<_, i64>(0)
                })?)
            })
            .await
            .unwrap()
        }
    };

    // Invalid lease must be rejected with 409 without persisting any attachment.
    let bad_submit = router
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
                        "lease_token": "wrong-lease-token",
                        "request_id": "sub-bad",
                        "expected_revision": rev,
                        "status": "completed",
                        "content": "Done",
                        "attachments": [{"name": "ev.png", "mime_type": "image/png", "data_base64": png_b64}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_submit.status(), StatusCode::CONFLICT);
    assert_eq!(att_count().await, 0);

    // Valid submit stores exactly one attachment; idempotent replay stores zero extra copies.
    let payload = json!({
        "lease_token": lease,
        "request_id": "sub-ok",
        "expected_revision": rev,
        "status": "completed",
        "content": "Captured.",
        "attachments": [{"name": "ev.png", "mime_type": "image/png", "data_base64": png_b64}]
    })
    .to_string();
    for _ in 0..2 {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/node/v1/tasks/{task_id}/submit"))
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                    .header("x-agenct-node-protocol", "2")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(att_count().await, 1);
}

#[tokio::test]
async fn manual_deliver_invalidates_active_node_lease_and_cancel_notifies_peer() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_cookie, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_cookie, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({"name": "pc-1", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    // Queue and claim a task on Alice's node, then manually deliver it.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({"message": "/node build project"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let work_resp = router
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
        serde_json::from_slice(&work_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let lease = work_json["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev = work_json["job"]["task_revision"].as_i64().unwrap();

    let (st, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{task_id}/action"),
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({"action": "deliver", "result": "Manual answer"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Old node lease must now be rejected with 409 Conflict.
    let renew = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/node/v1/tasks/{task_id}/lease"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"lease_token": lease, "expected_revision": rev}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(renew.status(), StatusCode::CONFLICT);

    // Cross-user delegation: requester bootstrap reports owner_name; Bob cancels -> Alice receives SSE event, and delivering a canceled task is rejected.
    let (_, delegated_id, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "check logs")
            .await
            .unwrap();
    let (st, alice_boot) = req_json(
        &router,
        "GET",
        "/api/bootstrap",
        Some(&alice_cookie),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let delegated_row = alice_boot["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == delegated_id)
        .expect("delegated task visible to requester in bootstrap");
    assert_eq!(delegated_row["owner_id"], "u-bob");
    assert_eq!(delegated_row["owner_name"], "Bob");
    let mut alice_rx = hub.events.subscribe("u-alice");
    let (st, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{delegated_id}/action"),
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"action": "cancel"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ev = alice_rx.try_recv().expect("requester notified on cancel");
    assert_eq!(ev.kind, "task");
    assert!(ev.data.contains(&delegated_id));

    let (st, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{delegated_id}/action"),
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"action": "deliver", "result": "too late"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn node_long_poll_wakes_immediately_on_enqueue() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-fast", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    let poll_router = router.clone();
    let poll_token = node_token.clone();
    let poll_handle = tokio::spawn(async move {
        poll_router
            .oneshot(
                Request::builder()
                    .uri("/node/v1/work?wait=10")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::AUTHORIZATION, format!("Bearer {poll_token}"))
                    .header("x-agenct-node-protocol", "2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    });

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node ping"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let work_resp = tokio::time::timeout(std::time::Duration::from_secs(2), poll_handle)
        .await
        .expect("long-poll must wake well before 10s timeout")
        .unwrap();
    assert_eq!(work_resp.status(), StatusCode::OK);
    let work_json: Value =
        serde_json::from_slice(&work_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(work_json["job"]["task_id"].as_str(), Some(task_id.as_str()));
    assert!(work_json["job"]["lease_token"]
        .as_str()
        .is_some_and(|t| !t.is_empty()));
}

#[tokio::test]
async fn orphaned_running_tasks_fail_on_lease_expiry_rotation_and_node_removal() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, node) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-reddot", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_id = node["node"]["id"].as_str().unwrap().to_owned();
    let mut node_token = node["token"].as_str().unwrap().to_owned();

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

    // Helper to enqueue + claim a task on pc-reddot.
    let dispatch_and_claim = |title: &str, token: &str| {
        let router = router.clone();
        let cookie = cookie.clone();
        let csrf = csrf.clone();
        let title = title.to_owned();
        let token = token.to_owned();
        async move {
            let (st, chat) = req_json(
                &router,
                "POST",
                "/api/chat",
                Some(&cookie),
                Some(&csrf),
                Some(json!({"message": format!("/node {title}")})),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            let tid = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

            let poll = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/node/v1/work")
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header("x-agenct-node-protocol", "2")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(poll.status(), StatusCode::OK);
            let body: Value =
                serde_json::from_slice(&poll.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(body["job"]["task_id"].as_str(), Some(tid.as_str()));
            tid
        }
    };

    // 1. Lease expiry + global background reap fails both node_job and parent task.
    let tid_exp = dispatch_and_claim("lease expiry task", &node_token).await;
    let tid_exp_q = tid_exp.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE node_jobs SET lease_until = 1 WHERE task_id = ?1",
                [&tid_exp_q],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    agenct_hub::nodes::reap_expired_leases(&hub).await;

    let (j1, t1, r1): (String, String, String) = hub
        .db
        .read(move |conn| {
            Ok((
                conn.query_row(
                    "SELECT status FROM node_jobs WHERE task_id = ?1",
                    [&tid_exp],
                    |r| r.get(0),
                )?,
                conn.query_row("SELECT status FROM tasks WHERE id = ?1", [&tid_exp], |r| {
                    r.get(0)
                })?,
                conn.query_row(
                    "SELECT COALESCE(result, '') FROM tasks WHERE id = ?1",
                    [&tid_exp],
                    |r| r.get(0),
                )?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(j1, "failed");
    assert_eq!(t1, "failed");
    assert!(!r1.is_empty());

    // 2. Token rotation while a task is running also fails the parent task.
    let tid_rot = dispatch_and_claim("token rotate task", &node_token).await;
    let (st, rot_resp) = req_json(
        &router,
        "POST",
        &format!("/api/nodes/{node_id}/token"),
        Some(&cookie),
        Some(&csrf),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    node_token = rot_resp["token"].as_str().unwrap().to_owned();

    let t2: String = hub
        .db
        .read(move |conn| {
            Ok(
                conn.query_row("SELECT status FROM tasks WHERE id = ?1", [&tid_rot], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(t2, "failed");

    // 3. Removing a node while a task is running cascades node_jobs and fails the parent task.
    let tid_rm = dispatch_and_claim("node remove task", &node_token).await;
    let (st, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/nodes/{node_id}"),
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let t3: String = hub
        .db
        .read(move |conn| {
            Ok(
                conn.query_row("SELECT status FROM tasks WHERE id = ?1", [&tid_rm], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(t3, "failed");

    // 4. Bootstrap active task list has zero pending/running tasks left (red badge cleared).
    let (st, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let active_count = boot["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| matches!(t["status"].as_str(), Some("pending" | "running")))
        .count();
    assert_eq!(active_count, 0);
}

#[tokio::test]
async fn node_submit_accepts_backend_field_and_records_audit() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-backend", "kind": "pc"})),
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
        Some(json!({"message": "/node check backend receipt"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let task_id = chat["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    let work_resp = router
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
    assert_eq!(work_resp.status(), StatusCode::OK);
    let work_json: Value =
        serde_json::from_slice(&work_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let lease = work_json["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev = work_json["job"]["task_revision"].as_i64().unwrap();

    // Unknown fields must still return 422 due to deny_unknown_fields.
    let unknown_resp = router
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
                        "request_id": "sub-unknown",
                        "expected_revision": rev,
                        "status": "completed",
                        "content": "ok",
                        "unexpected_field": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Valid submit with backend field succeeds (200 OK) and records backend in audit_logs.
    let ok_resp = router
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
                        "request_id": "sub-backend-1",
                        "expected_revision": rev,
                        "status": "completed",
                        "content": "Done via tmux.",
                        "agent": "codex",
                        "backend": "tmux"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    let audit_title: String = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT title FROM audit_logs WHERE action = 'node_submit' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(
        audit_title.contains("pc-backend [tmux]:"),
        "expected backend in audit title, got: {audit_title}"
    );
}

#[tokio::test]
async fn verbose_node_submit_auto_digests_without_on_complete_while_short_posts_directly() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "pc-digest", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let node_token = created["token"].as_str().unwrap().to_owned();

    // Online handshake so node is eligible for /node dispatch.
    let poll_empty = router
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
    assert_eq!(poll_empty.status(), StatusCode::OK);

    // 1. Verbose report without `on_complete` must trigger automatic Brain digest while keeping full raw result in drawer.
    let (st, chat1) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node inspect service logs"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let tid1 = chat1["tasks"][0]["task_id"].as_str().unwrap().to_owned();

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
    let job1: Value =
        serde_json::from_slice(&poll1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let lease1 = job1["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev1 = job1["job"]["task_revision"].as_i64().unwrap();

    let raw_verbose = "## 完整日志排查结论\n服务已恢复健康。\n- 检查项 1：端口监听正常\n- 检查项 2：数据库连接正常\n- 检查项 3：队列积压已清空\nRAW_VERBOSE_MARKER_DO_NOT_DUMP";
    let png_b64 = STANDARD.encode([0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4]);
    let mut rx = hub.events.subscribe("u-alice");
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
                        "request_id": "sub-digest-verbose",
                        "expected_revision": rev1,
                        "status": "completed",
                        "content": raw_verbose,
                        "attachments": [{"name": "screen.png", "mime_type": "image/png", "data_base64": png_b64}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub1.status(), StatusCode::OK);

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let ev = rx.recv().await.unwrap();
            if ev.kind == "message" && ev.data.contains("\"callback\":true") {
                break;
            }
        }
    })
    .await
    .expect("auto-digest should emit completion message event");

    let (msgs, saved_result, digest_audits): (Vec<String>, Option<String>, i64) = hub
        .db
        .read({
            let tid = tid1.clone();
            move |conn| {
                let mut ms = conn
                    .prepare("SELECT content FROM messages WHERE user_id='u-alice' ORDER BY id")?;
                let msgs = ms
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                let saved_result: Option<String> =
                    conn.query_row("SELECT result FROM tasks WHERE id=?1", [&tid], |r| r.get(0))?;
                let digest_audits: i64 = conn.query_row(
                    "SELECT count(*) FROM audit_logs WHERE user_id='u-alice' AND action='task_digest' AND status='ok'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((msgs, saved_result, digest_audits))
            }
        })
        .await
        .unwrap();

    assert!(saved_result
        .as_deref()
        .is_some_and(|r| r.contains("RAW_VERBOSE_MARKER_DO_NOT_DUMP")));
    assert_eq!(digest_audits, 1);
    let last_msg = msgs.last().unwrap();
    assert!(last_msg.contains("**[节点 pc-digest"));
    assert!(last_msg.contains("已提炼节点结论：## 完整日志排查结论"));
    assert!(last_msg.contains("/api/attachments/att_"));
    assert!(!last_msg.contains("RAW_VERBOSE_MARKER_DO_NOT_DUMP"));

    // 2. Concise 1-line node output skips auto-digest and posts immediately.
    let (st, chat2) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "/node check uptime"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let tid2 = chat2["tasks"][0]["task_id"].as_str().unwrap().to_owned();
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
    let job2: Value =
        serde_json::from_slice(&poll2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let lease2 = job2["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev2 = job2["job"]["task_revision"].as_i64().unwrap();
    let sub2 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/node/v1/tasks/{tid2}/submit"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "lease_token": lease2,
                        "request_id": "sub-short-direct",
                        "expected_revision": rev2,
                        "status": "completed",
                        "content": "uptime: 14 days, load 0.12"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sub2.status(), StatusCode::OK);

    let (latest_msg, audits_after): (String, i64) = hub
        .db
        .read(|conn| {
            let msg: String = conn.query_row(
                "SELECT content FROM messages WHERE user_id='u-alice' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            let cnt: i64 = conn.query_row(
                "SELECT count(*) FROM audit_logs WHERE user_id='u-alice' AND action='task_digest'",
                [],
                |r| r.get(0),
            )?;
            Ok((msg, cnt))
        })
        .await
        .unwrap();
    assert!(latest_msg.contains("uptime: 14 days, load 0.12"));
    assert_eq!(audits_after, 1);
}

#[tokio::test]
async fn subtask_claim_fifo_and_concurrent_single_owner_mutex() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, na) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "node-a", "name": "Node A", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let token_a = na["token"].as_str().unwrap().to_owned();

    let (st, nb) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "node-b", "name": "Node B", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let token_b = nb["token"].as_str().unwrap().to_owned();

    // Enqueue task 1 on node-a, task 3 on node-b, plus an unclaimable pending task and a
    // stale-revision task on node-a.
    let (t1, t3, _t_pending, _t_stale) = hub
        .db
        .write(|conn| {
            let (t1, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn,
                "u-alice",
                "u-alice",
                "node-a",
                "first-a",
                "run first on a",
                "manual",
            )?;
            let (t3, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn, "u-alice", "u-alice", "node-b", "only-b", "run on b", "manual",
            )?;
            let (t_pending, _) = agenct_hub::nodes::create_pending_elevated_task_sync(
                conn,
                "u-alice",
                "u-alice",
                "node-a",
                "pending-a",
                "needs approval",
                agenct_hub::nodes::EnqueueOptions::default(),
            )?;
            let (t_stale, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn,
                "u-alice",
                "u-alice",
                "node-a",
                "stale-a",
                "revision mismatch",
                "manual",
            )?;
            conn.execute(
                "UPDATE tasks SET revision = revision + 5 WHERE id = ?1",
                [&t_stale],
            )?;
            Ok((t1, t3, t_pending, t_stale))
        })
        .await
        .unwrap();

    // Node B can only claim its own queued task and never steals Node A's queue.
    let (st_b1, wb1) = node_poll_work(&router, &token_b, None).await;
    assert_eq!(st_b1, StatusCode::OK);
    assert_eq!(wb1["job"]["task_id"], t3);
    let (st_b2, wb2) = node_poll_work(&router, &token_b, None).await;
    assert_eq!(st_b2, StatusCode::OK);
    assert!(wb2["job"].is_null());

    // Two concurrent polls on Node A race for the single queued task t1:
    // SQLite write-transaction atomicity guarantees exactly one caller acquires the lease.
    let ((st1, w1), (st2, w2)) = tokio::join!(
        node_poll_work(&router, &token_a, None),
        node_poll_work(&router, &token_a, None)
    );
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(st2, StatusCode::OK);
    let claimed: Vec<&Value> = [&w1["job"], &w2["job"]]
        .into_iter()
        .filter(|j| !j.is_null())
        .collect();
    assert_eq!(
        claimed.len(),
        1,
        "exactly one concurrent poll should claim t1: w1={w1}, w2={w2}"
    );
    assert_eq!(claimed[0]["task_id"], t1);
    let lease_t1 = claimed[0]["lease_token"].as_str().unwrap().to_owned();
    let rev_t1 = claimed[0]["task_revision"].as_i64().unwrap();

    // Enqueue two more tasks on node-a with explicit updated_at ordering to verify:
    // 1) while t1 holds an active lease, node-a cannot claim overlapping work;
    // 2) once each running task finishes, node-a claims queued work in FIFO order and skips
    //    pending / stale-revision rows.
    let (t2_early, t2_late) = hub
        .db
        .write(|conn| {
            let (early, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn,
                "u-alice",
                "u-alice",
                "node-a",
                "early-a",
                "fifo first",
                "manual",
            )?;
            let (late, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn,
                "u-alice",
                "u-alice",
                "node-a",
                "late-a",
                "fifo second",
                "manual",
            )?;
            conn.execute(
                "UPDATE node_jobs SET updated_at = 1000 WHERE task_id = ?1",
                [&early],
            )?;
            conn.execute(
                "UPDATE node_jobs SET updated_at = 2000 WHERE task_id = ?1",
                [&late],
            )?;
            Ok((early, late))
        })
        .await
        .unwrap();

    // While t1 is actively leased on node-a, polling must not hand out t2_early concurrently.
    let (st_blocked, w_blocked) = node_poll_work(&router, &token_a, None).await;
    assert_eq!(st_blocked, StatusCode::OK);
    assert!(
        w_blocked["job"].is_null(),
        "node-a must not claim a second job while t1 lease is active: {w_blocked}"
    );

    // Terminal submit_result boundaries: first completion succeeds, identical request_id replays
    // idempotently, and a different submission after terminal state is rejected with 409.
    let (st_ok, sub_ok) = node_submit_result(
        &router,
        &token_a,
        &t1,
        json!({
            "lease_token": lease_t1,
            "request_id": "req-t1-final",
            "expected_revision": rev_t1,
            "status": "completed",
            "content": "t1 finished cleanly"
        }),
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK, "{sub_ok}");

    let (st_replay, sub_replay) = node_submit_result(
        &router,
        &token_a,
        &t1,
        json!({
            "lease_token": lease_t1,
            "request_id": "req-t1-final",
            "expected_revision": rev_t1,
            "status": "completed",
            "content": "t1 finished cleanly"
        }),
    )
    .await;
    assert_eq!(st_replay, StatusCode::OK, "{sub_replay}");
    assert_eq!(sub_replay["ok"], true);
    assert_eq!(sub_replay["status"], "done");

    let (st_dup, _) = node_submit_result(
        &router,
        &token_a,
        &t1,
        json!({
            "lease_token": lease_t1,
            "request_id": "req-t1-other",
            "expected_revision": rev_t1,
            "status": "failed",
            "content": "late conflicting failure"
        }),
    )
    .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);

    // Now that t1 is completed, node-a claims t2_early first (FIFO), then t2_late after t2_early finishes.
    let (st_e, we) = node_poll_work(&router, &token_a, None).await;
    assert_eq!(st_e, StatusCode::OK);
    assert_eq!(we["job"]["task_id"], t2_early);
    let (st_e_done, _) = node_submit_result(
        &router,
        &token_a,
        &t2_early,
        json!({
            "lease_token": we["job"]["lease_token"],
            "request_id": "req-t2-early-done",
            "expected_revision": we["job"]["task_revision"],
            "status": "completed",
            "content": "early done"
        }),
    )
    .await;
    assert_eq!(st_e_done, StatusCode::OK);

    let (st_l, wl) = node_poll_work(&router, &token_a, None).await;
    assert_eq!(st_l, StatusCode::OK);
    assert_eq!(wl["job"]["task_id"], t2_late);
    let (st_l_done, _) = node_submit_result(
        &router,
        &token_a,
        &t2_late,
        json!({
            "lease_token": wl["job"]["lease_token"],
            "request_id": "req-t2-late-done",
            "expected_revision": wl["job"]["task_revision"],
            "status": "completed",
            "content": "late done"
        }),
    )
    .await;
    assert_eq!(st_l_done, StatusCode::OK);

    // Queue is now exhausted; pending & stale-revision jobs remain unclaimable.
    let (st_none, w_none) = node_poll_work(&router, &token_a, None).await;
    assert_eq!(st_none, StatusCode::OK);
    assert!(w_none["job"].is_null());
}

#[tokio::test]
async fn node_heartbeat_online_window_and_lease_timeout_reaping() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st, nf) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "node-fresh", "name": "Fresh Node", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let token_fresh = nf["token"].as_str().unwrap().to_owned();

    let (st, ns) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "node-stale", "name": "Stale Node", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let token_stale = ns["token"].as_str().unwrap().to_owned();

    // Newly registered nodes without any heartbeat are offline.
    let (st, nodes_init) = req_json(&router, "GET", "/api/nodes", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(nodes_init
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["online"] == false));

    // Polling /node/v1/work records a heartbeat (last_seen_at) and marks both online.
    let (st1, _) = node_poll_work(&router, &token_fresh, None).await;
    let (st2, _) = node_poll_work(&router, &token_stale, None).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(st2, StatusCode::OK);

    // Push node-stale just past ONLINE_WINDOW_SECS while keeping node-fresh inside the window.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let within_window = now - (agenct_hub::nodes::ONLINE_WINDOW_SECS - 3);
    let past_window = now - (agenct_hub::nodes::ONLINE_WINDOW_SECS + 3);
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE nodes SET last_seen_at = ?1 WHERE id = 'node-fresh'",
                [within_window],
            )?;
            conn.execute(
                "UPDATE nodes SET last_seen_at = ?1 WHERE id = 'node-stale'",
                [past_window],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (st, nodes_after) = req_json(&router, "GET", "/api/nodes", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    let arr = nodes_after.as_array().unwrap();
    let fresh_view = arr.iter().find(|n| n["id"] == "node-fresh").unwrap();
    let stale_view = arr.iter().find(|n| n["id"] == "node-stale").unwrap();
    assert_eq!(fresh_view["online"], true);
    assert_eq!(stale_view["online"], false);

    // Routing prefers the online node over the heartbeat-timed-out node.
    let picked = hub
        .db
        .read(|conn| agenct_hub::nodes::pick_node_for_task_sync(conn, "u-alice", None, false, None))
        .await
        .unwrap()
        .expect("online node should be picked");
    assert_eq!(picked.id, "node-fresh");

    // Claim a task and verify lease heartbeat renewal vs lease timeout expiration.
    let (task_id, _) = hub
        .db
        .write(|conn| {
            agenct_hub::nodes::create_task_and_enqueue_sync(
                conn,
                "u-alice",
                "u-alice",
                "node-fresh",
                "heartbeat-check",
                "long running command",
                "manual",
            )
        })
        .await
        .unwrap();

    let (st_w, work) = node_poll_work(&router, &token_fresh, None).await;
    assert_eq!(st_w, StatusCode::OK);
    let lease = work["job"]["lease_token"].as_str().unwrap().to_owned();
    let rev = work["job"]["task_revision"].as_i64().unwrap();
    let initial_until = work["job"]["lease_until"].as_i64().unwrap();

    // Valid heartbeat renewal succeeds and persists stage/log_tail.
    let (st_r, renewed) = node_renew_lease(
        &router,
        &token_fresh,
        &task_id,
        json!({
            "lease_token": lease,
            "expected_revision": rev,
            "stage": "Running tests",
            "log_tail": "test ok",
            "elapsed_secs": 12
        }),
    )
    .await;
    assert_eq!(st_r, StatusCode::OK, "{renewed}");
    assert!(renewed["lease_until"].as_i64().unwrap() >= initial_until);

    // Wrong lease token or wrong expected_revision is rejected with 409 Conflict.
    let (st_bad_tok, _) = node_renew_lease(
        &router,
        &token_fresh,
        &task_id,
        json!({
            "lease_token": "wrong-lease-token",
            "expected_revision": rev,
            "stage": "bad"
        }),
    )
    .await;
    assert_eq!(st_bad_tok, StatusCode::CONFLICT);

    let (st_bad_rev, _) = node_renew_lease(
        &router,
        &token_fresh,
        &task_id,
        json!({
            "lease_token": lease,
            "expected_revision": rev + 1,
            "stage": "bad"
        }),
    )
    .await;
    assert_eq!(st_bad_rev, StatusCode::CONFLICT);

    // Simulate missed heartbeats past lease_until: renewal now fails with 409 and reaping
    // marks both node_jobs and tasks failed while bumping task revision.
    let tid_exp = task_id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE node_jobs SET lease_until = 1 WHERE task_id = ?1",
                [&tid_exp],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (st_late, _) = node_renew_lease(
        &router,
        &token_fresh,
        &task_id,
        json!({
            "lease_token": lease,
            "expected_revision": rev,
            "stage": "too late"
        }),
    )
    .await;
    assert_eq!(st_late, StatusCode::CONFLICT);

    agenct_hub::nodes::reap_expired_leases(&hub).await;

    let tid_chk = task_id.clone();
    let (t_status, t_rev, j_status, j_stage): (String, i64, String, String) = hub
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT t.status, t.revision, j.status, j.stage
                 FROM tasks t JOIN node_jobs j ON j.task_id = t.id
                 WHERE t.id = ?1",
                [&tid_chk],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(t_status, "failed");
    assert_eq!(t_rev, rev + 1);
    assert_eq!(j_status, "failed");
    assert_eq!(j_stage, "lease_expired");
}

#[tokio::test]
async fn same_node_concurrent_claim_mutex_prevents_duplicate_and_overlapping_leases() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (st_a, na) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "mutex-a", "name": "Mutex A", "kind": "pc"})),
    )
    .await;
    assert_eq!(st_a, StatusCode::OK);
    let token_a = na["token"].as_str().unwrap().to_owned();

    let (st_b, nb) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "mutex-b", "name": "Mutex B", "kind": "pc"})),
    )
    .await;
    assert_eq!(st_b, StatusCode::OK);
    let token_b = nb["token"].as_str().unwrap().to_owned();

    // Queue three tasks on mutex-a (ordered by updated_at) and one task on mutex-b.
    let (t1, t2, t3, tb1) = hub
        .db
        .write(|conn| {
            let (t1, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn, "u-alice", "u-alice", "mutex-a", "job-1", "run 1", "manual",
            )?;
            let (t2, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn, "u-alice", "u-alice", "mutex-a", "job-2", "run 2", "manual",
            )?;
            let (t3, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn, "u-alice", "u-alice", "mutex-a", "job-3", "run 3", "manual",
            )?;
            let (tb1, _) = agenct_hub::nodes::create_task_and_enqueue_sync(
                conn, "u-alice", "u-alice", "mutex-b", "job-b1", "run b1", "manual",
            )?;
            conn.execute(
                "UPDATE node_jobs SET updated_at = 100 WHERE task_id = ?1",
                [&t1],
            )?;
            conn.execute(
                "UPDATE node_jobs SET updated_at = 200 WHERE task_id = ?1",
                [&t2],
            )?;
            conn.execute(
                "UPDATE node_jobs SET updated_at = 300 WHERE task_id = ?1",
                [&t3],
            )?;
            Ok((t1, t2, t3, tb1))
        })
        .await
        .unwrap();

    // 1. Six concurrent polls on mutex-a race against 3 queued tasks:
    // strictly ONE poll acquires t1, and ZERO overlapping leases are handed out.
    let futs: Vec<_> = (0..6)
        .map(|_| node_poll_work(&router, &token_a, None))
        .collect();
    let results = futures_util::future::join_all(futs).await;
    let mut winners = Vec::new();
    for (st, body) in results {
        assert_eq!(st, StatusCode::OK);
        if !body["job"].is_null() {
            winners.push(body["job"].clone());
        }
    }
    assert_eq!(
        winners.len(),
        1,
        "exactly one concurrent poll on mutex-a may hold an active lease, got: {winners:?}"
    );
    let job1 = &winners[0];
    assert_eq!(job1["task_id"], t1);

    // 2. Another node (mutex-b) is unaffected and claims its own job concurrently.
    let (st_b_poll, wb) = node_poll_work(&router, &token_b, None).await;
    assert_eq!(st_b_poll, StatusCode::OK);
    assert_eq!(wb["job"]["task_id"], tb1);

    // 3. A waiting long-poll on mutex-a stays blocked while t1 is running, then wakes
    // immediately when t1 submits completion and claims t2.
    let poll_router = router.clone();
    let poll_tok = token_a.clone();
    let waiter = tokio::spawn(async move {
        let resp = poll_router
            .oneshot(
                Request::builder()
                    .uri("/node/v1/work?wait=5")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::AUTHORIZATION, format!("Bearer {poll_tok}"))
                    .header("x-agenct-node-protocol", "2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        serde_json::from_slice::<Value>(&resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap()
    });

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(
        !waiter.is_finished(),
        "long-poll must not claim t2 while t1 still holds an active lease"
    );

    let (st_done1, _) = node_submit_result(
        &router,
        &token_a,
        &t1,
        json!({
            "lease_token": job1["lease_token"],
            "request_id": "mutex-t1-done",
            "expected_revision": job1["task_revision"],
            "status": "completed",
            "content": "t1 ok"
        }),
    )
    .await;
    assert_eq!(st_done1, StatusCode::OK);

    let w2 = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
        .await
        .expect("long-poll should wake immediately after t1 completion")
        .unwrap();
    assert_eq!(w2["job"]["task_id"], t2);

    // 4. While t2 is running, another immediate poll returns null; once t2's lease expires,
    // polling reaps t2 and immediately unblocks t3.
    let (st_busy, w_busy) = node_poll_work(&router, &token_a, None).await;
    assert_eq!(st_busy, StatusCode::OK);
    assert!(w_busy["job"].is_null());

    let t2_exp = t2.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE node_jobs SET lease_until = 1 WHERE task_id = ?1",
                [&t2_exp],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (st_w3, w3) = node_poll_work(&router, &token_a, None).await;
    assert_eq!(st_w3, StatusCode::OK);
    assert_eq!(w3["job"]["task_id"], t3);
}
