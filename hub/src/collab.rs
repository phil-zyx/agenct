//! Lightweight cross-person collaboration: @colleague delegation & manual accept/deliver.
use crate::{
    attachments,
    auth::{sha256_hex, AuthUser},
    automation,
    config::{now_unix, truncate_bytes},
    db::record_audit,
    denied, invalid, nodes, Hub, Result,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Delegates a lightweight collaborative task from requester to an active peer.
/// Honors peer's `auto_accept` permission (default false): if disabled, waits for peer manual action.
pub async fn delegate_to_peer(
    hub: &Hub,
    requester_id: &str,
    peer_query: &str,
    instruction: &str,
) -> Result<(String, String, &'static str)> {
    let req_id = requester_id.to_owned();
    let needle = peer_query.trim().to_ascii_lowercase();
    let instr = truncate_bytes(instruction.trim(), 4000);
    if needle.is_empty() || instr.is_empty() {
        return Err(invalid("peer and instruction required"));
    }

    let (peer_id, peer_name, task_id, mode, queued_node_id) = hub
        .db
        .write(move |conn| {
            let peer: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, display_name FROM users
                     WHERE status='active' AND id != ?1
                       AND (lower(username) = ?2 OR lower(display_name) = ?2 OR lower(id) = ?2)
                     LIMIT 1",
                    params![req_id, needle],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((peer_id, peer_name)) = peer else {
                return Err(invalid("colleague not found or inactive"));
            };

            let req_name: String = conn.query_row(
                "SELECT display_name FROM users WHERE id = ?1",
                [&req_id],
                |r| r.get(0),
            )?;
            let perms = automation::read_permissions_sync(conn, &peer_id)?;
            let now = now_unix();
            let title = format!("来自 {req_name} 的协作：{}", truncate_bytes(&instr, 48));

            let (task_id, mode, queued_node_id) = if perms.auto_accept {
                if let Some(node) =
                    nodes::pick_node_for_task_sync(conn, &peer_id, None, false, Some(&instr))?
                {
                    let (tid, _) = nodes::create_task_and_enqueue_sync(
                        conn,
                        &req_id,
                        &peer_id,
                        &node.id,
                        &title,
                        &instr,
                        "delegation",
                    )?;
                    (tid, "auto_queued", Some(node.id))
                } else {
                    let tid = format!("tsk_{}", &Uuid::new_v4().simple().to_string()[..12]);
                    conn.execute(
                        "INSERT INTO tasks(id, requester_id, owner_id, title, instruction, status, revision, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6)",
                        params![tid, req_id, peer_id, title, instr, now],
                    )?;
                    (tid, "pending_no_node", None)
                }
            } else {
                let tid = format!("tsk_{}", &Uuid::new_v4().simple().to_string()[..12]);
                conn.execute(
                    "INSERT INTO tasks(id, requester_id, owner_id, title, instruction, status, revision, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6)",
                    params![tid, req_id, peer_id, title, instr, now],
                )?;
                (tid, "pending_manual", None)
            };

            let peer_notice = format!("**[来自 {req_name} 的协作请求]**\n\n{instr}");
            conn.execute(
                "INSERT INTO messages(user_id, peer_id, role, content, status, created_at)
                 VALUES (?1, ?2, 'system', ?3, 'complete', ?4)",
                params![peer_id, req_id, peer_notice, now],
            )?;
            record_audit(
                conn,
                &req_id,
                "delegate",
                mode,
                &format!("Delegated to {peer_name}"),
                &truncate_bytes(&instr, 200),
            )?;
            Ok((peer_id, peer_name, task_id, mode, queued_node_id))
        })
        .await?;

    if let Some(nid) = queued_node_id {
        hub.node_waiters.notify(&peer_id, &nid);
    }
    attachments::grant_in_text(hub, requester_id, &peer_id, instruction).await?;

    hub.events.emit(
        peer_id.clone(),
        "task",
        json!({"task_id": task_id, "mode": mode}),
    );
    hub.events
        .emit(peer_id.clone(), "message", json!({"from": requester_id}));
    hub.events
        .emit(requester_id.to_owned(), "task", json!({"task_id": task_id}));

    let h_bg = hub.clone();
    let p_bg = peer_id.clone();
    let instr_bg = instruction.to_owned();
    tokio::spawn(async move {
        crate::integrations::im::maybe_notify(
            &h_bg,
            &p_bg,
            "delegation",
            "收到新的同事协作请求",
            &instr_bg,
        )
        .await;
    });

    Ok((peer_name, task_id, mode))
}

pub const ELEVATE_APPROVAL_TTL_SECS: i64 = 600;

pub struct ElevatedTaskOutcome {
    pub task_id: String,
    pub node_id: String,
    pub node_name: String,
    pub title: String,
    pub thread_id: Option<String>,
    pub resumed_goal_id: Option<String>,
}

pub fn approval_code_hash(user_id: &str, code: &str) -> String {
    sha256_hex(&format!("{user_id}:{}", code.trim().to_ascii_uppercase()))
}

pub(crate) struct RetryDispatchParams {
    pub(crate) node: nodes::NodeView,
    pub(crate) agent: String,
    pub(crate) role: String,
    pub(crate) model: String,
    pub(crate) effort: String,
    pub(crate) sandbox: String,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_retry_dispatch_in_tx(
    tx: &rusqlite::Transaction<'_>,
    uid: &str,
    instruction: &str,
    wanted_node: Option<&str>,
    existing_node_id: Option<&str>,
    existing_agent: &str,
    existing_role: &str,
    existing_model: &str,
    existing_effort: &str,
    existing_sandbox: &str,
    elevated: bool,
) -> Result<RetryDispatchParams> {
    let opt_trim = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_owned())
    };
    let role_name = existing_role.trim().to_owned();
    let role_cfg = if !role_name.is_empty() {
        crate::brain::get_role_sync(tx, uid, &role_name)?
    } else {
        None
    };

    let explicit_agent = opt_trim(existing_agent);
    let role_agent = role_cfg.as_ref().and_then(|r| opt_trim(&r.agent));
    let agent_overridden = matches!(
        (explicit_agent.as_deref(), role_agent.as_deref()),
        (Some(exp), Some(ra)) if !exp.eq_ignore_ascii_case(ra)
    );
    let requested_agent = explicit_agent.or(role_agent);

    let model = opt_trim(existing_model).unwrap_or_else(|| {
        if agent_overridden {
            String::new()
        } else {
            role_cfg
                .as_ref()
                .map(|r| r.model.trim().to_owned())
                .unwrap_or_default()
        }
    });
    let effort = opt_trim(existing_effort).unwrap_or_else(|| {
        if agent_overridden {
            String::new()
        } else {
            role_cfg
                .as_ref()
                .map(|r| r.effort.trim().to_owned())
                .unwrap_or_default()
        }
    });
    let sandbox = if elevated {
        "elevated".to_owned()
    } else {
        let existing_sb = existing_sandbox.trim();
        if !existing_sb.is_empty() && !existing_sb.eq_ignore_ascii_case("elevated") {
            existing_sb.to_owned()
        } else {
            role_cfg
                .as_ref()
                .map(|r| r.sandbox.trim().to_owned())
                .unwrap_or_default()
        }
    };

    let target_node = wanted_node
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| existing_node_id.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| {
            role_cfg
                .as_ref()
                .map(|r| r.node_id.trim())
                .filter(|s| !s.is_empty())
        });
    let node = nodes::pick_node_for_task_with_agent_sync(
        tx,
        uid,
        target_node,
        false,
        Some(instruction),
        requested_agent.as_deref(),
    )?
    .ok_or_else(|| invalid("no registered node available"))?;

    let agent = requested_agent.unwrap_or_else(|| node.default_agent.clone());

    Ok(RetryDispatchParams {
        node,
        agent,
        role: role_name,
        model,
        effort,
        sandbox,
    })
}

