//! Interactive & headless turn lifecycle: request deduplication, snapshot loading, and turn driving.
use super::{
    agent_loop::{agent_loop, persist_turn},
    compact,
    profile::{read_compaction_state_sync, read_profile_sync, AgentProfile},
    roles::{list_roles_sync, AgentRole},
    threads::{list_active_threads_sync, ThreadView},
};
use crate::{
    automation,
    config::{now_unix, truncate_head_tail_bytes},
    llm::ChatMessage,
    nodes,
    secrets::{SecretCipher, SCOPE_GITLAB},
    Error, Hub, Result,
};
use axum::http::StatusCode;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;

/// Maximum LLM calls per chat turn (initial call + tool-result follow-ups).
pub(super) const MAX_AGENT_STEPS: usize = 3;

/// State of a previously seen client `request_id`.
enum RequestState {
    New,
    Replay(String),
    InFlight,
    Failed,
}

async fn lookup_request(hub: &Hub, user_id: &str, request_id: &str) -> Result<RequestState> {
    let uid = user_id.to_owned();
    let rid = request_id.to_owned();
    hub.db
        .read(move |conn| {
            let row: Option<(i64, String)> = conn
                .query_row(
                    "SELECT id, status FROM messages WHERE user_id=?1 AND request_id=?2",
                    params![uid, rid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((mid, status)) = row else {
                return Ok(RequestState::New);
            };
            match status.as_str() {
                "pending" => Ok(RequestState::InFlight),
                "failed" => Ok(RequestState::Failed),
                _ => {
                    let reply: Option<String> = conn
                        .query_row(
                            "SELECT content FROM messages
                             WHERE user_id=?1 AND reply_to=?2 AND role='assistant'
                             ORDER BY id ASC LIMIT 1",
                            params![uid, mid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    // A completed request without a linked reply predates schema v4; never guess.
                    Ok(reply.map_or(RequestState::InFlight, RequestState::Replay))
                }
            }
        })
        .await
}

/// Everything the brain needs for one turn, loaded in a single DB transaction.
pub(super) struct TurnSnapshot {
    pub(super) profile: AgentProfile,
    pub(super) rolling_summary: String,
    pub(super) roles: Vec<AgentRole>,
    pub(super) threads: Vec<ThreadView>,
    pub(super) nodes: Vec<nodes::NodeView>,
    pub(super) projects: Vec<crate::projects::ProjectView>,
    pub(super) goals: Vec<crate::goals::GoalView>,
    pub(super) crons: Vec<automation::CronJob>,
    pub(super) rules: Vec<automation::DispatchRule>,
    pub(super) matched_rule: Option<automation::DispatchRule>,
    pub(super) gitlab_configured: bool,
    pub(super) history: Vec<ChatMessage>,
    pub(super) contacts: Vec<String>,
    pub(super) pinned_thread_title: Option<String>,
    pub(super) user_msg_id: i64,
}

fn parse_approve_command(message: &str) -> Option<String> {
    let (prefix, rest) = message.trim().split_once(char::is_whitespace)?;
    if !prefix.eq_ignore_ascii_case("/approve") && prefix != "放行" {
        return None;
    }
    let code = rest.trim();
    if code.len() == 6 && code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(code.to_ascii_uppercase())
    } else {
        None
    }
}

struct PendingTurnGuard {
    hub: Hub,
    user_id: String,
    pub(super) user_msg_id: i64,
    request_id: Option<String>,
    finished: bool,
}

impl Drop for PendingTurnGuard {
    fn drop(&mut self) {
        if !self.finished {
            let hub = self.hub.clone();
            let uid = self.user_id.clone();
            let mid = self.user_msg_id;
            let rid = self.request_id.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    mark_turn_failed(&hub, &uid, mid, rid.as_deref(), "chat turn aborted").await;
                });
            }
        }
    }
}

/// Immediate result of initiating a single-brain turn (`Replay` vs detached `Started` handle).
pub enum StartTurnResult {
    Replay(Value),
    Started {
        message_id: i64,
        handle: tokio::task::JoinHandle<Result<Value>>,
    },
}

