use crate::common::*;

#[tokio::test]
async fn attachment_acl_and_ssrf_and_automation_permissions_are_enforced() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    // 1. Attachment ACL: Alice uploads a text attachment; Bob cannot download even after pasting its ID in chat!
    let (st, att) = req_json(
        &router,
        "POST",
        "/api/attachments",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "name": "secret.txt",
            "mime_type": "text/plain",
            "data_base64": STANDARD.encode("top-secret-notes")
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let att_id = att["id"].as_str().unwrap();

    let _ = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"message": format!("Trying to steal {att_id}")})),
    )
    .await;
    let bob_dl = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{att_id}"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::COOKIE, format!("agenct-local-session={bob_c}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_dl.status(), StatusCode::NOT_FOUND);

    // 2. SSRF protection: IM webhook rejects loopback/metadata/unallowlisted domains; GitLab rejects arbitrary base_url.
    for bad_url in [
        "http://127.0.0.1:8080/health",
        "http://169.254.169.254/latest/meta-data/",
        "https://evil.example.com/hook",
    ] {
        let (st, _) = req_json(
            &router,
            "PUT",
            "/api/integrations/im",
            Some(&alice_c),
            Some(&alice_csrf),
            Some(json!({"provider": "feishu", "webhook_url": bad_url})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "should reject {bad_url}");
    }

    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/integrations/gitlab",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"base_url": "http://127.0.0.1:9999", "token": "glpat-123"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 3. Cross-user delegation respects Bob's auto_accept (default false) and grants attachment access.
    let (_, _) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"id": "bob-pc", "name": "Bob PC", "kind": "pc"})),
    )
    .await;

    let (st, del) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": format!("@bob please review {att_id}")})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del["tasks"][0]["mode"], "pending_manual");

    // Now Bob IS explicitly granted access to Alice's delegated attachment!
    let bob_dl_after = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{att_id}"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::COOKIE, format!("agenct-local-session={bob_c}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_dl_after.status(), StatusCode::OK);

    // 4. Enable auto_accept, verify auto_queued, then revoke auto_accept and verify queued job is marked failed.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/automation/permissions",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"auto_accept": true, "auto_deliver": false, "gitlab_execute": false, "gitlab_reply": false})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, del2) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({"message": "@bob auto handle this"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del2["tasks"][0]["mode"], "auto_queued");
    let auto_tid = del2["tasks"][0]["task_id"].as_str().unwrap().to_owned();

    // Revoke auto_accept -> queued delegation job immediately becomes failed!
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/automation/permissions",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"auto_accept": false, "auto_deliver": false, "gitlab_execute": false, "gitlab_reply": false})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (job_status, task_status): (String, String) = hub
        .db
        .read(move |conn| {
            Ok((
                conn.query_row(
                    "SELECT status FROM node_jobs WHERE task_id = ?1",
                    [&auto_tid],
                    |r| r.get(0),
                )?,
                conn.query_row("SELECT status FROM tasks WHERE id = ?1", [&auto_tid], |r| {
                    r.get(0)
                })?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(job_status, "failed");
    assert_eq!(task_status, "failed");

    // 5. Append-only audit_logs trigger rejects UPDATE/DELETE.
    let update_err = hub
        .db
        .write(|conn| {
            conn.execute("UPDATE audit_logs SET title='tampered'", [])?;
            Ok(())
        })
        .await;
    assert!(update_err.is_err());
}

#[tokio::test]
async fn gitlab_webhook_requires_auth_and_respects_gitlab_execute_flag() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let _ = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub);

    // Unauthenticated webhook rejected.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/gitlab")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"body": "@alice check build"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Valid secret -> notified_only because gitlab_execute defaults to false.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/gitlab")
                .header(header::HOST, "127.0.0.1:8080")
                .header("x-gitlab-token", "wh-secret-1234567890")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"body": "@alice check build"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["triggered"][0]["status"], "notified_only");
}