fn elevate_task_in_tx(
    tx: &rusqlite::Transaction<'_>,
    uid: &str,
    tid: &str,
    wanted_node: Option<&str>,
    source: &str,
    now: i64,
) -> Result<ElevatedTaskOutcome> {
    struct RetryTaskRow {
        requester_id: String,
        status: String,
        revision: i64,
        title: String,
        instruction: String,
        thread_id: Option<String>,
        existing_node_id: Option<String>,
        existing_agent: String,
        existing_role: String,
        existing_model: String,
        existing_effort: String,
        existing_sandbox: String,
    }
    let task: Option<RetryTaskRow> = tx
        .query_row(
            "SELECT t.requester_id, t.status, t.revision, t.title, t.instruction, t.thread_id,
                    j.node_id, COALESCE(j.agent, ''), COALESCE(j.role, ''),
                    COALESCE(j.model, ''), COALESCE(j.effort, ''), COALESCE(j.sandbox, '')
             FROM tasks t
             LEFT JOIN node_jobs j ON j.task_id = t.id
             WHERE t.id = ?1 AND t.owner_id = ?2",
            rusqlite::params![tid, uid],
            |r| {
                Ok(RetryTaskRow {
                    requester_id: r.get(0)?,
                    status: r.get(1)?,
                    revision: r.get(2)?,
                    title: r.get(3)?,
                    instruction: r.get(4)?,
                    thread_id: r.get(5)?,
                    existing_node_id: r.get(6)?,
                    existing_agent: r.get(7)?,
                    existing_role: r.get(8)?,
                    existing_model: r.get(9)?,
                    existing_effort: r.get(10)?,
                    existing_sandbox: r.get(11)?,
                })
            },
        )
        .optional()?;
    let Some(row) = task else {
        return Err(denied());
    };
    if row.requester_id != uid {
        return Err(invalid("cross-user delegated tasks cannot be elevated"));
    }
    if !matches!(row.status.as_str(), "failed" | "done" | "pending") {
        return Err(invalid(
            "running or canceled tasks cannot use elevated retry",
        ));
    }
    let resolved = resolve_retry_dispatch_in_tx(
        tx,
        uid,
        &row.instruction,
        wanted_node,
        row.existing_node_id.as_deref(),
        &row.existing_agent,
        &row.existing_role,
        &row.existing_model,
        &row.existing_effort,
        &row.existing_sandbox,
        true,
    )?;
    let supports_elevated = resolved
        .node
        .capabilities
        .split('|')
        .any(|seg| seg.trim().eq_ignore_ascii_case("elevated:1"));
    if !supports_elevated {
        return Err(invalid(
            "目标节点未开启单次放行支持（请在节点启动参数中加入 --allow-elevated）",
        ));
    }
    let next_rev = row.revision + 1;
    tx.execute(
        "UPDATE tasks
         SET status = 'running', blocked_reason = '', revision = ?2, updated_at = ?3
         WHERE id = ?1",
        params![tid, next_rev, now],
    )?;
    tx.execute(
        "INSERT INTO node_jobs(
            task_id, user_id, node_id, agent, role, model, effort, sandbox,
            task_revision, authorization, status, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'manual', 'queued', ?10)
         ON CONFLICT(task_id) DO UPDATE SET
           node_id = excluded.node_id,
           agent = excluded.agent,
           role = excluded.role,
           model = excluded.model,
           effort = excluded.effort,
           sandbox = excluded.sandbox,
           task_revision = excluded.task_revision,
           authorization = 'manual',
           status = 'queued',
           lease_hash = NULL,
           lease_until = NULL,
           submission_hash = NULL,
           stage = 'Queued (elevated)',
           updated_at = excluded.updated_at",
        params![
            tid,
            uid,
            resolved.node.id,
            resolved.agent,
            resolved.role,
            resolved.model,
            resolved.effort,
            resolved.sandbox,
            next_rev,
            now
        ],
    )?;
    tx.execute(
        "UPDATE elevate_approvals SET used_at = ?2 WHERE task_id = ?1 AND used_at IS NULL",
        params![tid, now],
    )?;
    let resumed_goal_id = crate::goals::mark_goal_waiting_for_task_in_tx(tx, uid, tid, now)?;
    record_audit(
        tx,
        uid,
        "task_elevate",
        "queued",
        &row.title,
        &format!("node={} 单次放行重试 ({source})", resolved.node.name),
    )?;
    Ok(ElevatedTaskOutcome {
        task_id: tid.to_owned(),
        node_id: resolved.node.id,
        node_name: resolved.node.name,
        title: row.title,
        thread_id: row.thread_id,
        resumed_goal_id,
    })
}

