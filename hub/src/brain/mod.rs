//! Unified single-brain agent loop (SOUL + MEMORY + Tools + Streaming) & bootstrap API.
mod agent_loop;
mod callback;
mod compact;
mod http;
mod parser;
mod profile;
mod prompt;
mod roles;
mod threads;
mod tools;
mod turn;

pub use callback::{run_task_callback, should_auto_digest, MAX_CALLBACK_DEPTH};
pub use compact::compact_user_context;
pub use http::{
    bootstrap, chat, delete_thread, list_messages, search, update_thread, ChatInput,
    ListMessagesQuery, SearchQuery, UpdateThreadInput,
};
pub use profile::{
    read_compaction_state_sync, read_profile_sync, save_profile, AgentProfile, SaveProfileInput,
};
pub use roles::{
    delete_role, format_role_instruction, get_role_sync, list_roles, list_roles_sync,
    normalize_role_name, save_role, AgentRole,
};
pub use threads::{archive_stale_threads, list_active_threads_sync, list_threads_sync, ThreadView};
pub use turn::{
    run_headless, run_headless_with_thread, run_turn, start_turn, AgentOutput, StartTurnResult,
};

use profile::{update_profile_service, ProfilePatch};
use turn::TurnContext;
