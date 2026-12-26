//! Credentials for the agent sessions a run starts: one token per attempt,
//! bound to the run (`TokenBinding::Run`), and the session each was handed
//! to (`run_session_credentials` and `run_token_sessions`).
//!
//! What a token may do comes from its role ([`ToolScope::for_role`]): a Lead
//! calls every tool; a Bot, reviewer or verifier works on its own task and
//! cannot hand work on ([`BOT_TOOLS`]). It acts as a run credential while
//! [`bound_task`] holds: its run is live, its attempt has not ended, and its
//! task exists and is still filed under the run (and, for non-Lead roles, has
//! not failed or been cancelled; a live run's Lead keeps its authority across
//! interrupted or errored turns).
//!
//! Lifetime:
//! - For ordinary local sessions (not peer-isolated via `task_scoped_sessions`
//!   or `runtime_block`), ending an attempt ([`revoke_attempt`]) or finishing a
//!   run ([`revoke_run`], or dynamic sync on `/mcp` via
//!   [`sync_session_run_token`]) downgrades any warm session's token in place
//!   to `TokenBinding::Runtime { agent_id }` (releasing finished Lead tasks
//!   back to the shared key) instead of revoking it into `403 invalid_token`,
//!   and reloading the session returns [`RunSession::Released`] so the driver
//!   hands it the ordinary shared credential rather than `NoTools`;
//! - Unrecorded tokens and peer-isolated sessions still fail closed and are
//!   revoked when their authority ends;
//! - Reassigning a warm session (`record` with `token_id: None`, e.g.
//!   `reuse_task_id` or `@NamedBot`) updates its live token binding in place so
//!   calls made before or without a process restart act for the new task;
//! - A deleted agent session revokes every token ever handed to it and deletes
//!   its records ([`session_deleted`]).
//!
//! Task ownership follows a person's session that a run seats as its Lead
//! (`owner_key` changes from the shared `runtime:` key to `run:`): the load
//! that gives it its first Lead token also hands it, in the same
//! transaction, the tasks it asked for under the shared key ([`rotate`]);
//! the load after the run is over hands what it asked for as Lead back to
//! the shared key ([`rotate`], or [`record`] when a later run seats it
//! first). Only the owner moves: work asked for before the run is no part of
//! it, so it gets neither the Lead task as parent nor the run, and a run
//! that ends (`close_run` cancels every open task filed under it) leaves it
//! running. A task is the session's when its end is told to that session
//! (`task_notices`), never by owner key alone.
//!
//! Whether a run is live is told afresh at every use ([`run_liveness`]):
//! `Live` (a phase known to be in progress), `Over` (a finished phase, or
//! the run is gone) or `Unknown` (anything else, or the store cannot say).
//! Only `Live` authorises a token. A session of an `Over` run gets the
//! ordinary credential; one of an `Unknown` run gets no tools.
//!
//! A row of `run_session_credentials` (`token_id`):
//! - NULL: recorded without a token (one that existed before it became a
//!   Lead); its next load in a live run mints one;
//! - a token id: the session's current credential; every load in a live run
//!   replaces it;
//! - `"ended"`: its attempt ended ([`revoke_attempt`]); a row with an empty
//!   `agent_id` marks an attempt that ended before any session was recorded;
//! - `"released"`: its run let go of it ([`revoke_run`]); decided by
//!   liveness alone, so a run that comes back to life takes it back.

use std::sync::RwLock;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::lineage::Call;
use super::tokens::{AssistantSession, IssuedToken, TokenBinding, NO_EXPIRY};
use crate::orchestration::kernel::types::Role;
use crate::platform::store::sqlite::{Migration, SqliteStore};
use crate::tasks::domain::{
    now_ms, NoticeTarget, PrincipalKind, Task, TaskId, TaskPrincipal, TaskState,
};
use crate::tasks::service::TaskError;
use crate::AppState;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "run_session_credentials",
    steps: &[
        "
CREATE TABLE run_session_credentials(agent_id TEXT NOT NULL, asid TEXT NOT NULL, run_id TEXT NOT NULL,
  task_id TEXT NOT NULL, attempt INTEGER NOT NULL, role TEXT NOT NULL, token_id TEXT,
  created_ms INTEGER NOT NULL, PRIMARY KEY(agent_id, asid));
",
        "
CREATE TABLE run_token_sessions(
  token_id TEXT PRIMARY KEY,
  agent_id TEXT NOT NULL,
  asid TEXT NOT NULL,
  created_ms INTEGER NOT NULL
);
CREATE INDEX run_token_sessions_session ON run_token_sessions(agent_id, asid);
INSERT OR IGNORE INTO run_token_sessions(token_id, agent_id, asid, created_ms)
  SELECT token_id, agent_id, asid, created_ms
  FROM run_session_credentials
  WHERE agent_id != '' AND token_id IS NOT NULL AND token_id NOT IN ('ended', 'released');
",
    ],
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

/// The `token_id` that marks an attempt ended ([`revoke_attempt`]). It
/// names no token (token ids are UUIDs).
const ENDED: &str = "ended";

/// The `token_id` that marks a session its finished run let go of
/// ([`revoke_run`]). It names no token, decides nothing on its own (liveness
/// does), and is cleared by the next load of a live run or by [`record`].
const RELEASED: &str = "released";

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
pub(crate) fn role_text(role: Role) -> String {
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

/// The scope `/mcp` serves a caller bound to `binding` with, given its bound
/// task ([`bound_task`]; `None` when it has none). Every kind of binding is
/// named here. `None`: serve it nothing.
pub(crate) fn scope_for(binding: &TokenBinding, task: Option<&Task>) -> Option<ToolScope> {
    match binding {
        TokenBinding::Task { .. } => task.map(|task| {
            if super::issue::is_task_session(task) {
                ToolScope::TaskSession
            } else {
                ToolScope::All
            }
        }),
        TokenBinding::Run { role, .. } => {
            task?;
            role_of(role).map(ToolScope::for_role)
        }
        TokenBinding::Pane { .. } | TokenBinding::Agent { .. } | TokenBinding::Runtime { .. } => {
            Some(ToolScope::All)
        }
    }
}

/// What a run is to the credentials of its sessions, told afresh at every
/// use and never remembered.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Liveness {
    /// The run exists and its phase is one known to be in progress.
    Live,
    /// The run exists and its phase is one that ends it, or it is gone.
    Over,
    /// The phase is missing, not a string or not known to this build, or
    /// the store could not be read. Never authorised, never released.
    Unknown,
}

