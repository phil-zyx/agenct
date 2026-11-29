//! DingTalk Stream WebSocket supervisor, OpenAPI token/push client, and callback handler.
use super::{
    config::{
        dedup_seen, load_all_active_im_configs, load_im_config, resolve_or_bind_im_sender,
        ImChannel, InboundMeta, RouteDecision,
    },
    runtime::DingTalkBotConfig,
    webhook::percent_encode,
};
use crate::{
    brain::run_turn,
    config::{truncate_bytes, validate_outbound_host},
    Hub,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub(super) const DINGTALK_DEFAULT_API_BASE: &str = "https://api.dingtalk.com";

async fn fetch_dingtalk_token(
    hub: &Hub,
    user_id: &str,
    cfg: &DingTalkBotConfig,
) -> std::result::Result<String, &'static str> {
    if let Some(tok) = hub.im_runtime.get_dd_token(user_id) {
        return Ok(tok);
    }
    let api_base = resolved_dd_api_base(cfg, hub.config.allow_private_outbound);
    if !hub.config.allow_private_outbound {
        validate_outbound_host(
            "api.dingtalk.com",
            443,
            "dingtalk IP blocked",
            "dingtalk DNS failed",
            "dingtalk resolves to private IP",
        )
        .await
        .map_err(|_| "dingtalk host validation failed")?;
    }
    let url = format!("{api_base}/v1.0/oauth2/accessToken");
    let resp = hub
        .user_http
        .post(&url)
        .json(&json!({
            "appKey": cfg.client_id,
            "appSecret": cfg.client_secret,
        }))
        .send()
        .await
        .map_err(|_| "dingtalk token request failed")?;
    if !resp.status().is_success() {
        return Err("dingtalk token HTTP error");
    }
    let data: Value = resp
        .json()
        .await
        .map_err(|_| "dingtalk token invalid JSON")?;
    let token = data["accessToken"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("dingtalk missing accessToken")?
        .to_owned();
    let exp = data["expireIn"].as_i64().unwrap_or(7200);
    hub.im_runtime.cache_dd_token(user_id, token.clone(), exp);
    Ok(token)
}

async fn send_dingtalk_session_webhook(
    hub: &Hub,
    webhook_url: &str,
    title: &str,
    content: &str,
) -> std::result::Result<(), &'static str> {
    let parsed = reqwest::Url::parse(webhook_url).map_err(|_| "invalid dingtalk sessionWebhook")?;
    if !hub.config.allow_private_outbound {
        let host = parsed
            .host_str()
            .ok_or("missing sessionWebhook host")?
            .to_ascii_lowercase();
        if parsed.scheme() != "https" || (host != "oapi.dingtalk.com" && host != "api.dingtalk.com")
        {
            return Err("disallowed dingtalk sessionWebhook host");
        }
        validate_outbound_host(
            &host,
            parsed.port_or_known_default().unwrap_or(443),
            "dingtalk webhook IP blocked",
            "dingtalk webhook DNS failed",
            "dingtalk webhook resolves to private IP",
        )
        .await
        .map_err(|_| "dingtalk sessionWebhook host blocked")?;
    }
    let body_md = truncate_bytes(&format!("### {title}\n{}", content.trim()), 1800);
    let resp = hub
        .user_http
        .post(webhook_url)
        .json(&json!({
            "msgtype": "markdown",
            "markdown": {"title": title, "text": body_md},
        }))
        .send()
        .await
        .map_err(|_| "dingtalk sessionWebhook unreachable")?;
    if !resp.status().is_success() {
        return Err("dingtalk sessionWebhook returned non-2xx");
    }
    if let Ok(v) = resp.json::<Value>().await {
        if v.get("errcode")
            .and_then(Value::as_i64)
            .is_some_and(|c| c != 0)
        {
            return Err("dingtalk sessionWebhook returned errcode");
        }
    }
    Ok(())
}

