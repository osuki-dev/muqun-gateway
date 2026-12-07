//! Credentials for the agent sessions a run starts: one token per attempt,
//! bound to the run (`TokenBinding::Run`), and the session each was handed
//! to (`run_session_credentials`).
//!
//! What a token may do comes from its role ([`ToolScope::for_role`]): a Lead
//! calls every tool; a Bot, reviewer or verifier works on its own task and
//! cannot hand work on ([`BOT_TOOLS`]). It acts while [`bound_task`] holds:
//! its task exists and is still filed under its run; a Lead's task may be
//! between turns (ended, or reopened by a wake) but not cancelled; any
//! other role's task is open.
//!
//! Lifetime:
//! - an attempt that ends ([`revoke_attempt`]) or a run that finishes
//!   ([`revoke_run`]) revokes its tokens, each by its own id;
//! - a Bot's tokens also go when its task ends (`session_tokens::spawn_revoker`
//!   revokes the `task:` owner), and the token sweep revokes any whose
//!   [`bound_task`] no longer holds;
//! - a gateway restart revokes only what no longer holds or was never handed
//!   to a session ([`after_restart`]); a recorded session gets a fresh token
//!   the next time it is loaded ([`servers_for_session`]), which revokes the
//!   one before.
//!
//! A row of `run_session_credentials` is in one of three states:
//! - `token_id` NULL: the session was recorded without a token (one that
//!   existed before it became a Lead); its next load mints one;
//! - `token_id` names a live token: the session's current credential;
//! - `token_id` names a token that is revoked or gone, or no token at all
//!   (an attempt that ended before its session got one): the attempt ended.
//!   Its session is never given a token again, nor the shared credential
//!   (`session_tokens::session_isolated`), until the run releases it.
#![allow(dead_code)]

use std::sync::RwLock;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::lineage::Call;
use super::tokens::{AssistantSession, IssuedToken, TokenBinding, NO_EXPIRY};
use crate::orchestration::kernel::types::Role;
use crate::platform::store::sqlite::{Migration, SqliteStore};
use crate::tasks::domain::{now_ms, Task, TaskId, TaskState};
use crate::tasks::service::TaskError;
use crate::AppState;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "run_session_credentials",
    steps: &["
CREATE TABLE run_session_credentials(agent_id TEXT NOT NULL, asid TEXT NOT NULL, run_id TEXT NOT NULL,
  task_id TEXT NOT NULL, attempt INTEGER NOT NULL, role TEXT NOT NULL, token_id TEXT,
  created_ms INTEGER NOT NULL, PRIMARY KEY(agent_id, asid));
"],
};

/// The end of a run token's label: `"<agent> (run session)"`. Distinct from
/// a task-session token's, so no label-keyed path takes one for the other.
const LABEL_SUFFIX: &str = " (run session)";

/// What a Bot, reviewer or verifier may call: its own work, never more work
/// for someone else (no delegate, send, wait or cancel).
pub(crate) const BOT_TOOLS: &[&str] = &[
    "exec.run",
    "tasks.read",
    "tasks.complete",
    "skills.read",
    "hub.search_tools",
    "hub.call_tool",
];

/// The gateway's listen address, from which the `/mcp` address run sessions
/// are given is resolved ([`super::local_url`]) when it is needed. Recorded
/// from the config whenever the gateway has it at hand ([`mint`],
/// [`after_restart`]), because the agent driver that reloads a session
/// ([`servers_for_session`]) has only the store.
static LISTEN: RwLock<Option<String>> = RwLock::new(None);

fn remember_endpoint(state: &AppState) {
    if let Ok(mut listen) = LISTEN.write() {
        *listen = Some(state.config.listen.clone());
    }
}

fn endpoint() -> Option<String> {
    let listen = LISTEN.read().ok()?.clone()?;
    Some(super::local_url(&listen))
}

/// The `token_id` of a recorded session whose attempt ended before it was
/// ever given a token: it names no token, so the row reads as ended.
const NO_TOKEN_ENDED: &str = "ended";

/// A `/mcp` caller attributed to a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunCaller {
    pub run_id: String,
    pub task_id: String,
    pub role: Role,
    pub asid: String,
}

/// Which tools a caller may list and call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolScope {
    All,
    /// A task-session token: only its own task.
    TaskSession,
    Bot,
}

