//! IM channel configuration models and supervisor runtime state (`ImRuntime`).
use super::{
    config::load_im_config, dingtalk::run_dingtalk_supervisor, wecom::run_wecom_supervisor,
};
use crate::{
    config::{now_unix, truncate_bytes},
    Hub,
};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::{sync::mpsc, task::AbortHandle};

fn default_provider() -> String {
    "wecom".into()
}
fn default_true() -> bool {
    true
}
fn default_chat_type_single() -> u8 {
    1
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WeComBotConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bot_id: String,
    #[serde(default)]
    pub secret: String,
    /// Test/private override; ignored unless `AGENCT_ALLOW_PRIVATE_OUTBOUND=1`.
    #[serde(default)]
    pub ws_url: String,
    #[serde(default)]
    pub bound_user_id: String,
    #[serde(default)]
    pub push_chat_id: String,
    #[serde(default = "default_chat_type_single")]
    pub push_chat_type: u8,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DingTalkBotConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    /// Test/private override; ignored unless `AGENCT_ALLOW_PRIVATE_OUTBOUND=1`.
    #[serde(default)]
    pub api_base: String,
    #[serde(default)]
    pub bound_staff_id: String,
    #[serde(default)]
    pub robot_code: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImConfig {
    #[serde(default)]
    pub wecom: WeComBotConfig,
    #[serde(default)]
    pub dingtalk: DingTalkBotConfig,
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub webhook_secret: String,
    #[serde(default)]
    pub bind_code_hash: String,
    #[serde(default)]
    pub bind_code_expires_at: i64,
    #[serde(default = "default_true")]
    pub notify_delegation: bool,
    #[serde(default = "default_true")]
    pub notify_delivery: bool,
}

impl Default for ImConfig {
    fn default() -> Self {
        Self {
            wecom: WeComBotConfig::default(),
            dingtalk: DingTalkBotConfig::default(),
            provider: default_provider(),
            webhook_url: String::new(),
            webhook_secret: String::new(),
            bind_code_hash: String::new(),
            bind_code_expires_at: 0,
            notify_delegation: true,
            notify_delivery: true,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ChannelStatus {
    pub state: String,
    pub last_error: String,
    pub updated_at: i64,
}

impl Default for ChannelStatus {
    fn default() -> Self {
        Self {
            state: "disabled".into(),
            last_error: String::new(),
            updated_at: 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CachedToken {
    token: String,
    expires_at: i64,
}

#[derive(Default)]
struct UserRuntimeState {
    wecom_handle: Option<AbortHandle>,
    wecom_generation: u64,
    wecom_tx: Option<mpsc::Sender<Value>>,
    wecom_status: ChannelStatus,
    dingtalk_handle: Option<AbortHandle>,
    dingtalk_generation: u64,
    dingtalk_status: ChannelStatus,
    dd_session_webhook: Option<(String, i64)>,
    dd_token: Option<CachedToken>,
}

#[derive(Default)]
struct RuntimeInner {
    users: HashMap<String, UserRuntimeState>,
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        for user in self.users.values_mut() {
            if let Some(h) = user.wecom_handle.take() {
                h.abort();
            }
            if let Some(h) = user.dingtalk_handle.take() {
                h.abort();
            }
        }
    }
}

/// Process-wide manager for per-user WeCom/DingTalk outbound WebSocket workers.
#[derive(Clone, Default)]
pub struct ImRuntime {
    inner: Arc<Mutex<RuntimeInner>>,
}

impl ImRuntime {
    pub fn shutdown_all(&self) {
        let mut inner = self.inner.lock().expect("im_runtime mutex");
        for user in inner.users.values_mut() {
            if let Some(h) = user.wecom_handle.take() {
                h.abort();
            }
            if let Some(h) = user.dingtalk_handle.take() {
                h.abort();
            }
            user.wecom_tx = None;
        }
    }

    pub async fn start_all(&self, hub: &Hub) {
        let uids: Vec<String> = hub
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT i.user_id FROM integrations i
                     JOIN users u ON u.id = i.user_id
                     WHERE i.kind = 'im' AND u.status = 'active'",
                )?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .unwrap_or_default();
        for uid in uids {
            self.sync_user(hub, &uid).await;
        }
    }

    pub async fn sync_user(&self, hub: &Hub, user_id: &str) {
        let Ok(cfg) = load_im_config(hub, user_id).await else {
            return;
        };
        let active_user: bool = hub
            .db
            .read({
                let uid = user_id.to_owned();
                move |conn| {
                    Ok(conn
                        .query_row("SELECT status FROM users WHERE id = ?1", [&uid], |r| {
                            r.get::<_, String>(0)
                        })
                        .optional()?
                        .is_some_and(|s| s == "active"))
                }
            })
            .await
            .unwrap_or(false);

        let mut start_wecom = None;
        let mut start_dingtalk = None;
        {
            let mut inner = self.inner.lock().expect("im_runtime mutex");
            let entry = inner.users.entry(user_id.to_owned()).or_default();

            if let Some(h) = entry.wecom_handle.take() {
                h.abort();
            }
            entry.wecom_tx = None;
            if active_user
                && cfg.wecom.enabled
                && !cfg.wecom.bot_id.is_empty()
                && !cfg.wecom.secret.is_empty()
            {
                entry.wecom_generation = entry.wecom_generation.wrapping_add(1);
                entry.wecom_status = ChannelStatus {
                    state: "connecting".into(),
                    last_error: String::new(),
                    updated_at: now_unix(),
                };
                start_wecom = Some((entry.wecom_generation, cfg.wecom.clone()));
            } else {
                entry.wecom_status = ChannelStatus::default();
            }

            if let Some(h) = entry.dingtalk_handle.take() {
                h.abort();
            }
            if active_user
                && cfg.dingtalk.enabled
                && !cfg.dingtalk.client_id.is_empty()
                && !cfg.dingtalk.client_secret.is_empty()
            {
                entry.dingtalk_generation = entry.dingtalk_generation.wrapping_add(1);
                entry.dingtalk_status = ChannelStatus {
                    state: "connecting".into(),
                    last_error: String::new(),
                    updated_at: now_unix(),
                };
                start_dingtalk = Some((entry.dingtalk_generation, cfg.dingtalk.clone()));
            } else {
                entry.dingtalk_status = ChannelStatus::default();
            }
        }

        if let Some((gen_id, wcfg)) = start_wecom {
            let hub_c = hub.clone();
            let uid = user_id.to_owned();
            let handle = tokio::spawn(async move {
                run_wecom_supervisor(hub_c, uid, gen_id, wcfg).await;
            });
            let mut inner = self.inner.lock().expect("im_runtime mutex");
            if let Some(entry) = inner.users.get_mut(user_id) {
                if entry.wecom_generation == gen_id {
                    entry.wecom_handle = Some(handle.abort_handle());
                } else {
                    handle.abort();
                }
            } else {
                handle.abort();
            }
        }

        if let Some((gen_id, dcfg)) = start_dingtalk {
            let hub_c = hub.clone();
            let uid = user_id.to_owned();
            let handle = tokio::spawn(async move {
                run_dingtalk_supervisor(hub_c, uid, gen_id, dcfg).await;
            });
            let mut inner = self.inner.lock().expect("im_runtime mutex");
            if let Some(entry) = inner.users.get_mut(user_id) {
                if entry.dingtalk_generation == gen_id {
                    entry.dingtalk_handle = Some(handle.abort_handle());
                } else {
                    handle.abort();
                }
            } else {
                handle.abort();
            }
        }
    }

    pub(super) fn set_wecom_state(
        &self,
        hub: &Hub,
        user_id: &str,
        gen_id: u64,
        state: &str,
        err: &str,
        tx: Option<mpsc::Sender<Value>>,
    ) {
        let changed = {
            let mut inner = self.inner.lock().expect("im_runtime mutex");
            let Some(entry) = inner.users.get_mut(user_id) else {
                return;
            };
            if entry.wecom_generation != gen_id {
                return;
            }
            entry.wecom_tx = tx;
            let same = entry.wecom_status.state == state && entry.wecom_status.last_error == err;
            entry.wecom_status = ChannelStatus {
                state: state.to_owned(),
                last_error: truncate_bytes(err, 240),
                updated_at: now_unix(),
            };
            !same
        };
        if changed {
            hub.events
                .emit(user_id, "im", json!({"channel": "wecom", "state": state}));
        }
    }

    pub(super) fn set_dingtalk_state(
        &self,
        hub: &Hub,
        user_id: &str,
        gen_id: u64,
        state: &str,
        err: &str,
    ) {
        let changed = {
            let mut inner = self.inner.lock().expect("im_runtime mutex");
            let Some(entry) = inner.users.get_mut(user_id) else {
                return;
            };
            if entry.dingtalk_generation != gen_id {
                return;
            }
            let same =
                entry.dingtalk_status.state == state && entry.dingtalk_status.last_error == err;
            entry.dingtalk_status = ChannelStatus {
                state: state.to_owned(),
                last_error: truncate_bytes(err, 240),
                updated_at: now_unix(),
            };
            !same
        };
        if changed {
            hub.events.emit(
                user_id,
                "im",
                json!({"channel": "dingtalk", "state": state}),
            );
        }
    }

    pub(super) fn get_statuses(&self, user_id: &str) -> (ChannelStatus, ChannelStatus) {
        let inner = self.inner.lock().expect("im_runtime mutex");
        inner
            .users
            .get(user_id)
            .map(|u| (u.wecom_status.clone(), u.dingtalk_status.clone()))
            .unwrap_or_default()
    }

    pub(super) fn get_any_wecom_tx(&self, preferred_uid: &str) -> Option<mpsc::Sender<Value>> {
        let inner = self.inner.lock().expect("im_runtime mutex");
        if let Some(tx) = inner
            .users
            .get(preferred_uid)
            .and_then(|u| u.wecom_tx.clone())
        {
            return Some(tx);
        }
        inner.users.values().find_map(|u| u.wecom_tx.clone())
    }

    pub(super) fn has_any_wecom_connected(&self) -> bool {
        let inner = self.inner.lock().expect("im_runtime mutex");
        inner.users.values().any(|u| u.wecom_tx.is_some())
    }

    pub(super) fn is_dingtalk_connected(&self, user_id: &str) -> bool {
        let inner = self.inner.lock().expect("im_runtime mutex");
        inner
            .users
            .get(user_id)
            .is_some_and(|u| u.dingtalk_status.state == "connected")
    }

    pub(super) fn has_any_dingtalk_connected(&self) -> bool {
        let inner = self.inner.lock().expect("im_runtime mutex");
        inner
            .users
            .values()
            .any(|u| u.dingtalk_status.state == "connected")
    }

    pub(super) fn cache_dd_session_webhook(&self, user_id: &str, url: String, expires_at: i64) {
        let mut inner = self.inner.lock().expect("im_runtime mutex");
        let entry = inner.users.entry(user_id.to_owned()).or_default();
        entry.dd_session_webhook = Some((url, expires_at));
    }

    pub(super) fn get_dd_session_webhook(&self, user_id: &str) -> Option<String> {
        let now = now_unix();
        let inner = self.inner.lock().expect("im_runtime mutex");
        inner.users.get(user_id).and_then(|u| {
            u.dd_session_webhook
                .as_ref()
                .filter(|(_, exp)| *exp == 0 || *exp > now + 15)
                .map(|(url, _)| url.clone())
        })
    }

    pub(super) fn get_dd_token(&self, user_id: &str) -> Option<String> {
        let now = now_unix();
        let inner = self.inner.lock().expect("im_runtime mutex");
        inner.users.get(user_id).and_then(|u| {
            u.dd_token
                .as_ref()
                .filter(|t| t.expires_at > now + 120)
                .map(|t| t.token.clone())
        })
    }

    pub(super) fn cache_dd_token(&self, user_id: &str, token: String, expires_in_secs: i64) {
        let mut inner = self.inner.lock().expect("im_runtime mutex");
        let entry = inner.users.entry(user_id.to_owned()).or_default();
        entry.dd_token = Some(CachedToken {
            token,
            expires_at: now_unix() + expires_in_secs.max(60),
        });
    }
}