async fn resolve_dingtalk_bot_for_push(
    hub: &Hub,
    user_id: &str,
    user_cfg: &DingTalkBotConfig,
) -> Option<(String, DingTalkBotConfig)> {
    if user_cfg.enabled && !user_cfg.client_id.is_empty() && !user_cfg.client_secret.is_empty() {
        return Some((user_id.to_owned(), user_cfg.clone()));
    }
    let all = load_all_active_im_configs(hub).await.ok()?;
    let mut fallback = None;
    for (uid, _, _, cfg) in all {
        if cfg.dingtalk.enabled
            && !cfg.dingtalk.client_id.is_empty()
            && !cfg.dingtalk.client_secret.is_empty()
        {
            if hub.im_runtime.is_dingtalk_connected(&uid) {
                return Some((uid, cfg.dingtalk));
            }
            if fallback.is_none() {
                fallback = Some((uid, cfg.dingtalk));
            }
        }
    }
    fallback
}

pub(super) async fn send_dingtalk_proactive(
    hub: &Hub,
    user_id: &str,
    cfg: &DingTalkBotConfig,
    title: &str,
    content: &str,
) -> std::result::Result<(), &'static str> {
    if cfg.bound_staff_id.is_empty() {
        return Err("dingtalk not bound");
    }
    if let Some((bot_owner_uid, bot_cfg)) = resolve_dingtalk_bot_for_push(hub, user_id, cfg).await {
        if let Ok(token) = fetch_dingtalk_token(hub, &bot_owner_uid, &bot_cfg).await {
            let api_base = resolved_dd_api_base(&bot_cfg, hub.config.allow_private_outbound);
            let robot_code = if !cfg.robot_code.is_empty() {
                cfg.robot_code.as_str()
            } else if !bot_cfg.robot_code.is_empty() {
                bot_cfg.robot_code.as_str()
            } else {
                bot_cfg.client_id.as_str()
            };
            let msg_param = json!({
                "title": truncate_bytes(title, 120),
                "text": truncate_bytes(content.trim(), 1800),
            })
            .to_string();
            if let Ok(resp) = hub
                .user_http
                .post(format!("{api_base}/v1.0/robot/oToMessages/batchSend"))
                .header("x-acs-dingtalk-access-token", token)
                .json(&json!({
                    "robotCode": robot_code,
                    "userIds": [cfg.bound_staff_id],
                    "msgKey": "sampleMarkdown",
                    "msgParam": msg_param,
                }))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return Ok(());
                }
            }
        }
    }
    if let Some(hook) = hub.im_runtime.get_dd_session_webhook(user_id) {
        return send_dingtalk_session_webhook(hub, &hook, title, content).await;
    }
    Err("dingtalk proactive push failed")
}

fn resolved_dd_api_base(cfg: &DingTalkBotConfig, allow_private: bool) -> String {
    if allow_private && !cfg.api_base.trim().is_empty() {
        cfg.api_base.trim().trim_end_matches('/').to_owned()
    } else {
        DINGTALK_DEFAULT_API_BASE.to_owned()
    }
}

