//! IM configuration HTTP API, SecretCipher persistence, SSRF URL validation, and sender binding.
use super::{
    dingtalk::DINGTALK_DEFAULT_API_BASE,
    runtime::{ChannelStatus, DingTalkBotConfig, ImConfig, ImRuntime, WeComBotConfig},
    wecom::WECOM_DEFAULT_WS_URL,
};
use crate::{
    auth::{random_token, sha256_hex, AuthUser},
    config::{constant_time_eq, now_unix, truncate_bytes, validate_im_webhook_url},
    db::record_audit,
    invalid,
    secrets::SCOPE_IM,
    Hub, Result,
};
use axum::{extract::State, Json};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};

const BIND_CODE_TTL_SECS: i64 = 900;
const BIND_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveWeComInput {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub ws_url: Option<String>,
    #[serde(default)]
    pub clear_bind: bool,
    #[serde(default)]
    pub clear: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveDingTalkInput {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub clear_bind: bool,
    #[serde(default)]
    pub clear: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveImInput {
    #[serde(default)]
    pub wecom: Option<SaveWeComInput>,
    #[serde(default)]
    pub dingtalk: Option<SaveDingTalkInput>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default)]
    pub webhook_secret: Option<String>,
    #[serde(default)]
    pub clear_webhook: bool,
    #[serde(default)]
    pub clear_webhook_secret: bool,
    #[serde(default)]
    pub issue_bind_code: bool,
    #[serde(default)]
    pub notify_delegation: Option<bool>,
    #[serde(default)]
    pub notify_delivery: Option<bool>,
}

fn mask_preview(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("****{tail}")
}

fn generate_bind_code() -> String {
    let tok = random_token();
    tok.bytes()
        .take(6)
        .map(|b| BIND_ALPHABET[(b as usize) % BIND_ALPHABET.len()] as char)
        .collect()
}

pub fn clean_im_text(raw: &str, is_group: bool) -> String {
    let mut s = raw.trim();
    if is_group {
        if let Some(after_at) = s.strip_prefix('@') {
            if let Some(ws) = after_at.find(char::is_whitespace) {
                s = &after_at[ws..];
            } else {
                return String::new();
            }
        }
    }
    s.trim().to_owned()
}

pub fn parse_bind_command(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let (prefix, rest) = trimmed.split_once(char::is_whitespace)?;
    if !prefix.eq_ignore_ascii_case("/bind") && prefix != "绑定" {
        return None;
    }
    let code = rest.trim();
    if code.len() == 6 && code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(code.to_ascii_uppercase())
    } else {
        None
    }
}

fn config_summary_json(
    cfg: &ImConfig,
    wecom_st: &ChannelStatus,
    dd_st: &ChannelStatus,
    runtime: &ImRuntime,
) -> Value {
    let now = now_unix();
    let bind_pending = !cfg.bind_code_hash.is_empty() && cfg.bind_code_expires_at > now;
    json!({
        "wecom": {
            "enabled": cfg.wecom.enabled,
            "bot_id": cfg.wecom.bot_id,
            "configured": !cfg.wecom.bot_id.is_empty() && !cfg.wecom.secret.is_empty(),
            "secret_preview": mask_preview(&cfg.wecom.secret),
            "bound_user_id": cfg.wecom.bound_user_id,
            "status": wecom_st,
        },
        "dingtalk": {
            "enabled": cfg.dingtalk.enabled,
            "client_id": cfg.dingtalk.client_id,
            "configured": !cfg.dingtalk.client_id.is_empty() && !cfg.dingtalk.client_secret.is_empty(),
            "secret_preview": mask_preview(&cfg.dingtalk.client_secret),
            "bound_staff_id": cfg.dingtalk.bound_staff_id,
            "status": dd_st,
        },
        "shared_wecom_online": runtime.has_any_wecom_connected(),
        "shared_dingtalk_online": runtime.has_any_dingtalk_connected(),
        "provider": cfg.provider,
        "configured": !cfg.webhook_url.is_empty(),
        "webhook_secret_configured": !cfg.webhook_secret.is_empty(),
        "bind_pending": bind_pending,
        "bind_expires_at": if bind_pending { cfg.bind_code_expires_at } else { 0 },
        "notify_delegation": cfg.notify_delegation,
        "notify_delivery": cfg.notify_delivery,
    })
}

