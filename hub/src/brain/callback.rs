//! Asynchronous node task completion callback and verbose output auto-digestion.
use super::{
    agent_loop::agent_loop,
    turn::{build_snapshot_sync, AgentMode},
};
use crate::{
    config::{now_unix, truncate_bytes, truncate_head_tail_bytes},
    db::record_audit,
    receipt::{format_receipt_for_brain, TaskReceipt},
    Hub,
};
use rusqlite::params;
use serde_json::json;

pub const MAX_CALLBACK_DEPTH: i64 = 3;

fn append_missing_attachments(reply: &str, source: &str) -> String {
    let missing: Vec<String> = crate::attachments::extract_attachment_ids(source)
        .into_iter()
        .filter(|id| !reply.contains(id.as_str()))
        .collect();
    if missing.is_empty() {
        return reply.to_owned();
    }
    let mut out = reply.to_owned();
    for id in missing {
        let needle = format!("/api/attachments/{id})");
        let snippet = source
            .lines()
            .map(str::trim)
            .find(|line| line.contains(&needle))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("[附件](/api/attachments/{id})"));
        if !out.trim().is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&snippet);
    }
    out
}

/// Returns `true` when raw node output is long or structured enough to benefit from
/// automatic Brain distillation rather than dumping raw prose directly into chat.
pub fn should_auto_digest(content: &str) -> bool {
    let mut non_empty_lines = 0usize;
    let mut char_count = 0usize;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Evidence attachment links are preserved separately in the distilled message.
        if (trimmed.starts_with("![") || trimmed.starts_with('['))
            && trimmed.contains("/api/attachments/att_")
        {
            continue;
        }
        non_empty_lines += 1;
        char_count += trimmed.chars().count();
        if non_empty_lines > 4
            || char_count > 260
            || trimmed.starts_with("```")
            || trimmed.starts_with("##")
        {
            return true;
        }
    }
    false
}

