//! Streaming OpenAI native tool-calling loop, image preparation, and atomic turn persistence.
use super::{
    parser::{
        self, default_reply_for_tools, native_calls_to_tool_calls, recover_inline_tool_calls,
        strip_thread_tags,
    },
    prompt::{build_system_prompt, tool_definitions, VISION_CAPTION_PROMPT},
    tools::{execute_tool, ToolOutcome, TOOL_OBSERVATION_MAX_BYTES},
    turn::{AgentMode, AgentOutput, TurnContext, TurnSnapshot, MAX_AGENT_STEPS},
};
use crate::{
    config::{now_unix, truncate_bytes},
    llm::ChatMessage,
    Error, Hub, Result,
};
use axum::http::StatusCode;
use rusqlite::params;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

struct DeltaBatcher<'a> {
    hub: &'a Hub,
    user_id: &'a str,
    enabled: bool,
    buf: String,
    last_flush: Instant,
}

impl<'a> DeltaBatcher<'a> {
    fn new(hub: &'a Hub, user_id: &'a str, enabled: bool) -> Self {
        Self {
            hub,
            user_id,
            enabled,
            buf: String::new(),
            last_flush: Instant::now(),
        }
    }

    fn push(&mut self, piece: &str) {
        if !self.enabled || piece.is_empty() {
            return;
        }
        self.buf.push_str(piece);
        if self.buf.len() >= 24 || self.last_flush.elapsed() >= Duration::from_millis(40) {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.enabled || self.buf.is_empty() {
            self.buf.clear();
            return;
        }
        let chunk = std::mem::take(&mut self.buf);
        self.hub
            .events
            .emit(self.user_id, "delta", json!({"text": chunk}));
        self.last_flush = Instant::now();
    }
}

fn build_openai_messages(
    system_prompt: &str,
    history: &[ChatMessage],
    user_message: &str,
    images: &[crate::llm::ImageInput],
) -> Vec<Value> {
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(json!({"role": "system", "content": system_prompt}));
    for m in history {
        let role = if m.role == "user" {
            "user"
        } else {
            "assistant"
        };
        messages.push(json!({"role": role, "content": m.content}));
    }
    if images.is_empty() {
        messages.push(json!({"role": "user", "content": user_message}));
    } else {
        let mut parts = vec![json!({"type": "text", "text": user_message})];
        for img in images {
            parts.push(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{};base64,{}", img.mime_type, img.data_base64)}
            }));
        }
        messages.push(json!({"role": "user", "content": parts}));
    }
    messages
}