pub(super) async fn load_all_active_im_configs(
    hub: &Hub,
) -> Result<Vec<(String, String, String, ImConfig)>> {
    let secrets = hub.secrets.clone();
    hub.db
        .read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT u.id, u.username, u.display_name, i.config_json
                 FROM users u
                 JOIN integrations i ON i.user_id = u.id
                 WHERE u.status = 'active' AND i.kind = 'im'
                 ORDER BY u.created_at ASC",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out = Vec::with_capacity(rows.len());
            for (uid, uname, dname, raw) in rows {
                if let Ok(cfg) = secrets.decrypt_json::<ImConfig>(SCOPE_IM, &uid, Some(raw)) {
                    out.push((uid, uname, dname, cfg));
                }
            }
            Ok(out)
        })
        .await
}

pub(super) async fn load_im_config(hub: &Hub, user_id: &str) -> Result<ImConfig> {
    let uid = user_id.to_owned();
    let secrets = hub.secrets.clone();
    hub.db
        .read(move |conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT config_json FROM integrations WHERE user_id = ?1 AND kind = 'im'",
                    [&uid],
                    |r| r.get(0),
                )
                .optional()?;
            secrets.decrypt_json(SCOPE_IM, &uid, raw)
        })
        .await
}

pub(super) async fn save_im_config_db(
    hub: &Hub,
    user_id: &str,
    cfg: &ImConfig,
    audit_action: Option<(&str, &str)>,
) -> Result<()> {
    let uid = user_id.to_owned();
    let encoded = hub.secrets.encrypt_json(SCOPE_IM, user_id, cfg)?;
    let audit = audit_action.map(|(a, t)| (a.to_owned(), t.to_owned()));
    hub.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO integrations(user_id, kind, config_json, updated_at)
                 VALUES (?1, 'im', ?2, ?3)
                 ON CONFLICT(user_id, kind) DO UPDATE SET config_json=excluded.config_json, updated_at=excluded.updated_at",
                params![uid, encoded, now_unix()],
            )?;
            if let Some((action, title)) = audit {
                record_audit(&tx, &uid, &action, "ok", &title, "")?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
}

pub async fn get_config(State(hub): State<Hub>, AuthUser(user): AuthUser) -> Result<Json<Value>> {
    let cfg = load_im_config(&hub, &user.id).await?;
    let (wecom_st, dd_st) = hub.im_runtime.get_statuses(&user.id);
    Ok(Json(config_summary_json(
        &cfg,
        &wecom_st,
        &dd_st,
        &hub.im_runtime,
    )))
}

fn validate_custom_ws_url(raw: &str, allow_private: bool) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed != WECOM_DEFAULT_WS_URL && !allow_private {
        return Err(invalid("custom WeCom ws_url requires private outbound"));
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| invalid("invalid WeCom ws_url"))?;
    let scheme_ok = parsed.scheme() == "wss" || (allow_private && parsed.scheme() == "ws");
    if !scheme_ok || parsed.host_str().is_none() {
        return Err(invalid("invalid WeCom ws_url scheme or host"));
    }
    Ok(trimmed.to_owned())
}

fn validate_custom_api_base(raw: &str, allow_private: bool) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed != DINGTALK_DEFAULT_API_BASE && !allow_private {
        return Err(invalid(
            "custom DingTalk api_base requires private outbound",
        ));
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| invalid("invalid DingTalk api_base"))?;
    let scheme_ok = parsed.scheme() == "https" || (allow_private && parsed.scheme() == "http");
    if !scheme_ok || parsed.host_str().is_none() {
        return Err(invalid("invalid DingTalk api_base scheme or host"));
    }
    Ok(trimmed.to_owned())
}

