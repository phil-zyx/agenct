//! Signed group webhook delivery, card formatting, notification fan-out, and webhook test endpoint.
use super::{
    config::load_im_config, dingtalk::send_dingtalk_proactive, runtime::ImConfig,
    wecom::send_wecom_proactive,
};
use crate::{
    auth::AuthUser,
    config::{now_unix, truncate_bytes, validate_im_webhook_url},
    invalid, Error, Hub, Result,
};
use axum::{extract::State, http::StatusCode, Json};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::hmac;
use serde_json::{json, Value};

pub(super) fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 3);
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn sign_webhook_request(
    provider: &str,
    url: &str,
    secret: &str,
    mut body: Value,
) -> (String, Value) {
    let sec = secret.trim();
    if sec.is_empty() {
        return (url.to_owned(), body);
    }
    match provider {
        "dingtalk" => {
            let ts_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let to_sign = format!("{ts_ms}\n{sec}");
            let key = hmac::Key::new(hmac::HMAC_SHA256, sec.as_bytes());
            let sig = STANDARD.encode(hmac::sign(&key, to_sign.as_bytes()).as_ref());
            let sep = if url.contains('?') { '&' } else { '?' };
            let signed_url = format!("{url}{sep}timestamp={ts_ms}&sign={}", percent_encode(&sig));
            (signed_url, body)
        }
        "feishu" => {
            let ts_str = now_unix().to_string();
            let key_str = format!("{ts_str}\n{sec}");
            let key = hmac::Key::new(hmac::HMAC_SHA256, key_str.as_bytes());
            let sig = STANDARD.encode(hmac::sign(&key, b"").as_ref());
            if let Some(map) = body.as_object_mut() {
                map.insert("timestamp".into(), json!(ts_str));
                map.insert("sign".into(), json!(sig));
            }
            (url.to_owned(), body)
        }
        _ => (url.to_owned(), body),
    }
}

fn build_card_payload(provider: &str, title: &str, content: &str) -> Value {
    let body = truncate_bytes(content.trim(), 1500);
    match provider {
        "feishu" => json!({
            "msg_type": "interactive",
            "card": {
                "header": {"title": {"tag": "plain_text", "content": title}},
                "elements": [{"tag": "markdown", "content": body}]
            }
        }),
        "wecom" => json!({
            "msg_type": "markdown",
            "markdown": {"content": format!("### {title}\n{body}")}
        }),
        "dingtalk" => json!({
            "msgtype": "markdown",
            "markdown": {"title": title, "text": format!("### {title}\n{body}")}
        }),
        _ => json!({"title": title, "content": body}),
    }
}

async fn post_group_webhook(
    hub: &Hub,
    cfg: &ImConfig,
    title: &str,
    content: &str,
) -> std::result::Result<(), &'static str> {
    if cfg.webhook_url.is_empty() {
        return Err("webhook_url empty");
    }
    validate_im_webhook_url(
        &cfg.provider,
        &cfg.webhook_url,
        hub.config.allow_generic_im_webhook,
        hub.config.allow_private_outbound,
    )
    .await
    .map_err(|_| "invalid webhook_url")?;

    let payload = build_card_payload(&cfg.provider, title, content);
    let (target_url, signed_payload) = sign_webhook_request(
        &cfg.provider,
        &cfg.webhook_url,
        &cfg.webhook_secret,
        payload,
    );
    let resp = hub
        .user_http
        .post(&target_url)
        .json(&signed_payload)
        .send()
        .await
        .map_err(|_| "IM webhook unreachable")?;
    if !resp.status().is_success() {
        return Err("IM webhook returned non-2xx");
    }
    if let Ok(json_body) = resp.json::<Value>().await {
        let code = json_body
            .get("errcode")
            .or_else(|| json_body.get("code"))
            .and_then(Value::as_i64);
        if code.is_some_and(|c| c != 0) {
            return Err("IM webhook returned non-zero error code");
        }
    }
    Ok(())
}

