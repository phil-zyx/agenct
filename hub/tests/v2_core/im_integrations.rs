use crate::common::*;

#[tokio::test]
async fn wecom_and_dingtalk_ws_long_connection_bind_chat_and_proactive_push_work() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::{mpsc, Mutex};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    // 1. Mock WeCom WS server.
    let wc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wc_addr = wc_listener.local_addr().unwrap();
    let (wc_in_tx, mut wc_in_rx) = mpsc::unbounded_channel::<Value>();
    let (wc_out_tx, mut wc_out_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let Ok((stream, _)) = wc_listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let sub = ws.next().await.unwrap().unwrap();
        let sub_v: Value = serde_json::from_str(sub.to_text().unwrap()).unwrap();
        assert_eq!(sub_v["cmd"], "aibot_subscribe");
        assert_eq!(sub_v["body"]["bot_id"], "wc_bot_1");
        assert_eq!(sub_v["body"]["secret"], "wc_sec_1");
        ws.send(Message::Text(
            json!({"headers": sub_v["headers"], "errcode": 0, "errmsg": "ok"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        loop {
            tokio::select! {
                Some(v) = wc_in_rx.recv() => {
                    if ws.send(Message::Text(v.to_string().into())).await.is_err() {
                        break;
                    }
                }
                msg = ws.next() => {
                    let Some(Ok(frame)) = msg else { break };
                    if let Message::Text(t) = frame {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            let _ = wc_out_tx.send(v);
                        }
                    }
                }
            }
        }
    });

    // 2. Mock DingTalk WS server + HTTP gateway/OpenAPI/sessionWebhook server.
    let dd_ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dd_ws_addr = dd_ws_listener.local_addr().unwrap();
    let (dd_in_tx, mut dd_in_rx) = mpsc::unbounded_channel::<Value>();
    let (dd_out_tx, mut dd_out_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let Ok((stream, _)) = dd_ws_listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        loop {
            tokio::select! {
                Some(v) = dd_in_rx.recv() => {
                    if ws.send(Message::Text(v.to_string().into())).await.is_err() {
                        break;
                    }
                }
                msg = ws.next() => {
                    let Some(Ok(frame)) = msg else { break };
                    if let Message::Text(t) = frame {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            let _ = dd_out_tx.send(v);
                        }
                    }
                }
            }
        }
    });

    let dd_hooks = Arc::new(Mutex::new(Vec::<Value>::new()));
    let dd_batch = Arc::new(Mutex::new(Vec::<Value>::new()));
    let dd_http_app = Router::new()
        .route(
            "/v1.0/gateway/connections/open",
            post({
                let ws_ep = format!("ws://{dd_ws_addr}/connect");
                move |Json(body): Json<Value>| {
                    let ep = ws_ep.clone();
                    async move {
                        assert_eq!(body["clientId"], "dd_client_1");
                        assert_eq!(body["clientSecret"], "dd_sec_1");
                        Json(json!({"endpoint": ep, "ticket": "tkt+abc/123"}))
                    }
                }
            }),
        )
        .route(
            "/v1.0/oauth2/accessToken",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["appKey"], "dd_client_1");
                Json(json!({"accessToken": "dd_tok_live", "expireIn": 7200}))
            }),
        )
        .route(
            "/v1.0/robot/oToMessages/batchSend",
            post({
                let cap = dd_batch.clone();
                move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                    let cap = cap.clone();
                    async move {
                        assert_eq!(
                            headers
                                .get("x-acs-dingtalk-access-token")
                                .and_then(|v| v.to_str().ok()),
                            Some("dd_tok_live")
                        );
                        cap.lock().await.push(body);
                        Json(json!({"processQueryKey": "pq_1"}))
                    }
                }
            }),
        )
        .route(
            "/session_hook",
            post({
                let cap = dd_hooks.clone();
                move |Json(body): Json<Value>| {
                    let cap = cap.clone();
                    async move {
                        cap.lock().await.push(body);
                        Json(json!({"errcode": 0, "errmsg": "ok"}))
                    }
                }
            }),
        );
    let dd_http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dd_http_addr = dd_http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(dd_http_listener, dd_http_app).await;
    });

    // Save both IM channels and get one-time bind code.
    let (st, saved) = req_json(
        &router,
        "PUT",
        "/api/integrations/im",
        Some(&cookie),
        Some(&csrf),
        Some(json!({
            "wecom": {
                "enabled": true,
                "bot_id": "wc_bot_1",
                "secret": "wc_sec_1",
                "ws_url": format!("ws://{wc_addr}")
            },
            "dingtalk": {
                "enabled": true,
                "client_id": "dd_client_1",
                "client_secret": "dd_sec_1",
                "api_base": format!("http://{dd_http_addr}")
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{saved}");
    let bind_code = saved["bind_code"].as_str().unwrap().to_owned();

    // Wait for both WS workers to connect.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (_, cfg_get) = req_json(
                &router,
                "GET",
                "/api/integrations/im",
                Some(&cookie),
                None,
                None,
            )
            .await;
            if cfg_get["wecom"]["status"]["state"] == "connected"
                && cfg_get["dingtalk"]["status"]["state"] == "connected"
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("both wecom and dingtalk connected");

    // A) WeCom: stranger rejected, owner binds with `@Agenct /bind <code>`, chats, receives streamed reply.
    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "wc_stranger"},
            "body": {
                "msgid": "wc_m_0",
                "chattype": "single",
                "from": {"userid": "intruder"},
                "msgtype": "text",
                "text": {"content": "secret info"}
            }
        }))
        .unwrap();
    let stranger_resp = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["headers"]["req_id"] == "wc_stranger" && v["body"]["stream"]["finish"] == true {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert!(stranger_resp["body"]["stream"]["content"]
        .as_str()
        .unwrap()
        .contains("尚未绑定"));

    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "wc_bind"},
            "body": {
                "msgid": "wc_m_1",
                "chattype": "group",
                "chatid": "wc_grp_1",
                "from": {"userid": "lee_wc"},
                "msgtype": "text",
                "text": {"content": format!("@Agenct  /bind {bind_code} ")}
            }
        }))
        .unwrap();
    let wc_bind_resp = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["headers"]["req_id"] == "wc_bind" && v["body"]["stream"]["finish"] == true {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert!(wc_bind_resp["body"]["stream"]["content"]
        .as_str()
        .unwrap()
        .contains("已成功绑定"));

    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "wc_chat"},
            "body": {
                "msgid": "wc_m_2",
                "chattype": "single",
                "from": {"userid": "lee_wc"},
                "msgtype": "text",
                "text": {"content": "ping from wecom"}
            }
        }))
        .unwrap();
    let wc_chat_resp = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["headers"]["req_id"] == "wc_chat" && v["body"]["stream"]["finish"] == true {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert!(wc_chat_resp["body"]["stream"]["content"]
        .as_str()
        .unwrap()
        .contains("收到你的消息：ping from wecom"));

    // B) DingTalk: SYSTEM/ping echoes opaque, CALLBACK ACKs 200, binds via same code (until DingTalk bound too), chats via sessionWebhook.
    dd_in_tx
        .send(json!({
            "type": "SYSTEM",
            "headers": {"topic": "ping", "messageId": "dd_ping_1", "contentType": "application/json"},
            "data": "{\"opaque\":\"opq-99\"}"
        }))
        .unwrap();
    let dd_pong = tokio::time::timeout(std::time::Duration::from_secs(3), dd_out_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dd_pong["code"], 200);
    assert_eq!(dd_pong["headers"]["messageId"], "dd_ping_1");
    assert_eq!(dd_pong["data"], "{\"opaque\":\"opq-99\"}");

    let dd_hook_url = format!("http://{dd_http_addr}/session_hook");
    dd_in_tx
        .send(json!({
            "type": "CALLBACK",
            "headers": {"topic": "/v1.0/im/bot/messages/get", "messageId": "dd_cb_1"},
            "data": json!({
                "msgId": "dd_m_1",
                "senderStaffId": "lee_dd",
                "conversationType": "1",
                "conversationId": "dd_cid_1",
                "robotCode": "dd_rc_1",
                "sessionWebhook": dd_hook_url,
                "text": {"content": format!("绑定 {bind_code}")}
            }).to_string()
        }))
        .unwrap();
    let dd_ack1 = tokio::time::timeout(std::time::Duration::from_secs(3), dd_out_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dd_ack1["code"], 200);
    assert_eq!(dd_ack1["headers"]["messageId"], "dd_cb_1");

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if !dd_hooks.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("dingtalk bind confirmation posted to sessionWebhook");

    dd_in_tx
        .send(json!({
            "type": "CALLBACK",
            "headers": {"topic": "/v1.0/im/bot/messages/get", "messageId": "dd_cb_2"},
            "data": json!({
                "msgId": "dd_m_2",
                "senderStaffId": "lee_dd",
                "conversationType": "1",
                "conversationId": "dd_cid_1",
                "robotCode": "dd_rc_1",
                "sessionWebhook": format!("http://{dd_http_addr}/session_hook"),
                "text": {"content": "hello dingtalk"}
            }).to_string()
        }))
        .unwrap();
    let dd_ack2 = tokio::time::timeout(std::time::Duration::from_secs(3), dd_out_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dd_ack2["code"], 200);
    assert_eq!(dd_ack2["headers"]["messageId"], "dd_cb_2");

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if dd_hooks.lock().await.len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("dingtalk chat reply posted to sessionWebhook");
    let hooks_snapshot = dd_hooks.lock().await.clone();
    assert!(hooks_snapshot[1]["markdown"]["text"]
        .as_str()
        .unwrap()
        .contains("收到你的消息：hello dingtalk"));

    // C) Proactive test push exercises BOTH WeCom `aibot_send_msg` and DingTalk OpenAPI `batchSend`.
    let (st_test, test_res) = req_json(
        &router,
        "POST",
        "/api/integrations/im/test",
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st_test, StatusCode::OK, "{test_res}");
    assert_eq!(test_res["delivered"], json!(["wecom", "dingtalk"]));

    let wc_push = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["cmd"] == "aibot_send_msg" {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(wc_push["body"]["chatid"], "lee_wc");
    assert_eq!(wc_push["body"]["chat_type"], 1);

    let batch_snapshot = dd_batch.lock().await.clone();
    assert_eq!(batch_snapshot.len(), 1);
    assert_eq!(batch_snapshot[0]["robotCode"], "dd_rc_1");
    assert_eq!(batch_snapshot[0]["userIds"], json!(["lee_dd"]));
    assert_eq!(batch_snapshot[0]["msgKey"], "sampleMarkdown");
    let parsed_param: Value =
        serde_json::from_str(batch_snapshot[0]["msgParam"].as_str().unwrap()).unwrap();
    assert!(parsed_param["text"].as_str().unwrap().contains("已连通"));
}

#[tokio::test]
async fn shared_wecom_bot_routes_group_colleagues_to_isolated_accounts_and_collab_pushes() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::mpsc;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    let hub = Hub::open(cfg).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let wc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wc_addr = wc_listener.local_addr().unwrap();
    let (wc_in_tx, mut wc_in_rx) = mpsc::unbounded_channel::<Value>();
    let (wc_out_tx, mut wc_out_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let Ok((stream, _)) = wc_listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let sub = ws.next().await.unwrap().unwrap();
        let sub_v: Value = serde_json::from_str(sub.to_text().unwrap()).unwrap();
        ws.send(Message::Text(
            json!({"headers": sub_v["headers"], "errcode": 0, "errmsg": "ok"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        loop {
            tokio::select! {
                Some(v) = wc_in_rx.recv() => {
                    if ws.send(Message::Text(v.to_string().into())).await.is_err() {
                        break;
                    }
                }
                msg = ws.next() => {
                    let Some(Ok(frame)) = msg else { break };
                    if let Message::Text(t) = frame {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            let _ = wc_out_tx.send(v);
                        }
                    }
                }
            }
        }
    });

    // 1. Alice configures shared WeCom bot and binds `alice_wx`.
    let (st, alice_im) = req_json(
        &router,
        "PUT",
        "/api/integrations/im",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "wecom": {
                "enabled": true,
                "bot_id": "wc_shared",
                "secret": "wc_shared_sec",
                "ws_url": format!("ws://{wc_addr}")
            },
            "issue_bind_code": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let alice_code = alice_im["bind_code"].as_str().unwrap().to_owned();

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let (_, im_g) = req_json(
                &router,
                "GET",
                "/api/integrations/im",
                Some(&bob_c),
                None,
                None,
            )
            .await;
            if im_g["shared_wecom_online"] == true {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("bob should see shared_wecom_online=true");

    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "sh_bind_a"},
            "body": {
                "msgid": "sh_m_bind_a",
                "chattype": "group",
                "chatid": "grp_team",
                "from": {"userid": "alice_wx"},
                "msgtype": "text",
                "text": {"content": format!("@Agenct /bind {alice_code}")}
            }
        }))
        .unwrap();
    let bind_a = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["headers"]["req_id"] == "sh_bind_a" && v["body"]["stream"]["finish"] == true {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert!(bind_a["body"]["stream"]["content"]
        .as_str()
        .unwrap()
        .contains("Alice (@alice)"));

    // 2. Unbound stranger `@Agenct` in group gets setup instructions and cannot touch Alice's space.
    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "sh_unbound"},
            "body": {
                "msgid": "sh_m_unbound",
                "chattype": "group",
                "chatid": "grp_team",
                "from": {"userid": "charlie_wx"},
                "msgtype": "text",
                "text": {"content": "@Agenct /remember Charlie入侵"}
            }
        }))
        .unwrap();
    let unbound_resp = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["headers"]["req_id"] == "sh_unbound" && v["body"]["stream"]["finish"] == true {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert!(unbound_resp["body"]["stream"]["content"]
        .as_str()
        .unwrap()
        .contains("尚未绑定个人 Agenct 账号"));

    // 3. Bob (non-admin colleague, no bot credentials needed) issues his own bind code and binds `bob_wx`.
    let (st, bob_im) = req_json(
        &router,
        "PUT",
        "/api/integrations/im",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"issue_bind_code": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{bob_im}");
    let bob_code = bob_im["bind_code"].as_str().unwrap().to_owned();

    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "sh_bind_b"},
            "body": {
                "msgid": "sh_m_bind_b",
                "chattype": "group",
                "chatid": "grp_team",
                "from": {"userid": "bob_wx"},
                "msgtype": "text",
                "text": {"content": format!("@Agenct /bind {bob_code}")}
            }
        }))
        .unwrap();
    let bind_b = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["headers"]["req_id"] == "sh_bind_b" && v["body"]["stream"]["finish"] == true {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert!(bind_b["body"]["stream"]["content"]
        .as_str()
        .unwrap()
        .contains("Bob (@bob)"));

    // 4. Both speak in the same group: each message routes strictly to the sender's own isolated account.
    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "sh_mem_a"},
            "body": {
                "msgid": "sh_m_mem_a",
                "chattype": "group",
                "chatid": "grp_team",
                "from": {"userid": "alice_wx"},
                "msgtype": "text",
                "text": {"content": "@Agenct /remember Alice机密123"}
            }
        }))
        .unwrap();
    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "sh_mem_b"},
            "body": {
                "msgid": "sh_m_mem_b",
                "chattype": "group",
                "chatid": "grp_team",
                "from": {"userid": "bob_wx"},
                "msgtype": "text",
                "text": {"content": "@Agenct /remember Bob机密456"}
            }
        }))
        .unwrap();
    let mut got_a = false;
    let mut got_b = false;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !(got_a && got_b) {
            let v = wc_out_rx.recv().await.unwrap();
            if v["body"]["stream"]["finish"] == true {
                if v["headers"]["req_id"] == "sh_mem_a" {
                    got_a = true;
                } else if v["headers"]["req_id"] == "sh_mem_b" {
                    got_b = true;
                }
            }
        }
    })
    .await
    .unwrap();

    let (alice_mem, bob_mem): (String, String) = hub
        .db
        .read(|conn| {
            let a: String = conn.query_row(
                "SELECT memory_md FROM agent_profiles WHERE user_id='u-alice'",
                [],
                |r| r.get(0),
            )?;
            let b: String = conn.query_row(
                "SELECT memory_md FROM agent_profiles WHERE user_id='u-bob'",
                [],
                |r| r.get(0),
            )?;
            Ok((a, b))
        })
        .await
        .unwrap();
    assert!(
        alice_mem.contains("Alice机密123")
            && !alice_mem.contains("Bob机密456")
            && !alice_mem.contains("Charlie入侵")
    );
    assert!(bob_mem.contains("Bob机密456") && !bob_mem.contains("Alice机密123"));

    // 5. Alice delegates to `@bob` via shared WeCom group -> Bob receives 1v1 private push (`chatid=bob_wx, chat_type=1`).
    wc_in_tx
        .send(json!({
            "cmd": "aibot_msg_callback",
            "headers": {"req_id": "sh_del_a"},
            "body": {
                "msgid": "sh_m_del_a",
                "chattype": "group",
                "chatid": "grp_team",
                "from": {"userid": "alice_wx"},
                "msgtype": "text",
                "text": {"content": "@Agenct @bob 请协助核查接口"}
            }
        }))
        .unwrap();
    let bob_push = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let v = wc_out_rx.recv().await.unwrap();
            if v["cmd"] == "aibot_send_msg" && v["body"]["chatid"] == "bob_wx" {
                break v;
            }
        }
    })
    .await
    .expect("delegation should push 1v1 privately to Bob via shared WeCom WS");
    assert_eq!(bob_push["body"]["chat_type"], 1);

    // 6. Bob can also trigger `/api/integrations/im/test` using the shared WS connection.
    let (st_bob_test, bob_test_res) = req_json(
        &router,
        "POST",
        "/api/integrations/im/test",
        Some(&bob_c),
        Some(&bob_csrf),
        None,
    )
    .await;
    assert_eq!(st_bob_test, StatusCode::OK, "{bob_test_res}");
    assert_eq!(bob_test_res["delivered"], json!(["wecom"]));
}
