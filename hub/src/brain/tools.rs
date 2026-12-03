//! Brain tool execution handlers (memory, roles, crons, rules, GitLab, nodes, colleagues).
use super::{
    parser::ToolCall,
    roles::{self, AgentRole},
    threads::{
        archive_thread, create_thread, delete_empty_thread, resolve_or_create_thread,
        update_thread_meta,
    },
    update_profile_service, ProfilePatch, TurnContext,
};
use crate::{
    automation, collab,
    config::{now_unix, truncate_bytes},
    db::record_audit,
    nodes, Hub, Result,
};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

/// Per-tool observation budget fed back into the model.
pub(super) const TOOL_OBSERVATION_MAX_BYTES: usize = 4000;

/// Result of executing one tool call, reported back to the model in the next agent step.
pub(super) struct ToolOutcome {
    pub(super) tool: String,
    pub(super) ok: bool,
    /// Factual result for the model (fed back as a `tool` / `TOOL_RESULTS` message).
    pub(super) observation: String,
    /// Text appended to the user-facing reply if the agent loop ends before the model
    /// could incorporate this outcome itself.
    pub(super) user_note: String,
    /// Whether the model must see this result before the turn can be answered well
    /// (query results and failures). Successful fire-and-forget mutations don't.
    pub(super) needs_followup: bool,
}

impl ToolOutcome {
    pub(super) fn done(tool: &str, observation: impl Into<String>) -> Self {
        Self {
            tool: tool.to_owned(),
            ok: true,
            observation: observation.into(),
            user_note: String::new(),
            needs_followup: false,
        }
    }

    pub(super) fn failed(
        tool: &str,
        observation: impl Into<String>,
        user_note: impl Into<String>,
    ) -> Self {
        Self {
            tool: tool.to_owned(),
            ok: false,
            observation: observation.into(),
            user_note: user_note.into(),
            needs_followup: true,
        }
    }
}

/// Identity of a side-effecting call, used to skip exact repeats within one turn.
fn side_effect_key(call: &ToolCall) -> Option<String> {
    let non_idempotent = matches!(
        call.tool.as_str(),
        "dispatch_node" | "delegate_colleague" | "manage_cron" | "manage_rule" | "manage_goal"
    );
    non_idempotent.then(|| {
        [
            call.tool.as_str(),
            call.action.as_deref().unwrap_or(""),
            call.goal_id.as_deref().unwrap_or(""),
            call.title.as_deref().unwrap_or(""),
            call.role.as_deref().unwrap_or(""),
            call.agent.as_deref().unwrap_or(""),
            call.model.as_deref().unwrap_or(""),
            call.sandbox.as_deref().unwrap_or(""),
            if call.require_elevation == Some(true) {
                "1"
            } else {
                "0"
            },
            call.peer.as_deref().unwrap_or(""),
            call.keyword.as_deref().unwrap_or(""),
            call.on_complete.as_deref().unwrap_or("").trim(),
            call.instruction.as_deref().unwrap_or("").trim(),
        ]
        .join("\u{1f}")
    })
}

pub(super) async fn execute_tool(ctx: &mut TurnContext<'_>, call: &ToolCall) -> ToolOutcome {
    if ctx
        .allowed_tools
        .is_some_and(|allowed| !allowed.contains(&call.tool.as_str()))
    {
        return ToolOutcome::failed(
            &call.tool,
            format!(
                "当前运行模式不允许调用 `{}`，请改用其它方式完成。",
                call.tool
            ),
            String::new(),
        );
    }
    let key = side_effect_key(call);
    if key.as_ref().is_some_and(|k| ctx.done_keys.contains(k)) {
        return ToolOutcome::done(&call.tool, "本轮已执行过相同调用，已跳过以避免重复。");
    }
    let outcome = match run_tool(ctx, call).await {
        Ok(o) => o,
        Err(err) => ToolOutcome::failed(
            &call.tool,
            format!("执行出错：{}", err.1),
            format!("（{} 执行失败：{}）", call.tool, err.1),
        ),
    };
    if outcome.ok {
        if let Some(k) = key {
            ctx.done_keys.insert(k);
        }
    }
    outcome
}

