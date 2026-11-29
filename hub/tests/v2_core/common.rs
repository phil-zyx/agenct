pub(crate) use agenct_hub::{
    app,
    config::{Config, GitLabOAuthConfig, LlmConfig},
    Hub,
};
pub(crate) use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    response::Response,
    routing::{get, post},
    Json, Router,
};
pub(crate) use base64::{engine::general_purpose::STANDARD, Engine};
pub(crate) use http_body_util::BodyExt;
pub(crate) use serde_json::{json, Value};
pub(crate) use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
pub(crate) use tower::ServiceExt;

pub(crate) fn test_config(gitlab_url: &str) -> Config {
    let mut allowed = HashSet::new();
    allowed.insert(gitlab_url.to_owned());
    Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        data_dir: PathBuf::from("/tmp/agenct-test"),
        database_path: PathBuf::from(":memory:"),
        public_origin: "http://127.0.0.1:8080".into(),
        local_http: true,
        gitlab: Some(GitLabOAuthConfig {
            base_url: gitlab_url.into(),
            client_id: "test-client".into(),
            client_secret: "test-secret".into(),
            callback_path: "/auth/callback".into(),
        }),
        local_login: false,
        local_login_token: None,
        session_ttl_seconds: 3600,
        llm: LlmConfig::Stub,
        llm_supports_images: false,
        vision_llm: None,
        gitlab_webhook_secret: Some("wh-secret-1234567890".into()),
        allowed_gitlab_origins: allowed,
        allow_generic_im_webhook: false,
        allow_private_outbound: false,
        admin_usernames: HashSet::from(["alice".into()]),
        master_key: None,
    }
}

pub(crate) async fn seed_user(
    hub: &Hub,
    id: &str,
    username: &str,
    display_name: &str,
    is_admin: bool,
) -> (String, String) {
    let uid = id.to_owned();
    let uname = username.to_owned();
    let dname = display_name.to_owned();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO users(id, username, display_name, is_admin, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', 1000)",
                rusqlite::params![uid, uname, dname, i64::from(is_admin)],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    hub.issue_session(id.to_owned(), 3600).await.unwrap()
}

pub(crate) async fn req_json_raw(
    router: &Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    csrf: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:8080");
    if method != "GET" {
        b = b.header(header::ORIGIN, "http://127.0.0.1:8080");
    }
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, format!("agenct-local-session={c}"));
    }
    if let Some(tok) = csrf {
        b = b.header("x-csrf-token", tok);
    }
    let req = if let Some(val) = body {
        b.header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(val.to_string()))
            .unwrap()
    } else {
        b.body(Body::empty()).unwrap()
    };
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