impl ToolScope {
    /// The scope of a run token of `role`.
    pub(crate) fn for_role(role: Role) -> Self {
        match role {
            Role::Lead => Self::All,
            Role::Bot | Role::Review | Role::Verify => Self::Bot,
        }
    }

    /// Whether a caller of this scope may see and call the tool `name`
    /// (canonical spelling).
    pub(crate) fn permits(self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::TaskSession => super::session_tokens::ALLOWED_TOOLS.contains(&name),
            Self::Bot => BOT_TOOLS.contains(&name),
        }
    }
}

/// `role` in the spelling a `TokenBinding::Run` stores.
fn role_text(role: Role) -> String {
    serde_json::to_value(role)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The role a `TokenBinding::Run` names; `None` for one this build does not
/// know, which then acts for nothing.
pub(crate) fn role_of(text: &str) -> Option<Role> {
    serde_json::from_value(Value::String(text.to_owned())).ok()
}

/// The scope `/mcp` serves a caller bound to `binding` with, whose bound
/// task is `task` ([`bound_task`]). `None`: serve it nothing.
pub(crate) fn scope_for(binding: &TokenBinding, task: &Task) -> Option<ToolScope> {
    match binding {
        TokenBinding::Task { .. } => Some(if super::issue::is_task_session(task) {
            ToolScope::TaskSession
        } else {
            ToolScope::All
        }),
        TokenBinding::Run { role, .. } => role_of(role).map(ToolScope::for_role),
        TokenBinding::Pane { .. } | TokenBinding::Agent { .. } | TokenBinding::Runtime { .. } => {
            Some(ToolScope::All)
        }
    }
}

/// The task a task-bound or run-bound token acts for, while it may: for a
/// `Task` binding, `issue::task_authority`; for a `Run` binding, see the
/// module docs. `Ok(None)` is final (the token may be revoked); `Err` is a
/// store failure that proves nothing. Other bindings have no bound task.
pub(crate) async fn bound_task(
    state: &AppState,
    binding: &TokenBinding,
) -> anyhow::Result<Option<Task>> {
    match binding {
        TokenBinding::Task { task_id } => super::issue::task_authority(state, task_id).await,
        TokenBinding::Run {
            run_id,
            task_id,
            role,
            ..
        } => {
            let Some(role) = role_of(role) else {
                return Ok(None);
            };
            let id = TaskId(task_id.clone());
            let Some(task) = state.tasks.task(&id).await? else {
                return Ok(None);
            };
            match state.tasks.run_of(&id).await {
                Ok(Some(run)) if run == *run_id => {}
                Ok(_) | Err(TaskError::NotFound) => return Ok(None),
                Err(error) => return Err(anyhow::anyhow!("{error}")),
            }
            let acts = match role {
                Role::Lead => task.state != TaskState::Cancelled,
                Role::Bot | Role::Review | Role::Verify => !task.state.is_terminal(),
            };
            Ok(acts.then_some(task))
        }
        TokenBinding::Pane { .. } | TokenBinding::Agent { .. } | TokenBinding::Runtime { .. } => {
            Ok(None)
        }
    }
}

/// The MCP server entry that carries `token` to `url`.
fn servers(url: &str, token: &str) -> Value {
    json!([{
        "type": "http",
        "name": super::hosts::SERVER_NAME,
        "url": url,
        "headers": [{ "name": "Authorization", "value": format!("Bearer {token}") }],
    }])
}

/// Mint the token for one attempt: the token as issued and the MCP server
/// entry that carries it. Record the session it is handed to with
/// [`record`] as soon as the session exists.
pub(crate) async fn mint(
    state: &AppState,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    role: Role,
    agent_id: &str,
) -> anyhow::Result<(IssuedToken, Value)> {
    remember_endpoint(state);
    let issued = state
        .mcp_tokens
        .issue(
            TokenBinding::Run {
                run_id: run_id.to_owned(),
                task_id: task_id.to_owned(),
                attempt,
                role: role_text(role),
                agent_id: agent_id.to_owned(),
            },
            format!("{agent_id}{LABEL_SUFFIX}"),
            NO_EXPIRY,
        )
        .await?;
    let servers = servers(&super::local_url(&state.config.listen), &issued.token);
    Ok((issued, servers))
}

/// Record that session `asid` works for the run attempt `binding` (a
/// `TokenBinding::Run`) with token `token_id`, or with none yet (`None`: an
/// existing session that keeps its shared credential until its next load).
/// The session is from now on never given the shared credential.
pub(crate) async fn record(
    state: &AppState,
    asid: &str,
    binding: &TokenBinding,
    token_id: Option<&str>,
) -> anyhow::Result<()> {
    let TokenBinding::Run {
        run_id,
        task_id,
        attempt,
        role,
        agent_id,
    } = binding.clone()
    else {
        anyhow::bail!("only a run binding is recorded for a run session");
    };
    let (asid, token_id) = (asid.to_owned(), token_id.map(str::to_owned));
    state
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO run_session_credentials(agent_id, asid, run_id, task_id, attempt, \
                 role, token_id, created_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT(agent_id, asid) DO UPDATE SET run_id = excluded.run_id, \
                 task_id = excluded.task_id, attempt = excluded.attempt, role = excluded.role, \
                 token_id = excluded.token_id, created_ms = excluded.created_ms",
                params![
                    agent_id,
                    asid,
                    run_id,
                    task_id,
                    attempt,
                    role,
                    token_id,
                    now_ms() as i64
                ],
            )?;
            Ok(())
        })
        .await
}