async fn run_tool(ctx: &mut TurnContext<'_>, call: &ToolCall) -> Result<ToolOutcome> {
    let hub = ctx.hub;
    let user_id = ctx.user_id;
    let tool = call.tool.as_str();
    match tool {
        "update_memory" => {
            ctx.stage("正在更新长期记忆…");
            apply_update_memory(hub, user_id, call).await?;
            Ok(ToolOutcome::done(tool, "已更新人设/长期记忆。"))
        }
        "manage_thread" => apply_manage_thread(ctx, call).await,
        "manage_project" => apply_manage_project(ctx, call).await,
        "manage_goal" => apply_manage_goal(ctx, call).await,
        "manage_cron" => {
            ctx.stage("正在更新定时任务…");
            apply_manage_cron(hub, user_id, call).await
        }
        "manage_rule" => {
            ctx.stage("正在更新分发规则…");
            apply_manage_rule(hub, user_id, call).await
        }
        "manage_role" => {
            ctx.stage("正在更新军团角色…");
            apply_manage_role(hub, user_id, ctx.node_list, call).await
        }
        "manage_node" => {
            ctx.stage("正在更新节点配置…");
            apply_manage_node(hub, user_id, ctx.node_list, call).await
        }
        "fetch_gitlab_commits" => {
            ctx.stage("正在拉取 GitLab 提交记录…");
            if let Some(summary) =
                crate::integrations::gitlab::fetch_commit_summary(hub, user_id).await
            {
                return Ok(ToolOutcome {
                    tool: tool.to_owned(),
                    ok: true,
                    observation: summary.clone(),
                    user_note: summary,
                    needs_followup: true,
                });
            }
            let online_pc: Vec<String> = ctx
                .node_list
                .iter()
                .filter(|n| n.online && n.kind == "pc")
                .map(|n| format!("{}（{}）", n.id, n.name))
                .collect();
            let observation = if online_pc.is_empty() {
                "未能拉取 GitLab 提交：未配置 GitLab 访问令牌或请求失败；当前也没有在线的本机节点可查询本地仓库。".to_owned()
            } else {
                format!(
                    "未能拉取 GitLab 提交：未配置 GitLab 访问令牌或请求失败。在线本机节点：{}。\
                     如用户需要提交记录，可调用 dispatch_node（prefer_cloud=false）让节点在本地仓库运行 git log 并汇总。",
                    online_pc.join("、")
                )
            };
            Ok(ToolOutcome::failed(
                tool,
                observation,
                "（未能拉取 GitLab 提交记录：尚未配置 GitLab 访问令牌或请求失败。）",
            ))
        }
        "dispatch_node" => {
            ctx.stage("正在派发到执行节点…");
            let mut base_instr = call
                .instruction
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(ctx.message)
                .to_owned();
            // Nodes only receive attachments referenced in the instruction; forward the user's attachments explicitly.
            let missing: Vec<String> = crate::attachments::extract_attachment_ids(ctx.message)
                .into_iter()
                .filter(|id| !base_instr.contains(id.as_str()))
                .collect();
            if !missing.is_empty() {
                base_instr.push_str("\n\n用户附件：");
                for id in missing {
                    base_instr.push_str(&format!("\n![附件](/api/attachments/{id})"));
                }
            }
            let title = call
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| base_instr.lines().next().unwrap_or("节点任务"))
                .to_owned();

            let role_opt: Option<AgentRole> = if let Some(raw_role) = call
                .role
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let Some(norm_role) = roles::normalize_role_name(raw_role) else {
                    return Ok(ToolOutcome::failed(
                        tool,
                        format!("非法军团角色名 `{raw_role}`。"),
                        format!("（非法军团角色名 `{raw_role}`。）"),
                    ));
                };
                let uid_r = user_id.to_owned();
                let rname = norm_role.clone();
                let found = hub
                    .db
                    .read(move |conn| roles::get_role_sync(conn, &uid_r, &rname))
                    .await?;
                if found.is_none() {
                    let uid_l = user_id.to_owned();
                    let all_roles = hub
                        .db
                        .read(move |conn| roles::list_roles_sync(conn, &uid_l))
                        .await?;
                    let names = if all_roles.is_empty() {
                        "暂无已配置角色".to_owned()
                    } else {
                        all_roles
                            .iter()
                            .map(|r| r.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    return Ok(ToolOutcome::failed(
                        tool,
                        format!("未找到名为 `{norm_role}` 的军团角色（当前已配置：{names}）。"),
                        format!("（未找到军团角色 `{norm_role}`。）"),
                    ));
                }
                found
            } else {
                None
            };

            let instr = roles::format_role_instruction(role_opt.as_ref(), &base_instr);

            let explicit_agent = match call
                .agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match nodes::normalize_agent_name(raw) {
                    Some(norm) => Some(norm.to_owned()),
                    None => {
                        return Ok(ToolOutcome::failed(
                            tool,
                            format!(
                                "不支持的执行引擎 `{raw}`，可选引擎为：{}。",
                                nodes::CONFIGURABLE_AGENTS.join(", ")
                            ),
                            format!("（不支持的执行引擎 `{raw}`。）"),
                        ));
                    }
                },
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

            let requested_model = match call
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match nodes::normalize_model_name(raw) {
                    Ok(m) => m,
                    Err(err) => {
                        return Ok(ToolOutcome::failed(
                            tool,
                            format!("模型名称无效 `{raw}`：{}", err.1),
                            format!("（模型名称无效：`{raw}`。）"),
                        ));
                    }
                },
                None if agent_overridden => String::new(),
                None => role_opt
                    .as_ref()
                    .map(|r| r.model.clone())
                    .unwrap_or_default(),
            };
            let requested_effort = match call
                .effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match nodes::normalize_effort(raw) {
                    Ok(e) => e,
                    Err(err) => {
                        return Ok(ToolOutcome::failed(
                            tool,
                            format!("推理强度无效 `{raw}`：{}。", err.1),
                            format!("（推理强度 `{raw}` 无效。）"),
                        ));
                    }
                },
                None if agent_overridden => String::new(),
                None => role_opt
                    .as_ref()
                    .map(|r| r.effort.clone())
                    .unwrap_or_default(),
            };
            let requested_sandbox = match call
                .sandbox
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => match nodes::normalize_job_sandbox(raw) {
                    Ok(s) => s,
                    Err(err) => {
                        return Ok(ToolOutcome::failed(
                            tool,
                            format!("沙箱级别无效 `{raw}`：{}。", err.1),
                            format!("（沙箱级别 `{raw}` 无效。）"),
                        ));
                    }
                },
                None => role_opt
                    .as_ref()
                    .map(|r| r.sandbox.clone())
                    .unwrap_or_default(),
            };

            let resolved_project = if let Some(raw_proj) = call
                .project
                .as_deref()
                .or(call.project_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let uid_p = user_id.to_owned();
                let q = raw_proj.to_owned();
                let found = hub
                    .db
                    .read(move |conn| crate::projects::resolve_project_sync(conn, &uid_p, &q))
                    .await?;
                if found.is_none() {
                    return Ok(ToolOutcome::failed(
                        tool,
                        format!("未找到名为 `{raw_proj}` 的已注册项目。"),
                        format!("（未找到已注册项目 `{raw_proj}`。）"),
                    ));
                }
                found
            } else {
                None
            };
            let target_branch = match call
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw_b) => match crate::projects::normalize_branch_name(raw_b) {
                    Ok(b) => b,
                    Err(err) => {
                        return Ok(ToolOutcome::failed(
                            tool,
                            format!("分支名无效 `{raw_b}`：{}。", err.1),
                            format!("（分支名 `{raw_b}` 无效。）"),
                        ));
                    }
                },
                None => String::new(),
            };

            let preferred_node = call
                .node_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    resolved_project
                        .as_ref()
                        .map(|p| p.node_id.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    role_opt
                        .as_ref()
                        .map(|r| r.node_id.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| ctx.matched_rule_target.clone());
            let prefer_cloud = call.prefer_cloud.unwrap_or(false);
            let raw_tid = call.thread_id.as_deref().map(str::trim);
            let topic_title = call
                .thread_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&title);
            let skip_thread = raw_tid.is_some_and(|s| s.eq_ignore_ascii_case("none"))
                || (!ctx.interactive
                    && raw_tid.is_none_or(|s| s.is_empty())
                    && ctx.active_thread_id.is_none());
            let mut created_fresh_thread: Option<String> = None;
            let task_thread_id = if skip_thread {
                None
            } else {
                let candidate = raw_tid
                    .filter(|s| !s.is_empty())
                    .or(ctx.active_thread_id.as_deref());
                match resolve_or_create_thread(hub, user_id, candidate, Some(topic_title), &title)
                    .await?
                {
                    Some(tid) => {
                        if candidate.is_some_and(|c| c.eq_ignore_ascii_case("new")) {
                            created_fresh_thread = Some(tid.clone());
                        }
                        Some(tid)
                    }
                    None => {
                        let tid = create_thread(hub, user_id, topic_title).await?;
                        created_fresh_thread = Some(tid.clone());
                        Some(tid)
                    }
                }
            };
            let require_elevation = call.require_elevation.unwrap_or(false);
            if require_elevation && ctx.allowed_tools.is_some() {
                return Ok(ToolOutcome::failed(
                    tool,
                    "受限后台任务不允许发起单次放行申请。",
                    "（后台任务不允许自动申请单次放行。）",
                ));
            }
            let role_name = role_opt.as_ref().map(|r| r.name.as_str()).unwrap_or("");
            let goal_id_opt = call
                .goal_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let on_complete = if ctx.callback_depth < super::MAX_CALLBACK_DEPTH {
                call.on_complete.as_deref().unwrap_or("").trim()
            } else {
                ""
            };
            match dispatch_to_node(
                hub,
                user_id,
                preferred_node.as_deref(),
                prefer_cloud,
                requested_agent.as_deref(),
                role_name,
                &requested_model,
                &requested_effort,
                &requested_sandbox,
                require_elevation,
                &title,
                &instr,
                task_thread_id.as_deref(),
                goal_id_opt,
                resolved_project.as_ref().map(|p| p.id.as_str()),
                &target_branch,
                on_complete,
                ctx.callback_depth,
            )
            .await?
            {
                Ok(mut info) => {
                    if let Some(ref tid) = task_thread_id {
                        ctx.active_thread_id = Some(tid.clone());
                    }
                    let mut meta_parts: Vec<&str> = Vec::new();
                    if let Some(k) = info["node_kind"].as_str().filter(|s| !s.is_empty()) {
                        meta_parts.push(k);
                    }
                    if let Some(r) = info["role"].as_str().filter(|s| !s.is_empty()) {
                        meta_parts.push(r);
                    }
                    if let Some(a) = info["agent"].as_str().filter(|s| !s.is_empty()) {
                        meta_parts.push(a);
                    }
                    if let Some(m) = info["model"].as_str().filter(|s| !s.is_empty()) {
                        meta_parts.push(m);
                    }
                    let meta_str = meta_parts.join(" / ");
                    if let Some(code) = info
                        .as_object_mut()
                        .and_then(|m| m.remove("approval_code"))
                        .and_then(|v| v.as_str().map(str::to_owned))
                    {
                        let node_name = info["node_name"].as_str().unwrap_or("");
                        let task_id_s = info["task_id"].as_str().unwrap_or("");
                        let note = format!(
                            "> 待确认单次放行（{node_name} · {title}）：请回复 `/approve {code}`（10 分钟内有效）或在右侧抽屉长按「单次放行执行」。"
                        );
                        ctx.approval_prompts.push((code.clone(), note));
                        if !ctx.from_im {
                            let h_bg = hub.clone();
                            let uid_bg = user_id.to_owned();
                            let im_title = format!("待确认单次放行：{title}");
                            let im_body = format!(
                                "节点「{node_name}」等待确认单次放行。\n\n回复 `/approve {code}`（10 分钟内有效）即可立即执行。"
                            );
                            tokio::spawn(async move {
                                crate::integrations::im::maybe_notify(
                                    &h_bg, &uid_bg, "delivery", &im_title, &im_body,
                                )
                                .await;
                            });
                        }
                        let observation = format!(
                            "已创建待人工确认的单次放行任务 {task_id_s}（目标节点 {node_name}，{meta_str}，尚未入队执行），审批码为 `{code}`（10 分钟内有效）。请简短说明需访问宿主机凭据/外部路径的原因，并明确告知用户回复 `/approve {code}` 或在右侧抽屉长按「单次放行执行」。"
                        );
                        ctx.dispatched_tasks.push(info);
                        return Ok(ToolOutcome {
                            tool: tool.to_owned(),
                            ok: true,
                            observation,
                            user_note: String::new(),
                            needs_followup: true,
                        });
                    }
                    let observation = format!(
                        "已派发任务 {} 到节点 {}（{}，{}），节点完成后结果会自动发回聊天。",
                        info["task_id"].as_str().unwrap_or(""),
                        info["node_name"].as_str().unwrap_or(""),
                        meta_str,
                        if info["online"].as_bool().unwrap_or(false) {
                            "在线"
                        } else {
                            "离线，上线后执行"
                        }
                    );
                    ctx.dispatched_tasks.push(info);
                    Ok(ToolOutcome::done(tool, observation))
                }
                Err(reason) => {
                    if let Some(ref dead_tid) = created_fresh_thread {
                        let _ = delete_empty_thread(hub, user_id, dead_tid).await;
                    }
                    Ok(ToolOutcome::failed(
                        tool,
                        format!("派发失败：{reason}。"),
                        format!("（{reason}。）"),
                    ))
                }
            }
        }
        "delegate_colleague" => {
            ctx.stage("正在发起同事协作…");
            let Some(peer) = call
                .peer
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(ToolOutcome::failed(
                    tool,
                    "缺少 peer 参数。",
                    "（协作请求缺少同事名称。）",
                ));
            };
            let instr = call
                .instruction
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(ctx.message);
            match collab::delegate_to_peer(hub, user_id, peer, instr).await {
                Ok((peer_name, task_id, mode)) => {
                    ctx.dispatched_tasks.push(json!({
                        "task_id": task_id,
                        "peer": peer_name,
                        "mode": mode,
                    }));
                    Ok(ToolOutcome::done(
                        tool,
                        format!("已向 {peer_name} 发起协作任务 {task_id}（模式：{mode}）。"),
                    ))
                }
                Err(_) => Ok(ToolOutcome::failed(
                    tool,
                    format!("未找到名为 `{peer}` 的活跃同事。"),
                    format!("（未找到名为 `{peer}` 的活跃同事。）"),
                )),
            }
        }
        other => Ok(ToolOutcome::failed(
            other,
            format!("未知工具 `{other}`，请只使用系统提示中列出的工具。"),
            String::new(),
        )),
    }
}

