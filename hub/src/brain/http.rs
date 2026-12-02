//! Brain HTTP handlers: bootstrap payload, message pagination, FTS5 search, thread CRUD, and chat entry.
use super::{
    compact,
    profile::{read_compaction_state_sync, read_profile_sync},
    prompt,
    roles::list_roles_sync,
    threads::list_threads_sync,
    turn::{start_turn, StartTurnResult},
};
use crate::{
    auth::AuthUser,
    automation,
    config::{now_unix, truncate_bytes},
    denied, invalid, nodes, Hub, Result,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

/// Single initial payload for the frontend (replaces 7 parallel polling requests).
pub async fn bootstrap(State(hub): State<Hub>, AuthUser(user): AuthUser) -> Result<Json<Value>> {
    let uid = user.id.clone();

    let data = hub
        .db
        .read(move |conn| {
            let profile = read_profile_sync(conn, &uid)?;
            let roles = list_roles_sync(conn, &uid)?;
            let threads = list_threads_sync(conn, &uid)?;
            let node_list = nodes::list_nodes_sync(conn, &uid)?;
            let projects = crate::projects::list_projects_sync(conn, &uid)?;
            let goals = crate::goals::list_goals_sync(conn, &uid, 20)?;
            let permissions = automation::read_permissions_sync(conn, &uid)?;
            let rules = automation::list_rules_sync(conn, &uid)?;
            let crons = automation::list_crons_sync(conn, &uid)?;

            let mut msg_stmt = conn.prepare(
                "SELECT id, peer_id, thread_id, role, content, request_id, status, reply_to, created_at FROM (
                    SELECT id, peer_id, thread_id, role, content, request_id, status, reply_to, created_at
                    FROM messages WHERE user_id = ?1
                    ORDER BY id DESC LIMIT 61
                 ) ORDER BY id ASC",
            )?;
            let mut messages: Vec<Value> = msg_stmt
                .query_map([&uid], |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "peer_id": r.get::<_, Option<String>>(1)?,
                        "thread_id": r.get::<_, Option<String>>(2)?,
                        "role": r.get::<_, String>(3)?,
                        "content": r.get::<_, String>(4)?,
                        "request_id": r.get::<_, Option<String>>(5)?,
                        "status": r.get::<_, String>(6)?,
                        "reply_to": r.get::<_, Option<i64>>(7)?,
                        "created_at": r.get::<_, i64>(8)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let has_more_messages = messages.len() > 60;
            if has_more_messages {
                messages.remove(0);
            }

            let mut task_stmt = conn.prepare(
                "SELECT t.id, t.requester_id, t.owner_id, t.thread_id, t.title, t.instruction, t.status,
                        t.result, t.blocked_reason, t.revision, t.updated_at,
                        j.node_id, j.status, j.stage, j.log_tail, j.role, j.agent, j.model, j.sandbox,
                        ou.display_name, t.goal_id,
                        t.project_id, t.target_branch, t.receipt_json,
                        EXISTS(SELECT 1 FROM goals g WHERE g.id = t.goal_id AND g.user_id = ?1),
                        EXISTS(SELECT 1 FROM projects p WHERE p.id = t.project_id AND (p.owner_id = ?1 OR p.scope = 'group'))
                 FROM tasks t
                 LEFT JOIN node_jobs j ON j.task_id = t.id
                 LEFT JOIN users ou ON ou.id = t.owner_id
                 WHERE t.owner_id = ?1 OR t.requester_id = ?1
                 ORDER BY t.updated_at DESC LIMIT 40",
            )?;
            let tasks: Vec<Value> = task_stmt
                .query_map([&uid], |r| {
                    let (tid, owner_id, title, raw_status): (String, String, String, String) =
                        (r.get(0)?, r.get(2)?, r.get(4)?, r.get(6)?);
                    let is_owner = owner_id == uid;
                    let peer_delivered = !is_owner
                        && raw_status == "done"
                        && crate::collab::has_peer_delivery_sync(conn, &owner_id, &uid, &tid, &title)
                            .unwrap_or(false);
                    let (goal_vis, proj_vis) = (r.get::<_, i64>(24)? != 0, r.get::<_, i64>(25)? != 0);
                    let visible_status = if !is_owner && raw_status == "done" && !peer_delivered {
                        "pending".to_owned()
                    } else {
                        raw_status
                    };
                    let receipt_val = if is_owner {
                        crate::receipt::parse_receipt_json(&r.get::<_, String>(23)?)
                            .and_then(|rec| serde_json::to_value(rec).ok())
                            .unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    };
                    Ok(json!({
                        "id": tid,
                        "requester_id": r.get::<_, String>(1)?,
                        "owner_id": owner_id,
                        "thread_id": if is_owner { r.get::<_, Option<String>>(3)? } else { None },
                        "title": title,
                        "instruction": r.get::<_, String>(5)?,
                        "status": visible_status,
                        "result": if is_owner || peer_delivered { r.get::<_, Option<String>>(7)? } else { None },
                        "blocked_reason": if is_owner { r.get::<_, String>(8)? } else { String::new() },
                        "revision": r.get::<_, i64>(9)?,
                        "updated_at": r.get::<_, i64>(10)?,
                        "node_id": if is_owner { r.get::<_, Option<String>>(11)? } else { None },
                        "job_status": if is_owner { r.get::<_, Option<String>>(12)? } else { None },
                        "stage": if is_owner { r.get::<_, Option<String>>(13)? } else { None },
                        "log_tail": if is_owner { r.get::<_, Option<String>>(14)? } else { None },
                        "role": if is_owner { r.get::<_, Option<String>>(15)? } else { None },
                        "agent": if is_owner { r.get::<_, Option<String>>(16)? } else { None },
                        "model": if is_owner { r.get::<_, Option<String>>(17)? } else { None },
                        "sandbox": if is_owner { r.get::<_, Option<String>>(18)? } else { None },
                        "owner_name": r.get::<_, Option<String>>(19)?,
                        "goal_id": if is_owner || goal_vis { r.get::<_, Option<String>>(20)? } else { None },
                        "project_id": if is_owner || proj_vis { r.get::<_, Option<String>>(21)? } else { None },
                        "target_branch": if is_owner || proj_vis { r.get::<_, String>(22)? } else { String::new() },
                        "receipt": receipt_val,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut audit_stmt = conn.prepare(
                "SELECT id, action, status, title, detail, created_at
                 FROM audit_logs WHERE user_id = ?1 ORDER BY id DESC LIMIT 40",
            )?;
            let audit_logs: Vec<Value> = audit_stmt
                .query_map([&uid], |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "action": r.get::<_, String>(1)?,
                        "status": r.get::<_, String>(2)?,
                        "title": r.get::<_, String>(3)?,
                        "detail": r.get::<_, String>(4)?,
                        "created_at": r.get::<_, i64>(5)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut contact_stmt = conn.prepare(
                "SELECT id, username, display_name FROM users
                 WHERE status='active' AND id != ?1 ORDER BY username ASC",
            )?;
            let contacts: Vec<Value> = contact_stmt
                .query_map([&uid], |r| {
                    Ok(json!({
                        "id": r.get::<_, String>(0)?,
                        "username": r.get::<_, String>(1)?,
                        "display_name": r.get::<_, String>(2)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let (rolling_summary, compacted_msg_id) = read_compaction_state_sync(conn, &uid)?;
            let (uncompacted_messages, uncompacted_bytes): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(content AS BLOB))), 0)
                 FROM messages WHERE user_id = ?1 AND status = 'complete' AND id > ?2",
                params![&uid, compacted_msg_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let total_messages: i64 = conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE user_id = ?1 AND status = 'complete'",
                [&uid],
                |r| r.get(0),
            )?;
            let summary_trimmed = rolling_summary.trim();
            let context_stats = json!({
                "soul_bytes": profile.soul_md.len(),
                "soul_budget_bytes": prompt::SOUL_PROMPT_BUDGET_BYTES,
                "memory_bytes": profile.memory_md.len(),
                "memory_budget_bytes": prompt::MEMORY_PROMPT_BUDGET_BYTES,
                "summary_bytes": summary_trimmed.len(),
                "summary_budget_bytes": prompt::SUMMARY_PROMPT_BUDGET_BYTES,
                "has_rolling_summary": !summary_trimmed.is_empty(),
                "compacted_msg_id": compacted_msg_id,
                "uncompacted_messages": uncompacted_messages,
                "uncompacted_bytes": uncompacted_bytes,
                "compact_trigger_messages": compact::COMPACT_KEEP_RECENT + compact::COMPACT_MIN_BATCH,
                "compact_keep_recent": compact::COMPACT_KEEP_RECENT,
                "total_messages": total_messages,
            });

            const CST_OFFSET: i64 = 8 * 3600;
            const HEATMAP_DAYS: usize = 84;
            let today_day = (now_unix() + CST_OFFSET).div_euclid(86_400);
            let start_day = today_day - (HEATMAP_DAYS as i64 - 1);
            let since_ts = start_day * 86_400 - CST_OFFSET;
            let mut buckets = vec![[0u32; 3]; HEATMAP_DAYS];

            let mut hm_msg_stmt = conn.prepare(
                "SELECT (created_at + 28800) / 86400 AS d, COUNT(*)
                 FROM messages
                 WHERE user_id = ?1 AND role = 'user' AND status = 'complete' AND created_at >= ?2
                 GROUP BY d",
            )?;
            for row in hm_msg_stmt.query_map(params![&uid, since_ts], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })? {
                let (d, cnt) = row?;
                if (start_day..=today_day).contains(&d) {
                    buckets[(d - start_day) as usize][0] = cnt.max(0) as u32;
                }
            }

            let mut hm_task_stmt = conn.prepare(
                "SELECT (updated_at + 28800) / 86400 AS d, COUNT(*)
                 FROM tasks
                 WHERE owner_id = ?1 AND status = 'done' AND updated_at >= ?2
                 GROUP BY d",
            )?;
            for row in hm_task_stmt.query_map(params![&uid, since_ts], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })? {
                let (d, cnt) = row?;
                if (start_day..=today_day).contains(&d) {
                    buckets[(d - start_day) as usize][1] = cnt.max(0) as u32;
                }
            }

            let mut hm_cron_stmt = conn.prepare(
                "SELECT (created_at + 28800) / 86400 AS d, COUNT(*)
                 FROM audit_logs
                 WHERE user_id = ?1 AND action = 'cron_run' AND status = 'ok' AND created_at >= ?2
                 GROUP BY d",
            )?;
            for row in hm_cron_stmt.query_map(params![&uid, since_ts], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })? {
                let (d, cnt) = row?;
                if (start_day..=today_day).contains(&d) {
                    buckets[(d - start_day) as usize][2] = cnt.max(0) as u32;
                }
            }

            let mut active_days: u32 = 0;
            let mut total_chats: u32 = 0;
            let mut total_tasks: u32 = 0;
            let mut total_crons: u32 = 0;
            for b in &buckets {
                total_chats += b[0];
                total_tasks += b[1];
                total_crons += b[2];
                if b[0] + b[1] + b[2] > 0 {
                    active_days += 1;
                }
            }
            let today_sum = buckets[HEATMAP_DAYS - 1].iter().sum::<u32>();
            let mut streak_days: u32 = 0;
            let mut idx_opt = if today_sum > 0 {
                Some(HEATMAP_DAYS - 1)
            } else {
                HEATMAP_DAYS.checked_sub(2)
            };
            while let Some(i) = idx_opt {
                if buckets[i].iter().sum::<u32>() == 0 {
                    break;
                }
                streak_days += 1;
                idx_opt = i.checked_sub(1);
            }

            let activity_heatmap = json!({
                "start_day": start_day,
                "today_day": today_day,
                "days": buckets,
                "active_days": active_days,
                "streak_days": streak_days,
                "total_chats": total_chats,
                "total_tasks": total_tasks,
                "total_crons": total_crons,
            });

            Ok(json!({
                "profile": profile,
                "roles": roles,
                "threads": threads,
                "messages": messages,
                "has_more_messages": has_more_messages,
                "tasks": tasks,
                "projects": projects,
                "goals": goals,
                "nodes": node_list,
                "permissions": permissions,
                "rules": rules,
                "crons": crons,
                "audit_logs": audit_logs,
                "contacts": contacts,
                "context_stats": context_stats,
                "activity_heatmap": activity_heatmap,
            }))
        })
        .await?;

    let mut out = data;
    out["user"] = json!(user);
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct ListMessagesQuery {
    pub before_id: Option<i64>,
    pub thread_id: Option<String>,
    pub limit: Option<i64>,
}

/// Cursor-based message pagination with optional `thread_id` filtering.
pub async fn list_messages(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Query(q): Query<ListMessagesQuery>,
) -> Result<Json<Value>> {
    let uid = user.id;
    let limit = q.limit.unwrap_or(40).clamp(1, 100);
    let fetch_limit = limit + 1;
    let before_id = q.before_id.filter(|&id| id > 0);
    let thread_id = q
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let (messages, has_more, next_before_id) = hub
        .db
        .read(move |conn| {
            let mut sql = String::from(
                "SELECT id, peer_id, thread_id, role, content, request_id, status, reply_to, created_at
                 FROM messages WHERE user_id = ?1",
            );
            let mut args: Vec<SqlValue> = vec![SqlValue::Text(uid)];
            if let Some(bid) = before_id {
                args.push(SqlValue::Integer(bid));
                sql.push_str(&format!(" AND id < ?{}", args.len()));
            }
            if let Some(tid) = thread_id {
                args.push(SqlValue::Text(tid));
                sql.push_str(&format!(" AND thread_id = ?{}", args.len()));
            }
            args.push(SqlValue::Integer(fetch_limit));
            sql.push_str(&format!(" ORDER BY id DESC LIMIT ?{}", args.len()));

            let mut stmt = conn.prepare(&sql)?;
            let mut rows: Vec<Value> = stmt
                .query_map(params_from_iter(args), |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "peer_id": r.get::<_, Option<String>>(1)?,
                        "thread_id": r.get::<_, Option<String>>(2)?,
                        "role": r.get::<_, String>(3)?,
                        "content": r.get::<_, String>(4)?,
                        "request_id": r.get::<_, Option<String>>(5)?,
                        "status": r.get::<_, String>(6)?,
                        "reply_to": r.get::<_, Option<i64>>(7)?,
                        "created_at": r.get::<_, i64>(8)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let has_more = rows.len() > limit as usize;
            if has_more {
                rows.pop();
            }
            rows.reverse();
            let next_before_id = rows.first().and_then(|v| v["id"].as_i64());
            Ok((rows, has_more, next_before_id))
        })
        .await?;

    Ok(Json(json!({
        "messages": messages,
        "has_more": has_more,
        "next_before_id": next_before_id,
    })))
}

#[derive(Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub thread_id: Option<String>,
    pub limit: Option<i64>,
}

fn build_snippet(content: &str, context: &str, terms: &[String]) -> String {
    let combined = if context.trim().is_empty() {
        content.trim().to_owned()
    } else {
        format!("{} {}", content.trim(), context.trim())
    };
    let lower = combined.to_lowercase();
    let first_hit = terms
        .iter()
        .filter_map(|t| lower.find(&t.to_lowercase()))
        .min()
        .unwrap_or(0);
    let start_approx = first_hit.min(combined.len()).saturating_sub(40);
    let start = (0..=start_approx)
        .rev()
        .find(|&i| combined.is_char_boundary(i))
        .unwrap_or(0);
    let slice = &combined[start..];
    let mut out = truncate_bytes(slice, 180);
    if start > 0 {
        out = format!("…{out}");
    }
    if slice.len() > 180 {
        out.push('…');
    }
    out
}

/// Searches messages (FTS5 trigram with substring fallback for <3-char terms) and memory.
pub async fn search(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Value>> {
    let query_str = q.q.trim().to_owned();
    if query_str.is_empty() || query_str.len() > 200 {
        return Err(invalid("search query must be 1..200 bytes"));
    }
    let terms: Vec<String> = query_str
        .split_whitespace()
        .take(6)
        .map(str::to_owned)
        .collect();
    if terms.is_empty() {
        return Err(invalid("search query cannot be empty"));
    }
    let uid = user.id;
    let limit = q.limit.unwrap_or(20).clamp(1, 50);
    let thread_id = q
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let payload = hub
        .db
        .read(move |conn| {
            let use_fts = terms.iter().all(|t| t.chars().count() >= 3);
            let mut sql = String::from(
                "SELECT m.id, m.thread_id, m.role, m.content, m.context, m.created_at
                 FROM messages m ",
            );
            let mut args: Vec<SqlValue> = Vec::new();
            if use_fts {
                let fts_expr = terms
                    .iter()
                    .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(" ");
                sql.push_str(
                    "JOIN messages_fts ON messages_fts.rowid = m.id
                     WHERE m.user_id = ?1 AND m.status != 'failed' AND messages_fts MATCH ?2",
                );
                args.push(SqlValue::Text(uid.clone()));
                args.push(SqlValue::Text(fts_expr));
            } else {
                sql.push_str("WHERE m.user_id = ?1 AND m.status != 'failed'");
                args.push(SqlValue::Text(uid.clone()));
                for term in &terms {
                    args.push(SqlValue::Text(term.to_lowercase()));
                    sql.push_str(&format!(
                        " AND instr(lower(m.content || ' ' || m.context), ?{}) > 0",
                        args.len()
                    ));
                }
            }
            if let Some(tid) = thread_id {
                args.push(SqlValue::Text(tid));
                sql.push_str(&format!(" AND m.thread_id = ?{}", args.len()));
            }
            args.push(SqlValue::Integer(limit));
            sql.push_str(&format!(" ORDER BY m.id DESC LIMIT ?{}", args.len()));

            let mut msg_stmt = conn.prepare(&sql)?;
            let messages: Vec<Value> = msg_stmt
                .query_map(params_from_iter(args), |r| {
                    let content: String = r.get(3)?;
                    let context: String = r.get(4)?;
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "thread_id": r.get::<_, Option<String>>(1)?,
                        "role": r.get::<_, String>(2)?,
                        "snippet": build_snippet(&content, &context, &terms),
                        "created_at": r.get::<_, i64>(5)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let lower_terms: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
            let profile = read_profile_sync(conn, &uid)?;
            let memory_matches: Vec<String> = profile
                .memory_md
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .filter(|line| {
                    let hay = line.to_lowercase();
                    lower_terms.iter().all(|t| hay.contains(t))
                })
                .take(10)
                .map(|line| truncate_bytes(line, 200))
                .collect();

            Ok(json!({
                "query": query_str,
                "messages": messages,
                "memory_matches": memory_matches,
            }))
        })
        .await?;

    Ok(Json(payload))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateThreadInput {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

pub async fn update_thread(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(input): Json<UpdateThreadInput>,
) -> Result<Json<Value>> {
    if input.status.is_none() && input.title.is_none() {
        return Err(invalid("at least one of status or title is required"));
    }
    let next_status = match input.status.as_deref() {
        Some(raw) => {
            let s = raw.trim().to_owned();
            if !matches!(s.as_str(), "active" | "archived") {
                return Err(invalid("thread status must be active or archived"));
            }
            Some(s)
        }
        None => None,
    };
    let next_title = match input.title.as_deref() {
        Some(raw) => {
            let clean = truncate_bytes(raw.lines().next().unwrap_or("").trim(), 80);
            if clean.is_empty() {
                return Err(invalid("thread title cannot be empty"));
            }
            Some(clean)
        }
        None => None,
    };

    let uid = user.id.clone();
    let tid = id.clone();
    let st_ret = next_status.clone();
    let title_ret = next_title.clone();
    hub.db
        .write(move |conn| {
            let cur: Option<(String, String)> = conn
                .query_row(
                    "SELECT status, title FROM threads WHERE id = ?1 AND user_id = ?2",
                    params![tid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((cur_status, cur_title)) = cur else {
                return Err(denied());
            };
            conn.execute(
                "UPDATE threads
                 SET status = ?3, title = ?4, updated_at = ?5
                 WHERE id = ?1 AND user_id = ?2",
                params![
                    tid,
                    uid,
                    next_status.unwrap_or(cur_status),
                    next_title.unwrap_or(cur_title),
                    now_unix()
                ],
            )?;
            Ok(())
        })
        .await?;
    hub.events.emit(
        user.id,
        "brain",
        json!({
            "updated_thread": id,
            "status": st_ret,
            "title": title_ret,
        }),
    );
    Ok(Json(json!({"ok": true, "id": id})))
}

pub async fn delete_thread(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let uid = user.id.clone();
    let tid = id.clone();
    hub.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            if tx.execute(
                "DELETE FROM threads WHERE id = ?1 AND user_id = ?2",
                params![tid, uid],
            )? == 0
            {
                return Err(denied());
            }
            tx.execute(
                "UPDATE messages SET thread_id = NULL WHERE thread_id = ?1 AND user_id = ?2",
                params![tid, uid],
            )?;
            tx.execute(
                "UPDATE tasks SET thread_id = NULL WHERE thread_id = ?1 AND owner_id = ?2",
                params![tid, uid],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    hub.events
        .emit(user.id, "brain", json!({"deleted_thread": id}));
    Ok(Json(json!({"ok": true, "id": id})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatInput {
    pub message: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
}

pub async fn chat(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Json(input): Json<ChatInput>,
) -> Result<(StatusCode, Json<Value>)> {
    let msg = input.message.trim();
    if msg.is_empty() || msg.len() > 8000 {
        return Err(invalid("message must be 1..8000 bytes"));
    }
    if let Some(ref rid) = input.request_id {
        if rid.is_empty()
            || rid.len() > 128
            || !rid
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(invalid("invalid request_id"));
        }
    }
    let pinned_tid = input
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref tid) = pinned_tid {
        let uid = user.id.clone();
        let tid_db = tid.clone();
        let owned: bool = hub
            .db
            .read(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM threads WHERE id = ?1 AND user_id = ?2",
                        params![tid_db, uid],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false))
            })
            .await?;
        if !owned {
            return Err(invalid("invalid thread_id"));
        }
    }
    match start_turn(
        &hub,
        &user.id,
        msg,
        input.request_id.as_deref(),
        pinned_tid.as_deref(),
    )
    .await?
    {
        StartTurnResult::Replay(val) => Ok((StatusCode::OK, Json(val))),
        StartTurnResult::Started {
            message_id,
            handle: _,
        } => Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "status": "accepted",
                "message_id": message_id,
                "request_id": input.request_id,
            })),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::build_snippet;

    #[test]
    fn build_snippet_centers_matched_term_and_handles_multibyte_fallback() {
        let text = "前面有很多无关的铺垫文字用于测试上下文截断窗口，关键字部署流水线在这里出现，后面还有更多说明内容。";
        let hit = build_snippet(text, "", &["部署流水线".to_owned()]);
        assert!(hit.contains("部署流水线"), "{hit}");
        let miss = build_snippet("短文本测试", "", &["不存在".to_owned()]);
        assert_eq!(miss, "短文本测试");
        let from_ctx = build_snippet(
            "图片消息",
            "截图里包含错误码 E_TIMEOUT",
            &["E_TIMEOUT".to_owned()],
        );
        assert!(from_ctx.contains("E_TIMEOUT"), "{from_ctx}");
    }
}