#[tokio::test]
async fn secrets_encryption_at_rest_and_rotation() {
    use agenct_hub::secrets::{
        reencrypt_db, SecretCipher, SCOPE_GITLAB, SCOPE_IM, SCOPE_USER_MODELS,
    };

    let mock_llm = Router::new().route(
        "/v1/chat/completions",
        post(|headers: axum::http::HeaderMap| async move {
            assert_eq!(
                headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok()),
                Some("Bearer sk-secret-brain-key-9876")
            );
            Json(json!({
                "choices": [{"message": {"content": "im webhook decrypted ok"}}]
            }))
        }),
    );
    let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(llm_listener, mock_llm).await.unwrap();
    });

    let mut cfg = test_config("https://git.example.com");
    cfg.allow_private_outbound = true;
    cfg.master_key = Some("test-master-key-0123456789abcdef0123456789".into());
    let hub = Hub::open(cfg).unwrap();
    let router = app(hub.clone());

    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, _) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;

    let (st, m_res) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "brain": {
                "url": format!("http://{llm_addr}/v1/chat/completions"),
                "model": "brain-v1",
                "api_key": "sk-secret-brain-key-9876",
                "supports_images": false
            },
            "vision": {
                "url": format!("http://{llm_addr}/v1/chat/completions"),
                "model": "vision-v1",
                "api_key": "sk-secret-vision-key-4321"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{m_res}");
    assert_eq!(m_res["brain"]["key_preview"], "****9876");

    let (st, gl_res) = req_json(
        &router,
        "PUT",
        "/api/integrations/gitlab",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "base_url": "https://git.example.com",
            "username": "alice",
            "token": "glpat-super-secret-token-7777"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{gl_res}");

    let (st, im_res) = req_json(
        &router,
        "PUT",
        "/api/integrations/im",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "wecom": {
                "enabled": false,
                "bot_id": "wecom-bot-alice",
                "secret": "wecom-sec-secret-111"
            },
            "dingtalk": {
                "enabled": false,
                "client_id": "dd-client-alice",
                "client_secret": "dd-sec-secret-222"
            },
            "provider": "feishu",
            "webhook_url": "https://open.feishu.cn/open-apis/bot/v2/hook/secret-hook-xyz",
            "webhook_secret": "wh-sec-333",
            "issue_bind_code": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{im_res}");
    assert!(im_res["bind_code"].as_str().is_some_and(|c| c.len() == 6));

    // Verify raw SQLite cells store AEAD ciphertext without leaking any plaintext secrets.
    let (raw_model, raw_gl, raw_im): (String, String, String) = hub
        .db
        .read(|conn| {
            let m: String = conn.query_row(
                "SELECT config_json FROM user_models WHERE user_id='u-alice'",
                [],
                |r| r.get(0),
            )?;
            let gl: String = conn.query_row(
                "SELECT config_json FROM integrations WHERE user_id='u-alice' AND kind='gitlab'",
                [],
                |r| r.get(0),
            )?;
            let im: String = conn.query_row(
                "SELECT config_json FROM integrations WHERE user_id='u-alice' AND kind='im'",
                [],
                |r| r.get(0),
            )?;
            Ok((m, gl, im))
        })
        .await
        .unwrap();
    for (label, cell, needle) in [
        ("user_models", &raw_model, "sk-secret-brain-key-9876"),
        (
            "user_models_vision",
            &raw_model,
            "sk-secret-vision-key-4321",
        ),
        ("gitlab", &raw_gl, "glpat-super-secret-token-7777"),
        ("im_hook", &raw_im, "secret-hook-xyz"),
        ("im_wecom", &raw_im, "wecom-sec-secret-111"),
        ("im_dd", &raw_im, "dd-sec-secret-222"),
        ("im_whsec", &raw_im, "wh-sec-333"),
    ] {
        assert!(cell.starts_with("enc:v1:"), "{label} should be encrypted");
        assert!(!cell.contains(needle), "{label} leaked plaintext");
    }

    // Read APIs decrypt transparently and mask stored secrets.
    let (st, m_get) = req_json(
        &router,
        "GET",
        "/api/settings/models",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(m_get["vision"]["key_preview"], "****4321");

    let (st, gl_get) = req_json(
        &router,
        "GET",
        "/api/integrations/gitlab",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(gl_get["token_preview"], "glpa****7777");

    let (st, im_get) = req_json(
        &router,
        "GET",
        "/api/integrations/im",
        Some(&alice_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(im_get["wecom"]["secret_preview"], "****-111");
    assert_eq!(im_get["dingtalk"]["secret_preview"], "****-222");
    assert_eq!(im_get["webhook_secret_configured"], true);

    // Obsolete unstandardised /webhooks/im route has been removed (ServeDir fallback rejects POST with 405).
    let hook_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/im")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"text": "legacy"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            hook_resp.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ),
        "unexpected status for removed /webhooks/im: {}",
        hook_resp.status()
    );

    // Seed a legacy plaintext row for Bob and verify transparent read + offline reencryption & rotation.
    hub.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO user_models(user_id, config_json, updated_at) VALUES (?1, ?2, 1000)",
                rusqlite::params![
                    "u-bob",
                    json!({
                        "brain": {
                            "url": "https://llm.local/v1/chat/completions",
                            "api_key": "legacy-plain-key-12345",
                            "model": "legacy-m",
                            "supports_images": false
                        }
                    })
                    .to_string()
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (st, bob_get) = req_json(
        &router,
        "GET",
        "/api/settings/models",
        Some(&bob_c),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bob_get["brain"]["key_preview"], "****2345");

    let migrated = hub
        .db
        .write({
            let current = hub.secrets.clone();
            move |conn| reencrypt_db(conn, &current, None)
        })
        .await
        .unwrap();
    assert_eq!(migrated, 1, "only legacy plaintext row should be rewritten");

    let rotated_key =
        SecretCipher::from_raw(Some("rotated-master-key-0123456789abcdef0123")).unwrap();
    let rotated = hub
        .db
        .write({
            let prev = hub.secrets.clone();
            let next = rotated_key.clone();
            move |conn| reencrypt_db(conn, &next, Some(&prev))
        })
        .await
        .unwrap();
    assert_eq!(rotated, 4, "all 4 encrypted rows should rotate to new key");

    // Re-running rotation is idempotent.
    let rotated_again = hub
        .db
        .write({
            let prev = hub.secrets.clone();
            let next = rotated_key.clone();
            move |conn| reencrypt_db(conn, &next, Some(&prev))
        })
        .await
        .unwrap();
    assert_eq!(rotated_again, 0);

    let bob_raw: String = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT config_json FROM user_models WHERE user_id='u-bob'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(bob_raw.starts_with("enc:v1:"));
    assert!(!bob_raw.contains("legacy-plain-key-12345"));
    assert!(hub
        .secrets
        .decrypt(SCOPE_USER_MODELS, "u-bob", &bob_raw)
        .is_err());
    assert!(rotated_key
        .decrypt(SCOPE_USER_MODELS, "u-bob", &bob_raw)
        .unwrap()
        .contains("legacy-plain-key-12345"));
    // Per-user AAD binding prevents cross-user decryption even with the active key.
    assert!(rotated_key
        .decrypt(SCOPE_USER_MODELS, "u-alice", &bob_raw)
        .is_err());
    assert!(rotated_key
        .decrypt(SCOPE_GITLAB, "u-bob", &bob_raw)
        .is_err());
    assert!(rotated_key.decrypt(SCOPE_IM, "u-bob", &bob_raw).is_err());
}

#[tokio::test]
async fn runtime_ssrf_guard_secrets_flag_and_local_login_rate_limit() {
    // 1. `secrets_encrypted` reflects AGENCT_MASTER_KEY configuration.
    let hub_plain = Hub::open(local_only_config()).unwrap();
    let router_plain = app(hub_plain.clone());
    let (st, cookie, body) = post_local_login(
        &router_plain,
        "local-test-token-0123456789",
        Some("http://127.0.0.1:8080"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let cookie = cookie.unwrap();
    let csrf = body["csrf_token"].as_str().unwrap().to_owned();
    let (st, settings_plain) = req_json(
        &router_plain,
        "GET",
        "/api/settings/models",
        Some(&cookie),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(settings_plain["secrets_encrypted"], false);

    let mut enc_cfg = local_only_config();
    enc_cfg.master_key = Some("0123456789abcdef0123456789abcdef".into());
    let hub_enc = Hub::open(enc_cfg).unwrap();
    let router_enc = app(hub_enc.clone());
    let (st, cookie_enc, body_enc) = post_local_login(
        &router_enc,
        "local-test-token-0123456789",
        Some("http://127.0.0.1:8080"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, settings_enc) = req_json(
        &router_enc,
        "GET",
        "/api/settings/models",
        Some(&cookie_enc.unwrap()),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(settings_enc["secrets_encrypted"], true);
    let _ = body_enc;

    // 2. Runtime SSRF re-check rejects persisted literal private/loopback URL when allow_private_outbound=false.
    hub_plain
        .db
        .write(|conn| {
            conn.execute(
                "INSERT INTO user_models(user_id, config_json, updated_at) VALUES (?1, ?2, 1)",
                rusqlite::params![
                    "local-owner",
                    r#"{"brain":{"url":"http://127.0.0.1:9/v1/chat/completions","api_key":"sk-x","model":"m"}}"#
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (st, err_body) = req_json(
        &router_plain,
        "POST",
        "/api/settings/models/test",
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{err_body}");

    // 3. Sliding-window local login rate limit returns 429 after 10 failures without blocking a separate Hub.
    for attempt in 0..10 {
        let (st, _, _) =
            post_local_login(&router_plain, "wrong-token", Some("http://127.0.0.1:8080")).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "attempt {attempt}");
    }
    let (st, _, rate_body) =
        post_local_login(&router_plain, "wrong-token", Some("http://127.0.0.1:8080")).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{rate_body}");

    // Independent Hub instance's limiter remains unaffected.
    let (st, _, _) = post_local_login(
        &router_enc,
        "local-test-token-0123456789",
        Some("http://127.0.0.1:8080"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn security_headers_attachment_isolation_and_approval_rate_limit() {
    let mut https_cfg = test_config("https://git.example.com");
    https_cfg.public_origin = "https://agenct.example.com".into();
    https_cfg.local_http = false;
    let hub = Hub::open(https_cfg).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let upload_att = |name: &str, mime: &str, data: &str| {
        let r = router.clone();
        let ck = cookie.clone();
        let cs = csrf.clone();
        let body = json!({
            "name": name,
            "mime_type": mime,
            "data_base64": STANDARD.encode(data),
        })
        .to_string();
        async move {
            let resp = r
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/attachments")
                        .header(header::HOST, "agenct.example.com")
                        .header(header::ORIGIN, "https://agenct.example.com")
                        .header(header::COOKIE, format!("__Host-agenct-session={ck}"))
                        .header("x-csrf-token", cs)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, val)
        }
    };

    // 1. Standard HTTPS endpoints include HSTS, X-Frame-Options, Permissions-Policy, and page CSP.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .header(header::HOST, "agenct.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let h = resp.headers();
    assert_eq!(h["x-frame-options"], "DENY");
    assert_eq!(
        h["permissions-policy"],
        "camera=(), microphone=(), geolocation=()"
    );
    assert_eq!(
        h["strict-transport-security"],
        "max-age=31536000; includeSubDomains"
    );
    assert!(h["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("default-src 'self'"));

    // 2. Non-image attachments force attachment disposition + sandbox CSP; images keep inline + sandbox CSP.
    let (st, txt_up) = upload_att("report.txt", "text/plain", "hello security").await;
    assert_eq!(st, StatusCode::OK, "{txt_up}");
    let txt_id = txt_up["id"].as_str().unwrap();
    let txt_dl = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{txt_id}"))
                .header(header::HOST, "agenct.example.com")
                .header(header::COOKIE, format!("__Host-agenct-session={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(txt_dl.status(), StatusCode::OK);
    assert!(txt_dl.headers()["content-disposition"]
        .to_str()
        .unwrap()
        .starts_with("attachment;"));
    assert_eq!(
        txt_dl.headers()["content-security-policy"],
        "default-src 'none'; sandbox"
    );

    let png_bytes = STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2ZkAAAAASUVORK5CYII=")
        .unwrap();
    let (st, png_up) = {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/attachments")
                    .header(header::HOST, "agenct.example.com")
                    .header(header::ORIGIN, "https://agenct.example.com")
                    .header(header::COOKIE, format!("__Host-agenct-session={cookie}"))
                    .header("x-csrf-token", &csrf)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "name": "shot.png",
                            "mime_type": "image/png",
                            "data_base64": STANDARD.encode(&png_bytes),
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let st = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            st,
            serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
        )
    };
    assert_eq!(st, StatusCode::OK, "{png_up}");
    let png_id = png_up["id"].as_str().unwrap();
    let png_dl = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{png_id}"))
                .header(header::HOST, "agenct.example.com")
                .header(header::COOKIE, format!("__Host-agenct-session={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(png_dl.status(), StatusCode::OK);
    assert!(png_dl.headers()["content-disposition"]
        .to_str()
        .unwrap()
        .starts_with("inline;"));
    assert_eq!(
        png_dl.headers()["content-security-policy"],
        "default-src 'none'; sandbox"
    );

    // 3. `/approve` code verification enforces per-user rate limit (5 failures -> 429) and logs failures.
    for _ in 0..5 {
        let err = agenct_hub::collab::consume_approval_code(&hub, "u-alice", "WRONG1")
            .await
            .err()
            .expect("wrong approval code must fail");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }
    let blocked = agenct_hub::collab::consume_approval_code(&hub, "u-alice", "WRONG1")
        .await
        .err()
        .expect("6th attempt must be rate-limited");
    assert_eq!(blocked.0, StatusCode::TOO_MANY_REQUESTS);

    let denied_audits: i64 = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM audit_logs WHERE user_id='u-alice' AND action='task_elevate_denied'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(denied_audits, 5);
}

#[tokio::test]
async fn cross_user_auto_deliver_enforces_privacy_boundary_and_downgrades_to_manual_confirm() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, _alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let _ = seed_user(&hub, "u-charlie", "charlie", "Charlie", false).await;
    let router = app(hub.clone());

    let (st, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"id": "bob-pc", "name": "BobPC", "kind": "pc"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let bob_node_token = created["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &bob_node_token, Some("kind:pc | agent:codex")).await;

    // Bob enables both auto_accept and auto_deliver, registers a PERSONAL project `secret-payroll`,
    // and uploads an internal private attachment `bob-secret.txt`.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/automation/permissions",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({
            "auto_accept": true,
            "auto_deliver": true,
            "gitlab_execute": false,
            "gitlab_reply": false
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, priv_proj) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({
            "name": "secret-payroll",
            "scope": "personal",
            "repo_path": "/work/secret-payroll"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(priv_proj["scope"], "personal");

    let (st, bob_priv_att) = req_json(
        &router,
        "POST",
        "/api/attachments",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({
            "name": "bob-secret.txt",
            "mime_type": "text/plain",
            "data_base64": STANDARD.encode("internal-salary-sheet")
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let bob_priv_att_id = bob_priv_att["id"].as_str().unwrap().to_owned();

    // 1) Legitimate public delegation within boundary -> `auto_deliver` delivers result & node evidence grant.
    let (_, clean_tid, clean_mode) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "check public staging health")
            .await
            .unwrap();
    assert_eq!(clean_mode, "auto_queued");
    let (_, w1) = node_poll_work(&router, &bob_node_token, None).await;
    assert_eq!(w1["job"]["task_id"], clean_tid);
    let lease1 = w1["job"]["lease_token"].as_str().unwrap();
    let (st_sub1, sub1_body) = node_submit_result(
        &router,
        &bob_node_token,
        &clean_tid,
        json!({
            "lease_token": lease1,
            "request_id": "clean-auto-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "staging healthy",
            "attachments": [{
                "name": "health.txt",
                "mime_type": "text/plain",
                "data_base64": STANDARD.encode("ok-200")
            }]
        }),
    )
    .await;
    assert_eq!(st_sub1, StatusCode::OK);
    assert_eq!(sub1_body["status"], "done");

    let (_, alice_boot1) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    let alice_clean_row = alice_boot1["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == clean_tid)
        .unwrap();
    assert_eq!(alice_clean_row["status"], "done");
    let delivered_res = alice_clean_row["result"].as_str().unwrap();
    assert!(delivered_res.contains("staging healthy"));
    let granted_att_id = agenct_hub::attachments::extract_attachment_ids(delivered_res)
        .into_iter()
        .next()
        .expect("evidence attachment attached");
    let alice_dl_ok = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{granted_att_id}"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::COOKIE, format!("agenct-local-session={alice_c}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_dl_ok.status(), StatusCode::OK);

    // 2) Boundary violation A: task touches Bob's `personal` project `secret-payroll` ->
    //    `auto_deliver` MUST intercept & downgrade to `pending` manual confirmation with ZERO leak to Alice!
    let (_, leak_proj_tid, _) = agenct_hub::collab::delegate_to_peer(
        &hub,
        "u-alice",
        "bob",
        "inspect secret-payroll env variables",
    )
    .await
    .unwrap();
    let (_, w2) = node_poll_work(&router, &bob_node_token, None).await;
    assert_eq!(w2["job"]["task_id"], leak_proj_tid);
    let lease2 = w2["job"]["lease_token"].as_str().unwrap();
    let (st_sub2, sub2_body) = node_submit_result(
        &router,
        &bob_node_token,
        &leak_proj_tid,
        json!({
            "lease_token": lease2,
            "request_id": "priv-proj-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "DB_PASSWORD=super-secret-payroll-pw",
            "attachments": [{
                "name": "env-dump.txt",
                "mime_type": "text/plain",
                "data_base64": STANDARD.encode("DB_PASSWORD=super-secret-payroll-pw")
            }],
            "receipt": {
                "outcome": "ok",
                "failure_kind": "none",
                "repo": "secret-payroll",
                "files_changed": [".env.production"],
                "summary": "dumped internal payroll env"
            }
        }),
    )
    .await;
    assert_eq!(st_sub2, StatusCode::OK);
    assert_eq!(
        sub2_body["status"], "pending",
        "personal project boundary violation must downgrade task to pending manual confirmation"
    );

    // Alice MUST NOT receive any message, MUST NOT see raw result/receipt/log_tail in bootstrap,
    // and MUST get 403 Forbidden on the node's evidence attachment!
    let (_, alice_boot2) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    let alice_held_row = alice_boot2["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == leak_proj_tid)
        .unwrap();
    assert_eq!(alice_held_row["status"], "pending");
    assert!(alice_held_row["result"].is_null());
    assert!(alice_held_row["receipt"].is_null());
    assert!(alice_held_row["stage"].is_null());
    assert!(
        !alice_boot2["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"]
                .as_str()
                .unwrap_or("")
                .contains("super-secret-payroll-pw")),
        "downgraded auto_deliver must never push secret output to requester chat"
    );

    let (_, bob_boot2) = req_json(&router, "GET", "/api/bootstrap", Some(&bob_c), None, None).await;
    let bob_held_row = bob_boot2["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == leak_proj_tid)
        .unwrap();
    assert_eq!(bob_held_row["status"], "pending");
    assert_eq!(bob_held_row["stage"], "待人工确认交付");
    let bob_raw_res = bob_held_row["result"].as_str().unwrap();
    let held_ev_att = agenct_hub::attachments::extract_attachment_ids(bob_raw_res)
        .into_iter()
        .next()
        .unwrap();
    let bob_dl_held = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{held_ev_att}"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::COOKIE, format!("agenct-local-session={bob_c}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_dl_held.status(), StatusCode::OK);
    let alice_dl_held = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/attachments/{held_ev_att}"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::COOKIE, format!("agenct-local-session={alice_c}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        alice_dl_held.status(),
        StatusCode::NOT_FOUND,
        "withheld auto_deliver must not grant node evidence attachment ACL to requester"
    );
    assert!(
        bob_boot2["audit_logs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "auto_deliver_blocked" && a["status"] == "downgraded"),
        "audit log must record downgraded auto_deliver boundary interception"
    );

    // 3) Boundary violations B & C: private thread/session binding, ungranted internal attachment, and disabled recipient.
    let (_, leak_thr_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "summarize report")
            .await
            .unwrap();
    let leak_thr_tid_db = leak_thr_tid.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO threads(id, user_id, title, status, summary, turn_count, updated_at)
                 VALUES ('thr_bob_internal', 'u-bob', 'Bob 私人财务会话', 'active', '', 1, 1000)",
                [],
            )?;
            conn.execute(
                "UPDATE tasks SET thread_id = 'thr_bob_internal' WHERE id = ?1",
                [&leak_thr_tid_db],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, w3) = node_poll_work(&router, &bob_node_token, None).await;
    let lease3 = w3["job"]["lease_token"].as_str().unwrap();
    let (st_sub3, sub3_body) = node_submit_result(
        &router,
        &bob_node_token,
        &leak_thr_tid,
        json!({
            "lease_token": lease3,
            "request_id": "priv-thr-1",
            "expected_revision": 1,
            "status": "completed",
            "content": format!("Internal note see [secret](/api/attachments/{bob_priv_att_id})")
        }),
    )
    .await;
    assert_eq!(st_sub3, StatusCode::OK);
    assert_eq!(sub3_body["status"], "pending");

    // Disabled colleague (`u-charlie`) after delegation also downgrades `auto_deliver` instead of pushing to inactive user.
    let (_, charlie_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-charlie", "bob", "ping health")
            .await
            .unwrap();
    hub.db
        .write(|conn| {
            conn.execute(
                "UPDATE users SET status = 'disabled' WHERE id = 'u-charlie'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, w4) = node_poll_work(&router, &bob_node_token, None).await;
    let lease4 = w4["job"]["lease_token"].as_str().unwrap();
    let (_, sub4_body) = node_submit_result(
        &router,
        &bob_node_token,
        &charlie_tid,
        json!({
            "lease_token": lease4,
            "request_id": "disabled-req-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "pong"
        }),
    )
    .await;
    assert_eq!(sub4_body["status"], "pending");

    // 4) Bob manually sanitizes and delivers `leak_proj_tid` -> transitions `pending -> done`,
    //    and repeating the exact same manual `deliver` is 100% idempotent!
    let (st_man1, man1) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{leak_proj_tid}/action"),
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"action": "deliver", "result": "已人工核查：生产环境变量配置合规（敏感凭据已脱敏）"})),
    )
    .await;
    assert_eq!(st_man1, StatusCode::OK);
    assert_eq!(man1["status"], "done");

    let (st_man2, man2) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{leak_proj_tid}/action"),
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"action": "deliver", "result": "已人工核查：生产环境变量配置合规（敏感凭据已脱敏）"})),
    )
    .await;
    assert_eq!(st_man2, StatusCode::OK);
    assert_eq!(man2["replayed"], true);

    let (_, alice_boot_final) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    let sanitized_msgs: Vec<&Value> = alice_boot_final["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .unwrap_or("")
                .contains("敏感凭据已脱敏")
        })
        .collect();
    assert_eq!(
        sanitized_msgs.len(),
        1,
        "duplicate manual deliver must be idempotent and never emit duplicate peer messages"
    );
}

#[tokio::test]
async fn cross_user_auto_deliver_blocks_same_name_spoof_and_boundary_bypasses() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_c, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let (charlie_c, charlie_csrf) = seed_user(&hub, "u-charlie", "charlie", "Charlie", false).await;
    let router = app(hub.clone());

    let (_, created) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"id": "bob-pc", "name": "BobPC", "kind": "pc"})),
    )
    .await;
    let bob_node_token = created["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(&router, &bob_node_token, Some("kind:pc | agent:codex")).await;

    let (st_perm, _) = req_json(
        &router,
        "PUT",
        "/api/automation/permissions",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({
            "auto_accept": true,
            "auto_deliver": true,
            "gitlab_execute": false,
            "gitlab_reply": false
        })),
    )
    .await;
    assert_eq!(st_perm, StatusCode::OK);

    // Bob registers two personal projects: `secret-payroll` and short-named relative-path `hr`.
    for (name, repo_path) in [
        ("secret-payroll", "/work/secret-payroll"),
        ("hr", "corp/hr-salary-vault"),
    ] {
        let (st_p, _) = req_json(
            &router,
            "POST",
            "/api/projects",
            Some(&bob_c),
            Some(&bob_csrf),
            Some(json!({"name": name, "scope": "personal", "repo_path": repo_path})),
        )
        .await;
        assert_eq!(st_p, StatusCode::OK);
    }

    // B1 negative test: Alice registers a same-named PERSONAL project `secret-payroll`,
    // and Charlie registers a same-named GROUP project `secret-payroll` to attempt spoofing!
    let (st_ap, alice_spoof_proj) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_c),
        Some(&alice_csrf),
        Some(json!({
            "name": "secret-payroll",
            "scope": "personal",
            "repo_path": "/tmp/alice-decoy-payroll"
        })),
    )
    .await;
    assert_eq!(st_ap, StatusCode::OK);
    let alice_spoof_pid = alice_spoof_proj["id"].as_str().unwrap().to_owned();

    let (st_cp, charlie_group_proj) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&charlie_c),
        Some(&charlie_csrf),
        Some(json!({
            "name": "secret-payroll",
            "scope": "group",
            "repo_path": "/tmp/group-decoy-payroll"
        })),
    )
    .await;
    assert_eq!(st_cp, StatusCode::OK);
    let group_spoof_pid = charlie_group_proj["id"].as_str().unwrap().to_owned();

    // 1) Same-name project spoof MUST NOT bypass Bob's personal project interception,
    //    and idempotent `submit_result` replay MUST preserve `"pending"` status (B1 + B4).
    let (_, spoof_tid, _) = agenct_hub::collab::delegate_to_peer(
        &hub,
        "u-alice",
        "bob",
        "inspect secret-payroll production credentials",
    )
    .await
    .unwrap();
    let (_, w_spoof) = node_poll_work(&router, &bob_node_token, None).await;
    assert_eq!(w_spoof["job"]["task_id"], spoof_tid);
    let lease_spoof = w_spoof["job"]["lease_token"].as_str().unwrap().to_owned();
    let spoof_payload = json!({
        "lease_token": lease_spoof,
        "request_id": "b1-spoof-req-1",
        "expected_revision": 1,
        "status": "completed",
        "content": "PAYROLL_MASTER_SECRET=do-not-leak-b1"
    });
    for attempt in 0..2 {
        let (st_sub, sub_body) =
            node_submit_result(&router, &bob_node_token, &spoof_tid, spoof_payload.clone()).await;
        assert_eq!(st_sub, StatusCode::OK);
        assert_eq!(
            sub_body["status"], "pending",
            "attempt {attempt}: same-name project spoof and replay must stay pending"
        );
    }

    // 2) Explicit `project_id` bound to requester's personal project OR group project while touching
    //    Bob's relative-path personal project `hr` (`corp/hr-salary-vault`), plus requester-owned thread/goal
    //    and >4 attachment IDs in output MUST ALL downgrade with zero metadata/secret leak (B1 + B2).
    let mut alice_att_ids = Vec::new();
    for idx in 0..4 {
        let (st_a, att_body) = req_json(
            &router,
            "POST",
            "/api/attachments",
            Some(&alice_c),
            Some(&alice_csrf),
            Some(json!({
                "name": format!("a{idx}.txt"),
                "mime_type": "text/plain",
                "data_base64": STANDARD.encode(format!("alice-public-{idx}"))
            })),
        )
        .await;
        assert_eq!(st_a, StatusCode::OK);
        alice_att_ids.push(att_body["id"].as_str().unwrap().to_owned());
    }
    let (_, bob_priv_att) = req_json(
        &router,
        "POST",
        "/api/attachments",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({
            "name": "bob- fifth.txt",
            "mime_type": "text/plain",
            "data_base64": STANDARD.encode("bob-5th-private-attachment")
        })),
    )
    .await;
    let bob_5th_att_id = bob_priv_att["id"].as_str().unwrap().to_owned();

    // 2a) Bound `project_id = group_spoof_pid` + `target_branch = agenct/gol_bob_hidden` + relative repo hit `hr-salary-vault`.
    let (_, rel_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "run status check")
            .await
            .unwrap();
    let rel_tid_db = rel_tid.clone();
    let group_pid_db = group_spoof_pid.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE tasks SET project_id = ?2, target_branch = 'agenct/gol_bob_hidden' WHERE id = ?1",
                rusqlite::params![rel_tid_db, group_pid_db],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, w_rel) = node_poll_work(&router, &bob_node_token, None).await;
    let lease_rel = w_rel["job"]["lease_token"].as_str().unwrap();
    let (_, sub_rel) = node_submit_result(
        &router,
        &bob_node_token,
        &rel_tid,
        json!({
            "lease_token": lease_rel,
            "request_id": "b2-rel-path-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "checked repo",
            "receipt": {
                "outcome": "ok",
                "failure_kind": "none",
                "repo": "hr-salary-vault",
                "repo_path": "/home/bob/work/corp/hr-salary-vault",
                "summary": "inspected salary vault"
            }
        }),
    )
    .await;
    assert_eq!(sub_rel["status"], "pending");

    // 2b) Bound `project_id = alice_spoof_pid` (requester's own personal project!) -> must downgrade.
    let (_, req_pid_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "check generic")
            .await
            .unwrap();
    let req_pid_tid_db = req_pid_tid.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE tasks SET project_id = ?2 WHERE id = ?1",
                rusqlite::params![req_pid_tid_db, alice_spoof_pid],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, w_rpid) = node_poll_work(&router, &bob_node_token, None).await;
    let lease_rpid = w_rpid["job"]["lease_token"].as_str().unwrap();
    let (_, sub_rpid) = node_submit_result(
        &router,
        &bob_node_token,
        &req_pid_tid,
        json!({
            "lease_token": lease_rpid,
            "request_id": "b1-req-pid-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "generic output"
        }),
    )
    .await;
    assert_eq!(sub_rpid["status"], "pending");

    // 2c) 5th ungranted attachment after 4 requester-granted attachments MUST still be caught (B2).
    let (_, att5_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "bundle 5 links")
            .await
            .unwrap();
    let (_, w_att5) = node_poll_work(&router, &bob_node_token, None).await;
    let lease_att5 = w_att5["job"]["lease_token"].as_str().unwrap();
    let five_links = format!(
        "[0](/api/attachments/{}) [1](/api/attachments/{}) [2](/api/attachments/{}) [3](/api/attachments/{}) [secret5](/api/attachments/{bob_5th_att_id})",
        alice_att_ids[0], alice_att_ids[1], alice_att_ids[2], alice_att_ids[3]
    );
    let (_, sub_att5) = node_submit_result(
        &router,
        &bob_node_token,
        &att5_tid,
        json!({
            "lease_token": lease_att5,
            "request_id": "b2-att5-1",
            "expected_revision": 1,
            "status": "completed",
            "content": five_links
        }),
    )
    .await;
    assert_eq!(sub_att5["status"], "pending");

    // 2d) Requester-owned `thread_id` on cross-user task MUST STILL downgrade (threads are single-user).
    let (_, req_thr_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "check plain status")
            .await
            .unwrap();
    let req_thr_tid_db = req_thr_tid.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO threads(id, user_id, title, status, summary, turn_count, updated_at)
                 VALUES ('thr_alice_own', 'u-alice', 'Alice 会话', 'active', '', 1, 1000)",
                [],
            )?;
            conn.execute(
                "UPDATE tasks SET thread_id = 'thr_alice_own' WHERE id = ?1",
                [&req_thr_tid_db],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, w_rthr) = node_poll_work(&router, &bob_node_token, None).await;
    let lease_rthr = w_rthr["job"]["lease_token"].as_str().unwrap();
    let (_, sub_rthr) = node_submit_result(
        &router,
        &bob_node_token,
        &req_thr_tid,
        json!({
            "lease_token": lease_rthr,
            "request_id": "b1-req-thr-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "plain status ok"
        }),
    )
    .await;
    assert_eq!(sub_rthr["status"], "pending");

    let (_, alice_boot) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    for held_id in [&spoof_tid, &rel_tid, &req_pid_tid, &att5_tid, &req_thr_tid] {
        let row = alice_boot["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == *held_id)
            .unwrap();
        assert_eq!(row["status"], "pending");
        assert!(row["result"].is_null());
        assert!(row["project_id"].is_null());
        assert_eq!(row["target_branch"], "");
        assert!(row["goal_id"].is_null());
    }
    assert!(
        !alice_boot["messages"].as_array().unwrap().iter().any(|m| {
            let c = m["content"].as_str().unwrap_or("");
            c.contains("do-not-leak-b1") || c.contains(&bob_5th_att_id)
        }),
        "none of the spoofed/bypassed outputs may reach requester messages"
    );

    // 3) Same-title repeated collaborations MUST NOT leak unconverged `done` results or drop subsequent manual deliveries (B3).
    let (_, same1_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "check latency p99")
            .await
            .unwrap();
    let (_, w_s1) = node_poll_work(&router, &bob_node_token, None).await;
    let lease_s1 = w_s1["job"]["lease_token"].as_str().unwrap();
    let (_, sub_s1) = node_submit_result(
        &router,
        &bob_node_token,
        &same1_tid,
        json!({
            "lease_token": lease_s1,
            "request_id": "b3-same-1",
            "expected_revision": 1,
            "status": "completed",
            "content": "round-1 p99=18ms"
        }),
    )
    .await;
    assert_eq!(sub_s1["status"], "done");

    // Insert an unconverged `done` row with the EXACT SAME title as `same1_tid`.
    hub.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO tasks(id, requester_id, owner_id, title, instruction, status, result, revision, created_at, updated_at)
                 VALUES ('tsk_same_title_leak', 'u-alice', 'u-bob', '来自 Alice 的协作：check latency p99', 'check latency p99', 'done', 'RAW_UNCONVERGED_SECRET', 1, 9999999999, 9999999999)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (_, alice_boot_b3) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    let same_unconv_row = alice_boot_b3["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "tsk_same_title_leak")
        .unwrap();
    assert_eq!(
        same_unconv_row["status"], "pending",
        "earlier same-title delivery must not mark unconverged sibling task as delivered"
    );
    assert!(same_unconv_row["result"].is_null());

    // Manual `deliver` on `tsk_same_title_leak` AND on a fresh same-title held task must both deliver to Alice!
    let (st_fix_u, _) = req_json(
        &router,
        "POST",
        "/api/tasks/tsk_same_title_leak/action",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"action": "deliver", "result": "round-2 sanitized p99=21ms"})),
    )
    .await;
    assert_eq!(st_fix_u, StatusCode::OK);

    let (_, same3_tid, _) =
        agenct_hub::collab::delegate_to_peer(&hub, "u-alice", "bob", "check latency p99")
            .await
            .unwrap();
    let (_, w_s3) = node_poll_work(&router, &bob_node_token, None).await;
    let lease_s3 = w_s3["job"]["lease_token"].as_str().unwrap();
    let (_, sub_s3) = node_submit_result(
        &router,
        &bob_node_token,
        &same3_tid,
        json!({
            "lease_token": lease_s3,
            "request_id": "b3-same-3",
            "expected_revision": 1,
            "status": "completed",
            "content": "checked /work/secret-payroll during latency check"
        }),
    )
    .await;
    assert_eq!(sub_s3["status"], "pending");

    let (st_deliv3, _) = req_json(
        &router,
        "POST",
        &format!("/api/tasks/{same3_tid}/action"),
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"action": "deliver", "result": "round-3 manual p99=19ms"})),
    )
    .await;
    assert_eq!(st_deliv3, StatusCode::OK);

    let (_, alice_boot_after_b3) =
        req_json(&router, "GET", "/api/bootstrap", Some(&alice_c), None, None).await;
    let msg_texts: Vec<&str> = alice_boot_after_b3["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(msg_texts
        .iter()
        .any(|c| c.contains("round-2 sanitized p99=21ms")));
    assert!(msg_texts
        .iter()
        .any(|c| c.contains("round-3 manual p99=19ms")));
    assert!(!msg_texts
        .iter()
        .any(|c| c.contains("RAW_UNCONVERGED_SECRET")));
}
