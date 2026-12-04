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
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

pub const DEFAULT_MAX_ITERATIONS: i64 = 6;
pub const MAX_ALLOWED_ITERATIONS: i64 = 12;
pub const DEFAULT_MAX_WORK_ORDERS: i64 = 8;
pub const MAX_ALLOWED_WORK_ORDERS: i64 = 20;

pub const MAX_GOAL_ID_BYTES: usize = 64;
pub const MAX_GOAL_TITLE_BYTES: usize = 160;
pub const MAX_FACT_TITLE_BYTES: usize = 180;
pub const MAX_GOAL_OBJECTIVE_BYTES: usize = 4000;
pub const MAX_GOAL_CRITERIA_BYTES: usize = 2000;
pub const MAX_GOAL_SUMMARY_BYTES: usize = 2000;
pub const MAX_GOAL_REASON_BYTES: usize = 1000;
pub const MAX_GOAL_NOTE_BYTES: usize = 1000;
const MAX_DECISION_OPTION_BYTES: usize = 180;
const MAX_FACT_PAYLOAD_INPUT_BYTES: usize = 65_536;
const DEFAULT_MAX_DAILY_AUTO_GOALS: i64 = 4;
const MAX_ALLOWED_DAILY_AUTO_GOALS: i64 = 20;
const CONSECUTIVE_BLOCKED_CIRCUIT_BREAKER: usize = 2;

fn max_daily_auto_goals() -> i64 {
    std::env::var("AGENCT_MAX_DAILY_AUTO_GOALS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|n| n.clamp(1, MAX_ALLOWED_DAILY_AUTO_GOALS))
        .unwrap_or(DEFAULT_MAX_DAILY_AUTO_GOALS)
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GoalDriverSlot {
    pub claimed_work_orders: Option<i64>,
    pub rerun_after_finish: bool,
}

struct GoalDriveGuard<'a> {
    hub: &'a Hub,
    goal_id: String,
    active: bool,
}

impl<'a> GoalDriveGuard<'a> {
    fn try_acquire(hub: &'a Hub, goal_id: &str, from_wakeup: bool) -> Option<Self> {
        let mut map = hub.goal_drivers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(goal_id) {
            if from_wakeup {
                slot.rerun_after_finish = true;
            }
            return None;
        }
        map.insert(goal_id.to_owned(), GoalDriverSlot::default());
        Some(Self {
            hub,
            goal_id: goal_id.to_owned(),
            active: true,
        })
    }

    fn set_claimed_work_orders(&self, count: i64) {
        let mut map = self
            .hub
            .goal_drivers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(&self.goal_id) {
            slot.claimed_work_orders = Some(count);
        }
    }

    fn request_rerun(&self) {
        if let Some(s) = self
            .hub
            .goal_drivers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.goal_id)
        {
            s.rerun_after_finish = true;
        }
    }

    fn continue_for_pending_wakeup(&mut self) -> bool {
        let mut map = self
            .hub
            .goal_drivers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(&self.goal_id) {
            if slot.rerun_after_finish {
                slot.claimed_work_orders = None;
                slot.rerun_after_finish = false;
                return true;
            }
        }
        map.remove(&self.goal_id);
        self.active = false;
        false
    }
}

impl Drop for GoalDriveGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut map = self
                .hub
                .goal_drivers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&self.goal_id);
        }
    }
}

pub fn validate_goal_id(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.len() <= 4
        || trimmed.len() > MAX_GOAL_ID_BYTES
        || !trimmed.starts_with("gol_")
        || !trimmed[4..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(invalid("invalid goal_id"));
    }
    Ok(trimmed)
}

fn validate_safe_id<'a>(raw: &'a str, err_msg: &'static str) -> Result<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(invalid(err_msg));
    }
    Ok(trimmed)
}

fn validate_text_bounds(
    raw: &str,
    min_bytes: usize,
    max_bytes: usize,
    err_msg: &'static str,
) -> Result<String> {
    if raw
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(invalid(err_msg));
    }
    let trimmed = raw.trim();
    if trimmed.len() < min_bytes || trimmed.len() > max_bytes {
        return Err(invalid(err_msg));
    }
    Ok(trimmed.to_owned())
}

const GOAL_ORCHESTRATOR_TOOLS: &[&str] = &[
    "dispatch_node",
    "fetch_gitlab_commits",
    "delegate_colleague",
    "manage_goal",
    "update_memory",
];

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Optional explicit persistent branch (e.g. `agenct/self-evolve`). Must differ from
    /// the project's `base_branch` so main/master stays isolated. Defaults to `agenct/<goal_id>`.
    #[serde(default)]
    pub target_branch: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub max_iterations: Option<i64>,
    #[serde(default)]
    pub max_work_orders: Option<i64>,
    /// When false, starts in `waiting` until human approves; default `true` (`active`).
    #[serde(default)]
    pub auto_start: Option<bool>,
    /// Internal flag set for headless/cron self-evolution triggers to enforce single-active-per-project,
    /// daily goal budget, and consecutive-blocked circuit breaker.
    #[serde(skip)]
    pub auto_triggered: bool,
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
pub struct GoalDecisionPrompt {
    /// `"start"` | `"decision"` | `"signoff"` | `"paused"` | `"blocked"`
    pub kind: String,
    /// Clear, concise explanation of what the user is being asked to confirm or decide.
    pub prompt: String,
    /// Latest objective context (review conclusion, commit/gates, or latest note) so the user never guesses.
    pub context: String,
    /// Concrete clickable choice buttons (each resumes the Goal with that option recorded as a `human` decision).
    pub options: Vec<String>,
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
    pub pending_decision: Option<GoalDecisionPrompt>,
}

/// Deterministic control-plane outcome when a node task belonging to a Goal finishes.
#[derive(Clone, Debug)]
pub enum GoalTaskTransition {
    /// Quietly transitioned Goal back to `active` so the event-driven wakeup loop picks the next move.
    WakeActive {
        user_id: String,
        goal_id: String,
        goal_title: String,
    },
    /// Hard guardrail tripped (`env`/`auth`/`sandbox`/`timeout`/`stuck`/`merge_conflict` or budget).
    Blocked {
        user_id: String,
        goal_id: String,
        goal_title: String,
        block_reason: String,
    },
    /// Manual task delivery deterministically settled Goal into `done` or `waiting` (`signoff`).
    Settled {
        user_id: String,
        goal_id: String,
        status: String,
        action: &'static str,
        emit_message: bool,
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
         FROM (
             SELECT id, kind, source_id, title, payload_json, created_at
             FROM goal_facts
             WHERE goal_id = ?1
             ORDER BY id DESC
             LIMIT 40
         )
         ORDER BY id ASC",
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

fn has_in_flight_tasks_sync(
    conn: &Connection,
    goal_id: &str,
    exclude_task_id: Option<&str>,
) -> Result<bool> {
    let exists: bool = match exclude_task_id {
        Some(tid) => conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM tasks t
                 JOIN goals g ON g.id = t.goal_id
                 WHERE t.goal_id = ?1 AND t.id != ?2
                   AND t.owner_id = g.user_id AND t.requester_id = g.user_id
                   AND t.status IN ('pending', 'running')
             )",
            params![goal_id, tid],
            |r| r.get(0),
        )?,
        None => conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM tasks t
                 JOIN goals g ON g.id = t.goal_id
                 WHERE t.goal_id = ?1
                   AND t.owner_id = g.user_id AND t.requester_id = g.user_id
                   AND t.status IN ('pending', 'running')
             )",
            params![goal_id],
            |r| r.get(0),
        )?,
    };
    Ok(exists)
}

fn is_waiting_on_node_reason(reason: &str) -> bool {
    let r = reason.trim();
    r.starts_with("等待节点") || r == "人工已交付受阻工单，等待其余并行工单完成"
}

fn is_generic_parked_reply(s: &str) -> bool {
    matches!(
        s.trim(),
        "" | "已更新自主推进目标。"
            | "好的，已处理。"
            | "已更新项目配置。"
            | "已更新工作线程。"
            | "好的，已记录。"
    )
}

fn summarize_recent_goal_context(facts: &[GoalFactView]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for f in facts.iter().rev() {
        if parts.len() >= 2 {
            break;
        }
        match f.kind.as_str() {
            "note" | "evidence" | "review" => {
                if f.payload["decision_kind"].is_string()
                    && f.payload["summary"]
                        .as_str()
                        .is_none_or(|s| s.trim().is_empty())
                {
                    continue;
                }
                let sum = f.payload["summary"].as_str().map(str::trim).unwrap_or("");
                if !sum.is_empty() {
                    parts.push(format!("{}：{}", f.title, truncate_bytes(sum, 260)));
                } else if !f.title.trim().is_empty() {
                    parts.push(f.title.clone());
                }
            }
            "receipt" => {
                let sum = f.payload["summary"].as_str().map(str::trim).unwrap_or("");
                if !sum.is_empty() {
                    parts.push(format!("{}：{}", f.title, truncate_bytes(sum, 220)));
                }
            }
            _ => {}
        }
    }
    parts.reverse();
    truncate_bytes(&parts.join("\n"), 480)
}

fn derive_pending_decision(
    hdr: &GoalHeaderRow,
    facts: &[GoalFactView],
    has_in_flight: bool,
) -> Option<GoalDecisionPrompt> {
    if hdr.status == "blocked" {
        return Some(GoalDecisionPrompt {
            kind: "blocked".into(),
            prompt: if hdr.block_reason.trim().is_empty() {
                "目标触发保护熔断，需要人工排查后恢复".into()
            } else {
                hdr.block_reason.clone()
            },
            context: summarize_recent_goal_context(facts),
            options: Vec::new(),
        });
    }
    if hdr.status != "waiting" {
        return None;
    }
    // Waiting on an active in-flight node task is NOT a human decision point; if no in-flight
    // task remains, surface a recovery prompt so the Goal never hangs without action buttons.
    if is_waiting_on_node_reason(&hdr.waiting_reason) {
        if has_in_flight {
            return None;
        }
        return Some(GoalDecisionPrompt {
            kind: "blocked".into(),
            prompt: "关联执行工单已中断或结束，请查看最新事实后恢复推进".into(),
            context: summarize_recent_goal_context(facts),
            options: Vec::new(),
        });
    }

    // Look for the latest structured decision/signoff fact emitted AFTER the last human/work_order turn.
    let mut active_decision_fact: Option<&GoalFactView> = None;
    for f in facts.iter().rev() {
        if matches!(f.kind.as_str(), "human" | "work_order") {
            break;
        }
        if f.payload["decision_kind"].as_str().is_some() {
            active_decision_fact = Some(f);
            break;
        }
    }

    let context = summarize_recent_goal_context(facts);
    if let Some(df) = active_decision_fact {
        let kind = df.payload["decision_kind"]
            .as_str()
            .unwrap_or("decision")
            .to_owned();
        let prompt = df.payload["prompt"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| hdr.waiting_reason.clone());
        let options: Vec<String> = df.payload["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let ctx_override = df.payload["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_bytes(s, 480))
            .unwrap_or(context);
        return Some(GoalDecisionPrompt {
            kind,
            prompt,
            context: ctx_override,
            options,
        });
    }

    if hdr.work_orders_used == 0 && facts.is_empty() {
        return Some(GoalDecisionPrompt {
            kind: "start".into(),
            prompt: "目标已就绪，等待你确认后开始自主推进".into(),
            context: truncate_bytes(&hdr.objective, 360),
            options: Vec::new(),
        });
    }

    let prompt = if is_generic_parked_reply(&hdr.waiting_reason) {
        "目标当前处于暂停状态，请查看下方最新进展并决定继续推进或确认完成".into()
    } else {
        hdr.waiting_reason.clone()
    };
    Some(GoalDecisionPrompt {
        kind: "paused".into(),
        prompt,
        context,
        options: Vec::new(),
    })
}

fn build_goal_view(hdr: GoalHeaderRow, facts: Vec<GoalFactView>, has_in_flight: bool) -> GoalView {
    let pending_decision = derive_pending_decision(&hdr, &facts, has_in_flight);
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
        pending_decision,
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
    let Ok(gid) = validate_goal_id(goal_id) else {
        return Ok(None);
    };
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
            params![gid, user_id],
            header_from_row,
        )
        .optional()?;
    let Some(hdr) = row else {
        return Ok(None);
    };
    let facts = load_goal_facts_sync(conn, &hdr.id)?;
    let has_in_flight = has_in_flight_tasks_sync(conn, &hdr.id, None)?;
    Ok(Some(build_goal_view(hdr, facts, has_in_flight)))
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
        let has_in_flight = has_in_flight_tasks_sync(conn, &hdr.id, None)?;
        out.push(build_goal_view(hdr, facts, has_in_flight));
    }
    Ok(out)
}