fn emit_resumed_goal(hub: &Hub, user_id: &str, gid: Option<&str>) {
    if let Some(gid) = gid {
        hub.events.emit(
            user_id,
            "goal",
            json!({"goal_id": gid, "status": "waiting", "action": "resumed_by_task"}),
        );
    }
}

pub async fn elevate_task_once(
    hub: &Hub,
    user_id: &str,
    task_id: &str,
    wanted_node: Option<&str>,
    source: &str,
) -> Result<ElevatedTaskOutcome> {
    let uid = user_id.to_owned();
    let tid = task_id.to_owned();
    let wanted = wanted_node.map(str::to_owned);
    let src = source.to_owned();
    let outcome = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = now_unix();
            let outcome = elevate_task_in_tx(&tx, &uid, &tid, wanted.as_deref(), &src, now)?;
            tx.commit()?;
            Ok(outcome)
        })
        .await?;
    hub.node_waiters.notify(user_id, &outcome.node_id);
    emit_resumed_goal(hub, user_id, outcome.resumed_goal_id.as_deref());
    hub.events.emit(
        user_id,
        "task",
        json!({
            "task_id": outcome.task_id,
            "status": "running",
            "node_id": outcome.node_id,
            "elevated": true,
            "title": outcome.title,
            "node_name": outcome.node_name,
        }),
    );
    Ok(outcome)
}

const APPROVAL_LIMIT_WINDOW: Duration = Duration::from_secs(600);
const APPROVAL_MAX_FAILURES: usize = 5;