async fn apply_update_memory(hub: &Hub, user_id: &str, call: &ToolCall) -> Result<()> {
    update_profile_service(
        hub,
        user_id,
        ProfilePatch {
            name: call.name.clone(),
            avatar_id: call.avatar_id.clone(),
            soul_md: call.soul_md.clone(),
            memory_md: call.memory_replace.clone(),
            memory_append: call.memory_append.clone(),
        },
        false,
        Some(("update_memory", "Updated SOUL/MEMORY")),
    )
    .await?;
    Ok(())
}

async fn apply_manage_cron(hub: &Hub, user_id: &str, call: &ToolCall) -> Result<ToolOutcome> {
    let tool = "manage_cron";
    let act = call.action.as_deref().unwrap_or("add").trim();
    match act {
        "delete" => {
            let id = call.cron_id.as_deref().unwrap_or("");
            match automation::delete_cron_service(hub, user_id, id).await {
                Ok(deleted_id) => Ok(ToolOutcome::done(
                    tool,
                    format!("已删除定时任务 `{deleted_id}`。"),
                )),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("删除定时任务失败：{}。", err.1),
                    format!("（删除定时任务失败：{}。）", err.1),
                )),
            }
        }
        "add" => {
            let input = automation::CreateCronInput {
                interval_minutes: call.interval_minutes.unwrap_or(60),
                daily_time_cst: call.daily_time_cst.clone(),
                instruction: call.instruction.clone().unwrap_or_default(),
                target: call.target.clone(),
                role: call.role.clone().unwrap_or_default(),
                on_complete: call.on_complete.clone().unwrap_or_default(),
            };
            match automation::create_cron_service(hub, user_id, input).await {
                Ok(job) => Ok(ToolOutcome::done(
                    tool,
                    format!("已创建定时任务 `{}`。", job.id),
                )),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("创建定时任务失败：{}。", err.1),
                    format!("（创建定时任务失败：{}。）", err.1),
                )),
            }
        }
        other => Ok(ToolOutcome::failed(
            tool,
            format!("不支持的定时任务操作 `{other}`，仅支持 `add` 或 `delete`。"),
            format!("（不支持的定时任务操作 `{other}`。）"),
        )),
    }
}

