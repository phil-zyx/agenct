//! Minimal 4-state Constraint-Based Goal Harness Kernel (`active / waiting / blocked / done`).
//!
//! Philosophy (see `docs/ARCHITECTURE.md`):
//! - Hardcode **Invariants & Structured Truth** (budget limits, failure_kind triage, persistent
//!   artifact branch, control-plane Done Contract).
//! - Unconstrain **Strategy & Path** (Brain dynamically chooses the next orthogonal primitive).
use crate::{
    auth::AuthUser,
    config::{now_unix, truncate_bytes},
    db::record_audit,
    denied, invalid,
    receipt::{failure_kind_label_zh, format_receipt_for_brain, TaskReceipt},
    Hub, Result,
};
use axum::{
    extract::{Path, State},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

pub const DEFAULT_MAX_ITERATIONS: i64 = 6;
pub const MAX_ALLOWED_ITERATIONS: i64 = 12;
pub const DEFAULT_MAX_WORK_ORDERS: i64 = 8;
pub const MAX_ALLOWED_WORK_ORDERS: i64 = 20;

const GOAL_ORCHESTRATOR_TOOLS: &[&str] = &[
    "dispatch_node",
    "fetch_gitlab_commits",
    "delegate_colleague",
    "manage_goal",
    "update_memory",
];

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CreateGoalInput {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub done_criteria: Option<String>,
    /// `0` = low risk (auto), `1` = standard (branch isolated, default), `2` = high risk (human sign-off).
    #[serde(default)]
    pub risk_tier: Option<i64>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub max_iterations: Option<i64>,
    #[serde(default)]
    pub max_work_orders: Option<i64>,
    /// When false, starts in `waiting` until human approves; default `true` (`active`).
    #[serde(default)]
    pub auto_start: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GoalFactView {
    pub id: i64,
    pub kind: String,
    pub source_id: String,
    pub title: String,
    pub payload: Value,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct GoalView {
    pub id: String,
    pub thread_id: Option<String>,
    pub project_id: Option<String>,
    pub project_name: String,
    pub title: String,
    pub objective: String,
    pub done_criteria: String,
    pub risk_tier: i64,
    pub status: String,
    pub artifact_branch: String,
    pub waiting_reason: String,
    pub block_reason: String,
    pub max_iterations: i64,
    pub iterations_used: i64,
    pub max_work_orders: i64,
    pub work_orders_used: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub facts: Vec<GoalFactView>,
}

/// Deterministic control-plane outcome when a node task belonging to a Goal finishes.
#[derive(Clone, Debug)]
pub enum GoalTaskTransition {
    /// Quietly transitioned Goal back to `active` so the event-driven wakeup loop picks the next move.
    WakeActive { goal_id: String, goal_title: String },
    /// Hard guardrail tripped (`env`/`auth`/`sandbox`/`timeout`/`stuck`/`merge_conflict` or budget).
    Blocked {
        goal_id: String,
        goal_title: String,
        block_reason: String,
    },
}

struct GoalHeaderRow {
    id: String,
    thread_id: Option<String>,
    project_id: Option<String>,
    project_name: String,
    title: String,
    objective: String,
    done_criteria: String,
    risk_tier: i64,
    status: String,
    artifact_branch: String,
    waiting_reason: String,
    block_reason: String,
    max_iterations: i64,
    iterations_used: i64,
    max_work_orders: i64,
    work_orders_used: i64,
    created_at: i64,
    updated_at: i64,
}

fn load_goal_facts_sync(conn: &Connection, goal_id: &str) -> Result<Vec<GoalFactView>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, source_id, title, payload_json, created_at
         FROM goal_facts
         WHERE goal_id = ?1
         ORDER BY id ASC
         LIMIT 40",
    )?;
    let rows = stmt
        .query_map([goal_id], |r| {
            let raw: String = r.get(4)?;
            let payload = serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({}));
            Ok(GoalFactView {
                id: r.get(0)?,
                kind: r.get(1)?,
                source_id: r.get(2)?,
                title: r.get(3)?,
                payload,
                created_at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn build_goal_view(hdr: GoalHeaderRow, facts: Vec<GoalFactView>) -> GoalView {
    GoalView {
        id: hdr.id,
        thread_id: hdr.thread_id,
        project_id: hdr.project_id,
        project_name: hdr.project_name,
        title: hdr.title,
        objective: hdr.objective,
        done_criteria: hdr.done_criteria,
        risk_tier: hdr.risk_tier,
        status: hdr.status,
        artifact_branch: hdr.artifact_branch,
        waiting_reason: hdr.waiting_reason,
        block_reason: hdr.block_reason,
        max_iterations: hdr.max_iterations,
        iterations_used: hdr.iterations_used,
        max_work_orders: hdr.max_work_orders,
        work_orders_used: hdr.work_orders_used,
        created_at: hdr.created_at,
        updated_at: hdr.updated_at,
        facts,
    }
}

fn header_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GoalHeaderRow> {
    Ok(GoalHeaderRow {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        project_id: r.get(2)?,
        project_name: r.get(3)?,
        title: r.get(4)?,
        objective: r.get(5)?,
        done_criteria: r.get(6)?,
        risk_tier: r.get(7)?,
        status: r.get(8)?,
        artifact_branch: r.get(9)?,
        waiting_reason: r.get(10)?,
        block_reason: r.get(11)?,
        max_iterations: r.get(12)?,
        iterations_used: r.get(13)?,
        max_work_orders: r.get(14)?,
        work_orders_used: r.get(15)?,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

pub fn get_goal_sync(conn: &Connection, user_id: &str, goal_id: &str) -> Result<Option<GoalView>> {
    let row: Option<GoalHeaderRow> = conn
        .query_row(
            "SELECT g.id, g.thread_id, g.project_id, COALESCE(p.name, ''),
                    g.title, g.objective, g.done_criteria, g.risk_tier, g.status,
                    g.artifact_branch, g.waiting_reason, g.block_reason,
                    g.max_iterations, g.iterations_used, g.max_work_orders, g.work_orders_used,
                    g.created_at, g.updated_at
             FROM goals g
             LEFT JOIN projects p ON p.id = g.project_id
             WHERE g.id = ?1 AND g.user_id = ?2",
            params![goal_id, user_id],
            header_from_row,
        )
        .optional()?;
    let Some(hdr) = row else {
        return Ok(None);
    };
    let facts = load_goal_facts_sync(conn, &hdr.id)?;
    Ok(Some(build_goal_view(hdr, facts)))
}

pub fn list_goals_sync(conn: &Connection, user_id: &str, limit: usize) -> Result<Vec<GoalView>> {
    let lim = limit.clamp(1, 40) as i64;
    let mut stmt = conn.prepare(
        "SELECT g.id, g.thread_id, g.project_id, COALESCE(p.name, ''),
                g.title, g.objective, g.done_criteria, g.risk_tier, g.status,
                g.artifact_branch, g.waiting_reason, g.block_reason,
                g.max_iterations, g.iterations_used, g.max_work_orders, g.work_orders_used,
                g.created_at, g.updated_at
         FROM goals g
         LEFT JOIN projects p ON p.id = g.project_id
         WHERE g.user_id = ?1
         ORDER BY CASE g.status
             WHEN 'active' THEN 0
             WHEN 'waiting' THEN 1
             WHEN 'blocked' THEN 2
             ELSE 3
         END, g.updated_at DESC
         LIMIT ?2",
    )?;
    let headers: Vec<GoalHeaderRow> = stmt
        .query_map(params![user_id, lim], header_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(headers.len());
    for hdr in headers {
        let facts = load_goal_facts_sync(conn, &hdr.id)?;
        out.push(build_goal_view(hdr, facts));
    }
    Ok(out)
}

pub fn append_fact_in_tx(
    tx: &Transaction<'_>,
    goal_id: &str,
    kind: &str,
    source_id: &str,
    title: &str,
    payload: &Value,
    now: i64,
) -> Result<()> {
    let raw_json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    let bounded_json = if raw_json.len() <= 8192 {
        raw_json
    } else {
        json!({"summary": truncate_bytes(&raw_json, 400)}).to_string()
    };
    tx.execute(
        "INSERT INTO goal_facts(goal_id, kind, source_id, title, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            goal_id,
            kind,
            truncate_bytes(source_id.trim(), 96),
            truncate_bytes(title.trim(), 180),
            bounded_json,
            now
        ],
    )?;
    Ok(())
}

pub enum GoalBindOutcome {
    Bound {
        project_id: Option<String>,
        artifact_branch: String,
        thread_id: Option<String>,
    },
    BudgetExhausted {
        reason: String,
    },
}

/// Validates and reserves 1 work-order slot on a Goal before dispatching a node task,
/// returning the Goal's bound `(project_id, artifact_branch, thread_id)` or transitioning
/// the Goal to `blocked` (without rolling back) if the work-order budget is exhausted.
pub fn bind_work_order_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    goal_id: &str,
    task_id: &str,
    task_title: &str,
    now: i64,
) -> Result<GoalBindOutcome> {
    struct GoalBindRow {
        status: String,
        project_id: Option<String>,
        artifact_branch: String,
        thread_id: Option<String>,
        max_work_orders: i64,
        work_orders_used: i64,
    }
    let row: Option<GoalBindRow> = tx
        .query_row(
            "SELECT status, project_id, artifact_branch, thread_id, max_work_orders, work_orders_used
             FROM goals WHERE id = ?1 AND user_id = ?2",
            params![goal_id, user_id],
            |r| {
                Ok(GoalBindRow {
                    status: r.get(0)?,
                    project_id: r.get(1)?,
                    artifact_branch: r.get(2)?,
                    thread_id: r.get(3)?,
                    max_work_orders: r.get(4)?,
                    work_orders_used: r.get(5)?,
                })
            },
        )
        .optional()?;
    let Some(g) = row else {
        return Err(denied());
    };
    if matches!(g.status.as_str(), "done" | "canceled") {
        return Err(invalid(
            "cannot dispatch work on a completed or canceled goal",
        ));
    }
    if g.work_orders_used >= g.max_work_orders {
        let reason = format!("已达最大工单预算上限（{} 单）", g.max_work_orders);
        tx.execute(
            "UPDATE goals
             SET status = 'blocked', block_reason = ?2, waiting_reason = '', updated_at = ?3
             WHERE id = ?1",
            params![goal_id, reason, now],
        )?;
        record_audit(
            tx,
            user_id,
            "goal_blocked",
            "blocked",
            "工单预算耗尽",
            &format!("goal={goal_id} max_work_orders={}", g.max_work_orders),
        )?;
        return Ok(GoalBindOutcome::BudgetExhausted { reason });
    }
    let wait_reason = format!("等待节点执行：{}", truncate_bytes(task_title, 120));
    tx.execute(
        "UPDATE goals
         SET status = 'waiting', waiting_reason = ?2, block_reason = '',
             work_orders_used = work_orders_used + 1, updated_at = ?3
         WHERE id = ?1",
        params![goal_id, wait_reason, now],
    )?;
    append_fact_in_tx(
        tx,
        goal_id,
        "work_order",
        task_id,
        task_title,
        &json!({"task_id": task_id, "branch": g.artifact_branch}),
        now,
    )?;
    Ok(GoalBindOutcome::Bound {
        project_id: g.project_id,
        artifact_branch: g.artifact_branch,
        thread_id: g.thread_id,
    })
}

/// Moves a Goal back to `waiting` when one of its child tasks is manually retried/elevated.
pub fn mark_goal_waiting_for_task_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    now: i64,
) -> Result<Option<String>> {
    let gid: Option<String> = tx
        .query_row(
            "SELECT goal_id FROM tasks WHERE id = ?1 AND owner_id = ?2",
            params![task_id, user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(goal_id) = gid else {
        return Ok(None);
    };
    let changed = tx.execute(
        "UPDATE goals SET status = 'waiting', waiting_reason = '等待节点重试完成', block_reason = '', updated_at = ?3
         WHERE id = ?1 AND user_id = ?2 AND status IN ('blocked', 'waiting', 'active')",
        params![goal_id, user_id, now],
    )?;
    Ok((changed > 0).then_some(goal_id))
}

/// Creates a new Goal in the 4-state Kernel.
/// Automatically assigns a persistent `artifact_branch` (`agenct/<goal_id>`) when bound to a Project.
pub async fn create_goal_service(
    hub: &Hub,
    user_id: &str,
    input: CreateGoalInput,
) -> Result<GoalView> {
    let title = truncate_bytes(input.title.trim(), 160);
    let objective = truncate_bytes(input.objective.trim(), 4000);
    if title.is_empty() || objective.is_empty() {
        return Err(invalid("goal title and objective are required"));
    }
    let done_criteria = truncate_bytes(input.done_criteria.as_deref().unwrap_or("").trim(), 2000);
    let risk_tier = input.risk_tier.unwrap_or(1);
    if !(0..=2).contains(&risk_tier) {
        return Err(invalid("risk_tier must be 0, 1, or 2"));
    }
    let max_iterations = input
        .max_iterations
        .unwrap_or(DEFAULT_MAX_ITERATIONS)
        .clamp(1, MAX_ALLOWED_ITERATIONS);
    let max_work_orders = input
        .max_work_orders
        .unwrap_or(DEFAULT_MAX_WORK_ORDERS)
        .clamp(1, MAX_ALLOWED_WORK_ORDERS);
    let auto_start = input.auto_start.unwrap_or(true);
    let project_query = input
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let requested_thread = input
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty() && !s.eq_ignore_ascii_case("new") && !s.eq_ignore_ascii_case("none")
        })
        .map(str::to_owned);
    let uid = user_id.to_owned();

    let view = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = now_unix();
            let resolved_project = match project_query.as_deref() {
                Some(q) => {
                    let Some(p) = crate::projects::resolve_project_sync(&tx, &uid, q)? else {
                        return Err(invalid("referenced project does not exist"));
                    };
                    Some(p)
                }
                None => None,
            };

            let thread_id = if let Some(tid) = requested_thread {
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1 AND user_id = ?2)",
                    params![tid, uid],
                    |r| r.get(0),
                )?;
                if exists {
                    tx.execute(
                        "UPDATE threads SET status = 'active', updated_at = ?3 WHERE id = ?1 AND user_id = ?2",
                        params![tid, uid, now],
                    )?;
                    tid
                } else {
                    let new_tid = format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8]);
                    tx.execute(
                        "INSERT INTO threads(id, user_id, title, status, summary, node_id, turn_count, updated_at)
                         VALUES (?1, ?2, ?3, 'active', '', ?4, 0, ?5)",
                        params![
                            new_tid,
                            uid,
                            truncate_bytes(&title, 80),
                            resolved_project.as_ref().map(|p| p.node_id.as_str()).filter(|s| !s.is_empty()),
                            now
                        ],
                    )?;
                    new_tid
                }
            } else {
                let new_tid = format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8]);
                tx.execute(
                    "INSERT INTO threads(id, user_id, title, status, summary, node_id, turn_count, updated_at)
                     VALUES (?1, ?2, ?3, 'active', '', ?4, 0, ?5)",
                    params![
                        new_tid,
                        uid,
                        truncate_bytes(&title, 80),
                        resolved_project.as_ref().map(|p| p.node_id.as_str()).filter(|s| !s.is_empty()),
                        now
                    ],
                )?;
                new_tid
            };

            let goal_id = format!("gol_{}", &Uuid::new_v4().simple().to_string()[..10]);
            let artifact_branch = if resolved_project.is_some() {
                format!("agenct/{goal_id}")
            } else {
                String::new()
            };
            let initial_status = if auto_start { "active" } else { "waiting" };
            let waiting_reason = if auto_start {
                ""
            } else {
                "等待用户确认后启动自主推进"
            };
            tx.execute(
                "INSERT INTO goals(
                    id, user_id, thread_id, project_id, title, objective, done_criteria,
                    risk_tier, status, artifact_branch, waiting_reason, block_reason,
                    max_iterations, iterations_used, max_work_orders, work_orders_used,
                    created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '', ?12, 0, ?13, 0, ?14, ?14)",
                params![
                    goal_id,
                    uid,
                    thread_id,
                    resolved_project.as_ref().map(|p| p.id.as_str()),
                    title,
                    objective,
                    done_criteria,
                    risk_tier,
                    initial_status,
                    artifact_branch,
                    waiting_reason,
                    max_iterations,
                    max_work_orders,
                    now
                ],
            )?;
            record_audit(
                &tx,
                &uid,
                "goal_create",
                initial_status,
                &title,
                &format!("goal={goal_id} tier={risk_tier} branch={artifact_branch}"),
            )?;
            let view = get_goal_sync(&tx, &uid, &goal_id)?
                .ok_or_else(|| invalid("failed to reload created goal"))?;
            tx.commit()?;
            Ok(view)
        })
        .await?;

    hub.events.emit(
        user_id,
        "goal",
        json!({"goal_id": view.id, "status": view.status, "action": "created"}),
    );
    Ok(view)
}