pub async fn save_config(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Json(input): Json<SaveImInput>,
) -> Result<Json<Value>> {
    let mut cfg = load_im_config(&hub, &user.id).await?;
    let prev_wecom_enabled = cfg.wecom.enabled;
    let prev_dd_enabled = cfg.dingtalk.enabled;

    if let Some(ref provider_raw) = input.provider {
        let provider = provider_raw.trim().to_ascii_lowercase();
        if !matches!(
            provider.as_str(),
            "feishu" | "wecom" | "dingtalk" | "generic"
        ) {
            return Err(invalid(
                "provider must be feishu, wecom, dingtalk, or generic",
            ));
        }
        cfg.provider = provider;
    }

    if let Some(w) = input.wecom {
        if w.clear {
            cfg.wecom = WeComBotConfig::default();
        } else {
            if let Some(id) = w.bot_id {
                cfg.wecom.bot_id = truncate_bytes(id.trim(), 160);
            }
            if let Some(sec) = w.secret {
                let s = sec.trim();
                if !s.is_empty() {
                    cfg.wecom.secret = truncate_bytes(s, 256);
                }
            }
            if let Some(ws) = w.ws_url {
                cfg.wecom.ws_url = validate_custom_ws_url(&ws, hub.config.allow_private_outbound)?;
            }
            if w.clear_bind {
                cfg.wecom.bound_user_id.clear();
                cfg.wecom.push_chat_id.clear();
                cfg.wecom.push_chat_type = 1;
            }
            if let Some(en) = w.enabled {
                cfg.wecom.enabled = en;
            }
            if cfg.wecom.enabled && (cfg.wecom.bot_id.is_empty() || cfg.wecom.secret.is_empty()) {
                return Err(invalid("wecom bot_id and secret are required when enabled"));
            }
        }
    }

    if let Some(d) = input.dingtalk {
        if d.clear {
            cfg.dingtalk = DingTalkBotConfig::default();
        } else {
            if let Some(id) = d.client_id {
                cfg.dingtalk.client_id = truncate_bytes(id.trim(), 160);
            }
            if let Some(sec) = d.client_secret {
                let s = sec.trim();
                if !s.is_empty() {
                    cfg.dingtalk.client_secret = truncate_bytes(s, 256);
                }
            }
            if let Some(base) = d.api_base {
                cfg.dingtalk.api_base =
                    validate_custom_api_base(&base, hub.config.allow_private_outbound)?;
            }
            if d.clear_bind {
                cfg.dingtalk.bound_staff_id.clear();
                cfg.dingtalk.robot_code.clear();
            }
            if let Some(en) = d.enabled {
                cfg.dingtalk.enabled = en;
            }
            if cfg.dingtalk.enabled
                && (cfg.dingtalk.client_id.is_empty() || cfg.dingtalk.client_secret.is_empty())
            {
                return Err(invalid(
                    "dingtalk client_id and client_secret are required when enabled",
                ));
            }
        }
    }

    if input.clear_webhook {
        cfg.webhook_url.clear();
    } else if let Some(raw) = input
        .webhook_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let validated = validate_im_webhook_url(
            &cfg.provider,
            raw,
            hub.config.allow_generic_im_webhook,
            hub.config.allow_private_outbound,
        )
        .await
        .map_err(invalid)?;
        cfg.webhook_url = validated;
    }

    if input.clear_webhook_secret {
        cfg.webhook_secret.clear();
    } else if let Some(raw) = input
        .webhook_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.webhook_secret = truncate_bytes(raw, 256);
    }

    if let Some(v) = input.notify_delegation {
        cfg.notify_delegation = v;
    }
    if let Some(v) = input.notify_delivery {
        cfg.notify_delivery = v;
    }

    let need_bind = (cfg.wecom.enabled && cfg.wecom.bound_user_id.is_empty())
        || (cfg.dingtalk.enabled && cfg.dingtalk.bound_staff_id.is_empty());
    let newly_unbound_enable =
        (!prev_wecom_enabled && cfg.wecom.enabled && cfg.wecom.bound_user_id.is_empty())
            || (!prev_dd_enabled && cfg.dingtalk.enabled && cfg.dingtalk.bound_staff_id.is_empty());
    let mut issued_bind_code: Option<String> = None;
    if input.issue_bind_code
        || (need_bind
            && (newly_unbound_enable
                || cfg.bind_code_hash.is_empty()
                || cfg.bind_code_expires_at <= now_unix()))
    {
        let code = generate_bind_code();
        cfg.bind_code_hash = sha256_hex(&code);
        cfg.bind_code_expires_at = now_unix() + BIND_CODE_TTL_SECS;
        issued_bind_code = Some(code);
    }

    save_im_config_db(
        &hub,
        &user.id,
        &cfg,
        Some(("im_config", "更新 IM 接入配置")),
    )
    .await?;
    hub.im_runtime.sync_user(&hub, &user.id).await;
    hub.events.emit(&user.id, "im", json!({"updated": true}));

    let (wecom_st, dd_st) = hub.im_runtime.get_statuses(&user.id);
    let mut out = config_summary_json(&cfg, &wecom_st, &dd_st, &hub.im_runtime);
    out["ok"] = json!(true);
    out["bind_code"] = json!(issued_bind_code);
    Ok(Json(out))
}

