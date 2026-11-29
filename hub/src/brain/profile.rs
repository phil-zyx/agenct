//! Agent profile model, sync readers, avatar normalization, and unified profile write service.
use super::prompt::{DEFAULT_AGENT_NAME, DEFAULT_MEMORY_MD, DEFAULT_SOUL_MD};
use crate::{
    auth::AuthUser,
    config::{now_unix, truncate_bytes},
    db::record_audit,
    invalid, Hub, Result,
};
use axum::{extract::State, Json};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

const DEFAULT_AVATAR_ID: &str = "agenct";

fn normalize_avatar_id(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agenct" | "default" | "默认" => Some("agenct"),
        "buddy" | "muse" | "动态管家" | "状态管家" => Some("buddy"),
        "sakura" | "樱粉" | "樱粉巫女" | "八重神子" => Some("sakura"),
        "violet" | "冷紫" | "冷紫和风" | "雷电将军" => Some("violet"),
        "cheshire" | "柴郡" | "猫耳女仆" => Some("cheshire"),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentProfile {
    pub name: String,
    pub soul_md: String,
    pub memory_md: String,
    pub avatar_id: String,
    pub updated_at: i64,
}

impl Default for AgentProfile {
    fn default() -> Self {
        Self {
            name: DEFAULT_AGENT_NAME.into(),
            soul_md: DEFAULT_SOUL_MD.into(),
            memory_md: DEFAULT_MEMORY_MD.into(),
            avatar_id: DEFAULT_AVATAR_ID.into(),
            updated_at: 0,
        }
    }
}

pub fn read_profile_sync(conn: &Connection, user_id: &str) -> Result<AgentProfile> {
    Ok(conn
        .query_row(
            "SELECT name, soul_md, memory_md, avatar_id, updated_at FROM agent_profiles WHERE user_id = ?1",
            [user_id],
            |r| {
                let raw_avatar: String = r.get(3)?;
                Ok(AgentProfile {
                    name: r.get(0)?,
                    soul_md: r.get(1)?,
                    memory_md: r.get(2)?,
                    avatar_id: normalize_avatar_id(&raw_avatar)
                        .unwrap_or(DEFAULT_AVATAR_ID)
                        .to_owned(),
                    updated_at: r.get(4)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

pub fn read_compaction_state_sync(conn: &Connection, user_id: &str) -> Result<(String, i64)> {
    Ok(conn
        .query_row(
            "SELECT rolling_summary, compacted_msg_id FROM agent_profiles WHERE user_id = ?1",
            [user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or_else(|| (String::new(), 0)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveProfileInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub soul_md: Option<String>,
    #[serde(default)]
    pub memory_md: Option<String>,
    #[serde(default)]
    pub avatar_id: Option<String>,
}

const PROFILE_NAME_MAX_BYTES: usize = 48;
const PROFILE_SOUL_MAX_BYTES: usize = 6000;
const PROFILE_MEMORY_MAX_BYTES: usize = 8000;

#[derive(Default)]
pub(super) struct ProfilePatch {
    pub name: Option<String>,
    pub avatar_id: Option<String>,
    pub soul_md: Option<String>,
    pub memory_md: Option<String>,
    pub memory_append: Option<String>,
}

fn append_memory_bullet(current: &str, raw_item: &str) -> String {
    let trimmed = raw_item.trim();
    if trimmed.is_empty() {
        return current.to_owned();
    }
    let line = if trimmed.starts_with('-') {
        trimmed.to_owned()
    } else {
        format!("- {trimmed}")
    };
    if current.trim() == DEFAULT_MEMORY_MD || current.contains("在这里记录长期偏好") {
        truncate_bytes(&line, PROFILE_MEMORY_MAX_BYTES)
    } else if !current.contains(&line) {
        truncate_bytes(
            &format!("{}\n{line}", current.trim_end()),
            PROFILE_MEMORY_MAX_BYTES,
        )
    } else {
        current.to_owned()
    }
}

pub(super) async fn update_profile_service(
    hub: &Hub,
    user_id: &str,
    patch: ProfilePatch,
    strict: bool,
    audit: Option<(&'static str, &'static str)>,
) -> Result<AgentProfile> {
    let next_avatar = match patch.avatar_id.as_deref() {
        Some(raw) if strict => Some(
            normalize_avatar_id(raw)
                .ok_or_else(|| invalid("invalid avatar_id"))?
                .to_owned(),
        ),
        Some(raw) => normalize_avatar_id(raw).map(str::to_owned),
        None => None,
    };
    let next_name = match patch.name {
        Some(raw) => {
            let trimmed = truncate_bytes(raw.trim(), PROFILE_NAME_MAX_BYTES);
            if trimmed.is_empty() {
                if strict {
                    return Err(invalid("agent name cannot be empty"));
                }
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };
    let next_soul = match patch.soul_md {
        Some(raw) => {
            let trimmed = truncate_bytes(raw.trim(), PROFILE_SOUL_MAX_BYTES);
            if !strict && trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };
    let next_mem = match patch.memory_md {
        Some(raw) => {
            let trimmed = truncate_bytes(raw.trim(), PROFILE_MEMORY_MAX_BYTES);
            if !strict && trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };
    let mem_append = patch
        .memory_append
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let uid = user_id.to_owned();

    let profile = hub
        .db
        .write(move |conn| {
            let mut p = read_profile_sync(conn, &uid)?;
            if let Some(n) = next_name {
                p.name = n;
            }
            if let Some(s) = next_soul {
                p.soul_md = s;
            }
            if let Some(m) = next_mem {
                p.memory_md = m;
            } else if let Some(ref item) = mem_append {
                p.memory_md = append_memory_bullet(&p.memory_md, item);
            }
            if let Some(a) = next_avatar {
                p.avatar_id = a;
            }
            p.updated_at = now_unix();
            conn.execute(
                "INSERT INTO agent_profiles(user_id, name, soul_md, memory_md, avatar_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(user_id) DO UPDATE SET
                   name=excluded.name, soul_md=excluded.soul_md,
                   memory_md=excluded.memory_md, avatar_id=excluded.avatar_id,
                   updated_at=excluded.updated_at",
                params![uid, p.name, p.soul_md, p.memory_md, p.avatar_id, p.updated_at],
            )?;
            if let Some((action, summary)) = audit {
                record_audit(conn, &uid, action, "ok", summary, "")?;
            }
            Ok(p)
        })
        .await?;
    hub.events
        .emit(user_id.to_owned(), "brain", json!({"profile": profile}));
    Ok(profile)
}

pub async fn save_profile(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Json(input): Json<SaveProfileInput>,
) -> Result<Json<AgentProfile>> {
    let profile = update_profile_service(
        &hub,
        &user.id,
        ProfilePatch {
            name: input.name,
            avatar_id: input.avatar_id,
            soul_md: input.soul_md,
            memory_md: input.memory_md,
            memory_append: None,
        },
        true,
        None,
    )
    .await?;
    Ok(Json(profile))
}

#[cfg(test)]
mod tests {
    use super::{append_memory_bullet, normalize_avatar_id, DEFAULT_MEMORY_MD};

    #[test]
    fn normalize_avatar_id_maps_aliases_and_rejects_unknown() {
        assert_eq!(normalize_avatar_id(" Agenct "), Some("agenct"));
        assert_eq!(normalize_avatar_id("默认"), Some("agenct"));
        assert_eq!(normalize_avatar_id("MUSE"), Some("buddy"));
        assert_eq!(normalize_avatar_id("樱粉"), Some("sakura"));
        assert_eq!(normalize_avatar_id("unknown-skin"), None);
    }

    #[test]
    fn append_memory_bullet_replaces_placeholder_and_deduplicates() {
        let first = append_memory_bullet(DEFAULT_MEMORY_MD, "优先输出结论");
        assert_eq!(first, "- 优先输出结论");
        let dup = append_memory_bullet(&first, "- 优先输出结论");
        assert_eq!(dup, "- 优先输出结论");
        let second = append_memory_bullet(&dup, "使用中文");
        assert_eq!(second, "- 优先输出结论\n- 使用中文");
        assert_eq!(append_memory_bullet(&second, "   "), second);
    }
}