/// Deterministic control-plane hook called inside `nodes::submit_result` in the same DB transaction.
///
/// Hard rules:
/// - Always appends an immutable `receipt` fact to `goal_facts`.
/// - `env` / `auth` / `sandbox` / `timeout` / `stuck` / `merge_conflict` failures NEVER trigger
///   autonomous self-heal retries — they immediately trip `status = 'blocked'`.
/// - `done` or recoverable `code_verify` failures transition Goal to `active` (within budget)
///   for the event-driven wakeup loop.
#[allow(clippy::too_many_arguments)]
pub fn on_task_finished_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    task_title: &str,
    final_status: &str,
    receipt: Option<&TaskReceipt>,
    result_content: &str,
    now: i64,
) -> Result<Option<GoalTaskTransition>> {
    let gid: Option<String> = tx
        .query_row(
            "SELECT goal_id FROM tasks WHERE id = ?1 AND owner_id = ?2",
            params![task_id, user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(goal_id) = gid else {
        return Ok(None);
    };

    struct GoalStateRow {
        title: String,
        status: String,
        max_iterations: i64,
        iterations_used: i64,
    }
    let g_row: Option<GoalStateRow> = tx
        .query_row(
            "SELECT title, status, max_iterations, iterations_used
             FROM goals WHERE id = ?1 AND user_id = ?2",
            params![goal_id, user_id],
            |r| {
                Ok(GoalStateRow {
                    title: r.get(0)?,
                    status: r.get(1)?,
                    max_iterations: r.get(2)?,
                    iterations_used: r.get(3)?,
                })
            },
        )
        .optional()?;
    let Some(goal) = g_row else {
        return Ok(None);
    };
    if matches!(goal.status.as_str(), "done" | "canceled") {
        return Ok(None);
    }

    let fact_payload = match receipt {
        Some(r) => serde_json::to_value(r).unwrap_or_else(|_| json!({"outcome": final_status})),
        None => json!({
            "outcome": if final_status == "done" { "ok" } else { "failed" },
            "failure_kind": if final_status == "done" { "none" } else { "agent" },
            "summary": truncate_bytes(result_content.trim(), 400),
        }),
    };
    append_fact_in_tx(
        tx,
        &goal_id,
        "receipt",
        task_id,
        task_title,
        &fact_payload,
        now,
    )?;

    if final_status == "failed" {
        let fk = receipt
            .map(|r| r.failure_kind.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("agent");
        let non_recoverable = matches!(
            fk,
            "env" | "auth" | "sandbox" | "timeout" | "stuck" | "merge_conflict"
        );
        if non_recoverable || goal.iterations_used >= goal.max_iterations {
            let reason = if non_recoverable {
                let detail = receipt
                    .map(|r| r.summary.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(task_title);
                format!(
                    "{}（{}）：{}",
                    failure_kind_label_zh(fk),
                    fk,
                    truncate_bytes(detail, 180)
                )
            } else {
                format!(
                    "已达最大自主迭代预算（{} 轮），等待人工介入",
                    goal.max_iterations
                )
            };
            tx.execute(
                "UPDATE goals SET status = 'blocked', block_reason = ?2, waiting_reason = '', updated_at = ?3
                 WHERE id = ?1",
                params![goal_id, reason, now],
            )?;
            record_audit(
                tx,
                user_id,
                "goal_blocked",
                "blocked",
                &goal.title,
                &format!("goal={goal_id} fk={fk} task={task_id}"),
            )?;
            return Ok(Some(GoalTaskTransition::Blocked {
                goal_id,
                goal_title: goal.title,
                block_reason: reason,
            }));
        }
    }

    if goal.iterations_used >= goal.max_iterations {
        let reason = format!(
            "已达最大自主迭代预算（{} 轮），等待人工确认或续跑",
            goal.max_iterations
        );
        tx.execute(
            "UPDATE goals SET status = 'blocked', block_reason = ?2, waiting_reason = '', updated_at = ?3
             WHERE id = ?1",
            params![goal_id, reason, now],
        )?;
        return Ok(Some(GoalTaskTransition::Blocked {
            goal_id,
            goal_title: goal.title,
            block_reason: reason,
        }));
    }

    tx.execute(
        "UPDATE goals SET status = 'active', waiting_reason = '', block_reason = '', updated_at = ?2
         WHERE id = ?1",
        params![goal_id, now],
    )?;
    record_audit(
        tx,
        user_id,
        "goal_wakeup",
        "active",
        &goal.title,
        &format!("goal={goal_id} from_task={task_id} status={final_status}"),
    )?;
    Ok(Some(GoalTaskTransition::WakeActive {
        goal_id,
        goal_title: goal.title,
    }))
}

/// Blocks a Goal when its active task is manually canceled or orphaned.
pub fn block_goal_for_task_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    reason: &str,
    now: i64,
) -> Result<Option<String>> {
    let gid: Option<String> = tx
        .query_row(
            "SELECT goal_id FROM tasks WHERE id = ?1 AND owner_id = ?2",
            params![task_id, user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(goal_id) = gid else {
        return Ok(None);
    };
    let changed = tx.execute(
        "UPDATE goals SET status = 'blocked', block_reason = ?3, waiting_reason = '', updated_at = ?4
         WHERE id = ?1 AND user_id = ?2 AND status IN ('active', 'waiting')",
        params![goal_id, user_id, truncate_bytes(reason, 240), now],
    )?;
    Ok((changed > 0).then_some(goal_id))
}

/// Control-Plane Done Contract validator: verifies objective evidence BEFORE allowing `status = 'done'`.
/// Returns `Ok((GoalView, bool /* transitioned_to_done */))`.
pub async fn complete_goal_service(
    hub: &Hub,
    user_id: &str,
    goal_id: &str,
    summary: &str,
    human_override: bool,
) -> Result<(GoalView, bool)> {
    let uid = user_id.to_owned();
    let gid = goal_id.to_owned();
    let sum = truncate_bytes(summary.trim(), 2000);
    let (view, marked_done, notify_msg) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = now_unix();
            let Some(goal) = get_goal_sync(&tx, &uid, &gid)? else {
                return Err(denied());
            };
            if matches!(goal.status.as_str(), "done" | "canceled") {
                return Err(invalid("goal is already finished"));
            }

            if !human_override {
                let has_fact = goal
                    .facts
                    .iter()
                    .any(|f| matches!(f.kind.as_str(), "receipt" | "evidence" | "review" | "human"));
                if !has_fact {
                    return Err(invalid(
                        "完成判据未满足：尚无任何真实执行回执、信源证据或验收记录，禁止空口标记完成",
                    ));
                }
                // For code projects, verify latest writable receipt passed all gates.
                if goal.project_id.is_some() {
                    let latest_code_receipt = goal
                        .facts
                        .iter()
                        .rev()
                        .filter(|f| f.kind == "receipt")
                        .find_map(|f| serde_json::from_value::<TaskReceipt>(f.payload.clone()).ok())
                        .filter(|r| !r.files_changed.is_empty() || !r.gates.is_empty());
                    if let Some(rec) = latest_code_receipt {
                        let any_gate_failed = rec.gates.iter().any(|g| g.status == "fail");
                        if rec.outcome != "ok" || any_gate_failed {
                            return Err(invalid(
                                "完成判据未满足：最近一次代码门禁未通过，禁止标记完成",
                            ));
                        }
                    }
                }
                // High-risk Tier 2 requires explicit human sign-off before transitioning to done.
                let has_human_approval = goal
                    .facts
                    .iter()
                    .any(|f| f.kind == "human" && f.payload["approved"].as_bool() == Some(true));
                if goal.risk_tier == 2 && !has_human_approval {
                    let wait_msg = "高风险目标（Tier 2）已通过客观检查，等待人工最终确认交付";
                    tx.execute(
                        "UPDATE goals SET status = 'waiting', waiting_reason = ?2, block_reason = '', updated_at = ?3
                         WHERE id = ?1",
                        params![gid, wait_msg, now],
                    )?;
                    if !sum.is_empty() {
                        append_fact_in_tx(&tx, &gid, "note", "", "待最终确认摘要", &json!({"summary": sum}), now)?;
                    }
                    let msg_body = format!(
                        "**[目标待最终确认 · {}]**\n\n{}\n\n> {wait_msg}。回复「确认完成」或在卡片点击「确认交付」。",
                        goal.title,
                        if sum.is_empty() { "已完成执行与门禁校验，请确认交付。" } else { &sum }
                    );
                    tx.execute(
                        "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                         VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                        params![uid, goal.thread_id, truncate_bytes(&msg_body, 16_000), now],
                    )?;
                    record_audit(&tx, &uid, "goal_wait_signoff", "waiting", &goal.title, &gid)?;
                    let updated = get_goal_sync(&tx, &uid, &gid)?.ok_or_else(denied)?;
                    tx.commit()?;
                    return Ok((updated, false, Some((format!("目标待最终确认：{}", goal.title), msg_body))));
                }
            } else {
                append_fact_in_tx(
                    &tx,
                    &gid,
                    "human",
                    "",
                    "人工确认交付",
                    &json!({"approved": true, "note": sum}),
                    now,
                )?;
            }

            if !sum.is_empty() {
                append_fact_in_tx(&tx, &gid, "note", "", "最终交付结论", &json!({"summary": sum}), now)?;
            }
            tx.execute(
                "UPDATE goals SET status = 'done', waiting_reason = '', block_reason = '', updated_at = ?2
                 WHERE id = ?1",
                params![gid, now],
            )?;
            let delivery_body = format!(
                "**[目标已完成 · {}]**\n\n{}",
                goal.title,
                if sum.is_empty() { "目标已满足完成判据并结束。" } else { &sum }
            );
            tx.execute(
                "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                 VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                params![uid, goal.thread_id, truncate_bytes(&delivery_body, 16_000), now],
            )?;
            record_audit(&tx, &uid, "goal_done", "ok", &goal.title, &gid)?;
            let updated = get_goal_sync(&tx, &uid, &gid)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok((updated, true, Some((format!("目标已完成：{}", goal.title), delivery_body))))
        })
        .await?;

    hub.events.emit(
        user_id,
        "goal",
        json!({"goal_id": view.id, "status": view.status, "action": if marked_done { "done" } else { "waiting" }}),
    );
    if let Some((im_title, im_body)) = notify_msg {
        hub.events
            .emit(user_id, "message", json!({"goal_id": view.id}));
        crate::integrations::im::maybe_notify(hub, user_id, "delivery", &im_title, &im_body).await;
    }
    Ok((view, marked_done))
}

/// Records an arbitrary structured fact (`evidence` / `review` / `note`) on a Goal.
pub async fn record_goal_fact_service(
    hub: &Hub,
    user_id: &str,
    goal_id: &str,
    kind: &str,
    title: &str,
    payload: Value,
) -> Result<GoalView> {
    if !matches!(kind, "evidence" | "review" | "note" | "human") {
        return Err(invalid(
            "fact kind must be evidence, review, note, or human",
        ));
    }
    let clean_title = truncate_bytes(title.trim(), 180);
    if clean_title.is_empty() {
        return Err(invalid("fact title is required"));
    }
    let uid = user_id.to_owned();
    let gid = goal_id.to_owned();
    let k = kind.to_owned();
    let view = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM goals WHERE id = ?1 AND user_id = ?2)",
                params![gid, uid],
                |r| r.get(0),
            )?;
            if !exists {
                return Err(denied());
            }
            let now = now_unix();
            append_fact_in_tx(&tx, &gid, &k, "", &clean_title, &payload, now)?;
            tx.execute(
                "UPDATE goals SET updated_at = ?2 WHERE id = ?1",
                params![gid, now],
            )?;
            let v = get_goal_sync(&tx, &uid, &gid)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok(v)
        })
        .await?;
    hub.events.emit(
        user_id,
        "goal",
        json!({"goal_id": view.id, "status": view.status, "action": "fact_added"}),
    );
    Ok(view)
}