/// Per-user sliding-window rate limiter protecting `/approve <code>` against brute-force guessing.
#[derive(Clone, Default)]
pub struct ApprovalLimiter {
    failures: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
}

impl ApprovalLimiter {
    fn prune(q: &mut VecDeque<Instant>, now: Instant) {
        while q
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= APPROVAL_LIMIT_WINDOW)
        {
            q.pop_front();
        }
    }

    pub fn check_allowed(&self, user_id: &str) -> bool {
        let mut map = self.failures.lock().expect("approval limiter mutex");
        let now = Instant::now();
        map.retain(|_, q| {
            Self::prune(q, now);
            !q.is_empty()
        });
        map.get(user_id)
            .is_none_or(|q| q.len() < APPROVAL_MAX_FAILURES)
    }

    pub fn record_failure(&self, user_id: &str) {
        let mut map = self.failures.lock().expect("approval limiter mutex");
        let now = Instant::now();
        let q = map.entry(user_id.to_owned()).or_default();
        Self::prune(q, now);
        q.push_back(now);
    }

    pub fn reset(&self, user_id: &str) {
        self.failures
            .lock()
            .expect("approval limiter mutex")
            .remove(user_id);
    }
}

pub async fn consume_approval_code(
    hub: &Hub,
    user_id: &str,
    raw_code: &str,
) -> Result<ElevatedTaskOutcome> {
    if !hub.approval_limiter.check_allowed(user_id) {
        return Err(crate::Error(
            StatusCode::TOO_MANY_REQUESTS,
            "审批码错误次数过多，请稍后再试",
        ));
    }
    let code = raw_code.trim().to_ascii_uppercase();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        hub.approval_limiter.record_failure(user_id);
        let uid = user_id.to_owned();
        let _ = hub
            .db
            .write(move |conn| {
                record_audit(
                    conn,
                    &uid,
                    "task_elevate_denied",
                    "failed",
                    "单次放行审批码校验失败",
                    "invalid_code_format",
                )
            })
            .await;
        return Err(invalid("审批码格式无效，应为 6 位字母或数字"));
    }
    let code_hash = approval_code_hash(user_id, &code);
    let uid = user_id.to_owned();
    let res = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = now_unix();
            let tid: Option<String> = tx
                .query_row(
                    "SELECT task_id FROM elevate_approvals
                     WHERE user_id = ?1 AND code_hash = ?2 AND used_at IS NULL AND expires_at >= ?3
                     ORDER BY created_at DESC LIMIT 1",
                    params![uid, code_hash, now],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(tid) = tid else {
                record_audit(
                    &tx,
                    &uid,
                    "task_elevate_denied",
                    "failed",
                    "单次放行审批码校验失败",
                    "invalid_or_expired_code",
                )?;
                tx.commit()?;
                return Ok(None);
            };
            let outcome = elevate_task_in_tx(&tx, &uid, &tid, None, "chat_approve", now)?;
            tx.commit()?;
            Ok(Some(outcome))
        })
        .await?;
    let Some(outcome) = res else {
        hub.approval_limiter.record_failure(user_id);
        return Err(invalid("审批码无效、已使用或已过期"));
    };
    hub.approval_limiter.reset(user_id);
    hub.node_waiters.notify(user_id, &outcome.node_id);
    emit_resumed_goal(hub, user_id, outcome.resumed_goal_id.as_deref());
    hub.events.emit(
        user_id,
        "task",
        json!({
            "task_id": outcome.task_id,
            "status": "running",
            "node_id": outcome.node_id,
            "elevated": true,
            "title": outcome.title,
            "node_name": outcome.node_name,
        }),
    );
    Ok(outcome)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AutoDeliverDecision {
    Allowed,
    Disabled,
    Downgraded { reason: String },
}

fn extract_all_attachment_ids(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut ids = Vec::new();
    let mut i = 0;
    while i + 36 <= bytes.len() {
        if &bytes[i..i + 4] == b"att_" {
            if let Some(cand) = text.get(i..i + 36) {
                if attachments::valid_attachment_id(cand) && !ids.iter().any(|x| x == cand) {
                    ids.push(cand.to_owned());
                    i += 36;
                    continue;
                }
            }
        }
        i += 1;
    }
    ids
}

