//! Automation permissions (all default false), dispatch rules, cron jobs, and background scheduler.
use crate::{
    auth::AuthUser,
    config::{now_unix, truncate_bytes},
    db::record_audit,
    denied, invalid, nodes, Hub, Result,
};
use axum::{
    extract::{Path, State},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinHandle};
use uuid::Uuid;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    #[serde(default)]
    pub auto_accept: bool,
    #[serde(default)]
    pub auto_deliver: bool,
    #[serde(default)]
    pub gitlab_execute: bool,
    #[serde(default)]
    pub gitlab_reply: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct DispatchRule {
    pub id: String,
    pub keyword: String,
    pub target_node_id: String,
    pub require_human: bool,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CronJob {
    pub id: String,
    pub interval_minutes: i64,
    pub daily_time_cst: Option<String>,
    pub instruction: String,
    pub target: String,
    pub role: String,
    pub on_complete: String,
    pub enabled: bool,
    pub last_run_at: Option<i64>,
    /// '' (never run) | 'running' | 'ok' | 'failed'
    pub last_status: String,
    pub last_error: String,
    /// Consecutive failures since the last success.
    pub fail_count: i64,
    /// When set, the job is retried at this time regardless of its normal schedule.
    pub next_retry_at: Option<i64>,
    pub created_at: i64,
}

const CRON_COLUMNS: &str = "id, interval_minutes, daily_time_cst, instruction, target, role,
     on_complete, enabled, last_run_at, last_status, last_error, fail_count, next_retry_at, created_at";

pub const MAX_CRON_INSTRUCTION_BYTES: usize = 8000;
pub const MAX_CRON_ON_COMPLETE_BYTES: usize = 1000;

/// Builds a concise single-line node task title from the first non-empty line of a cron instruction.
pub fn cron_task_title(instr: &str) -> String {
    let first_line = instr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_else(|| instr.trim());
    let trimmed = first_line.trim_end_matches([':', '：']).trim();
    let head = if trimmed.is_empty() {
        first_line
    } else {
        trimmed
    };
    format!("定时：{}", truncate_bytes(head, 120))
}

fn cron_from_row(r: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<CronJob> {
    Ok(CronJob {
        id: r.get(offset)?,
        interval_minutes: r.get(offset + 1)?,
        daily_time_cst: r.get(offset + 2)?,
        instruction: r.get(offset + 3)?,
        target: r.get(offset + 4)?,
        role: r.get(offset + 5)?,
        on_complete: r.get(offset + 6)?,
        enabled: r.get::<_, i64>(offset + 7)? != 0,
        last_run_at: r.get(offset + 8)?,
        last_status: r.get(offset + 9)?,
        last_error: r.get(offset + 10)?,
        fail_count: r.get(offset + 11)?,
        next_retry_at: r.get(offset + 12)?,
        created_at: r.get(offset + 13)?,
    })
}

pub fn read_permissions_sync(conn: &Connection, user_id: &str) -> Result<Permissions> {
    Ok(conn
        .query_row(
            "SELECT auto_accept, auto_deliver, gitlab_execute, gitlab_reply
             FROM automation_permissions WHERE user_id = ?1",
            [user_id],
            |r| {
                Ok(Permissions {
                    auto_accept: r.get::<_, i64>(0)? != 0,
                    auto_deliver: r.get::<_, i64>(1)? != 0,
                    gitlab_execute: r.get::<_, i64>(2)? != 0,
                    gitlab_reply: r.get::<_, i64>(3)? != 0,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

pub fn revoke_disallowed_jobs_sync(
    conn: &Connection,
    user_id: &str,
    perms: &Permissions,
) -> Result<Vec<crate::nodes::OrphanedTaskFailure>> {
    let now = now_unix();
    conn.execute(
        "UPDATE node_jobs SET status='failed', lease_hash=NULL, lease_until=NULL, updated_at=?4
         WHERE user_id = ?1 AND status IN ('queued','running')
           AND ((authorization='delegation' AND ?2 = 0) OR (authorization='gitlab' AND ?3 = 0))",
        params![
            user_id,
            i64::from(perms.auto_accept),
            i64::from(perms.gitlab_execute),
            now
        ],
    )?;
    crate::nodes::fail_orphaned_running_tasks_sync(
        conn,
        Some(user_id),
        "自动化执行权限已关闭，任务已中止",
        now,
    )
}

pub fn list_rules_sync(conn: &Connection, user_id: &str) -> Result<Vec<DispatchRule>> {
    let mut stmt = conn.prepare(
        "SELECT id, keyword, target_node_id, require_human, created_at
         FROM automation_rules WHERE user_id = ?1 ORDER BY created_at DESC",
    )?;
    let rows = stmt.query_map([user_id], |r| {
        Ok(DispatchRule {
            id: r.get(0)?,
            keyword: r.get(1)?,
            target_node_id: r.get(2)?,
            require_human: r.get::<_, i64>(3)? != 0,
            created_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn list_crons_sync(conn: &Connection, user_id: &str) -> Result<Vec<CronJob>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CRON_COLUMNS} FROM cron_jobs WHERE user_id = ?1 ORDER BY created_at DESC"
    ))?;
    let rows = stmt.query_map([user_id], |r| cron_from_row(r, 0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn match_rule_sync(
    conn: &Connection,
    user_id: &str,
    text: &str,
) -> Result<Option<DispatchRule>> {
    let lower = text.to_ascii_lowercase();
    let rules = list_rules_sync(conn, user_id)?;
    Ok(rules
        .into_iter()
        .find(|r| !r.keyword.is_empty() && lower.contains(&r.keyword.to_ascii_lowercase())))
}

pub async fn get_automation(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
) -> Result<Json<Value>> {
    let uid = user.id;
    let payload = hub
        .db
        .read(move |conn| {
            let permissions = read_permissions_sync(conn, &uid)?;
            let rules = list_rules_sync(conn, &uid)?;
            let crons = list_crons_sync(conn, &uid)?;
            Ok(json!({
                "permissions": permissions,
                "rules": rules,
                "crons": crons,
            }))
        })
        .await?;
    Ok(Json(payload))
}

pub async fn update_permissions(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Json(input): Json<Permissions>,
) -> Result<Json<Permissions>> {
    let uid = user.id.clone();
    let next = input.clone();
    let revoked = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO automation_permissions(user_id, auto_accept, auto_deliver, gitlab_execute, gitlab_reply, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(user_id) DO UPDATE SET
                   auto_accept = excluded.auto_accept,
                   auto_deliver = excluded.auto_deliver,
                   gitlab_execute = excluded.gitlab_execute,
                   gitlab_reply = excluded.gitlab_reply,
                   updated_at = excluded.updated_at",
                params![
                    uid,
                    i64::from(next.auto_accept),
                    i64::from(next.auto_deliver),
                    i64::from(next.gitlab_execute),
                    i64::from(next.gitlab_reply),
                    now_unix()
                ],
            )?;
            let revoked = revoke_disallowed_jobs_sync(&tx, &uid, &next)?;
            record_audit(
                &tx,
                &uid,
                "permissions",
                "ok",
                "Updated automation permissions",
                &format!(
                    "auto_accept={} auto_deliver={} gitlab_execute={} gitlab_reply={}",
                    next.auto_accept, next.auto_deliver, next.gitlab_execute, next.gitlab_reply
                ),
            )?;
            tx.commit()?;
            Ok(revoked)
        })
        .await?;
    crate::nodes::emit_failed_tasks(&hub, revoked);
    hub.events
        .emit(user.id, "automation", json!({"permissions": input}));
    Ok(Json(input))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRuleInput {
    pub keyword: String,
    #[serde(default = "default_target")]
    pub target_node_id: String,
    #[serde(default)]
    pub require_human: bool,
}

fn default_target() -> String {
    "cloud".into()
}

pub async fn create_rule_service(
    hub: &Hub,
    user_id: &str,
    input: CreateRuleInput,
) -> Result<DispatchRule> {
    let kw = input.keyword.trim();
    if kw.is_empty() || kw.len() > 64 {
        return Err(invalid("keyword must be 1..64 bytes"));
    }
    let target_trimmed = input.target_node_id.trim();
    let target_node_id = if target_trimmed.is_empty() {
        default_target()
    } else {
        truncate_bytes(target_trimmed, 48)
    };
    let rule = DispatchRule {
        id: format!("rul_{}", &Uuid::new_v4().simple().to_string()[..8]),
        keyword: kw.to_owned(),
        target_node_id,
        require_human: input.require_human,
        created_at: now_unix(),
    };
    let r_db = rule.clone();
    let uid = user_id.to_owned();
    hub.db
        .write(move |conn| {
            conn.execute(
                "INSERT INTO automation_rules(id, user_id, keyword, target_node_id, require_human, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    r_db.id,
                    uid,
                    r_db.keyword,
                    r_db.target_node_id,
                    i64::from(r_db.require_human),
                    r_db.created_at
                ],
            )?;
            Ok(())
        })
        .await?;
    hub.events.emit(
        user_id.to_owned(),
        "automation",
        json!({"updated": "rules"}),
    );
    Ok(rule)
}

pub async fn delete_rule_service(hub: &Hub, user_id: &str, id: &str) -> Result<String> {
    let rid = id.trim().to_owned();
    if rid.is_empty() {
        return Err(invalid("rule id is required"));
    }
    let uid = user_id.to_owned();
    let rid_db = rid.clone();
    hub.db
        .write(move |conn| {
            if conn.execute(
                "DELETE FROM automation_rules WHERE id = ?1 AND user_id = ?2",
                params![rid_db, uid],
            )? == 0
            {
                return Err(denied());
            }
            Ok(())
        })
        .await?;
    hub.events.emit(
        user_id.to_owned(),
        "automation",
        json!({"updated": "rules"}),
    );
    Ok(rid)
}

pub async fn create_rule(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Json(input): Json<CreateRuleInput>,
) -> Result<Json<DispatchRule>> {
    let rule = create_rule_service(&hub, &user.id, input).await?;
    Ok(Json(rule))
}

pub async fn delete_rule(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let id = delete_rule_service(&hub, &user.id, &id).await?;
    Ok(Json(json!({"ok": true, "id": id})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateCronInput {
    #[serde(default = "default_interval")]
    pub interval_minutes: i64,
    #[serde(default)]
    pub daily_time_cst: Option<String>,
    pub instruction: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub on_complete: String,
}

fn default_interval() -> i64 {
    60
}

pub fn parse_hhmm(raw: &str) -> Option<String> {
    let mut parts = raw.trim().split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || h > 23 || m > 59 {
        return None;
    }
    Some(format!("{h:02}:{m:02}"))
}

pub async fn create_cron_service(
    hub: &Hub,
    user_id: &str,
    input: CreateCronInput,
) -> Result<CronJob> {
    let instr = input.instruction.trim();
    if instr.is_empty() || instr.len() > MAX_CRON_INSTRUCTION_BYTES {
        return Err(invalid("cron instruction must be 1..8000 bytes"));
    }
    let on_complete = input.on_complete.trim().to_owned();
    if on_complete.len() > MAX_CRON_ON_COMPLETE_BYTES {
        return Err(invalid("cron on_complete must be <= 1000 bytes"));
    }
    let role_trimmed = input.role.trim();
    let role = if role_trimmed.is_empty() {
        String::new()
    } else {
        crate::brain::normalize_role_name(role_trimmed)
            .ok_or_else(|| invalid("invalid squad role name"))?
    };
    let daily = match input.daily_time_cst.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            Some(parse_hhmm(raw).ok_or_else(|| invalid("daily_time_cst must be HH:MM"))?)
        }
        _ => None,
    };
    let interval = if daily.is_some() {
        1440
    } else {
        input.interval_minutes.clamp(1, 10_080)
    };
    let explicit_target = input
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_bytes(s, 48));
    if explicit_target.as_deref() == Some("cloud") && (!role.is_empty() || !on_complete.is_empty())
    {
        return Err(invalid(
            "role and on_complete require a node target (auto, cloud-node, or node id)",
        ));
    }

    let created_at = now_unix();
    let job_id = format!("crn_{}", &Uuid::new_v4().simple().to_string()[..8]);
    let instr_owned = instr.to_owned();
    let uid = user_id.to_owned();
    let job = hub
        .db
        .write(move |conn| {
            let role_node = if role.is_empty() {
                None
            } else {
                let Some(role_cfg) = crate::brain::get_role_sync(conn, &uid, &role)? else {
                    return Err(invalid("referenced squad role does not exist"));
                };
                let nid = role_cfg.node_id.trim();
                (!nid.is_empty()).then(|| truncate_bytes(nid, 48))
            };
            let target = match explicit_target {
                Some(t) => t,
                None if !role.is_empty() => role_node.unwrap_or_else(|| "auto".into()),
                None if !on_complete.is_empty() => "auto".into(),
                None => default_target(),
            };
            let job = CronJob {
                id: job_id,
                interval_minutes: interval,
                daily_time_cst: daily,
                instruction: instr_owned,
                target,
                role,
                on_complete,
                enabled: true,
                last_run_at: None,
                last_status: String::new(),
                last_error: String::new(),
                fail_count: 0,
                next_retry_at: None,
                created_at,
            };
            conn.execute(
                "INSERT INTO cron_jobs(id, user_id, interval_minutes, daily_time_cst, instruction, target, role, on_complete, enabled, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9)",
                params![
                    job.id,
                    uid,
                    job.interval_minutes,
                    job.daily_time_cst,
                    job.instruction,
                    job.target,
                    job.role,
                    job.on_complete,
                    job.created_at
                ],
            )?;
            Ok(job)
        })
        .await?;
    hub.scheduler_notify.notify_one();
    hub.events.emit(
        user_id.to_owned(),
        "automation",
        json!({"updated": "crons"}),
    );
    Ok(job)
}

pub async fn delete_cron_service(hub: &Hub, user_id: &str, id: &str) -> Result<String> {
    let cid = id.trim().to_owned();
    if cid.is_empty() {
        return Err(invalid("cron id is required"));
    }
    let uid = user_id.to_owned();
    let cid_db = cid.clone();
    hub.db
        .write(move |conn| {
            if conn.execute(
                "DELETE FROM cron_jobs WHERE id = ?1 AND user_id = ?2",
                params![cid_db, uid],
            )? == 0
            {
                return Err(denied());
            }
            Ok(())
        })
        .await?;
    hub.scheduler_notify.notify_one();
    hub.events.emit(
        user_id.to_owned(),
        "automation",
        json!({"updated": "crons"}),
    );
    Ok(cid)
}

pub async fn create_cron(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Json(input): Json<CreateCronInput>,
) -> Result<Json<CronJob>> {
    let job = create_cron_service(&hub, &user.id, input).await?;
    Ok(Json(job))
}

pub async fn delete_cron(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let id = delete_cron_service(&hub, &user.id, &id).await?;
    Ok(Json(json!({"ok": true, "id": id})))
}

/// Max concurrent cron executions (LLM / network bound).
const CRON_CONCURRENCY: usize = 4;
/// Retries after a failed run before falling back to the regular schedule.
pub const CRON_MAX_RETRIES: i64 = 3;
const CRON_RETRY_BASE_SECS: i64 = 60;
const CRON_RETRY_MAX_SECS: i64 = 1800;

/// Tools a cron-triggered brain run may call: no self-replicating crons/rules, no memory edits,
/// no cross-user delegation. `manage_goal` is allowed under strict control-plane guardrails
/// (single active goal per project, daily budget cap, and consecutive-blocked circuit breaker).
const CRON_ALLOWED_TOOLS: &[&str] = &[
    "fetch_gitlab_commits",
    "dispatch_node",
    "manage_thread",
    "manage_goal",
];

const CRON_PROMPT_SUFFIX: &str = "

=== 当前运行模式：定时任务自动触发 ===
- 这不是用户的实时发言，用户此刻不在线等待；本轮「用户消息」就是定时任务指令本身。
- 直接执行并输出简洁的 Markdown 汇报结论，不要反问、不要寒暄。
- 需要数据时调用工具（如 fetch_gitlab_commits / dispatch_node），需要自主持续推进小步研发时可调用 `manage_goal(action=\"create\", ...)`（受同项目单活、每日上限与连续阻塞熔断保护）。
- 若本轮巡检判断应跳过（例如已有未结束目标、已触及今日上限、或暂无高价值改进），请勿创建目标或派单，仅输出一行以 `[SKIP]` 开头的简短说明（系统将静默记入审计日志，不刷屏打扰用户）。
- 本模式只允许调用：fetch_gitlab_commits、dispatch_node、manage_thread、manage_goal。";

/// In-process scheduler bookkeeping (single Hub instance by design).
pub struct SchedulerState {
    /// Cron ids currently executing; a slow run is never started twice concurrently.
    inflight: Mutex<HashSet<String>>,
    slots: Arc<Semaphore>,
    polling_todos: AtomicBool,
}

impl Default for SchedulerState {
    fn default() -> Self {
        Self {
            inflight: Mutex::new(HashSet::new()),
            slots: Arc::new(Semaphore::new(CRON_CONCURRENCY)),
            polling_todos: AtomicBool::new(false),
        }
    }
}

/// Releases an in-flight cron id even if the run panics.
struct InflightGuard {
    state: Arc<SchedulerState>,
    id: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.state.inflight.lock() {
            set.remove(&self.id);
        }
    }
}

/// Clears the GitLab todo polling flag even if the poll panics.
struct PollGuard(Arc<SchedulerState>);

impl Drop for PollGuard {
    fn drop(&mut self) {
        self.0.polling_todos.store(false, Ordering::Release);
    }
}

/// Exponential backoff for the n-th consecutive failure: 1m, 2m, 4m, … capped at 30m.
pub fn retry_delay_secs(fail_count: i64) -> i64 {
    let exp = u32::try_from((fail_count - 1).clamp(0, 10)).unwrap_or(0);
    (CRON_RETRY_BASE_SECS * 2_i64.pow(exp)).min(CRON_RETRY_MAX_SECS)
}

fn is_cron_due(job: &CronJob, now: i64) -> bool {
    if !job.enabled {
        return false;
    }
    if job.next_retry_at.is_some_and(|t| t <= now) {
        return true;
    }
    if let Some(hhmm) = &job.daily_time_cst {
        // UTC+8 (Asia/Shanghai)
        let cst = now + 8 * 3600;
        let cur_day = cst.div_euclid(86_400);
        let secs_in_day = cst.rem_euclid(86_400);
        let cur_h = (secs_in_day / 3600) as u32;
        let cur_m = ((secs_in_day % 3600) / 60) as u32;
        let mut parts = hhmm.split(':');
        let (Some(th), Some(tm)) = (
            parts.next().and_then(|v| v.parse::<u32>().ok()),
            parts.next().and_then(|v| v.parse::<u32>().ok()),
        ) else {
            return false;
        };
        if (cur_h, cur_m) < (th, tm) {
            return false;
        }
        if let Some(last) = job.last_run_at {
            let last_day = (last + 8 * 3600).div_euclid(86_400);
            if last_day >= cur_day {
                return false;
            }
        }
        return true;
    }
    let last = job.last_run_at.unwrap_or(job.created_at);
    now.saturating_sub(last) >= job.interval_minutes * 60
}

/// Atomically claims due jobs (skipping ones still in flight) and marks them `running`.
async fn claim_due_crons(hub: &Hub) -> Result<Vec<(String, CronJob)>> {
    let now = now_unix();
    let state = hub.scheduler.clone();
    hub.db
        .write(move |conn| {
            let mut inflight = state
                .inflight
                .lock()
                .map_err(|_| crate::Error(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "scheduler state poisoned"))?;
            let tx = conn.transaction()?;
            let all: Vec<(String, CronJob)> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT user_id, {CRON_COLUMNS} FROM cron_jobs
                     WHERE enabled = 1 AND user_id IN (SELECT id FROM users WHERE status = 'active')"
                ))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, cron_from_row(r, 1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let mut claimed = Vec::new();
            for (uid, mut job) in all {
                if inflight.contains(&job.id) || !is_cron_due(&job, now) {
                    continue;
                }
                tx.execute(
                    "UPDATE cron_jobs SET last_run_at = ?2, last_status = 'running', next_retry_at = NULL
                     WHERE id = ?1",
                    params![job.id, now],
                )?;
                job.last_run_at = Some(now);
                job.last_status = "running".into();
                job.next_retry_at = None;
                claimed.push((uid, job));
            }
            tx.commit()?;
            for (_, job) in &claimed {
                inflight.insert(job.id.clone());
            }
            Ok(claimed)
        })
        .await
}

fn spawn_cron(hub: &Hub, user_id: String, job: CronJob) -> JoinHandle<()> {
    let hub = hub.clone();
    tokio::spawn(async move {
        let _inflight = InflightGuard {
            state: hub.scheduler.clone(),
            id: job.id.clone(),
        };
        let _permit = hub.scheduler.slots.clone().acquire_owned().await.ok();
        let result = execute_cron_job(&hub, &user_id, &job).await;
        record_cron_result(&hub, &user_id, &job, result).await;
    })
}

/// Claims all due crons and runs them concurrently, waiting until every run has finished.
pub async fn run_due_crons(hub: &Hub) -> Result<usize> {
    let due = claim_due_crons(hub).await?;
    let count = due.len();
    let handles: Vec<_> = due
        .into_iter()
        .map(|(uid, job)| spawn_cron(hub, uid, job))
        .collect();
    for handle in handles {
        let _ = handle.await;
    }
    Ok(count)
}

/// Executes one cron run. `Ok` carries a short summary for the audit log, `Err` the failure reason.
async fn execute_cron_job(
    hub: &Hub,
    user_id: &str,
    job: &CronJob,
) -> std::result::Result<String, String> {
    if job.target == "cloud" {
        // Cloud crons run through the same agent loop as chat (tools + result feedback),
        // restricted to a safe tool set. No keyword routing.
        let out = crate::brain::run_headless(
            hub,
            user_id,
            &job.instruction,
            CRON_PROMPT_SUFFIX,
            CRON_ALLOWED_TOOLS,
        )
        .await
        .map_err(|e| e.1.to_owned())?;
        let report = out.reply;
        let trimmed_report = report.trim();
        if out.tasks.is_empty()
            && out.goals_created.is_empty()
            && trimmed_report.starts_with("[SKIP]")
        {
            return Ok(truncate_bytes(trimmed_report, 240));
        }
        let msg = format!("**[定时汇报]** {}\n\n{}", job.instruction, report);
        let uid = user_id.to_owned();
        let thread_id: Option<String> = out.thread_id.clone();
        hub.db
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                     VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                    params![uid, thread_id, truncate_bytes(&msg, 16_000), now_unix()],
                )?;
                Ok(())
            })
            .await
            .map_err(|e| e.1.to_owned())?;
        hub.events
            .emit(user_id.to_owned(), "message", json!({"cron_id": job.id}));
        crate::integrations::im::maybe_notify(
            hub,
            user_id,
            "delivery",
            &format!("定时汇报：{}", job.instruction),
            &report,
        )
        .await;
        let mut prefix = String::new();
        if !out.goals_created.is_empty() {
            prefix.push_str(&format!("（立项 {} 个目标）", out.goals_created.len()));
        }
        if !out.tasks.is_empty() {
            prefix.push_str(&format!("（派发 {} 个任务）", out.tasks.len()));
        }
        return Ok(truncate_bytes(&format!("{prefix}{report}"), 240));
    }

    // Explicit node target: resolve optional squad role & on_complete callback and enqueue directly.
    let uid = user_id.to_owned();
    let target = job.target.clone();
    let base_instr = job.instruction.clone();
    let cron_role = job.role.clone();
    let cron_on_complete = job.on_complete.clone();
    let outcome = hub
        .db
        .write(
            move |conn| -> Result<std::result::Result<(String, String, String), String>> {
                let role_opt = if cron_role.trim().is_empty() {
                    None
                } else {
                    let Some(r) = crate::brain::get_role_sync(conn, &uid, &cron_role)? else {
                        return Ok(Err(format!("定时任务引用的军团角色 `{cron_role}` 不存在")));
                    };
                    Some(r)
                };
                let requested_agent = role_opt
                    .as_ref()
                    .map(|r| r.agent.trim())
                    .filter(|s| !s.is_empty())
                    .and_then(nodes::normalize_agent_name);
                let prefer_cloud = target == "cloud-node";
                let explicit = (!matches!(target.as_str(), "auto" | "cloud-node"))
                    .then_some(target.as_str())
                    .or_else(|| {
                        role_opt
                            .as_ref()
                            .map(|r| r.node_id.trim())
                            .filter(|s| !s.is_empty())
                    });
                let Some(node) = nodes::pick_node_for_task_with_agent_sync(
                    conn,
                    &uid,
                    explicit,
                    prefer_cloud,
                    Some(&base_instr),
                    requested_agent,
                )?
                else {
                    let err = match requested_agent {
                        Some(ag) => {
                            format!("没有支持 `{ag}` 引擎的可用执行节点（target={target}）")
                        }
                        None => format!("没有可用的执行节点（target={target}）"),
                    };
                    return Ok(Err(err));
                };
                if let Some(ag) = requested_agent {
                    if !nodes::node_supports_agent(&node, ag) {
                        let enabled = if node.effective_agents.is_empty() {
                            "仅默认引擎".to_owned()
                        } else {
                            node.effective_agents.join(", ")
                        };
                        return Ok(Err(format!(
                            "节点 {} 当前启用引擎为 [{}]，不支持 `{ag}`",
                            node.name, enabled
                        )));
                    }
                }
                let full_instr =
                    crate::brain::format_role_instruction(role_opt.as_ref(), &base_instr);
                let job_agent = requested_agent.unwrap_or(node.default_agent.as_str());
                let role_name = role_opt.as_ref().map(|r| r.name.as_str()).unwrap_or("");
                let model = role_opt.as_ref().map(|r| r.model.as_str()).unwrap_or("");
                let effort = role_opt.as_ref().map(|r| r.effort.as_str()).unwrap_or("");
                let sandbox = role_opt.as_ref().map(|r| r.sandbox.as_str()).unwrap_or("");
                nodes::create_task_and_enqueue_with_options_sync(
                    conn,
                    &uid,
                    &uid,
                    &node.id,
                    &cron_task_title(&base_instr),
                    &full_instr,
                    "cron",
                    nodes::EnqueueOptions {
                        thread_id: None,
                        goal_id: None,
                        project_id: None,
                        target_branch: "",
                        on_complete: &cron_on_complete,
                        callback_depth: 0,
                        agent: job_agent,
                        role: role_name,
                        model,
                        effort,
                        sandbox,
                    },
                )?;
                Ok(Ok((node.id, node.name, role_name.to_owned())))
            },
        )
        .await
        .map_err(|e| e.1.to_owned())?;
    match outcome {
        Ok((node_id, node_name, role_name)) => {
            hub.node_waiters.notify(user_id, &node_id);
            hub.events
                .emit(user_id.to_owned(), "task", json!({"cron_id": job.id}));
            if role_name.is_empty() {
                Ok(format!("已派发到节点 {node_name}"))
            } else {
                Ok(format!("已按角色 {role_name} 派发到节点 {node_name}"))
            }
        }
        Err(reason) => Err(reason),
    }
}

/// Records the outcome: success resets the failure streak; failure schedules a backoff retry
/// (up to `CRON_MAX_RETRIES`) and notifies the user once when retries are exhausted.
async fn record_cron_result(
    hub: &Hub,
    user_id: &str,
    job: &CronJob,
    result: std::result::Result<String, String>,
) {
    let now = now_unix();
    let uid = user_id.to_owned();
    let id = job.id.clone();
    let instr = job.instruction.clone();
    let err_text = result.as_ref().err().cloned();
    let gave_up = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let gave_up = match &result {
                Ok(summary) => {
                    tx.execute(
                        "UPDATE cron_jobs SET last_status = 'ok', last_error = '', fail_count = 0,
                                next_retry_at = NULL
                         WHERE id = ?1",
                        [&id],
                    )?;
                    record_audit(&tx, &uid, "cron_run", "ok", &instr, summary)?;
                    false
                }
                Err(err) => {
                    let fails = tx
                        .query_row("SELECT fail_count FROM cron_jobs WHERE id = ?1", [&id], |r| {
                            r.get::<_, i64>(0)
                        })
                        .optional()?
                        .unwrap_or(0)
                        + 1;
                    let next_retry = (fails <= CRON_MAX_RETRIES).then(|| now + retry_delay_secs(fails));
                    tx.execute(
                        "UPDATE cron_jobs SET last_status = 'failed', last_error = ?2, fail_count = ?3,
                                next_retry_at = ?4
                         WHERE id = ?1",
                        params![id, truncate_bytes(err, 300), fails, next_retry],
                    )?;
                    record_audit(&tx, &uid, "cron_run", "failed", &instr, err)?;
                    let gave_up = fails == CRON_MAX_RETRIES + 1;
                    if gave_up {
                        tx.execute(
                            "INSERT INTO messages(user_id, role, content, status, created_at)
                             VALUES (?1, 'assistant', ?2, 'complete', ?3)",
                            params![
                                uid,
                                format!(
                                    "**[定时任务失败]** {instr}\n\n已连续失败 {fails} 次（最近错误：{}），停止重试，将在下一个正常周期再执行。",
                                    truncate_bytes(err, 200)
                                ),
                                now
                            ],
                        )?;
                    }
                    gave_up
                }
            };
            tx.commit()?;
            Ok(gave_up)
        })
        .await
        .unwrap_or(false);

    hub.events.emit(
        user_id.to_owned(),
        "automation",
        json!({"updated": "crons"}),
    );
    if gave_up {
        hub.events
            .emit(user_id.to_owned(), "message", json!({"cron_id": job.id}));
        crate::integrations::im::maybe_notify(
            hub,
            user_id,
            "delivery",
            &format!("定时任务失败：{}", job.instruction),
            err_text.as_deref().unwrap_or(""),
        )
        .await;
    }
}

impl Hub {
    /// Background loop: every 30s (or when poked) claims due crons and starts them as
    /// independent bounded tasks, and kicks off GitLab todo polling if it isn't already running.
    /// Nothing here awaits a slow run, so one stuck job never delays the others.
    pub async fn run_scheduler(&self) {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        let mut tick: u64 = 0;
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = self.scheduler_notify.notified() => {}
            }
            if tick.is_multiple_of(10) {
                crate::brain::archive_stale_threads(self).await;
            }
            tick = tick.wrapping_add(1);
            crate::nodes::reap_expired_leases(self).await;
            if let Ok(due) = claim_due_crons(self).await {
                for (uid, job) in due {
                    drop(spawn_cron(self, uid, job));
                }
            }
            if !self.scheduler.polling_todos.swap(true, Ordering::AcqRel) {
                let hub = self.clone();
                tokio::spawn(async move {
                    let _guard = PollGuard(hub.scheduler.clone());
                    crate::integrations::gitlab::poll_all_todos(&hub).await;
                });
            }
        }
    }
}