/// Puts an active Goal into `waiting` or `blocked` with an explicit reason and notifies the user.
pub async fn pause_or_block_goal_service(
    hub: &Hub,
    user_id: &str,
    goal_id: &str,
    target_status: &str,
    reason: &str,
) -> Result<GoalView> {
    if !matches!(target_status, "waiting" | "blocked") {
        return Err(invalid("target_status must be waiting or blocked"));
    }
    let clean_reason = truncate_bytes(reason.trim(), 300);
    let uid = user_id.to_owned();
    let gid = goal_id.to_owned();
    let st = target_status.to_owned();
    let view = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let Some(goal) = get_goal_sync(&tx, &uid, &gid)? else {
                return Err(denied());
            };
            if matches!(goal.status.as_str(), "done" | "canceled") {
                return Err(invalid("goal is already finished"));
            }
            let now = now_unix();
            let (wait_r, blk_r) = if st == "waiting" {
                (clean_reason.as_str(), "")
            } else {
                ("", clean_reason.as_str())
            };
            tx.execute(
                "UPDATE goals SET status = ?2, waiting_reason = ?3, block_reason = ?4, updated_at = ?5
                 WHERE id = ?1",
                params![gid, st, wait_r, blk_r, now],
            )?;
            let header = if st == "waiting" {
                format!("**[目标等待确认 · {}]**", goal.title)
            } else {
                format!("**[目标受阻 · {}]**", goal.title)
            };
            let body = format!("{header}\n\n{clean_reason}");
            tx.execute(
                "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                 VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                params![uid, goal.thread_id, truncate_bytes(&body, 16_000), now],
            )?;
            record_audit(&tx, &uid, "goal_pause", &st, &goal.title, &clean_reason)?;
            let updated = get_goal_sync(&tx, &uid, &gid)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok(updated)
        })
        .await?;
    hub.events.emit(
        user_id,
        "goal",
        json!({"goal_id": view.id, "status": view.status}),
    );
    hub.events
        .emit(user_id, "message", json!({"goal_id": view.id}));
    Ok(view)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalActionInput {
    /// `"approve"` | `"resume"` | `"pause"` | `"complete"` | `"cancel"`
    pub action: String,
    #[serde(default)]
    pub note: Option<String>,
}