pub async fn maybe_notify(hub: &Hub, user_id: &str, event_kind: &str, title: &str, content: &str) {
    let Ok(cfg) = load_im_config(hub, user_id).await else {
        return;
    };
    let enabled = match event_kind {
        "delegation" => cfg.notify_delegation,
        "delivery" => cfg.notify_delivery,
        _ => true,
    };
    if !enabled {
        return;
    }
    if !cfg.wecom.bound_user_id.is_empty() {
        let _ = send_wecom_proactive(hub, user_id, &cfg.wecom, title, content).await;
    }
    if !cfg.dingtalk.bound_staff_id.is_empty() {
        let _ = send_dingtalk_proactive(hub, user_id, &cfg.dingtalk, title, content).await;
    }
    if !cfg.webhook_url.is_empty() {
        let _ = post_group_webhook(hub, &cfg, title, content).await;
    }
}

pub async fn test_webhook(State(hub): State<Hub>, AuthUser(user): AuthUser) -> Result<Json<Value>> {
    let cfg = load_im_config(&hub, &user.id).await?;
    let has_wecom = !cfg.wecom.bound_user_id.is_empty();
    let has_dd = !cfg.dingtalk.bound_staff_id.is_empty();
    let has_hook = !cfg.webhook_url.is_empty();
    if !has_wecom && !has_dd && !has_hook {
        return Err(invalid(
            "请先配置并绑定企业微信/钉钉长连接，或填写群通知 Webhook URL",
        ));
    }
    let title = "Agenct 通知通道测试";
    let body = format!("账号 `{}` 的实时双向通知已连通。", user.username);
    let mut delivered = Vec::new();
    let mut last_err: Option<&'static str> = None;

    if has_wecom {
        match send_wecom_proactive(&hub, &user.id, &cfg.wecom, title, &body).await {
            Ok(()) => delivered.push("wecom"),
            Err(e) => last_err = Some(e),
        }
    }
    if has_dd {
        match send_dingtalk_proactive(&hub, &user.id, &cfg.dingtalk, title, &body).await {
            Ok(()) => delivered.push("dingtalk"),
            Err(e) => last_err = Some(e),
        }
    }
    if has_hook {
        match post_group_webhook(&hub, &cfg, title, &body).await {
            Ok(()) => delivered.push("webhook"),
            Err(e) => last_err = Some(e),
        }
    }
    if delivered.is_empty() {
        return Err(Error(
            StatusCode::BAD_GATEWAY,
            last_err.unwrap_or("IM channel test failed"),
        ));
    }
    Ok(Json(json!({"ok": true, "delivered": delivered})))
}

#[cfg(test)]
mod tests {
    use super::{build_card_payload, sign_webhook_request};
    use serde_json::json;

    #[test]
    fn webhook_signing_adds_expected_fields() {
        let (dd_url, dd_body) = sign_webhook_request(
            "dingtalk",
            "https://oapi.dingtalk.com/robot/send?access_token=abc",
            "SEC_test",
            json!({"msgtype": "markdown"}),
        );
        assert!(dd_url.contains("access_token=abc&timestamp="));
        assert!(dd_url.contains("&sign="));
        assert_eq!(dd_body["msgtype"], "markdown");

        let (fs_url, fs_body) = sign_webhook_request(
            "feishu",
            "https://open.feishu.cn/open-apis/bot/v2/hook/xyz",
            "feishu_sec",
            json!({"msg_type": "interactive"}),
        );
        assert_eq!(fs_url, "https://open.feishu.cn/open-apis/bot/v2/hook/xyz");
        assert!(fs_body["timestamp"].as_str().is_some());
        assert!(fs_body["sign"].as_str().is_some());
    }

    #[test]
    fn build_card_payload_formats_provider_specific_envelopes() {
        let fs = build_card_payload("feishu", "构建完成", "全部通过");
        assert_eq!(fs["msg_type"], "interactive");
        assert_eq!(fs["card"]["header"]["title"]["content"], "构建完成");

        let wc = build_card_payload("wecom", "构建完成", "全部通过");
        assert_eq!(wc["msg_type"], "markdown");
        assert!(wc["markdown"]["content"]
            .as_str()
            .unwrap()
            .contains("### 构建完成"));

        let dd = build_card_payload("dingtalk", "构建完成", "全部通过");
        assert_eq!(dd["msgtype"], "markdown");
        assert_eq!(dd["markdown"]["title"], "构建完成");
    }
}