async fn apply_manage_rule(hub: &Hub, user_id: &str, call: &ToolCall) -> Result<ToolOutcome> {
    let tool = "manage_rule";
    let act = call.action.as_deref().unwrap_or("add").trim();
    match act {
        "delete" => {
            let id = call.rule_id.as_deref().unwrap_or("");
            match automation::delete_rule_service(hub, user_id, id).await {
                Ok(deleted_id) => Ok(ToolOutcome::done(
                    tool,
                    format!("已删除分发规则 `{deleted_id}`。"),
                )),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("删除分发规则失败：{}。", err.1),
                    format!("（删除分发规则失败：{}。）", err.1),
                )),
            }
        }
        "add" => {
            let input = automation::CreateRuleInput {
                keyword: call.keyword.clone().unwrap_or_default(),
                target_node_id: call.node_id.clone().unwrap_or_else(|| "cloud".into()),
                require_human: false,
            };
            match automation::create_rule_service(hub, user_id, input).await {
                Ok(rule) => Ok(ToolOutcome::done(
                    tool,
                    format!("已创建分发规则 `{}`。", rule.id),
                )),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("创建分发规则失败：{}。", err.1),
                    format!("（创建分发规则失败：{}。）", err.1),
                )),
            }
        }
        other => Ok(ToolOutcome::failed(
            tool,
            format!("不支持的分发规则操作 `{other}`，仅支持 `add` 或 `delete`。"),
            format!("（不支持的分发规则操作 `{other}`。）"),
        )),
    }
}

async fn apply_manage_role(
    hub: &Hub,
    user_id: &str,
    node_list: &[nodes::NodeView],
    call: &ToolCall,
) -> Result<ToolOutcome> {
    let tool = "manage_role";
    let raw_name = call
        .name
        .as_deref()
        .or(call.role.as_deref())
        .unwrap_or("")
        .trim();
    let Some(norm_name) = roles::normalize_role_name(raw_name) else {
        return Ok(ToolOutcome::failed(
            tool,
            "缺少或非法的角色名称（需为 1..32 个字母、数字、下划线或连字符，不能以 `-` 开头）。",
            "（角色名称无效。）",
        ));
    };

    let act = call.action.as_deref().unwrap_or("upsert").trim();
    if act == "delete" {
        let uid = user_id.to_owned();
        let name_db = norm_name.clone();
        let deleted = hub
            .db
            .write(move |conn| roles::delete_role_sync(conn, &uid, &name_db))
            .await?;
        if !deleted {
            return Ok(ToolOutcome::failed(
                tool,
                format!("未找到名为 `{norm_name}` 的军团角色。"),
                format!("（未找到军团角色 `{norm_name}`。）"),
            ));
        }
        hub.events
            .emit(user_id.to_owned(), "brain", json!({"updated": "roles"}));
        return Ok(ToolOutcome::done(
            tool,
            format!("已删除军团角色 `{norm_name}`。"),
        ));
    }

    let next_desc = call
        .description
        .as_deref()
        .map(|s| truncate_bytes(s.trim(), 200));
    let next_agent = match call.agent.as_deref() {
        Some(raw) if raw.trim().is_empty() => Some(String::new()),
        Some(raw) => match nodes::normalize_agent_name(raw) {
            Some(norm) => Some(norm.to_owned()),
            None => {
                return Ok(ToolOutcome::failed(
                    tool,
                    format!(
                        "不支持的执行引擎 `{raw}`，可选引擎为：{}。",
                        nodes::CONFIGURABLE_AGENTS.join(", ")
                    ),
                    format!("（不支持的执行引擎 `{raw}`。）"),
                ));
            }
        },
        None => None,
    };
    let next_model = match call.model.as_deref() {
        Some(raw) => match nodes::normalize_model_name(raw) {
            Ok(m) => Some(m),
            Err(err) => {
                return Ok(ToolOutcome::failed(
                    tool,
                    format!("模型名称无效：{}。", err.1),
                    "（模型名称无效。）",
                ));
            }
        },
        None => None,
    };
    let next_effort = match call.effort.as_deref() {
        Some(raw) => match nodes::normalize_effort(raw) {
            Ok(e) => Some(e),
            Err(_) => {
                return Ok(ToolOutcome::failed(
                    tool,
                    format!(
                        "不支持的推理强度 `{raw}`，可选值：{}。",
                        nodes::VALID_EFFORTS.join(", ")
                    ),
                    format!("（不支持的推理强度 `{raw}`。）"),
                ));
            }
        },
        None => None,
    };
    let next_sandbox = match call.sandbox.as_deref() {
        Some(raw) => match nodes::normalize_job_sandbox(raw) {
            Ok(s) => Some(s),
            Err(_) => {
                return Ok(ToolOutcome::failed(
                    tool,
                    "沙箱级别仅支持 `readonly`、`workspace-write` 或空（默认），不允许通过对话提权到 `unsafe-full`。",
                    "（沙箱级别仅支持 readonly 或 workspace-write。）",
                ));
            }
        },
        None => None,
    };
    let next_node_id = match call.node_id.as_deref() {
        Some(raw) if raw.trim().is_empty() => Some(String::new()),
        Some(raw) => {
            let needle = raw.trim();
            match node_list
                .iter()
                .find(|n| n.id.eq_ignore_ascii_case(needle) || n.name.eq_ignore_ascii_case(needle))
            {
                Some(n) => Some(n.id.clone()),
                None => {
                    return Ok(ToolOutcome::failed(
                        tool,
                        format!(
                            "未找到名为 `{needle}` 的已注册节点；若不限定主机请将 node_id 留空。"
                        ),
                        format!("（未找到节点 `{needle}`。）"),
                    ));
                }
            }
        }
        None => None,
    };
    let next_prompt = call
        .prompt
        .as_deref()
        .map(|s| truncate_bytes(s.trim(), 2000));

    let uid = user_id.to_owned();
    let name_db = norm_name.clone();
    let saved = hub
        .db
        .write(move |conn| {
            let cur = roles::get_role_sync(conn, &uid, &name_db)?;
            let mut merged = cur.unwrap_or_else(|| AgentRole {
                name: name_db.clone(),
                description: String::new(),
                agent: String::new(),
                model: String::new(),
                effort: String::new(),
                sandbox: String::new(),
                node_id: String::new(),
                prompt: String::new(),
                updated_at: 0,
            });
            if let Some(d) = next_desc {
                merged.description = d;
            }
            if let Some(a) = next_agent {
                merged.agent = a;
            }
            if let Some(m) = next_model {
                merged.model = m;
            }
            if let Some(e) = next_effort {
                merged.effort = e;
            }
            if let Some(s) = next_sandbox {
                merged.sandbox = s;
            }
            if let Some(n) = next_node_id {
                merged.node_id = n;
            }
            if let Some(p) = next_prompt {
                merged.prompt = p;
            }
            roles::upsert_role_sync(conn, &uid, &merged)?;
            Ok(merged)
        })
        .await?;

    hub.events
        .emit(user_id.to_owned(), "brain", json!({"updated": "roles"}));

    let mut summary = vec![format!(
        "引擎={}",
        if saved.agent.is_empty() {
            "节点默认"
        } else {
            &saved.agent
        }
    )];
    if !saved.model.is_empty() {
        summary.push(format!("模型={}", saved.model));
    }
    if !saved.effort.is_empty() {
        summary.push(format!("推理={}", saved.effort));
    }
    if !saved.sandbox.is_empty() {
        summary.push(format!("沙箱={}", saved.sandbox));
    }
    if !saved.node_id.is_empty() {
        summary.push(format!("节点={}", saved.node_id));
    }
    let hint = if !saved.agent.is_empty()
        && !node_list
            .iter()
            .any(|n| nodes::node_supports_agent(n, &saved.agent))
    {
        format!(
            "（提示：当前没有节点启用 `{}` 引擎，请确认对应节点已配置并启用该引擎。）",
            saved.agent
        )
    } else {
        String::new()
    };
    Ok(ToolOutcome::done(
        tool,
        format!(
            "已保存军团角色 `{}`（{}）。{hint}",
            saved.name,
            summary.join(" / ")
        ),
    ))
}

