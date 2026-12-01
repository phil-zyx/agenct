//! Agenct v2 — Minimalist single-stack personal super-agent Hub.
pub mod attachments;
pub mod auth;
pub mod automation;
pub mod brain;
pub mod collab;
pub mod config;
pub mod db;
pub mod events;
pub mod goals;
pub mod integrations;
pub mod llm;
pub mod models;
pub mod nodes;
pub mod projects;
pub mod receipt;
pub mod secrets;

use axum::{
    extract::DefaultBodyLimit,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Debug)]
pub struct Error(pub StatusCode, pub &'static str);
pub type Result<T> = std::result::Result<T, Error>;

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({"error": self.1}))).into_response()
    }
}

impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        eprintln!("[db] sqlite error: {err}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
    }
}

pub fn invalid(msg: &'static str) -> Error {
    Error(StatusCode::BAD_REQUEST, msg)
}

pub fn denied() -> Error {
    Error(StatusCode::NOT_FOUND, "not found")
}

#[derive(Clone)]
pub struct Hub {
    pub config: Arc<config::Config>,
    pub db: db::Db,
    pub llm: llm::LlmClient,
    pub secrets: secrets::SecretCipher,
    pub events: events::EventBus,
    pub http: reqwest::Client,
    /// Hardened client for user-configured outbound targets (custom LLM/vision & IM webhooks).
    pub user_http: reqwest::Client,
    pub oauth_pending: auth::OAuthPendingStore,
    pub local_login_limiter: auth::LocalLoginLimiter,
    pub approval_limiter: collab::ApprovalLimiter,
    pub attachments_dir: PathBuf,
    pub scheduler_notify: Arc<tokio::sync::Notify>,
    pub scheduler: Arc<automation::SchedulerState>,
    pub node_waiters: nodes::NodeWaiters,
    pub im_runtime: integrations::im::ImRuntime,
    gates: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    compacting: Arc<Mutex<HashSet<String>>>,
    pub(crate) goal_drivers: Arc<Mutex<HashMap<String, goals::GoalDriverSlot>>>,
}

impl Hub {
    pub fn open(cfg: config::Config) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let secrets = secrets::SecretCipher::from_raw(cfg.master_key.as_deref())?;
        let db = db::Db::open(&cfg.database_path)?;
        let attachments_dir = if cfg.is_memory_db() {
            std::env::temp_dir().join(format!("agenct-att-{}", uuid::Uuid::new_v4().simple()))
        } else {
            cfg.data_dir.join("attachments")
        };
        let http = reqwest::Client::builder()
            .no_proxy()
            .user_agent("agenct-hub/2.0")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()?;
        let user_http = if cfg.allow_private_outbound {
            http.clone()
        } else {
            reqwest::Client::builder()
                .no_proxy()
                .user_agent("agenct-hub/2.0")
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .dns_resolver(Arc::new(config::PublicDnsResolver))
                .build()?
        };
        let llm = llm::LlmClient::new(cfg.llm.clone(), http.clone());
        if let Some((token, saved)) = db
            .write_blocking(|conn| auth::init_local_login(conn, &cfg))
            .map_err(|e| e.1)?
        {
            eprintln!("============================================================");
            eprintln!("Agenct local login token (shown once): {token}");
            if let Some(path) = saved {
                eprintln!("Also saved to {}", path.display());
            }
            eprintln!("============================================================");
        }

