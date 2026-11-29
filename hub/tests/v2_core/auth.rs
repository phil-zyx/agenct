use crate::common::*;

#[tokio::test]
async fn gitlab_oauth_pkce_and_csrf_guard_work_end_to_end() {
    // Spin up a local mock GitLab OAuth server.
    let mock_gitlab = Router::new()
        .route(
            "/oauth/token",
            post(|| async { Json(json!({"access_token": "gl-access-xyz"})) }),
        )
        .route(
            "/api/v4/user",
            get(|| async {
                Json(json!({
                    "id": 42,
                    "username": "alice",
                    "name": "Alice Wang",
                    "state": "active"
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_gitlab).await.unwrap();
    });

    let hub = Hub::open(test_config(&format!("http://{addr}"))).unwrap();
    let router = app(hub);

    // 1. Start login -> redirect + login binding cookie.
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/login")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    let loc_url = reqwest::Url::parse(location).unwrap();
    let state = loc_url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let login_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    // 2. Callback exchanges code and issues session cookie.
    let cb_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/auth/callback?code=abc123&state={state}"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::COOKIE, login_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cb_resp.status(), StatusCode::SEE_OTHER);
    let session_cookie = cb_resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|s| s.starts_with("agenct-local-session="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("agenct-local-session=")
        .unwrap()
        .to_owned();

    // 3. Check /auth/session returns authenticated user + CSRF token.
    let (st, sess) = req_json(
        &router,
        "GET",
        "/auth/session",
        Some(&session_cookie),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sess["authenticated"], true);
    assert_eq!(sess["user"]["username"], "alice");
    assert_eq!(sess["user"]["is_admin"], true);
    let csrf = sess["csrf_token"].as_str().unwrap();

    // 4. Mutation without CSRF is rejected with 403.
    let (st, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&session_cookie),
        None,
        Some(json!({"message": "hi"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 5. Mutation with valid CSRF succeeds.
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&session_cookie),
        Some(csrf),
        Some(json!({"message": "hello", "request_id": "req-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(chat["reply"].as_str().unwrap().contains("hello"));

    // 6. Replaying same request_id returns cached reply without duplicating.
    let (st, replay) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&session_cookie),
        Some(csrf),
        Some(json!({"message": "hello", "request_id": "req-1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(replay["replayed"], true);
}

#[tokio::test]
async fn local_token_login_works_without_gitlab() {
    let hub = Hub::open(local_only_config()).unwrap();
    let router = app(hub.clone());

    // Login page advertises local login only; GitLab endpoints are disabled.
    let (st, sess) = req_json(&router, "GET", "/auth/session", None, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sess["login"], json!({"gitlab": false, "local": true}));
    let (st, _) = req_json(&router, "GET", "/auth/login", None, None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Cross-origin / missing Origin is rejected (login CSRF), wrong token is rejected.
    let (st, _, _) = post_local_login(&router, "local-test-token-0123456789", None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _, _) = post_local_login(
        &router,
        "local-test-token-0123456789",
        Some("https://evil.example"),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, cookie, _) = post_local_login(
        &router,
        "wrong-token-000000000000",
        Some("http://127.0.0.1:8080"),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(cookie.is_none());

    // Correct token -> session cookie for the local owner (admin), usable for the app.
    let (st, cookie, body) = post_local_login(
        &router,
        "local-test-token-0123456789",
        Some("http://127.0.0.1:8080"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let cookie = cookie.expect("session cookie");
    let csrf = body["csrf_token"].as_str().unwrap().to_owned();
    let (st, sess) = req_json(&router, "GET", "/auth/session", Some(&cookie), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sess["authenticated"], true);
    assert_eq!(sess["user"]["id"], "local-owner");
    assert_eq!(sess["user"]["is_admin"], true);
    let (st, chat) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"message": "hello"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat}");
}

#[tokio::test]
async fn local_login_is_off_by_default_when_gitlab_is_configured() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let router = app(hub);
    let (st, sess) = req_json(&router, "GET", "/auth/session", None, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sess["login"], json!({"gitlab": true, "local": false}));
    let (st, _, _) = post_local_login(
        &router,
        "anything-at-all-123456",
        Some("http://127.0.0.1:8080"),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[test]
fn generated_local_token_is_persisted_hashed_and_rotatable() {
    let dir = std::env::temp_dir().join(format!("agenct-local-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = local_only_config();
    cfg.local_login_token = None;
    cfg.data_dir = dir.clone();
    cfg.database_path = dir.join("agenct.sqlite3");
    let db = agenct_hub::db::Db::open(&cfg.database_path).unwrap();

    let (token, path) = db
        .write_blocking(|c| agenct_hub::auth::init_local_login(c, &cfg))
        .unwrap()
        .expect("first start generates a token");
    assert!(token.starts_with("agl_") && token.len() == 68);
    let saved = std::fs::read_to_string(path.unwrap()).unwrap();
    assert_eq!(saved.trim(), token);
    // Second start does not regenerate.
    assert!(db
        .write_blocking(|c| agenct_hub::auth::init_local_login(c, &cfg))
        .unwrap()
        .is_none());
    // Only the hash is stored.
    let stored: String = db
        .write_blocking(|c| Ok(c.query_row("SELECT token_hash FROM local_auth", [], |r| r.get(0))?))
        .unwrap();
    assert_ne!(stored, token);
    assert_eq!(stored, agenct_hub::auth::sha256_hex(&token));
    // Rotation replaces it.
    let (rotated, _) = db
        .write_blocking(|c| agenct_hub::auth::rotate_local_token(c, &cfg))
        .unwrap();
    assert_ne!(rotated, token);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn auth_user_extractor_enforces_active_and_reuses_guard() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let router = app(hub.clone());

    let (st, _) = req_json(&router, "GET", "/api/bootstrap", None, None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (bob_c, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;

    let (st, _) = req_json(&router, "GET", "/api/bootstrap", Some(&bob_c), None, None).await;
    assert_eq!(st, StatusCode::OK);

    // Invalid CSRF fails at guard with 403 before entering the handler.
    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&bob_c),
        Some("wrong-csrf"),
        Some(json!({"memory_md": "blocked"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"memory_md": "allowed"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Simulate an account disabled in DB while an existing session row remains:
    // both GET fallback and mutation guard-extension paths in AuthUser must reject with 401.
    hub.db
        .write(|conn| {
            conn.execute("UPDATE users SET status='disabled' WHERE id='u-bob'", [])?;
            Ok(())
        })
        .await
        .unwrap();

    let (st, body) = req_json(&router, "GET", "/api/bootstrap", Some(&bob_c), None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "account disabled");

    let (st, body) = req_json(
        &router,
        "PUT",
        "/api/brain",
        Some(&bob_c),
        Some(&bob_csrf),
        Some(json!({"memory_md": "disabled mutation"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "account disabled");
}