/// Starts a single-brain turn in a detached background task after synchronously claiming the
/// `pending` user message row in SQLite. Callers can either return immediately (`202 Accepted`
/// for HTTP `/api/chat`) or `.await` the returned `JoinHandle` (`run_turn` for IM & tests).
pub async fn start_turn(
    hub: &Hub,
    user_id: &str,
    message: &str,
    request_id: Option<&str>,
    pinned_thread_id: Option<&str>,
) -> Result<StartTurnResult> {
    if let Some(rid) = request_id {
        match lookup_request(hub, user_id, rid).await? {
            RequestState::Replay(reply) => {
                return Ok(StartTurnResult::Replay(json!({
                    "status": "complete",
                    "reply": reply,
                    "replayed": true,
                })));
            }
            RequestState::InFlight => {
                return Err(Error(
                    StatusCode::CONFLICT,
                    "request is already being processed",
                ))
            }
            RequestState::New | RequestState::Failed => {}
        }
    }

    // Per-user turn serialization gate (owned lock moves into the detached task).
    let gate = hub.user_gate(user_id);
    let guard = gate
        .try_lock_owned()
        .map_err(|_| Error(StatusCode::CONFLICT, "another chat turn is already running"))?;

    let (claimed_tx, claimed_rx) = tokio::sync::oneshot::channel::<Result<i64>>();
    let hub_owned = hub.clone();
    let uid_owned = user_id.to_owned();
    let msg_owned = message.to_owned();
    let rid_owned = request_id.map(str::to_owned);
    let pinned_owned = pinned_thread_id.map(str::to_owned);

    let handle = tokio::spawn(async move {
        run_turn_detached(
            guard,
            claimed_tx,
            hub_owned,
            uid_owned,
            msg_owned,
            rid_owned,
            pinned_owned,
        )
        .await
    });

    match claimed_rx.await {
        Ok(Ok(message_id)) => Ok(StartTurnResult::Started { message_id, handle }),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(Error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "chat turn aborted",
        )),
    }
}

/// Unified single-brain turn execution used by inbound IM webhooks and synchronous callers.
pub async fn run_turn(
    hub: &Hub,
    user_id: &str,
    message: &str,
    request_id: Option<&str>,
    pinned_thread_id: Option<&str>,
) -> Result<Value> {
    match start_turn(hub, user_id, message, request_id, pinned_thread_id).await? {
        StartTurnResult::Replay(val) => Ok(val),
        StartTurnResult::Started { handle, .. } => match handle.await {
            Ok(res) => res,
            Err(join_err) => {
                eprintln!("[brain] turn task panicked for user {user_id}: {join_err}");
                Err(Error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "chat turn aborted",
                ))
            }
        },
    }
}