pub async fn apply_goal_action_service(
    hub: &Hub,
    user_id: &str,
    goal_id: &str,
    action: &str,
    note: Option<&str>,
) -> Result<GoalView> {
    let act = action.trim().to_ascii_lowercase();
    let note_str = truncate_bytes(note.unwrap_or("").trim(), 1000);
    match act.as_str() {
        "complete" => {
            let (view, _) = complete_goal_service(hub, user_id, goal_id, &note_str, true).await?;
            return Ok(view);
        }
        "approve" | "resume" | "pause" | "cancel" => {}
        _ => return Err(invalid("unsupported goal action")),
    }

    let uid = user_id.to_owned();
    let gid = goal_id.to_owned();
    let act_db = act.clone();
    let note_db = note_str.clone();
    let (view, notify_nodes, affected_tasks, should_drive) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = now_unix();
            let Some(goal) = get_goal_sync(&tx, &uid, &gid)? else {
                return Err(denied());
            };
            let mut notify_nodes: Vec<String> = Vec::new();
            let mut affected_tasks: Vec<(String, &'static str)> = Vec::new();
            let mut should_drive = false;

            match act_db.as_str() {
                "approve" | "resume" => {
                    if matches!(goal.status.as_str(), "done" | "canceled") {
                        return Err(invalid("completed or canceled goal cannot be resumed"));
                    }
                    let approved = act_db == "approve";
                    append_fact_in_tx(
                        &tx,
                        &gid,
                        "human",
                        "",
                        if approved { "人工批准继续" } else { "人工恢复/补充指令" },
                        &json!({"approved": approved, "note": note_db}),
                        now,
                    )?;
                    // Grant 2 extra iterations if user explicitly resumes a budget-exhausted blocked goal.
                    let bumped_max = if goal.iterations_used >= goal.max_iterations {
                        (goal.iterations_used + 2).min(MAX_ALLOWED_ITERATIONS)
                    } else {
                        goal.max_iterations
                    };
                    tx.execute(
                        "UPDATE goals
                         SET status = 'active', waiting_reason = '', block_reason = '',
                             max_iterations = ?2, updated_at = ?3
                         WHERE id = ?1",
                        params![gid, bumped_max, now],
                    )?;
                    record_audit(&tx, &uid, "goal_resume", "active", &goal.title, &gid)?;
                    should_drive = true;
                }
                "pause" => {
                    if !matches!(goal.status.as_str(), "active" | "waiting") {
                        return Err(invalid("only active or waiting goals can be paused"));
                    }
                    let reason = if note_db.is_empty() {
                        "已手动暂停".to_owned()
                    } else {
                        note_db
                    };
                    tx.execute(
                        "UPDATE goals SET status = 'waiting', waiting_reason = ?2, updated_at = ?3
                         WHERE id = ?1",
                        params![gid, reason, now],
                    )?;
                    record_audit(&tx, &uid, "goal_pause", "waiting", &goal.title, &gid)?;
                }
                "cancel" => {
                    if matches!(goal.status.as_str(), "done" | "canceled") {
                        return Err(invalid("goal is already finished"));
                    }
                    let mut stmt = tx.prepare(
                        "SELECT t.id, j.node_id
                         FROM tasks t
                         LEFT JOIN node_jobs j ON j.task_id = t.id
                         WHERE t.goal_id = ?1 AND t.status IN ('pending', 'running')",
                    )?;
                    let rows: Vec<(String, Option<String>)> = stmt
                        .query_map([&gid], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    drop(stmt);
                    for (tid, nid) in rows {
                        affected_tasks.push((tid, "canceled"));
                        if let Some(n) = nid {
                            if !notify_nodes.contains(&n) {
                                notify_nodes.push(n);
                            }
                        }
                    }
                    tx.execute(
                        "UPDATE tasks SET status = 'canceled', revision = revision + 1, updated_at = ?2
                         WHERE goal_id = ?1 AND status IN ('pending', 'running')",
                        params![gid, now],
                    )?;
                    tx.execute(
                        "UPDATE node_jobs SET status = 'failed', lease_hash = NULL, lease_until = NULL, updated_at = ?2
                         WHERE task_id IN (SELECT id FROM tasks WHERE goal_id = ?1)
                           AND status IN ('queued', 'running')",
                        params![gid, now],
                    )?;
                    tx.execute(
                        "UPDATE goals SET status = 'canceled', waiting_reason = '', block_reason = '', updated_at = ?2
                         WHERE id = ?1",
                        params![gid, now],
                    )?;
                    record_audit(&tx, &uid, "goal_cancel", "canceled", &goal.title, &gid)?;
                }
                _ => unreachable!(),
            }

            let updated = get_goal_sync(&tx, &uid, &gid)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok((updated, notify_nodes, affected_tasks, should_drive))
        })
        .await?;

    for nid in notify_nodes {
        hub.node_waiters.notify(user_id, &nid);
    }
    hub.events.emit(
        user_id,
        "goal",
        json!({"goal_id": view.id, "status": view.status, "action": act}),
    );
    for (tid, st) in affected_tasks {
        hub.events.emit(
            user_id,
            "task",
            json!({"task_id": tid, "goal_id": view.id, "status": st}),
        );
    }
    if should_drive {
        spawn_goal_driver(hub.clone(), user_id.to_owned(), view.id.clone());
    }
    Ok(view)
}