fn mentions_boundary_token(hay_lower: &str, raw_token: &str, min_ascii_len: usize) -> bool {
    let needle = raw_token.trim().to_lowercase();
    if needle.is_empty() || (needle.is_ascii() && needle.len() < min_ascii_len) {
        return false;
    }
    if !needle.is_ascii() {
        return hay_lower.contains(&needle);
    }
    let hay = hay_lower.as_bytes();
    let pat = needle.as_bytes();
    let mut start = 0;
    while let Some(pos) = hay_lower[start..].find(&needle) {
        let abs = start + pos;
        let end = abs + pat.len();
        let left_ok = abs == 0 || !hay[abs - 1].is_ascii_alphanumeric();
        let right_ok = end == hay.len() || !hay[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn path_matches_repo(candidate: &str, norm_proj_path: &str) -> bool {
    let cand = candidate.trim().replace('\\', "/");
    let c = cand.trim_end_matches('/');
    let proj = norm_proj_path.trim().replace('\\', "/");
    let p = proj.trim_end_matches('/');
    if c.is_empty() || p.is_empty() {
        return false;
    }
    if c == p || c.strip_prefix(p).is_some_and(|rest| rest.starts_with('/')) {
        return true;
    }
    if !p.starts_with('/') {
        let slash_p = format!("/{p}");
        if c.ends_with(&slash_p) || c.contains(&format!("{slash_p}/")) {
            return true;
        }
    }
    false
}

fn personal_project_touched(
    p_name: &str,
    p_path: &str,
    text_lower: &str,
    receipt: Option<&crate::receipt::TaskReceipt>,
) -> bool {
    let name_trim = p_name.trim();
    let norm_path = p_path.trim().trim_end_matches(['/', '\\']);
    let path_base = norm_path.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let valid_base = !path_base.is_empty() && path_base != "." && path_base != "..";
    let has_sep = norm_path.contains('/') || norm_path.contains('\\');
    if let Some(rec) = receipt {
        let repo_hit = !rec.repo.is_empty()
            && (rec.repo.eq_ignore_ascii_case(name_trim)
                || (valid_base && rec.repo.eq_ignore_ascii_case(path_base)));
        let path_hit = path_matches_repo(&rec.repo_path, norm_path);
        let file_hit = rec.files_changed.iter().any(|f| {
            path_matches_repo(f, norm_path)
                || (!name_trim.is_empty() && path_matches_repo(f, name_trim))
        });
        let sum_lower = rec.summary.to_lowercase();
        let sum_hit = mentions_boundary_token(&sum_lower, name_trim, 2)
            || (has_sep && mentions_boundary_token(&sum_lower, norm_path, 2));
        if repo_hit || path_hit || file_hit || sum_hit {
            return true;
        }
    }
    mentions_boundary_token(text_lower, name_trim, 2)
        || (valid_base
            && !path_base.eq_ignore_ascii_case(name_trim)
            && mentions_boundary_token(text_lower, path_base, 3))
        || (has_sep && mentions_boundary_token(text_lower, norm_path, 2))
}

/// Evaluates ownership, visibility, and recipient boundaries BEFORE cross-person `auto_deliver`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_auto_deliver_in_tx(
    tx: &rusqlite::Transaction<'_>,
    task_id: &str,
    owner_id: &str,
    requester_id: &str,
    auto_deliver_enabled: bool,
    job_authorization: &str,
    job_sandbox: &str,
    raw_content: &str,
    receipt: Option<&crate::receipt::TaskReceipt>,
) -> Result<AutoDeliverDecision> {
    if !auto_deliver_enabled {
        return Ok(AutoDeliverDecision::Disabled);
    }
    let downgrade = |reason: &str| {
        Ok(AutoDeliverDecision::Downgraded {
            reason: reason.to_owned(),
        })
    };
    let req_status: Option<String> = tx
        .query_row(
            "SELECT status FROM users WHERE id=?1",
            [requester_id],
            |r| r.get(0),
        )
        .optional()?;
    if req_status.as_deref() != Some("active") {
        return downgrade("交付对象不存在或已停用");
    }
    if !matches!(job_authorization, "delegation" | "manual") {
        return downgrade("任务授权来源不在跨人协作自动交付边界内");
    }
    if job_sandbox.eq_ignore_ascii_case("elevated") {
        return downgrade("提权沙箱（elevated）产物禁止跨人自动交付");
    }
    let (thr_id, gid, pid, title, instr, on_cb): (
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
    ) = tx.query_row(
        "SELECT thread_id, goal_id, project_id, title, instruction, on_complete FROM tasks WHERE id=?1",
        [task_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    )?;
    if !on_cb.trim().is_empty() {
        return downgrade("任务挂载内部自动跟进回调，需人工确认后再对外交付");
    }
    if thr_id.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        return downgrade("任务绑定执行方私有话题会话，禁止自动外发");
    }
    if gid.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        return downgrade("任务关联执行方内部自主目标，禁止自动外发");
    }
    if let Some(p) = pid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let Some(bound_proj) = crate::projects::get_project_sync(tx, owner_id, p)? else {
            return downgrade("任务关联非群体共享的私有项目，禁止自动外发");
        };
        if bound_proj.scope != "group" {
            return downgrade("任务关联执行方私有项目，禁止自动外发");
        }
    }
    let text_lower = format!("{title}\n{instr}\n{raw_content}").to_lowercase();
    let mut stmt =
        tx.prepare("SELECT name, repo_path FROM projects WHERE owner_id=?1 AND scope='personal'")?;
    let personal: Vec<(String, String)> = stmt
        .query_map([owner_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (p_name, p_path) in personal {
        if personal_project_touched(&p_name, &p_path, &text_lower, receipt) {
            return downgrade(&format!(
                "任务涉及执行方私有项目「{p_name}」，需人工确认后交付"
            ));
        }
    }
    for att_id in extract_all_attachment_ids(raw_content) {
        let granted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM attachment_grants WHERE attachment_id=?1 AND user_id=?2)",
            params![att_id, requester_id],
            |r| r.get(0),
        )?;
        if !granted {
            return downgrade("结果引用了发起人无权访问的内部附件，需人工确认后交付");
        }
    }
    Ok(AutoDeliverDecision::Allowed)
}