/// Whether run `run_id` is live, over, or cannot be told: its phase by
/// [`crate::orchestration::Phase::is_over`]; a phase this build does not
/// know cannot be told.
pub(crate) fn run_liveness(c: &Connection, run_id: &str) -> Liveness {
    let stored = c
        .query_row(
            "SELECT state_json FROM orchestration_runs WHERE id = ?1",
            [run_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional();
    let json = match stored {
        Ok(None) => return Liveness::Over,
        Ok(Some(Some(json))) => json,
        Ok(Some(None)) | Err(_) => return Liveness::Unknown,
    };
    let state = serde_json::from_str::<Value>(&json).ok();
    match state
        .as_ref()
        .and_then(|state| state["mao_phase"].as_str())
        .and_then(crate::orchestration::Phase::named)
    {
        Some(phase) if phase.is_over() => Liveness::Over,
        Some(_) => Liveness::Live,
        None => Liveness::Unknown,
    }
}

/// Whether attempt `attempt` of task `task_id` has ended: the attempts
/// ledger's own answer ([`crate::tasks::attempts::attempt_ended_in`]: an
/// attempt with no row, or whose row ended), or [`revoke_attempt`] marked it.
fn attempt_ended(c: &Connection, task_id: &str, attempt: u32) -> anyhow::Result<bool> {
    if crate::tasks::attempts::attempt_ended_in(c, task_id, attempt)? {
        return Ok(true);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_session_credentials WHERE task_id = ?1 \
           AND attempt = ?2 AND token_id = ?3)",
        params![task_id, attempt, ENDED],
        |row| row.get(0),
    )?)
}

/// The error a run whose state cannot be told ([`Liveness::Unknown`]) gives:
/// the call is refused, and nothing may be revoked or released on it.
const RUN_UNKNOWN: &str = "the run's state cannot be told";

/// Whether run `run_id` is live (`Ok(true)`) or over (`Ok(false)`). A run
/// whose state cannot be told is an error, never an answer.
fn run_is_live(c: &Connection, run_id: &str) -> anyhow::Result<bool> {
    match run_liveness(c, run_id) {
        Liveness::Live => Ok(true),
        Liveness::Over => Ok(false),
        Liveness::Unknown => anyhow::bail!(RUN_UNKNOWN),
    }
}

/// Whether the attempt may hold a token now: its run is live, the attempt
/// has not ended, and its task exists and is filed under the run (and, for
/// non-Lead roles, has not failed or been cancelled; a live run's Lead keeps
/// its authority across interrupted or errored turns). `Err` when the run's
/// state cannot be told.
fn attempt_may_act_for_role(
    c: &Connection,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    role: Role,
) -> anyhow::Result<bool> {
    if !run_is_live(c, run_id)? || attempt_ended(c, task_id, attempt)? {
        return Ok(false);
    }
    let sql = match role {
        Role::Lead => "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND run_id = ?2)",
        Role::Bot | Role::Review | Role::Verify => {
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND run_id = ?2 \
             AND state NOT IN ('failed', 'cancelled'))"
        }
    };
    Ok(c.query_row(sql, params![task_id, run_id], |row| row.get(0))?)
}