pub fn append_fact_in_tx(
    conn: &Connection,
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
    conn.execute(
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

/// Returns `(holds_active_slot, was_refunded)` for `(goal_id, task_id)` based on `goal_facts`.
fn task_budget_state_sync(conn: &Connection, gid: &str, tid: &str) -> Result<(bool, bool)> {
    let row: Option<(String, bool)> = conn
        .query_row(
            "SELECT kind, instr(payload_json, '\"budget_refunded\":true') > 0
             FROM goal_facts WHERE goal_id = ?1 AND source_id = ?2
               AND (kind = 'work_order' OR instr(payload_json, '\"budget_refunded\":true') > 0)
             ORDER BY id DESC LIMIT 1",
            params![gid, tid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((_, true)) => (false, true),
        Some((k, false)) if k == "work_order" => (true, false),
        _ => (false, false),
    })
}

fn emit_canceled_goal_tasks(
    hub: &Hub,
    uid: &str,
    gid: &str,
    nodes: Vec<String>,
    tasks: Vec<String>,
) {
    for nid in nodes {
        hub.node_waiters.notify(uid, &nid);
    }
    for tid in tasks {
        hub.events.emit(
            uid,
            "task",
            json!({"task_id": tid, "goal_id": gid, "status": "canceled"}),
        );
    }
}

fn invalidate_goal_task_approvals_sync(
    conn: &Connection,
    goal_id: &str,
    user_id: &str,
    now: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE elevate_approvals
         SET used_at = ?3
         WHERE used_at IS NULL
           AND task_id IN (
               SELECT id FROM tasks
               WHERE goal_id = ?1 AND owner_id = ?2 AND requester_id = ?2
           )",
        params![goal_id, user_id, now],
    )?;
    Ok(())
}

async fn reap_goal_tasks_before_action(hub: &Hub, user_id: &str, goal_id: &str) -> Result<()> {
    let uid = user_id.to_owned();
    let gid = goal_id.to_owned();
    let reaped = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let out = crate::nodes::reap_expired_goal_tasks_sync(
                &tx,
                &uid,
                &gid,
                None,
                false,
                now_unix(),
            )?;
            if !out.is_empty() {
                tx.commit()?;
            }
            Ok(out)
        })
        .await?;
    if !reaped.is_empty() {
        crate::nodes::emit_failed_tasks(hub, reaped);
    }
    Ok(())
}

fn cancel_goal_inflight_tasks_in_tx(
    tx: &Transaction<'_>,
    goal_id: &str,
    reason: &str,
    now: i64,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut stmt = tx.prepare(
        "SELECT t.id, t.title, j.node_id
         FROM tasks t
         JOIN goals g ON g.id = t.goal_id
         LEFT JOIN node_jobs j ON j.task_id = t.id
         WHERE t.goal_id = ?1
           AND t.owner_id = g.user_id AND t.requester_id = g.user_id
           AND t.status IN ('pending', 'running')",
    )?;
    let rows: Vec<(String, String, Option<String>)> = stmt
        .query_map([goal_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let (mut notify_nodes, mut canceled_tasks) = (Vec::new(), Vec::new());
    if rows.is_empty() {
        return Ok((notify_nodes, canceled_tasks));
    }
    let clean_reason = truncate_bytes(reason.trim(), 240);
    let mut refunded_slots: i64 = 0;
    for (tid, task_title, nid) in rows {
        let changed = tx.execute(
            "UPDATE tasks SET status = 'canceled', result = COALESCE(NULLIF(result, ''), ?2),
                 revision = MIN(MAX(revision, 0), 9223372036854775806) + 1, updated_at = ?3
             WHERE id = ?1 AND status IN ('pending', 'running')",
            params![tid, clean_reason, now],
        )?;
        if changed == 0 {
            continue;
        }
        tx.execute(
            "UPDATE node_jobs SET status = 'failed', lease_hash = NULL, lease_until = NULL, stage = 'canceled', updated_at = ?2
             WHERE task_id = ?1 AND status IN ('queued', 'running')",
            params![tid, now],
        )?;
        tx.execute(
            "UPDATE elevate_approvals SET used_at = ?2 WHERE task_id = ?1 AND used_at IS NULL",
            params![tid, now],
        )?;
        let (holds_slot, _) = task_budget_state_sync(tx, goal_id, &tid)?;
        if holds_slot {
            refunded_slots = refunded_slots.saturating_add(1);
        }
        let payload = json!({"outcome": "failed", "failure_kind": "canceled", "canceled": true, "budget_refunded": holds_slot, "summary": clean_reason});
        append_fact_in_tx(tx, goal_id, "receipt", &tid, &task_title, &payload, now)?;
        canceled_tasks.push(tid);
        if let Some(n) = nid.filter(|n| !notify_nodes.contains(n)) {
            notify_nodes.push(n);
        }
    }
    if refunded_slots > 0 {
        tx.execute(
            "UPDATE goals SET work_orders_used = MAX(work_orders_used - ?2, 0), updated_at = ?3 WHERE id = ?1",
            params![goal_id, refunded_slots, now],
        )?;
    }
    Ok((notify_nodes, canceled_tasks))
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

struct PreparedWorkOrderGoal {
    goal_id: String,
    project_id: Option<String>,
    artifact_branch: String,
    thread_id: Option<String>,
    max_iterations: i64,
    iterations_used: i64,
    max_work_orders: i64,
    work_orders_used: i64,
}

/// Shared single-track preflight for work-order dispatch and manual task retry/elevation:
/// reaps expired/orphaned sibling tasks FIRST (atomically refunding `work_orders_used` via
/// `MAX(work_orders_used - 1, 0)`) and only then reads fresh Goal counters inside the same tx.
fn prepare_goal_work_order_slot_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    goal_id: &str,
    task_id: &str,
    terminal_err_msg: &'static str,
    require_active: bool,
    now: i64,
) -> Result<PreparedWorkOrderGoal> {
    let pre_status: Option<String> = tx
        .query_row(
            "SELECT status FROM goals WHERE id = ?1 AND user_id = ?2",
            params![goal_id, user_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(st0) = pre_status else {
        return Err(denied());
    };
    if matches!(st0.as_str(), "done" | "canceled") {
        return Err(invalid(terminal_err_msg));
    }
    if require_active && st0 != "active" {
        return Err(invalid(
            "goal must be active before dispatching a work order",
        ));
    }

    let _ =
        crate::nodes::reap_expired_goal_tasks_sync(tx, user_id, goal_id, Some(task_id), true, now)?;
    if has_in_flight_tasks_sync(tx, goal_id, Some(task_id))? {
        return Err(invalid("goal already has an in-flight work order"));
    }

    tx.query_row(
        "SELECT project_id, artifact_branch, thread_id,
                max_iterations, iterations_used, max_work_orders, work_orders_used
         FROM goals WHERE id = ?1 AND user_id = ?2",
        params![goal_id, user_id],
        |r| {
            Ok(PreparedWorkOrderGoal {
                goal_id: goal_id.to_owned(),
                project_id: r.get(0)?,
                artifact_branch: r.get(1)?,
                thread_id: r.get(2)?,
                max_iterations: r.get(3)?,
                iterations_used: r.get(4)?,
                max_work_orders: r.get(5)?,
                work_orders_used: r.get(6)?,
            })
        },
    )
    .optional()?
    .ok_or_else(denied)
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
    let uid = validate_safe_id(user_id, "invalid user_id")?;
    let gid = validate_goal_id(goal_id)?;
    let tid = validate_safe_id(task_id, "invalid task_id")?;
    let clean_task_title = validate_text_bounds(
        task_title,
        1,
        MAX_GOAL_TITLE_BYTES,
        "task title must be 1..160 safe bytes",
    )?;
    let g = prepare_goal_work_order_slot_in_tx(
        tx,
        uid,
        gid,
        tid,
        "cannot dispatch work on a completed or canceled goal",
        true,
        now,
    )?;
    if g.iterations_used > g.max_iterations {
        let reason = format!("已超出最大自主迭代预算（{} 轮）", g.max_iterations);
        tx.execute(
            "UPDATE goals
             SET status = 'blocked', block_reason = ?3, waiting_reason = '', updated_at = ?4
             WHERE id = ?1 AND user_id = ?2 AND status = 'active'",
            params![gid, uid, reason, now],
        )?;
        record_audit(
            tx,
            uid,
            "goal_blocked",
            "blocked",
            "迭代预算越界",
            &format!("goal={gid} max_iterations={}", g.max_iterations),
        )?;
        return Ok(GoalBindOutcome::BudgetExhausted { reason });
    }
    if g.work_orders_used.max(0) >= g.max_work_orders {
        let reason = format!("已达最大工单预算上限（{} 单）", g.max_work_orders);
        tx.execute(
            "UPDATE goals
             SET status = 'blocked', block_reason = ?3, waiting_reason = '', updated_at = ?4
             WHERE id = ?1 AND user_id = ?2 AND status = 'active'",
            params![gid, uid, reason, now],
        )?;
        record_audit(
            tx,
            uid,
            "goal_blocked",
            "blocked",
            "工单预算耗尽",
            &format!("goal={gid} max_work_orders={}", g.max_work_orders),
        )?;
        return Ok(GoalBindOutcome::BudgetExhausted { reason });
    }
    let wait_reason = format!("等待节点执行：{}", truncate_bytes(&clean_task_title, 120));
    let changed = tx.execute(
        "UPDATE goals
         SET status = 'waiting', waiting_reason = ?3, block_reason = '',
             work_orders_used = MAX(work_orders_used, 0) + 1, updated_at = ?4
         WHERE id = ?1 AND user_id = ?2 AND status = 'active'
           AND MAX(work_orders_used, 0) < max_work_orders",
        params![gid, uid, wait_reason, now],
    )?;
    if changed != 1 {
        return Err(invalid("goal state changed concurrently"));
    }
    append_fact_in_tx(
        tx,
        gid,
        "work_order",
        tid,
        &clean_task_title,
        &json!({"task_id": tid, "branch": g.artifact_branch}),
        now,
    )?;
    Ok(GoalBindOutcome::Bound {
        project_id: g.project_id,
        artifact_branch: g.artifact_branch,
        thread_id: g.thread_id,
    })
}

/// Moves a Goal back to `waiting` when one of its child tasks is manually retried/elevated,
/// rejecting terminal Goals / concurrent sibling tasks and restoring refunded work-order budget without double-charging.
pub fn mark_goal_waiting_for_task_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    now: i64,
) -> Result<Option<String>> {
    let row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT g.id, t.title, g.user_id
             FROM tasks t JOIN goals g ON g.id = t.goal_id
             WHERE t.id = ?1 AND t.owner_id = ?2 AND t.requester_id = ?2 AND g.user_id = ?2",
            params![task_id, user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((goal_id, task_title, goal_uid)) = row else {
        return Ok(None);
    };
    let g = prepare_goal_work_order_slot_in_tx(
        tx,
        &goal_uid,
        &goal_id,
        task_id,
        "cannot retry or elevate a work order on a completed or canceled goal",
        false,
        now,
    )?;
    let (holds_slot, was_refunded) = task_budget_state_sync(tx, &g.goal_id, task_id)?;
    let slot_delta = i64::from(!holds_slot && was_refunded);
    if slot_delta > 0 && g.work_orders_used.max(0) >= g.max_work_orders {
        return Err(invalid(
            "已达最大工单预算上限，请先恢复或扩容目标预算后再重试工单",
        ));
    }
    let changed = tx.execute(
        "UPDATE goals
         SET status = 'waiting', waiting_reason = '等待节点重试完成', block_reason = '',
             work_orders_used = MAX(work_orders_used, 0) + ?3, updated_at = ?4
         WHERE id = ?1 AND user_id = ?2
           AND status IN ('blocked', 'waiting', 'active')
           AND (?3 = 0 OR MAX(work_orders_used, 0) < max_work_orders)",
        params![g.goal_id, goal_uid, slot_delta, now],
    )?;
    if changed == 1 && slot_delta > 0 {
        let payload = json!({"task_id": task_id, "retried": true});
        append_fact_in_tx(
            tx,
            &g.goal_id,
            "work_order",
            task_id,
            &task_title,
            &payload,
            now,
        )?;
    }
    Ok((changed > 0).then_some(g.goal_id))
}

/// Creates a new Goal in the 4-state Kernel.
/// Automatically assigns a persistent `artifact_branch` (`agenct/<goal_id>`) when bound to a Project.
pub async fn create_goal_service(
    hub: &Hub,
    user_id: &str,
    input: CreateGoalInput,
) -> Result<GoalView> {
    let uid = validate_safe_id(user_id, "invalid user_id")?.to_owned();
    let title = validate_text_bounds(
        &input.title,
        1,
        MAX_GOAL_TITLE_BYTES,
        "goal title must be 1..160 safe bytes",
    )?;
    let objective = validate_text_bounds(
        &input.objective,
        1,
        MAX_GOAL_OBJECTIVE_BYTES,
        "goal objective must be 1..4000 safe bytes",
    )?;
    let done_criteria = validate_text_bounds(
        input.done_criteria.as_deref().unwrap_or(""),
        0,
        MAX_GOAL_CRITERIA_BYTES,
        "done_criteria must be <=2000 safe bytes",
    )?;
    let risk_tier = input.risk_tier.unwrap_or(1);
    if !(0..=2).contains(&risk_tier) {
        return Err(invalid("risk_tier must be 0, 1, or 2"));
    }
    let max_iterations = match input.max_iterations {
        Some(v) if v < 1 => return Err(invalid("max_iterations must be at least 1")),
        Some(v) => v.min(MAX_ALLOWED_ITERATIONS),
        None => DEFAULT_MAX_ITERATIONS,
    };
    let max_work_orders = match input.max_work_orders {
        Some(v) if v < 1 => return Err(invalid("max_work_orders must be at least 1")),
        Some(v) => v.min(MAX_ALLOWED_WORK_ORDERS),
        None => DEFAULT_MAX_WORK_ORDERS,
    };
    let auto_start = input.auto_start.unwrap_or(true);
    let auto_triggered = input.auto_triggered;
    let project_query = match input
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => Some(validate_text_bounds(
            p,
            1,
            128,
            "invalid project reference",
        )?),
        None => None,
    };
    let explicit_target_branch = match input
        .target_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(b) => Some(crate::projects::normalize_branch_name(b)?),
        None => None,
    };
    if explicit_target_branch.is_some() && project_query.is_none() {
        return Err(invalid("target_branch requires a bound project"));
    }
    let requested_thread = match input.thread_id.as_deref().map(str::trim).filter(|s| {
        !s.is_empty() && !s.eq_ignore_ascii_case("new") && !s.eq_ignore_ascii_case("none")
    }) {
        Some(tid) => Some(validate_safe_id(tid, "invalid thread_id")?.to_owned()),
        None => None,
    };

    let daily_auto_cap = max_daily_auto_goals();
    let view = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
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

            if let (Some(proj), Some(tb)) =
                (resolved_project.as_ref(), explicit_target_branch.as_deref())
            {
                if tb.eq_ignore_ascii_case(proj.base_branch.trim()) {
                    return Err(invalid(
                        "target_branch must differ from project base_branch to keep main branch isolated",
                    ));
                }
            }

            if auto_triggered {
                let since = now - 86_400;
                let created_last_24h: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM goals
                     WHERE user_id = ?1 AND status != 'canceled' AND created_at >= ?2",
                    params![uid, since],
                    |r| r.get(0),
                )?;
                if created_last_24h >= daily_auto_cap {
                    return Err(invalid(
                        "daily autonomous goal budget reached; pausing until next window",
                    ));
                }
                if let Some(proj) = resolved_project.as_ref() {
                    let active_exists: bool = tx.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM goals
                             WHERE user_id = ?1 AND project_id = ?2 AND status IN ('active', 'waiting')
                         )",
                        params![uid, proj.id],
                        |r| r.get(0),
                    )?;
                    if active_exists {
                        return Err(invalid(
                            "project already has an active or waiting goal; skip concurrent auto-creation",
                        ));
                    }
                    let mut recent_stmt = tx.prepare(
                        "SELECT status FROM goals
                         WHERE user_id = ?1 AND project_id = ?2 AND status != 'canceled'
                         ORDER BY updated_at DESC, created_at DESC
                         LIMIT ?3",
                    )?;
                    let recent_statuses: Vec<String> = recent_stmt
                        .query_map(
                            params![uid, proj.id, CONSECUTIVE_BLOCKED_CIRCUIT_BREAKER as i64],
                            |r| r.get(0),
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    if recent_statuses.len() == CONSECUTIVE_BLOCKED_CIRCUIT_BREAKER
                        && recent_statuses.iter().all(|s| s == "blocked")
                    {
                        return Err(invalid(
                            "consecutive blocked goals tripped self-evolution circuit breaker",
                        ));
                    }
                }
            }

            let goal_id = format!("gol_{}", &Uuid::new_v4().simple().to_string()[..10]);
            let artifact_branch = if resolved_project.is_some() {
                explicit_target_branch.unwrap_or_else(|| format!("agenct/{goal_id}"))
            } else {
                String::new()
            };

            if let Some(proj) = resolved_project.as_ref() {
                if !artifact_branch.is_empty() {
                    let branch_busy: bool = tx.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM goals
                             WHERE user_id = ?1 AND project_id = ?2 AND artifact_branch = ?3
                               AND status IN ('active', 'waiting')
                         )",
                        params![uid, proj.id, artifact_branch],
                        |r| r.get(0),
                    )?;
                    if branch_busy {
                        return Err(invalid(
                            "target_branch already has an active or waiting goal",
                        ));
                    }
                }
            }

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
/// - `env` / `auth` / `sandbox` / `stuck` / `merge_conflict` failures NEVER trigger
///   autonomous self-heal retries — they immediately trip `status = 'blocked'`.
/// - A single `timeout` failure wakes the Goal once so the brain can resume from the preserved
///   checkpoint (or split the task); two consecutive `timeout` receipts trip `status = 'blocked'`.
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
    finish_goal_task_in_tx(
        tx,
        user_id,
        task_id,
        task_title,
        final_status,
        receipt,
        result_content,
        false,
        now,
    )
}

