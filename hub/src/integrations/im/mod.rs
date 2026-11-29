//! Outbound WebSocket IM integrations (WeCom long-connection + DingTalk Stream + signed webhooks).
mod config;
mod dingtalk;
mod runtime;
mod webhook;
mod wecom;

pub use config::{
    clean_im_text, get_config, parse_bind_command, save_config, SaveDingTalkInput, SaveImInput,
    SaveWeComInput,
};
pub use runtime::{ChannelStatus, DingTalkBotConfig, ImConfig, ImRuntime, WeComBotConfig};
pub use webhook::{maybe_notify, test_webhook};