async fn apply_manage_node(
    hub: &Hub,
    user_id: &str,
    node_list: &[nodes::NodeView],
    call: &ToolCall,
) -> Result<ToolOutcome> {
    let tool = "manage_node";
    let target = if let Some(raw) = call
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match node_list
            .iter()
            .find(|n| n.id.eq_ignore_ascii_case(raw) || n.name.eq_ignore_ascii_case(raw))
        {
            Some(n) => n,
            None => {
                let known = if node_list.is_empty() {
                    "暂无已注册节点".to_owned()
                } else {
                    node_list
                        .iter()
                        .map(|n| format!("{}（{}）", n.id, n.name))
                        .collect::<Vec<_>>()
                        .join("、")
                };
                return Ok(ToolOutcome::failed(
                    tool,
                    format!("未找到节点 `{raw}`（当前节点：{known}）。"),
                    format!("（未找到节点 `{raw}`。）"),
                ));
            }
        }
    } else if node_list.len() == 1 {
        &node_list[0]
    } else {
        let online: Vec<&nodes::NodeView> = node_list.iter().filter(|n| n.online).collect();
        if online.len() == 1 {
            online[0]
        } else {
            let known = if node_list.is_empty() {
                "暂无已注册节点".to_owned()
            } else {
                node_list
                    .iter()
                    .map(|n| format!("{}（{}）", n.id, n.name))
                    .collect::<Vec<_>>()
                    .join("、")
            };
            return Ok(ToolOutcome::failed(
                tool,
                format!("无法唯一确定目标节点，请指定 node_id（当前节点：{known}）。"),
                "（请指定需要修改的节点。）",
            ));
        }
    };

    let next_default = call.default_agent.as_deref().or(call.agent.as_deref());
    let next_allowed = call.allowed_agents.as_deref();
    if next_default.is_none() && next_allowed.is_none() {
        return Ok(ToolOutcome::failed(
            tool,
            "请至少提供 `default_agent` 或 `allowed_agents` 之一。",
            "（缺少要更新的节点引擎配置。）",
        ));
    }

    match nodes::update_node_config(hub, user_id, &target.id, None, next_default, next_allowed)
        .await
    {
        Ok(updated) => {
            let def_label = if updated.effective_default_agent.is_empty() {
                "auto"
            } else {
                updated.effective_default_agent.as_str()
            };
            let allowed_label = if updated.effective_agents.is_empty() {
                "默认".to_owned()
            } else {
                updated.effective_agents.join(",")
            };
            Ok(ToolOutcome::done(
                tool,
                format!(
                    "已更新节点 `{}`（{}）：默认引擎={}，可用引擎={}。",
                    updated.id, updated.name, def_label, allowed_label
                ),
            ))
        }
        Err(err) => Ok(ToolOutcome::failed(
            tool,
            format!("更新节点配置失败：{}。", err.1),
            format!("（更新节点配置失败：{}。）", err.1),
        )),
    }
}

async fn resolve_target_goal_id(
    ctx: &TurnContext<'_>,
    explicit: Option<&str>,
) -> Result<std::result::Result<String, String>> {
    if let Some(gid) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(Ok(gid.to_owned()));
    }
    let uid = ctx.user_id.to_owned();
    let active_tid = ctx.active_thread_id.clone();
    let list = ctx
        .hub
        .db
        .read(move |conn| crate::goals::list_goals_sync(conn, &uid, 10))
        .await?;
    let open: Vec<_> = list
        .into_iter()
        .filter(|g| !matches!(g.status.as_str(), "done" | "canceled"))
        .collect();
    if let Some(ref tid) = active_tid {
        if let Some(g) = open
            .iter()
            .find(|g| g.thread_id.as_deref() == Some(tid.as_str()))
        {
            return Ok(Ok(g.id.clone()));
        }
    }
    if open.len() == 1 {
        return Ok(Ok(open[0].id.clone()));
    }
    if open.is_empty() {
        return Ok(Err("当前没有进行中、等待中或受阻的自主推进目标。".into()));
    }
    let names = open
        .iter()
        .map(|g| format!("`{}`（{}）", g.id, g.title))
        .collect::<Vec<_>>()
        .join("、");
    Ok(Err(format!(
        "存在多个活跃目标（{names}），请指定 goal_id。"
    )))
}

