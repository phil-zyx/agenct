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
        "python3 -Ic 'import os'",
        "python3 -cprint(1)",
        "python3 -ucprint(1)",
        "python3 -X utf8 -c 'print(1)'",
        "python3 -W ignore -m http.server",
        "python3 -W ignore.py -m http.server",
        "python3 --check-hash-based-pycs default -m http.server",
        "python3 -m pip install evil",
        "node -e 'process.exit(0)'",
        "node -p '1'",
        "busybox sh -c 'id'",
        "./scripts/verify.sh",
        "cargo run",
        "npm exec evil",
        "go test -exec /bin/sh ./...",
        "pytest *",
        "python3 \"\"",
        "pytest -o/tmp/outside",
        "cargo test -C../outside",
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
        "python3 -X utf8 -W ignore -m unittest discover -s node -p 'test_*.py' -v",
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
async fn shared_project_enforces_admin_privilege_source_boundary_and_exec_time_authority() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_cookie, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_cookie, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (_, node_body) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"id": "bob-node", "name": "BobNode", "kind": "pc", "default_agent": "codex", "allowed_agents": ["codex"]})),
    )
    .await;
    let bob_node_tok = node_body["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(
        &router,
        &bob_node_tok,
        Some("kind:pc | agent:codex | worktree:1"),
    )
    .await;

    // 1) Non-admin (Bob) CANNOT register a group project with verify_cmd, nor promote a personal gated project to group.
    let (st_bob_grp_gate, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({
            "name": "bob-shared",
            "scope": "group",
            "repo_path": "bob-shared",
            "verify_cmd": "pytest -q"
        })),
    )
    .await;
    assert_eq!(st_bob_grp_gate, StatusCode::FORBIDDEN);

    let (st_bob_priv, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({
            "name": "bob-promote",
            "scope": "personal",
            "repo_path": "bob-promote",
            "verify_cmd": "pytest -q"
        })),
    )
    .await;
    assert_eq!(st_bob_priv, StatusCode::OK);

    let (st_bob_promote, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({
            "name": "bob-promote",
            "scope": "group",
            "repo_path": "bob-promote"
        })),
    )
    .await;
    assert_eq!(st_bob_promote, StatusCode::FORBIDDEN);

    // 2) Admin (Alice) creates shared project `agenct` with gate; partial update preserves scope & verify_cmd;
    //    Bob CANNOT create a same-name group project (even with empty verify_cmd) to shadow Alice's gate!
    let (st_alice_grp, alice_grp) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({
            "name": "agenct",
            "scope": "group",
            "repo_path": "agenct",
            "base_branch": "master",
            "verify_cmd": "python3 scripts/verify.py --auto-e2e-on-ui --json"
        })),
    )
    .await;
    assert_eq!(st_alice_grp, StatusCode::OK);
    let grp_id = alice_grp["id"].as_str().unwrap().to_owned();

    let (st_partial, partial_proj) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({
            "name": "agenct",
            "repo_path": "agenct",
            "base_branch": "main"
        })),
    )
    .await;
    assert_eq!(st_partial, StatusCode::OK);
    assert_eq!(partial_proj["scope"], "group");
    assert_eq!(
        partial_proj["verify_cmd"],
        "python3 scripts/verify.py --auto-e2e-on-ui --json"
    );

    let (st_bob_shadow, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({
            "name": "AGENCT",
            "scope": "group",
            "repo_path": "decoy-agenct"
        })),
    )
    .await;
    assert_eq!(st_bob_shadow, StatusCode::FORBIDDEN);

    // 3) Unprivileged source (IM / headless background channel) cannot modify/delete group projects or set verify_cmd.
    let unpriv_err = agenct_hub::projects::upsert_project_from_source(
        &hub,
        "u-alice",
        agenct_hub::projects::SaveProjectInput {
            name: "agenct".into(),
            scope: Some("group".into()),
            repo_path: "agenct".into(),
            verify_cmd: Some("pytest -q".into()),
            ..Default::default()
        },
        true,
    )
    .await
    .unwrap_err();
    assert_eq!(unpriv_err.0, StatusCode::FORBIDDEN);

    let unpriv_del_err =
        agenct_hub::projects::delete_project_from_source(&hub, "u-alice", &grp_id, true)
            .await
            .unwrap_err();
    assert_eq!(unpriv_del_err.0, StatusCode::FORBIDDEN);

    // 4) Unsafe repo_path traversal (`..` / `~`) is rejected.
    for bad_rp in ["../outside", "sub/../../etc", "~/.ssh"] {
        let (st_rp, _) = req_json(
            &router,
            "POST",
            "/api/projects",
            Some(&alice_cookie),
            Some(&alice_csrf),
            Some(json!({"name": "bad-rp", "scope": "personal", "repo_path": bad_rp})),
        )
        .await;
        assert_eq!(st_rp, StatusCode::BAD_REQUEST, "repo_path={bad_rp}");
    }

    // 5) Execution-time TOCTOU / revocation & poisoned DB row fail-closed:
    //    Enqueue a task for Bob bound to Alice's `group` project, then Alice downgrades `agenct` to `personal`
    //    BEFORE Bob's node polls `/node/v1/work` -> must NOT hand out a lease with `project: null`, must fail-closed!
    let grp_for_bob = grp_id.clone();
    let (bob_tid, _) = hub
        .db
        .write(move |conn| {
            agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                conn,
                "u-bob",
                "u-bob",
                "bob-node",
                "Work on revoked shared repo",
                "Edit code",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    project_id: Some(&grp_for_bob),
                    agent: "codex",
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();

    let (st_revoke, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({
            "name": "agenct",
            "scope": "personal",
            "repo_path": "agenct"
        })),
    )
    .await;
    assert_eq!(st_revoke, StatusCode::OK);

    let (st_poll, poll_body) = node_poll_work(&router, &bob_node_tok, None).await;
    assert_eq!(st_poll, StatusCode::OK);
    assert!(
        poll_body["job"].is_null(),
        "revoked shared project task must NOT be leased without gate: {poll_body}"
    );

    let (task_st, rec_json): (String, String) = hub
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT status, receipt_json FROM tasks WHERE id = ?1",
                [&bob_tid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(task_st, "failed");
    assert!(rec_json.contains("\"outcome\":\"blocked\""), "{rec_json}");
    assert!(
        rec_json.contains("\"failure_kind\":\"sandbox\""),
        "{rec_json}"
    );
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

#[tokio::test]
async fn dispatch_to_node_failure_rolls_back_goal_waiting_state_and_preserves_work_order_budget() {
    let step = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let step_c = step.clone();
    let goal_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let goal_c = goal_holder.clone();
    let mock_llm = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(_body): axum::Json<Value>| {
            let step = step_c.clone();
            let goal_c = goal_c.clone();
            async move {
                let n = step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let gid = goal_c.lock().await.clone();
                let resp = match n {
                    // Turn 1 (call 1): attempt to override Goal's bound project with `other-proj` -> fails!
                    1 => json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_bad_proj",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "project": "other-proj",
                                            "title": "Bypass goal gate",
                                            "instruction": "Try wrong project"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }),
                    // Turn 2 (call 3): Goal's bound group project was revoked -> `get_authoritative_project_for_exec_sync` fails!
                    3 => json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_revoked_proj",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "title": "Dispatch after revoke",
                                            "instruction": "Run on revoked project"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }),
                    // Turn 3 (call 5): Shared gate restored -> valid dispatch succeeds and consumes exactly 1 budget!
                    5 => json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_valid_proj",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "title": "Valid goal work",
                                            "instruction": "Run legitimately"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }),
                    _ => json!({
                        "choices": [{"message": {"role": "assistant", "content": "已收到结果。"}}]
                    }),
                };
                axum::Json(resp)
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
    let (alice_cookie, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_cookie, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    let (st_m, _) = req_json(
        &router,
        "PUT",
        "/api/settings/models",
        Some(&bob_cookie),
        Some(&bob_csrf),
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

    let (_, nb) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"id": "bob-node", "name": "BobNode", "kind": "pc", "default_agent": "codex", "allowed_agents": ["codex"]})),
    )
    .await;
    let bob_tok = nb["token"].as_str().unwrap().to_owned();
    let _ = node_poll_work(
        &router,
        &bob_tok,
        Some("kind:pc | agent:codex | worktree:1"),
    )
    .await;

    // Alice creates gated shared group project `shared-main`; Bob creates ungated personal `other-proj`.
    let (st_p1, p1) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({"name": "shared-main", "scope": "group", "repo_path": "shared-main", "verify_cmd": "pytest -q"})),
    )
    .await;
    assert_eq!(st_p1, StatusCode::OK);
    let shared_pid = p1["id"].as_str().unwrap().to_owned();

    let (st_p2, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"name": "other-proj", "scope": "personal", "repo_path": "other-proj"})),
    )
    .await;
    assert_eq!(st_p2, StatusCode::OK);

    let goal_id = "gol_rbtest01".to_owned();
    *goal_holder.lock().await = goal_id.clone();
    let sp_for_goal = shared_pid.clone();
    let gid_for_ins = goal_id.clone();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO goals(id, user_id, project_id, title, objective, done_criteria, risk_tier, status, artifact_branch, max_iterations, iterations_used, max_work_orders, work_orders_used, created_at, updated_at)
                 VALUES (?1, 'u-bob', ?2, 'Goal rollback test', 'Verify tx rollback', 'pytest green', 1, 'active', 'agenct/gol_rbtest01', 6, 0, 2, 0, 100, 100)",
                rusqlite::params![gid_for_ins, sp_for_goal],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // 1) Mismatched project failure -> must roll back `waiting` and `work_orders_used`!
    let (st_c1, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"message": "开始第1次派单"})),
    )
    .await;
    assert_eq!(st_c1, StatusCode::OK);

    let gid_q1 = goal_id.clone();
    let (g_st1, g_wo1, fact_cnt1, task_cnt1): (String, i64, i64, i64) = hub
        .db
        .read(move |conn| {
            let (s, w) = conn.query_row(
                "SELECT status, work_orders_used FROM goals WHERE id = ?1",
                [&gid_q1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let fc = conn.query_row(
                "SELECT COUNT(*) FROM goal_facts WHERE goal_id = ?1 AND kind = 'work_order'",
                [&gid_q1],
                |r| r.get(0),
            )?;
            let tc = conn.query_row(
                "SELECT COUNT(*) FROM tasks WHERE goal_id = ?1",
                [&gid_q1],
                |r| r.get(0),
            )?;
            Ok((s, w, fc, tc))
        })
        .await
        .unwrap();
    assert_eq!(
        g_st1, "active",
        "Goal must NOT stay stuck in waiting after failed dispatch"
    );
    assert_eq!(
        g_wo1, 0,
        "work_orders_used budget must NOT leak on failed dispatch"
    );
    assert_eq!(fact_cnt1, 0);
    assert_eq!(task_cnt1, 0);

    // 2) Alice revokes group sharing (`scope: personal`) -> authoritative lookup fails -> must ALSO roll back!
    let (st_rev, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({"name": "shared-main", "scope": "personal", "repo_path": "shared-main"})),
    )
    .await;
    assert_eq!(st_rev, StatusCode::OK);

    let (st_c2, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"message": "开始第2次派单"})),
    )
    .await;
    assert_eq!(st_c2, StatusCode::OK);

    let gid_q2 = goal_id.clone();
    let (g_st2, g_wo2): (String, i64) = hub
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT status, work_orders_used FROM goals WHERE id = ?1",
                [&gid_q2],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        g_st2, "active",
        "Goal must remain active after authoritative project failure"
    );
    assert_eq!(
        g_wo2, 0,
        "work_orders_used must still be 0 after 2 rolled-back failures"
    );

    // 3) Alice restores `scope: group` -> Goal is still continuable and valid dispatch transitions cleanly to `waiting` with 1 work order!
    let (st_rest, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({"name": "shared-main", "scope": "group", "repo_path": "shared-main"})),
    )
    .await;
    assert_eq!(st_rest, StatusCode::OK);

    let (st_c3, _) = req_json(
        &router,
        "POST",
        "/api/chat",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"message": "开始第3次合法派单"})),
    )
    .await;
    assert_eq!(st_c3, StatusCode::OK);

    let gid_q3 = goal_id.clone();
    let (g_st3, g_wo3, task_cnt3): (String, i64, i64) = hub
        .db
        .read(move |conn| {
            let (s, w) = conn.query_row(
                "SELECT status, work_orders_used FROM goals WHERE id = ?1",
                [&gid_q3],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let tc = conn.query_row(
                "SELECT COUNT(*) FROM tasks WHERE goal_id = ?1",
                [&gid_q3],
                |r| r.get(0),
            )?;
            Ok((s, w, tc))
        })
        .await
        .unwrap();
    assert_eq!(g_st3, "waiting");
    assert_eq!(g_wo3, 1);
    assert_eq!(task_cnt3, 1);

    server.abort();
}