#[derive(Clone, Copy)]
pub(super) enum ImChannel {
    WeCom,
    DingTalk,
}

pub(super) enum RouteDecision {
    DirectReply(String),
    Routed { user_id: String, text: String },
    Ignore,
}

pub(super) struct InboundMeta<'a> {
    pub(super) channel: ImChannel,
    pub(super) sender_id: &'a str,
    pub(super) is_group: bool,
    pub(super) robot_code: &'a str,
}

pub(super) async fn resolve_or_bind_im_sender(
    hub: &Hub,
    meta: InboundMeta<'_>,
    raw_text: &str,
) -> RouteDecision {
    let text = clean_im_text(raw_text, meta.is_group);
    if text.is_empty() {
        return RouteDecision::Ignore;
    }
    let ch_name = match meta.channel {
        ImChannel::WeCom => "wecom",
        ImChannel::DingTalk => "dingtalk",
    };
    let Ok(all_cfgs) = load_all_active_im_configs(hub).await else {
        return RouteDecision::Ignore;
    };

    if let Some(code) = parse_bind_command(&text) {
        let rate_key = format!("im_bind:{ch_name}:{}", meta.sender_id);
        if !hub.approval_limiter.check_allowed(&rate_key) {
            return RouteDecision::DirectReply("尝试次数过多，请 10 分钟后再试。".into());
        }
        let hash = sha256_hex(&code);
        let now = now_unix();
        let matched = all_cfgs.iter().find(|(_, _, _, cfg)| {
            !cfg.bind_code_hash.is_empty()
                && cfg.bind_code_expires_at >= now
                && constant_time_eq(cfg.bind_code_hash.as_bytes(), hash.as_bytes())
        });
        let Some((matched_uid, matched_uname, matched_dname, matched_cfg_ref)) = matched else {
            hub.approval_limiter.record_failure(&rate_key);
            return RouteDecision::DirectReply(
                "配对口令无效或已过期，请在网页「设置 → IM 随身双向接入」重新生成口令。".into(),
            );
        };
        if let Some((_, other_uname, _, _)) = all_cfgs.iter().find(|(uid, _, _, cfg)| {
            uid != matched_uid
                && match meta.channel {
                    ImChannel::WeCom => cfg.wecom.bound_user_id == meta.sender_id,
                    ImChannel::DingTalk => cfg.dingtalk.bound_staff_id == meta.sender_id,
                }
        }) {
            return RouteDecision::DirectReply(format!(
                "该账号已绑定至 @{other_uname}，如需切换请先在原账号设置中解绑。"
            ));
        }

        hub.approval_limiter.reset(&rate_key);
        let mut updated = matched_cfg_ref.clone();
        match meta.channel {
            ImChannel::WeCom => {
                updated.wecom.bound_user_id = meta.sender_id.to_owned();
                updated.wecom.push_chat_id = meta.sender_id.to_owned();
                updated.wecom.push_chat_type = 1;
            }
            ImChannel::DingTalk => {
                updated.dingtalk.bound_staff_id = meta.sender_id.to_owned();
                if !meta.robot_code.trim().is_empty() {
                    updated.dingtalk.robot_code = meta.robot_code.trim().to_owned();
                }
            }
        }
        let wecom_pending = updated.wecom.bound_user_id.is_empty()
            && (updated.wecom.enabled || hub.im_runtime.has_any_wecom_connected());
        let dd_pending = updated.dingtalk.bound_staff_id.is_empty()
            && (updated.dingtalk.enabled || hub.im_runtime.has_any_dingtalk_connected());
        if !wecom_pending && !dd_pending {
            updated.bind_code_hash.clear();
            updated.bind_code_expires_at = 0;
        }
        if save_im_config_db(
            hub,
            matched_uid,
            &updated,
            Some((
                "im_bind",
                &format!("绑定 {ch_name} 账号 {}", meta.sender_id),
            )),
        )
        .await
        .is_err()
        {
            return RouteDecision::DirectReply("保存绑定状态失败。".into());
        }
        hub.events.emit(
            matched_uid,
            "im",
            json!({"bound": ch_name, "sender_id": meta.sender_id}),
        );
        return RouteDecision::DirectReply(format!(
            "已成功绑定到 Agenct 账号「{matched_dname} (@{matched_uname})」（{ch_name}: {}）。现在单聊或在群里 @我，都会进入你自己的专属智能体空间，也可以直接发送 `/approve <审批码>` 放行任务。",
            meta.sender_id
        ));
    }

    let owner = all_cfgs
        .into_iter()
        .find(|(_, _, _, cfg)| match meta.channel {
            ImChannel::WeCom => cfg.wecom.bound_user_id == meta.sender_id,
            ImChannel::DingTalk => cfg.dingtalk.bound_staff_id == meta.sender_id,
        });
    match owner {
        Some((uid, _, _, _)) => {
            if text.len() > 4000 {
                return RouteDecision::DirectReply("消息过长，请控制在 4000 字节以内。".into());
            }
            RouteDecision::Routed { user_id: uid, text }
        }
        None => RouteDecision::DirectReply(format!(
            "你尚未绑定个人 Agenct 账号：请先登录 {} ，在「设置 → IM 随身双向接入」点击「生成配对口令」，再发送 `/bind <6位口令>` 即可启用你自己的专属智能体。",
            hub.config.public_origin
        )),
    }
}