async fn run_turn_detached(
    _guard: tokio::sync::OwnedMutexGuard<()>,
    claimed_tx: tokio::sync::oneshot::Sender<Result<i64>>,
    hub: Hub,
    user_id: String,
    message: String,
    request_id: Option<String>,
    pinned_thread_id: Option<String>,
) -> Result<Value> {
    let snapshot = match load_snapshot_and_claim(
        &hub,
        &user_id,
        &message,
        request_id.as_deref(),
        pinned_thread_id.as_deref(),
    )
    .await
    {
        Ok(snap) => snap,
        Err(err) => {
            let _ = claimed_tx.send(Err(Error(err.0, err.1)));
            return Err(err);
        }
    };
    let user_msg_id = snapshot.user_msg_id;
    let mut turn_guard = PendingTurnGuard {
        hub: hub.clone(),
        user_id: user_id.clone(),
        user_msg_id,
        request_id: request_id.clone(),
        finished: false,
    };
    hub.events.emit(
        user_id.clone(),
        "message",
        json!({
            "pending": true,
            "message_id": user_msg_id,
            "request_id": request_id,
        }),
    );
    let _ = claimed_tx.send(Ok(user_msg_id));

    if let Some(code) = parse_approve_command(&message) {
        let res = match crate::collab::consume_approval_code(&hub, &user_id, &code).await {
            Ok(outcome) => {
                let reply = format!(
                    "已授权单次放行重试「{}」，已重新派发到节点 {}（仅本次生效）。",
                    outcome.title, outcome.node_name
                );
                let tid = outcome.thread_id.or_else(|| pinned_thread_id.clone());
                persist_turn(
                    &hub,
                    &user_id,
                    &message,
                    user_msg_id,
                    request_id.as_deref(),
                    tid,
                    &reply,
                    "",
                )
                .await
                .map(|final_reply| {
                    json!({
                        "reply": final_reply,
                        "approved_task_id": outcome.task_id,
                    })
                })
            }
            Err(err) => {
                let reply = format!("单次放行未生效：{}。", err.1);
                persist_turn(
                    &hub,
                    &user_id,
                    &message,
                    user_msg_id,
                    request_id.as_deref(),
                    pinned_thread_id.clone(),
                    &reply,
                    "",
                )
                .await
                .map(|final_reply| json!({"reply": final_reply}))
            }
        };
        return match res {
            Ok(out) => {
                turn_guard.finished = true;
                Ok(out)
            }
            Err(err) => {
                eprintln!(
                    "[brain] turn failed user={} msg_id={} status={} err={}",
                    user_id,
                    user_msg_id,
                    err.0.as_u16(),
                    err.1
                );
                mark_turn_failed(&hub, &user_id, user_msg_id, request_id.as_deref(), err.1).await;
                turn_guard.finished = true;
                Err(err)
            }
        };
    }

    match drive_turn(
        &hub,
        &user_id,
        &message,
        snapshot,
        request_id.as_deref(),
        pinned_thread_id.as_deref(),
    )
    .await
    {
        Ok(out) => {
            turn_guard.finished = true;
            Ok(out)
        }
        Err(err) => {
            eprintln!(
                "[brain] turn failed user={} msg_id={} status={} err={}",
                user_id,
                user_msg_id,
                err.0.as_u16(),
                err.1
            );
            mark_turn_failed(&hub, &user_id, user_msg_id, request_id.as_deref(), err.1).await;
            turn_guard.finished = true;
            Err(err)
        }
    }
}