/// The task a task-bound or run-bound token acts for, while it may: for a
/// `Task` binding, `issue::task_authority`; for a `Run` binding, see the
/// module docs. `Ok(None)` is final; `Err` proves nothing (a store failure,
/// or a run whose state cannot be told): the call is refused and nothing is
/// revoked or downgraded. Other bindings have no bound task.
pub(crate) async fn bound_task(
    state: &AppState,
    binding: &TokenBinding,
) -> anyhow::Result<Option<Task>> {
    match binding {
        TokenBinding::Task { task_id } => super::issue::task_authority(state, task_id).await,
        TokenBinding::Run {
            run_id,
            task_id,
            attempt,
            role,
            ..
        } => {
            let Some(parsed_role) = role_of(role) else {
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
            if parsed_role != Role::Lead
                && matches!(task.state, TaskState::Cancelled | TaskState::Failed)
            {
                return Ok(None);
            }
            let (run, task_key, attempt) = (run_id.clone(), task_id.clone(), *attempt);
            let acts = state
                .db
                .call(move |c| Ok(run_is_live(c, &run)? && !attempt_ended(c, &task_key, attempt)?))
                .await?;
            Ok(acts.then_some(task))
        }
        TokenBinding::Pane { .. } | TokenBinding::Agent { .. } | TokenBinding::Runtime { .. } => {
            Ok(None)
        }
    }
}

/// Whether session `(agent_id, asid)` was isolated for another computer's
/// peer task and therefore must never fall back to the agent's shared local
/// runtime authority.
fn is_session_peer_isolated(c: &Connection, agent_id: &str, asid: &str) -> anyhow::Result<bool> {
    if super::session_tokens::scoped_session(c, agent_id, asid)? {
        return Ok(true);
    }
    let restricted_remote: bool = c.query_row(
        "SELECT EXISTS( \
           SELECT 1 FROM task_restricted_sessions \
           WHERE agent_id = ?1 AND asid = ?2 AND cleared_ms IS NULL AND reason = 'remote' \
         )",
        params![agent_id, asid],
        |row| row.get(0),
    )?;
    if restricted_remote {
        return Ok(true);
    }
    let peer_task: bool = c.query_row(
        "SELECT EXISTS( \
           SELECT 1 FROM tasks \
           WHERE json_extract(binding, '$.kind') = 'agent_session' \
             AND json_extract(binding, '$.agent_id') = ?1 \
             AND json_extract(binding, '$.asid') = ?2 \
             AND (origin = 'peer' OR json_extract(created_by, '$.kind') = 'gateway') \
         )",
        params![agent_id, asid],
        |row| row.get(0),
    )?;
    Ok(peer_task)
}

/// Whether local session `(agent_id, asid)` may use its agent's ordinary
/// shared runtime authority when it is not actively executing a run attempt:
/// true for every local session except one isolated for a peer computer's
/// task. An unrelated `unattributed` or peer session on the same agent must
/// never cause another local Lead or Bot session's warm credential to be
/// hard-revoked into `403 invalid_token`.
fn local_session_may_use_runtime(
    c: &Connection,
    agent_id: &str,
    asid: &str,
) -> anyhow::Result<bool> {
    if agent_id.is_empty() || asid.is_empty() {
        return Ok(false);
    }
    Ok(!is_session_peer_isolated(c, agent_id, asid)?)
}

/// Re-open a live Shepherd run's Lead attempt when that turn previously ended
/// with `interrupted`, `failed`, or `quota` and no newer open or session-bound
/// attempt has taken over.
fn try_heal_live_lead_attempt_in(
    c: &Connection,
    agent_id: &str,
    asid: &str,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    token_id: Option<&str>,
) -> anyhow::Result<bool> {
    if run_liveness(c, run_id) != Liveness::Live {
        return Ok(false);
    }
    let eligible: bool = c.query_row(
        "SELECT EXISTS( \
           SELECT 1 FROM orchestration_runs r \
           JOIN task_attempts a ON a.task_id = r.task_id AND a.n = ?3 \
           WHERE r.id = ?1 AND r.task_id = ?2 \
             AND a.ended_ms IS NOT NULL \
             AND a.end_reason IN ('interrupted', 'failed', 'quota') \
             AND NOT EXISTS ( \
               SELECT 1 FROM task_attempts newer \
               WHERE newer.task_id = r.task_id \
                 AND newer.n > ?3 \
                 AND (newer.asid IS NOT NULL OR newer.ended_ms IS NULL) \
             ) \
         )",
        params![run_id, task_id, attempt],
        |row| row.get(0),
    )?;
    if !eligible {
        return Ok(false);
    }
    c.execute(
        "UPDATE task_attempts SET ended_ms = NULL, end_reason = NULL, \
         end_requested = NULL WHERE task_id = ?1 AND n = ?2",
        params![task_id, attempt],
    )?;
    c.execute(
        "DELETE FROM run_session_credentials \
         WHERE agent_id = '' AND task_id = ?1 AND attempt = ?2",
        params![task_id, attempt],
    )?;
    match token_id {
        Some(tid) => {
            c.execute(
                "UPDATE run_session_credentials SET token_id = ?3 \
                 WHERE agent_id = ?1 AND asid = ?2",
                params![agent_id, asid, tid],
            )?;
        }
        None => {
            c.execute(
                "UPDATE run_session_credentials SET token_id = NULL \
                 WHERE agent_id = ?1 AND asid = ?2 AND token_id = ?3",
                params![agent_id, asid, ENDED],
            )?;
        }
    }
    Ok(true)
}

/// Re-open a live Shepherd run's Bot attempt when its task was reopened (for
/// example by a verification retry or `tasks.send`) while the attempt row had
/// already recorded `ended_ms`, and no newer attempt has taken over.
fn try_heal_live_bot_attempt_in(
    c: &Connection,
    agent_id: &str,
    asid: &str,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    token_id: Option<&str>,
) -> anyhow::Result<bool> {
    if run_liveness(c, run_id) != Liveness::Live {
        return Ok(false);
    }
    let eligible: bool = c.query_row(
        "SELECT EXISTS( \
           SELECT 1 FROM tasks t \
           JOIN task_attempts a ON a.task_id = t.id AND a.n = ?3 \
           WHERE t.id = ?2 AND t.run_id = ?1 \
             AND t.state NOT IN ('done', 'failed', 'cancelled') \
             AND a.asid = ?4 \
             AND a.ended_ms IS NOT NULL \
             AND NOT EXISTS ( \
               SELECT 1 FROM task_attempts newer \
               WHERE newer.task_id = t.id \
                 AND newer.n > ?3 \
                 AND (newer.asid IS NOT NULL OR newer.ended_ms IS NULL) \
             ) \
         )",
        params![run_id, task_id, attempt, asid],
        |row| row.get(0),
    )?;
    if !eligible {
        return Ok(false);
    }
    c.execute(
        "UPDATE task_attempts SET ended_ms = NULL, end_reason = NULL, \
         end_requested = NULL WHERE task_id = ?1 AND n = ?2",
        params![task_id, attempt],
    )?;
    c.execute(
        "DELETE FROM run_session_credentials \
         WHERE agent_id = '' AND task_id = ?1 AND attempt = ?2",
        params![task_id, attempt],
    )?;
    match token_id {
        Some(tid) => {
            c.execute(
                "UPDATE run_session_credentials SET token_id = ?3 \
                 WHERE agent_id = ?1 AND asid = ?2",
                params![agent_id, asid, tid],
            )?;
        }
        None => {
            c.execute(
                "UPDATE run_session_credentials SET token_id = NULL \
                 WHERE agent_id = ?1 AND asid = ?2 AND token_id = ?3",
                params![agent_id, asid, ENDED],
            )?;
        }
    }
    Ok(true)
}

fn update_token_binding(
    c: &Connection,
    token_id: &str,
    binding: &TokenBinding,
) -> anyhow::Result<bool> {
    let changed = c.execute(
        "UPDATE assistant_tokens SET binding = ?1, owner_key = ?2 \
         WHERE id = ?3 AND revoked_ms IS NULL",
        params![
            serde_json::to_string(binding)?,
            binding.owner_key(),
            token_id
        ],
    )?;
    Ok(changed > 0)
}

fn downgrade_token_to_runtime(
    c: &Connection,
    token_id: &str,
    agent_id: &str,
) -> anyhow::Result<bool> {
    let runtime = TokenBinding::Runtime {
        agent_id: agent_id.to_owned(),
    };
    update_token_binding(c, token_id, &runtime)
}

fn session_of_token_in(c: &Connection, token_id: &str) -> anyhow::Result<Option<(String, String)>> {
    if let Some(found) = c
        .query_row(
            "SELECT agent_id, asid FROM run_token_sessions WHERE token_id = ?1",
            [token_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    {
        return Ok(Some(found));
    }
    Ok(c.query_row(
        "SELECT agent_id, asid FROM run_session_credentials \
         WHERE token_id = ?1 AND agent_id != ''",
        [token_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .optional()?)
}

/// Synchronise a warm process's `TokenBinding::Run` credential with its
/// recorded local session's current state:
/// - if the session was reassigned to a newer active run task (`reuse_task_id`,
///   `@NamedBot`, or a new run in the same conversation), update the token in
///   place to that active `TokenBinding::Run`;
/// - if the run is now `Liveness::Over` or the session's run attempt ended and
///   the session is an ordinary local session (not peer-isolated), release any
///   finished Lead tasks back to the shared key and downgrade the token in
///   place to `TokenBinding::Runtime { agent_id }` so the warm process never
///   receives `403 invalid_token` or `403 task_not_available`;
/// - unrecorded tokens, deleted sessions, peer-isolated sessions, unknown roles
///   and `Liveness::Unknown` runs are left unchanged so `/mcp` refuses them.
pub(crate) async fn sync_session_run_token(
    state: &AppState,
    session: AssistantSession,
) -> AssistantSession {
    sync_session_token_inner(state, session, false).await
}

/// Synchronise an incoming `/mcp` request's credential with its recorded local
/// session, also healing a live Shepherd Lead session whose attempt ended on
/// `interrupted`, `failed`, or `quota` without any newer replacement session
/// taking over when the user continues conversing in that Lead session.
pub(crate) async fn sync_session_token_for_call(
    state: &AppState,
    session: AssistantSession,
) -> AssistantSession {
    sync_session_token_inner(state, session, true).await
}

async fn sync_session_token_inner(
    state: &AppState,
    session: AssistantSession,
    heal_live_lead: bool,
) -> AssistantSession {
    let run_fields = match &session.binding {
        TokenBinding::Run {
            run_id,
            task_id,
            attempt,
            role,
            ..
        } => {
            let Some(parsed_role) = role_of(role) else {
                return session;
            };
            Some((run_id.clone(), task_id.clone(), *attempt, parsed_role))
        }
        TokenBinding::Runtime { .. } if heal_live_lead => None,
        _ => return session,
    };
    let current = session.clone();
    state
        .db
        .call(move |c| {
            let Some((agent_id, asid)) = (match &run_fields {
                Some(_) => session_of_token_in(c, &current.token_id)?,
                None => c
                    .query_row(
                        "SELECT agent_id, asid FROM run_token_sessions WHERE token_id = ?1",
                        [&current.token_id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()?,
            }) else {
                return Ok(current);
            };
            let tx = c.transaction()?;
            let recorded_row = tx
                .query_row(
                    "SELECT run_id, task_id, attempt, role FROM run_session_credentials \
                     WHERE agent_id = ?1 AND asid = ?2",
                    params![agent_id, asid],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, u32>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((cur_run_id, cur_task_id, cur_attempt, cur_role)) = &recorded_row {
                if run_liveness(&tx, cur_run_id) == Liveness::Unknown {
                    return Ok(current);
                }
                if let Some(cur_parsed_role) = role_of(cur_role) {
                    let mut may_act = attempt_may_act_for_role(
                        &tx,
                        cur_run_id,
                        cur_task_id,
                        *cur_attempt,
                        cur_parsed_role,
                    )
                    .unwrap_or(false);
                    if !may_act
                        && heal_live_lead
                        && local_session_may_use_runtime(&tx, &agent_id, &asid)?
                    {
                        let healed = match cur_parsed_role {
                            Role::Lead => try_heal_live_lead_attempt_in(
                                &tx,
                                &agent_id,
                                &asid,
                                cur_run_id,
                                cur_task_id,
                                *cur_attempt,
                                Some(&current.token_id),
                            )?,
                            Role::Bot => try_heal_live_bot_attempt_in(
                                &tx,
                                &agent_id,
                                &asid,
                                cur_run_id,
                                cur_task_id,
                                *cur_attempt,
                                Some(&current.token_id),
                            )?,
                            Role::Review | Role::Verify => false,
                        };
                        if healed {
                            may_act = attempt_may_act_for_role(
                                &tx,
                                cur_run_id,
                                cur_task_id,
                                *cur_attempt,
                                cur_parsed_role,
                            )
                            .unwrap_or(false);
                        }
                    }
                    if may_act {
                        let next_binding = TokenBinding::Run {
                            run_id: cur_run_id.clone(),
                            task_id: cur_task_id.clone(),
                            attempt: *cur_attempt,
                            role: cur_role.clone(),
                            agent_id: agent_id.clone(),
                        };
                        if cur_parsed_role == Role::Lead
                            && matches!(current.binding, TokenBinding::Runtime { .. })
                        {
                            rebind_session_tasks(
                                &tx,
                                &agent_id,
                                &asid,
                                &shared_owner(&agent_id),
                                &assistant(&next_binding),
                            )?;
                        }
                        if next_binding != current.binding {
                            update_token_binding(&tx, &current.token_id, &next_binding)?;
                            tx.commit()?;
                            let mut updated = current;
                            updated.binding = next_binding;
                            return Ok(updated);
                        }
                        tx.commit()?;
                        return Ok(current);
                    }
                }
            }
            let Some((run_id, task_id, attempt, parsed_role)) = run_fields else {
                return Ok(current);
            };
            let liveness = run_liveness(&tx, &run_id);
            if liveness == Liveness::Unknown {
                return Ok(current);
            }
            if attempt_may_act_for_role(&tx, &run_id, &task_id, attempt, parsed_role)
                .unwrap_or(false)
            {
                return Ok(current);
            }
            if !local_session_may_use_runtime(&tx, &agent_id, &asid)? {
                return Ok(current);
            }
            if parsed_role == Role::Lead && liveness == Liveness::Over {
                release_lead_tasks(&tx, &agent_id, &asid, &run_id)?;
            }
            if let Some((cur_run_id, _, _, cur_role)) = &recorded_row {
                if cur_run_id != &run_id
                    && cur_role == &role_text(Role::Lead)
                    && run_liveness(&tx, cur_run_id) == Liveness::Over
                {
                    release_lead_tasks(&tx, &agent_id, &asid, cur_run_id)?;
                }
            }
            downgrade_token_to_runtime(&tx, &current.token_id, &agent_id)?;
            tx.commit()?;
            let mut updated = current;
            updated.binding = TokenBinding::Runtime { agent_id };
            Ok(updated)
        })
        .await
        .unwrap_or(session)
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

/// Store a new token for `binding` (a run binding of `agent`) inside `tx`:
/// only its hash is kept. The token and its id.
fn insert_token(
    tx: &rusqlite::Transaction<'_>,
    binding: &TokenBinding,
    agent: &str,
    now: i64,
) -> anyhow::Result<(String, String)> {
    let token = crate::generate_token();
    let token_id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO assistant_tokens(id, token_hash, binding, owner_key, label, issued_ms, \
         expires_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            token_id,
            crate::hash_token(&token),
            serde_json::to_string(binding)?,
            binding.owner_key(),
            format!("{agent}{LABEL_SUFFIX}"),
            now,
            NO_EXPIRY as i64,
        ],
    )?;
    Ok((token, token_id))
}

/// The owner key a person's session of `agent` delegates under before a
/// run seats it: the shared runtime credential the agent driver hands every
/// such session (`agents::runtime::acp_muqun_mcp_servers`). Not the legacy
/// `agent:` key: work without a parent under it has no local owner root
/// (`Task::forwarding_ancestry`), and handing it to a Lead would give it
/// one.
fn shared_owner(agent: &str) -> TaskPrincipal {
    assistant(&TokenBinding::Runtime {
        agent_id: agent.to_owned(),
    })
}

fn assistant(binding: &TokenBinding) -> TaskPrincipal {
    TaskPrincipal {
        kind: PrincipalKind::Assistant,
        id: binding.owner_key(),
    }
}

/// Hand to `to` the tasks owned by `from` that session `asid` of
/// `agent` asked for: the ones whose end is told to that session
/// (`task_notices`). The owner key alone never selects a task, since every
/// session of an agent shares its runtime key. Parent and run stay as they
/// are: a task the session asked for before a run seated it has neither,
/// and under the Lead's key it ends where the run's Lead task does
/// (`Task::forwarding_ancestry`). Neither `seq` nor `updated_ms` moves, so
/// nothing is told again.
fn rebind_session_tasks(
    c: &Connection,
    agent: &str,
    asid: &str,
    from: &TaskPrincipal,
    to: &TaskPrincipal,
) -> anyhow::Result<()> {
    let target = serde_json::to_string(&NoticeTarget::Session {
        agent_id: agent.to_owned(),
        asid: asid.to_owned(),
    })?;
    c.execute(
        "UPDATE tasks SET created_by = ?1 \
         WHERE created_by = ?2 AND EXISTS(SELECT 1 FROM task_notices \
           WHERE task_notices.task_id = tasks.id AND task_notices.target = ?3)",
        params![
            serde_json::to_string(to)?,
            serde_json::to_string(from)?,
            target
        ],
    )?;
    Ok(())
}

/// Session `asid` of `agent`, the Lead of run `run_id` that is over, is
/// ordinary again: what it asked for as that Lead goes back to the shared
/// runtime key it now calls with, so it can still read and wait on it. Its
/// parent and its run stay: that is where the work was done.
fn release_lead_tasks(c: &Connection, agent: &str, asid: &str, run_id: &str) -> anyhow::Result<()> {
    let lead = assistant(&TokenBinding::Run {
        run_id: run_id.to_owned(),
        task_id: String::new(),
        attempt: 0,
        role: role_text(Role::Lead),
        agent_id: agent.to_owned(),
    });
    rebind_session_tasks(c, agent, asid, &lead, &shared_owner(agent))
}

/// Mint the token for one attempt: the token as issued and the MCP server
/// entry that carries it. Refused, in the same transaction that stores the
/// token, unless the run is live, the attempt has not ended, and `task_id`
/// is filed under `run_id` (`TaskService::assign_run`, or inherited from its
/// parent) and has not failed or been cancelled: call it after the task is
/// filed. Record the session it is handed to with [`record`] as soon as the
/// session exists, before its first prompt.
pub(crate) async fn mint(
    state: &AppState,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    role: Role,
    agent_id: &str,
) -> anyhow::Result<(IssuedToken, Value)> {
    anyhow::ensure!(!agent_id.is_empty(), "a run token names its agent");
    remember_endpoint(state);
    let binding = TokenBinding::Run {
        run_id: run_id.to_owned(),
        task_id: task_id.to_owned(),
        attempt,
        role: role_text(role),
        agent_id: agent_id.to_owned(),
    };
    let label = format!("{agent_id}{LABEL_SUFFIX}");
    let (stored, agent) = (binding.clone(), agent_id.to_owned());
    let (token, token_id) = state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let TokenBinding::Run {
                run_id,
                task_id,
                attempt,
                ..
            } = &stored
            else {
                unreachable!("a run binding was built above");
            };
            anyhow::ensure!(
                attempt_may_act_for_role(&tx, run_id, task_id, *attempt, role)?,
                "the run is not live or the attempt has ended"
            );
            let minted = insert_token(&tx, &stored, &agent, now_ms() as i64)?;
            tx.commit()?;
            Ok(minted)
        })
        .await?;
    let servers = servers(&super::local_url(&state.config.listen), &token);
    let issued = IssuedToken {
        token,
        session: AssistantSession {
            token_id,
            binding,
            label,
            expires_ms: None,
        },
    };
    Ok((issued, servers))
}

/// Record that session `asid` works for the run attempt `binding` (a
/// `TokenBinding::Run`) with token `token_id`, or with none yet (`None`: an
/// existing session that keeps its shared credential until its next load).
/// The session is from now on never given the shared credential while the
/// run is live or cannot be told.
///
/// In one transaction: the token the session held before, if another, and
/// the live tokens of other sessions of the same attempt are revoked; a
/// released mark is cleared. Refused when the run is not live, the attempt
/// has ended or its task may not act, or the token given is not live or is
/// for another binding, or names no agent; the token given is then revoked
/// before it returns. Any other `Err` (a store failure, or a run whose state
/// cannot be told) revokes nothing: the caller revokes the token it minted
/// and does not prompt the session.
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
    let expected = binding.clone();
    let (asid, token_id) = (asid.to_owned(), token_id.map(str::to_owned));
    state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let now = now_ms() as i64;
            let token_fits = match &token_id {
                None => true,
                Some(token_id) => tx
                    .query_row(
                        "SELECT binding FROM assistant_tokens WHERE id = ?1 \
                         AND revoked_ms IS NULL AND expires_ms > ?2",
                        params![token_id, now],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|stored| serde_json::from_str::<TokenBinding>(&stored).ok())
                    .is_some_and(|stored| stored == expected),
            };
            let parsed_role = role_of(&role);
            let may_act = match parsed_role {
                Some(parsed_role) => {
                    attempt_may_act_for_role(&tx, &run_id, &task_id, attempt, parsed_role)?
                }
                None => false,
            };
            if !token_fits || agent_id.is_empty() || !may_act {
                if let Some(token_id) = &token_id {
                    tx.execute(
                        "UPDATE assistant_tokens SET revoked_ms = ?1 WHERE id = ?2 \
                         AND revoked_ms IS NULL",
                        params![now, token_id],
                    )?;
                }
                tx.commit()?;
                tracing::info!(?token_id, %run_id, %task_id, attempt,
                    reason = "record_refused", "rejected run credential binding");
                anyhow::bail!("the run, the attempt or the token cannot be recorded");
            }
            // The session led a run that is over and was never loaded since
            // (which would have released it): what it asked for there goes
            // back to the shared key before this record forgets that run.
            let before: Option<(String, String)> = tx
                .query_row(
                    "SELECT run_id, role FROM run_session_credentials \
                     WHERE agent_id = ?1 AND asid = ?2",
                    params![agent_id, asid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((before, before_role)) = before {
                if before != run_id
                    && before_role == role_text(Role::Lead)
                    && run_liveness(&tx, &before) == Liveness::Over
                {
                    release_lead_tasks(&tx, &agent_id, &asid, &before)?;
                }
            }
            let effective_token_id = match &token_id {
                Some(tid) => Some(tid.clone()),
                None => tx
                    .query_row(
                        "SELECT t.id FROM assistant_tokens t \
                         JOIN run_token_sessions s ON s.token_id = t.id \
                         WHERE s.agent_id = ?1 AND s.asid = ?2 \
                           AND t.revoked_ms IS NULL AND t.expires_ms > ?3 \
                         ORDER BY t.issued_ms DESC LIMIT 1",
                        params![agent_id, asid, now],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?,
            };
            let revoked = tx.execute(
                "UPDATE assistant_tokens SET revoked_ms = ?1 WHERE revoked_ms IS NULL \
                 AND id IS NOT ?6 AND ( \
                   id IN (SELECT token_id FROM run_session_credentials \
                          WHERE (agent_id = ?2 AND asid = ?3) OR (task_id = ?4 AND attempt = ?5)) \
                   OR id IN (SELECT token_id FROM run_token_sessions \
                             WHERE agent_id = ?2 AND asid = ?3) \
                 )",
                params![now, agent_id, asid, task_id, attempt, effective_token_id],
            )?;
            if let (None, Some(keep_tid)) = (&token_id, &effective_token_id) {
                update_token_binding(&tx, keep_tid, &expected)?;
            }
            if let Some(tid) = &effective_token_id {
                tx.execute(
                    "INSERT INTO run_token_sessions(token_id, agent_id, asid, created_ms) \
                     VALUES(?1, ?2, ?3, ?4) \
                     ON CONFLICT(token_id) DO UPDATE SET agent_id = excluded.agent_id, \
                     asid = excluded.asid",
                    params![tid, agent_id, asid, now],
                )?;
            }
            tx.execute(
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
                    effective_token_id,
                    now
                ],
            )?;
            tx.commit()?;
            tracing::info!(%agent_id, %asid, %run_id, %task_id, attempt, ?effective_token_id, revoked,
                reason = "record_session", "recorded run credential binding");
            Ok(())
        })
        .await
}

/// Whether session `asid` of `agent_id` is actively seated in a live run (or
/// one whose state cannot be told) and must not receive the shared runtime
/// credential. A local session whose run is over—or whose run attempt has
/// ended—is ordinary again unless peer isolation applies.
pub(crate) fn recorded(c: &Connection, agent_id: &str, asid: &str) -> anyhow::Result<bool> {
    let row: Option<(String, String, u32, String)> = c
        .query_row(
            "SELECT run_id, task_id, attempt, role FROM run_session_credentials \
             WHERE agent_id = ?1 AND asid = ?2",
            params![agent_id, asid],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((run_id, task_id, attempt, role)) = row else {
        return Ok(false);
    };
    match run_liveness(c, &run_id) {
        Liveness::Over => Ok(false),
        Liveness::Unknown => Ok(true),
        Liveness::Live => {
            let active = match role_of(&role) {
                Some(parsed_role) => {
                    attempt_may_act_for_role(c, &run_id, &task_id, attempt, parsed_role)?
                }
                None => false,
            };
            if active {
                Ok(true)
            } else {
                Ok(!local_session_may_use_runtime(c, agent_id, asid)?)
            }
        }
    }
}

/// The session `(agent_id, asid)` token `token_id` was handed to.
async fn session_of_token(
    state: &AppState,
    token_id: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let token_id = token_id.to_owned();
    state
        .db
        .call(move |c| session_of_token_in(c, &token_id))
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

/// The `(agent_id, asid)` recorded in `run_token_sessions` for `session`'s
/// per-session token, even after a run token has been downgraded to
/// `TokenBinding::Runtime` when its run ended or healed.
pub(crate) async fn recorded_token_session(
    state: &AppState,
    session: &AssistantSession,
) -> Option<(String, String)> {
    if !matches!(
        session.binding,
        TokenBinding::Run { .. } | TokenBinding::Runtime { .. }
    ) {
        return None;
    }
    session_of_token(state, &session.token_id)
        .await
        .ok()
        .flatten()
}

/// The live run tokens a `WHERE` clause over the binding's JSON picks.
const LIVE_RUN_TOKEN: &str = "revoked_ms IS NULL AND json_extract(binding, '$.kind') = 'run'";

/// The `agent_id` of the row that marks an attempt ended when no session of
/// it was recorded; no agent has an empty kind.
const ATTEMPT_MARK_AGENT: &str = "";

/// End `task_id`'s attempt `attempt` for good: downgrade any live token held
/// by a non-isolated local session to ordinary `TokenBinding::Runtime`
/// authority (so warm processes never hit `403 invalid_token`), revoke
/// unrecorded or peer-isolated tokens, mark its recorded sessions ended, and
/// leave a mark for the attempt itself even when no session was recorded yet.
/// From then on [`mint`], [`record`] and every load refuse the ended attempt.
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
            let now = now_ms() as i64;
            let token_ids: Vec<String> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT id FROM assistant_tokens WHERE {LIVE_RUN_TOKEN} \
                     AND json_extract(binding, '$.task_id') = ?1 \
                     AND json_extract(binding, '$.attempt') = ?2"
                ))?;
                let rows = stmt
                    .query_map(params![task_id, attempt], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            let mut revoked = 0usize;
            let mut downgraded = 0usize;
            for tok_id in token_ids {
                if let Some((agent_id, asid)) = session_of_token_in(&tx, &tok_id)? {
                    if local_session_may_use_runtime(&tx, &agent_id, &asid)? {
                        if downgrade_token_to_runtime(&tx, &tok_id, &agent_id)? {
                            downgraded += 1;
                        }
                        continue;
                    }
                }
                revoked += tx.execute(
                    "UPDATE assistant_tokens SET revoked_ms = ?1 \
                     WHERE id = ?2 AND revoked_ms IS NULL",
                    params![now, tok_id],
                )?;
            }
            tx.execute(
                "UPDATE run_session_credentials SET token_id = ?3 \
                 WHERE task_id = ?1 AND attempt = ?2",
                params![task_id, attempt, ENDED],
            )?;
            tx.execute(
                "INSERT INTO run_session_credentials(agent_id, asid, run_id, task_id, attempt, \
                 role, token_id, created_ms) VALUES(?1, ?2, \
                 COALESCE((SELECT run_id FROM tasks WHERE id = ?3), ''), ?3, ?4, '', ?5, ?6) \
                 ON CONFLICT(agent_id, asid) DO NOTHING",
                params![
                    ATTEMPT_MARK_AGENT,
                    format!("attempt:{task_id}:{attempt}"),
                    task_id,
                    attempt,
                    ENDED,
                    now
                ],
            )?;
            tx.commit()?;
            tracing::info!(%task_id, attempt, revoked, downgraded, reason = "attempt_ended",
                "settled run attempt credentials");
            Ok(())
        })
        .await
}

/// The run has finished: release Lead-delegated tasks back to the shared
/// runtime key, downgrade live tokens of non-isolated local sessions to
/// `TokenBinding::Runtime` (revoking any unrecorded or peer-isolated tokens),
/// and mark its sessions released. If the run comes back to life via rework,
/// a session whose attempt has not ended is given a fresh run token at its
/// next load and the mark is cleared. Returns how many tokens were settled.
pub(crate) async fn revoke_run(state: &AppState, run_id: &str) -> anyhow::Result<usize> {
    let run_id = run_id.to_owned();
    state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let now = now_ms() as i64;
            let lead_sessions: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT agent_id, asid FROM run_session_credentials \
                     WHERE run_id = ?1 AND role = ?2 AND agent_id != ''",
                )?;
                let rows = stmt
                    .query_map(params![run_id, role_text(Role::Lead)], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            for (agent_id, asid) in lead_sessions {
                release_lead_tasks(&tx, &agent_id, &asid, &run_id)?;
            }
            let token_ids: Vec<String> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT id FROM assistant_tokens WHERE {LIVE_RUN_TOKEN} \
                     AND json_extract(binding, '$.run_id') = ?1"
                ))?;
                let rows = stmt
                    .query_map([&run_id], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            let mut revoked = 0usize;
            let mut downgraded = 0usize;
            for tok_id in token_ids {
                if let Some((agent_id, asid)) = session_of_token_in(&tx, &tok_id)? {
                    if local_session_may_use_runtime(&tx, &agent_id, &asid)? {
                        if downgrade_token_to_runtime(&tx, &tok_id, &agent_id)? {
                            downgraded += 1;
                        }
                        continue;
                    }
                }
                revoked += tx.execute(
                    "UPDATE assistant_tokens SET revoked_ms = ?1 \
                     WHERE id = ?2 AND revoked_ms IS NULL",
                    params![now, tok_id],
                )?;
            }
            tx.execute(
                "UPDATE run_session_credentials SET token_id = ?2 \
                 WHERE run_id = ?1 AND token_id IS NOT ?3",
                params![run_id, RELEASED, ENDED],
            )?;
            tx.commit()?;
            tracing::info!(%run_id, revoked, downgraded, reason = "run_ended",
                "settled run credentials");
            Ok(revoked + downgraded)
        })
        .await
}