/// Primary agent loop using OpenAI native tool calling + SSE streaming.
pub(super) async fn agent_loop(
    hub: &Hub,
    user_id: &str,
    message: &str,
    snap: &TurnSnapshot,
    mode: &AgentMode<'_>,
) -> Result<AgentOutput> {
    let mut system_prompt = build_system_prompt(
        &snap.profile,
        &snap.rolling_summary,
        &snap.roles,
        &snap.threads,
        &snap.nodes,
        &snap.projects,
        &snap.goals,
        &snap.crons,
        &snap.rules,
        &snap.contacts,
        snap.gitlab_configured,
    );
    system_prompt.push_str(mode.prompt_suffix);

    let mut ctx = TurnContext {
        hub,
        user_id,
        message,
        node_list: &snap.nodes,
        matched_rule_target: snap.matched_rule.as_ref().map(|r| r.target_node_id.clone()),
        active_thread_id: mode.initial_thread_id.clone(),
        dispatched_tasks: Vec::new(),
        created_goals: Vec::new(),
        approval_prompts: Vec::new(),
        done_keys: HashSet::new(),
        interactive: mode.interactive,
        allowed_tools: mode.allowed_tools,
        callback_depth: mode.callback_depth,
        from_im: mode.from_im,
    };

    let models = crate::models::resolve(hub, user_id).await?;
    let prepared = prepare_images(&ctx, &models, message).await;
    let prompt_msg = if prepared.context.is_empty() {
        message.to_owned()
    } else {
        format!("{message}\n\n{}", prepared.context)
    };

    let tools_schema = tool_definitions(mode.allowed_tools);
    let mut messages =
        build_openai_messages(&system_prompt, &snap.history, &prompt_msg, &prepared.inline);

    let mut final_reply = String::new();
    let mut unresolved: Vec<ToolOutcome> = Vec::new();
    let mut called_any_tool = false;
    let mut last_tools: Vec<parser::ToolCall> = Vec::new();

    for step in 0..MAX_AGENT_STEPS {
        if step > 0 && mode.interactive {
            hub.events.emit(user_id, "delta", json!({"reset": true}));
        }
        let mut batcher = DeltaBatcher::new(hub, user_id, mode.interactive);
        let resp = match models
            .brain
            .complete_turn_stream(&messages, &tools_schema, mode.interactive, |piece| {
                batcher.push(piece);
            })
            .await
        {
            Ok(r) => {
                batcher.flush();
                r
            }
            Err(e) if step == 0 => return Err(e),
            Err(e) => {
                eprintln!(
                    "[brain] followup step={step} failed user={user_id}: {}",
                    e.1
                );
                batcher.flush();
                break;
            }
        };

        let mut parsed_calls = native_calls_to_tool_calls(&resp.tool_calls);
        let used_native = !parsed_calls.is_empty();
        if used_native {
            final_reply = resp.content.clone();
        } else if resp.content.contains("<tool_call>") || resp.content.contains("<function_call>") {
            let (recovered_reply, recovered_tools) = recover_inline_tool_calls(&resp.content);
            final_reply = recovered_reply;
            parsed_calls = recovered_tools;
        } else {
            final_reply = resp.content.clone();
        }

        if parsed_calls.is_empty() {
            unresolved.clear();
            break;
        }
        called_any_tool = true;
        let mut outcomes = Vec::with_capacity(parsed_calls.len());
        for call in &parsed_calls {
            outcomes.push(execute_tool(&mut ctx, call).await);
        }

        let needs_followup = outcomes.iter().any(|o| o.needs_followup);
        let empty_reply = final_reply.trim().is_empty();
        last_tools = parsed_calls;

        if !needs_followup && (!empty_reply || !mode.interactive) {
            unresolved.clear();
            break;
        }
        let last_step = step + 1 == MAX_AGENT_STEPS;
        if !last_step {
            ctx.stage("正在根据工具结果整理回复…");
            if used_native && resp.tool_calls.len() == outcomes.len() {
                let tc_json: Vec<Value> = resp
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": if tc.arguments.trim().is_empty() { "{}" } else { tc.arguments.as_str() },
                            }
                        })
                    })
                    .collect();
                messages.push(json!({
                    "role": "assistant",
                    "content": if resp.content.trim().is_empty() {
                        Value::Null
                    } else {
                        Value::String(truncate_bytes(&resp.content, 4000))
                    },
                    "tool_calls": tc_json,
                }));
                for (tc, o) in resp.tool_calls.iter().zip(outcomes.iter()) {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": format!(
                            "[{}] {}：{}",
                            o.tool,
                            if o.ok { "成功" } else { "失败" },
                            truncate_bytes(o.observation.trim(), TOOL_OBSERVATION_MAX_BYTES)
                        ),
                    }));
                }
            } else {
                messages.push(json!({
                    "role": "assistant",
                    "content": truncate_bytes(resp.content.trim(), 4000),
                }));
                messages.push(json!({
                    "role": "user",
                    "content": format_tool_results(&outcomes),
                }));
            }
        }
        unresolved = outcomes;
    }

    let all_failed = !unresolved.is_empty() && unresolved.iter().all(|o| !o.ok);
    if final_reply.trim().is_empty() && called_any_tool && !all_failed {
        final_reply = default_reply_for_tools(&last_tools);
    }
    for o in unresolved.iter().filter(|o| o.needs_followup) {
        if !o.user_note.trim().is_empty() {
            if !final_reply.trim().is_empty() {
                final_reply.push_str("\n\n");
            }
            final_reply.push_str(o.user_note.trim());
        }
    }
    for (code, note) in &ctx.approval_prompts {
        let needle = format!("/APPROVE {}", code.to_ascii_uppercase());
        if !final_reply.to_ascii_uppercase().contains(&needle) {
            if !final_reply.trim().is_empty() {
                final_reply.push_str("\n\n");
            }
            final_reply.push_str(note);
        }
    }
    final_reply = strip_thread_tags(&final_reply);
    if final_reply.trim().is_empty() {
        final_reply = "好的，已处理。".into();
    }

    Ok(AgentOutput {
        reply: final_reply,
        thread_id: ctx.active_thread_id,
        tasks: ctx.dispatched_tasks,
        goals_created: ctx.created_goals,
        user_context: prepared.persist_context,
    })
}