async fn apply_manage_goal(ctx: &mut TurnContext<'_>, call: &ToolCall) -> Result<ToolOutcome> {
    let hub = ctx.hub;
    let user_id = ctx.user_id;
    let tool = "manage_goal";
    let action = call
        .action
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match action.as_str() {
        "create" => {
            ctx.stage("正在创建自主推进目标…");
            let title = match call.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(explicit) => explicit.to_owned(),
                None => truncate_bytes(
                    ctx.message.lines().next().unwrap_or("自主推进目标").trim(),
                    crate::goals::MAX_GOAL_TITLE_BYTES,
                ),
            };
            let objective = match call
                .objective
                .as_deref()
                .or(call.instruction.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(explicit) => explicit.to_owned(),
                None => truncate_bytes(ctx.message.trim(), crate::goals::MAX_GOAL_OBJECTIVE_BYTES),
            };
            let thread_id = call
                .thread_id
                .clone()
                .or_else(|| ctx.active_thread_id.clone());
            let input = crate::goals::CreateGoalInput {
                title,
                objective,
                done_criteria: call.done_criteria.clone(),
                risk_tier: call.risk_tier,
                project: call.project.clone().or_else(|| call.project_id.clone()),
                target_branch: call.branch.clone(),
                thread_id,
                max_iterations: call.max_iterations,
                max_work_orders: call.max_work_orders,
                auto_start: call.auto_start,
                auto_triggered: !ctx.interactive,
            };
            match crate::goals::create_goal_service(hub, user_id, input).await {
                Ok(goal) => {
                    ctx.created_goals.push(goal.id.clone());
                    if goal.thread_id.is_some() {
                        ctx.active_thread_id = goal.thread_id.clone();
                    }
                    let start_note = if goal.status == "active" {
                        crate::goals::spawn_goal_driver(
                            hub.clone(),
                            user_id.to_owned(),
                            goal.id.clone(),
                        );
                        "已启动自主推进首轮调度"
                    } else {
                        "等待人工确认后启动"
                    };
                    let branch_note = if goal.artifact_branch.is_empty() {
                        String::new()
                    } else {
                        format!("，持久分支 `{}`", goal.artifact_branch)
                    };
                    Ok(ToolOutcome::done(
                        tool,
                        format!(
                            "已创建自主目标「{}」（id=`{}`，Tier {}{}，预算 {} 轮 / {} 工单，{}）。",
                            goal.title,
                            goal.id,
                            goal.risk_tier,
                            branch_note,
                            goal.max_iterations,
                            goal.max_work_orders,
                            start_note
                        ),
                    ))
                }
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("创建目标失败：{}。", err.1),
                    format!("（创建目标失败：{}。）", err.1),
                )),
            }
        }
        "add_fact" => {
            let goal_id = match resolve_target_goal_id(ctx, call.goal_id.as_deref()).await? {
                Ok(gid) => gid,
                Err(msg) => return Ok(ToolOutcome::failed(tool, msg.clone(), format!("（{msg}）"))),
            };
            let kind = call
                .fact_kind
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("evidence");
            let title = call
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("结构化事实");
            let summary = call
                .summary
                .as_deref()
                .or(call.note.as_deref())
                .or(call.instruction.as_deref())
                .unwrap_or("")
                .trim();
            match crate::goals::record_goal_fact_service(
                hub,
                user_id,
                &goal_id,
                kind,
                title,
                json!({"summary": summary}),
            )
            .await
            {
                Ok(g) => Ok(ToolOutcome {
                    tool: tool.to_owned(),
                    ok: true,
                    observation: format!(
                        "已向目标「{}」（id=`{}`）追加 `{kind}` 事实（现有 {} 条事实）。若本轮需要继续派发工单、请示人工（wait_human）或标记完成（complete），请接着调用对应工具。",
                        g.title,
                        g.id,
                        g.facts.len()
                    ),
                    user_note: String::new(),
                    needs_followup: true,
                }),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("记录目标事实失败：{}。", err.1),
                    format!("（记录目标事实失败：{}。）", err.1),
                )),
            }
        }
        "wait_human" | "block" => {
            let goal_id = match resolve_target_goal_id(ctx, call.goal_id.as_deref()).await? {
                Ok(gid) => gid,
                Err(msg) => return Ok(ToolOutcome::failed(tool, msg.clone(), format!("（{msg}）"))),
            };
            let target_status = if action == "wait_human" {
                "waiting"
            } else {
                "blocked"
            };
            let reason = call
                .reason
                .as_deref()
                .or(call.note.as_deref())
                .or(call.summary.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if target_status == "waiting" {
                    "需要人工拍板确认"
                } else {
                    "遇到阻断问题，需要人工介入"
                });
            let options = call.options.as_deref().unwrap_or(&[]);
            match crate::goals::pause_or_block_goal_with_options_service(
                hub,
                user_id,
                &goal_id,
                target_status,
                reason,
                options,
            )
            .await
            {
                Ok(g) => Ok(ToolOutcome::done(
                    tool,
                    format!(
                        "目标「{}」（id=`{}`）已进入 `{}` 状态：{}。",
                        g.title, g.id, g.status, reason
                    ),
                )),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("更新目标状态失败：{}。", err.1),
                    format!("（更新目标状态失败：{}。）", err.1),
                )),
            }
        }
        "complete" => {
            ctx.stage("正在校验目标完成判据…");
            let goal_id = match resolve_target_goal_id(ctx, call.goal_id.as_deref()).await? {
                Ok(gid) => gid,
                Err(msg) => return Ok(ToolOutcome::failed(tool, msg.clone(), format!("（{msg}）"))),
            };
            let summary = call
                .summary
                .as_deref()
                .or(call.note.as_deref())
                .unwrap_or("")
                .trim();
            match crate::goals::complete_goal_service(hub, user_id, &goal_id, summary, false).await
            {
                Ok((g, true)) => Ok(ToolOutcome::done(
                    tool,
                    format!("目标「{}」（id=`{}`）已通过控制面完成判据并标记为 done。", g.title, g.id),
                )),
                Ok((g, false)) => Ok(ToolOutcome::done(
                    tool,
                    format!(
                        "目标「{}」（id=`{}`）为高风险 Tier 2，已通过客观检查并进入 waiting，等待人工最终确认交付。",
                        g.title, g.id
                    ),
                )),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("完成判据未通过：{}。", err.1),
                    format!("（{}）", err.1),
                )),
            }
        }
        "approve" | "resume" | "pause" | "cancel" => {
            if !ctx.interactive && matches!(action.as_str(), "approve" | "resume") {
                return Ok(ToolOutcome::failed(
                    tool,
                    "后台自主调度回合不允许自行执行 approve 或 resume，必须等待人工裁决。",
                    "（后台任务禁止自行批准或解除熔断。）",
                ));
            }
            ctx.stage("正在更新目标状态…");
            let goal_id = match resolve_target_goal_id(ctx, call.goal_id.as_deref()).await? {
                Ok(gid) => gid,
                Err(msg) => return Ok(ToolOutcome::failed(tool, msg.clone(), format!("（{msg}）"))),
            };
            let note = call
                .note
                .as_deref()
                .or(call.reason.as_deref())
                .or(call.summary.as_deref());
            match crate::goals::apply_goal_action_service(hub, user_id, &goal_id, &action, note)
                .await
            {
                Ok(g) => {
                    if g.thread_id.is_some() {
                        ctx.active_thread_id = g.thread_id.clone();
                    }
                    Ok(ToolOutcome::done(
                        tool,
                        format!(
                            "已对目标「{}」（id=`{}`）执行 `{}`，当前状态={}（轮次 {}/{} · 工单 {}/{}）。",
                            g.title,
                            g.id,
                            action,
                            g.status,
                            g.iterations_used,
                            g.max_iterations,
                            g.work_orders_used,
                            g.max_work_orders
                        ),
                    ))
                }
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("更新目标失败：{}。", err.1),
                    format!("（更新目标失败：{}。）", err.1),
                )),
            }
        }
        _ => Ok(ToolOutcome::failed(
            tool,
            "manage_goal.action 仅支持 create / add_fact / wait_human / block / complete / approve / resume / pause / cancel。",
            "（无效的目标操作。）",
        )),
    }
}