pub(super) async fn run_dingtalk_supervisor(
    hub: Hub,
    user_id: String,
    gen_id: u64,
    cfg: DingTalkBotConfig,
) {
    let mut backoff = Duration::from_secs(2);
    loop {
        match run_dingtalk_once(&hub, &user_id, gen_id, &cfg).await {
            Ok(()) => backoff = Duration::from_secs(2),
            Err(err_msg) => {
                hub.im_runtime
                    .set_dingtalk_state(&hub, &user_id, gen_id, "error", &err_msg);
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn run_dingtalk_once(
    hub: &Hub,
    user_id: &str,
    gen_id: u64,
    cfg: &DingTalkBotConfig,
) -> std::result::Result<(), String> {
    let api_base = resolved_dd_api_base(cfg, hub.config.allow_private_outbound);
    if !hub.config.allow_private_outbound {
        validate_outbound_host(
            "api.dingtalk.com",
            443,
            "dingtalk endpoint blocked",
            "dingtalk DNS failed",
            "dingtalk resolves to private IP",
        )
        .await
        .map_err(str::to_owned)?;
    }

    let open_resp = hub
        .user_http
        .post(format!("{api_base}/v1.0/gateway/connections/open"))
        .json(&json!({
            "clientId": cfg.client_id,
            "clientSecret": cfg.client_secret,
            "subscriptions": [
                {"type": "EVENT", "topic": "*"},
                {"type": "CALLBACK", "topic": "/v1.0/im/bot/messages/get"},
            ],
            "ua": "agenct-hub/2.0",
        }))
        .send()
        .await
        .map_err(|e| format!("钉钉网关注册失败: {e}"))?;
    if !open_resp.status().is_success() {
        return Err(format!("钉钉网关返回状态 {}", open_resp.status()));
    }
    let ticket_json: Value = open_resp
        .json()
        .await
        .map_err(|_| "钉钉网关返回非 JSON".to_owned())?;
    let endpoint = ticket_json["endpoint"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "钉钉未返回 WebSocket endpoint".to_owned())?;
    let ticket = ticket_json["ticket"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "钉钉未返回连接 ticket".to_owned())?;

    let ep_url = reqwest::Url::parse(endpoint).map_err(|_| "钉钉 endpoint URL 无效".to_owned())?;
    if !hub.config.allow_private_outbound {
        let host = ep_url
            .host_str()
            .ok_or_else(|| "钉钉 endpoint 缺少域名".to_owned())?
            .to_ascii_lowercase();
        if ep_url.scheme() != "wss" || (!host.ends_with(".dingtalk.com") && host != "dingtalk.com")
        {
            return Err("钉钉返回的 WebSocket 地址不在白名单域名内".into());
        }
        validate_outbound_host(
            &host,
            ep_url.port_or_known_default().unwrap_or(443),
            "dingtalk ws IP blocked",
            "dingtalk ws DNS failed",
            "dingtalk ws resolves to private IP",
        )
        .await
        .map_err(str::to_owned)?;
    }

    let sep = if endpoint.contains('?') { '&' } else { '?' };
    let ws_url = format!("{endpoint}{sep}ticket={}", percent_encode(ticket));

    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(15), connect_async(&ws_url))
        .await
        .map_err(|_| "连接钉钉 Stream 网关超时".to_owned())?
        .map_err(|e| format!("钉钉 Stream 握手失败: {e}"))?;

    hub.im_runtime
        .set_dingtalk_state(hub, user_id, gen_id, "connected", "");

    let mut keepalive = tokio::time::interval(Duration::from_secs(25));
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    keepalive.tick().await;
    let mut recent_ids = VecDeque::with_capacity(128);
    let mut seen_ids = HashSet::with_capacity(128);

    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return Err("钉钉心跳发送失败".into());
                }
            }
            frame = tokio::time::timeout(Duration::from_secs(75), ws.next()) => {
                let Some(item) = frame.map_err(|_| "钉钉 Stream 读超时，准备重连".to_owned())? else {
                    return Err("钉钉 Stream 连接已关闭".into());
                };
                let raw = match item.map_err(|e| format!("钉钉收帧异常: {e}"))? {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    Message::Ping(p) => {
                        let _ = ws.send(Message::Pong(p)).await;
                        continue;
                    }
                    Message::Close(_) => return Err("钉钉 Stream 连接关闭".into()),
                    _ => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let frame_type = v["type"].as_str().unwrap_or("");
                let topic = v["headers"]["topic"].as_str().unwrap_or("");
                let message_id = v["headers"]["messageId"].as_str().unwrap_or("").to_owned();

                if frame_type == "SYSTEM" && topic == "ping" {
                    let data_echo = match &v["data"] {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let pong = json!({
                        "code": 200,
                        "message": "OK",
                        "headers": {
                            "messageId": message_id,
                            "contentType": "application/json",
                        },
                        "data": data_echo,
                    });
                    if ws.send(Message::Text(pong.to_string().into())).await.is_err() {
                        return Err("钉钉 ping 回执失败".into());
                    }
                    continue;
                }
                if frame_type == "SYSTEM" && topic == "disconnect" {
                    return Ok(());
                }
                if frame_type == "CALLBACK" && topic == "/v1.0/im/bot/messages/get" {
                    // Always ACK immediately so DingTalk does not retry long-running LLM turns.
                    let ack = json!({
                        "code": 200,
                        "message": "OK",
                        "headers": {
                            "messageId": message_id,
                            "contentType": "application/json",
                        },
                        "data": "{\"status\":\"SUCCESS\",\"message\":\"OK\"}",
                    });
                    if ws.send(Message::Text(ack.to_string().into())).await.is_err() {
                        return Err("钉钉消息 ACK 失败".into());
                    }

                    let data: Value = match &v["data"] {
                        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                        other => other.clone(),
                    };
                    let dedup_id = data["msgId"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&message_id)
                        .to_owned();
                    if !dedup_seen(&mut recent_ids, &mut seen_ids, &dedup_id) {
                        continue;
                    }
                    let sender_id = data["senderStaffId"]
                        .as_str()
                        .or_else(|| data["senderId"].as_str())
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    if sender_id.is_empty() {
                        continue;
                    }
                    let raw_text = data["text"]["content"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    let is_group = data["conversationType"].as_str() == Some("2");
                    let robot_code = data["robotCode"].as_str().unwrap_or("").trim().to_owned();
                    let session_webhook =
                        data["sessionWebhook"].as_str().unwrap_or("").trim().to_owned();
                    let exp_sec = data["sessionWebhookExpiredTime"]
                        .as_i64()
                        .map(|ms| if ms > 10_000_000_000 { ms / 1000 } else { ms })
                        .unwrap_or(0);

                    let hub_c = hub.clone();
                    tokio::spawn(async move {
                        handle_dingtalk_callback(
                            hub_c,
                            dedup_id,
                            sender_id,
                            robot_code,
                            is_group,
                            session_webhook,
                            exp_sec,
                            raw_text,
                        )
                        .await;
                    });
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_dingtalk_callback(
    hub: Hub,
    dedup_id: String,
    sender_id: String,
    robot_code: String,
    is_group: bool,
    session_webhook: String,
    exp_sec: i64,
    raw_text: String,
) {
    let (target_uid, prompt_text) = match resolve_or_bind_im_sender(
        &hub,
        InboundMeta {
            channel: ImChannel::DingTalk,
            sender_id: &sender_id,
            is_group,
            robot_code: &robot_code,
        },
        &raw_text,
    )
    .await
    {
        RouteDecision::DirectReply(msg) => {
            if !session_webhook.is_empty() {
                let _ = send_dingtalk_session_webhook(&hub, &session_webhook, "Agenct 提示", &msg)
                    .await;
            }
            return;
        }
        RouteDecision::Ignore => return,
        RouteDecision::Routed { user_id, text } => (user_id, text),
    };

    if !session_webhook.is_empty() {
        hub.im_runtime
            .cache_dd_session_webhook(&target_uid, session_webhook.clone(), exp_sec);
    }

    let req_id = format!("dd:{dedup_id}");
    let reply = match run_turn(&hub, &target_uid, &prompt_text, Some(&req_id), None).await {
        Ok(val) => val["reply"].as_str().unwrap_or("好的，已处理。").to_owned(),
        Err(err) => format!("处理失败：{}", err.1),
    };

    let sent_via_hook = !session_webhook.is_empty()
        && send_dingtalk_session_webhook(&hub, &session_webhook, "Agenct 回复", &reply)
            .await
            .is_ok();
    if !sent_via_hook {
        let user_dd_cfg = load_im_config(&hub, &target_uid)
            .await
            .map(|c| c.dingtalk)
            .unwrap_or_else(|_| DingTalkBotConfig {
                bound_staff_id: sender_id,
                robot_code,
                ..Default::default()
            });
        let _ =
            send_dingtalk_proactive(&hub, &target_uid, &user_dd_cfg, "Agenct 回复", &reply).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{resolved_dd_api_base, DINGTALK_DEFAULT_API_BASE};
    use crate::integrations::im::DingTalkBotConfig;

    #[test]
    fn resolved_dd_api_base_respects_allow_private_guard() {
        let cfg = DingTalkBotConfig {
            api_base: "http://127.0.0.1:8080/".into(),
            ..Default::default()
        };
        assert_eq!(resolved_dd_api_base(&cfg, false), DINGTALK_DEFAULT_API_BASE);
        assert_eq!(resolved_dd_api_base(&cfg, true), "http://127.0.0.1:8080");
    }
}