pub(crate) async fn req_json(
    router: &Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    csrf: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    if !(method == "POST" && uri == "/api/chat" && cookie.is_some() && csrf.is_some()) {
        return req_json_raw(router, method, uri, cookie, csrf, body).await;
    }
    let (_, pre_boot) = req_json_raw(router, "GET", "/api/bootstrap", cookie, None, None).await;
    let prev_task_ids: HashSet<String> = pre_boot["tasks"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let (st, accepted) = req_json_raw(router, method, uri, cookie, csrf, body).await;
    if st != StatusCode::ACCEPTED {
        return (st, accepted);
    }
    let msg_id = accepted["message_id"]
        .as_i64()
        .expect("202 /api/chat must return message_id");

    for _ in 0..400 {
        let (bst, boot) = req_json_raw(router, "GET", "/api/bootstrap", cookie, None, None).await;
        if bst != StatusCode::OK {
            return (bst, boot);
        }
        let msgs = boot["messages"].as_array().cloned().unwrap_or_default();
        if let Some(user_msg) = msgs.iter().find(|m| m["id"].as_i64() == Some(msg_id)) {
            let m_status = user_msg["status"].as_str().unwrap_or("");
            if m_status == "failed" {
                return (
                    StatusCode::BAD_GATEWAY,
                    json!({"error": "chat turn failed", "message_id": msg_id}),
                );
            }
            if m_status == "complete" {
                let reply = msgs
                    .iter()
                    .find(|m| {
                        m["role"].as_str() == Some("assistant")
                            && m["reply_to"].as_i64() == Some(msg_id)
                    })
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("")
                    .to_owned();
                let new_tasks: Vec<Value> = boot["tasks"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter(|t| {
                                t["id"]
                                    .as_str()
                                    .is_some_and(|id| !prev_task_ids.contains(id))
                            })
                            .map(|t| {
                                let mut obj = t.clone();
                                if let Some(map) = obj.as_object_mut() {
                                    if let Some(id) = map.get("id").cloned() {
                                        map.insert("task_id".into(), id);
                                    }
                                    let mode = if map.get("status").and_then(Value::as_str)
                                        == Some("pending")
                                    {
                                        "pending_manual"
                                    } else {
                                        "auto_queued"
                                    };
                                    map.insert("mode".into(), json!(mode));
                                }
                                obj
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                return (
                    StatusCode::OK,
                    json!({
                        "reply": reply,
                        "thread_id": user_msg["thread_id"],
                        "tasks": new_tasks,
                        "message_id": msg_id,
                    }),
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for async /api/chat message_id={msg_id} to settle");
}

pub(crate) async fn message_rows(
    hub: &Hub,
    user_id: &str,
) -> Vec<(i64, String, String, String, Option<i64>)> {
    let uid = user_id.to_owned();
    hub.db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, role, status, content, reply_to FROM messages WHERE user_id=?1 ORDER BY id",
            )?;
            let rows = stmt
                .query_map([&uid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap()
}

#[derive(Debug)]
pub(crate) struct CronRow {
    pub(crate) last_status: String,
    pub(crate) last_error: String,
    pub(crate) fail_count: i64,
    pub(crate) next_retry_at: Option<i64>,
}

pub(crate) async fn cron_row(hub: &Hub, id: &str) -> CronRow {
    let id = id.to_owned();
    hub.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT last_status, last_error, fail_count, next_retry_at FROM cron_jobs WHERE id=?1",
                [&id],
                |r| {
                    Ok(CronRow {
                        last_status: r.get(0)?,
                        last_error: r.get(1)?,
                        fail_count: r.get(2)?,
                        next_retry_at: r.get(3)?,
                    })
                },
            )?)
        })
        .await
        .unwrap()
}

pub(crate) async fn create_due_cron(
    router: &Router,
    hub: &Hub,
    cookie: &str,
    csrf: &str,
    instruction: &str,
    target: &str,
) -> String {
    let (st, cron) = req_json(
        router,
        "POST",
        "/api/automation/crons",
        Some(cookie),
        Some(csrf),
        Some(json!({"interval_minutes": 60, "instruction": instruction, "target": target})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let id = cron["id"].as_str().unwrap().to_owned();
    let id_db = id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE cron_jobs SET created_at = 0 WHERE id = ?1",
                [&id_db],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    id
}

pub(crate) async fn force_retry_now(hub: &Hub, id: &str) {
    let id = id.to_owned();
    hub.db
        .write(move |conn| {
            conn.execute(
                "UPDATE cron_jobs SET next_retry_at = 1 WHERE id = ?1 AND next_retry_at IS NOT NULL",
                [&id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

pub(crate) async fn upload_png(router: &Router, cookie: &str, csrf: &str) -> String {
    let png = STANDARD.encode(b"\x89PNG\r\n\x1a\nfake-screenshot");
    let (st, att) = req_json(
        router,
        "POST",
        "/api/attachments",
        Some(cookie),
        Some(csrf),
        Some(json!({"name": "shot.png", "mime_type": "image/png", "data_base64": png})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{att}");
    att["id"].as_str().unwrap().to_owned()
}

pub(crate) fn local_only_config() -> Config {
    let mut cfg = test_config("https://git.example.com");
    cfg.gitlab = None;
    cfg.local_login = true;
    cfg.local_login_token = Some("local-test-token-0123456789".into());
    cfg
}

pub(crate) async fn post_local_login(
    router: &Router,
    token: &str,
    origin: Option<&str>,
) -> (StatusCode, Option<String>, Value) {
    let mut b = Request::builder()
        .method("POST")
        .uri("/auth/local")
        .header(header::HOST, "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(o) = origin {
        b = b.header(header::ORIGIN, o);
    }
    let resp = router
        .clone()
        .oneshot(
            b.body(Body::from(json!({"token": token}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix("agenct-local-session="))
        .map(|c| c.split(';').next().unwrap_or("").to_owned())
        .filter(|c| !c.is_empty());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        cookie,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

pub(crate) async fn node_poll_work(
    router: &Router,
    node_token: &str,
    node_env: Option<&str>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .uri("/node/v1/work?wait=0")
        .header(header::HOST, "127.0.0.1:8080")
        .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
        .header("x-agenct-node-protocol", "2");
    if let Some(env) = node_env {
        b = b.header("x-agenct-node-env", env);
    }
    let resp = router
        .clone()
        .oneshot(b.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

pub(crate) async fn node_renew_lease(
    router: &Router,
    node_token: &str,
    task_id: &str,
    payload: Value,
) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/node/v1/tasks/{task_id}/lease"))
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header("x-agenct-node-protocol", "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

pub(crate) async fn node_submit_result(
    router: &Router,
    node_token: &str,
    task_id: &str,
    payload: Value,
) -> (StatusCode, Value) {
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
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