        Ok(Self {
            config: Arc::new(cfg),
            db,
            llm,
            secrets,
            events: events::EventBus::default(),
            http,
            user_http,
            oauth_pending: auth::OAuthPendingStore::default(),
            local_login_limiter: auth::LocalLoginLimiter::default(),
            approval_limiter: collab::ApprovalLimiter::default(),
            attachments_dir,
            scheduler_notify: Arc::new(tokio::sync::Notify::new()),
            scheduler: Arc::new(automation::SchedulerState::default()),
            node_waiters: nodes::NodeWaiters::default(),
            im_runtime: integrations::im::ImRuntime::default(),
            gates: Arc::new(Mutex::new(HashMap::new())),
            compacting: Arc::new(Mutex::new(HashSet::new())),
            goal_drivers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn user_gate(&self, user_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.gates.lock().expect("gates mutex");
        map.entry(user_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn try_begin_compaction(&self, user_id: &str) -> bool {
        let mut set = self.compacting.lock().expect("compacting mutex");
        set.insert(user_id.to_owned())
    }

    pub fn end_compaction(&self, user_id: &str) {
        let mut set = self.compacting.lock().expect("compacting mutex");
        set.remove(user_id);
    }

    pub async fn start_im_workers(&self) {
        self.im_runtime.start_all(self).await;
    }
}

pub fn app(hub: Hub) -> Router {
    let static_dir = std::env::var("AGENCT_WEB_DIR").unwrap_or_else(|_| "hub/web".into());
    Router::new()
        // Health
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({"status": "ok", "version": "2.0"})) }),
        )
        // Auth (GitLab OAuth only)
        .route("/auth/session", get(auth::session))
        .route("/auth/login", get(auth::login))
        .route("/auth/callback", get(auth::callback))
        .route(
            "/identity/v1/auth/oidc/gitlab/callback",
            get(auth::callback),
        )
        .route("/auth/local", post(auth::local_login))
        .route("/auth/logout", post(auth::logout))
        // Core Brain & Realtime Stream
        .route("/api/bootstrap", get(brain::bootstrap))
        .route("/api/messages", get(brain::list_messages))
        .route("/api/search", get(brain::search))
        .route("/api/events", get(events::stream))
        .route("/api/chat", post(brain::chat))
        .route("/api/brain", put(brain::save_profile))
        .route("/api/roles", get(brain::list_roles))
        .route(
            "/api/roles/{name}",
            put(brain::save_role).delete(brain::delete_role),
        )
        .route(
            "/api/threads/{id}",
            put(brain::update_thread).delete(brain::delete_thread),
        )
        // Tasks, Goals & Lightweight Collaboration
        .route("/api/tasks/{id}/action", post(collab::task_action))
        .route("/api/goals", get(goals::list))
        .route("/api/goals/{id}/action", post(goals::goal_action))
        .route("/api/members", get(auth::list_members))
        .route("/api/members/{id}/status", put(auth::set_member_status))
        // Attachments
        .route(
            "/api/attachments",
            post(attachments::upload).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/api/attachments/{id}", get(attachments::download))
        // Unified Execution Nodes (PC & Cloud Runners) & Projects
        .route("/api/projects", get(projects::list).post(projects::upsert))
        .route("/api/projects/{id}", delete(projects::remove))
        .route("/api/nodes", get(nodes::list).post(nodes::create))
        .route("/api/nodes/{id}/token", post(nodes::rotate_token))
        .route("/api/nodes/{id}", put(nodes::update).delete(nodes::remove))
        .route("/node/agenct-node.py", get(nodes::agent_script))
        .route("/node/install.sh", get(nodes::install_sh))
        .route("/node/install.ps1", get(nodes::install_ps1))
        .route("/node/v1/work", get(nodes::work))
        .route("/node/v1/tasks/{id}/lease", post(nodes::renew_lease))
        .route(
            "/node/v1/tasks/{id}/submit",
            post(nodes::submit_result).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        // Automation (Permissions, Rules, Crons)
        .route("/api/automation", get(automation::get_automation))
        .route(
            "/api/automation/permissions",
            put(automation::update_permissions),
        )
        .route("/api/automation/rules", post(automation::create_rule))
        .route(
            "/api/automation/rules/{id}",
            delete(automation::delete_rule),
        )
        .route("/api/automation/crons", post(automation::create_cron))
        .route(
            "/api/automation/crons/{id}",
            delete(automation::delete_cron),
        )
        // Per-user brain / vision model settings
        .route(
            "/api/settings/models",
            get(models::get_settings).put(models::save_settings),
        )
        .route("/api/settings/models/test", post(models::test_settings))
        // Integrations (GitLab & IM)
        .route(
            "/api/integrations/gitlab",
            get(integrations::gitlab::get_config).put(integrations::gitlab::save_config),
        )
        .route(
            "/api/integrations/im",
            get(integrations::im::get_config).put(integrations::im::save_config),
        )
        .route(
            "/api/integrations/im/test",
            post(integrations::im::test_webhook),
        )
        .route("/webhooks/gitlab", post(integrations::gitlab::webhook))
        // Static Web UI
        .fallback_service(tower_http::services::ServeDir::new(static_dir))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            hub.clone(),
            auth::guard,
        ))
        .with_state(hub)
}