/// Returns `Some((goal_status, needs_manual_convergence))` when `task_id` is bound to caller's Goal.
pub fn goal_delivery_state_sync(
    conn: &Connection,
    owner_id: &str,
    task_id: &str,
) -> Result<Option<(String, bool)>> {
    let Some((gid, st, wait_reason)): Option<(String, String, String)> = conn
        .query_row(
            "SELECT g.id, g.status, g.waiting_reason
             FROM tasks t JOIN goals g ON g.id = t.goal_id
             WHERE t.id = ?1 AND t.owner_id = ?2 AND t.requester_id = ?2 AND g.user_id = ?2",
            params![task_id, owner_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    if matches!(st.as_str(), "done" | "canceled") {
        return Ok(Some((st, false)));
    }
    if st == "blocked"
        || (st == "waiting"
            && is_waiting_on_node_reason(&wait_reason)
            && !has_in_flight_tasks_sync(conn, &gid, Some(task_id))?)
    {
        return Ok(Some((st, true)));
    }
    let has_ok: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_facts WHERE goal_id=?1 AND source_id=?2 AND kind='receipt' AND instr(payload_json,'\"outcome\":\"ok\"')>0 AND instr(payload_json,'\"budget_refunded\":true')=0)",
        params![gid, task_id],
        |r| r.get(0),
    )?;
    Ok(Some((st, !has_ok)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_goal_task_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    task_title: &str,
    final_status: &str,
    receipt: Option<&TaskReceipt>,
    result_content: &str,
    manual_deliver: bool,
    now: i64,
) -> Result<Option<GoalTaskTransition>> {
    let Some((goal_id, goal_uid)) = tx
        .query_row(
            "SELECT g.id, g.user_id FROM tasks t JOIN goals g ON g.id = t.goal_id
             WHERE t.id = ?1 AND t.owner_id = ?2 AND t.requester_id = ?2 AND g.user_id = ?2",
            params![task_id, user_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let user_id = goal_uid.as_str();

    let reaped_siblings = crate::nodes::reap_expired_goal_tasks_sync(
        tx,
        user_id,
        &goal_id,
        Some(task_id),
        manual_deliver,
        now,
    )?;

    struct GoalStateRow {
        title: String,
        status: String,
        risk_tier: i64,
        thread_id: Option<String>,
        max_iterations: i64,
        iterations_used: i64,
        max_work_orders: i64,
        work_orders_used: i64,
    }
    let Some(goal) = tx
        .query_row(
            "SELECT title, status, risk_tier, thread_id, max_iterations, iterations_used, max_work_orders, work_orders_used
             FROM goals WHERE id = ?1 AND user_id = ?2",
            params![goal_id, user_id],
            |r| {
                Ok(GoalStateRow {
                    title: r.get(0)?,
                    status: r.get(1)?,
                    risk_tier: r.get(2)?,
                    thread_id: r.get(3)?,
                    max_iterations: r.get(4)?,
                    iterations_used: r.get(5)?,
                    max_work_orders: r.get(6)?,
                    work_orders_used: r.get(7)?,
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    if matches!(goal.status.as_str(), "done" | "canceled") {
        return Ok(None);
    }

    if manual_deliver {
        let (holds_slot, was_refunded) = task_budget_state_sync(tx, &goal_id, task_id)?;
        if !holds_slot && was_refunded {
            let changed = tx.execute(
                "UPDATE goals
                 SET work_orders_used = MAX(work_orders_used, 0) + 1,
                     max_work_orders = MIN(MAX(max_work_orders, MAX(work_orders_used, 0) + 1), ?3),
                     updated_at = ?4
                 WHERE id = ?1 AND user_id = ?2
                   AND MAX(work_orders_used, 0) < ?3",
                params![goal_id, user_id, MAX_ALLOWED_WORK_ORDERS, now],
            )?;
            if changed == 1 {
                append_fact_in_tx(
                    tx,
                    &goal_id,
                    "work_order",
                    task_id,
                    task_title,
                    &json!({"task_id": task_id, "manual_deliver": true}),
                    now,
                )?;
            }
        }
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
        let consecutive_timeout = if fk == "timeout" {
            let mut stmt = tx.prepare(
                "SELECT payload_json FROM goal_facts
                 WHERE goal_id = ?1 AND kind = 'receipt'
                 ORDER BY id DESC LIMIT 2",
            )?;
            let recent_receipts: Vec<String> = stmt
                .query_map([&goal_id], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            recent_receipts.len() >= 2
                && recent_receipts.iter().all(|raw| {
                    serde_json::from_str::<Value>(raw)
                        .ok()
                        .and_then(|v| v["failure_kind"].as_str().map(|s| s == "timeout"))
                        .unwrap_or(false)
                })
        } else {
            false
        };
        let non_recoverable = matches!(fk, "env" | "auth" | "sandbox" | "stuck" | "merge_conflict")
            || consecutive_timeout;
        let iter_exhausted = goal.iterations_used >= goal.max_iterations;
        let wo_exhausted = goal.work_orders_used >= goal.max_work_orders;
        if non_recoverable || iter_exhausted || wo_exhausted {
            let reason = if consecutive_timeout {
                let detail = receipt
                    .map(|r| r.summary.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(task_title);
                format!(
                    "连续 2 次执行超时（timeout）：{}",
                    truncate_bytes(detail, 180)
                )
            } else if non_recoverable {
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
            } else if iter_exhausted {
                format!(
                    "已达最大自主迭代预算（{} 轮），等待人工介入",
                    goal.max_iterations
                )
            } else {
                format!(
                    "工单失败且已达最大工单预算上限（{} 单），等待人工介入",
                    goal.max_work_orders
                )
            };
            tx.execute(
                "UPDATE goals SET status = 'blocked', block_reason = ?3, waiting_reason = '', updated_at = ?4
                 WHERE id = ?1 AND user_id = ?2 AND status NOT IN ('done', 'canceled')",
                params![goal_id, user_id, reason, now],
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
                user_id: goal_uid,
                goal_id,
                goal_title: goal.title,
                block_reason: reason,
            }));
        }
    }

    if !manual_deliver && goal.status == "blocked" {
        tx.execute(
            "UPDATE goals SET updated_at = ?3 WHERE id = ?1 AND user_id = ?2 AND status = 'blocked'",
            params![goal_id, user_id, now],
        )?;
        if let Some((_, _, blk_reason)) = reaped_siblings
            .into_iter()
            .find_map(|item| item.blocked_goal)
        {
            return Ok(Some(GoalTaskTransition::Blocked {
                user_id: goal_uid,
                goal_id,
                goal_title: goal.title,
                block_reason: blk_reason,
            }));
        }
        return Ok(None);
    }

    if !manual_deliver && goal.iterations_used >= goal.max_iterations {
        let reason = format!(
            "已达最大自主迭代预算（{} 轮），等待人工确认或续跑",
            goal.max_iterations
        );
        tx.execute(
            "UPDATE goals SET status = 'blocked', block_reason = ?3, waiting_reason = '', updated_at = ?4
             WHERE id = ?1 AND user_id = ?2 AND status IN ('active', 'waiting')",
            params![goal_id, user_id, reason, now],
        )?;
        record_audit(
            tx,
            user_id,
            "goal_blocked",
            "blocked",
            &goal.title,
            &format!(
                "goal={goal_id} max_iterations={} from_task={task_id}",
                goal.max_iterations
            ),
        )?;
        return Ok(Some(GoalTaskTransition::Blocked {
            user_id: goal_uid,
            goal_id,
            goal_title: goal.title,
            block_reason: reason,
        }));
    }

    if has_in_flight_tasks_sync(tx, &goal_id, Some(task_id))? {
        if manual_deliver && goal.status == "blocked" {
            tx.execute(
                "UPDATE goals SET status = 'waiting', waiting_reason = '人工已交付受阻工单，等待其余并行工单完成',
                     block_reason = '', updated_at = ?3
                 WHERE id = ?1 AND user_id = ?2 AND status = 'blocked'",
                params![goal_id, user_id, now],
            )?;
            return Ok(Some(GoalTaskTransition::Settled {
                user_id: goal_uid,
                goal_id,
                status: "waiting".into(),
                action: "waiting",
                emit_message: false,
            }));
        }
        tx.execute(
            "UPDATE goals SET updated_at = ?3 WHERE id = ?1 AND user_id = ?2 AND status IN ('active', 'waiting')",
            params![goal_id, user_id, now],
        )?;
        return Ok(None);
    }

    if manual_deliver && goal.iterations_used >= MAX_ALLOWED_ITERATIONS {
        let sum = truncate_bytes(result_content.trim(), MAX_GOAL_SUMMARY_BYTES);
        let is_t2 = goal.risk_tier == 2;
        let st = if is_t2 { "waiting" } else { "done" };
        let wait_msg = if is_t2 {
            "高风险目标（Tier 2）已由人工交付工单结果，等待最终确认签收"
        } else {
            ""
        };
        let f_json = if is_t2 {
            json!({"decision_kind": "signoff", "prompt": wait_msg, "summary": sum})
        } else {
            json!({"summary": sum})
        };
        let f_title = if is_t2 {
            "待最终确认摘要"
        } else {
            "最终交付结论"
        };
        append_fact_in_tx(tx, &goal_id, "note", "", f_title, &f_json, now)?;
        tx.execute(
            "UPDATE goals SET status=?3, waiting_reason=?4, block_reason='', updated_at=?5 WHERE id=?1 AND user_id=?2",
            params![goal_id, user_id, st, wait_msg, now],
        )?;
        if st == "done" {
            invalidate_goal_task_approvals_sync(tx, &goal_id, user_id, now)?;
        }
        let msg = if is_t2 {
            format!(
                "**[目标待最终确认 · {}]**\n\n{sum}\n\n> {wait_msg}。",
                goal.title
            )
        } else {
            format!("**[目标已完成 · {}]**\n\n{sum}", goal.title)
        };
        tx.execute(
            "INSERT INTO messages(user_id, thread_id, role, content, status, created_at) VALUES (?1,?2,'assistant',?3,'complete',?4)",
            params![user_id, goal.thread_id, truncate_bytes(&msg, 16_000), now],
        )?;
        let (aud_act, aud_st) = if is_t2 {
            ("goal_wait_signoff", "waiting")
        } else {
            ("goal_done", "ok")
        };
        record_audit(tx, user_id, aud_act, aud_st, &goal.title, &goal_id)?;
        return Ok(Some(GoalTaskTransition::Settled {
            user_id: goal_uid,
            goal_id,
            status: st.into(),
            action: st,
            emit_message: true,
        }));
    }

    let next_max_iter = if manual_deliver && goal.iterations_used >= goal.max_iterations {
        goal.iterations_used
            .max(0)
            .saturating_add(1)
            .min(MAX_ALLOWED_ITERATIONS)
    } else {
        goal.max_iterations
    };
    let changed = tx.execute(
        "UPDATE goals SET status = 'active', waiting_reason = '', block_reason = '', max_iterations = ?3, updated_at = ?4
         WHERE id = ?1 AND user_id = ?2 AND (?5 = 1 OR status IN ('active', 'waiting'))
           AND status IN ('active', 'waiting', 'blocked')",
        params![goal_id, user_id, next_max_iter, now, i64::from(manual_deliver)],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let st_label = if manual_deliver {
        "manual_deliver"
    } else {
        final_status
    };
    record_audit(
        tx,
        user_id,
        "goal_wakeup",
        "active",
        &goal.title,
        &format!("goal={goal_id} from_task={task_id} status={st_label}"),
    )?;
    Ok(Some(GoalTaskTransition::WakeActive {
        user_id: goal_uid,
        goal_id,
        goal_title: goal.title,
    }))
}

pub(crate) fn abort_goal_task_with_mode_sync(
    conn: &Connection,
    caller_user_id: Option<&str>,
    task_id: &str,
    failure_kind: &str,
    reason: &str,
    transition_goal: bool,
    now: i64,
) -> Result<Option<(String, String, String)>> {
    let row: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT g.id, g.user_id, g.title, g.status, t.title
             FROM tasks t JOIN goals g ON g.id = t.goal_id
             WHERE t.id = ?1 AND t.owner_id = g.user_id AND t.requester_id = g.user_id
               AND (?2 IS NULL OR g.user_id = ?2)",
            params![task_id, caller_user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((goal_id, goal_uid, goal_title, goal_status, task_title)) = row else {
        return Ok(None);
    };
    if matches!(goal_status.as_str(), "done" | "canceled") {
        return Ok(None);
    }
    let clean_reason = truncate_bytes(reason.trim(), 240);
    let (holds_slot, was_refunded) = task_budget_state_sync(conn, &goal_id, task_id)?;
    let already_aborted: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM goal_facts
             WHERE goal_id = ?1 AND source_id = ?2 AND kind = 'receipt'
               AND (instr(payload_json, '\"interrupted\":true') > 0 OR instr(payload_json, '\"canceled\":true') > 0)
               AND id > COALESCE(
                   (SELECT MAX(id) FROM goal_facts WHERE goal_id = ?1 AND source_id = ?2 AND kind = 'work_order'),
                   0
               )
         )",
        params![goal_id, task_id],
        |r| r.get(0),
    )?;
    if !was_refunded && !already_aborted {
        if holds_slot {
            conn.execute(
                "UPDATE goals SET work_orders_used = MAX(work_orders_used - 1, 0), updated_at = ?2 WHERE id = ?1",
                params![goal_id, now],
            )?;
        }
        let payload = json!({
            "outcome": "failed",
            "failure_kind": failure_kind,
            "canceled": failure_kind == "canceled",
            "interrupted": failure_kind != "canceled",
            "budget_refunded": holds_slot,
            "summary": clean_reason,
        });
        append_fact_in_tx(
            conn,
            &goal_id,
            "receipt",
            task_id,
            &task_title,
            &payload,
            now,
        )?;
    }
    if !transition_goal || has_in_flight_tasks_sync(conn, &goal_id, Some(task_id))? {
        return Ok(None);
    }
    let changed = conn.execute(
        "UPDATE goals SET status = 'blocked', block_reason = ?3, waiting_reason = '', updated_at = ?4
         WHERE id = ?1 AND user_id = ?2 AND status IN ('active', 'waiting')",
        params![goal_id, goal_uid, clean_reason, now],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let detail = format!("goal={goal_id} fk={failure_kind} task={task_id}");
    record_audit(
        conn,
        &goal_uid,
        "goal_blocked",
        "blocked",
        &goal_title,
        &detail,
    )?;
    Ok(Some((goal_uid, goal_id, clean_reason)))
}

fn abort_goal_task_sync(
    conn: &Connection,
    caller_user_id: Option<&str>,
    task_id: &str,
    failure_kind: &str,
    reason: &str,
    now: i64,
) -> Result<Option<(String, String, String)>> {
    abort_goal_task_with_mode_sync(
        conn,
        caller_user_id,
        task_id,
        failure_kind,
        reason,
        true,
        now,
    )
}

/// Converges Goal headers and work-order budget ledgers at Hub startup after expired leases are reaped.
pub(crate) fn reconcile_startup_goals_sync(conn: &Connection, now: i64) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, user_id, title, status, waiting_reason
         FROM goals
         WHERE status IN ('active', 'waiting', 'blocked')",
    )?;
    let goals: Vec<(String, String, String, String, String)> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    for (gid, uid, title, status, waiting_reason) in goals {
        let mut wo_stmt = conn.prepare(
            "SELECT source_id, MAX(title)
             FROM goal_facts
             WHERE goal_id = ?1 AND kind = 'work_order' AND source_id != ''
             GROUP BY source_id",
        )?;
        let wo_candidates: Vec<(String, String)> = wo_stmt
            .query_map([&gid], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(wo_stmt);

        for (tid, wo_title) in wo_candidates {
            let (holds_slot, _) = task_budget_state_sync(conn, &gid, &tid)?;
            if !holds_slot {
                continue;
            }
            let task_row: Option<(String, String)> = conn
                .query_row(
                    "SELECT status, title FROM tasks
                     WHERE id = ?1 AND goal_id = ?2 AND owner_id = ?3 AND requester_id = ?3",
                    params![tid, gid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let should_refund = match task_row.as_ref() {
                None => Some(("timeout", false, "关联工单已缺失或解绑，启动恢复退回预算")),
                Some((st, _)) if st == "canceled" => {
                    Some(("canceled", true, "关联工单已取消，启动恢复退回预算"))
                }
                Some((st, _)) if st == "failed" => {
                    let has_receipt: bool = conn.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM goal_facts
                             WHERE goal_id = ?1 AND source_id = ?2 AND kind = 'receipt'
                         )",
                        params![gid, tid],
                        |r| r.get(0),
                    )?;
                    (!has_receipt).then_some(("timeout", false, "节点执行中断或租约已过期"))
                }
                _ => None,
            };
            if let Some((fk, is_canceled, reason)) = should_refund {
                let fact_title = task_row
                    .as_ref()
                    .map(|(_, t)| t.as_str())
                    .unwrap_or(wo_title.as_str());
                conn.execute(
                    "UPDATE goals SET work_orders_used = MAX(work_orders_used - 1, 0), updated_at = ?2
                     WHERE id = ?1",
                    params![gid, now],
                )?;
                let payload = json!({
                    "outcome": "failed",
                    "failure_kind": fk,
                    "canceled": is_canceled,
                    "interrupted": !is_canceled,
                    "budget_refunded": true,
                    "summary": reason,
                });
                append_fact_in_tx(conn, &gid, "receipt", &tid, fact_title, &payload, now)?;
            }
        }

        let in_flight = has_in_flight_tasks_sync(conn, &gid, None)?;
        if status == "active" && in_flight {
            conn.execute(
                "UPDATE goals
                 SET status = 'waiting', waiting_reason = '等待节点执行完成', block_reason = '', updated_at = ?2
                 WHERE id = ?1 AND user_id = ?3 AND status = 'active'",
                params![gid, now, uid],
            )?;
        } else if status == "active" && !in_flight {
            let reason = "服务重启中断了目标自主调度，请确认后恢复推进";
            let changed = conn.execute(
                "UPDATE goals
                 SET status = 'blocked', block_reason = ?2, waiting_reason = '', updated_at = ?3
                 WHERE id = ?1 AND user_id = ?4 AND status = 'active'",
                params![gid, reason, now, uid],
            )?;
            if changed == 1 {
                record_audit(
                    conn,
                    &uid,
                    "goal_blocked",
                    "blocked",
                    &title,
                    &format!("goal={gid} reason=startup_interrupted"),
                )?;
            }
        } else if status == "waiting" && is_waiting_on_node_reason(&waiting_reason) && !in_flight {
            let reason = "关联执行工单已中断或结束，请确认后恢复推进";
            let changed = conn.execute(
                "UPDATE goals
                 SET status = 'blocked', block_reason = ?2, waiting_reason = '', updated_at = ?3
                 WHERE id = ?1 AND user_id = ?4 AND status = 'waiting'",
                params![gid, reason, now, uid],
            )?;
            if changed == 1 {
                record_audit(
                    conn,
                    &uid,
                    "goal_blocked",
                    "blocked",
                    &title,
                    &format!("goal={gid} reason=orphaned_node_wait"),
                )?;
            }
        }
    }
    Ok(())
}

/// Blocks a Goal and refunds unexecuted budget when its child task is manually canceled.
pub fn block_goal_for_task_in_tx(
    tx: &Transaction<'_>,
    caller_uid: &str,
    task_id: &str,
    reason: &str,
    now: i64,
) -> Result<Option<(String, String)>> {
    Ok(
        abort_goal_task_sync(tx, Some(caller_uid), task_id, "canceled", reason, now)?
            .map(|(u, g, _)| (u, g)),
    )
}

/// Blocks ONLY the affected Goal and refunds interrupted budget when a lease/node is orphaned.
pub fn on_task_interrupted_sync(
    conn: &Connection,
    task_id: &str,
    reason: &str,
    now: i64,
) -> Result<Option<(String, String, String)>> {
    abort_goal_task_sync(conn, None, task_id, "timeout", reason, now)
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
    let uid = validate_safe_id(user_id, "invalid user_id")?.to_owned();
    let gid = validate_goal_id(goal_id)?.to_owned();
    let sum = validate_text_bounds(
        summary,
        0,
        MAX_GOAL_SUMMARY_BYTES,
        "goal summary must be <=2000 safe bytes",
    )?;
    reap_goal_tasks_before_action(hub, &uid, &gid).await?;
    let (view, marked_done, notify_msg) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = now_unix();
            let _ = crate::nodes::reap_expired_goal_tasks_sync(&tx, &uid, &gid, None, false, now)?;
            let Some(goal) = get_goal_sync(&tx, &uid, &gid)? else {
                return Err(denied());
            };
            if matches!(goal.status.as_str(), "done" | "canceled") {
                return Err(invalid("goal is already finished"));
            }
            if has_in_flight_tasks_sync(&tx, &gid, None)? {
                return Err(invalid(
                    "cannot complete goal while a work order is still running",
                ));
            }

            if !human_override {
                if goal.status == "blocked" {
                    return Err(invalid(
                        "blocked goal cannot be completed without human override",
                    ));
                }
                let has_fact: bool = tx.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM goal_facts
                         WHERE goal_id = ?1
                           AND (
                               kind IN ('evidence', 'review', 'human')
                               OR (kind = 'receipt' AND instr(payload_json, '\"budget_refunded\":true') = 0)
                           )
                     )",
                    params![gid],
                    |r| r.get(0),
                )?;
                if !has_fact {
                    return Err(invalid(
                        "完成判据未满足：尚无任何真实执行回执、信源证据或验收记录，禁止空口标记完成",
                    ));
                }
                // For code projects, verify true latest writable receipt across ALL goal_facts passed all gates.
                if goal.project_id.is_some() {
                    let mut rec_stmt = tx.prepare(
                        "SELECT payload_json FROM goal_facts
                         WHERE goal_id = ?1 AND kind = 'receipt'
                         ORDER BY id DESC",
                    )?;
                    let mut rows = rec_stmt.query(params![gid])?;
                    let mut latest_code_receipt: Option<TaskReceipt> = None;
                    while let Some(row) = rows.next()? {
                        let raw: String = row.get(0)?;
                        if let Ok(rec) = serde_json::from_str::<TaskReceipt>(&raw) {
                            if !rec.files_changed.is_empty() || !rec.gates.is_empty() {
                                latest_code_receipt = Some(rec);
                                break;
                            }
                        }
                    }
                    drop(rows);
                    drop(rec_stmt);
                    if let Some(rec) = latest_code_receipt {
                        let any_gate_failed = rec.gates.iter().any(|g| g.status == "fail");
                        if rec.outcome != "ok" || any_gate_failed {
                            return Err(invalid(
                                "完成判据未满足：最近一次代码门禁未通过，禁止标记完成",
                            ));
                        }
                    }
                }
                // High-risk Tier 2 ALWAYS requires explicit final human sign-off (`human_override = true`
                // via `complete` action) after objective checks pass; earlier startup/midway `approve`
                // facts must never allow autonomous `active -> done` bypass.
                if goal.risk_tier == 2 {
                    let wait_msg = "高风险目标（Tier 2）已通过客观检查，等待人工最终确认交付";
                    let changed = tx.execute(
                        "UPDATE goals SET status = 'waiting', waiting_reason = ?3, block_reason = '', updated_at = ?4
                         WHERE id = ?1 AND user_id = ?2 AND status IN ('active', 'waiting')",
                        params![gid, uid, wait_msg, now],
                    )?;
                    if changed != 1 {
                        return Err(invalid("goal state changed concurrently"));
                    }
                    append_fact_in_tx(
                        &tx,
                        &gid,
                        "note",
                        "",
                        "待最终确认摘要",
                        &json!({
                            "decision_kind": "signoff",
                            "prompt": wait_msg,
                            "summary": if sum.is_empty() { "已完成执行与门禁校验，请确认验收交付。" } else { sum.as_str() }
                        }),
                        now,
                    )?;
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
                    &json!({"approved": true, "final_signoff": true, "note": sum}),
                    now,
                )?;
            }

            if !sum.is_empty() {
                append_fact_in_tx(&tx, &gid, "note", "", "最终交付结论", &json!({"summary": sum}), now)?;
            }
            let prev_status = goal.status.clone();
            let changed = tx.execute(
                "UPDATE goals SET status = 'done', waiting_reason = '', block_reason = '', updated_at = ?3
                 WHERE id = ?1 AND user_id = ?2 AND status = ?4",
                params![gid, uid, now, prev_status],
            )?;
            if changed != 1 {
                return Err(invalid("goal state changed concurrently"));
            }
            invalidate_goal_task_approvals_sync(&tx, &gid, &uid, now)?;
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
    let uid = validate_safe_id(user_id, "invalid user_id")?.to_owned();
    let gid = validate_goal_id(goal_id)?.to_owned();
    let clean_kind = kind.trim();
    if !matches!(clean_kind, "evidence" | "review" | "note") {
        return Err(invalid("fact kind must be evidence, review, or note"));
    }
    let clean_title = validate_text_bounds(
        title,
        1,
        MAX_FACT_TITLE_BYTES,
        "fact title must be 1..180 safe bytes",
    )?;
    let raw_payload =
        serde_json::to_string(&payload).map_err(|_| invalid("invalid fact payload"))?;
    if raw_payload.len() > MAX_FACT_PAYLOAD_INPUT_BYTES {
        return Err(invalid("fact payload exceeds maximum size"));
    }
    let k = clean_kind.to_owned();
    let view = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let status: Option<String> = tx
                .query_row(
                    "SELECT status FROM goals WHERE id = ?1 AND user_id = ?2",
                    params![gid, uid],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(cur_status) = status else {
                return Err(denied());
            };
            if matches!(cur_status.as_str(), "done" | "canceled") {
                return Err(invalid("goal is already finished"));
            }
            let now = now_unix();
            append_fact_in_tx(&tx, &gid, &k, "", &clean_title, &payload, now)?;
            let changed = tx.execute(
                "UPDATE goals SET updated_at = ?3
                 WHERE id = ?1 AND user_id = ?2 AND status NOT IN ('done', 'canceled')",
                params![gid, uid, now],
            )?;
            if changed != 1 {
                return Err(invalid("goal is already finished"));
            }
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
    pause_or_block_goal_with_options_service(hub, user_id, goal_id, target_status, reason, &[])
        .await
}

/// Puts an active Goal into `waiting` (with optional clickable decision options) or `blocked`.
pub async fn pause_or_block_goal_with_options_service(
    hub: &Hub,
    user_id: &str,
    goal_id: &str,
    target_status: &str,
    reason: &str,
    options: &[String],
) -> Result<GoalView> {
    let uid = validate_safe_id(user_id, "invalid user_id")?.to_owned();
    let gid = validate_goal_id(goal_id)?.to_owned();
    if !matches!(target_status, "waiting" | "blocked") {
        return Err(invalid("target_status must be waiting or blocked"));
    }
    let clean_reason = validate_text_bounds(
        reason,
        1,
        MAX_GOAL_REASON_BYTES,
        "reason must be 1..1000 safe bytes",
    )?;
    let clean_options: Vec<String> = options
        .iter()
        .map(|s| truncate_bytes(s.trim(), MAX_DECISION_OPTION_BYTES))
        .filter(|s| !s.is_empty())
        .take(4)
        .collect();
    let st = target_status.to_owned();
    if st == "waiting" {
        reap_goal_tasks_before_action(hub, &uid, &gid).await?;
    }
    let (view, notify_nodes, affected_tasks) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = now_unix();
            if st == "waiting" {
                let _ =
                    crate::nodes::reap_expired_goal_tasks_sync(&tx, &uid, &gid, None, false, now)?;
            }
            let Some(goal) = get_goal_sync(&tx, &uid, &gid)? else {
                return Err(denied());
            };
            if matches!(goal.status.as_str(), "done" | "canceled") {
                return Err(invalid("goal is already finished"));
            }
            if st == "waiting" {
                if goal.status == "blocked" {
                    return Err(invalid(
                        "blocked goal cannot transition to waiting without resume",
                    ));
                }
                if has_in_flight_tasks_sync(&tx, &gid, None)? {
                    return Err(invalid(
                        "cannot wait for human while a work order is still running",
                    ));
                }
            }
            let (notify_nodes, affected_tasks) = if st == "blocked" {
                cancel_goal_inflight_tasks_in_tx(&tx, &gid, &clean_reason, now)?
            } else {
                (Vec::new(), Vec::new())
            };
            let (wait_r, blk_r) = if st == "waiting" {
                (clean_reason.as_str(), "")
            } else {
                ("", clean_reason.as_str())
            };
            let prev_status = goal.status.clone();
            let changed = tx.execute(
                "UPDATE goals SET status = ?3, waiting_reason = ?4, block_reason = ?5, updated_at = ?6
                 WHERE id = ?1 AND user_id = ?2 AND status = ?7",
                params![gid, uid, st, wait_r, blk_r, now, prev_status],
            )?;
            if changed != 1 {
                return Err(invalid("goal state changed concurrently"));
            }
            if st == "waiting" {
                append_fact_in_tx(
                    &tx,
                    &gid,
                    "note",
                    "",
                    "待人工拍板",
                    &json!({
                        "decision_kind": "decision",
                        "prompt": clean_reason,
                        "options": clean_options,
                    }),
                    now,
                )?;
            }
            let header = if st == "waiting" {
                format!("**[目标待你拍板 · {}]**", goal.title)
            } else {
                format!("**[目标受阻 · {}]**", goal.title)
            };
            let opts_block = if st == "waiting" && !clean_options.is_empty() {
                let lines = clean_options
                    .iter()
                    .enumerate()
                    .map(|(idx, opt)| format!("{}. {opt}", idx + 1))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("\n\n可选方案（也可直接在下方卡片一键点选）：\n{lines}")
            } else {
                String::new()
            };
            let body = format!("{header}\n\n{clean_reason}{opts_block}");
            tx.execute(
                "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                 VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                params![uid, goal.thread_id, truncate_bytes(&body, 16_000), now],
            )?;
            record_audit(&tx, &uid, "goal_pause", &st, &goal.title, &clean_reason)?;
            let updated = get_goal_sync(&tx, &uid, &gid)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok((updated, notify_nodes, affected_tasks))
        })
        .await?;
    emit_canceled_goal_tasks(hub, user_id, &view.id, notify_nodes, affected_tasks);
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
    let uid = validate_safe_id(user_id, "invalid user_id")?.to_owned();
    let gid = validate_goal_id(goal_id)?.to_owned();
    let act = action.trim().to_ascii_lowercase();
    let note_str = validate_text_bounds(
        note.unwrap_or(""),
        0,
        MAX_GOAL_NOTE_BYTES,
        "goal note must be <=1000 safe bytes",
    )?;
    match act.as_str() {
        "complete" => {
            let (view, _) = complete_goal_service(hub, &uid, &gid, &note_str, true).await?;
            return Ok(view);
        }
        "approve" => {
            let (uid_q, gid_q) = (uid.clone(), gid.clone());
            let is_signoff = hub
                .db
                .read(move |c| {
                    Ok(get_goal_sync(c, &uid_q, &gid_q)?
                        .and_then(|g| {
                            g.pending_decision
                                .map(|d| g.status == "waiting" && d.kind == "signoff")
                        })
                        .unwrap_or(false))
                })
                .await?;
            if is_signoff {
                return complete_goal_service(hub, &uid, &gid, &note_str, true)
                    .await
                    .map(|(v, _)| v);
            }
        }
        "resume" | "pause" | "cancel" => {}
        _ => return Err(invalid("unsupported goal action")),
    }

    if matches!(act.as_str(), "approve" | "resume") {
        reap_goal_tasks_before_action(hub, &uid, &gid).await?;
    }
    let uid_db = uid.clone();
    let gid_db = gid.clone();
    let act_db = act.clone();
    let note_db = note_str.clone();
    let (view, notify_nodes, affected_tasks, should_drive) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = now_unix();
            if matches!(act_db.as_str(), "approve" | "resume") {
                let _ = crate::nodes::reap_expired_goal_tasks_sync(
                    &tx, &uid_db, &gid_db, None, false, now,
                )?;
            }
            let Some(goal) = get_goal_sync(&tx, &uid_db, &gid_db)? else {
                return Err(denied());
            };
            let mut notify_nodes: Vec<String> = Vec::new();
            let mut affected_tasks: Vec<String> = Vec::new();
            let mut should_drive = false;
            let prev_status = goal.status.clone();

            match act_db.as_str() {
                "approve" | "resume" => {
                    if matches!(goal.status.as_str(), "done" | "canceled") {
                        return Err(invalid("completed or canceled goal cannot be resumed"));
                    }
                    if act_db == "approve" && goal.status != "waiting" {
                        return Err(invalid("only waiting goals can be approved"));
                    }
                    if act_db == "resume" && !matches!(goal.status.as_str(), "waiting" | "blocked")
                    {
                        return Err(invalid("only waiting or blocked goals can be resumed"));
                    }
                    if has_in_flight_tasks_sync(&tx, &gid_db, None)? {
                        return Err(invalid(
                            "cannot approve or resume goal while a work order is still running",
                        ));
                    }
                    // Grant 2 extra iterations (up to hard ceiling) if user explicitly resumes a budget-exhausted goal.
                    let bumped_max = if goal.iterations_used >= goal.max_iterations {
                        if goal.iterations_used >= MAX_ALLOWED_ITERATIONS {
                            return Err(invalid(
                                "goal has reached maximum allowed iterations (12)",
                            ));
                        }
                        goal.iterations_used
                            .max(0)
                            .saturating_add(2)
                            .min(MAX_ALLOWED_ITERATIONS)
                    } else {
                        goal.max_iterations
                    };
                    let bumped_max_wo = if goal.status == "blocked"
                        && goal.work_orders_used >= goal.max_work_orders
                        && goal.block_reason.contains("工单预算")
                    {
                        if goal.work_orders_used >= MAX_ALLOWED_WORK_ORDERS {
                            return Err(invalid("goal has reached maximum allowed work orders (20)"));
                        }
                        goal.work_orders_used
                            .max(0)
                            .saturating_add(2)
                            .min(MAX_ALLOWED_WORK_ORDERS)
                    } else if goal.work_orders_used > MAX_ALLOWED_WORK_ORDERS {
                        return Err(invalid("goal has reached maximum allowed work orders (20)"));
                    } else {
                        goal.max_work_orders
                    };
                    let d_kind = goal.pending_decision.as_ref().map(|d| d.kind.as_str()).unwrap_or("");
                    let (fact_title, fact_payload) = match (prev_status.as_str(), d_kind) {
                        ("waiting", "decision") => (
                            if note_db.is_empty() { "人工批准继续" } else { "人工拍板决定" },
                            json!({"approved": true, "decision_kind": "decision", "prompt": goal.waiting_reason, "note": note_db}),
                        ),
                        ("waiting", "signoff") => (
                            "人工打回修改",
                            json!({"approved": false, "decision_kind": "signoff", "note": note_db}),
                        ),
                        _ => (
                            if act_db == "approve" { "人工批准继续" } else { "人工恢复/补充指令" },
                            json!({"approved": act_db == "approve" || prev_status == "waiting", "note": note_db}),
                        ),
                    };
                    append_fact_in_tx(&tx, &gid_db, "human", "", fact_title, &fact_payload, now)?;
                    let changed = tx.execute(
                        "UPDATE goals
                         SET status = 'active', waiting_reason = '', block_reason = '',
                             max_iterations = ?3, max_work_orders = ?4, updated_at = ?5
                         WHERE id = ?1 AND user_id = ?2 AND status = ?6",
                        params![gid_db, uid_db, bumped_max, bumped_max_wo, now, prev_status],
                    )?;
                    if changed != 1 {
                        return Err(invalid("goal state changed concurrently"));
                    }
                    record_audit(&tx, &uid_db, "goal_resume", "active", &goal.title, &gid_db)?;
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
                    let (nn, at) = cancel_goal_inflight_tasks_in_tx(&tx, &gid_db, &reason, now)?;
                    notify_nodes = nn;
                    affected_tasks = at;
                    let changed = tx.execute(
                        "UPDATE goals SET status = 'waiting', waiting_reason = ?3, updated_at = ?4
                         WHERE id = ?1 AND user_id = ?2 AND status = ?5",
                        params![gid_db, uid_db, reason, now, prev_status],
                    )?;
                    if changed != 1 {
                        return Err(invalid("goal state changed concurrently"));
                    }
                    record_audit(&tx, &uid_db, "goal_pause", "waiting", &goal.title, &gid_db)?;
                }
                "cancel" => {
                    if matches!(goal.status.as_str(), "done" | "canceled") {
                        return Err(invalid("goal is already finished"));
                    }
                    let (nn, at) = cancel_goal_inflight_tasks_in_tx(
                        &tx,
                        &gid_db,
                        "所属自主目标已取消",
                        now,
                    )?;
                    notify_nodes = nn;
                    affected_tasks = at;
                    let changed = tx.execute(
                        "UPDATE goals SET status = 'canceled', waiting_reason = '', block_reason = '', updated_at = ?3
                         WHERE id = ?1 AND user_id = ?2 AND status = ?4",
                        params![gid_db, uid_db, now, prev_status],
                    )?;
                    if changed != 1 {
                        return Err(invalid("goal state changed concurrently"));
                    }
                    invalidate_goal_task_approvals_sync(&tx, &gid_db, &uid_db, now)?;
                    record_audit(&tx, &uid_db, "goal_cancel", "canceled", &goal.title, &gid_db)?;
                }
                _ => unreachable!(),
            }

            let updated = get_goal_sync(&tx, &uid_db, &gid_db)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok((updated, notify_nodes, affected_tasks, should_drive))
        })
        .await?;

    emit_canceled_goal_tasks(hub, &uid, &view.id, notify_nodes, affected_tasks);
    hub.events.emit(
        &uid,
        "goal",
        json!({"goal_id": view.id, "status": view.status, "action": act}),
    );
    if should_drive {
        spawn_goal_driver_from_task(hub.clone(), uid, view.id.clone());
    }
    Ok(view)
}

pub fn dispatch_goal_transition(hub: &Hub, tr: GoalTaskTransition) {
    match tr {
        GoalTaskTransition::WakeActive {
            user_id, goal_id, ..
        } => {
            hub.events.emit(
                user_id.clone(),
                "goal",
                json!({"goal_id": goal_id, "status": "active", "action": "wakeup"}),
            );
            spawn_goal_driver_from_task(hub.clone(), user_id, goal_id);
        }
        GoalTaskTransition::Blocked {
            user_id,
            goal_id,
            block_reason,
            ..
        } => {
            hub.events.emit(
                user_id,
                "goal",
                json!({"goal_id": goal_id, "status": "blocked", "reason": block_reason}),
            );
        }
        GoalTaskTransition::Settled {
            user_id,
            goal_id,
            status,
            action,
            emit_message,
        } => {
            hub.events.emit(
                user_id.clone(),
                "goal",
                json!({"goal_id": goal_id, "status": status, "action": action}),
            );
            if emit_message {
                hub.events
                    .emit(user_id, "message", json!({"goal_id": goal_id}));
            }
        }
    }
}

pub fn spawn_goal_driver(hub: Hub, user_id: String, goal_id: String) {
    tokio::spawn(async move {
        drive_goal_turn_inner(hub, user_id, goal_id, false).await;
    });
}

pub fn spawn_goal_driver_from_task(hub: Hub, user_id: String, goal_id: String) {
    tokio::spawn(async move {
        drive_goal_turn_inner(hub, user_id, goal_id, true).await;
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
        if f.kind == "human" {
            let note = truncate_bytes(f.payload["note"].as_str().unwrap_or("").trim(), 260);
            let prompt = truncate_bytes(f.payload["prompt"].as_str().unwrap_or("").trim(), 140);
            let detail = match (!prompt.is_empty(), !note.is_empty()) {
                (true, true) => format!("针对「{prompt}」人工拍板：{note}"),
                (false, true) => note,
                (true, false) => format!("针对「{prompt}」已人工确认继续"),
                (false, false) => "已人工确认继续".to_owned(),
            };
            blocks.push(format!("- [人工裁决 #{} · {}] {detail}", f.id, f.title));
            continue;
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
    drive_goal_turn_inner(hub, user_id, goal_id, false).await;
}

enum ClaimOutcome {
    Claimed(Box<GoalView>),
    BlockedByBudget { reason: String },
    Skip,
}

async fn drive_goal_turn_inner(hub: Hub, user_id: String, goal_id: String, from_task_wakeup: bool) {
    let Ok(uid_clean) = validate_safe_id(&user_id, "invalid user_id").map(str::to_owned) else {
        return;
    };
    let Ok(gid_clean) = validate_goal_id(&goal_id).map(str::to_owned) else {
        return;
    };
    let Some(mut drive_guard) = GoalDriveGuard::try_acquire(&hub, &gid_clean, from_task_wakeup)
    else {
        return;
    };

    loop {
        let gate = hub.user_gate(&uid_clean);
        let _user_guard = gate.lock_owned().await;

        let _ = reap_goal_tasks_before_action(&hub, &uid_clean, &gid_clean).await;
        let uid_claim = uid_clean.clone();
        let gid_claim = gid_clean.clone();
        let claimed = hub
            .db
            .write(move |conn| -> Result<ClaimOutcome> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(goal) = get_goal_sync(&tx, &uid_claim, &gid_claim)? else {
                    return Ok(ClaimOutcome::Skip);
                };
                if goal.status != "active" || has_in_flight_tasks_sync(&tx, &gid_claim, None)? {
                    return Ok(ClaimOutcome::Skip);
                }
                let now = now_unix();
                if goal.iterations_used >= goal.max_iterations {
                    let reason = format!(
                        "已达最大自治轮数上限（{} 轮），等待人工裁决",
                        goal.max_iterations
                    );
                    let changed = tx.execute(
                        "UPDATE goals SET status = 'blocked', block_reason = ?3, waiting_reason = '', updated_at = ?4
                         WHERE id = ?1 AND user_id = ?2 AND status = 'active'",
                        params![gid_claim, uid_claim, reason, now],
                    )?;
                    if changed != 1 {
                        return Ok(ClaimOutcome::Skip);
                    }
                    let body = format!("**[目标受阻 · {}]**\n\n{reason}", goal.title);
                    tx.execute(
                        "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                         VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                        params![uid_claim, goal.thread_id, body, now],
                    )?;
                    record_audit(
                        &tx,
                        &uid_claim,
                        "goal_blocked",
                        "blocked",
                        &goal.title,
                        &format!("goal={gid_claim} max_iterations={}", goal.max_iterations),
                    )?;
                    tx.commit()?;
                    return Ok(ClaimOutcome::BlockedByBudget { reason });
                }
                let next_iter = goal.iterations_used.max(0).saturating_add(1);
                let changed = tx.execute(
                    "UPDATE goals SET iterations_used = ?3, updated_at = ?4
                     WHERE id = ?1 AND user_id = ?2 AND status = 'active'
                       AND iterations_used < max_iterations",
                    params![gid_claim, uid_claim, next_iter, now],
                )?;
                if changed != 1 {
                    return Ok(ClaimOutcome::Skip);
                }
                let Some(updated) = get_goal_sync(&tx, &uid_claim, &gid_claim)? else {
                    return Ok(ClaimOutcome::Skip);
                };
                tx.commit()?;
                Ok(ClaimOutcome::Claimed(Box::new(updated)))
            })
            .await;

        let goal = match claimed {
            Ok(ClaimOutcome::Claimed(g)) => *g,
            Ok(ClaimOutcome::BlockedByBudget { reason }) => {
                hub.events.emit(
                    &uid_clean,
                    "goal",
                    json!({"goal_id": gid_clean, "status": "blocked", "reason": reason}),
                );
                hub.events
                    .emit(&uid_clean, "message", json!({"goal_id": gid_clean}));
                break;
            }
            Ok(ClaimOutcome::Skip) | Err(_) => break,
        };

        let claimed_work_orders = goal.work_orders_used;
        let claimed_last_fact_id = goal.facts.last().map(|f| f.id).unwrap_or(0);
        drive_guard.set_claimed_work_orders(claimed_work_orders);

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
             3. 遇到高风险拍板、分支/落地偏差或歧义 → 调用 `manage_goal(action=\"wait_human\", goal_id=\"{}\", reason=..., options=[...])`，务必用人话说清「当前完成了什么、需要用户拍板什么」并尽量给出 2～4 个具体可点选项；\n\
             4. 客观证据已满足完成判据 → 调用 `manage_goal(action=\"complete\", goal_id=\"{}\", summary=...)`（如顺手调了 `add_fact`，同回合内请继续调 `complete` 或 `wait_human` 完成收尾）。",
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
            - 如派发节点任务，务必带上 `goal_id` 参数以自动绑定持久分支、项目规范与回流唤醒。\n\
            - 当绑定持久分支（如 `agenct/self-evolve` 或 `agenct/<goal_id>`）时，节点绿灯提交会隔离留在该分支上（绝不修改主分支、绝不自动 push），只读 `planner`/`reviewer` 也会自动挂载该分支最新代码快照。\n\
            - 若上一单因单次 `timeout` 中止且已保留进度分支 checkpoint，请基于已保存进度续接剩余最小改动或拆小工单继续推进（切勿原样盲目重跑超大任务；连续 2 次超时将自动熔断交由人工介入）。";

        // Retry up to 2 times with short backoff on transient upstream LLM hiccups (5xx/429/network)
        // so a single provider blip doesn't needlessly park an overnight self-evolution Goal.
        let mut out = crate::brain::run_headless_with_thread(
            &hub,
            &uid_clean,
            &instruction,
            suffix,
            GOAL_ORCHESTRATOR_TOOLS,
            goal.thread_id.clone(),
        )
        .await;
        for retry_idx in 0..2u64 {
            let is_transient = match &out {
                Err(err) => {
                    matches!(
                        err.0,
                        axum::http::StatusCode::BAD_GATEWAY
                            | axum::http::StatusCode::SERVICE_UNAVAILABLE
                            | axum::http::StatusCode::GATEWAY_TIMEOUT
                            | axum::http::StatusCode::TOO_MANY_REQUESTS
                    ) || err.1.contains("LLM request failed")
                }
                Ok(_) => false,
            };
            if !is_transient {
                break;
            }
            let delay = if cfg!(test) {
                std::time::Duration::from_millis(25)
            } else {
                std::time::Duration::from_secs(if retry_idx == 0 { 2 } else { 5 })
            };
            tokio::time::sleep(delay).await;
            out = crate::brain::run_headless_with_thread(
                &hub,
                &uid_clean,
                &instruction,
                suffix,
                GOAL_ORCHESTRATOR_TOOLS,
                goal.thread_id.clone(),
            )
            .await;
        }

        // Prevent runaway active loops: if the turn ended without transitioning Goal out of `active`
        // AND without dispatching any new work order in this turn, safely park in `waiting` (or `blocked` on error).
        let uid_chk = uid_clean.clone();
        let gid_chk = gid_clean.clone();
        let reply_text = out
            .as_ref()
            .map(|o| o.reply.trim().to_owned())
            .unwrap_or_default();
        let parked = hub
            .db
            .write(move |conn| -> Result<Option<(&'static str, String)>> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(cur) = get_goal_sync(&tx, &uid_chk, &gid_chk)? else {
                    return Ok(None);
                };
                let human_resumed_mid_turn: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM goal_facts WHERE goal_id = ?1 AND id > ?2 AND kind = 'human')",
                    params![gid_chk, claimed_last_fact_id],
                    |r| r.get(0),
                )?;
                if human_resumed_mid_turn {
                    return Ok((cur.status == "active").then_some(("__rerun", String::new())));
                }
                if cur.status != "active"
                    || cur.work_orders_used != claimed_work_orders
                    || has_in_flight_tasks_sync(&tx, &gid_chk, None)?
                {
                    return Ok(None);
                }
                let now = now_unix();
                let (next_status, reason) = if let Err(ref err) = out {
                    let r = format!("调度回合失败：{}", err.1);
                    let changed = tx.execute(
                        "UPDATE goals SET status = 'blocked', block_reason = ?3, waiting_reason = '',
                             iterations_used = MAX(iterations_used - 1, 0), updated_at = ?4
                         WHERE id = ?1 AND user_id = ?2 AND status = 'active' AND work_orders_used = ?5",
                        params![gid_chk, uid_chk, r, now, claimed_work_orders],
                    )?;
                    if changed != 1 {
                        return Ok(None);
                    }
                    record_audit(&tx, &uid_chk, "goal_blocked", "blocked", &cur.title, &r)?;
                    ("blocked", r)
                } else {
                    let latest_ctx = summarize_recent_goal_context(&cur.facts);
                    let r = if is_generic_parked_reply(&reply_text) {
                        if latest_ctx.is_empty() {
                            "本轮未派发新动作，等待你确认下一步方向".to_owned()
                        } else {
                            format!("本轮暂未自动完结，请确认下一步：{}", truncate_bytes(&latest_ctx, 200))
                        }
                    } else {
                        truncate_bytes(&reply_text, 240)
                    };
                    let changed = tx.execute(
                        "UPDATE goals SET status = 'waiting', waiting_reason = ?3, updated_at = ?4
                         WHERE id = ?1 AND user_id = ?2 AND status = 'active' AND work_orders_used = ?5",
                        params![gid_chk, uid_chk, r, now, claimed_work_orders],
                    )?;
                    if changed != 1 {
                        return Ok(None);
                    }
                    record_audit(&tx, &uid_chk, "goal_parked", "waiting", &cur.title, &r)?;
                    ("waiting", r)
                };
                let body_detail = if is_generic_parked_reply(&reply_text) {
                    let latest_ctx = summarize_recent_goal_context(&cur.facts);
                    if latest_ctx.is_empty() {
                        reason.clone()
                    } else {
                        format!("{reason}\n\n最新进展：\n{latest_ctx}")
                    }
                } else {
                    reply_text.clone()
                };
                let msg_body = format!("**[目标暂停 · {}]**\n\n{}", cur.title, body_detail);
                tx.execute(
                    "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                     VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                    params![uid_chk, cur.thread_id, truncate_bytes(&msg_body, 16_000), now],
                )?;
                tx.commit()?;
                Ok(Some((next_status, reason)))
            })
            .await;

        if let Ok(Some((st, _))) = parked {
            if st == "__rerun" {
                drive_guard.request_rerun();
            } else {
                hub.events.emit(
                    &uid_clean,
                    "goal",
                    json!({"goal_id": gid_clean, "status": st, "action": "parked"}),
                );
                hub.events
                    .emit(&uid_clean, "message", json!({"goal_id": gid_clean}));
            }
        }

        drop(_user_guard);
        if !drive_guard.continue_for_pending_wakeup() {
            break;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Config, LlmConfig},
        receipt::GateReceipt,
    };
    use axum::http::StatusCode;
    use std::{
        collections::HashSet,
        path::PathBuf,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };

    async fn open_test_hub() -> Hub {
        open_test_hub_with_llm(LlmConfig::Stub).await
    }

    async fn open_test_hub_with_llm(llm: LlmConfig) -> Hub {
        let cfg = Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            data_dir: PathBuf::from("/tmp/agenct-goals-unit"),
            database_path: PathBuf::from(":memory:"),
            public_origin: "http://127.0.0.1:8080".into(),
            local_http: true,
            gitlab: None,
            local_login: false,
            local_login_token: None,
            session_ttl_seconds: 3600,
            llm,
            llm_supports_images: false,
            vision_llm: None,
            gitlab_webhook_secret: None,
            allowed_gitlab_origins: HashSet::new(),
            allow_generic_im_webhook: false,
            allow_private_outbound: true,
            admin_usernames: HashSet::from(["alice".into()]),
            master_key: None,
        };
        let hub = Hub::open(cfg).unwrap();
        hub.db
            .write(|conn| {
                conn.execute(
                    "INSERT INTO users(id, username, display_name, is_admin, status, created_at)
                     VALUES ('u_alice', 'alice', 'Alice', 1, 'active', 1000)",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO nodes(id, user_id, name, kind, capabilities, token_hash, last_seen_at, created_at)
                     VALUES ('node_1', 'u_alice', 'DevNode', 'pc', 'kind:pc | agent:codex', 'tok_hash_1', ?1, 1000)",
                    [now_unix()],
                )?;
                conn.execute(
                    "INSERT INTO projects(id, owner_id, scope, name, node_id, repo_path, base_branch, verify_cmd, created_at, updated_at)
                     VALUES ('prj_1', 'u_alice', 'personal', 'demo_repo', 'node_1', '/tmp/demo', 'master', 'cargo test', 1000, 1000)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        hub
    }

    #[tokio::test]
    async fn state_machine_rejects_illegal_transitions_and_tier2_approval_bypass() {
        let hub = open_test_hub().await;

        // 1) Tier 2 goal started with `auto_start = false` (`waiting`) -> approved to start (`active`).
        //    Historical startup approval MUST NOT let autonomous `complete` bypass final Tier 2 sign-off!
        let g = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "Tier2 生产Schema变更".into(),
                objective: "执行高危迁移并通过人工终审".into(),
                risk_tier: Some(2),
                auto_start: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(g.status, "waiting");

        // Dispatching work order while `waiting` (unapproved) must be rejected.
        let gid_unapproved = g.id.clone();
        let err_wait_bind = hub
            .db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                bind_work_order_in_tx(
                    &tx,
                    "u_alice",
                    &gid_unapproved,
                    "tsk_illegal1",
                    "偷跑任务",
                    1001,
                )
            })
            .await
            .err()
            .expect("waiting goal must reject work order dispatch");
        assert_eq!(err_wait_bind.0, StatusCode::BAD_REQUEST);

        // Forging `kind = "human"` via `record_goal_fact_service` must be rejected.
        let err_forge = record_goal_fact_service(
            &hub,
            "u_alice",
            &g.id,
            "human",
            "伪造人工审批",
            json!({"approved": true}),
        )
        .await
        .unwrap_err();
        assert_eq!(err_forge.0, StatusCode::BAD_REQUEST);

        // User approves start (`waiting -> active`).
        let started =
            apply_goal_action_service(&hub, "u_alice", &g.id, "approve", Some("同意启动"))
                .await
                .unwrap();
        assert_eq!(started.status, "active");

        // Approving or resuming an already `active` goal must be rejected.
        assert_eq!(
            apply_goal_action_service(&hub, "u_alice", &g.id, "approve", None)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            apply_goal_action_service(&hub, "u_alice", &g.id, "resume", None)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );

        // Record objective evidence, then try autonomous complete (`human_override = false`).
        // Even though startup `approve` added a `human` fact, Tier 2 MUST park in `waiting`!
        record_goal_fact_service(
            &hub,
            "u_alice",
            &g.id,
            "evidence",
            "预发演练通过",
            json!({"ok": true}),
        )
        .await
        .unwrap();
        let (after_auto_complete, marked_done) =
            complete_goal_service(&hub, "u_alice", &g.id, "请求最终交付确认", false)
                .await
                .unwrap();
        assert!(
            !marked_done,
            "Tier 2 autonomous complete must not jump active -> done"
        );
        assert_eq!(after_auto_complete.status, "waiting");

        // Transition to `blocked`, verify `blocked -> waiting` downgrade and autonomous `complete` are rejected.
        let blocked =
            pause_or_block_goal_service(&hub, "u_alice", &g.id, "blocked", "发现数据差异")
                .await
                .unwrap();
        assert_eq!(blocked.status, "blocked");
        assert_eq!(
            pause_or_block_goal_service(&hub, "u_alice", &g.id, "waiting", "试图抹除blocked")
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            apply_goal_action_service(&hub, "u_alice", &g.id, "approve", None)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            apply_goal_action_service(&hub, "u_alice", &g.id, "pause", None)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            complete_goal_service(&hub, "u_alice", &g.id, "试图带病完成", false)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );

        // Explicit human `complete` (`human_override = true`) transitions to terminal `done`.
        let finished =
            apply_goal_action_service(&hub, "u_alice", &g.id, "complete", Some("人工确认放行"))
                .await
                .unwrap();
        assert_eq!(finished.status, "done");

        // Terminal `done` rejects all state changes, fact additions, and work order bindings.
        for act in ["approve", "resume", "pause", "cancel", "complete"] {
            assert_eq!(
                apply_goal_action_service(&hub, "u_alice", &g.id, act, None)
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST,
                "done goal must reject action {act}"
            );
        }
        assert_eq!(
            record_goal_fact_service(&hub, "u_alice", &g.id, "note", "终态追加", json!({}))
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            pause_or_block_goal_service(&hub, "u_alice", &g.id, "blocked", "终态阻断")
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );

        // Terminal `canceled` likewise rejects all subsequent mutations, and in-flight task blocks premature approve/complete.
        let g2 = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "运行中工单与取消终态校验".into(),
                objective: "验证运行中工单互斥与取消后不可变更".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let g2_id = g2.id.clone();
        hub.db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let out =
                    bind_work_order_in_tx(&tx, "u_alice", &g2_id, "tsk_live1", "执行单1", 1005)?;
                assert!(matches!(out, GoalBindOutcome::Bound { .. }));
                crate::nodes::create_task_and_enqueue_in_tx(
                    &tx,
                    "tsk_live1",
                    "u_alice",
                    "u_alice",
                    "node_1",
                    "执行单1",
                    "echo ok",
                    "manual",
                    crate::nodes::EnqueueOptions {
                        goal_id: Some(&g2_id),
                        ..Default::default()
                    },
                    1005,
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        // While `tsk_live1` is running, `approve` and `complete` must be rejected.
        assert_eq!(
            apply_goal_action_service(&hub, "u_alice", &g2.id, "approve", None)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            apply_goal_action_service(&hub, "u_alice", &g2.id, "complete", Some("强行完成"))
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );

        let canceled = apply_goal_action_service(&hub, "u_alice", &g2.id, "cancel", None)
            .await
            .unwrap();
        assert_eq!(canceled.status, "canceled");
        for act in ["approve", "resume", "pause", "cancel", "complete"] {
            assert_eq!(
                apply_goal_action_service(&hub, "u_alice", &g2.id, act, None)
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[tokio::test]
    async fn concurrent_updates_and_fact_window_preserve_consistency_without_lost_facts() {
        let hub = open_test_hub().await;
        let g = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "并发事实与状态竞态".into(),
                objective: "验证超过40条事实不丢最新门禁且并发动作互斥".into(),
                project: Some("demo_repo".into()),
                risk_tier: Some(1),
                auto_start: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Concurrently append 45 facts across parallel tasks -> zero lost writes.
        let mut handles = Vec::new();
        for i in 0..45 {
            let h = hub.clone();
            let gid = g.id.clone();
            handles.push(tokio::spawn(async move {
                record_goal_fact_service(
                    &h,
                    "u_alice",
                    &gid,
                    "evidence",
                    &format!("证据条目 #{i}"),
                    json!({"seq": i}),
                )
                .await
            }));
        }
        for h in handles {
            h.await.unwrap().unwrap();
        }

        let gid_cnt = g.id.clone();
        let total_facts: i64 = hub
            .db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM goal_facts WHERE goal_id = ?1",
                    [gid_cnt],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(total_facts, 45);

        // Append fact #46 as a FAILING code receipt beyond the old 40-item window:
        // `complete_goal_service` MUST still see fact #46 and reject premature completion!
        let gid_fail = g.id.clone();
        hub.db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let fail_rec = TaskReceipt {
                    outcome: "failed".into(),
                    failure_kind: "code_verify".into(),
                    files_changed: vec!["src/lib.rs".into()],
                    gates: vec![GateReceipt {
                        name: "rust_test".into(),
                        status: "fail".into(),
                        secs: 1.0,
                        error: "assertion failed".into(),
                    }],
                    ..Default::default()
                };
                append_fact_in_tx(
                    &tx,
                    &gid_fail,
                    "receipt",
                    "tsk_46",
                    "第46条失败回执",
                    &serde_json::to_value(fail_rec).unwrap(),
                    2000,
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();

        let err_46 = complete_goal_service(&hub, "u_alice", &g.id, "试图忽略第46条失败门禁", false)
            .await
            .unwrap_err();
        assert!(err_46.1.contains("最近一次代码门禁未通过"));

        // Append fact #47 as a PASSING code receipt -> `get_goal_sync` returns newest 40 facts including #47.
        let gid_pass = g.id.clone();
        hub.db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let ok_rec = TaskReceipt {
                    outcome: "ok".into(),
                    failure_kind: "none".into(),
                    files_changed: vec!["src/lib.rs".into()],
                    gates: vec![GateReceipt {
                        name: "rust_test".into(),
                        status: "pass".into(),
                        secs: 1.2,
                        error: String::new(),
                    }],
                    ..Default::default()
                };
                append_fact_in_tx(
                    &tx,
                    &gid_pass,
                    "receipt",
                    "tsk_47",
                    "第47条通过回执",
                    &serde_json::to_value(ok_rec).unwrap(),
                    2001,
                )?;
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();

        let latest_view = hub
            .db
            .read({
                let gid = g.id.clone();
                move |conn| get_goal_sync(conn, "u_alice", &gid)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest_view.facts.len(), 40);
        assert_eq!(latest_view.facts.last().unwrap().title, "第47条通过回执");

        // Race concurrent terminal transitions (`complete` vs `cancel`): exactly ONE must succeed.
        let h1 = hub.clone();
        let h2 = hub.clone();
        let gid1 = g.id.clone();
        let gid2 = g.id.clone();
        let (r1, r2) = tokio::join!(
            complete_goal_service(&h1, "u_alice", &gid1, "并发完成", false),
            apply_goal_action_service(&h2, "u_alice", &gid2, "cancel", None),
        );
        assert_eq!(
            usize::from(r1.is_ok()) + usize::from(r2.is_ok()),
            1,
            "exactly one concurrent terminal transition may succeed: r1={r1:?}, r2={r2:?}"
        );
    }

    #[tokio::test]
    async fn budget_bounds_clamp_or_reject_and_halt_over_limit_execution() {
        let hub = open_test_hub().await;

        // Zero or negative budgets must be rejected.
        for bad_iter in [0, -1, i64::MIN] {
            assert_eq!(
                create_goal_service(
                    &hub,
                    "u_alice",
                    CreateGoalInput {
                        title: "非法轮次预算".into(),
                        objective: "测试0和负数轮次".into(),
                        max_iterations: Some(bad_iter),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err()
                .0,
                StatusCode::BAD_REQUEST
            );
        }
        for bad_wo in [0, -5, i64::MIN] {
            assert_eq!(
                create_goal_service(
                    &hub,
                    "u_alice",
                    CreateGoalInput {
                        title: "非法工单预算".into(),
                        objective: "测试0和负数工单".into(),
                        max_work_orders: Some(bad_wo),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err()
                .0,
                StatusCode::BAD_REQUEST
            );
        }

        // Above-ceiling budgets are clamped to hard ceilings (12 iterations / 20 work orders).
        let clamped = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "超上限钳制".into(),
                objective: "钳制到系统最大预算".into(),
                max_iterations: Some(999),
                max_work_orders: Some(999),
                auto_start: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(clamped.max_iterations, MAX_ALLOWED_ITERATIONS);
        assert_eq!(clamped.max_work_orders, MAX_ALLOWED_WORK_ORDERS);

        // Budget = 1 work order, 1 iteration:
        // 1) Last allowed work order failing with recoverable `code_verify` immediately blocks (no wasted wakeup).
        let g = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "单次预算护栏".into(),
                objective: "验证轮次与工单双重硬上限".into(),
                max_iterations: Some(2),
                max_work_orders: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let gid = g.id.clone();
        let tr = hub
            .db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let b = bind_work_order_in_tx(&tx, "u_alice", &gid, "tsk_b1", "唯一工单", 3000)?;
                assert!(matches!(b, GoalBindOutcome::Bound { .. }));
                crate::nodes::create_task_and_enqueue_in_tx(
                    &tx,
                    "tsk_b1",
                    "u_alice",
                    "u_alice",
                    "node_1",
                    "唯一工单",
                    "cargo test",
                    "manual",
                    crate::nodes::EnqueueOptions {
                        goal_id: Some(&gid),
                        ..Default::default()
                    },
                    3000,
                )?;
                tx.execute("UPDATE tasks SET status = 'failed' WHERE id = 'tsk_b1'", [])?;
                let rec = TaskReceipt {
                    outcome: "failed".into(),
                    failure_kind: "code_verify".into(),
                    summary: "单测未过".into(),
                    ..Default::default()
                };
                let tr = on_task_finished_in_tx(
                    &tx,
                    "u_alice",
                    "tsk_b1",
                    "唯一工单",
                    "failed",
                    Some(&rec),
                    "test failed",
                    3001,
                )?;
                tx.commit()?;
                Ok(tr)
            })
            .await
            .unwrap();
        assert!(
            matches!(tr, Some(GoalTaskTransition::Blocked { .. })),
            "recoverable failure at exhausted work_order budget must immediately block: {tr:?}"
        );

        // 2) Hard ceiling `iterations_used == MAX_ALLOWED_ITERATIONS (12)`: `resume` is rejected and `drive_goal_turn` blocks.
        let gid_ceil = clamped.id.clone();
        hub.db
            .write(move |conn| {
                conn.execute(
                    "UPDATE goals SET status = 'blocked', iterations_used = ?2 WHERE id = ?1",
                    params![gid_ceil, MAX_ALLOWED_ITERATIONS],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let err_ceil = apply_goal_action_service(&hub, "u_alice", &clamped.id, "resume", None)
            .await
            .unwrap_err();
        assert_eq!(err_ceil.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn wakeup_driver_is_idempotent_against_reentrant_duplicate_triggers_and_sibling_tasks() {
        let llm_hits = Arc::new(AtomicUsize::new(0));
        let llm_hits_srv = llm_hits.clone();
        let mock_llm = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let hits = llm_hits_srv.clone();
                async move {
                    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                    let last_role = msgs.last().and_then(|m| m["role"].as_str()).unwrap_or("");
                    if last_role == "tool" {
                        return axum::Json(json!({
                            "choices": [{"message": {"role": "assistant", "content": "已派单。"}}]
                        }));
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let all = msgs
                        .iter()
                        .filter_map(|m| m["content"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let idx = all.find("gol_").unwrap();
                    let gid: String = all[idx..]
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    axum::Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "dispatch_node",
                                        "arguments": json!({
                                            "goal_id": gid,
                                            "title": "幂等派单验证",
                                            "instruction": "echo once"
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_llm).await;
        });

        let hub = open_test_hub_with_llm(LlmConfig::OpenAi {
            url: format!("http://{addr}/v1/chat/completions"),
            api_key: "sk-test".into(),
            model: "mock-model".into(),
        })
        .await;

        let goal = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "防重入唤醒目标".into(),
                objective: "并发触发5次唤醒只应执行1轮派1单".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Fire 5 concurrent `drive_goal_turn` calls simultaneously for the same active goal.
        let mut drivers = Vec::new();
        for _ in 0..5 {
            let h = hub.clone();
            let gid = goal.id.clone();
            drivers.push(tokio::spawn(async move {
                drive_goal_turn(h, "u_alice".into(), gid).await;
            }));
        }
        for d in drivers {
            d.await.unwrap();
        }

        assert_eq!(
            llm_hits.load(Ordering::SeqCst),
            1,
            "concurrent duplicate wakeups must only invoke orchestration turn once"
        );
        let gid_chk = goal.id.clone();
        let refreshed = hub
            .db
            .read(move |conn| get_goal_sync(conn, "u_alice", &gid_chk))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refreshed.iterations_used, 1);
        assert_eq!(refreshed.work_orders_used, 1);
        assert_eq!(refreshed.status, "waiting");

        // Also verify sibling task guard in `on_task_finished_in_tx`: while a second task is still running,
        // finishing the first task must NOT wake the goal prematurely.
        let gid_sib = goal.id.clone();
        let wake_while_sibling_running = hub
            .db
            .write(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let first_tid: String =
                    tx.query_row("SELECT id FROM tasks WHERE goal_id = ?1", [&gid_sib], |r| {
                        r.get(0)
                    })?;
                crate::nodes::create_task_and_enqueue_in_tx(
                    &tx,
                    "tsk_sibling2",
                    "u_alice",
                    "u_alice",
                    "node_1",
                    "并行子单2",
                    "echo second",
                    "manual",
                    crate::nodes::EnqueueOptions {
                        goal_id: Some(&gid_sib),
                        ..Default::default()
                    },
                    4000,
                )?;
                tx.execute(
                    "UPDATE tasks SET status = 'done' WHERE id = ?1",
                    [&first_tid],
                )?;
                let tr1 = on_task_finished_in_tx(
                    &tx,
                    "u_alice",
                    &first_tid,
                    "幂等派单验证",
                    "done",
                    None,
                    "ok",
                    4001,
                )?;
                assert!(
                    tr1.is_none(),
                    "must stay waiting while sibling task is still running"
                );
                tx.execute(
                    "UPDATE tasks SET status = 'done' WHERE id = 'tsk_sibling2'",
                    [],
                )?;
                let tr2 = on_task_finished_in_tx(
                    &tx,
                    "u_alice",
                    "tsk_sibling2",
                    "并行子单2",
                    "done",
                    None,
                    "ok",
                    4002,
                )?;
                tx.commit()?;
                Ok(tr2)
            })
            .await
            .unwrap();
        assert!(matches!(
            wake_while_sibling_running,
            Some(GoalTaskTransition::WakeActive { .. })
        ));

        srv.abort();
    }

    #[tokio::test]
    async fn storage_write_failure_rolls_back_atomically_and_keeps_driver_state_clean() {
        let hub = open_test_hub().await;
        let goal = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "写盘故障回滚验证".into(),
                objective: "模拟SQLite写盘中止时保证零脏状态与内存锁释放".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        record_goal_fact_service(
            &hub,
            "u_alice",
            &goal.id,
            "evidence",
            "初始证据",
            json!({"ok": true}),
        )
        .await
        .unwrap();
        let gid_task = goal.id.clone();
        hub.db
            .write(move |conn| {
                crate::nodes::create_task_and_enqueue_with_options_sync(
                    conn,
                    "u_alice",
                    "u_alice",
                    "node_1",
                    "在途子任务",
                    "echo running",
                    "manual",
                    crate::nodes::EnqueueOptions {
                        goal_id: Some(&gid_task),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .await
            .unwrap();

        // Inject a storage failure mid-transaction on `audit_logs` AND `goals` updates:
        // `cancel` updates `tasks` and `node_jobs` BEFORE `record_audit`; when `record_audit` aborts,
        // all prior `tasks`, `node_jobs`, `goal_facts`, and `goals` mutations MUST roll back completely!
        hub.db
            .write(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER fail_audit_write
                     BEFORE INSERT ON audit_logs
                     BEGIN
                         SELECT RAISE(ABORT, 'simulated disk I/O write failure');
                     END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        // 1) `cancel` fails mid-transaction -> child task MUST still be `running` and goal still `active`!
        assert!(
            apply_goal_action_service(&hub, "u_alice", &goal.id, "cancel", None)
                .await
                .is_err()
        );
        let gid_verify = goal.id.clone();
        let (goal_st, task_st, fact_cnt): (String, String, i64) = hub
            .db
            .read(move |conn| {
                let gs: String = conn.query_row(
                    "SELECT status FROM goals WHERE id = ?1",
                    [&gid_verify],
                    |r| r.get(0),
                )?;
                let ts: String = conn.query_row(
                    "SELECT status FROM tasks WHERE goal_id = ?1",
                    [&gid_verify],
                    |r| r.get(0),
                )?;
                let fc: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM goal_facts WHERE goal_id = ?1",
                    [&gid_verify],
                    |r| r.get(0),
                )?;
                Ok((gs, ts, fc))
            })
            .await
            .unwrap();
        assert_eq!(
            goal_st, "active",
            "goal status must roll back on mid-tx write failure"
        );
        assert_eq!(
            task_st, "running",
            "child task cancel must roll back on mid-tx write failure"
        );
        assert_eq!(
            fact_cnt, 1,
            "no partial facts may persist on failed transaction"
        );

        // 2) `drive_goal_turn` encountering storage failure (e.g. budget block audit abort) must release `goal_drivers`!
        let gid_budget = goal.id.clone();
        hub.db
            .write(move |conn| {
                conn.execute("DELETE FROM tasks WHERE goal_id = ?1", [&gid_budget])?;
                conn.execute(
                    "UPDATE goals SET iterations_used = max_iterations WHERE id = ?1",
                    [&gid_budget],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        drive_goal_turn(hub.clone(), "u_alice".into(), goal.id.clone()).await;
        assert!(
            !hub.goal_drivers.lock().unwrap().contains_key(&goal.id),
            "in-memory goal_drivers slot must be released after storage failure"
        );

        // Remove fault trigger -> `drive_goal_turn` now cleanly transitions the budget-exhausted goal to `blocked`.
        hub.db
            .write(|conn| {
                conn.execute_batch("DROP TRIGGER fail_audit_write;")?;
                Ok(())
            })
            .await
            .unwrap();
        drive_goal_turn(hub.clone(), "u_alice".into(), goal.id.clone()).await;
        let after_recover = hub
            .db
            .read({
                let gid = goal.id.clone();
                move |conn| get_goal_sync(conn, "u_alice", &gid)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_recover.status, "blocked");
    }

    #[tokio::test]
    async fn parameter_validation_and_saturating_counters_prevent_overflow_and_bad_inputs() {
        let hub = open_test_hub().await;

        // Invalid goal_ids rejected across service entrypoints.
        let bad_ids = [
            "",
            "   ",
            "gol_",
            "tsk_123456",
            "gol_../passwd",
            "gol_bad space",
            "gol_bad\0nul",
            &format!("gol_{}", "x".repeat(70)),
        ];
        for bid in bad_ids {
            assert_eq!(
                validate_goal_id(bid).unwrap_err().0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                apply_goal_action_service(&hub, "u_alice", bid, "pause", None)
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                complete_goal_service(&hub, "u_alice", bid, "ok", true)
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST
            );
        }

        // Empty / control-char / overlong title, objective, done_criteria, thread_id, risk_tier rejected.
        let invalid_creates = vec![
            CreateGoalInput {
                title: "".into(),
                objective: "ok".into(),
                ..Default::default()
            },
            CreateGoalInput {
                title: "a".repeat(MAX_GOAL_TITLE_BYTES + 1),
                objective: "ok".into(),
                ..Default::default()
            },
            CreateGoalInput {
                title: "bad\0title".into(),
                objective: "ok".into(),
                ..Default::default()
            },
            CreateGoalInput {
                title: "ok".into(),
                objective: "b".repeat(MAX_GOAL_OBJECTIVE_BYTES + 1),
                ..Default::default()
            },
            CreateGoalInput {
                title: "ok".into(),
                objective: "ok".into(),
                done_criteria: Some("c".repeat(MAX_GOAL_CRITERIA_BYTES + 1)),
                ..Default::default()
            },
            CreateGoalInput {
                title: "ok".into(),
                objective: "ok".into(),
                thread_id: Some("bad/../thread".into()),
                ..Default::default()
            },
            CreateGoalInput {
                title: "ok".into(),
                objective: "ok".into(),
                risk_tier: Some(3),
                ..Default::default()
            },
        ];
        for bad in invalid_creates {
            assert_eq!(
                create_goal_service(&hub, "u_alice", bad)
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST
            );
        }

        let valid = create_goal_service(
            &hub,
            "u_alice",
            CreateGoalInput {
                title: "参数边界校验".into(),
                objective: "正常创建用于测试summary和note超长".into(),
                auto_start: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Overlong summary, fact title, reason, and note must be rejected rather than silently accepted.
        assert_eq!(
            complete_goal_service(
                &hub,
                "u_alice",
                &valid.id,
                &"s".repeat(MAX_GOAL_SUMMARY_BYTES + 1),
                true,
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            record_goal_fact_service(
                &hub,
                "u_alice",
                &valid.id,
                "note",
                &"t".repeat(MAX_FACT_TITLE_BYTES + 1),
                json!({}),
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            pause_or_block_goal_service(
                &hub,
                "u_alice",
                &valid.id,
                "blocked",
                &"r".repeat(MAX_GOAL_REASON_BYTES + 1),
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            apply_goal_action_service(
                &hub,
                "u_alice",
                &valid.id,
                "approve",
                Some(&"n".repeat(MAX_GOAL_NOTE_BYTES + 1)),
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );

        // Extreme counter values (`i64::MAX`) do not overflow or panic on `resume` or `cancel` task revision bump.
        let gid_ext = valid.id.clone();
        hub.db
            .write(move |conn| {
                conn.execute(
                    "UPDATE goals SET status = 'blocked', iterations_used = ?2, work_orders_used = ?2 WHERE id = ?1",
                    params![gid_ext, i64::MAX],
                )?;
                conn.execute(
                    "INSERT INTO tasks(id, requester_id, owner_id, goal_id, title, instruction, status, revision, created_at, updated_at)
                     VALUES ('tsk_maxrev', 'u_alice', 'u_alice', ?1, '极大revision', 'noop', 'running', ?2, 1000, 1000)",
                    params![gid_ext, i64::MAX],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        // `resume` with `iterations_used == i64::MAX` cleanly returns BAD_REQUEST without integer overflow panic!
        assert_eq!(
            apply_goal_action_service(&hub, "u_alice", &valid.id, "resume", None)
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        // `cancel` with child task `revision == i64::MAX` saturates cleanly without SQLite integer overflow!
        let canceled = apply_goal_action_service(&hub, "u_alice", &valid.id, "cancel", None)
            .await
            .unwrap();
        assert_eq!(canceled.status, "canceled");
    }
}