pub(super) fn dedup_seen(
    recent: &mut VecDeque<String>,
    seen: &mut HashSet<String>,
    id: &str,
) -> bool {
    if id.is_empty() || seen.contains(id) {
        return false;
    }
    if recent.len() >= 128 {
        if let Some(old) = recent.pop_front() {
            seen.remove(&old);
        }
    }
    recent.push_back(id.to_owned());
    seen.insert(id.to_owned());
    true
}

#[cfg(test)]
mod tests {
    use super::{
        clean_im_text, dedup_seen, mask_preview, parse_bind_command, validate_custom_api_base,
        validate_custom_ws_url,
    };
    use std::collections::{HashSet, VecDeque};

    #[test]
    fn clean_text_and_parse_bind_handle_mentions_and_aliases() {
        assert_eq!(
            clean_im_text("  @Agenct   /bind a1b2c3 ", true),
            "/bind a1b2c3"
        );
        assert_eq!(clean_im_text("@Agenct @bob 请核查", true), "@bob 请核查");
        assert_eq!(clean_im_text("  hello  ", false), "hello");

        assert_eq!(parse_bind_command("/bind k7m4p9"), Some("K7M4P9".into()));
        assert_eq!(parse_bind_command("绑定 AB12CD"), Some("AB12CD".into()));
        assert_eq!(parse_bind_command("/bind short"), None);
        assert_eq!(parse_bind_command("绑定这个吗"), None);
    }

    #[test]
    fn mask_preview_masks_short_and_long_secrets() {
        assert_eq!(mask_preview("   "), "");
        assert_eq!(mask_preview("ab"), "****ab");
        assert_eq!(mask_preview("  secret_token_9876 "), "****9876");
    }

    #[test]
    fn validate_custom_urls_enforce_scheme_and_ssrf_boundary() {
        assert_eq!(validate_custom_ws_url("", false).unwrap(), "");
        assert!(validate_custom_ws_url("https://openws.work.weixin.qq.com", false).is_err());
        assert!(validate_custom_ws_url("ws://127.0.0.1:9000", false).is_err());
        assert_eq!(
            validate_custom_ws_url("ws://127.0.0.1:9000/ws", true).unwrap(),
            "ws://127.0.0.1:9000/ws"
        );
        assert_eq!(
            validate_custom_ws_url("wss://openws.work.weixin.qq.com", false).unwrap(),
            "wss://openws.work.weixin.qq.com"
        );

        assert_eq!(validate_custom_api_base("", false).unwrap(), "");
        assert!(validate_custom_api_base("http://api.dingtalk.com", false).is_err());
        assert!(validate_custom_api_base("https://127.0.0.1:8443", false).is_err());
        assert_eq!(
            validate_custom_api_base("http://127.0.0.1:8080/", true).unwrap(),
            "http://127.0.0.1:8080"
        );
    }

    #[test]
    fn dedup_seen_detects_duplicates_and_evicts_oldest() {
        let mut recent = VecDeque::new();
        let mut seen = HashSet::new();
        assert!(!dedup_seen(&mut recent, &mut seen, ""));
        assert!(dedup_seen(&mut recent, &mut seen, "m0"));
        assert!(!dedup_seen(&mut recent, &mut seen, "m0"));
        for i in 1..128 {
            assert!(dedup_seen(&mut recent, &mut seen, &format!("m{i}")));
        }
        assert!(dedup_seen(&mut recent, &mut seen, "m128"));
        assert!(dedup_seen(&mut recent, &mut seen, "m0"));
    }
}