/// Invokes the brain asynchronously when a node completes a task:
/// either running an explicit `on_complete` follow-up workflow or automatically
/// distilling verbose node output into a concise chat reply.
#[allow(clippy::too_many_arguments)]
pub async fn run_task_callback(
    hub: Hub,
    user_id: String,
    task_id: String,
    task_title: String,
    node_name: String,
    task_status: String,
    result_content: String,
    on_complete: String,
    task_thread_id: Option<String>,
    callback_depth: i64,
    approval_footer: Option<String>,
    receipt: Option<TaskReceipt>,
) {
    let next_depth = callback_depth + 1;
    if next_depth > MAX_CALLBACK_DEPTH {
        return;
    }

    let gate = hub.user_gate(&user_id);
    let _guard = gate.lock_owned().await;

    let has_followup = !on_complete.trim().is_empty();
    let allow_followup_dispatch = has_followup && next_depth < MAX_CALLBACK_DEPTH;
    let allowed_tools: &[&str] = if !has_followup {
        &[]
    } else if allow_followup_dispatch {
        &["update_memory", "manage_thread", "dispatch_node"]
    } else {
        &["update_memory", "manage_thread"]
    };

    // Preserve BOTH head (agent summary) and tail (host verify/worktree/error markers) so
    // trailing failure diagnostics are NEVER truncated away.
    let truncated_result = truncate_head_tail_bytes(result_content.trim(), 2400, 3200);
    let receipt_block = receipt
        .as_ref()
        .map(|r| format!("{}\n\n", format_receipt_for_brain(r)))
        .unwrap_or_default();
    let (instruction, prompt_suffix, audit_action, msg_header, im_title) = if has_followup {
        let instr = format!(
            "{}\n任务「{}」（id=`{}`，执行节点：{}，状态：{}）已返回结果。\n\
             既定后续验收/跟进要求：{}\n\n\
             {}【节点执行结果】\n{}\n\n\
             请用自然简洁的中文总结给用户（3～5 句、≤6 行以内）：一切事实必须严格以【系统结构化回执】和尾部节点标记为准，严禁编造或猜测失败原因；直接说清结果与关键事实，最后如有具体文件/commit/分支/任务ID/附件或链接顺手带一句（没有就别凑）；禁止套用「待审批：」「结论：」「来源：」这种机械前缀；节点原始报告已保存在右侧抽屉「查看结果」，切勿重复粘贴；如需要可调用允许的工具更新长期记忆、归档线程{}。",
            crate::llm::TASK_CALLBACK_MARKER,
            task_title,
            task_id,
            node_name,
            task_status,
            on_complete.trim(),
            receipt_block,
            truncated_result,
            if allow_followup_dispatch {
                "或继续派发下一步节点任务"
            } else {
                "（已达自动回调深度上限，不可再派发后续节点任务）"
            }
        );
        let suffix = "\n\n=== 当前运行模式：异步任务回流自动验收 ===\n\
            - 这是节点完成任务后的唯一面向用户的汇总回执，用户可能不在屏幕前；**像靠谱的人类助理一样自然汇报（3～5 句、≤6 行以内）**。\n\
            - **事实红线**：所有成败、故障分类、分支是否保留/合入、门禁结果一律以【系统结构化回执】和节点真实回执为准，严禁忽略尾部错误或凭空猜测原因。\n\
            - 默认在已有授权范围内直接执行并给结论，不反问。仅当同时存在至少两个可续接的活跃线程或节点回执，且无法唯一判断用户指的是哪一个时，第一句用一句话反问确认（例如「你是指刚才的 A 还是 B？」），当轮禁止调用 `dispatch_node` 或其他变更类工具。普通派发或信息不足但可合理默认时，按默认规则执行。\n\
            - 直接说清核心结果与关键事实；如有具体依据（`file:line`、commit、分支、任务 ID、附件或链接）文末顺手带一句，无则省略。\n\
            - **禁止套用「待审批：」「结论：」「来源：」这类表单前缀**，严禁堆砌多级标题或大表格，严禁复述节点原始全文，不要寒暄。";
        (
            instr,
            suffix,
            "task_callback",
            format!("**[自动跟进 · {task_title}]**"),
            format!("任务自动跟进：{task_title}"),
        )
    } else {
        let instr = format!(
            "{}\n任务「{}」（id=`{}`，执行节点：{}，状态：{}）已完成。\n\n\
             {}【节点执行结果】\n{}\n\n\
             请将上述节点执行结果提炼成给用户看的简短聊天回复（**3～5 句、≤6 行以内，尽量 ≤200 字**）：\n\
             1. 若存在【系统结构化回执】，成败状态、故障分类、分支保留/合入情况与失败门禁必须 100% 如实转达，严禁违背回执或凭空编造原因。\n\
             2. 若需要用户拍板/审批/二选一，第一句直接点明决策项；否则直接给核心结论与 1～3 个关键事实。\n\
             3. 文末如有具体 `file:line`、commit、分支、URL 或附件顺手带一句，没有就别凑。\n\
             4. 节点完整原始报告已存入右侧抽屉「查看结果」，切勿照搬排障过程、逐文件清单、命令输出、大表格、多级标题，也不要套用「待审批：」「结论：」「来源：」等表单标签。",
            crate::llm::TASK_DIGEST_MARKER,
            task_title,
            task_id,
            node_name,
            task_status,
            receipt_block,
            truncated_result,
        );
        let suffix = "\n\n=== 当前运行模式：节点结果精简提炼 ===\n\
            - 你的唯一任务是把执行节点返回的原始技术报告提炼为自然、干练的中文对话汇报（**3～5 句、≤6 行、尽量 ≤200 字**）。\n\
            - 禁止调用任何工具，也不要输出 JSON 或多级 `#` 标题 / Markdown 大表格 / 大段代码块 / 「结论：」「来源：」前缀。\n\
            - 保留结论、必要决策点与最关键依据；冗长细节已在抽屉「查看结果」留存，无需复述。";
        (
            instr,
            suffix,
            "task_digest",
            format!("**[节点 {node_name} · {task_title}]**"),
            format!("任务完成：{task_title}"),
        )
    };

    let uid_snap = user_id.clone();
    let instr_snap = instruction.clone();
    let secrets = hub.secrets.clone();
    let Ok(snap) = hub
        .db
        .read(move |conn| build_snapshot_sync(conn, &secrets, &uid_snap, &instr_snap, false, None))
        .await
    else {
        return;
    };

    let mode = AgentMode {
        prompt_suffix,
        interactive: false,
        allowed_tools: Some(allowed_tools),
        callback_depth: next_depth,
        initial_thread_id: task_thread_id.clone(),
        from_im: false,
    };

    match agent_loop(&hub, &user_id, &instruction, &snap, &mode).await {
        Ok(out) => {
            let mut merged_reply = append_missing_attachments(out.reply.trim(), &result_content);
            if let Some(ref footer) = approval_footer {
                if !merged_reply.is_empty() {
                    merged_reply.push_str("\n\n");
                }
                merged_reply.push_str(footer);
            }
            let reply = truncate_bytes(&merged_reply, 16_000);
            let msg = format!("{msg_header}\n\n{reply}");
            let thread_db = out.thread_id.or(task_thread_id);
            let uid_db = user_id.clone();
            let title_db = task_title.clone();
            let audit_detail = truncate_bytes(&reply, 240);
            let _ = hub
                .db
                .write(move |conn| {
                    let tx = conn.transaction()?;
                    tx.execute(
                        "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                         VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                        params![uid_db, thread_db, truncate_bytes(&msg, 16_000), now_unix()],
                    )?;
                    record_audit(&tx, &uid_db, audit_action, "ok", &title_db, &audit_detail)?;
                    tx.commit()?;
                    Ok(())
                })
                .await;
            hub.events.emit(&user_id, "stage", json!({"stage": ""}));
            hub.events.emit(
                &user_id,
                "message",
                json!({"task_id": task_id, "callback": true}),
            );
            let im_notify_title = if task_status == "failed" {
                format!("任务受阻：{task_title}")
            } else {
                im_title
            };
            crate::integrations::im::maybe_notify(
                &hub,
                &user_id,
                "delivery",
                &im_notify_title,
                &reply,
            )
            .await;
        }
        Err(err) => {
            let uid_db = user_id.clone();
            let title_db = task_title.clone();
            let detail = err.1.to_owned();
            let mut raw_body = truncate_bytes(result_content.trim(), 15_000);
            if let Some(ref footer) = approval_footer {
                if !raw_body.is_empty() {
                    raw_body.push_str("\n\n");
                }
                raw_body.push_str(footer);
            }
            let fallback_body = format!("**[节点 {node_name} · {task_title}]**\n\n{raw_body}");
            let thread_db = task_thread_id.clone();
            let _ = hub
                .db
                .write(move |conn| {
                    let tx = conn.transaction()?;
                    tx.execute(
                        "INSERT INTO messages(user_id, thread_id, role, content, status, created_at)
                         VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4)",
                        params![
                            uid_db,
                            thread_db,
                            truncate_bytes(&fallback_body, 16_000),
                            now_unix()
                        ],
                    )?;
                    record_audit(&tx, &uid_db, audit_action, "failed", &title_db, &detail)?;
                    tx.commit()?;
                    Ok(())
                })
                .await;
            hub.events.emit(&user_id, "stage", json!({"stage": ""}));
            hub.events.emit(
                &user_id,
                "message",
                json!({"task_id": task_id, "callback_failed": true}),
            );
            let im_notify_title = if task_status == "failed" {
                format!("任务受阻：{task_title}")
            } else {
                format!("任务完成：{task_title}")
            };
            let im_body = match approval_footer {
                Some(ref footer) => format!("{result_content}\n\n{footer}"),
                None => result_content,
            };
            crate::integrations::im::maybe_notify(
                &hub,
                &user_id,
                "delivery",
                &im_notify_title,
                &im_body,
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{append_missing_attachments, should_auto_digest};

    #[test]
    fn should_auto_digest_only_triggers_on_verbose_or_structured_output() {
        assert!(!should_auto_digest("已重启服务，健康检查通过。"));
        assert!(!should_auto_digest(
            "第一行结论\n第二行关键事实\n\n![ev](/api/attachments/att_0123456789abcdef0123456789abcdef)"
        ));
        assert!(should_auto_digest("1\n2\n3\n4\n5"));
        assert!(should_auto_digest(&"a".repeat(261)));
        assert!(should_auto_digest("总结如下：\n```sh\necho hi\n```"));
        assert!(should_auto_digest("## 详细排查报告\n一切正常"));
    }

    #[test]
    fn append_missing_attachments_preserves_unreferenced_evidence_once() {
        let id = "att_0123456789abcdef0123456789abcdef";
        let src = format!("结果如下\n![截图](/api/attachments/{id})");
        let appended = append_missing_attachments("已完成检查。", &src);
        assert_eq!(
            appended,
            format!("已完成检查。\n\n![截图](/api/attachments/{id})")
        );
        let already = format!("见图 ![截图](/api/attachments/{id})");
        assert_eq!(append_missing_attachments(&already, &src), already);
    }
}
