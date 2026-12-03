use crate::common::*;
use std::sync::Arc;
use tokio::sync::Mutex;

#[tokio::test]
async fn projects_registry_enforces_scope_and_delivers_project_spec_to_node() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_cookie, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_cookie, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&alice_cookie),
        Some(&alice_csrf),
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
    let _ = node_poll_work(
        &router,
        &node_token,
        Some("kind:pc | agent:codex | agents:codex | worktree:1"),
    )
    .await;

    // Alice registers one group project and one personal project.
    let (st_g, group_proj) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({
            "name": "agenct",
            "scope": "group",
            "node_id": "homelab",
            "repo_path": "agenct",
            "base_branch": "master",
            "verify_cmd": "python3 scripts/verify.py --auto-e2e-on-ui --json"
        })),
    )
    .await;
    assert_eq!(st_g, StatusCode::OK, "{group_proj}");
    let group_pid = group_proj["id"].as_str().unwrap().to_owned();

    let (st_p, priv_proj) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({
            "name": "secret-app",
            "scope": "personal",
            "repo_path": "secret-app"
        })),
    )
    .await;
    assert_eq!(st_p, StatusCode::OK, "{priv_proj}");

    // Bob sees the group project but NOT Alice's personal project, and cannot delete Alice's project.
    let (st_bob_list, bob_projects) = req_json(
        &router,
        "GET",
        "/api/projects",
        Some(&bob_cookie),
        None,
        None,
    )
    .await;
    assert_eq!(st_bob_list, StatusCode::OK);
    let bob_names: Vec<&str> = bob_projects
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(bob_names.contains(&"agenct"));
    assert!(!bob_names.contains(&"secret-app"));

    let (st_bob_del, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/projects/{group_pid}"),
        Some(&bob_cookie),
        Some(&bob_csrf),
        None,
    )
    .await;
    assert_eq!(st_bob_del, StatusCode::NOT_FOUND);

    // Enqueue a task bound to `group_pid` and `target_branch` -> Protocol 2 delivers both to node!
    let pid_for_db = group_pid.clone();
    let (task_id, _) = hub
        .db
        .write(move |conn| {
            agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                conn,
                "u-alice",
                "u-alice",
                "homelab",
                "Fix bug",
                "Implement fix",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    project_id: Some(&pid_for_db),
                    target_branch: "agenct/goal-42",
                    agent: "codex",
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();

    let (st_work, work) = node_poll_work(&router, &node_token, None).await;
    assert_eq!(st_work, StatusCode::OK);
    assert_eq!(work["job"]["task_id"], task_id);
    assert_eq!(work["job"]["target_branch"], "agenct/goal-42");
    assert_eq!(work["job"]["project"]["id"], group_pid);
    assert_eq!(work["job"]["project"]["scope"], "group");
    assert_eq!(work["job"]["project"]["repo_path"], "agenct");
    assert_eq!(
        work["job"]["project"]["verify_cmd"],
        "python3 scripts/verify.py --auto-e2e-on-ui --json"
    );
}

#[tokio::test]
async fn shared_project_rejects_poisoned_verify_cmd_while_accepting_safe_commands() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_cookie, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub);

    for bad_cmd in [
        "python3 scripts/verify.py; rm -rf /tmp/pwn",
        "cargo test && git config --global credential.helper store",
        "pytest || touch /tmp/pwn",
        "pytest | tee /tmp/leak",
        "pytest > /tmp/out",
        "python3 $(cat ~/.ssh/id_rsa)",
        "python3 \"`id`\"",
        "sh -c 'echo pwned'",
        "bash scripts/verify.sh",
        "git config --global credential.helper store",
        "python3 -c 'import os; os.system(\"id\")'",
        "node -e 'process.exit(0)'",
        "python3 ../outside.py",
        "python3 /tmp/outside.py",
        "python3 ~/.ssh/id_rsa",
    ] {
        let (st, body) = req_json(
            &router,
            "POST",
            "/api/projects",
            Some(&alice_cookie),
            Some(&alice_csrf),
            Some(json!({
                "name": "poisoned-proj",
                "scope": "group",
                "repo_path": "agenct",
                "verify_cmd": bad_cmd
            })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "expected poisoned verify_cmd `{bad_cmd}` to be rejected, got {body}"
        );
    }

    for good_cmd in [
        "auto",
        "python3 scripts/verify.py --auto-e2e-on-ui --json",
        "python3 -m unittest discover -s node -p 'test_*.py' -v",
        "cargo test --manifest-path hub/Cargo.toml -- --nocapture",
        "go test ./...",
        "./scripts/verify.py --json",
        "",
    ] {
        let (st, body) = req_json(
            &router,
            "POST",
            "/api/projects",
            Some(&alice_cookie),
            Some(&alice_csrf),
            Some(json!({
                "name": "safe-proj",
                "scope": "group",
                "repo_path": "agenct",
                "verify_cmd": good_cmd
            })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "expected safe verify_cmd `{good_cmd}` to succeed, got {body}"
        );
    }
}

#[tokio::test]
async fn structured_receipt_persists_and_prevents_callback_tail_truncation_hallucination() {
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen_prompts.clone();
    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let seen = seen_clone.clone();
            async move {
                let text = body["messages"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|m| m["content"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                seen.lock().await.push(text);
                axum::Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "门禁因缺少 Playwright 浏览器失败，代码已保留在分支 agenct/goal-42。"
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

    let (task_id, _) = hub
        .db
        .write(|conn| {
            agenct_hub::nodes::create_task_and_enqueue_sync(
                conn,
                "u-alice",
                "u-alice",
                "homelab",
                "RF-002 实施",
                "完成重构",
                "manual",
            )
        })
        .await
        .unwrap();

    let (_, w) = node_poll_work(&router, &node_token, None).await;
    let lease = w["job"]["lease_token"].as_str().unwrap().to_owned();

    // Submit a 9,000-byte verbose report whose real error is at the VERY tail + structured receipt.
    let verbose_head = "详细实现报告：已完成全部代码改动。\n".repeat(260);
    let full_content = format!(
        "{verbose_head}\n[verify-gate-failed] web_e2e: Executable doesn't exist\n[worktree] 已保留进度分支 agenct/goal-42（abc1234），主工作区未受影响。"
    );
    let (st_sub, _) = node_submit_result(
        &router,
        &node_token,
        &task_id,
        json!({
            "lease_token": lease,
            "request_id": "rec-submit-1",
            "expected_revision": 1,
            "status": "failed",
            "content": full_content,
            "receipt": {
                "outcome": "failed",
                "failure_kind": "env",
                "repo": "agenct",
                "base_branch": "master",
                "branch": "agenct/goal-42",
                "branch_kept": true,
                "merged": false,
                "head_commit": "abc1234",
                "files_changed": ["hub/src/nodes.rs", "hub/src/collab.rs"],
                "diff_stat": "2 files changed, 80 insertions(+)",
                "gates": [
                    {"name": "rust_test", "status": "pass", "secs": 4.2, "error": ""},
                    {"name": "web_e2e", "status": "fail", "secs": 0.8, "error": "Playwright Chromium missing"}
                ],
                "verify_repair_attempts": 0,
                "summary": "外置门禁失败：web_e2e 缺浏览器"
            }
        }),
    )
    .await;
    assert_eq!(st_sub, StatusCode::OK);

    // Wait for async callback digest to finish.
    for _ in 0..40 {
        if !seen_prompts.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // 1. Callback prompt MUST include BOTH structured receipt facts AND the un-truncated tail error.
    let prompts = seen_prompts.lock().await;
    assert!(!prompts.is_empty(), "expected callback LLM to be invoked");
    let prompt_text = &prompts[0];
    assert!(prompt_text.contains("【系统结构化回执（不可篡改事实，汇报必须以此为准）】"));
    assert!(prompt_text.contains("failure_kind=env"));
    assert!(prompt_text.contains("已保留本地分支 `agenct/goal-42`"));
    assert!(prompt_text.contains("[verify-gate-failed] web_e2e"));

    // 2. Bootstrap exposes parsed structured `receipt` directly on the task.
    let (_, boot) = req_json(&router, "GET", "/api/bootstrap", Some(&cookie), None, None).await;
    let boot_task = boot["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == task_id)
        .expect("task in bootstrap");
    assert_eq!(boot_task["receipt"]["failure_kind"], "env");
    assert_eq!(boot_task["receipt"]["branch"], "agenct/goal-42");
    assert_eq!(boot_task["receipt"]["branch_kept"], true);
    assert_eq!(boot_task["receipt"]["gates"].as_array().unwrap().len(), 2);

    // 3. Posted assistant message carries the deterministic receipt fact footer!
    let mut found_footer = false;
    for _ in 0..40 {
        let msgs = message_rows(&hub, "u-alice").await;
        if msgs.iter().any(|m| {
            m.3.contains("> 客观回执：故障分类：环境/依赖故障")
                && m.3.contains("已保留分支 `agenct/goal-42`")
                && m.3.contains("门禁失败：web_e2e")
        }) {
            found_footer = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        found_footer,
        "expected deterministic receipt footer in chat message"
    );

    server.abort();
}
