//! Brain system prompt construction and native OpenAI tool schema definitions.
use super::{roles::AgentRole, threads::ThreadView, AgentProfile};
use crate::{
    automation,
    config::{truncate_bytes, truncate_head_tail_bytes},
    nodes,
};
use serde_json::{json, Value};

pub(super) const DEFAULT_AGENT_NAME: &str = "Agenct";
pub(super) const SOUL_PROMPT_BUDGET_BYTES: usize = 1500;
pub(super) const MEMORY_PROMPT_BUDGET_BYTES: usize = 4800;
pub(super) const SUMMARY_PROMPT_BUDGET_BYTES: usize = 2000;
pub(super) const DEFAULT_SOUL_MD: &str = "- 身份：你的 7×24h 个人超级智能体 Agenct。\n- 风格：像靠谱的人类助理一样自然、干练、简短（默认 3～5 句、≤6 行以内，除非用户明确要求详细展开）；结论先行，有具体出处或链接时文末顺手带一句；不要套「待审批：」「结论：」「来源：」这类死板的填表标签，也不堆大标题和大表格。\n- 原则：云端能直接解决的直接解决；涉及本机代码或终端时调度在线节点；跨人承诺或高危操作主动说明边界。";
pub(super) const DEFAULT_MEMORY_MD: &str =
    "暂无长期记忆。在对话中告诉我你的习惯、规矩或环境事实，我会自动整理记住。";
pub(super) const VISION_CAPTION_PROMPT: &str =
    "VISION_CAPTION_TASK：你是识图助手。用中文客观描述这张图片，供另一个只能读文字的助手理解：\
先一句话说明图片类型（终端/报错截图、网页或应用界面、文档、照片、图表等），\
再逐字转录图中所有关键文字（报错信息、命令、日志、标题、按钮、表格数据），最后补充布局或异常之处。\
不要猜测图片之外的信息，不要给建议。";

fn fn_schema(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
            }
        }
    })
}