pub(crate) fn has_peer_delivery_sync(
    conn: &rusqlite::Connection,
    owner_id: &str,
    requester_id: &str,
    task_id: &str,
    title: &str,
) -> Result<bool> {
    let exact_tag = format!("task={task_id}");
    let prefix_tag = format!("task={task_id} ");
    let prefix_chars = prefix_tag.chars().count() as i64;
    let by_audit: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM audit_logs
             WHERE user_id = ?1
               AND action IN ('task_deliver', 'auto_deliver')
               AND status = 'ok'
               AND (detail = ?2 OR substr(detail, 1, ?3) = ?4)
         )",
        params![owner_id, exact_tag, prefix_chars, prefix_tag],
        |r| r.get(0),
    )?;
    if by_audit {
        return Ok(true);
    }
    let task_row: Option<(String, Option<String>, i64)> = conn
        .query_row(
            "SELECT status, result, created_at FROM tasks WHERE id=?1 AND owner_id=?2 AND requester_id=?3",
            params![task_id, owner_id, requester_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((st, Some(res), created_at)) = task_row else {
        return Ok(false);
    };
    if st != "done" || res.trim().is_empty() {
        return Ok(false);
    }
    let was_blocked: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM audit_logs
             WHERE user_id = ?1
               AND action = 'auto_deliver_blocked'
               AND (detail = ?2 OR substr(detail, 1, ?3) = ?4)
         )",
        params![owner_id, exact_tag, prefix_chars, prefix_tag],
        |r| r.get(0),
    )?;
    if was_blocked {
        return Ok(false);
    }
    let exact_msg = format!("**[协作交付 · {title}]**\n\n{res}");
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM messages
             WHERE user_id = ?1 AND peer_id = ?2 AND role = 'assistant'
               AND created_at >= ?3 AND content = ?4
         )",
        params![requester_id, owner_id, created_at, exact_msg],
        |r| r.get(0),
    )?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskActionInput {
    pub action: String, // "assign_node" | "retry_elevated" | "deliver" | "cancel"
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub result: Option<String>,
}

