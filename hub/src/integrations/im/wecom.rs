//! WeCom outbound WebSocket long-connection supervisor, callback handling, and proactive push.
use super::{
    config::{dedup_seen, resolve_or_bind_im_sender, ImChannel, InboundMeta, RouteDecision},
    runtime::WeComBotConfig,
};
use crate::{
    brain::run_turn,
    config::{now_unix, truncate_bytes, validate_outbound_host},
    Hub,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, MissedTickBehavior},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use uuid::Uuid;

pub(super) const WECOM_DEFAULT_WS_URL: &str = "wss://openws.work.weixin.qq.com";

pub(super) async fn send_wecom_proactive(
    hub: &Hub,
    user_id: &str,
    cfg: &WeComBotConfig,
    title: &str,
    content: &str,
) -> std::result::Result<(), &'static str> {
    if cfg.bound_user_id.is_empty() {
        return Err("wecom not bound");
    }
    let tx = hub
        .im_runtime
        .get_any_wecom_tx(user_id)
        .ok_or("wecom websocket disconnected")?;
    let body_md = truncate_bytes(&format!("**{title}**\n\n{}", content.trim()), 1800);
    // Always deliver personal proactive alerts (task results, delegations, /approve codes) 1v1.
    let frame = json!({
        "cmd": "aibot_send_msg",
        "headers": {
            "req_id": format!("push_{}", Uuid::new_v4().simple()),
        },
        "body": {
            "chatid": cfg.bound_user_id,
            "chat_type": 1,
            "msgtype": "markdown",
            "markdown": {"content": body_md},
        }
    });
    tx.send(frame).await.map_err(|_| "wecom channel closed")
}

fn resolved_wecom_ws_url(cfg: &WeComBotConfig, allow_private: bool) -> String {
    if allow_private && !cfg.ws_url.trim().is_empty() {
        cfg.ws_url.trim().to_owned()
    } else {
        WECOM_DEFAULT_WS_URL.to_owned()
    }
}