/// Reads everything the brain needs for one turn (`user_msg_id` is filled in by the caller).
pub(super) fn build_snapshot_sync(
    conn: &Connection,
    secrets: &SecretCipher,
    uid: &str,
    message: &str,
    with_history: bool,
    pinned_thread_id: Option<&str>,
) -> Result<TurnSnapshot> {
    let profile = read_profile_sync(conn, uid)?;
    let (rolling_summary, _) = read_compaction_state_sync(conn, uid)?;
    let roles = list_roles_sync(conn, uid)?;
    let threads = list_active_threads_sync(conn, uid)?;
    let nodes = nodes::list_nodes_sync(conn, uid)?;
    let projects = crate::projects::list_projects_sync(conn, uid)?;
    let goals = crate::goals::list_goals_sync(conn, uid, 10)?;
    let crons = automation::list_crons_sync(conn, uid)?;
    let rules = automation::list_rules_sync(conn, uid)?;
    let matched_rule = automation::match_rule_sync(conn, uid, message)?;
    let gitlab_configured: bool = conn
        .query_row(
            "SELECT config_json FROM integrations WHERE user_id = ?1 AND kind = 'gitlab'",
            [uid],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| secrets.decrypt(SCOPE_GITLAB, uid, &s).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["token"].as_str().map(|t| !t.trim().is_empty()))
        .unwrap_or(false);

    let pinned_thread_title = match pinned_thread_id {
        Some(tid) => conn
            .query_row(
                "SELECT title FROM threads WHERE id = ?1 AND user_id = ?2",
                params![tid, uid],
                |r| r.get::<_, String>(0),
            )
            .optional()?,
        None => None,
    };

    let history = if !with_history {
        Vec::new()
    } else {
        let mut raw_hist: Vec<(String, String, Option<String>, String)> = Vec::new();
        if let Some(tid) = pinned_thread_id {
            let mut thr_stmt = conn.prepare(
                "SELECT role, content, thread_id, context FROM (
                    SELECT id, role, content, thread_id, context FROM messages
                    WHERE user_id = ?1 AND thread_id = ?2 AND status = 'complete' AND role IN ('user','assistant')
                    ORDER BY id DESC LIMIT 10
                 ) ORDER BY id ASC",
            )?;
            raw_hist = thr_stmt
                .query_map(params![uid, tid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        if raw_hist.len() < 2 {
            let mut hist_stmt = conn.prepare(
                "SELECT role, content, thread_id, context FROM (
                    SELECT id, role, content, thread_id, context FROM messages
                    WHERE user_id = ?1 AND status = 'complete' AND role IN ('user','assistant')
                    ORDER BY id DESC LIMIT 10
                 ) ORDER BY id ASC",
            )?;
            raw_hist = hist_stmt
                .query_map([uid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        let total_hist = raw_hist.len();
        raw_hist
            .into_iter()
            .enumerate()
            .map(|(idx, (role, content, thr_id, context))| {
                let full = if context.trim().is_empty() {
                    content
                } else {
                    format!("{content}\n{}", context.trim())
                };
                // Keep the newest 6 turns rich and preserve both head & tail so trailing action items aren't lost.
                let trimmed = if idx + 6 >= total_hist {
                    if full.len() <= 1800 {
                        full
                    } else {
                        truncate_head_tail_bytes(&full, 700, 900)
                    }
                } else if full.len() <= 800 {
                    full
                } else {
                    truncate_head_tail_bytes(&full, 300, 450)
                };
                // Only user turns carry the thread tag: tagging assistant turns taught the model
                // to start its own replies with `[thr_xxx]`, leaking internal ids to the user.
                let tagged = match thr_id.as_deref().filter(|s| !s.is_empty()) {
                    Some(tid) if role == "user" => format!("[{tid}] {trimmed}"),
                    _ => trimmed,
                };
                ChatMessage {
                    role,
                    content: tagged,
                }
            })
            .collect::<Vec<_>>()
    };

    let contacts = {
        let mut contact_stmt = conn.prepare(
            "SELECT username, display_name FROM users WHERE status='active' AND id != ?1 ORDER BY username ASC LIMIT 30",
        )?;
        let rows = contact_stmt
            .query_map([uid], |r| {
                Ok(format!(
                    "{} ({})",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    Ok(TurnSnapshot {
        profile,
        rolling_summary,
        roles,
        threads,
        nodes,
        projects,
        goals,
        crons,
        rules,
        matched_rule,
        gitlab_configured,
        history,
        contacts,
        pinned_thread_title,
        user_msg_id: 0,
    })
}

/// Loads the workbench snapshot and records the user message as `pending` in one transaction.
/// Retrying a failed `request_id` revives the same row instead of inserting a duplicate.
async fn load_snapshot_and_claim(
    hub: &Hub,
    user_id: &str,
    message: &str,
    request_id: Option<&str>,
    pinned_thread_id: Option<&str>,
) -> Result<TurnSnapshot> {
    let uid = user_id.to_owned();
    let msg_owned = message.to_owned();
    let rid_owned = request_id.map(str::to_owned);
    let pinned_owned = pinned_thread_id.map(str::to_owned);
    let secrets = hub.secrets.clone();
    hub.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let mut snap = build_snapshot_sync(
                &tx,
                &secrets,
                &uid,
                &msg_owned,
                true,
                pinned_owned.as_deref(),
            )?;
            let now = now_unix();
            let existing: Option<(i64, String)> = match rid_owned.as_deref() {
                Some(rid) => tx
                    .query_row(
                        "SELECT id, status FROM messages WHERE user_id=?1 AND request_id=?2",
                        params![uid, rid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?,
                None => None,
            };
            let user_msg_id = match existing {
                Some((id, status)) if status == "failed" => {
                    tx.execute(
                        "UPDATE messages SET status='pending', content=?2, thread_id=?3, created_at=?4
                         WHERE id=?1",
                        params![id, msg_owned, pinned_owned, now],
                    )?;
                    id
                }
                Some(_) => {
                    return Err(Error(
                        StatusCode::CONFLICT,
                        "request is already being processed",
                    ))
                }
                None => {
                    tx.execute(
                        "INSERT INTO messages(user_id, thread_id, role, content, request_id, status, created_at)
                         VALUES (?1, ?2, 'user', ?3, ?4, 'pending', ?5)",
                        params![uid, pinned_owned, msg_owned, rid_owned, now],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            tx.commit()?;
            snap.user_msg_id = user_msg_id;
            Ok(snap)
        })
        .await
}

async fn mark_turn_failed(
    hub: &Hub,
    user_id: &str,
    user_msg_id: i64,
    request_id: Option<&str>,
    error_msg: &str,
) {
    let uid = user_id.to_owned();
    let _ = hub
        .db
        .write(move |conn| {
            conn.execute(
                "UPDATE messages SET status='failed' WHERE id=?1 AND user_id=?2 AND status='pending'",
                params![user_msg_id, uid],
            )?;
            Ok(())
        })
        .await;
    hub.events.emit(user_id, "delta", json!({"done": true}));
    hub.events.emit(user_id, "stage", json!({"stage": ""}));
    hub.events.emit(
        user_id,
        "message",
        json!({
            "failed": true,
            "message_id": user_msg_id,
            "request_id": request_id,
            "error": error_msg,
        }),
    );
}

/// Mutable per-turn state shared across agent steps.
pub(super) struct TurnContext<'a> {
    pub(super) hub: &'a Hub,
    pub(super) user_id: &'a str,
    pub(super) message: &'a str,
    pub(super) node_list: &'a [nodes::NodeView],
    pub(super) matched_rule_target: Option<String>,
    pub(super) active_thread_id: Option<String>,
    pub(super) dispatched_tasks: Vec<Value>,
    pub(super) created_goals: Vec<String>,
    /// Guaranteed `(code, markdown_note)` prompts for pending one-shot elevation requests.
    pub(super) approval_prompts: Vec<(String, String)>,
    /// Keys of side-effecting calls that already succeeded this turn (prevents follow-up
    /// steps from re-dispatching the same job).
    pub(super) done_keys: HashSet<String>,
    /// Interactive chat turns stream `stage` and `delta` progress to the UI; headless runs stay silent.
    pub(super) interactive: bool,
    /// Optional tool allow-list (headless/cron runs must not e.g. create more crons).
    pub(super) allowed_tools: Option<&'a [&'a str]>,
    /// Current async callback recursion depth (`0` for interactive chat & cron).
    pub(super) callback_depth: i64,
    /// True when the turn originated from an IM channel (so notifications don't echo redundantly).
    pub(super) from_im: bool,
}

impl TurnContext<'_> {
    pub(super) fn stage(&self, text: &str) {
        if self.interactive {
            self.hub
                .events
                .emit(self.user_id, "stage", json!({ "stage": text }));
        }
    }
}

/// Final result of one agent loop run.
pub struct AgentOutput {
    pub reply: String,
    pub thread_id: Option<String>,
    pub tasks: Vec<Value>,
    pub goals_created: Vec<String>,
    /// Model-only context derived from the user message (e.g. image captions), persisted so
    /// follow-up turns can still refer to it.
    pub user_context: String,
}

/// How an agent loop run is driven.
pub(super) struct AgentMode<'a> {
    /// Extra system prompt section appended after the standard prompt.
    pub(super) prompt_suffix: &'a str,
    pub(super) interactive: bool,
    pub(super) allowed_tools: Option<&'a [&'a str]>,
    pub(super) callback_depth: i64,
    pub(super) initial_thread_id: Option<String>,
    pub(super) from_im: bool,
}

/// Runs an interactive chat turn: agent loop, then atomically persists the final reply.
async fn drive_turn(
    hub: &Hub,
    user_id: &str,
    message: &str,
    snap: TurnSnapshot,
    request_id: Option<&str>,
    pinned_thread_id: Option<&str>,
) -> Result<Value> {
    let focus_suffix = match pinned_thread_id {
        Some(tid) => {
            let title = snap.pinned_thread_title.as_deref().unwrap_or(tid);
            format!(
                "\n\n=== 当前聚焦 Topic ===\n\
                 用户正在工作线程 `{tid}`（「{title}」）界面下聚焦讨论，请优先围绕该 Topic 回答，并在调用 `dispatch_node` 时默认沿用 `{tid}`（除非用户明确要求另开全新无关话题）。"
            )
        }
        None => String::new(),
    };
    let from_im = request_id.is_some_and(|r| r.starts_with("wecom:") || r.starts_with("dd:"));
    let mode = AgentMode {
        prompt_suffix: &focus_suffix,
        interactive: true,
        allowed_tools: None,
        callback_depth: 0,
        initial_thread_id: pinned_thread_id.map(str::to_owned),
        from_im,
    };
    let out = agent_loop(hub, user_id, message, &snap, &mode).await?;
    let reply = persist_turn(
        hub,
        user_id,
        message,
        snap.user_msg_id,
        request_id,
        out.thread_id.clone(),
        &out.reply,
        &out.user_context,
    )
    .await?;
    // Non-blocking background rolling context compaction & Active Memory pruning.
    compact::maybe_spawn_compaction(hub.clone(), user_id.to_owned());
    Ok(json!({
        "reply": reply,
        "thread_id": out.thread_id,
        "tasks": out.tasks,
    }))
}

/// Runs the brain without a chat turn (e.g. cron jobs): no user message is stored, no
/// history is used, and only `allowed_tools` may be called. The caller persists the reply.
pub async fn run_headless(
    hub: &Hub,
    user_id: &str,
    instruction: &str,
    prompt_suffix: &str,
    allowed_tools: &[&str],
) -> Result<AgentOutput> {
    run_headless_with_thread(
        hub,
        user_id,
        instruction,
        prompt_suffix,
        allowed_tools,
        None,
    )
    .await
}

/// Runs a headless brain turn optionally bound to an existing `initial_thread_id`
/// (used by the event-driven Goal orchestration loop).
pub async fn run_headless_with_thread(
    hub: &Hub,
    user_id: &str,
    instruction: &str,
    prompt_suffix: &str,
    allowed_tools: &[&str],
    initial_thread_id: Option<String>,
) -> Result<AgentOutput> {
    let uid = user_id.to_owned();
    let instr = instruction.to_owned();
    let secrets = hub.secrets.clone();
    let pinned_for_snap = initial_thread_id.clone();
    let snap = hub
        .db
        .read(move |conn| {
            build_snapshot_sync(
                conn,
                &secrets,
                &uid,
                &instr,
                false,
                pinned_for_snap.as_deref(),
            )
        })
        .await?;
    let mode = AgentMode {
        prompt_suffix,
        interactive: false,
        allowed_tools: Some(allowed_tools),
        callback_depth: 0,
        initial_thread_id,
        from_im: false,
    };
    agent_loop(hub, user_id, instruction, &snap, &mode).await
}

#[cfg(test)]
mod tests {
    use super::parse_approve_command;

    #[test]
    fn parse_approve_command_accepts_valid_codes_and_rejects_noise() {
        assert_eq!(
            parse_approve_command("/approve ab12cd"),
            Some("AB12CD".into())
        );
        assert_eq!(
            parse_approve_command("  放行   9f8e7d  "),
            Some("9F8E7D".into())
        );
        assert_eq!(parse_approve_command("/approve"), None);
        assert_eq!(parse_approve_command("/approve ab12cd extra"), None);
        assert_eq!(parse_approve_command("/approve bad!12"), None);
        assert_eq!(parse_approve_command("hello world"), None);
    }
}