/// Unified lightweight task action endpoint (assign to node / manually deliver / cancel).
pub async fn task_action(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(task_id): Path<String>,
    Json(input): Json<TaskActionInput>,
) -> Result<Json<Value>> {
    let uid = user.id.clone();
    let tid = task_id.clone();

    match input.action.as_str() {
        "cancel" => nodes::cancel_task(&hub, &user, &task_id).await,
        "assign_node" => {
            let wanted_node = input.node_id.clone();
            let (node_id, resumed_goal) = hub
                .db
                .write(move |conn| {
                    let tx =
                        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    struct AssignTaskRow {
                        status: String,
                        revision: i64,
                        instruction: String,
                        existing_node_id: Option<String>,
                        existing_agent: String,
                        existing_role: String,
                        existing_model: String,
                        existing_effort: String,
                        existing_sandbox: String,
                    }
                    let task: Option<AssignTaskRow> = tx
                        .query_row(
                            "SELECT t.status, t.revision, t.instruction,
                                    j.node_id, COALESCE(j.agent, ''), COALESCE(j.role, ''),
                                    COALESCE(j.model, ''), COALESCE(j.effort, ''), COALESCE(j.sandbox, '')
                             FROM tasks t
                             LEFT JOIN node_jobs j ON j.task_id = t.id
                             WHERE t.id = ?1 AND t.owner_id = ?2",
                            params![tid, uid],
                            |r| {
                                Ok(AssignTaskRow {
                                    status: r.get(0)?,
                                    revision: r.get(1)?,
                                    instruction: r.get(2)?,
                                    existing_node_id: r.get(3)?,
                                    existing_agent: r.get(4)?,
                                    existing_role: r.get(5)?,
                                    existing_model: r.get(6)?,
                                    existing_effort: r.get(7)?,
                                    existing_sandbox: r.get(8)?,
                                })
                            },
                        )
                        .optional()?;
                    let Some(row) = task else {
                        return Err(denied());
                    };
                    if !matches!(row.status.as_str(), "pending" | "failed") {
                        return Err(invalid("task cannot be assigned in current status"));
                    }
                    let resolved = resolve_retry_dispatch_in_tx(
                        &tx,
                        &uid,
                        &row.instruction,
                        wanted_node.as_deref(),
                        row.existing_node_id.as_deref(),
                        &row.existing_agent,
                        &row.existing_role,
                        &row.existing_model,
                        &row.existing_effort,
                        &row.existing_sandbox,
                        false,
                    )?;
                    let now = now_unix();
                    let next_rev = row.revision + 1;
                    tx.execute(
                        "UPDATE tasks SET status='running', blocked_reason='', revision=?2, updated_at=?3 WHERE id=?1",
                        params![tid, next_rev, now],
                    )?;
                    tx.execute(
                        "INSERT INTO node_jobs(
                            task_id, user_id, node_id, agent, role, model, effort, sandbox,
                            task_revision, authorization, status, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'manual', 'queued', ?10)
                         ON CONFLICT(task_id) DO UPDATE SET
                           node_id = excluded.node_id,
                           agent = excluded.agent,
                           role = excluded.role,
                           model = excluded.model,
                           effort = excluded.effort,
                           sandbox = excluded.sandbox,
                           task_revision = excluded.task_revision,
                           authorization = 'manual',
                           status = 'queued',
                           lease_hash = NULL,
                           lease_until = NULL,
                           submission_hash = NULL,
                           stage = 'Queued',
                           updated_at = excluded.updated_at",
                        params![
                            tid,
                            uid,
                            resolved.node.id,
                            resolved.agent,
                            resolved.role,
                            resolved.model,
                            resolved.effort,
                            resolved.sandbox,
                            next_rev,
                            now
                        ],
                    )?;
                    let resumed_goal =
                        crate::goals::mark_goal_waiting_for_task_in_tx(&tx, &uid, &tid, now)?;
                    tx.commit()?;
                    Ok((resolved.node.id, resumed_goal))
                })
                .await?;
            hub.node_waiters.notify(&user.id, &node_id);
            emit_resumed_goal(&hub, &user.id, resumed_goal.as_deref());
            hub.events.emit(
                user.id,
                "task",
                json!({"task_id": task_id, "status": "running", "node_id": node_id}),
            );
            Ok(Json(
                json!({"ok": true, "task_id": task_id, "node_id": node_id}),
            ))
        }
        "retry_elevated" => {
            let outcome =
                elevate_task_once(&hub, &user.id, &task_id, input.node_id.as_deref(), "web")
                    .await?;
            Ok(Json(json!({
                "ok": true,
                "task_id": outcome.task_id,
                "node_id": outcome.node_id,
                "sandbox": "elevated",
            })))
        }
        "deliver" => {
            let body = input
                .result
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("delivery result cannot be empty"))?;
            let clean = truncate_bytes(body, 16_000);
            let clean_db = clean.clone();
            let step = hub
                .db
                .write(move |conn| {
                    let tx =
                        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    struct DeliverRow(String, String, String, Option<String>, Option<String>);
                    let Some(DeliverRow(req_id, title, status, existing_res, thr_id)) = tx
                        .query_row(
                            "SELECT requester_id, title, status, result, thread_id FROM tasks WHERE id=?1 AND owner_id=?2",
                            params![tid, uid],
                            |r| Ok(DeliverRow(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                        )
                        .optional()?
                    else {
                        return Err(denied());
                    };
                    let parent_goal = crate::goals::goal_delivery_state_sync(&tx, &uid, &tid)?;
                    let peer_done = req_id == uid
                        || (status == "done"
                            && has_peer_delivery_sync(&tx, &uid, &req_id, &tid, &title)?);
                    let goal_unconverged = parent_goal.as_ref().is_some_and(|(_, unc)| *unc);
                    if status == "done" && peer_done && !goal_unconverged {
                        if existing_res.as_deref().map(str::trim) == Some(clean_db.as_str()) {
                            return Ok(None);
                        }
                        return Err(invalid("completed or canceled task cannot be delivered"));
                    }
                    if parent_goal
                        .as_ref()
                        .is_some_and(|(st, _)| matches!(st.as_str(), "done" | "canceled"))
                        || (status == "canceled" && parent_goal.is_none())
                    {
                        return Err(invalid("completed or canceled task cannot be delivered"));
                    }
                    if req_id != uid {
                        let req_st: Option<String> = tx
                            .query_row("SELECT status FROM users WHERE id = ?1", [&req_id], |r| r.get(0))
                            .optional()?;
                        if req_st.as_deref() != Some("active") {
                            return Err(invalid("colleague not found or inactive"));
                        }
                    }
                    let released_nid: Option<String> = tx
                        .query_row(
                            "SELECT node_id FROM node_jobs WHERE task_id = ?1 AND status IN ('queued','running')",
                            params![tid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let now = now_unix();
                    let manual_rec = crate::receipt::TaskReceipt {
                        outcome: "ok".into(),
                        failure_kind: "none".into(),
                        gates: vec![crate::receipt::GateReceipt {
                            name: "manual_deliver".into(),
                            status: "pass".into(),
                            secs: 0.0,
                            error: String::new(),
                        }],
                        summary: truncate_bytes(&clean_db, 400),
                        ..Default::default()
                    };
                    let rec_json = crate::receipt::serialize_receipt(&manual_rec);
                    tx.execute(
                        "UPDATE tasks SET status='done', result=?2, blocked_reason='', receipt_json=?3, revision=MIN(MAX(revision,0),9223372036854775806)+1, updated_at=?4 WHERE id=?1",
                        params![tid, clean_db, rec_json, now],
                    )?;
                    tx.execute(
                        "UPDATE node_jobs SET status=CASE WHEN status IN ('queued','running') THEN 'failed' ELSE status END, lease_hash=NULL, lease_until=NULL, stage=CASE WHEN status='completed' THEN 'done' ELSE 'manual_delivered' END, updated_at=?2 WHERE task_id=?1",
                        params![tid, now],
                    )?;
                    tx.execute(
                        "UPDATE elevate_approvals SET used_at = ?2 WHERE task_id = ?1 AND used_at IS NULL",
                        params![tid, now],
                    )?;
                    if let Some(ref thr) = thr_id {
                        tx.execute(
                            "UPDATE threads SET status = 'active', updated_at = ?3 WHERE id = ?1 AND user_id = ?2",
                            params![thr, uid, now],
                        )?;
                    }
                    let goal_tr = if parent_goal.is_some() {
                        crate::goals::finish_goal_task_in_tx(
                            &tx, &uid, &tid, &title, "done", Some(&manual_rec), &clean_db, true, now,
                        )?
                    } else {
                        None
                    };
                    let send_peer = req_id != uid && !peer_done;
                    if send_peer {
                        for att_id in extract_all_attachment_ids(&clean_db).into_iter().take(16) {
                            let owned: bool = tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM attachments WHERE id=?1 AND owner_id=?2)",
                                params![att_id, uid],
                                |r| r.get(0),
                            )?;
                            if owned {
                                tx.execute(
                                    "INSERT OR IGNORE INTO attachment_grants(attachment_id, user_id) VALUES (?1, ?2)",
                                    params![att_id, req_id],
                                )?;
                            }
                        }
                        let msg = format!("**[协作交付 · {title}]**\n\n{clean_db}");
                        tx.execute(
                            "INSERT INTO messages(user_id, peer_id, role, content, status, created_at)
                             VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                            params![req_id, uid, msg, now],
                        )?;
                    }
                    record_audit(
                        &tx,
                        &uid,
                        "task_deliver",
                        "ok",
                        &title,
                        &format!("task={tid} {}", truncate_bytes(&clean_db, 180)),
                    )?;
                    tx.commit()?;
                    Ok(Some((req_id, send_peer, released_nid, goal_tr)))
                })
                .await?;
            let Some((requester_id, send_peer_msg, released_node_id, goal_transition)) = step
            else {
                return Ok(Json(
                    json!({"ok": true, "task_id": task_id, "status": "done", "replayed": true}),
                ));
            };
            if let Some(nid) = released_node_id {
                hub.node_waiters.notify(&user.id, &nid);
            }
            let done_ev = json!({"task_id": task_id, "status": "done"});
            if send_peer_msg {
                hub.events
                    .emit(requester_id.clone(), "task", done_ev.clone());
                hub.events
                    .emit(requester_id, "message", json!({"task_id": task_id}));
            }
            hub.events.emit(user.id, "task", done_ev);
            if let Some(tr) = goal_transition {
                crate::goals::dispatch_goal_transition(&hub, tr);
            }
            Ok(Json(
                json!({"ok": true, "task_id": task_id, "status": "done"}),
            ))
        }
        _ => Err(invalid(
            "action must be assign_node, retry_elevated, deliver, or cancel",
        )),
    }
}