/// Whether session `asid` of `agent_id` was recorded for a run. Such a
/// session never gets the agent's shared credential.
pub(crate) fn recorded(c: &Connection, agent_id: &str, asid: &str) -> anyhow::Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_session_credentials WHERE agent_id = ?1 AND asid = ?2)",
        params![agent_id, asid],
        |row| row.get::<_, bool>(0),
    )?)
}

/// The session `(agent_id, asid)` token `token_id` was handed to.
async fn session_of_token(
    state: &AppState,
    token_id: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let token_id = token_id.to_owned();
    state
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT agent_id, asid FROM run_session_credentials WHERE token_id = ?1",
                [token_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
        })
        .await
}

/// The session a run token's holder is, from the record of whom it was
/// handed to. `None` for any other token, or one not recorded.
pub(crate) async fn caller_session(
    state: &AppState,
    session: &AssistantSession,
) -> Option<(String, String)> {
    if !matches!(session.binding, TokenBinding::Run { .. }) {
        return None;
    }
    session_of_token(state, &session.token_id)
        .await
        .ok()
        .flatten()
}

/// The live run tokens a `WHERE` clause over the binding's JSON picks.
const LIVE_RUN_TOKEN: &str = "revoked_ms IS NULL AND json_extract(binding, '$.kind') = 'run'";

/// End `task_id`'s attempt `attempt`: revoke every live token of it, each by
/// its id (never by owner key, which every attempt of a Lead shares), and
/// mark its recorded sessions ended, in one transaction, so a reload cannot
/// slip a new token in between. The sessions' records stay: they are given
/// neither a run token nor the shared credential again.
pub(crate) async fn revoke_attempt(
    state: &AppState,
    task_id: &str,
    attempt: u32,
) -> anyhow::Result<()> {
    let task_id = task_id.to_owned();
    state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            tx.execute(
                &format!(
                    "UPDATE assistant_tokens SET revoked_ms = ?1 WHERE {LIVE_RUN_TOKEN} \
                     AND json_extract(binding, '$.task_id') = ?2 \
                     AND json_extract(binding, '$.attempt') = ?3"
                ),
                params![now_ms() as i64, task_id, attempt],
            )?;
            tx.execute(
                "UPDATE run_session_credentials SET token_id = ?3 \
                 WHERE task_id = ?1 AND attempt = ?2 AND token_id IS NULL",
                params![task_id, attempt, NO_TOKEN_ENDED],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
}

/// The run has finished: revoke every live token of it, each by its id, and
/// release its sessions (they may be given the shared credential again), in
/// one transaction. How many tokens were revoked.
pub(crate) async fn revoke_run(state: &AppState, run_id: &str) -> anyhow::Result<usize> {
    let run_id = run_id.to_owned();
    state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let revoked = tx.execute(
                &format!(
                    "UPDATE assistant_tokens SET revoked_ms = ?1 WHERE {LIVE_RUN_TOKEN} \
                     AND json_extract(binding, '$.run_id') = ?2"
                ),
                params![now_ms() as i64, run_id],
            )?;
            tx.execute(
                "DELETE FROM run_session_credentials WHERE run_id = ?1",
                [&run_id],
            )?;
            tx.commit()?;
            Ok(revoked)
        })
        .await
}