/// Atomically completes the user message and stores the assistant reply linked via `reply_to`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_turn(
    hub: &Hub,
    user_id: &str,
    message: &str,
    user_msg_id: i64,
    request_id: Option<&str>,
    thread_id: Option<String>,
    final_reply: &str,
    user_context: &str,
) -> Result<String> {
    let uid = user_id.to_owned();
    let tid_ev = thread_id.clone();
    let context_db = truncate_bytes(user_context.trim(), 6000);
    let reply_db = truncate_bytes(final_reply.trim(), 16_000);
    let reply_ret = reply_db.clone();
    let thr_summary_snippet = truncate_bytes(
        &format!(
            "{} -> {}",
            truncate_bytes(message, 80),
            truncate_bytes(&reply_db, 120)
        ),
        220,
    );
    hub.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = now_unix();
            let claimed = tx.execute(
                "UPDATE messages SET status = 'complete', thread_id = ?3, context = ?4
                 WHERE id = ?1 AND user_id = ?2 AND status = 'pending'",
                params![user_msg_id, uid, thread_id, context_db],
            )?;
            if claimed != 1 {
                return Err(Error(
                    StatusCode::CONFLICT,
                    "chat turn was superseded",
                ));
            }
            if let Some(ref tid) = thread_id {
                tx.execute(
                    "UPDATE threads
                     SET turn_count = turn_count + 1,
                         summary = CASE WHEN summary = '' THEN ?3 ELSE summary END,
                         updated_at = ?4
                     WHERE id = ?1 AND user_id = ?2",
                    params![tid, uid, thr_summary_snippet, now],
                )?;
            }
            tx.execute(
                "INSERT INTO messages(user_id, thread_id, role, content, status, reply_to, created_at)
                 VALUES (?1, ?2, 'assistant', ?3, 'complete', ?4, ?5)",
                params![uid, thread_id, reply_db, user_msg_id, now],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;

    hub.events.emit(user_id, "delta", json!({"done": true}));
    hub.events.emit(user_id, "stage", json!({"stage": ""}));
    hub.events.emit(
        user_id,
        "message",
        json!({
            "done": true,
            "message_id": user_msg_id,
            "request_id": request_id,
            "thread_id": tid_ev,
        }),
    );
    Ok(reply_ret)
}

fn format_tool_results(outcomes: &[ToolOutcome]) -> String {
    let mut out =
        String::from("以下是你上一步调用工具的执行结果（由系统自动回传，不是用户发言）：\n");
    for o in outcomes {
        out.push_str(&format!(
            "- [{}] {}：{}\n",
            o.tool,
            if o.ok { "成功" } else { "失败" },
            truncate_bytes(o.observation.trim(), TOOL_OBSERVATION_MAX_BYTES)
        ));
    }
    out.push_str(
        "\n请基于以上结果给出面向用户的最终完整回复（会替换上一步的 reply）。\
         如确有必要可继续调用工具，但不要重复已成功的调用。",
    );
    out
}

/// How the images in a user message reach the brain.
struct PreparedImages {
    /// Images sent inline to an image-capable brain.
    inline: Vec<crate::llm::ImageInput>,
    /// Extra text appended to the prompt (captions or an honest "can't see images" note).
    context: String,
    /// Part of `context` worth persisting for follow-up turns (captions only).
    persist_context: String,
}

async fn prepare_images(
    ctx: &TurnContext<'_>,
    models: &crate::models::ResolvedModels,
    message: &str,
) -> PreparedImages {
    let mut out = PreparedImages {
        inline: Vec::new(),
        context: String::new(),
        persist_context: String::new(),
    };
    let atts = crate::attachments::collect_for_user(ctx.hub, ctx.user_id, message)
        .await
        .unwrap_or_default();
    let images: Vec<(String, crate::llm::ImageInput)> = atts
        .into_iter()
        .filter(|a| {
            a["mime_type"]
                .as_str()
                .is_some_and(|m| m.starts_with("image/"))
        })
        .filter_map(|a| {
            Some((
                a["name"].as_str()?.to_owned(),
                crate::llm::ImageInput {
                    mime_type: a["mime_type"].as_str()?.to_owned(),
                    data_base64: a["data_base64"].as_str()?.to_owned(),
                },
            ))
        })
        .collect();
    if images.is_empty() {
        return out;
    }
    if models.brain_sees_images {
        out.inline = images.into_iter().map(|(_, img)| img).collect();
        return out;
    }
    let Some(vision) = &models.vision else {
        out.context = format!(
            "（系统提示：用户附带了 {} 张图片，但当前大脑模型不能看图，也没有配置识图模型，你看不到图片内容。\
             请如实告诉用户：可在「设置 → 大脑模型」里换用支持图片的大脑模型，或配置一个识图模型；\
             也可以先把图中关键文字贴成文本。）",
            images.len()
        );
        return out;
    };
    ctx.stage("正在识别图片…");
    let mut captions = Vec::new();
    for (name, img) in &images {
        let caption = match vision
            .complete_with_images(
                VISION_CAPTION_PROMPT,
                &[],
                "请描述这张图片。",
                std::slice::from_ref(img),
                false,
            )
            .await
        {
            Ok(text) => truncate_bytes(text.trim(), 2500),
            Err(e) => format!("（识别失败：{}）", e.1),
        };
        captions.push(format!("【图片 {name} 内容（由识图模型生成）】\n{caption}"));
    }
    out.context = captions.join("\n\n");
    out.persist_context = out.context.clone();
    out
}