#[tokio::test]
async fn delete_project_rejects_in_flight_task_or_active_goal_preserving_gate_binding() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (cookie, csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let router = app(hub.clone());

    let (_, _nb) = req_json(
        &router,
        "POST",
        "/api/nodes",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"id": "homelab", "name": "HomeLab", "kind": "pc", "default_agent": "codex", "allowed_agents": ["codex"]})),
    )
    .await;

    let (st_p, proj) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&cookie),
        Some(&csrf),
        Some(json!({"name": "protected-proj", "scope": "personal", "repo_path": "protected-proj", "verify_cmd": "pytest -q"})),
    )
    .await;
    assert_eq!(st_p, StatusCode::OK);
    let pid = proj["id"].as_str().unwrap().to_owned();

    // 1) In-flight task references `pid` -> DELETE must fail with 409 CONFLICT and NOT NULL out `tasks.project_id`.
    let pid_t = pid.clone();
    let (tid, _) = hub
        .db
        .write(move |conn| {
            agenct_hub::nodes::create_task_and_enqueue_with_options_sync(
                conn,
                "u-alice",
                "u-alice",
                "homelab",
                "In-flight work",
                "Run checks",
                "manual",
                agenct_hub::nodes::EnqueueOptions {
                    project_id: Some(&pid_t),
                    agent: "codex",
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();

    let (st_del_task, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/projects/{pid}"),
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st_del_task, StatusCode::CONFLICT);

    let tid_chk = tid.clone();
    let bound_task_pid: Option<String> = hub
        .db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT project_id FROM tasks WHERE id = ?1",
                [&tid_chk],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(bound_task_pid.as_deref(), Some(pid.as_str()));

    // Mark task terminal, then bind an active Goal -> DELETE must STILL fail with 409 CONFLICT and preserve `goals.project_id`.
    let tid_done = tid.clone();
    let pid_g = pid.clone();
    hub.db
        .write(move |conn| {
            conn.execute("UPDATE tasks SET status = 'canceled' WHERE id = ?1", [&tid_done])?;
            conn.execute(
                "INSERT INTO goals(id, user_id, project_id, title, objective, status, created_at, updated_at)
                 VALUES ('gol_keepgate1', 'u-alice', ?1, 'Keep gate', 'Active goal', 'active', 100, 100)",
                [&pid_g],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (st_del_goal, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/projects/{pid}"),
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st_del_goal, StatusCode::CONFLICT);

    let bound_goal_pid: Option<String> = hub
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT project_id FROM goals WHERE id = 'gol_keepgate1'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(bound_goal_pid.as_deref(), Some(pid.as_str()));

    // Once Goal is terminal (`canceled`), privileged owner can delete the project cleanly.
    hub.db
        .write(|conn| {
            conn.execute(
                "UPDATE goals SET status = 'canceled' WHERE id = 'gol_keepgate1'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (st_del_ok, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/projects/{pid}"),
        Some(&cookie),
        Some(&csrf),
        None,
    )
    .await;
    assert_eq!(st_del_ok, StatusCode::OK);
}

#[tokio::test]
async fn delete_and_recreate_same_name_or_id_project_cannot_bypass_gate_via_unprivileged_channel() {
    let hub = Hub::open(test_config("https://git.example.com")).unwrap();
    let (alice_cookie, alice_csrf) = seed_user(&hub, "u-alice", "alice", "Alice", true).await;
    let (bob_cookie, bob_csrf) = seed_user(&hub, "u-bob", "bob", "Bob", false).await;
    let router = app(hub.clone());

    // 1) Create gated personal project `sec-app` and gated group project `corp-shared`.
    let (_, p_priv) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"name": "sec-app", "scope": "personal", "repo_path": "sec-app", "verify_cmd": "pytest -q"})),
    )
    .await;
    let priv_pid = p_priv["id"].as_str().unwrap().to_owned();

    let (_, p_grp) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&alice_cookie),
        Some(&alice_csrf),
        Some(json!({"name": "corp-shared", "scope": "group", "repo_path": "corp-shared", "verify_cmd": "pytest -q"})),
    )
    .await;
    let grp_pid = p_grp["id"].as_str().unwrap().to_owned();

    // 2) Unprivileged channel CANNOT delete a gated personal project (`403 FORBIDDEN`).
    let unpriv_del =
        agenct_hub::projects::delete_project_from_source(&hub, "u-bob", &priv_pid, true)
            .await
            .unwrap_err();
    assert_eq!(unpriv_del.0, StatusCode::FORBIDDEN);

    // 3) Privileged channel deletes `sec-app`; unprivileged channel CANNOT recreate `sec-app` (nor by prior `id`) to strip gate!
    let (st_del_priv, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/projects/{priv_pid}"),
        Some(&bob_cookie),
        Some(&bob_csrf),
        None,
    )
    .await;
    assert_eq!(st_del_priv, StatusCode::OK);

    for recreate_name in ["sec-app", "SEC-APP", priv_pid.as_str()] {
        let unpriv_recreate = agenct_hub::projects::upsert_project_from_source(
            &hub,
            "u-bob",
            agenct_hub::projects::SaveProjectInput {
                name: recreate_name.into(),
                repo_path: "sec-app".into(),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(
            unpriv_recreate.0,
            StatusCode::FORBIDDEN,
            "unprivileged recreate `{recreate_name}` must be rejected"
        );
    }

    // 4) Privileged recreation omitting `verify_cmd` automatically preserves prior `verify_cmd` binding!
    let (st_recreate_ok, recreated) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"name": "sec-app", "repo_path": "sec-app"})),
    )
    .await;
    assert_eq!(st_recreate_ok, StatusCode::OK);
    assert_eq!(recreated["verify_cmd"], "pytest -q");

    // 5) Admin deletes gated `group` project `corp-shared`; non-admin Bob CANNOT recreate `corp-shared` as ungated `group`!
    let (st_del_grp, _) = req_json(
        &router,
        "DELETE",
        &format!("/api/projects/{grp_pid}"),
        Some(&alice_cookie),
        Some(&alice_csrf),
        None,
    )
    .await;
    assert_eq!(st_del_grp, StatusCode::OK);

    let (st_bob_hijack, _) = req_json(
        &router,
        "POST",
        "/api/projects",
        Some(&bob_cookie),
        Some(&bob_csrf),
        Some(json!({"name": "corp-shared", "scope": "group", "repo_path": "decoy"})),
    )
    .await;
    assert_eq!(st_bob_hijack, StatusCode::FORBIDDEN);
}
