//! Credentials for the agent sessions a run starts: one token per attempt,
//! bound to the run (`TokenBinding::Run`), and the session each was handed
//! to. Stubs until the `identity` track.
#![allow(dead_code)]

use serde_json::Value;

use super::tokens::{AssistantSession, IssuedToken};
use crate::orchestration::kernel::types::Role;
use crate::platform::store::sqlite::{Migration, SqliteStore};
use crate::AppState;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "run_session_credentials",
    steps: &["
CREATE TABLE run_session_credentials(agent_id TEXT NOT NULL, asid TEXT NOT NULL, run_id TEXT NOT NULL,
  task_id TEXT NOT NULL, attempt INTEGER NOT NULL, role TEXT NOT NULL, token_id TEXT,
  created_ms INTEGER NOT NULL, PRIMARY KEY(agent_id, asid));
"],
};

/// A `/mcp` caller attributed to a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunCaller {
    pub run_id: String,
    pub task_id: String,
    pub role: Role,
    pub asid: String,
}

/// Which tools a caller may list and call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ToolScope {
    #[default]
    All,
    /// A task-session token: only its own task.
    TaskSession,
    Bot,
}

/// Mint the token for one attempt: the token as issued and the MCP server
/// entry that carries it.
pub(crate) async fn mint(
    _state: &AppState,
    _run_id: &str,
    _task_id: &str,
    _attempt: u32,
    _role: Role,
    _agent_id: &str,
) -> anyhow::Result<(IssuedToken, Value)> {
    Err(anyhow::anyhow!("run credentials are not available yet"))
}

/// Revoke the token of one attempt, if it has one.
pub(crate) async fn revoke_attempt(
    _state: &AppState,
    _task_id: &str,
    _attempt: u32,
) -> anyhow::Result<()> {
    Ok(())
}

/// The MCP server entry recorded for session `asid` of `agent`, if any.
pub(crate) async fn servers_for_session(
    _db: &SqliteStore,
    _agent: &str,
    _asid: &str,
) -> Option<Value> {
    None
}

/// The run `session` calls for; `call` is the calling agent session id,
/// when the host told it.
pub(crate) async fn run_caller(
    _state: &AppState,
    _session: &AssistantSession,
    _call: Option<&str>,
) -> Option<RunCaller> {
    None
}