async fn apply_manage_project(ctx: &TurnContext<'_>, call: &ToolCall) -> Result<ToolOutcome> {
    let hub = ctx.hub;
    let user_id = ctx.user_id;
    let tool = "manage_project";
    let unpriv = ctx.from_im || ctx.allowed_tools.is_some();
    let action = call
        .action
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match action.as_str() {
        "upsert" => {
            ctx.stage("正在保存项目配置…");
            let input = crate::projects::SaveProjectInput {
                name: call
                    .name
                    .clone()
                    .or_else(|| call.project.clone())
                    .unwrap_or_default(),
                scope: call.scope.clone(),
                node_id: call.node_id.clone(),
                repo_path: call.repo_path.clone().unwrap_or_default(),
                base_branch: call.base_branch.clone(),
                verify_cmd: call.verify_cmd.clone(),
            };
            match crate::projects::upsert_project_from_source(hub, user_id, input, unpriv).await {
                Ok(p) => Ok(ToolOutcome::done(
                    tool,
                    format!(
                        "已保存项目 `{}`（id=`{}`，scope={}，路径={}，基线={}）。",
                        p.name, p.id, p.scope, p.repo_path, p.base_branch
                    ),
                )),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("保存项目失败：{}。", err.1),
                    format!("（保存项目失败：{}。）", err.1),
                )),
            }
        }
        "delete" => {
            ctx.stage("正在删除项目…");
            let pid = call
                .project_id
                .as_deref()
                .or(call.project.as_deref())
                .unwrap_or("")
                .trim();
            match crate::projects::delete_project_from_source(hub, user_id, pid, unpriv).await {
                Ok(()) => Ok(ToolOutcome::done(tool, format!("已删除项目 `{pid}`。"))),
                Err(err) => Ok(ToolOutcome::failed(
                    tool,
                    format!("删除项目失败：{}。", err.1),
                    format!("（删除项目失败：{}。）", err.1),
                )),
            }
        }
        _ => Ok(ToolOutcome::failed(
            tool,
            "manage_project.action 仅支持 upsert 或 delete。",
            "（无效的项目操作。）",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_to_node(
    hub: &Hub,
    user_id: &str,
    preferred_node: Option<&str>,
    prefer_cloud: bool,
    requested_agent: Option<&str>,
    role_name: &str,
    model: &str,
    effort: &str,
    sandbox: &str,
    require_elevation: bool,
    title: &str,
    instruction: &str,
    thread_id: Option<&str>,
    goal_id: Option<&str>,
    project_id: Option<&str>,
    target_branch: &str,
    on_complete: &str,
    callback_depth: i64,
) -> Result<std::result::Result<Value, String>> {
    let uid = user_id.to_owned();
    let pref = preferred_node.map(str::to_owned);
    let req_ag = requested_agent.map(str::to_owned);
    let role_db = role_name.to_owned();
    let model_db = model.to_owned();
    let effort_db = effort.to_owned();
    let sandbox_db = sandbox.to_owned();
    let t = title.to_owned();
    let instr = instruction.to_owned();
    let thr = thread_id.map(str::to_owned);
    let gid_db = goal_id.map(str::to_owned);
    let proj_db = project_id.map(str::to_owned);
    let branch_db = target_branch.to_owned();
    let cb = on_complete.to_owned();
    let route_hint = format!("{t} {instr}");
    let (res, goal_sse) = hub
        .db
        .write(move |conn| {
            // If dispatching for a Goal without explicit node/project, use Goal's bound project node as hint.
            let goal_pref_node: Option<String> = if pref.is_none() {
                if let Some(ref gid) = gid_db {
                    conn.query_row(
                        "SELECT COALESCE(p.node_id, '')
                         FROM goals g
                         LEFT JOIN projects p ON p.id = g.project_id
                         WHERE g.id = ?1 AND g.user_id = ?2",
                        params![gid, uid],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                } else {
                    None
                }
            } else {
                None
            };
            let effective_pref = pref.as_deref().or(goal_pref_node.as_deref());
            let Some(node) = nodes::pick_node_for_task_with_agent_sync(
                conn,
                &uid,
                effective_pref,
                prefer_cloud,
                Some(&route_hint),
                req_ag.as_deref(),
            )?
            else {
                let reason = match req_ag.as_deref() {
                    Some(ag) => format!("当前没有启用 `{ag}` 引擎的执行节点"),
                    None => "当前没有已注册的 PC 或云端执行节点".to_owned(),
                };
                return Ok((Err(reason), None));
            };
            if let Some(ag) = req_ag.as_deref() {
                if !nodes::node_supports_agent(&node, ag) {
                    let enabled = if node.effective_agents.is_empty() {
                        "仅默认引擎".to_owned()
                    } else {
                        node.effective_agents.join(", ")
                    };
                    return Ok((
                        Err(format!(
                            "节点 {} 当前启用引擎为 [{}]，不支持 `{ag}`",
                            node.name, enabled
                        )),
                        None,
                    ));
                }
            }
            if require_elevation {
                let supports_elevated = node
                    .capabilities
                    .split('|')
                    .any(|seg| seg.trim().eq_ignore_ascii_case("elevated:1"));
                if !supports_elevated {
                    return Ok((
                        Err(format!(
                            "节点 {} 未开启单次放行支持（请在节点启动参数中加入 --allow-elevated）",
                            node.name
                        )),
                        None,
                    ));
                }
            }
            let job_agent = req_ag
                .as_deref()
                .unwrap_or(node.default_agent.as_str())
                .to_owned();
            let effective_agent = if !job_agent.is_empty() {
                job_agent.clone()
            } else {
                node.effective_default_agent.clone()
            };
            let now = now_unix();
            let task_id = format!("tsk_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut eff_project = proj_db.clone();
            let mut eff_branch = branch_db.clone();
            let mut eff_thread = thr.clone();
            let mut goal_ev: Option<(String, &'static str)> = None;
            if let Some(ref gid) = gid_db {
                match crate::goals::bind_work_order_in_tx(&tx, &uid, gid, &task_id, &t, now)? {
                    crate::goals::GoalBindOutcome::BudgetExhausted { reason } => {
                        tx.commit()?;
                        return Ok((Err(reason), Some((gid.clone(), "blocked"))));
                    }
                    crate::goals::GoalBindOutcome::Bound {
                        project_id: gp,
                        artifact_branch: gb,
                        thread_id: gt,
                    } => {
                        if let Some(bound_gp) = gp {
                            if eff_project.as_deref().is_some_and(|p| p != bound_gp) {
                                tx.commit()?;
                                return Ok((
                                    Err("派单指定项目与 Goal 绑定权威项目不一致，禁止绕过目标门禁"
                                        .to_owned()),
                                    None,
                                ));
                            }
                            eff_project = Some(bound_gp);
                        }
                        if eff_branch.is_empty() {
                            eff_branch = gb;
                        }
                        if eff_thread.is_none() {
                            eff_thread = gt;
                        }
                        goal_ev = Some((gid.clone(), "waiting"));
                    }
                }
            }
            if let Some(ref pid) = eff_project {
                match crate::projects::get_authoritative_project_for_exec_sync(&tx, &uid, pid)? {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        tx.commit()?;
                        return Ok((Err("关联项目非群体共享或访问权限已撤销".to_owned()), None));
                    }
                    Err(reason) => {
                        tx.commit()?;
                        return Ok((Err(reason.to_owned()), None));
                    }
                }
            }
            if require_elevation {
                let code = nodes::create_pending_elevated_task_in_tx(
                    &tx,
                    &task_id,
                    &uid,
                    &uid,
                    &node.id,
                    &t,
                    &instr,
                    nodes::EnqueueOptions {
                        thread_id: eff_thread.as_deref(),
                        goal_id: gid_db.as_deref(),
                        project_id: eff_project.as_deref(),
                        target_branch: &eff_branch,
                        on_complete: &cb,
                        callback_depth,
                        agent: &job_agent,
                        role: &role_db,
                        model: &model_db,
                        effort: &effort_db,
                        sandbox: "elevated",
                    },
                    now,
                )?;
                if let Some(ref tid) = eff_thread {
                    tx.execute(
                        "UPDATE threads SET node_id = COALESCE(node_id, ?3), updated_at = ?4
                         WHERE id = ?1 AND user_id = ?2",
                        params![tid, uid, node.id, now],
                    )?;
                }
                record_audit(
                    &tx,
                    &uid,
                    "task_elevate_requested",
                    "pending",
                    &format!("{} -> {}", node.name, t),
                    &truncate_bytes(&instr, 200),
                )?;
                tx.commit()?;
                return Ok((
                    Ok(json!({
                        "task_id": task_id,
                        "thread_id": eff_thread,
                        "goal_id": gid_db,
                        "project_id": eff_project,
                        "target_branch": eff_branch,
                        "node_id": node.id,
                        "node_name": node.name,
                        "node_kind": node.kind,
                        "agent": effective_agent,
                        "role": role_db,
                        "model": model_db,
                        "effort": effort_db,
                        "sandbox": "elevated",
                        "status": "pending",
                        "mode": "pending_approval",
                        "approval_code": code,
                        "online": node.online,
                    })),
                    goal_ev,
                ));
            }
            nodes::create_task_and_enqueue_in_tx(
                &tx,
                &task_id,
                &uid,
                &uid,
                &node.id,
                &t,
                &instr,
                "manual",
                nodes::EnqueueOptions {
                    thread_id: eff_thread.as_deref(),
                    goal_id: gid_db.as_deref(),
                    project_id: eff_project.as_deref(),
                    target_branch: &eff_branch,
                    on_complete: &cb,
                    callback_depth,
                    agent: &job_agent,
                    role: &role_db,
                    model: &model_db,
                    effort: &effort_db,
                    sandbox: &sandbox_db,
                },
                now,
            )?;
            if let Some(ref tid) = eff_thread {
                tx.execute(
                    "UPDATE threads SET node_id = COALESCE(node_id, ?3), updated_at = ?4
                     WHERE id = ?1 AND user_id = ?2",
                    params![tid, uid, node.id, now],
                )?;
            }
            record_audit(
                &tx,
                &uid,
                "dispatch_node",
                "queued",
                &format!("{} -> {}", node.name, t),
                &truncate_bytes(&instr, 200),
            )?;
            tx.commit()?;
            Ok((
                Ok(json!({
                    "task_id": task_id,
                    "thread_id": eff_thread,
                    "goal_id": gid_db,
                    "project_id": eff_project,
                    "target_branch": eff_branch,
                    "node_id": node.id,
                    "node_name": node.name,
                    "node_kind": node.kind,
                    "agent": effective_agent,
                    "role": role_db,
                    "model": model_db,
                    "effort": effort_db,
                    "sandbox": sandbox_db,
                    "online": node.online,
                })),
                goal_ev,
            ))
        })
        .await?;
    if let Some((gid, st)) = goal_sse {
        hub.events.emit(
            user_id.to_owned(),
            "goal",
            json!({"goal_id": gid, "status": st}),
        );
    }
    if let Ok(ref info) = res {
        if info["mode"].as_str() != Some("pending_approval") {
            if let Some(nid) = info["node_id"].as_str() {
                hub.node_waiters.notify(user_id, nid);
            }
        }
        hub.events.emit(user_id.to_owned(), "task", info.clone());
    }
    Ok(res)
}

async fn apply_manage_thread(ctx: &mut TurnContext<'_>, call: &ToolCall) -> Result<ToolOutcome> {
    let tool = "manage_thread";
    let hub = ctx.hub;
    let user_id = ctx.user_id;
    let act = call.action.as_deref().unwrap_or("bind").trim();
    let target_tid = call
        .thread_id
        .as_deref()
        .or(ctx.active_thread_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let title = call
        .title
        .as_deref()
        .or(call.thread_title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match act {
        "create" => {
            let topic =
                title.unwrap_or_else(|| ctx.message.lines().next().unwrap_or("新话题").trim());
            let tid = create_thread(hub, user_id, topic).await?;
            ctx.active_thread_id = Some(tid.clone());
            hub.events
                .emit(user_id.to_owned(), "brain", json!({"updated": "threads"}));
            Ok(ToolOutcome::done(
                tool,
                format!("已新建工作线程 {tid}（{topic}）。"),
            ))
        }
        "bind" => {
            let Some(ref tid) = target_tid else {
                return Ok(ToolOutcome::failed(
                    tool,
                    "缺少要绑定的 thread_id。",
                    "（缺少 thread_id。）",
                ));
            };
            let Some(found) =
                resolve_or_create_thread(hub, user_id, Some(tid), title, title.unwrap_or("新话题"))
                    .await?
            else {
                return Ok(ToolOutcome::failed(
                    tool,
                    format!("未找到工作线程 `{tid}`。"),
                    format!("（未找到工作线程 `{tid}`。）"),
                ));
            };
            ctx.active_thread_id = Some(found.clone());
            hub.events
                .emit(user_id.to_owned(), "brain", json!({"updated": "threads"}));
            Ok(ToolOutcome::done(
                tool,
                format!("已将当前对话绑定到工作线程 {found}。"),
            ))
        }
        "rename" => {
            let Some(ref tid) = target_tid else {
                return Ok(ToolOutcome::failed(
                    tool,
                    "缺少要重命名的 thread_id。",
                    "（缺少 thread_id。）",
                ));
            };
            if title.is_none() {
                return Ok(ToolOutcome::failed(
                    tool,
                    "rename 需要提供新的 title。",
                    "（缺少新标题。）",
                ));
            }
            if !update_thread_meta(hub, user_id, tid, title).await? {
                return Ok(ToolOutcome::failed(
                    tool,
                    format!("未找到工作线程 `{tid}`。"),
                    format!("（未找到工作线程 `{tid}`。）"),
                ));
            }
            hub.events
                .emit(user_id.to_owned(), "brain", json!({"updated": "threads"}));
            Ok(ToolOutcome::done(tool, format!("已更新工作线程 {tid}。")))
        }
        "archive" => {
            let Some(ref tid) = target_tid else {
                return Ok(ToolOutcome::failed(
                    tool,
                    "缺少要归档的 thread_id。",
                    "（缺少 thread_id。）",
                ));
            };
            archive_thread(hub, user_id, tid).await?;
            hub.events
                .emit(user_id.to_owned(), "brain", json!({"updated": "threads"}));
            Ok(ToolOutcome::done(tool, format!("已归档线程 {tid}。")))
        }
        other => Ok(ToolOutcome::failed(
            tool,
            format!("不支持的线程操作 `{other}`（可选 bind/create/rename/archive）。"),
            format!("（不支持的线程操作 `{other}`。）"),
        )),
    }
}
