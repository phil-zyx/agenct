//! Hub-native multi-step task chains: deterministic step progression, human gates, and failure pause/retry.
use crate::{
    auth::AuthUser,
    config::{now_unix, truncate_bytes, truncate_head_tail_bytes},
    db::record_audit,
    denied, invalid, nodes, Hub, Result,
};
use axum::{
    extract::{Path, State},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

pub const MIN_CHAIN_STEPS: usize = 2;
pub const MAX_CHAIN_STEPS: usize = 8;
const STEP_CONTEXT_MARKER: &str = "[前序步骤结果 · 第 ";

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CreateChainStepInput {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub instruction: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub sandbox: Option<String>,
    #[serde(default)]
    pub node_id: Option<String>,
    /// `"auto"` (default) or `"human"` (pause for confirmation before running this step).
    #[serde(default)]
    pub gate: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CreateChainInput {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub node_id: Option<String>,
    /// Defaults to `true` (start Step 1 immediately unless Step 1 has `gate="human"`).
    #[serde(default)]
    pub auto_start: Option<bool>,
    #[serde(default)]
    pub steps: Vec<CreateChainStepInput>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChainStepView {
    pub task_id: String,
    pub step_order: i64,
    pub title: String,
    pub status: String,
    pub gate: String,
    pub role: String,
    pub agent: String,
    pub model: String,
    pub sandbox: String,
    pub node_id: String,
    pub blocked_reason: String,
    pub result_preview: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChainView {
    pub id: String,
    pub thread_id: Option<String>,
    pub title: String,
    pub status: String,
    pub pause_reason: String,
    pub total_steps: usize,
    pub completed_steps: usize,
    pub current_step: usize,
    pub created_at: i64,
    pub updated_at: i64,
    pub steps: Vec<ChainStepView>,
}

#[derive(Clone, Debug)]
pub enum ChainTransition {
    /// Quietly activated the next automatic step in the chain.
    Advanced {
        chain_id: String,
        chain_title: String,
        next_task_id: String,
        next_node_id: String,
        next_step_order: i64,
        total_steps: usize,
        next_title: String,
    },
    /// Paused before the next step (either because of `gate="human"` or a manual pause).
    PausedAtGate {
        chain_id: String,
        chain_title: String,
        thread_id: Option<String>,
        finished_step: i64,
        finished_title: String,
        next_step: i64,
        next_title: String,
        pause_reason: String,
    },
    /// Paused because the current step failed.
    FailedPaused {
        chain_id: String,
        chain_title: String,
        thread_id: Option<String>,
        step_order: i64,
        step_title: String,
        pause_reason: String,
    },
    /// All steps in the chain have completed.
    Completed {
        chain_id: String,
        chain_title: String,
        thread_id: Option<String>,
        total_steps: usize,
        summary: String,
    },
}

fn normalize_gate(raw: Option<&str>) -> Result<&'static str> {
    match raw.map(str::trim).unwrap_or("") {
        "" | "auto" => Ok("auto"),
        "human" => Ok("human"),
        _ => Err(invalid("step gate must be 'auto' or 'human'")),
    }
}

fn clean_preview(raw: Option<&str>, max_bytes: usize) -> String {
    let text = raw.unwrap_or("").trim();
    if text.is_empty() {
        return String::new();
    }
    let compact = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    truncate_bytes(&compact, max_bytes)
}

fn load_steps_sync(conn: &Connection, chain_id: &str) -> Result<Vec<ChainStepView>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.step_order, t.title, t.status, t.step_gate,
                COALESCE(j.role, ''), COALESCE(j.agent, ''), COALESCE(j.model, ''),
                COALESCE(j.sandbox, ''), COALESCE(j.node_id, ''),
                t.blocked_reason, t.result, t.updated_at
         FROM tasks t
         LEFT JOIN node_jobs j ON j.task_id = t.id
         WHERE t.chain_id = ?1
         ORDER BY t.step_order ASC",
    )?;
    let rows = stmt
        .query_map([chain_id], |r| {
            let res: Option<String> = r.get(11)?;
            Ok(ChainStepView {
                task_id: r.get(0)?,
                step_order: r.get(1)?,
                title: r.get(2)?,
                status: r.get(3)?,
                gate: r.get(4)?,
                role: r.get(5)?,
                agent: r.get(6)?,
                model: r.get(7)?,
                sandbox: r.get(8)?,
                node_id: r.get(9)?,
                blocked_reason: r.get(10)?,
                result_preview: clean_preview(res.as_deref(), 200),
                updated_at: r.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

struct ChainHeaderRow {
    id: String,
    thread_id: Option<String>,
    title: String,
    status: String,
    pause_reason: String,
    created_at: i64,
    updated_at: i64,
}

fn build_chain_view(hdr: ChainHeaderRow, steps: Vec<ChainStepView>) -> ChainView {
    let total_steps = steps.len();
    let completed_steps = steps
        .iter()
        .filter(|s| matches!(s.status.as_str(), "done" | "canceled"))
        .count();
    let current_step = steps
        .iter()
        .find(|s| matches!(s.status.as_str(), "running" | "failed" | "pending"))
        .map(|s| s.step_order.max(0) as usize)
        .unwrap_or(total_steps);
    ChainView {
        id: hdr.id,
        thread_id: hdr.thread_id,
        title: hdr.title,
        status: hdr.status,
        pause_reason: hdr.pause_reason,
        total_steps,
        completed_steps,
        current_step,
        created_at: hdr.created_at,
        updated_at: hdr.updated_at,
        steps,
    }
}

pub fn get_chain_sync(
    conn: &Connection,
    user_id: &str,
    chain_id: &str,
) -> Result<Option<ChainView>> {
    let row: Option<ChainHeaderRow> = conn
        .query_row(
            "SELECT id, thread_id, title, status, pause_reason, created_at, updated_at
             FROM task_chains WHERE id = ?1 AND user_id = ?2",
            params![chain_id, user_id],
            |r| {
                Ok(ChainHeaderRow {
                    id: r.get(0)?,
                    thread_id: r.get(1)?,
                    title: r.get(2)?,
                    status: r.get(3)?,
                    pause_reason: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            },
        )
        .optional()?;
    let Some(hdr) = row else {
        return Ok(None);
    };
    let steps = load_steps_sync(conn, &hdr.id)?;
    Ok(Some(build_chain_view(hdr, steps)))
}

pub fn list_chains_sync(conn: &Connection, user_id: &str, limit: usize) -> Result<Vec<ChainView>> {
    let lim = limit.clamp(1, 40) as i64;
    let mut stmt = conn.prepare(
        "SELECT id, thread_id, title, status, pause_reason, created_at, updated_at
         FROM task_chains
         WHERE user_id = ?1
         ORDER BY CASE status
             WHEN 'running' THEN 0
             WHEN 'paused' THEN 1
             WHEN 'pending_approval' THEN 2
             ELSE 3
         END, updated_at DESC
         LIMIT ?2",
    )?;
    let headers: Vec<ChainHeaderRow> = stmt
        .query_map(params![user_id, lim], |r| {
            Ok(ChainHeaderRow {
                id: r.get(0)?,
                thread_id: r.get(1)?,
                title: r.get(2)?,
                status: r.get(3)?,
                pause_reason: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(headers.len());
    for hdr in headers {
        let steps = load_steps_sync(conn, &hdr.id)?;
        out.push(build_chain_view(hdr, steps));
    }
    Ok(out)
}

fn prepend_step_context(
    step_order: i64,
    step_title: &str,
    result_content: &str,
    next_instruction: &str,
) -> String {
    let trimmed = result_content.trim();
    if trimmed.is_empty() {
        return next_instruction.to_owned();
    }
    let marker = format!("{STEP_CONTEXT_MARKER}{step_order} 步");
    if next_instruction.contains(&marker) {
        return next_instruction.to_owned();
    }
    let bounded = truncate_head_tail_bytes(trimmed, 650, 1150);
    let combined = format!(
        "{STEP_CONTEXT_MARKER}{step_order} 步「{step_title}」]\n{bounded}\n\n[本步任务]\n{next_instruction}"
    );
    truncate_bytes(&combined, 8000)
}

fn activate_step_in_tx(
    tx: &Transaction<'_>,
    task_id: &str,
    updated_instruction: Option<&str>,
    now: i64,
) -> Result<Option<String>> {
    if let Some(instr) = updated_instruction {
        tx.execute(
            "UPDATE tasks
             SET instruction = ?2, status = 'running', blocked_reason = '',
                 revision = revision + 1, updated_at = ?3
             WHERE id = ?1",
            params![task_id, truncate_bytes(instr, 8000), now],
        )?;
    } else {
        tx.execute(
            "UPDATE tasks
             SET status = 'running', blocked_reason = '',
                 revision = revision + 1, updated_at = ?2
             WHERE id = ?1",
            params![task_id, now],
        )?;
    }
    let rev: i64 = tx.query_row("SELECT revision FROM tasks WHERE id = ?1", [task_id], |r| {
        r.get(0)
    })?;
    tx.execute(
        "UPDATE node_jobs
         SET task_revision = ?2, status = 'queued', lease_hash = NULL, lease_until = NULL,
             stage = '', log_tail = '', updated_at = ?3
         WHERE task_id = ?1",
        params![task_id, rev, now],
    )?;
    let node_id: Option<String> = tx
        .query_row(
            "SELECT node_id FROM node_jobs WHERE task_id = ?1",
            [task_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(node_id)
}

fn build_chain_completion_summary(
    tx: &Transaction<'_>,
    chain_id: &str,
    chain_title: &str,
) -> Result<(usize, String)> {
    let mut stmt = tx.prepare(
        "SELECT step_order, title, status, result
         FROM tasks WHERE chain_id = ?1 ORDER BY step_order ASC",
    )?;
    let rows: Vec<(i64, String, String, Option<String>)> = stmt
        .query_map([chain_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let total = rows.len();
    let mut lines = vec![format!(
        "计划「{chain_title}」共 {total} 步已全部推进完毕："
    )];
    for (ord, title, status, res) in rows {
        let icon = if status == "done" { "✓" } else { "⏭" };
        let preview = clean_preview(res.as_deref(), 160);
        if preview.is_empty() {
            lines.push(format!("- {icon} 第 {ord} 步「{title}」"));
        } else {
            lines.push(format!("- {icon} 第 {ord} 步「{title}」：{preview}"));
        }
    }
    Ok((total, truncate_bytes(&lines.join("\n"), 4000)))
}

/// Creates a multi-step task chain in a single SQLite transaction.
/// By default starts Step 1 immediately unless `auto_start == Some(false)` or Step 1 has `gate == "human"`.
pub async fn create_chain_service(
    hub: &Hub,
    user_id: &str,
    input: CreateChainInput,
) -> Result<ChainView> {
    let title = truncate_bytes(input.title.trim(), 160);
    if title.is_empty() {
        return Err(invalid("plan title is required"));
    }
    if input.steps.len() < MIN_CHAIN_STEPS || input.steps.len() > MAX_CHAIN_STEPS {
        return Err(invalid("plan must contain between 2 and 8 steps"));
    }

    let uid = user_id.to_owned();
    let default_node = input
        .node_id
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
    let auto_start = input.auto_start.unwrap_or(true);
    let steps_input = input.steps;

    let (chain, wake_node_id, activated_task_id) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = now_unix();

            struct PreparedStep {
                title: String,
                instruction: String,
                gate: &'static str,
                node_id: String,
                agent: String,
                role: String,
                model: String,
                effort: String,
                sandbox: String,
            }

            let mut prepared = Vec::with_capacity(steps_input.len());
            for (idx, step) in steps_input.iter().enumerate() {
                let s_title = truncate_bytes(step.title.trim(), 160);
                let s_instr_raw = step.instruction.trim();
                if s_title.is_empty() || s_instr_raw.is_empty() {
                    return Err(invalid("every step must include non-empty title and instruction"));
                }
                let gate = normalize_gate(step.gate.as_deref())?;

                let role_opt = if let Some(raw_role) = step
                    .role
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let norm = crate::brain::normalize_role_name(raw_role)
                        .ok_or_else(|| invalid("invalid role name in plan step"))?;
                    let found = crate::brain::get_role_sync(&tx, &uid, &norm)?;
                    if found.is_none() {
                        return Err(invalid("referenced squad role does not exist"));
                    }
                    found
                } else {
                    None
                };

                let explicit_agent = match step
                    .agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => Some(
                        nodes::normalize_agent_name(raw)
                            .ok_or_else(|| invalid("unsupported agent in plan step"))?
                            .to_owned(),
                    ),
                    None => None,
                };
                let role_agent = role_opt
                    .as_ref()
                    .map(|r| r.agent.trim())
                    .filter(|s| !s.is_empty())
                    .and_then(nodes::normalize_agent_name);
                let agent_overridden = matches!(
                    (explicit_agent.as_deref(), role_agent),
                    (Some(exp), Some(ra)) if !exp.eq_ignore_ascii_case(ra)
                );
                let requested_agent = explicit_agent.or_else(|| role_agent.map(str::to_owned));

                let model = match step
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => nodes::normalize_model_name(raw)?,
                    None if agent_overridden => String::new(),
                    None => role_opt
                        .as_ref()
                        .map(|r| r.model.clone())
                        .unwrap_or_default(),
                };
                let effort = match step
                    .effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => nodes::normalize_effort(raw)?,
                    None if agent_overridden => String::new(),
                    None => role_opt
                        .as_ref()
                        .map(|r| r.effort.clone())
                        .unwrap_or_default(),
                };
                let sandbox = match step
                    .sandbox
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => nodes::normalize_job_sandbox(raw)?,
                    None => role_opt
                        .as_ref()
                        .map(|r| r.sandbox.clone())
                        .unwrap_or_default(),
                };
                let pref_node = step
                    .node_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or(default_node.as_deref())
                    .or_else(|| {
                        role_opt
                            .as_ref()
                            .map(|r| r.node_id.trim())
                            .filter(|s| !s.is_empty())
                    });
                let route_hint = format!("{title} {s_title} {s_instr_raw}");
                let node = nodes::pick_node_for_task_with_agent_sync(
                    &tx,
                    &uid,
                    pref_node,
                    false,
                    Some(&route_hint),
                    requested_agent.as_deref(),
                )?
                .ok_or_else(|| {
                    if idx == 0 {
                        invalid("no available execution node matches plan step requirements")
                    } else {
                        invalid("no available execution node for one of the plan steps")
                    }
                })?;
                if let Some(ag) = requested_agent.as_deref() {
                    if !nodes::node_supports_agent(&node, ag) {
                        return Err(invalid("target node does not support step agent"));
                    }
                }
                let job_agent = requested_agent
                    .as_deref()
                    .unwrap_or(node.default_agent.as_str())
                    .to_owned();
                let full_instr = truncate_bytes(
                    &crate::brain::format_role_instruction(role_opt.as_ref(), s_instr_raw),
                    8000,
                );
                prepared.push(PreparedStep {
                    title: s_title,
                    instruction: full_instr,
                    gate,
                    node_id: node.id,
                    agent: job_agent,
                    role: role_opt.map(|r| r.name).unwrap_or_default(),
                    model,
                    effort,
                    sandbox,
                });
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
                        params![new_tid, uid, truncate_bytes(&title, 80), prepared[0].node_id, now],
                    )?;
                    new_tid
                }
            } else {
                let new_tid = format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8]);
                tx.execute(
                    "INSERT INTO threads(id, user_id, title, status, summary, node_id, turn_count, updated_at)
                     VALUES (?1, ?2, ?3, 'active', '', ?4, 0, ?5)",
                    params![new_tid, uid, truncate_bytes(&title, 80), prepared[0].node_id, now],
                )?;
                new_tid
            };

            let start_now = auto_start && prepared[0].gate != "human";
            let chain_id = format!("chn_{}", &Uuid::new_v4().simple().to_string()[..10]);
            let initial_status = if start_now {
                "running"
            } else {
                "pending_approval"
            };
            let pause_reason = if start_now {
                ""
            } else {
                "等待确认后启动第 1 步"
            };
            tx.execute(
                "INSERT INTO task_chains(id, user_id, thread_id, title, status, pause_reason, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![chain_id, uid, thread_id, title, initial_status, pause_reason, now],
            )?;

            let mut wake_node_id = None;
            let mut activated_task_id = None;
            let total = prepared.len();
            for (idx, step) in prepared.into_iter().enumerate() {
                let step_order = (idx + 1) as i64;
                let task_id = format!("tsk_{}", &Uuid::new_v4().simple().to_string()[..12]);
                let is_first_active = idx == 0 && start_now;
                let task_status = if is_first_active { "running" } else { "pending" };
                let rev: i64 = if is_first_active { 1 } else { 0 };
                let stage = if is_first_active {
                    ""
                } else if idx == 0 {
                    "待确认启动"
                } else {
                    "等待前序步骤"
                };
                tx.execute(
                    "INSERT INTO tasks(id, requester_id, owner_id, thread_id, chain_id, step_order, step_gate,
                                       title, instruction, status, revision, on_complete, callback_depth, created_at, updated_at)
                     VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '', 0, ?11, ?11)",
                    params![
                        task_id,
                        uid,
                        thread_id,
                        chain_id,
                        step_order,
                        step.gate,
                        step.title,
                        step.instruction,
                        task_status,
                        rev,
                        now
                    ],
                )?;
                tx.execute(
                    "INSERT INTO node_jobs(task_id, user_id, node_id, agent, role, model, effort, sandbox,
                                           task_revision, authorization, status, stage, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'manual', 'queued', ?10, ?11)",
                    params![
                        task_id,
                        uid,
                        step.node_id,
                        step.agent,
                        step.role,
                        step.model,
                        step.effort,
                        step.sandbox,
                        rev,
                        stage,
                        now
                    ],
                )?;
                if is_first_active {
                    wake_node_id = Some(step.node_id);
                    activated_task_id = Some(task_id);
                }
            }

            record_audit(
                &tx,
                &uid,
                "chain_create",
                initial_status,
                &title,
                &format!("chain={chain_id} steps={total} start_now={start_now}"),
            )?;
            let view = get_chain_sync(&tx, &uid, &chain_id)?
                .ok_or_else(|| invalid("failed to reload created chain"))?;
            tx.commit()?;
            Ok((view, wake_node_id, activated_task_id))
        })
        .await?;

    if let Some(nid) = wake_node_id {
        hub.node_waiters.notify(user_id, &nid);
    }
    hub.events.emit(
        user_id,
        "chain",
        json!({"chain_id": chain.id, "status": chain.status, "action": "created"}),
    );
    if let Some(tid) = activated_task_id {
        hub.events.emit(
            user_id,
            "task",
            json!({"task_id": tid, "chain_id": chain.id, "status": "running"}),
        );
    }
    Ok(chain)
}

/// Deterministic chain transition called inside `nodes::submit_result` in the same DB transaction.
pub fn on_task_finished_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    final_status: &str,
    result_content: &str,
    now: i64,
) -> Result<Option<ChainTransition>> {
    let task_meta: Option<(Option<String>, i64, String)> = tx
        .query_row(
            "SELECT chain_id, step_order, title FROM tasks WHERE id = ?1 AND owner_id = ?2",
            params![task_id, user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((Some(chain_id), step_order, step_title)) = task_meta else {
        return Ok(None);
    };

    let chain_row: Option<(String, Option<String>, String)> = tx
        .query_row(
            "SELECT title, thread_id, status FROM task_chains WHERE id = ?1 AND user_id = ?2",
            params![chain_id, user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((chain_title, thread_id, chain_status)) = chain_row else {
        return Ok(None);
    };
    if matches!(chain_status.as_str(), "done" | "canceled") {
        return Ok(None);
    }

    if final_status == "failed" {
        let reason = format!("第 {step_order} 步「{step_title}」执行失败");
        tx.execute(
            "UPDATE task_chains SET status = 'paused', pause_reason = ?2, updated_at = ?3
             WHERE id = ?1",
            params![chain_id, reason, now],
        )?;
        record_audit(
            tx,
            user_id,
            "chain_paused",
            "failed",
            &chain_title,
            &format!("chain={chain_id} step={step_order} task={task_id}"),
        )?;
        return Ok(Some(ChainTransition::FailedPaused {
            chain_id,
            chain_title,
            thread_id,
            step_order,
            step_title,
            pause_reason: reason,
        }));
    }

    if final_status != "done" {
        return Ok(None);
    }

    let total_steps: i64 = tx.query_row(
        "SELECT COUNT(*) FROM tasks WHERE chain_id = ?1",
        [&chain_id],
        |r| r.get(0),
    )?;
    let next_step: Option<(String, i64, String, String, String)> = tx
        .query_row(
            "SELECT id, step_order, title, instruction, step_gate
             FROM tasks
             WHERE chain_id = ?1 AND step_order > ?2 AND status = 'pending'
             ORDER BY step_order ASC LIMIT 1",
            params![chain_id, step_order],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;

    let Some((next_task_id, next_order, next_title, next_instr, next_gate)) = next_step else {
        tx.execute(
            "UPDATE task_chains SET status = 'done', pause_reason = '', updated_at = ?2
             WHERE id = ?1",
            params![chain_id, now],
        )?;
        let (total, summary) = build_chain_completion_summary(tx, &chain_id, &chain_title)?;
        record_audit(
            tx,
            user_id,
            "chain_done",
            "ok",
            &chain_title,
            &format!("chain={chain_id} steps={total}"),
        )?;
        return Ok(Some(ChainTransition::Completed {
            chain_id,
            chain_title,
            thread_id,
            total_steps: total,
            summary,
        }));
    };

    let enriched_instr = prepend_step_context(step_order, &step_title, result_content, &next_instr);
    if chain_status == "paused" || next_gate == "human" {
        tx.execute(
            "UPDATE tasks SET instruction = ?2, updated_at = ?3 WHERE id = ?1",
            params![next_task_id, enriched_instr, now],
        )?;
        let reason = if next_gate == "human" {
            format!(
                "第 {step_order} 步「{step_title}」已完成，等待确认后继续第 {next_order} 步「{next_title}」"
            )
        } else {
            format!("计划已暂停，等待恢复执行第 {next_order} 步「{next_title}」")
        };
        tx.execute(
            "UPDATE task_chains SET status = 'paused', pause_reason = ?2, updated_at = ?3
             WHERE id = ?1",
            params![chain_id, reason, now],
        )?;
        record_audit(
            tx,
            user_id,
            "chain_gate",
            "paused",
            &chain_title,
            &format!("chain={chain_id} before_step={next_order}"),
        )?;
        return Ok(Some(ChainTransition::PausedAtGate {
            chain_id,
            chain_title,
            thread_id,
            finished_step: step_order,
            finished_title: step_title,
            next_step: next_order,
            next_title,
            pause_reason: reason,
        }));
    }

    let next_node_id =
        activate_step_in_tx(tx, &next_task_id, Some(&enriched_instr), now)?.unwrap_or_default();
    tx.execute(
        "UPDATE task_chains SET status = 'running', pause_reason = '', updated_at = ?2
         WHERE id = ?1",
        params![chain_id, now],
    )?;
    record_audit(
        tx,
        user_id,
        "chain_advance",
        "ok",
        &chain_title,
        &format!("chain={chain_id} step={next_order}/{total_steps} task={next_task_id}"),
    )?;
    Ok(Some(ChainTransition::Advanced {
        chain_id,
        chain_title,
        next_task_id,
        next_node_id,
        next_step_order: next_order,
        total_steps: total_steps.max(0) as usize,
        next_title,
    }))
}

/// If a task belongs to a paused chain and is manually retried/elevated, mark its chain running again.
pub fn resume_chain_if_paused_for_task_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    now: i64,
) -> Result<Option<String>> {
    let cid: Option<String> = tx
        .query_row(
            "SELECT chain_id FROM tasks WHERE id = ?1 AND owner_id = ?2",
            params![task_id, user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(chain_id) = cid else {
        return Ok(None);
    };
    let changed = tx.execute(
        "UPDATE task_chains SET status = 'running', pause_reason = '', updated_at = ?3
         WHERE id = ?1 AND user_id = ?2 AND status IN ('paused', 'pending_approval')",
        params![chain_id, user_id, now],
    )?;
    Ok((changed > 0).then_some(chain_id))
}

/// Marks any `running` chain whose active task was canceled or failed as `paused`.
pub fn pause_chain_for_task_in_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    task_id: &str,
    reason: &str,
    now: i64,
) -> Result<Option<String>> {
    let cid: Option<String> = tx
        .query_row(
            "SELECT chain_id FROM tasks WHERE id = ?1 AND owner_id = ?2",
            params![task_id, user_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(chain_id) = cid else {
        return Ok(None);
    };
    let changed = tx.execute(
        "UPDATE task_chains SET status = 'paused', pause_reason = ?3, updated_at = ?4
         WHERE id = ?1 AND user_id = ?2 AND status = 'running'",
        params![chain_id, user_id, truncate_bytes(reason, 240), now],
    )?;
    Ok((changed > 0).then_some(chain_id))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainActionInput {
    /// `"approve"` | `"resume"` | `"pause"` | `"retry_step"` | `"skip_step"` | `"cancel"`
    pub action: String,
}

pub async fn apply_chain_action_service(
    hub: &Hub,
    user_id: &str,
    chain_id: &str,
    action: &str,
) -> Result<ChainView> {
    let uid = user_id.to_owned();
    let cid = chain_id.to_owned();
    let act = action.trim().to_ascii_lowercase();
    if !matches!(
        act.as_str(),
        "approve" | "resume" | "pause" | "retry_step" | "skip_step" | "cancel"
    ) {
        return Err(invalid("unsupported chain action"));
    }

    let (view, notify_nodes, affected_tasks) = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = now_unix();
            let header: Option<(String, String)> = tx
                .query_row(
                    "SELECT title, status FROM task_chains WHERE id = ?1 AND user_id = ?2",
                    params![cid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((chain_title, chain_status)) = header else {
                return Err(denied());
            };

            let mut notify_nodes: Vec<String> = Vec::new();
            let mut affected_tasks: Vec<(String, &'static str)> = Vec::new();

            match act.as_str() {
                "approve" | "resume" => {
                    if !matches!(chain_status.as_str(), "pending_approval" | "paused") {
                        return Err(invalid("chain is not waiting for approval or paused"));
                    }
                    let has_running: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM tasks WHERE chain_id = ?1 AND status = 'running')",
                        [&cid],
                        |r| r.get(0),
                    )?;
                    if has_running {
                        tx.execute(
                            "UPDATE task_chains SET status = 'running', pause_reason = '', updated_at = ?2
                             WHERE id = ?1",
                            params![cid, now],
                        )?;
                    } else {
                        let first_uncompleted: Option<(String, String)> = tx
                            .query_row(
                                "SELECT id, status FROM tasks
                                 WHERE chain_id = ?1 AND status IN ('failed', 'pending')
                                 ORDER BY step_order ASC LIMIT 1",
                                [&cid],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .optional()?;
                        let Some((next_tid, next_st)) = first_uncompleted else {
                            tx.execute(
                                "UPDATE task_chains SET status = 'done', pause_reason = '', updated_at = ?2
                                 WHERE id = ?1",
                                params![cid, now],
                            )?;
                            record_audit(&tx, &uid, "chain_resume", "done", &chain_title, &cid)?;
                            let view = get_chain_sync(&tx, &uid, &cid)?.ok_or_else(denied)?;
                            tx.commit()?;
                            return Ok((view, notify_nodes, affected_tasks));
                        };
                        if next_st == "failed" {
                            return Err(invalid(
                                "当前有失败步骤，请先执行「重试本步」或「跳过本步」",
                            ));
                        }
                        if let Some(nid) = activate_step_in_tx(&tx, &next_tid, None, now)? {
                            notify_nodes.push(nid);
                        }
                        affected_tasks.push((next_tid, "running"));
                        tx.execute(
                            "UPDATE task_chains SET status = 'running', pause_reason = '', updated_at = ?2
                             WHERE id = ?1",
                            params![cid, now],
                        )?;
                    }
                    record_audit(&tx, &uid, "chain_resume", "running", &chain_title, &cid)?;
                }
                "pause" => {
                    if chain_status != "running" {
                        return Err(invalid("only running chains can be paused"));
                    }
                    tx.execute(
                        "UPDATE task_chains SET status = 'paused', pause_reason = '已手动暂停', updated_at = ?2
                         WHERE id = ?1",
                        params![cid, now],
                    )?;
                    record_audit(&tx, &uid, "chain_pause", "paused", &chain_title, &cid)?;
                }
                "retry_step" => {
                    if matches!(chain_status.as_str(), "done" | "canceled") {
                        return Err(invalid("completed or canceled chain cannot retry step"));
                    }
                    let has_running: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM tasks WHERE chain_id = ?1 AND status = 'running')",
                        [&cid],
                        |r| r.get(0),
                    )?;
                    if has_running {
                        return Err(invalid("a step is already running in this chain"));
                    }
                    struct FailedStepRow {
                        tid: String,
                        rev: i64,
                        instr: String,
                        ex_node: Option<String>,
                        ex_agent: String,
                        ex_role: String,
                        ex_model: String,
                        ex_effort: String,
                        ex_sandbox: String,
                    }
                    let failed_row: Option<FailedStepRow> = tx
                        .query_row(
                            "SELECT t.id, t.revision, t.instruction,
                                    j.node_id, COALESCE(j.agent, ''), COALESCE(j.role, ''),
                                    COALESCE(j.model, ''), COALESCE(j.effort, ''), COALESCE(j.sandbox, '')
                             FROM tasks t
                             LEFT JOIN node_jobs j ON j.task_id = t.id
                             WHERE t.chain_id = ?1 AND t.status = 'failed'
                             ORDER BY t.step_order ASC LIMIT 1",
                            [&cid],
                            |r| {
                                Ok(FailedStepRow {
                                    tid: r.get(0)?,
                                    rev: r.get(1)?,
                                    instr: r.get(2)?,
                                    ex_node: r.get(3)?,
                                    ex_agent: r.get(4)?,
                                    ex_role: r.get(5)?,
                                    ex_model: r.get(6)?,
                                    ex_effort: r.get(7)?,
                                    ex_sandbox: r.get(8)?,
                                })
                            },
                        )
                        .optional()?;
                    let Some(FailedStepRow {
                        tid,
                        rev,
                        instr,
                        ex_node,
                        ex_agent,
                        ex_role,
                        ex_model,
                        ex_effort,
                        ex_sandbox,
                    }) = failed_row
                    else {
                        return Err(invalid("no failed step to retry in this chain"));
                    };
                    let resolved = crate::collab::resolve_retry_dispatch_in_tx(
                        &tx,
                        &uid,
                        &instr,
                        None,
                        ex_node.as_deref(),
                        &ex_agent,
                        &ex_role,
                        &ex_model,
                        &ex_effort,
                        &ex_sandbox,
                        false,
                    )?;
                    let next_rev = rev + 1;
                    tx.execute(
                        "UPDATE tasks SET status = 'running', blocked_reason = '', revision = ?2, updated_at = ?3
                         WHERE id = ?1",
                        params![tid, next_rev, now],
                    )?;
                    tx.execute(
                        "INSERT INTO node_jobs(task_id, user_id, node_id, agent, role, model, effort, sandbox,
                                               task_revision, authorization, status, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'manual', 'queued', ?10)
                         ON CONFLICT(task_id) DO UPDATE SET
                           node_id = excluded.node_id,
                           agent = excluded.agent,
                           role = excluded.role,
                           model = excluded.model,
                           effort = excluded.effort,
                           sandbox = excluded.sandbox,
                           task_revision = excluded.task_revision,
                           status = 'queued',
                           lease_hash = NULL,
                           lease_until = NULL,
                           stage = '',
                           log_tail = '',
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
                        "UPDATE task_chains SET status = 'running', pause_reason = '', updated_at = ?2
                         WHERE id = ?1",
                        params![cid, now],
                    )?;
                    notify_nodes.push(resolved.node.id);
                    affected_tasks.push((tid.clone(), "running"));
                    record_audit(
                        &tx,
                        &uid,
                        "chain_retry_step",
                        "running",
                        &chain_title,
                        &format!("chain={cid} task={tid}"),
                    )?;
                }
                "skip_step" => {
                    if matches!(chain_status.as_str(), "done" | "canceled") {
                        return Err(invalid("completed or canceled chain cannot skip step"));
                    }
                    let has_running: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM tasks WHERE chain_id = ?1 AND status = 'running')",
                        [&cid],
                        |r| r.get(0),
                    )?;
                    if has_running {
                        return Err(invalid("pause or wait for the running step before skipping"));
                    }
                    let target: Option<(String, i64, String)> = tx
                        .query_row(
                            "SELECT id, step_order, title FROM tasks
                             WHERE chain_id = ?1 AND status IN ('failed', 'pending')
                             ORDER BY step_order ASC LIMIT 1",
                            [&cid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()?;
                    let Some((skip_tid, skip_ord, skip_title)) = target else {
                        return Err(invalid("no remaining step to skip"));
                    };
                    tx.execute(
                        "UPDATE tasks SET status = 'canceled', result = '已跳过此步骤',
                                 revision = revision + 1, updated_at = ?2
                         WHERE id = ?1",
                        params![skip_tid, now],
                    )?;
                    tx.execute(
                        "UPDATE node_jobs SET status = 'failed', lease_hash = NULL, lease_until = NULL, updated_at = ?2
                         WHERE task_id = ?1",
                        params![skip_tid, now],
                    )?;
                    affected_tasks.push((skip_tid, "canceled"));

                    let next_pending: Option<(String, i64, String, String)> = tx
                        .query_row(
                            "SELECT id, step_order, title, step_gate FROM tasks
                             WHERE chain_id = ?1 AND step_order > ?2 AND status = 'pending'
                             ORDER BY step_order ASC LIMIT 1",
                            params![cid, skip_ord],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()?;
                    match next_pending {
                        Some((_next_tid, next_ord, next_title, next_gate)) if next_gate == "human" => {
                            let reason = format!(
                                "已跳过第 {skip_ord} 步「{skip_title}」，等待确认后继续第 {next_ord} 步「{next_title}」"
                            );
                            tx.execute(
                                "UPDATE task_chains SET status = 'paused', pause_reason = ?2, updated_at = ?3
                                 WHERE id = ?1",
                                params![cid, reason, now],
                            )?;
                        }
                        Some((next_tid, _, _, _)) => {
                            if let Some(nid) = activate_step_in_tx(&tx, &next_tid, None, now)? {
                                notify_nodes.push(nid);
                            }
                            affected_tasks.push((next_tid, "running"));
                            tx.execute(
                                "UPDATE task_chains SET status = 'running', pause_reason = '', updated_at = ?2
                                 WHERE id = ?1",
                                params![cid, now],
                            )?;
                        }
                        None => {
                            tx.execute(
                                "UPDATE task_chains SET status = 'done', pause_reason = '', updated_at = ?2
                                 WHERE id = ?1",
                                params![cid, now],
                            )?;
                        }
                    }
                    record_audit(
                        &tx,
                        &uid,
                        "chain_skip_step",
                        "ok",
                        &chain_title,
                        &format!("chain={cid} skipped_step={skip_ord}"),
                    )?;
                }
                "cancel" => {
                    if matches!(chain_status.as_str(), "done" | "canceled") {
                        return Err(invalid("chain is already finished"));
                    }
                    let mut stmt = tx.prepare(
                        "SELECT t.id, j.node_id
                         FROM tasks t
                         LEFT JOIN node_jobs j ON j.task_id = t.id
                         WHERE t.chain_id = ?1 AND t.status IN ('pending', 'running')",
                    )?;
                    let active_rows: Vec<(String, Option<String>)> = stmt
                        .query_map([&cid], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    drop(stmt);
                    for (tid, nid) in active_rows {
                        affected_tasks.push((tid, "canceled"));
                        if let Some(n) = nid {
                            if !notify_nodes.contains(&n) {
                                notify_nodes.push(n);
                            }
                        }
                    }
                    tx.execute(
                        "UPDATE tasks SET status = 'canceled', revision = revision + 1, updated_at = ?2
                         WHERE chain_id = ?1 AND status IN ('pending', 'running')",
                        params![cid, now],
                    )?;
                    tx.execute(
                        "UPDATE node_jobs SET status = 'failed', lease_hash = NULL, lease_until = NULL, updated_at = ?2
                         WHERE task_id IN (SELECT id FROM tasks WHERE chain_id = ?1)
                           AND status IN ('queued', 'running')",
                        params![cid, now],
                    )?;
                    tx.execute(
                        "UPDATE task_chains SET status = 'canceled', pause_reason = '', updated_at = ?2
                         WHERE id = ?1",
                        params![cid, now],
                    )?;
                    record_audit(&tx, &uid, "chain_cancel", "canceled", &chain_title, &cid)?;
                }
                _ => unreachable!(),
            }

            let view = get_chain_sync(&tx, &uid, &cid)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok((view, notify_nodes, affected_tasks))
        })
        .await?;

    for nid in notify_nodes {
        hub.node_waiters.notify(user_id, &nid);
    }
    hub.events.emit(
        user_id,
        "chain",
        json!({"chain_id": view.id, "status": view.status, "action": action}),
    );
    for (tid, st) in affected_tasks {
        hub.events.emit(
            user_id,
            "task",
            json!({"task_id": tid, "chain_id": view.id, "status": st}),
        );
    }
    Ok(view)
}

pub async fn chain_action(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(chain_id): Path<String>,
    Json(input): Json<ChainActionInput>,
) -> Result<Json<ChainView>> {
    apply_chain_action_service(&hub, &user.id, &chain_id, &input.action)
        .await
        .map(Json)
}