/// Whether session `asid` of `agent_id` has a run credential record that is
/// now inactive (`Liveness::Over` or an ended attempt of a non-isolated local
/// session), so a warm process can refresh back to the shared runtime entry.
pub(crate) async fn session_released(db: &SqliteStore, agent_id: &str, asid: &str) -> bool {
    let (agent, asid) = (agent_id.to_owned(), asid.to_owned());
    db.call(move |c| {
        let has_row: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM run_session_credentials \
               WHERE agent_id = ?1 AND asid = ?2)",
            params![agent, asid],
            |row| row.get(0),
        )?;
        Ok(has_row && !recorded(c, &agent, &asid)?)
    })
    .await
    .unwrap_or(false)
}

/// Release a reused local session from a previous non-Lead or finished-run
/// seat when it is delegated new work outside any orchestration run
/// (`seat.is_none()`). An active Lead of a live run keeps its Lead seat.
pub(crate) async fn release_reused_ordinary_session(state: &AppState, agent_id: &str, asid: &str) {
    let (agent, asid) = (agent_id.to_owned(), asid.to_owned());
    let _ = state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let row: Option<(String, String, u32, String)> = tx
                .query_row(
                    "SELECT run_id, task_id, attempt, role FROM run_session_credentials \
                     WHERE agent_id = ?1 AND asid = ?2",
                    params![agent, asid],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((run_id, task_id, attempt, role)) = row else {
                return Ok(());
            };
            let liveness = run_liveness(&tx, &run_id);
            if liveness == Liveness::Unknown || !local_session_may_use_runtime(&tx, &agent, &asid)?
            {
                return Ok(());
            }
            if role == role_text(Role::Lead)
                && liveness == Liveness::Live
                && attempt_may_act_for_role(&tx, &run_id, &task_id, attempt, Role::Lead)?
            {
                return Ok(());
            }
            if role == role_text(Role::Lead) && liveness == Liveness::Over {
                release_lead_tasks(&tx, &agent, &asid, &run_id)?;
            }
            let live_tokens: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT s.token_id FROM run_token_sessions s \
                     JOIN assistant_tokens t ON t.id = s.token_id \
                     WHERE s.agent_id = ?1 AND s.asid = ?2 AND t.revoked_ms IS NULL",
                )?;
                let rows = stmt
                    .query_map(params![agent, asid], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            for tok_id in live_tokens {
                downgrade_token_to_runtime(&tx, &tok_id, &agent)?;
            }
            tx.execute(
                "DELETE FROM run_session_credentials WHERE agent_id = ?1 AND asid = ?2",
                params![agent, asid],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await;
}

/// Best-effort refresh of idle live sessions recorded under a run that just
/// ended, so warm Lead or Bot processes rotate back to the ordinary shared
/// credential instead of sending a revoked run token on their next turn.
pub(crate) async fn refresh_released_run_sessions(state: &AppState, run_id: &str) {
    let key = run_id.to_owned();
    let sessions: Vec<(String, String)> = state
        .db
        .call(move |c| {
            let mut stmt = c.prepare(
                "SELECT agent_id, asid FROM run_session_credentials \
                 WHERE run_id = ?1 AND agent_id != ''",
            )?;
            let rows = stmt
                .query_map([key], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .unwrap_or_default();
    for (agent_id, asid) in sessions {
        let Some(manager) = state.agent_runtime.manager_for_agent(&agent_id).await else {
            continue;
        };
        if !manager.agent().scoped_session_credentials() {
            continue;
        }
        let idle = manager
            .sessions()
            .get_session(&asid)
            .await
            .is_ok_and(|info| {
                !matches!(
                    info.status,
                    crate::agents::domain::AgentSessionStatus::Busy
                        | crate::agents::domain::AgentSessionStatus::Retry
                )
            });
        if idle {
            if let Err(error) = manager.agent().refresh_session_credentials(&asid).await {
                tracing::debug!(%agent_id, %asid, %error, "released run session refresh deferred");
            }
        }
    }
}

/// Agent session `asid` of `agent_id` was deleted: revoke its run tokens and
/// forget its records, in one transaction.
pub(crate) async fn session_deleted(state: &AppState, agent_id: &str, asid: &str) {
    let (agent, asid) = (agent_id.to_owned(), asid.to_owned());
    let done = state
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let revoked = tx.execute(
                "UPDATE assistant_tokens SET revoked_ms = ?3 WHERE revoked_ms IS NULL AND ( \
                   id = (SELECT token_id FROM run_session_credentials \
                         WHERE agent_id = ?1 AND asid = ?2) \
                   OR id IN (SELECT token_id FROM run_token_sessions \
                             WHERE agent_id = ?1 AND asid = ?2) \
                 )",
                params![agent, asid, now_ms() as i64],
            )?;
            tx.execute(
                "DELETE FROM run_token_sessions WHERE agent_id = ?1 AND asid = ?2",
                params![agent, asid],
            )?;
            tx.execute(
                "DELETE FROM run_session_credentials WHERE agent_id = ?1 AND asid = ?2",
                params![agent, asid],
            )?;
            tx.commit()?;
            tracing::info!(%agent, %asid, revoked, reason = "session_deleted",
                "revoked run credentials");
            Ok(())
        })
        .await;
    if let Err(error) = done {
        tracing::warn!(%error, "could not revoke a deleted session's run credential");
    }
}

/// What a session being (re)started is to the run credentials. No `Debug`:
/// [`RunSession::Fresh`] carries a token.
pub(crate) enum RunSession {
    /// Not a run session: the agent driver's ordinary rules apply.
    NotRun,
    /// A session of a run that is over. Drop anything cached for it, then
    /// the ordinary rules apply.
    Released,
    /// A session that may not have tools: its run cannot be told, its
    /// attempt ended or its task may not act, the gateway's address is not
    /// known yet, or the store cannot answer. It gets none, cached or not.
    NoTools,
    /// A session of a live run: its fresh MCP server entry. Nothing is cached.
    Fresh(Value),
}

/// For session `asid` of `agent` being (re)started: see [`RunSession`]. A
/// session of a live run gets a fresh token for its recorded attempt, and
/// the one it held before is revoked, in one transaction.
pub(crate) async fn session_servers(db: &SqliteStore, agent: &str, asid: &str) -> RunSession {
    let url = endpoint();
    let can_mint = url.is_some();
    let (agent, asid) = (agent.to_owned(), asid.to_owned());
    match db.call(move |c| rotate(c, &agent, &asid, can_mint)).await {
        Ok(Rotated::NotRun) => RunSession::NotRun,
        Ok(Rotated::Released) => RunSession::Released,
        Ok(Rotated::NoTools) => RunSession::NoTools,
        Ok(Rotated::Token(token)) => match url {
            Some(url) => RunSession::Fresh(servers(&url, &token)),
            None => RunSession::NoTools,
        },
        Err(error) => {
            tracing::warn!(%error, "could not renew a run session's credential");
            RunSession::NoTools
        }
    }
}

/// For session `asid` of `agent` being (re)started: a fresh token for its
/// recorded attempt and the MCP server entry that carries it, revoking the
/// token it held before. `None` when it is not a session of a live run or
/// may not have tools ([`session_servers`] tells which).
#[cfg(test)]
pub(crate) async fn servers_for_session(
    db: &SqliteStore,
    agent: &str,
    asid: &str,
) -> Option<Value> {
    match session_servers(db, agent, asid).await {
        RunSession::Fresh(servers) => Some(servers),
        RunSession::NotRun | RunSession::Released | RunSession::NoTools => None,
    }
}

enum Rotated {
    NotRun,
    Released,
    NoTools,
    Token(String),
}

/// In one transaction: tell what the session is, and for a session of a live
/// run whose attempt may act (when `can_mint`) mint its next token, revoke
/// the one before and record the new one, which clears a released mark. The
/// token itself is returned once.
fn rotate(c: &mut Connection, agent: &str, asid: &str, can_mint: bool) -> anyhow::Result<Rotated> {
    let tx = c.transaction()?;
    let now = now_ms() as i64;
    let row = tx
        .query_row(
            "SELECT run_id, task_id, attempt, role, token_id FROM run_session_credentials \
             WHERE agent_id = ?1 AND asid = ?2",
            params![agent, asid],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((run_id, task_id, attempt, role, previous)) = row else {
        return Ok(Rotated::NotRun);
    };
    let Some(parsed_role) = role_of(&role) else {
        return Ok(Rotated::NoTools);
    };
    let leads = parsed_role == Role::Lead;
    match run_liveness(&tx, &run_id) {
        Liveness::Over => {
            // It calls with the shared credential from this load on.
            if leads {
                release_lead_tasks(&tx, agent, asid, &run_id)?;
                tx.commit()?;
            }
            return Ok(Rotated::Released);
        }
        Liveness::Unknown => return Ok(Rotated::NoTools),
        Liveness::Live => {}
    }
    if !attempt_may_act_for_role(&tx, &run_id, &task_id, attempt, parsed_role)? {
        if local_session_may_use_runtime(&tx, agent, asid)? {
            return Ok(Rotated::Released);
        }
        return Ok(Rotated::NoTools);
    }
    if !can_mint {
        return Ok(Rotated::NoTools);
    }
    let binding = TokenBinding::Run {
        run_id,
        task_id,
        attempt,
        role,
        agent_id: agent.to_owned(),
    };
    if leads {
        // A person's session seated as Lead delegated under the shared key
        // until this load; from now on it calls as the run's Lead. What it
        // asked for moves with it, in the transaction that gives it the new
        // key, so one of the two keys always owns that work. It is not
        // filed under the Lead task or the run: the run did not ask for it,
        // and its end must not cancel it.
        rebind_session_tasks(&tx, agent, asid, &shared_owner(agent), &assistant(&binding))?;
    }
    let (token, token_id) = insert_token(&tx, &binding, agent, now)?;
    tx.execute(
        "UPDATE assistant_tokens SET revoked_ms = ?1 \
         WHERE revoked_ms IS NULL AND id != ?5 AND ( \
           id IS ?2 \
           OR id IN (SELECT token_id FROM run_token_sessions WHERE agent_id = ?3 AND asid = ?4) \
         )",
        params![now, previous, agent, asid, token_id],
    )?;
    tx.execute(
        "INSERT INTO run_token_sessions(token_id, agent_id, asid, created_ms) \
         VALUES(?1, ?2, ?3, ?4) \
         ON CONFLICT(token_id) DO UPDATE SET agent_id = excluded.agent_id, asid = excluded.asid",
        params![token_id, agent, asid, now],
    )?;
    tx.execute(
        "UPDATE run_session_credentials SET token_id = ?3 WHERE agent_id = ?1 AND asid = ?2",
        params![agent, asid, token_id],
    )?;
    tx.commit()?;
    tracing::info!(%agent, %asid, ?binding, %token_id, ?previous,
        reason = "session_loaded", "rotated run credential");
    Ok(Rotated::Token(token))
}

/// Repair any live orchestration run's Lead session whose attempt row was
/// prematurely settled when a single chat turn was interrupted, failed, or hit
/// quota without any newer replacement session taking over.
async fn heal_interrupted_live_leads(state: &AppState) {
    let healed = state
        .db
        .call(|c| {
            let tx = c.transaction()?;
            let candidates: Vec<(String, String, String, String, u32)> = {
                let mut stmt = tx.prepare(
                    "SELECT rsc.agent_id, rsc.asid, rsc.run_id, rsc.task_id, rsc.attempt \
                     FROM run_session_credentials rsc \
                     JOIN orchestration_runs r ON r.id = rsc.run_id AND r.task_id = rsc.task_id \
                     JOIN task_attempts a ON a.task_id = rsc.task_id AND a.n = rsc.attempt \
                     WHERE rsc.agent_id != '' AND rsc.role = 'lead' \
                       AND a.ended_ms IS NOT NULL \
                       AND a.end_reason IN ('interrupted', 'failed', 'quota') \
                       AND NOT EXISTS ( \
                         SELECT 1 FROM task_attempts newer \
                         WHERE newer.task_id = rsc.task_id \
                           AND newer.n > rsc.attempt \
                           AND (newer.asid IS NOT NULL OR newer.ended_ms IS NULL) \
                       )",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, u32>(4)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            let mut healed = 0usize;
            for (agent_id, asid, run_id, task_id, attempt) in candidates {
                if try_heal_live_lead_attempt_in(
                    &tx, &agent_id, &asid, &run_id, &task_id, attempt, None,
                )? {
                    healed += 1;
                }
            }
            tx.commit()?;
            Ok(healed)
        })
        .await;
    match healed {
        Ok(0) => {}
        Ok(healed) => {
            tracing::info!(
                healed,
                "restored live Shepherd Lead credentials after turn interruption"
            );
        }
        Err(error) => tracing::warn!(%error, "could not inspect live Shepherd Lead credentials"),
    }
}

/// At startup, before `/mcp` serves: remember the gateway's address for
/// [`servers_for_session`], repair any live Shepherd Lead session whose single
/// turn was previously settled as an ended attempt, and revoke every run token
/// from the previous gateway process whose [`bound_task`] no longer holds or
/// that was never handed to a session. Tokens of recorded, live attempts stay:
/// their sessions keep their right across the restart and get a fresh token
/// when they are loaded again.
pub(crate) async fn after_restart(state: &AppState) {
    remember_endpoint(state);
    heal_interrupted_live_leads(state).await;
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