/// For session `asid` of `agent` being (re)started: a fresh token for its
/// recorded attempt and the MCP server entry that carries it, revoking the
/// token it held before. `None` when the session is not recorded, its
/// attempt has ended, or the gateway's address is not known yet; a recorded
/// session then gets no tools at all (`session_tokens::session_isolated`).
pub(crate) async fn servers_for_session(
    db: &SqliteStore,
    agent: &str,
    asid: &str,
) -> Option<Value> {
    let url = endpoint()?;
    let (agent, asid) = (agent.to_owned(), asid.to_owned());
    let token = db
        .call(move |c| rotate(c, &agent, &asid))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "could not renew a run session's credential");
            None
        })?;
    Some(servers(&url, &token))
}

/// In one transaction: mint the recorded session's next token, revoke the
/// one before, and record the new one. The token itself is returned once.
fn rotate(c: &mut Connection, agent: &str, asid: &str) -> anyhow::Result<Option<String>> {
    let tx = c.transaction()?;
    let now = now_ms() as i64;
    let row = tx
        .query_row(
            "SELECT run_id, task_id, attempt, role, token_id, \
             (token_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM assistant_tokens t \
               WHERE t.id = token_id AND t.revoked_ms IS NULL AND t.expires_ms > ?3)) \
             FROM run_session_credentials WHERE agent_id = ?1 AND asid = ?2",
            params![agent, asid, now],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((run_id, task_id, attempt, role, previous, ended)) = row else {
        return Ok(None);
    };
    if ended {
        return Ok(None);
    }
    let binding = TokenBinding::Run {
        run_id,
        task_id,
        attempt,
        role,
        agent_id: agent.to_owned(),
    };
    let token = crate::generate_token();
    let token_id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO assistant_tokens(id, token_hash, binding, owner_key, label, issued_ms, \
         expires_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            token_id,
            crate::hash_token(&token),
            serde_json::to_string(&binding)?,
            binding.owner_key(),
            format!("{agent}{LABEL_SUFFIX}"),
            now,
            NO_EXPIRY as i64,
        ],
    )?;
    if let Some(previous) = previous {
        tx.execute(
            "UPDATE assistant_tokens SET revoked_ms = ?1 WHERE id = ?2 AND revoked_ms IS NULL",
            params![now, previous],
        )?;
    }
    tx.execute(
        "UPDATE run_session_credentials SET token_id = ?3 WHERE agent_id = ?1 AND asid = ?2",
        params![agent, asid, token_id],
    )?;
    tx.commit()?;
    Ok(Some(token))
}

/// At startup, before `/mcp` serves: remember the gateway's address for
/// [`servers_for_session`], and revoke every run token whose [`bound_task`]
/// no longer holds or that was never handed to a session (minted by a
/// gateway that stopped before it recorded the session). Tokens of
/// recorded, live attempts stay: their sessions keep their right across the
/// restart and get a fresh token when they are loaded again.
pub(crate) async fn after_restart(state: &AppState) {
    remember_endpoint(state);
    let rows = match state.mcp_tokens.list().await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not read the run credentials of the last run");
            return;
        }
    };
    let mut revoked = 0;
    for row in rows {
        if !matches!(row.binding, TokenBinding::Run { .. }) {
            continue;
        }
        // A store error proves nothing: the token stays.
        let gone = matches!(bound_task(state, &row.binding).await, Ok(None))
            || matches!(session_of_token(state, &row.id).await, Ok(None));
        if gone && matches!(state.mcp_tokens.revoke(&row.id).await, Ok(true)) {
            revoked += 1;
        }
    }
    if revoked > 0 {
        tracing::info!(revoked, "revoked run credentials the last run left behind");
    }
}

/// The run `session` calls for through `call`, if any: only a run token
/// recorded for a session answers. Other callers are attributed the way
/// they always were (`lineage::caller_asid`).
pub(crate) async fn run_caller(
    state: &AppState,
    session: &AssistantSession,
    _call: &Call<'_>,
) -> Option<RunCaller> {
    let TokenBinding::Run {
        run_id,
        task_id,
        role,
        ..
    } = &session.binding
    else {
        return None;
    };
    let role = role_of(role)?;
    bound_task(state, &session.binding).await.ok()??;
    let (_, asid) = caller_session(state, session).await?;
    Some(RunCaller {
        run_id: run_id.clone(),
        task_id: task_id.clone(),
        role,
        asid,
    })
}

#[cfg(test)]
#[path = "run_tokens_tests.rs"]
mod tests;