fn parse_wecom_msg_text(body: &Value) -> Option<String> {
    let msgtype = body["msgtype"].as_str().unwrap_or("");
    match msgtype {
        "text" => body["text"]["content"].as_str().map(str::to_owned),
        "mixed" => {
            let items = body["mixed"]["msg_item"].as_array()?;
            let mut parts = Vec::new();
            for item in items {
                if item["msgtype"].as_str() == Some("text") {
                    if let Some(t) = item["text"]["content"].as_str() {
                        let clean = t.trim();
                        if !clean.is_empty() {
                            parts.push(clean);
                        }
                    }
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => body["text"]["content"].as_str().map(str::to_owned),
    }
}

fn wecom_stream_frame(req_id: &str, stream_id: &str, content: &str, finish: bool) -> Value {
    json!({
        "cmd": "aibot_respond_msg",
        "headers": {"req_id": req_id},
        "body": {
            "msgtype": "stream",
            "stream": {
                "id": stream_id,
                "content": truncate_bytes(content, 4000),
                "finish": finish,
            }
        }
    })
}

pub(super) async fn run_wecom_supervisor(
    hub: Hub,
    user_id: String,
    gen_id: u64,
    cfg: WeComBotConfig,
) {
    let mut backoff = Duration::from_secs(2);
    loop {
        let connected = run_wecom_once(&hub, &user_id, gen_id, &cfg).await;
        match connected {
            Ok(()) => backoff = Duration::from_secs(2),
            Err(err_msg) => {
                hub.im_runtime
                    .set_wecom_state(&hub, &user_id, gen_id, "error", &err_msg, None);
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn run_wecom_once(
    hub: &Hub,
    user_id: &str,
    gen_id: u64,
    cfg: &WeComBotConfig,
) -> std::result::Result<(), String> {
    let ws_url = resolved_wecom_ws_url(cfg, hub.config.allow_private_outbound);
    if !hub.config.allow_private_outbound {
        validate_outbound_host(
            "openws.work.weixin.qq.com",
            443,
            "wecom endpoint blocked",
            "wecom DNS failed",
            "wecom resolves to private IP",
        )
        .await
        .map_err(str::to_owned)?;
    }

    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(15), connect_async(&ws_url))
        .await
        .map_err(|_| "连接企业微信长连接超时".to_owned())?
        .map_err(|e| format!("企业微信长连接握手失败: {e}"))?;

    let sub_req = json!({
        "cmd": "aibot_subscribe",
        "headers": {"req_id": format!("sub_{}", Uuid::new_v4().simple())},
        "body": {
            "bot_id": cfg.bot_id,
            "secret": cfg.secret,
        }
    });
    ws.send(Message::Text(sub_req.to_string().into()))
        .await
        .map_err(|e| format!("发送企微鉴权失败: {e}"))?;

    let first_frame = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .map_err(|_| "企业微信鉴权超时".to_owned())?
        .ok_or_else(|| "企业微信连接已关闭".to_owned())?
        .map_err(|e| format!("读取企微鉴权响应失败: {e}"))?;
    let auth_text = match first_frame {
        Message::Text(t) => t.to_string(),
        Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
        _ => return Err("企业微信鉴权响应帧格式异常".into()),
    };
    let auth_json: Value =
        serde_json::from_str(&auth_text).map_err(|_| "企业微信鉴权响应非 JSON".to_owned())?;
    let errcode = auth_json
        .get("errcode")
        .or_else(|| auth_json["body"].get("errcode"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if errcode != 0 {
        let errmsg = auth_json["errmsg"]
            .as_str()
            .or_else(|| auth_json["body"]["errmsg"].as_str())
            .unwrap_or("auth failed");
        return Err(format!("企业微信鉴权拒绝 ({errcode}): {errmsg}"));
    }

    let (tx, mut rx) = mpsc::channel::<Value>(32);
    hub.im_runtime
        .set_wecom_state(hub, user_id, gen_id, "connected", "", Some(tx.clone()));

    let (mut sink, mut stream) = ws.split();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut recent_ids = VecDeque::with_capacity(128);
    let mut seen_ids = HashSet::with_capacity(128);

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                let ping = json!({"cmd": "ping", "headers": {"req_id": format!("ping_{}", now_unix())}});
                if sink.send(Message::Text(ping.to_string().into())).await.is_err() {
                    return Err("企业微信心跳发送失败".into());
                }
            }
            Some(out) = rx.recv() => {
                if sink.send(Message::Text(out.to_string().into())).await.is_err() {
                    return Err("企业微信下发通道中断".into());
                }
            }
            frame = tokio::time::timeout(Duration::from_secs(75), stream.next()) => {
                let Some(item) = frame.map_err(|_| "企业微信读超时，准备重连".to_owned())? else {
                    return Err("企业微信服务端断开连接".into());
                };
                let raw = match item.map_err(|e| format!("企业微信收帧异常: {e}"))? {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    Message::Ping(p) => {
                        let _ = sink.send(Message::Pong(p)).await;
                        continue;
                    }
                    Message::Close(_) => return Err("企业微信连接关闭".into()),
                    _ => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if v["cmd"].as_str() != Some("aibot_msg_callback") {
                    continue;
                }
                let req_id = v["headers"]["req_id"].as_str().unwrap_or("").trim().to_owned();
                let body = &v["body"];
                let msgid = body["msgid"].as_str().unwrap_or("").trim().to_owned();
                if req_id.is_empty() || !dedup_seen(&mut recent_ids, &mut seen_ids, &msgid) {
                    continue;
                }
                let Some(raw_text) = parse_wecom_msg_text(body) else {
                    let stream_id = Uuid::new_v4().simple().to_string();
                    let _ = tx.send(wecom_stream_frame(&req_id, &stream_id, "暂仅支持文本消息。", true)).await;
                    continue;
                };
                let chattype = body["chattype"].as_str().unwrap_or("single");
                let is_group = chattype == "group";
                let sender_id = body["from"]["userid"].as_str().unwrap_or("").trim().to_owned();
                if sender_id.is_empty() {
                    continue;
                }

                let hub_c = hub.clone();
                let tx_c = tx.clone();
                tokio::spawn(async move {
                    handle_wecom_callback(hub_c, tx_c, req_id, msgid, sender_id, is_group, raw_text)
                        .await;
                });
            }
        }
    }
}

async fn handle_wecom_callback(
    hub: Hub,
    tx: mpsc::Sender<Value>,
    req_id: String,
    msgid: String,
    sender_id: String,
    is_group: bool,
    raw_text: String,
) {
    let stream_id = format!("st_{}", Uuid::new_v4().simple());
    let (target_uid, prompt_text) = match resolve_or_bind_im_sender(
        &hub,
        InboundMeta {
            channel: ImChannel::WeCom,
            sender_id: &sender_id,
            is_group,
            robot_code: "",
        },
        &raw_text,
    )
    .await
    {
        RouteDecision::DirectReply(msg) => {
            let _ = tx
                .send(wecom_stream_frame(&req_id, &stream_id, &msg, true))
                .await;
            return;
        }
        RouteDecision::Ignore => return,
        RouteDecision::Routed { user_id, text } => (user_id, text),
    };

    let mut ev_rx = hub.events.subscribe(&target_uid);
    let _ = tx
        .send(wecom_stream_frame(&req_id, &stream_id, "思考中…", false))
        .await;

    let turn_req_id = format!("wecom:{msgid}");
    let hub_turn = hub.clone();
    let uid_turn = target_uid.clone();
    let mut turn_handle = tokio::spawn(async move {
        run_turn(&hub_turn, &uid_turn, &prompt_text, Some(&turn_req_id), None).await
    });

    let mut acc = String::new();
    let mut last_flush = Instant::now();
    let final_reply = loop {
        tokio::select! {
            res = &mut turn_handle => {
                break match res {
                    Ok(Ok(val)) => val["reply"].as_str().unwrap_or("好的，已处理。").to_owned(),
                    Ok(Err(err)) => format!("处理失败：{}", err.1),
                    Err(_) => "处理异常，请稍后重试。".to_owned(),
                };
            }
            ev = ev_rx.recv() => {
                let Ok(ev) = ev else { continue };
                if ev.kind == "delta" {
                    if let Ok(d) = serde_json::from_str::<Value>(&ev.data) {
                        if d["reset"].as_bool() == Some(true) {
                            acc.clear();
                        } else if let Some(piece) = d["text"].as_str() {
                            acc.push_str(piece);
                            if !acc.trim().is_empty() && last_flush.elapsed() >= Duration::from_millis(450) {
                                let _ = tx.send(wecom_stream_frame(&req_id, &stream_id, &acc, false)).await;
                                last_flush = Instant::now();
                            }
                        }
                    }
                } else if ev.kind == "stage" && acc.is_empty() {
                    if let Ok(d) = serde_json::from_str::<Value>(&ev.data) {
                        if let Some(st) = d["stage"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            if last_flush.elapsed() >= Duration::from_millis(450) {
                                let _ = tx.send(wecom_stream_frame(&req_id, &stream_id, st, false)).await;
                                last_flush = Instant::now();
                            }
                        }
                    }
                }
            }
        }
    };

    let _ = tx
        .send(wecom_stream_frame(&req_id, &stream_id, &final_reply, true))
        .await;
}

#[cfg(test)]
mod tests {
    use super::{
        parse_wecom_msg_text, resolved_wecom_ws_url, wecom_stream_frame, WECOM_DEFAULT_WS_URL,
    };
    use crate::integrations::im::WeComBotConfig;
    use serde_json::json;

    #[test]
    fn parse_wecom_msg_text_extracts_text_and_mixed_content() {
        let plain = json!({"msgtype": "text", "text": {"content": "你好"}});
        assert_eq!(parse_wecom_msg_text(&plain).as_deref(), Some("你好"));

        let mixed = json!({
            "msgtype": "mixed",
            "mixed": {
                "msg_item": [
                    {"msgtype": "image", "image": {"url": "https://img"}},
                    {"msgtype": "text", "text": {"content": " 第一段 "}},
                    {"msgtype": "text", "text": {"content": "第二段"}}
                ]
            }
        });
        assert_eq!(
            parse_wecom_msg_text(&mixed).as_deref(),
            Some("第一段\n第二段")
        );
    }

    #[test]
    fn wecom_stream_frame_and_ws_url_guard_behave_as_expected() {
        let frame = wecom_stream_frame("req_1", "str_1", "处理完成", true);
        assert_eq!(frame["cmd"], "aibot_respond_msg");
        assert_eq!(frame["body"]["stream"]["finish"], true);

        let cfg = WeComBotConfig {
            ws_url: "ws://127.0.0.1:9000".into(),
            ..Default::default()
        };
        assert_eq!(resolved_wecom_ws_url(&cfg, false), WECOM_DEFAULT_WS_URL);
        assert_eq!(resolved_wecom_ws_url(&cfg, true), "ws://127.0.0.1:9000");
    }
}