pub fn spawn_goal_driver(hub: Hub, user_id: String, goal_id: String) {
    tokio::spawn(async move {
        drive_goal_turn(hub, user_id, goal_id).await;
    });
}

fn format_goal_facts_for_prompt(facts: &[GoalFactView]) -> String {
    if facts.is_empty() {
        return "（尚无已采集事实，请先自主取信源或派发首批执行单）".into();
    }
    let mut blocks = Vec::new();
    for f in facts.iter().rev().take(12).rev() {
        if f.kind == "receipt" {
            if let Ok(rec) = serde_json::from_value::<TaskReceipt>(f.payload.clone()) {
                blocks.push(format!(
                    "- [回执 #{id} · {title}]\n{facts}",
                    id = f.id,
                    title = f.title,
                    facts = format_receipt_for_brain(&rec)
                ));
                continue;
            }
        }
        let compact = truncate_bytes(&f.payload.to_string(), 320);
        blocks.push(format!(
            "- [{} #{} · {}] {}",
            f.kind, f.id, f.title, compact
        ));
    }
    truncate_bytes(&blocks.join("\n"), 4800)
}

/// Event-driven autonomous Goal wakeup turn: reads ONLY structured Goal state & facts,
/// checks hard budget guardrails, and lets the Brain dynamically choose the next primitive.
pub async fn drive_goal_turn(hub: Hub, user_id: String, goal_id: String) {
    let gate = hub.user_gate(&user_id);
    let _guard = gate.lock_owned().await;

    let uid_claim = user_id.clone();
    let gid_claim = goal_id.clone();
    let claimed = hub
        .db
        .write(move |conn| -> Result<Option<GoalView>> {
            let tx = conn.transaction()?;
            let Some(goal) = get_goal_sync(&tx, &uid_claim, &gid_claim)? else {
                return Ok(None);
            };
            if goal.status != "active" {
                return Ok(None);
            }
            let now = now_unix();
            if goal.iterations_used >= goal.max_iterations {
                let reason = format!(
                    "已达最大自治轮数上限（{} 轮），等待人工裁决",
                    goal.max_iterations
                );
                tx.execute(
                    "UPDATE goals SET status = 'blocked', block_reason = ?2, waiting_reason = '', updated_at = ?3
                     WHERE id = ?1",
                    params![gid_claim, reason, now],
                )?;
                let body = format!("**[目标受阻 · {}]**\n\n{reason}", goal.title);
                tx.execute(
                    "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                     VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                    params![uid_claim, goal.thread_id, body, now],
                )?;
                tx.commit()?;
                return Ok(None);
            }
            tx.execute(
                "UPDATE goals SET iterations_used = iterations_used + 1, updated_at = ?2 WHERE id = ?1",
                params![gid_claim, now],
            )?;
            let updated = get_goal_sync(&tx, &uid_claim, &gid_claim)?;
            tx.commit()?;
            Ok(updated)
        })
        .await;

    let Ok(Some(goal)) = claimed else {
        return;
    };

    let facts_block = format_goal_facts_for_prompt(&goal.facts);
    let criteria = if goal.done_criteria.is_empty() {
        "（无显式附加条款，需具备可验证的真实客观回执或信源证据）"
    } else {
        goal.done_criteria.as_str()
    };
    let proj_line = if goal.project_name.is_empty() {
        "无绑定代码项目".to_owned()
    } else {
        format!(
            "项目=`{}` | 持久分支=`{}`",
            goal.project_name, goal.artifact_branch
        )
    };
    let instruction = format!(
        "[GOAL_ORCHESTRATION_TURN]\n\
         当前正在自主推进目标「{}」（goal_id=`{}`，风险分级=Tier {}，{}）。\n\
         剩余预算：轮次 {}/{} | 工单 {}/{}。\n\
         目标描述：{}\n\
         完成判据：{}\n\n\
         【已采集的不可篡改结构化事实】\n{}\n\n\
         请基于上述结构化事实，自由选择最合适的下一步原子动作（不拘泥固定流程）：\n\
         1. 需要查代码/写代码/跑校验/独立只读审查 → 调用 `dispatch_node(goal_id=\"{}\", ...)`；\n\
         2. 需要同事提供资料或验收 → 调用 `delegate_colleague(...)` 并用 `manage_goal(action=\"wait_human\", ...)` 说明等待事项；\n\
         3. 遇到高风险拍板或歧义 → 调用 `manage_goal(action=\"wait_human\", goal_id=\"{}\", reason=...)`；\n\
         4. 客观证据已满足完成判据 → 调用 `manage_goal(action=\"complete\", goal_id=\"{}\", summary=...)`。",
        goal.title,
        goal.id,
        goal.risk_tier,
        proj_line,
        goal.iterations_used,
        goal.max_iterations,
        goal.work_orders_used,
        goal.max_work_orders,
        goal.objective,
        criteria,
        facts_block,
        goal.id,
        goal.id,
        goal.id,
    );
    let suffix = "\n\n=== 当前运行模式：Goal 自主推进调度回合 ===\n\
        - 你只负责基于结构化事实做下一步决策并调用原子工具，不要复述长篇原始日志。\n\
        - 严禁空口宣布完成：只有在【已采集的结构化事实】满足完成判据时才调用 `manage_goal(action=\"complete\")`。\n\
        - 如派发节点任务，务必带上 `goal_id` 参数以自动绑定持久分支、项目规范与回流唤醒。";

    let out = crate::brain::run_headless_with_thread(
        &hub,
        &user_id,
        &instruction,
        suffix,
        GOAL_ORCHESTRATOR_TOOLS,
        goal.thread_id.clone(),
    )
    .await;

    // Prevent runaway active loops: if the turn ended without transitioning Goal out of `active`
    // (no work_order dispatched, no wait_human/complete/block called), safely park in `waiting`.
    let uid_chk = user_id.clone();
    let gid_chk = goal_id.clone();
    let reply_text = out
        .as_ref()
        .map(|o| o.reply.trim().to_owned())
        .unwrap_or_default();
    let parked = hub
        .db
        .write(move |conn| -> Result<Option<(String, Option<String>, String)>> {
            let tx = conn.transaction()?;
            let Some(cur) = get_goal_sync(&tx, &uid_chk, &gid_chk)? else {
                return Ok(None);
            };
            if cur.status != "active" {
                return Ok(None);
            }
            let now = now_unix();
            let reason = if let Err(ref err) = out {
                let r = format!("调度回合失败：{}", err.1);
                tx.execute(
                    "UPDATE goals SET status = 'blocked', block_reason = ?2, updated_at = ?3 WHERE id = ?1",
                    params![gid_chk, r, now],
                )?;
                r
            } else {
                let r = if reply_text.is_empty() {
                    "本轮未派发新动作，等待人工确认或补充指示".to_owned()
                } else {
                    truncate_bytes(&reply_text, 240)
                };
                tx.execute(
                    "UPDATE goals SET status = 'waiting', waiting_reason = ?2, updated_at = ?3 WHERE id = ?1",
                    params![gid_chk, r, now],
                )?;
                r
            };
            let msg_body = format!(
                "**[目标暂停 · {}]**\n\n{}",
                cur.title,
                if reply_text.is_empty() { &reason } else { &reply_text }
            );
            tx.execute(
                "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                 VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                params![uid_chk, cur.thread_id, truncate_bytes(&msg_body, 16_000), now],
            )?;
            tx.commit()?;
            Ok(Some((cur.title, cur.thread_id, reason)))
        })
        .await;

    if let Ok(Some(_)) = parked {
        hub.events.emit(
            &user_id,
            "goal",
            json!({"goal_id": goal_id, "action": "parked"}),
        );
        hub.events
            .emit(&user_id, "message", json!({"goal_id": goal_id}));
    }
}

pub async fn list(State(hub): State<Hub>, AuthUser(user): AuthUser) -> Result<Json<Vec<GoalView>>> {
    let uid = user.id;
    let items = hub
        .db
        .read(move |conn| list_goals_sync(conn, &uid, 20))
        .await?;
    Ok(Json(items))
}

pub async fn goal_action(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(goal_id): Path<String>,
    Json(input): Json<GoalActionInput>,
) -> Result<Json<GoalView>> {
    apply_goal_action_service(
        &hub,
        &user.id,
        &goal_id,
        &input.action,
        input.note.as_deref(),
    )
    .await
    .map(Json)
}