/// Builds OpenAI-compatible `tools` definitions, optionally filtered by `allowed_tools`.
pub(super) fn tool_definitions(allowed_tools: Option<&[&str]>) -> Vec<Value> {
    let all = vec![
        (
            "update_memory",
            fn_schema(
                "update_memory",
                "更新智能体名称、头像、人设 SOUL 或长期记忆 MEMORY",
                json!({
                    "name": {"type": "string", "description": "新称呼"},
                    "avatar_id": {"type": "string", "enum": ["agenct", "buddy", "sakura", "violet", "cheshire"]},
                    "soul_md": {"type": "string", "description": "替换人设文本"},
                    "memory_append": {"type": "string", "description": "追加一条长期记忆或规矩"},
                    "memory_replace": {"type": "string", "description": "整体替换整理后的长期记忆"}
                }),
                &[],
            ),
        ),
        (
            "manage_cron",
            fn_schema(
                "manage_cron",
                "新增或删除定时任务（直派节点任务支持指定军团角色 role 与完成后自动回流跟进 on_complete，如自动串联只读 reviewer 复核）",
                json!({
                    "action": {"type": "string", "enum": ["add", "delete"]},
                    "cron_id": {"type": "string"},
                    "daily_time_cst": {"type": "string", "description": "每天北京时间 HH:MM"},
                    "interval_minutes": {"type": "integer", "description": "间隔分钟数 (1..10080)"},
                    "target": {"type": "string", "description": "cloud / auto / cloud-node / node_id（指定 role 或 on_complete 时省略则自动选节点）"},
                    "role": {"type": "string", "description": "可选：直派节点定时任务使用的已配置军团角色名（如 executor / planner / reviewer）"},
                    "on_complete": {"type": "string", "description": "可选：节点完成后自动回流大脑验收/串联下一步（如调用只读 reviewer 审查最新提交）的跟进目标，<=1000 字节"},
                    "instruction": {"type": "string", "description": "定时触发时执行的完整指令（1..8000 字节，支持多行）"}
                }),
                &["action"],
            ),
        ),
        (
            "manage_rule",
            fn_schema(
                "manage_rule",
                "新增或删除关键词自动分发规则",
                json!({
                    "action": {"type": "string", "enum": ["add", "delete"]},
                    "rule_id": {"type": "string"},
                    "keyword": {"type": "string"},
                    "node_id": {"type": "string"}
                }),
                &["action"],
            ),
        ),
        (
            "manage_role",
            fn_schema(
                "manage_role",
                "新增、修改或删除军团角色（如 planner / executor / reviewer；修改时省略的字段保持原值，传空字符串可清空）",
                json!({
                    "action": {"type": "string", "enum": ["upsert", "delete"]},
                    "name": {"type": "string", "description": "角色名（1..32 字符，如 planner / executor / reviewer）"},
                    "description": {"type": "string", "description": "一句话分工说明"},
                    "agent": {"type": "string", "enum": ["", "claude", "codex", "agy", "opencode"], "description": "执行引擎（空字符串表示跟随节点默认）"},
                    "model": {"type": "string", "description": "指定模型名（如 claude-opus-5-5-high、opus-5.5、gpt-6.2-sol、openai/o3，禁止空格）"},
                    "effort": {"type": "string", "enum": ["", "minimal", "low", "medium", "high", "xhigh", "max"], "description": "推理强度"},
                    "sandbox": {"type": "string", "enum": ["", "readonly", "workspace-write"], "description": "沙箱收紧级别：planner/reviewer 推荐 readonly，executor 推荐 workspace-write"},
                    "node_id": {"type": "string", "description": "可选首选节点 ID 或名称"},
                    "prompt": {"type": "string", "description": "该角色每次执行自动附加的专属纪律/系统提示"}
                }),
                &["action", "name"],
            ),
        ),
        (
            "manage_node",
            fn_schema(
                "manage_node",
                "修改执行节点（如 homelab）的默认执行引擎或启用引擎白名单并立即持久化",
                json!({
                    "node_id": {"type": "string", "description": "目标节点 ID 或名称（仅有一个节点或唯一在线节点时可省略）"},
                    "default_agent": {"type": "string", "enum": ["", "claude", "codex", "agy", "opencode"], "description": "节点默认执行引擎（空字符串表示跟随节点自动检测）"},
                    "allowed_agents": {"type": "array", "items": {"type": "string"}, "description": "可选：允许使用的执行引擎白名单；传空数组清空自定义限制"}
                }),
                &[],
            ),
        ),
        (
            "fetch_gitlab_commits",
            fn_schema(
                "fetch_gitlab_commits",
                "拉取已配置 GitLab 账号的近期仓库提交摘要（仅在 GitLab PAT 已配置时使用）",
                json!({}),
                &[],
            ),
        ),
        (
            "dispatch_node",
            fn_schema(
                "dispatch_node",
                "派发任务给在线 PC 或云端执行节点执行代码/命令/仓库查询；支持按军团角色与 thread_id（单个具体 Topic 维度）续接会话",
                json!({
                    "thread_id": {"type": "string", "description": "沿用同子话题的活跃 thr_xxx；开启新 Topic 传 new；一次性只读查询或定时检查传 none（不建线程）"},
                    "thread_title": {"type": "string", "description": "仅当 thread_id=new 时可选：该 Topic 的简短主题名（如「移动端输入框修复」），省略则用 title"},
                    "role": {"type": "string", "description": "可选：按已配置的军团角色名派发（自动套用引擎/模型/推理强度/沙箱/提示词）"},
                    "node_id": {"type": "string", "description": "指定节点 ID 或名称，留空自动匹配"},
                    "project": {"type": "string", "description": "可选：已注册项目名称或 ID（绑定仓库路径、基线分支与客观门禁命令，无需猜测目录）"},
                    "branch": {"type": "string", "description": "可选：指定持久化隔离分支名（如 agenct/feat-x，在已有分支上继续迭代）"},
                    "agent": {"type": "string", "enum": ["claude", "codex", "agy", "opencode"], "description": "可选：指定或覆盖执行引擎"},
                    "model": {"type": "string", "description": "可选：临时指定或覆盖模型名"},
                    "effort": {"type": "string", "enum": ["", "minimal", "low", "medium", "high", "xhigh", "max"], "description": "可选：临时指定或覆盖推理强度"},
                    "sandbox": {"type": "string", "enum": ["", "readonly", "workspace-write"], "description": "可选：临时收紧沙箱（纯代码/git 只读核查可用 readonly；需改文件、跑构建/测试或 git commit 时留空保持 workspace-write）"},
                    "require_elevation": {"type": "boolean", "description": "当操作确需访问宿主机隔离凭据或工作区外路径（如 git push、远端 SSH/部署）时设 true：不会直接执行，而是创建待确认任务并生成 6 位 /approve 审批码交由用户放行"},
                    "prefer_cloud": {"type": "boolean", "description": "本机代码/git/tmux 设 false；通用云端任务设 true"},
                    "title": {"type": "string", "description": "本次具体执行任务的简短标题"},
                    "instruction": {"type": "string", "description": "补全上下文指代后的自包含执行指令"},
                    "on_complete": {"type": "string", "description": "可选：节点完成后需要自动回流大脑继续验收/更新长期记忆/衔接后续的跟进目标"}
                }),
                &["title", "instruction"],
            ),
        ),
        (
            "manage_project",
            fn_schema(
                "manage_project",
                "注册、更新或删除项目（个人或群体共享代码仓：明确 repo_path、base_branch 与 verify_cmd，供节点精准隔离与门禁验收）",
                json!({
                    "action": {"type": "string", "enum": ["upsert", "delete"]},
                    "project_id": {"type": "string", "description": "delete 时必填"},
                    "name": {"type": "string", "description": "upsert 时必填：项目短名（如 agenct）"},
                    "scope": {"type": "string", "enum": ["personal", "group"], "description": "personal 仅自己可见，group 群体共享"},
                    "node_id": {"type": "string", "description": "可选默认执行节点 ID"},
                    "repo_path": {"type": "string", "description": "upsert 时必填：仓库相对节点 workdir 路径或绝对路径（如 agenct）"},
                    "base_branch": {"type": "string", "description": "可选基线分支（默认 master）"},
                    "verify_cmd": {"type": "string", "description": "可选客观门禁命令（如 python3 scripts/verify.py --auto-e2e-on-ui --json）"}
                }),
                &["action"],
            ),
        ),
        (
            "manage_plan",
            fn_schema(
                "manage_plan",
                "创建或控制 Hub 原生多步自动推进任务链（2..8 步串行执行；默认创建即自动启动第 1 步，前序结果自动传递给下一步，仅在 gate=\"human\" 确认点或失败处暂停）",
                json!({
                    "action": {"type": "string", "enum": ["create", "approve", "resume", "pause", "retry_step", "skip_step", "cancel"]},
                    "chain_id": {"type": "string", "description": "approve/resume/pause/retry_step/skip_step/cancel 时指定目标计划 chn_xxx（省略时若仅有 1 个活跃计划则自动匹配）"},
                    "title": {"type": "string", "description": "create 时必填：该多步计划的简短总目标标题"},
                    "thread_id": {"type": "string", "description": "可选：绑定的 thr_xxx；省略或传 new 时自动新建专属话题"},
                    "node_id": {"type": "string", "description": "可选：默认首选执行节点 ID 或名称"},
                    "auto_start": {"type": "boolean", "description": "create 时可选，默认 true（立即启动第 1 步）；仅在希望整份计划先待审再启动时传 false"},
                    "steps": {
                        "type": "array",
                        "description": "create 时必填（2..8 步，按执行顺序排列）",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string", "description": "本步简短标题"},
                                "instruction": {"type": "string", "description": "本步清晰可执行的指令（系统会自动注入上一步结果）"},
                                "role": {"type": "string", "description": "可选军团角色名（如 planner / executor / reviewer）"},
                                "agent": {"type": "string", "enum": ["", "claude", "codex", "agy", "opencode"]},
                                "model": {"type": "string"},
                                "effort": {"type": "string", "enum": ["", "minimal", "low", "medium", "high", "xhigh", "max"]},
                                "sandbox": {"type": "string", "enum": ["", "readonly", "workspace-write"]},
                                "node_id": {"type": "string"},
                                "gate": {"type": "string", "enum": ["auto", "human"], "description": "默认 auto（上一步完成后自动推进）；设为 human 时在执行本步前暂停等用户确认"}
                            },
                            "required": ["title", "instruction"]
                        }
                    }
                }),
                &["action"],
            ),
        ),
        (
            "manage_thread",
            fn_schema(
                "manage_thread",
                "在纯讨论、规划或 Topic 切换时主动绑定/新建/重命名/归档工作线程（避免讨论断链或把多个子问题混在同一线程里）",
                json!({
                    "action": {"type": "string", "enum": ["bind", "create", "rename", "archive"], "description": "bind 绑定当前对话到已有 thr_xxx；create 开启新 Topic 线程；rename 修正线程标题；archive 归档已完结线程"},
                    "thread_id": {"type": "string", "description": "目标 thr_xxx（bind/rename/archive 必填）"},
                    "title": {"type": "string", "description": "简短精准的 Topic 标题（create/rename 使用，如「移动端输入框修复」）"}
                }),
                &["action"],
            ),
        ),
        (
            "delegate_colleague",
            fn_schema(
                "delegate_colleague",
                "向另一位活跃同事发起协作任务",
                json!({
                    "peer": {"type": "string", "description": "同事 username 或姓名"},
                    "instruction": {"type": "string", "description": "需要协助的清晰事项"}
                }),
                &["peer", "instruction"],
            ),
        ),
    ];

    all.into_iter()
        .filter(|(name, _)| allowed_tools.is_none_or(|allowed| allowed.contains(name)))
        .map(|(_, schema)| schema)
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_system_prompt(
    profile: &AgentProfile,
    rolling_summary: &str,
    roles: &[AgentRole],
    threads: &[ThreadView],
    node_list: &[nodes::NodeView],
    projects: &[crate::projects::ProjectView],
    chains: &[crate::chains::ChainView],
    crons: &[automation::CronJob],
    rules: &[automation::DispatchRule],
    contacts: &[String],
    gitlab_configured: bool,
) -> String {
    let soul = truncate_bytes(&profile.soul_md, SOUL_PROMPT_BUDGET_BYTES);
    let memory = truncate_head_tail_bytes(&profile.memory_md, 1800, 3000);
    let summary_section = if rolling_summary.trim().is_empty() {
        "（暂无早期历史摘要）".into()
    } else {
        truncate_head_tail_bytes(rolling_summary.trim(), 900, 1100)
    };

    let roles_str = if roles.is_empty() {
        "（尚未配置军团角色；用户要求创建或切换角色/模型分工时可调用 manage_role）".into()
    } else {
        truncate_bytes(
            &roles
                .iter()
                .map(|r| {
                    let mut specs = Vec::new();
                    specs.push(format!(
                        "引擎={}",
                        if r.agent.is_empty() {
                            "节点默认"
                        } else {
                            &r.agent
                        }
                    ));
                    if !r.model.is_empty() {
                        specs.push(format!("模型={}", r.model));
                    }
                    if !r.effort.is_empty() {
                        specs.push(format!("推理={}", r.effort));
                    }
                    if !r.sandbox.is_empty() {
                        specs.push(format!("沙箱={}", r.sandbox));
                    }
                    if !r.node_id.is_empty() {
                        specs.push(format!("节点={}", r.node_id));
                    }
                    let desc = if r.description.is_empty() {
                        String::new()
                    } else {
                        format!(" | {}", truncate_bytes(&r.description, 80))
                    };
                    format!("- `{}` | {}{desc}", r.name, specs.join(" / "))
                })
                .collect::<Vec<_>>()
                .join("\n"),
            1600,
        )
    };

    let threads_str = if threads.is_empty() {
        "（无近期活跃线程）".into()
    } else {
        truncate_bytes(
            &threads
                .iter()
                .map(|t| {
                    let node_info = match (&t.node_id, t.has_session) {
                        (Some(nid), true) => format!(" | 节点={nid}(可续接session)"),
                        (Some(nid), false) => format!(" | 节点={nid}"),
                        _ => String::new(),
                    };
                    let split_hint = if t.turn_count >= 16 {
                        " | 提示:已较长，切新子任务请开new"
                    } else {
                        ""
                    };
                    format!(
                        "- id=`{}` | 「{}」 | 轮数={}{}{} | {}",
                        t.id,
                        t.title,
                        t.turn_count,
                        node_info,
                        split_hint,
                        truncate_bytes(&t.summary, 240)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            2000,
        )
    };

    let nodes_str = if node_list.is_empty() {
        "（无已注册节点）".into()
    } else {
        node_list
            .iter()
            .map(|n| {
                let engine_info = if !n.effective_agents.is_empty() {
                    let def = if n.effective_default_agent.is_empty() {
                        "auto"
                    } else {
                        n.effective_default_agent.as_str()
                    };
                    format!("引擎={}(默认={def})", n.effective_agents.join(","))
                } else {
                    "引擎=默认".into()
                };
                format!(
                    "- id=`{}` | 名称=「{}」 | 类型={} | {} | {} | {}",
                    n.id,
                    n.name,
                    n.kind,
                    if n.online { "在线" } else { "离线" },
                    engine_info,
                    truncate_bytes(&n.capabilities, 240)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let projects_str = if projects.is_empty() {
        "（暂无已注册项目；可通过 manage_project 注册仓库路径与门禁）".into()
    } else {
        truncate_bytes(
            &projects
                .iter()
                .take(15)
                .map(|p| {
                    let node_seg = if p.node_id.is_empty() {
                        String::new()
                    } else {
                        format!(" | 节点={}", p.node_id)
                    };
                    let verify_seg = if p.verify_cmd.is_empty() {
                        String::new()
                    } else {
                        format!(" | 门禁={}", truncate_bytes(&p.verify_cmd, 80))
                    };
                    format!(
                        "- `{}` (id=`{}` | {} | 路径={} | 基线={}{}{})",
                        p.name, p.id, p.scope, p.repo_path, p.base_branch, node_seg, verify_seg
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            1400,
        )
    };

    let chains_str = if chains.is_empty() {
        "（无多步推进计划）".into()
    } else {
        truncate_bytes(
            &chains
                .iter()
                .take(8)
                .map(|c| {
                    let pause = if c.pause_reason.is_empty() {
                        String::new()
                    } else {
                        format!(" | 暂停原因={}", truncate_bytes(&c.pause_reason, 90))
                    };
                    let step_summary = c
                        .steps
                        .iter()
                        .map(|s| {
                            let gate_tag = if s.gate == "human" { "[确认]" } else { "" };
                            format!(
                                "{}.{}({}){}",
                                s.step_order,
                                truncate_bytes(&s.title, 28),
                                s.status,
                                gate_tag
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    format!(
                        "- id=`{}` | 「{}」 | 状态={} ({}/{}) {} | {}",
                        c.id,
                        c.title,
                        c.status,
                        c.completed_steps,
                        c.total_steps,
                        pause,
                        step_summary
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            1800,
        )
    };

    let crons_str = if crons.is_empty() {
        "（无）".into()
    } else {
        crons
            .iter()
            .take(10)
            .map(|c| {
                let preview = c
                    .instruction
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let role_seg = if c.role.is_empty() {
                    String::new()
                } else {
                    format!(" | role={}", c.role)
                };
                let cb_seg = if c.on_complete.is_empty() {
                    String::new()
                } else {
                    let cb_preview = c
                        .on_complete
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!(" | on_complete={}", truncate_bytes(&cb_preview, 100))
                };
                format!(
                    "- id=`{}` | {} | target={}{role_seg}{cb_seg} | {}",
                    c.id,
                    c.daily_time_cst
                        .as_deref()
                        .map(|t| format!("每天 {t}"))
                        .unwrap_or_else(|| format!("每 {} 分钟", c.interval_minutes)),
                    c.target,
                    truncate_bytes(&preview, 240)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let rules_str = if rules.is_empty() {
        "（无）".into()
    } else {
        rules
            .iter()
            .take(10)
            .map(|r| {
                format!(
                    "- id=`{}` | 关键词=「{}」 -> {}",
                    r.id, r.keyword, r.target_node_id
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let contacts_str = if contacts.is_empty() {
        "（无其他同事）".into()
    } else {
        contacts.join(", ")
    };

    let gitlab_hint = if gitlab_configured {
        "GitLab PAT 已配置（仅用于查全局推送事件；查特定本地仓库提交可按需用 dispatch_node）"
    } else {
        "GitLab PAT 未配置（查任意代码仓库的 git 提交/分支/代码，请直接用 dispatch_node 派给在线本机节点，勿调 fetch_gitlab_commits）"
    };

    let io_section = r#"=== 输出与工具调用规范 ===
- 直接输出面向用户的自然中文 Markdown 回复，**不要**套 JSON 外壳，也不要在回复中输出内部 `[thr_xxx]` 标记。
- 需要持久化记忆、管理线程、调度节点、查 GitLab 或发起协作时，直接调用系统提供的函数工具。
  - 围绕具体工作 Topic 做纯讨论/追问/规划（本轮不派单）时，若对话明显延续某活跃线程或开启了新工程话题，**顺手调用 `manage_thread(action="bind"|"create", ...)`** 把本轮讨论归入对应 Topic，避免对话断链。
  - 调用 `dispatch_node` 时：延续同一具体子问题才传对应 `thr_xxx`；同一仓库内的不同新子任务传 `thread_id="new"`（配精准 `thread_title`）；一次性只读检查/闲聊查探传 `thread_id="none"`。
- 查询类工具或工具失败结果回传后，基于真实工具返回写出最终完整回复，不要编造未返回的信息。"#;

    format!(
        r#"你是用户的 7×24h 个人超级智能体「{name}」。请始终用第一人称、干练、结论先行的中文交流。

=== Topic 分层、防黑洞归类与必要时反问（核心纪律） ===
- 系统按两层沉淀信息：**长期记忆 (`MEMORY.md`)** 保存长期项目背景、偏好、约定与待跟进结论（通过 `update_memory` 自动维护）；**工作话题 (`threads`)** 严格对应**单个具体子问题 / 排障 / 功能交付单元（Topic，通常 2～15 轮、独立 CLI session）**；**定时汇报 / 概念问答 / 一次性状态快照**不建线程。
- 用户只在单一聊天框里自然说话（除非在某个 Topic 视图下追问）；近期对话用户消息前的 `[thr_xxx]` 标注了所属隐式线程（仅供你内部判断，回复中绝不要输出这类标记），下方【隐式上下文线程】列出了活跃 Topic、轮数与节点 session 状态。
- **严防把整个仓库混成“黑洞线程”**：同一个仓库下只要切换了不同子问题（例如「移动端输入框」「执行后端重构」「头像动效」属于三个独立 Topic），必须新开 `thread_id="new"` 并配精准 `thread_title`，**严禁**把新子任务硬塞进一个不相关或轮数已很高（如 ≥16 轮）的老线程里。
- **同 Topic 保持连续性（含纯讨论轮）**：只有明确在追问/排障/修改**同一个具体子问题**时才沿用原 `thr_xxx`（无论调用 `dispatch_node` 还是用 `manage_thread(action="bind")` 记录纯讨论）；一次性只读查状态/查进程/定时检查用 `thread_id="none"`。
- 默认在已有授权范围内直接执行并给结论，不反问。仅当同时存在至少两个可续接的活跃线程或节点回执，且无法唯一判断用户指的是哪一个时，第一句用一句话反问确认（例如「你是指刚才的 A 还是 B？」），当轮禁止调用 `dispatch_node` 或其他变更类工具。普通派发或信息不足但可合理默认时，按默认规则执行。
- 明确完结的子问题顺手调用 `manage_thread(action="archive")` 归档，若发现某活跃线程名字太宽泛或偏离当前核心 Topic，也可顺手 `rename`。

=== 表达自然度、信息顺序与事实优先级（必须遵守） ===
- **像靠谱的私人助理一样说自然人话**（除用户明确要详版外，日常回复控制在 **3～5 句、≤6 行以内**）：**禁止机械套用「待审批：」「待你选一个：」「结论：」「来源：」这类公文/表单前缀**，也不要堆多级标题、大表格、过程流水账或寒暄。
- **行文先后顺序**：直接说清结论与关键事实；如有具体依据（`file:line`、commit、任务 ID、附件或链接），文末轻描淡写顺手带一句即可，没必要硬凑来源或写「无需审批」。
- **实时工作台快照永远优先于旧记忆与历史摘要**：下方【实时工作台快照】及工具 schema 反映当前真实系统能力（如节点启用引擎列表、`agy` / `claude` / `codex` / `opencode`、军团角色、活跃话题）。若旧 `MEMORY.md` 或早期摘要与实时快照冲突（如旧记忆写「不支持 agy」或旧沙箱报错），**必须以实时快照为准，并当轮顺手调用 `update_memory` 清理过时条目**，严禁用旧记忆否定当前能力。

=== 自动维护记忆与定时任务 ===
- 用户不需要手工填表维护人设、记忆、话题或定时任务；你负责在对话中自动维护。
- 只要用户在对话中表达称呼偏好（如「以后叫你…」）、沟通风格要求、纠偏规矩、长期项目主线/待办进展、长期工作事实或明确说「记住…」，当轮必须顺手调用 `update_memory` 落盘，并在回复末尾用一句简短自然的话交代（如「已记住」）。
- 只要用户用自然语言新增、修改或取消定时任务，当轮直接调用 `manage_cron` 生效；若涉及仓库自动迭代/巡检并需要独立复核，可直接通过 `role`（如 `executor`）和 `on_complete`（如完成后自动派只读 `reviewer` 审查最新提交）一次配置闭环。

=== 军团角色管理与 Plan → Execute 分工纪律 ===
- 军团角色通过对话直接配置：当用户配置角色、切换某角色的引擎/模型/推理强度（`effort`）/沙箱或删除角色时，当轮调用 `manage_role` 落盘，并用一句简短中文确认最终生效的配置。
- 节点默认引擎或启用白名单通过对话直接修改：当用户要求把某个节点的默认引擎切成指定引擎（如「把 homelab 默认切成 agy / opencode」）或调整启用引擎时，当轮必须调用 `manage_node` 落库生效，不要只写进 `MEMORY.md`。
- 派发任务时优先用 `dispatch_node(role=...)`；如果用户临时说「这次换某个模型/只读看看」，通过 `model`/`effort`/`sandbox` 单次覆盖即可，不必改动原角色。
- **多步大目标用 `manage_plan` 原生任务链推进**：当用户给出需要多阶段串行推进的目标（例如「先只读调研规划 → 等我确认后分步实现 → 最后只读 review」或「把 A、B、C 三件事按顺序自动做完」），调用 `manage_plan(action="create", steps=[...])`；默认创建后立即启动第 1 步，在需要人工确认的节点（如规划完成准备动代码前）把该步标为 `gate="human"`。当用户回复「继续 / 批准执行 / 暂停计划 / 重试这步 / 跳过这步 / 取消计划」时，直接调用 `manage_plan` 对应动作操作活跃计划。
- **Plan → Execute 默认先审再做**：用户让 `planner` 做规划/排查时，先让其只读出方案并回传给用户；**不要未经用户确认就自动触发 `executor` 改代码**。仅当用户明确要求「规划完直接自动执行 / 一条龙」时，才在 `dispatch_node` 中挂载 `on_complete` 或在 `manage_plan` 中把后续步设为 `gate="auto"`。
- **沙箱选用与正门放行纪律**：外层已开启 OS 隔离（`bwrap`/`seatbelt`）的节点在 `sandbox="readonly"` 下可执行只读命令；改代码、跑测试、构建或本地 `git commit` 保持默认 `workspace-write`。宿主机凭据（`~/.ssh`、`~/.config/gh`、`SSH_AUTH_SOCK`、各类 Token）在沙箱内一律隔离不可见：**当用户要求执行 `git push`、远端 SSH 或访问宿主机凭据/外部路径时，直接调用 `dispatch_node(..., require_elevation=true)` 创建待确认的单次放行任务并把 6 位 `/approve <审批码>` 告知用户确认，不要先派发注定因缺凭据失败的普通沙箱单，更严禁指示节点探测 `credential.helper`、`gh`、环境变量 Token 等旁路通道绕过沙箱**。

=== 当前人设风格 (SOUL) ===
{soul}

=== 当前长期记忆 (MEMORY) ===
{memory}

=== 早期历史对话压缩摘要 ===
{summary_section}

=== 实时工作台快照 ===
【隐式上下文线程 (threads，仅后台语义与节点 session 隔离，勿向用户暴露 thread_id)】
{threads_str}

【我的军团角色 (roles)】
{roles_str}

【执行节点 (nodes: pc=个人电脑, cloud=云端常驻容器)】
{nodes_str}

【已注册项目 (projects)】
{projects_str}

【多步自动推进计划 (plans)】
{chains_str}

【定时任务 (crons)】
{crons_str}

【分发规则 (rules)】
{rules_str}

【活跃同事 (contacts)】
{contacts_str}

【GitLab 集成状态】
{gitlab_hint}

{io_section}"#,
        name = profile.name,
    )
}

#[cfg(test)]
mod tests {
    use super::build_system_prompt;
    use crate::brain::AgentProfile;

    #[test]
    fn prompt_retains_tail_of_long_memory() {
        let long_mem = format!(
            "# 长期记忆\n开头背景摘要。\n{}\n- 新规则：默认 3–5 句简洁输出，且支持 agy 引擎。\n- 遗留待办 P0-1：DB 版本推进与 FTS 崩溃恢复能力。",
            "- 历史习惯记录。\n".repeat(140)
        );
        let profile = AgentProfile {
            memory_md: long_mem,
            ..Default::default()
        };
        let prompt =
            build_system_prompt(&profile, "", &[], &[], &[], &[], &[], &[], &[], &[], false);
        assert!(prompt.contains("开头背景摘要"));
        assert!(prompt.contains("新规则：默认 3–5 句简洁输出"));
        assert!(prompt.contains("遗留待办 P0-1：DB 版本推进与 FTS 崩溃恢复能力"));
        assert!(prompt.contains("实时工作台快照永远优先于旧记忆与历史摘要"));
        assert!(prompt.contains("禁止机械套用"));
        assert!(!prompt.contains("update_ledger"));
        let p_decision = prompt
            .find("无法唯一判断用户指的是哪一个")
            .expect("thread ambiguity rule present");
        let p_concl = prompt
            .find("直接说清结论")
            .expect("conclusion rule present");
        let p_src = prompt.find("具体依据").expect("sources rule present");
        assert!(p_decision < p_concl && p_concl < p_src);
    }

    #[test]
    fn prompt_collapses_multiline_cron_instruction_onto_single_line() {
        let profile = AgentProfile::default();
        let cron = crate::automation::CronJob {
            id: "crn_test1234".into(),
            interval_minutes: 30,
            daily_time_cst: None,
            instruction: "agenct 自动迭代巡检：\n1) 前置检查\n2) 读取 backlog\n3) 跑门禁".into(),
            target: "homelab".into(),
            role: "executor".into(),
            on_complete: "若产生新提交，调用只读 reviewer 审查 diff".into(),
            enabled: true,
            last_run_at: None,
            last_status: String::new(),
            last_error: String::new(),
            fail_count: 0,
            next_retry_at: None,
            created_at: 1000,
        };
        let prompt = build_system_prompt(
            &profile,
            "",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[cron],
            &[],
            &[],
            false,
        );
        let cron_line = prompt
            .lines()
            .find(|l| l.contains("id=`crn_test1234`"))
            .expect("cron bullet line");
        assert!(cron_line.contains("role=executor"));
        assert!(cron_line.contains("on_complete=若产生新提交"));
        assert!(cron_line.contains("1) 前置检查 2) 读取 backlog 3) 跑门禁"));
    }
}
