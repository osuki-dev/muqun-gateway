//! Moves tasks nobody is waiting on. `tasks.wait` advances a task only while
//! its creator waits; this pass, at startup and every 60 s, settles what
//! finished or vanished meanwhile, through [`TaskService`] so every move is
//! published.
//!
//! - A command whose pane is gone fails ("pane closed"); one whose pane is
//!   there gets one marker read, which completes it (and closes an exit-0
//!   tab) if it has exited. One open a minute whose pane's shell is back in
//!   front with no marker to read has ended unseen: it fails, its exit
//!   unknown ("never dispatched" while still `queued`).
//! - A delegation whose session the agent no longer has fails ("session
//!   gone"); one whose session failed fails with the error line as its
//!   summary; one whose session went idle after the task was created is
//!   done when the agent's last message carries the completion marker,
//!   `waiting` when it carries the blocked marker, and `idle_unconfirmed`
//!   (the last message's line as a hint) otherwise -- except a blocked task,
//!   which stays `waiting`; a paused one whose session runs again is
//!   working (a blocked one, on a turn after the one that said so). A
//!   working one whose session has sat idle a minute, with no idle time and
//!   never seen busy here (an ACP session whose process a restart stopped),
//!   is settled the same way; one reopened without a new prompt after the
//!   agent's own `tasks.complete` goes back to the end it was reopened from.
//! - A finished delegation is reopened by a new user turn only when its
//!   session has run one since (running, or idle since): a row's own time
//!   is no evidence, as a loaded ACP session replays its history stamped now.
//!
//! - A terminal agent's delegation (bound to a pane, recorded by a gateway
//!   that drove pane agents) fails with [`PANE_AGENTS_REMOVED`]: nothing
//!   follows a pane agent any more. Its agent, if still running, is left
//!   alone in its terminal.
//!
//! - A task bound to nothing (the gateway stopped between recording it and
//!   dispatching it) fails ("never dispatched") once it is
//!   [`NEVER_DISPATCHED_AFTER`] old; so does a session delegation left
//!   `dispatching` that long, its session never having run.
//!
//! Everything else is left alone -- including tasks whose terminal backend or
//! agent cannot be asked right now, since unreachable is not gone.
//!
//! Each pass also forgets the tasks that ended more than
//! [`TASK_RETENTION`](super::service::TASK_RETENTION) (30 days) ago, with
//! their events, unless a child of theirs is still open.
//!
//! Between passes, [`spawn_follower`] settles delegations from the agents'
//! own events as they arrive (see [`TaskService::follow`]); the pass catches
//! whatever the follower missed (a lagged channel, a gateway restart).
//!
//! [`TaskService::follow`]: super::service::TaskService::follow

use std::collections::HashMap;
use std::time::Duration;

use super::domain::one_line;
use super::domain::{now_ms, Task, TaskBinding, TaskChange, TaskFilter, TaskKind, TaskState};
use super::run_command::{self, NEVER_DISPATCHED};
use super::same_pane;
use super::service::{
    finished_since, is_running, session_failure, sourced, summary_timeline, turn_end,
    turn_timeline, OPEN_STATES, SUMMARY_CHARS,
};
use crate::agents::domain::{AgentPart, AgentSessionStatus, TimelineRole, ToolCallStatus};
use crate::agents::manager::AgentManager;
use crate::agents::ports::agent::AgentError;
use crate::backend::Pane;
use crate::{terminal_backend, AppState};

const INTERVAL: Duration = Duration::from_secs(60);
/// Why an open delegation to a pane agent fails: this gateway no longer
/// drives agents in terminal panes.
pub(crate) const PANE_AGENTS_REMOVED: &str =
    "this gateway no longer follows agents in terminal panes; the agent, if still running, is left in its terminal";
/// How long a task may stay bound to nothing before it is given up on;
/// dispatching takes seconds.
const NEVER_DISPATCHED_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long a working delegation's session may sit idle, with no idle time
/// to say when its turn ended and never seen busy here, before the turn is
/// taken as over (see [`settle_delegation`]).
const ENDED_UNSEEN_AFTER: Duration = Duration::from_secs(60);
const SOURCE: &str = "task_driver";
/// The store caps a page at 1000.
const PAGE: usize = 1000;
/// How long a mirror cancelled here is still looked at over there each pass:
/// its task there may have missed the cancel (a peer away, a restart here).
const CANCELLED_MIRROR_LOOKBACK: Duration = Duration::from_secs(24 * 60 * 60);

/// Reconcile at once, then every [`INTERVAL`].
pub(crate) fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let moved = reconcile(&state).await;
            if moved > 0 {
                tracing::info!(moved, "settled tasks nobody was waiting on");
            }
            match state.tasks.purge_ended().await {
                Ok(0) => {}
                Ok(purged) => tracing::info!(purged, "forgot tasks that ended long ago"),
                Err(error) => tracing::warn!(%error, "task driver: could not purge old tasks"),
            }
        }
    });
}

/// How many recently ended tasks a sweep looks at.
const INSTRUCTION_SWEEP: usize = 50;

/// When a session task ends, remove its session's task instruction
/// (`mcp::inject::SESSION_INSTRUCTION_KEY`), so a session reused later is not
/// told it runs a task. Read from the ledger, not from memory: a task open
/// across a gateway restart is covered, removal is idempotent, and the
/// recently ended tasks are swept at startup and whenever this falls behind
/// the task events.
pub(crate) fn spawn_instruction_cleanup(state: AppState) {
    let mut events = state.task_events.subscribe();
    let early = state.clone();
    tokio::spawn(async move {
        // The agent managers attach on their own task: the startup sweep
        // waits (up to a minute) for one, else it would find none to ask.
        for _ in 0..30 {
            if early
                .agent_runtime
                .manager_for_agent("opencode")
                .await
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        sweep_task_instructions(&early).await;
    });
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match events.recv().await {
                Ok(super::events::TaskDomainEvent::Updated { task, .. }) => {
                    if task.state.is_terminal() {
                        drop_task_instruction(&state, &task.binding).await;
                    }
                }
                // Only an ended task is deleted; its end already dropped it.
                Ok(super::events::TaskDomainEvent::Deleted { .. }) => {}
                Err(RecvError::Lagged(_)) => sweep_task_instructions(&state).await,
                Err(RecvError::Closed) => return,
            }
        }
    });
}

/// Remove the task instruction from the session an ended task was bound to,
/// where its agent keeps such instructions. A session that already works on
/// a newer task keeps it: the instruction there is that task's (one key per
/// session), set when it was dispatched (`TaskService::open_session`), and
/// removing it would also restart the agent's session under the prompt
/// being sent to it.
pub(crate) async fn drop_task_instruction(state: &AppState, binding: &TaskBinding) {
    let TaskBinding::AgentSession { agent_id, asid } = binding else {
        return;
    };
    if state.tasks.session_has_open_task(asid).await {
        return;
    }
    let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
        return;
    };
    if !manager.agent().takes_session_instructions() {
        return;
    }
    if let Err(error) = manager
        .agent()
        .remove_session_instruction(asid, crate::mcp::inject::SESSION_INSTRUCTION_KEY)
        .await
    {
        tracing::debug!(%error, "the task's session instruction stays");
    }
}

async fn sweep_task_instructions(state: &AppState) {
    let filter = TaskFilter {
        states: Some(vec![
            TaskState::Done,
            TaskState::Failed,
            TaskState::Cancelled,
        ]),
        limit: INSTRUCTION_SWEEP,
        ..Default::default()
    };
    let Ok(ended) = state.tasks.open_tasks(filter).await else {
        return;
    };
    for task in ended {
        drop_task_instruction(state, &task.binding).await;
    }
}

/// Follow the agents' events for the life of the gateway, settling the
/// delegation each one is about.
pub(crate) fn spawn_follower(state: AppState) {
    let mut events = state.agent_runtime.subscribe_events();
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match events.recv().await {
                Ok(event) => {
                    state.tasks.follow(&state, &event).await;
                }
                // The next driver pass settles whatever the skipped events moved.
                Err(RecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, "task follower fell behind");
                }
                Err(RecvError::Closed) => return,
            }
        }
    });
}

/// One pass over the open tasks. Returns how many moved.
pub(crate) async fn reconcile(state: &AppState) -> usize {
    let mut moved = pass(state).await;
    // After the pass: the sweep's agent calls never hold it up. A stop that
    // failed is asked again (a cancelled mirror whose task there is still
    // open is cancelled there), and `restart_on_boot` named resident commands
    // whose pane closed across a host restart are re-launched.
    state.tasks.sweep_attempts(state).await;
    state.tasks.retry_owed_stops(state, |_| true).await;
    moved += state.tasks.recover_resident_commands(state).await;
    moved
}

async fn pass(state: &AppState) -> usize {
    let filter = TaskFilter {
        created_by: None,
        states: Some(OPEN_STATES.to_vec()),
        limit: PAGE,
        ..Default::default()
    };
    let mut tasks = match state.tasks.open_tasks(filter).await {
        Ok(tasks) => tasks,
        Err(error) => {
            tracing::warn!(%error, "task driver: could not list tasks");
            return 0;
        }
    };
    // Finished history must never crowd active tasks out of their driver page.
    if let Ok(ended) = state
        .tasks
        .open_tasks(TaskFilter {
            states: Some(vec![TaskState::Done, TaskState::Failed]),
            limit: PAGE,
            ..Default::default()
        })
        .await
    {
        tasks.extend(ended);
    }
    // Cancelled here: its task over there is cancelled once found open.
    if let Ok(cancelled) = state
        .tasks
        .open_tasks(TaskFilter {
            states: Some(vec![TaskState::Cancelled]),
            any_peer: true,
            updated_since: Some(
                now_ms().saturating_sub(CANCELLED_MIRROR_LOOKBACK.as_millis() as u64),
            ),
            limit: PAGE,
            ..Default::default()
        })
        .await
    {
        tasks.extend(
            cancelled
                .into_iter()
                .filter(|task| !state.tasks.stopped_there(task)),
        );
    }
    // Track the newest dispatched delegation task bound to each agent session
    // (including earlier attempts that later failed over to a different session)
    // so older completed turns are never revived or reopened after a restart.
    let mut latest_by_asid: HashMap<String, (u64, String)> =
        state.tasks.attempt_session_owners().await;
    for task in &tasks {
        if task.kind != TaskKind::Delegation
            || matches!(task.state, TaskState::Queued | TaskState::Dispatching)
        {
            continue;
        }
        if let TaskBinding::AgentSession { asid, .. } = &task.binding {
            let candidate = (task.created_ms, task.id.0.clone());
            latest_by_asid
                .entry(asid.clone())
                .and_modify(|best| {
                    if candidate > *best {
                        *best = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
    }
    // Each session's panes, listed once per pass; `None` when unreachable.
    let mut panes: PaneCache = HashMap::new();
    let mut moved = 0;
    for task in tasks {
        if task.state.is_terminal() {
            if task.kind != TaskKind::Delegation {
                continue;
            }
            match &task.binding {
                TaskBinding::AgentSession { agent_id, asid } => {
                    if latest_by_asid
                        .get(asid)
                        .is_some_and(|(_, latest_id)| latest_id != &task.id.0)
                    {
                        continue;
                    }
                    // Only a session that ran a turn since is read: reading
                    // one loads it, which for an ACP agent starts its process.
                    // For a task that settled before this Gateway booted (with
                    // no queued messages), pre-restart `time_idle` is historical
                    // and must never resurrect the completed task.
                    if let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await {
                        let since_ms = if task.updated_ms < state.tasks.started_ms()
                            && state.tasks.pending_queued_sends(&task.id) == 0
                        {
                            state.tasks.started_ms()
                        } else {
                            task.updated_ms
                        };
                        if !state.tasks.ran_since(&manager, asid, since_ms).await {
                            continue;
                        }
                        let items = manager
                            .agent()
                            .get_timeline(asid, super::service::SUMMARY_ITEMS)
                            .await
                            .unwrap_or_default();
                        moved +=
                            usize::from(state.tasks.reopen_session(state, &task, &items).await);
                    }
                }
                TaskBinding::Pane { .. } => {}
                TaskBinding::Peer { .. } => {
                    moved += usize::from(crate::fleet::mirror::converge(state, &task).await);
                }
                TaskBinding::None => {}
            }
            continue;
        }
        if task.kind == TaskKind::Delegation {
            if let TaskBinding::AgentSession { asid, .. } = &task.binding {
                if latest_by_asid
                    .get(asid)
                    .is_some_and(|(_, latest_id)| latest_id != &task.id.0)
                {
                    moved += usize::from(state.tasks.supersede_task(&task).await);
                    continue;
                }
            }
        }
        let outcome = match &task.binding {
            TaskBinding::Pane {
                session_id,
                pane_id,
                shell_pid,
                ..
            } => match pane_alive(state, &mut panes, session_id, pane_id, *shell_pid).await {
                _ if task.kind == TaskKind::Delegation => {
                    fail(state, &task, PANE_AGENTS_REMOVED).await
                }
                Some(false) => fail(state, &task, "pane closed").await,
                Some(true) => {
                    poll_command(state, &task).await || ended_unreported(state, &task).await
                }
                None => false,
            },
            TaskBinding::AgentSession { agent_id, asid } => {
                settle_delegation(state, &task, agent_id, asid).await
            }
            // Read from its computer when no socket follows it.
            TaskBinding::Peer { .. } => crate::fleet::mirror::converge(state, &task).await,
            TaskBinding::None => {
                older_than(task.created_ms, NEVER_DISPATCHED_AFTER)
                    && fail(state, &task, NEVER_DISPATCHED).await
            }
        };
        moved += usize::from(outcome);
    }
    moved
}

/// Each session's panes, listed once per pass; `None` when unreachable.
type PaneCache = HashMap<String, Option<Vec<Pane>>>;

/// [`same_pane`] on `session_id`'s listing; `None` also when no such session
/// is configured or its backend does not answer.
async fn pane_alive(
    state: &AppState,
    cache: &mut PaneCache,
    session_id: &str,
    pane_id: &str,
    shell_pid: Option<u32>,
) -> Option<bool> {
    if !cache.contains_key(session_id) {
        let listed = match state.config.sessions.iter().find(|s| s.id == session_id) {
            Some(session) => terminal_backend(session).list_panes().await.ok(),
            None => None,
        };
        cache.insert(session_id.to_owned(), listed);
    }
    same_pane(cache.get(session_id)?.as_ref()?, pane_id, shell_pid)
}

/// One marker read of a command's pane. Whether the task moved.
async fn poll_command(state: &AppState, task: &Task) -> bool {
    if task.origin == super::domain::TaskOrigin::Peer {
        super::run_command::follow_peer_command(state, task);
        return false;
    }
    match state.tasks.poll_once(state, task).await {
        Ok(handle) => handle.task.state != task.state,
        Err(error) => {
            tracing::debug!(task = %task.id.0, %error, "task driver: poll failed");
            false
        }
    }
}

async fn settle_delegation(state: &AppState, task: &Task, agent_id: &str, asid: &str) -> bool {
    if state.tasks.is_session_detached(asid)
        && state.tasks.pending_queued_sends(&task.id) == 0
        && !matches!(
            task.state,
            TaskState::Queued | TaskState::Dispatching | TaskState::Working
        )
    {
        return false;
    }
    // By the agent the task names: right after a start, before that agent is
    // attached, there is nobody to ask and nothing is concluded.
    let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
        return false;
    };
    let session = match manager.sessions().get_session(asid).await {
        Ok(session) => session,
        Err(error) if session_gone(&error) => {
            return fail(state, task, &format!("session gone: {error}")).await
        }
        Err(error) => {
            tracing::debug!(task = %task.id.0, %error, "task driver: session read failed");
            return false;
        }
    };
    state.tasks.session_named(asid, &session.title).await;
    if session.status == AgentSessionStatus::Failed {
        let error = session.error.as_ref();
        if let Some(to) = state
            .tasks
            .on_session_end(
                state,
                task,
                asid,
                super::attempts::SessionEnd::Failed(error),
            )
            .await
        {
            return state.tasks.moves(task, &to).await
                && settled(state, task, sourced(to, SOURCE)).await;
        }
        let why = session_failure(Some(&manager), error, asid, task.created_ms).await;
        return fail(state, task, &why).await;
    }
    // A paused task whose session runs again works; a blocked one only on a
    // turn after the one that reported it (`TaskService::settle`).
    let blocked =
        task.state == TaskState::Waiting && state.tasks.blocked_at(&task.id).await.is_some();
    if is_running(session.status) {
        state.tasks.note_busy_seen(asid);
    }
    if is_running(session.status) && (task.state == TaskState::IdleUnconfirmed || blocked) {
        return settled(state, task, change(TaskState::Working)).await;
    }
    let clean_idle = finished_since(&session, task.reopened_ms.unwrap_or(task.created_ms));
    let idle_after_boot = finished_since(&session, state.tasks.started_ms());
    if !clean_idle {
        // A turn that ended where this gateway could not see it go idle: the
        // agent keeps no idle time (an ACP session, whose process a gateway
        // restart stops) and this gateway never saw the session busy. A
        // working task whose session sits idle that long is not working. A
        // session not loaded since the restart says `unknown` rather than
        // idle (a native listing proves no idle state): it runs no turn either.
        let waiting_on_lost_prompt = task.state == TaskState::Waiting
            && !blocked
            && no_pending_interactions(&manager, asid).await;
        let ended_unseen = (task.state == TaskState::Working || waiting_on_lost_prompt)
            && matches!(
                session.status,
                AgentSessionStatus::Idle | AgentSessionStatus::Unknown
            )
            && !state.tasks.is_busy(asid)
            && older_than(task.updated_ms, ENDED_UNSEEN_AFTER);
        if !ended_unseen {
            // Left dispatching by a stop between binding the session and sending
            // its prompt: the session never ran it, and nothing else will move it.
            let never_sent = task.state == TaskState::Dispatching
                && !is_running(session.status)
                && older_than(task.updated_ms, NEVER_DISPATCHED_AFTER);
            return never_sent && fail(state, task, NEVER_DISPATCHED).await;
        }
        if let Some(ended) = unproven_reopen(state, &manager, asid, task).await {
            return moved(state, task, ended).await;
        }
    }
    if state.tasks.on_session_idle(state, task, asid).await {
        return false;
    }
    // Marker first: a turn that ended while the gateway was down is done
    // only if the agent said so.
    let ended = turn_end(&turn_timeline(&manager, asid, task).await);
    if !state.tasks.moves(task, &ended).await {
        return false;
    }
    let source = if !clean_idle
        && !idle_after_boot
        && !state.tasks.saw_busy_since_boot(asid)
        && ended.to == TaskState::IdleUnconfirmed
        && task.updated_ms < state.tasks.started_ms()
    {
        super::service::RESTART_INTERRUPTED
    } else {
        SOURCE
    };
    settled(state, task, sourced(ended, source)).await
}

async fn no_pending_interactions(manager: &AgentManager, asid: &str) -> bool {
    let perms_empty = manager
        .agent()
        .get_pending_permissions(asid)
        .await
        .map(|p| p.is_empty())
        .unwrap_or(true);
    let forms_empty = manager
        .agent()
        .get_pending_forms(asid)
        .await
        .map(|f| f.is_empty())
        .unwrap_or(true);
    perms_empty && forms_empty
}

/// A reopened task whose session shows no prompt after the agent's own
/// `tasks.complete` was never reopened by a new turn (an older gateway took
/// a replayed history for one): it goes back to the end it was reopened
/// from. `None` for any other task.
async fn unproven_reopen(
    state: &AppState,
    manager: &AgentManager,
    asid: &str,
    task: &Task,
) -> Option<TaskChange> {
    task.reopened_ms?;
    let ended = state.tasks.reopened_from(&task.id).await?;
    let items = summary_timeline(manager, asid, task.created_ms).await;
    let prompt = items
        .iter()
        .rposition(|item| item.role == TimelineRole::User);
    let completed = items.iter().rposition(|item| {
        matches!(&item.part, AgentPart::Tool(call)
            if call.status == ToolCallStatus::Completed
                && (call.name.ends_with("tasks_complete") || call.name.ends_with("tasks.complete")))
    })?;
    prompt
        .is_none_or(|prompt| prompt < completed)
        .then(|| TaskChange {
            note: Some("no new turn followed tasks.complete".into()),
            ..change(ended)
        })
}

/// A command left open a while whose pane's shell is back at its prompt:
/// settled by its marker, else failed with its exit unknown
/// ([`run_command::settle_unreported`]).
async fn ended_unreported(state: &AppState, task: &Task) -> bool {
    if !older_than(task.updated_ms, ENDED_UNSEEN_AFTER) {
        return false;
    }
    let front = run_command::shell_in_front(state, task).await;
    run_command::settle_unreported(state, task, front).await
}

/// [`moved`] for a session delegation, which a blocked task may refuse.
async fn settled(state: &AppState, task: &Task, to: TaskChange) -> bool {
    match state.tasks.settle(task, to).await {
        Ok(now) => {
            if matches!(now.state, TaskState::Failed | TaskState::IdleUnconfirmed) {
                state
                    .tasks
                    .ensure_interrupted_handoff_report(state, &now)
                    .await;
            }
            now.seq != task.seq
        }
        Err(error) => {
            tracing::debug!(task = %task.id.0, %error, "task driver: move refused");
            false
        }
    }
}

/// A session the agent says it does not have. OpenCode answers a deleted
/// session with a plain HTTP 404 rather than `SessionNotFound`.
pub(crate) fn session_gone(error: &AgentError) -> bool {
    match error {
        AgentError::SessionNotFound(_) => true,
        AgentError::RequestFailed(message) => message.starts_with("HTTP 404"),
        _ => false,
    }
}

async fn fail(state: &AppState, task: &Task, why: &str) -> bool {
    let failed = TaskChange {
        note: Some(why.to_owned()),
        summary: Some(one_line(why, SUMMARY_CHARS)),
        ..change(TaskState::Failed)
    };
    let did_move = moved(state, task, failed).await;
    if did_move {
        if let Ok(Some(now)) = state.tasks.task(&task.id).await {
            state
                .tasks
                .ensure_interrupted_handoff_report(state, &now)
                .await;
        }
    }
    did_move
}

async fn moved(state: &AppState, task: &Task, to: TaskChange) -> bool {
    match state.tasks.move_to(&task.id, to).await {
        Ok(_) => true,
        // Moved meanwhile (a waiter, a cancel): nothing to do.
        Err(error) => {
            tracing::debug!(task = %task.id.0, %error, "task driver: move refused");
            false
        }
    }
}

/// Whether `since_ms` is more than `age` ago.
fn older_than(since_ms: u64, age: Duration) -> bool {
    now_ms().saturating_sub(since_ms) > age.as_millis() as u64
}

fn change(to: TaskState) -> TaskChange {
    TaskChange {
        to,
        source: SOURCE.into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::domain::{now_ms, PrincipalKind, TaskId, TaskKind, TaskPrincipal};
    use crate::test_support::{fake_session, test_state, FakeAgent, FakePaneListHerdr};
    use serde_json::json;

    #[tokio::test]
    async fn an_ended_task_s_binding_names_the_session_that_loses_its_instruction() {
        // No memory of having set it: the binding says which session, and
        // an agent without such instructions is not asked.
        for (keeps_instructions, removed) in [(true, true), (false, false)] {
            let state = test_state("admin", Vec::new());
            let mut agent = FakeAgent::new("opencode");
            if keeps_instructions {
                agent.mcp = Some(Default::default());
            }
            let calls = agent.calls.clone();
            state.agent_runtime.attach_for_test(agent.manager()).await;
            let binding = TaskBinding::AgentSession {
                agent_id: "opencode".into(),
                asid: "ses_1".into(),
            };
            drop_task_instruction(&state, &binding).await;
            let asked = calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "remove_instruction ses_1 muqun-task");
            assert_eq!(asked, removed, "{keeps_instructions}");
        }
    }

    fn task(binding: TaskBinding, kind: TaskKind) -> Task {
        let now = now_ms();
        Task {
            id: TaskId::new(),
            kind,
            goal: "g".into(),
            cwd: None,
            binding,
            state: TaskState::Queued,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Assistant,
                id: "a".into(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: Default::default(),
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        }
    }

    /// Store `task` and move it to Working.
    async fn working(state: &AppState, task: Task) -> TaskId {
        let id = state.tasks.insert_for_test(&task).await;
        let to = TaskChange {
            to: TaskState::Working,
            source: "test".into(),
            ..Default::default()
        };
        state.tasks.move_to(&id, to).await.unwrap();
        id
    }

    async fn state_of(state: &AppState, id: &TaskId) -> Task {
        state.tasks.get_for_test(id).await
    }

    fn delegation(asid: &str) -> Task {
        let binding = TaskBinding::AgentSession {
            agent_id: "opencode".into(),
            asid: asid.into(),
        };
        task(binding, TaskKind::Delegation)
    }

    /// A delegation an older gateway started in a pane (stored with its
    /// terminal agent) is not followed any more: the next pass fails it with
    /// the reason, once, and the task list still reads it.
    #[tokio::test]
    async fn an_open_pane_agent_delegation_from_an_older_gateway_fails_with_its_reason() {
        let state = test_state("admin", Vec::new());
        let binding = TaskBinding::Pane {
            session_id: "default".into(),
            pane_id: "%3".into(),
            tab_id: Some("@1".into()),
            shell_pid: Some(4242),
            agent_id: Some("claude".into()),
            agent_job: None,
            model: Some("opus".into()),
            variant: None,
            agent_session_id: None,
        };
        let id = working(&state, task(binding, TaskKind::Delegation)).await;

        assert_eq!(reconcile(&state).await, 1);
        let failed = state_of(&state, &id).await;
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(failed.summary.as_deref(), Some(PANE_AGENTS_REMOVED));
        assert_eq!(reconcile(&state).await, 0, "settled once");
        let listed = state.tasks.open_tasks(TaskFilter::default()).await.unwrap();
        assert!(listed
            .iter()
            .any(|task| task.id == id && task.state == TaskState::Failed));
    }

    #[tokio::test]
    async fn a_command_whose_pane_closed_fails() {
        let herdr = FakePaneListHerdr::start(json!([
            { "pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "w1:t1" }
        ]));
        let mut state = test_state("admin", Vec::new());
        state.config.sessions[0].socket_path = herdr.session("default").socket_path;
        let pane = |pane_id: &str| TaskBinding::Pane {
            session_id: "default".into(),
            pane_id: pane_id.into(),
            tab_id: None,
            shell_pid: None,
            agent_id: None,
            agent_job: None,
            model: None,
            variant: None,
            agent_session_id: None,
        };
        let gone = working(&state, task(pane("w1:p7"), TaskKind::Command)).await;
        let unknown_session = TaskBinding::Pane {
            session_id: "elsewhere".into(),
            pane_id: "w1:p7".into(),
            tab_id: None,
            shell_pid: None,
            agent_id: None,
            agent_job: None,
            model: None,
            variant: None,
            agent_session_id: None,
        };
        let unknown = working(&state, task(unknown_session, TaskKind::Command)).await;

        assert_eq!(reconcile(&state).await, 1);
        let failed = state_of(&state, &gone).await;
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(failed.summary.as_deref(), Some("pane closed"));
        let left = state_of(&state, &unknown).await;
        assert_eq!(left.state, TaskState::Working, "cannot tell: untouched");
    }

    #[tokio::test]
    async fn a_command_whose_pane_id_now_runs_another_shell_fails() {
        let herdr = FakePaneListHerdr::start(json!([
            { "pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "w1:t1", "shell_pid": 200 }
        ]));
        let mut state = test_state("admin", Vec::new());
        state.config.sessions[0].socket_path = herdr.session("default").socket_path;
        let pane = |shell_pid: Option<u32>| TaskBinding::Pane {
            session_id: "default".into(),
            pane_id: "w1:p1".into(),
            tab_id: None,
            shell_pid,
            agent_id: None,
            agent_job: None,
            model: None,
            variant: None,
            agent_session_id: None,
        };
        let reused = working(&state, task(pane(Some(100)), TaskKind::Command)).await;
        let same = working(&state, task(pane(Some(200)), TaskKind::Command)).await;
        let unpinned = working(&state, task(pane(None), TaskKind::Command)).await;

        assert_eq!(reconcile(&state).await, 1);
        let failed = state_of(&state, &reused).await;
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(failed.summary.as_deref(), Some("pane closed"));
        assert_eq!(state_of(&state, &same).await.state, TaskState::Working);
        assert_eq!(state_of(&state, &unpinned).await.state, TaskState::Working);
    }

    #[tokio::test]
    async fn a_delegation_whose_session_is_gone_fails_and_one_idle_with_its_marker_is_done() {
        let state = test_state("admin", Vec::new());
        let mut idle = fake_session("ses_idle", 1);
        idle.time_idle = Some(now_ms() + 60_000);
        let busy = {
            let mut busy = fake_session("ses_busy", 1);
            busy.status = crate::agents::domain::AgentSessionStatus::Busy;
            busy
        };
        let reply = crate::agents::domain::TimelineItem {
            id: "p1".into(),
            message_id: "m1".into(),
            role: crate::agents::domain::TimelineRole::Assistant,
            part: crate::agents::domain::AgentPart::Text {
                text: "all green\n\nMUQUN_TASK_DONE: the build is green".into(),
            },
            seq: 1,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        let mut agent = FakeAgent::new("opencode").with_timeline(vec![reply]);
        agent.sessions = vec![idle, busy, fake_session("ses_quiet", 1)];
        agent.http_404 = vec!["ses_404".into()];
        state.agent_runtime.attach_for_test(agent.manager()).await;

        let gone = working(&state, delegation("ses_deleted")).await;
        // OpenCode answers a deleted session with a plain HTTP 404.
        let gone_404 = working(&state, delegation("ses_404")).await;
        let done = working(&state, delegation("ses_idle")).await;
        let running = working(&state, delegation("ses_busy")).await;
        // Left dispatching, its prompt never sent, its session never run:
        // given up on once it is old, not before.
        let dispatching = |age_ms: u64| {
            let mut stuck = delegation("ses_quiet");
            stuck.state = TaskState::Dispatching;
            stuck.updated_ms = now_ms() - age_ms;
            stuck
        };
        let stuck = state
            .tasks
            .insert_for_test(&dispatching(11 * 60 * 1000))
            .await;
        let fresh = state.tasks.insert_for_test(&dispatching(0)).await;

        assert_eq!(reconcile(&state).await, 4);
        let never = state_of(&state, &stuck).await;
        assert_eq!(never.summary.as_deref(), Some("never dispatched"));
        assert_eq!(state_of(&state, &fresh).await.state, TaskState::Dispatching);
        assert_eq!(state_of(&state, &gone_404).await.state, TaskState::Failed);
        let failed = state_of(&state, &gone).await;
        assert_eq!(failed.state, TaskState::Failed);
        let why = failed.summary.unwrap();
        assert!(
            why.starts_with("session gone: "),
            "the agent's own error: {why}"
        );
        let finished = state_of(&state, &done).await;
        assert_eq!(finished.state, TaskState::Done);
        // Marker first, after a restart too: the agent's own summary.
        assert_eq!(finished.summary.as_deref(), Some("the build is green"));
        assert_eq!(state_of(&state, &running).await.state, TaskState::Working);

        // Only "no such session" is gone; a failing or unreachable agent is not.
        for (error, gone) in [
            (AgentError::SessionNotFound("s".into()), true),
            (
                AgentError::RequestFailed("HTTP 404 Not Found: x".into()),
                true,
            ),
            (
                AgentError::RequestFailed("HTTP 500 Internal Server Error: x".into()),
                false,
            ),
            (AgentError::Network("down".into()), false),
        ] {
            assert_eq!(session_gone(&error), gone, "{error:?}");
        }
    }

    /// Make `id` look last moved `ago_ms` ago.
    async fn age(state: &AppState, id: &TaskId, ago_ms: u64) {
        let (id, at) = (id.0.clone(), (now_ms() - ago_ms) as i64);
        state
            .db
            .call(move |db| {
                db.execute(
                    "UPDATE tasks SET updated_ms = ?2 WHERE id = ?1",
                    rusqlite::params![id, at],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    /// After a gateway restart an ACP session is idle with no idle time, and
    /// loading it replays its history stamped now. Nothing stays working
    /// for that, and nothing is reopened by it.
    #[tokio::test]
    async fn after_a_restart_a_delegation_s_quiet_session_settles_it() {
        use crate::agents::domain::{AgentPart, TimelineItem, TimelineRole};
        let row = |id: &str, role: TimelineRole, part: AgentPart| TimelineItem {
            id: id.into(),
            message_id: id.into(),
            role,
            part,
            seq: 0,
            // Replayed: every row stamped with the load's time.
            updated_ms: now_ms(),
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        let text = |text: &str| AgentPart::Text { text: text.into() };
        let complete = AgentPart::Tool(crate::agents::adapters::opencode::mapper::map_tool_call(
            &json!({ "type": "tool", "id": "c", "name": "mcp__muqun__tasks_complete",
                "state": { "status": "completed", "input": { "summary": "fixture done" } } }),
        ));
        let goal = row("u1", TimelineRole::User, text("run the fixture"));
        let answer = row("a1", TimelineRole::Assistant, text("I ran the 25 ticks."));
        let call = row("t1", TimelineRole::Assistant, complete);
        let again = row("u2", TimelineRole::User, text("and once more"));
        let mut agent = FakeAgent::new("opencode");
        agent.sessions = [
            "ses_cut",
            "ses_replayed",
            "ses_asked",
            "ses_fresh",
            "ses_done",
        ]
        .map(|asid| fake_session(asid, 1))
        .into();
        // Never loaded again since the restart: an ACP native listing says
        // `unknown`, not idle, until something opens the session.
        agent.sessions[1].status = crate::agents::domain::AgentSessionStatus::Unknown;
        agent.session_timelines = [
            ("ses_cut", vec![goal.clone(), answer.clone()]),
            (
                "ses_replayed",
                vec![goal.clone(), call.clone(), answer.clone()],
            ),
            (
                "ses_asked",
                vec![goal.clone(), call.clone(), again, answer.clone()],
            ),
            ("ses_done", vec![goal, call, answer]),
        ]
        .into_iter()
        .map(|(asid, items)| (asid.to_owned(), items))
        .collect();
        let state = test_state("admin", Vec::new());
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let done = |summary: &str| TaskChange {
            to: TaskState::Done,
            summary: Some(summary.into()),
            ..Default::default()
        };
        // Working two minutes; `reopened` as an older gateway did on the replay.
        let stale = |asid: &'static str, reopened: bool| {
            let state = state.clone();
            async move {
                let id = working(&state, delegation(asid)).await;
                if reopened {
                    let ended = state
                        .tasks
                        .move_to(&id, done("fixture done"))
                        .await
                        .unwrap();
                    state.tasks.reopen(&ended, now_ms()).await.unwrap();
                }
                age(&state, &id, 2 * 60 * 1000).await;
                id
            }
        };
        // Stopped mid-turn by the restart: paused, its last message the hint.
        let cut = stale("ses_cut", false).await;
        // Reopened by the replay alone, its session dormant since: done
        // again, as the agent said.
        let replayed = stale("ses_replayed", true).await;
        // Reopened by a real prompt after the agent's tasks.complete: paused.
        let asked = stale("ses_asked", true).await;
        // Dispatched a moment ago: its session may not be busy yet.
        let fresh = working(&state, delegation("ses_fresh")).await;
        // Ended, its session idle since before: neither reopened nor read.
        let finished = working(&state, delegation("ses_done")).await;
        state.tasks.move_to(&finished, done("ok")).await.unwrap();

        assert_eq!(reconcile(&state).await, 3);
        let paused = state_of(&state, &cut).await;
        assert_eq!(paused.state, TaskState::IdleUnconfirmed);
        assert_eq!(paused.summary.as_deref(), Some("I ran the 25 ticks."));
        let restored = state_of(&state, &replayed).await;
        assert_eq!(restored.state, TaskState::Done);
        assert_eq!(restored.summary.as_deref(), Some("fixture done"));
        let asked = state_of(&state, &asked).await.state;
        assert_eq!(asked, TaskState::IdleUnconfirmed);
        assert_eq!(state_of(&state, &fresh).await.state, TaskState::Working);
        assert_eq!(state_of(&state, &finished).await.state, TaskState::Done);
    }

    #[tokio::test]
    async fn a_delegation_whose_session_failed_fails_with_the_error_line() {
        let state = test_state("admin", Vec::new());
        let mut failed = fake_session("ses_failed", 1);
        failed.status = crate::agents::domain::AgentSessionStatus::Failed;
        failed.error = Some(crate::agents::domain::AgentErrorInfo {
            retry_after_ms: None,
            name: "ProviderError".into(),
            message: "quota\nexceeded".into(),
            status: None,
        });
        let mut agent = FakeAgent::new("opencode");
        agent.sessions = vec![failed];
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let id = working(&state, delegation("ses_failed")).await;
        let to = TaskChange {
            to: TaskState::IdleUnconfirmed,
            source: "test".into(),
            ..Default::default()
        };
        state.tasks.move_to(&id, to).await.unwrap();

        assert_eq!(reconcile(&state).await, 1);
        let task = state_of(&state, &id).await;
        assert_eq!(task.state, TaskState::Failed);
        assert_eq!(
            task.summary.as_deref(),
            Some("OpenCode's model provider refused the request")
        );
    }

    #[tokio::test]
    async fn a_delegation_to_an_agent_not_attached_is_left_alone() {
        let state = test_state("admin", Vec::new());
        let id = working(&state, delegation("ses_x")).await;
        assert_eq!(reconcile(&state).await, 0);
        assert_eq!(state_of(&state, &id).await.state, TaskState::Working);
    }

    #[tokio::test]
    async fn a_task_bound_to_nothing_fails_once_it_is_old() {
        let state = test_state("admin", Vec::new());
        let mut stale = task(TaskBinding::None, TaskKind::Delegation);
        stale.created_ms = now_ms() - 11 * 60 * 1000;
        let stale = state.tasks.insert_for_test(&stale).await;
        let fresh = state
            .tasks
            .insert_for_test(&task(TaskBinding::None, TaskKind::Delegation))
            .await;

        assert_eq!(reconcile(&state).await, 1);
        let failed = state_of(&state, &stale).await;
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(failed.summary.as_deref(), Some("never dispatched"));
        assert_eq!(state_of(&state, &fresh).await.state, TaskState::Queued);
        // Queued -> Dispatching -> Failed, every step the driver's.
        let events = state.tasks.events_for_test(&stale).await;
        let sources: Vec<&str> = events[1..].iter().map(|e| e.source.as_str()).collect();
        assert_eq!(sources, ["task_driver", "task_driver"]);
    }

    #[tokio::test]
    async fn newer_session_turn_supersedes_older_open_tasks_and_never_reopens_them() {
        let state = test_state("admin", Vec::new());
        let mut busy = fake_session("ses_shared", now_ms() + 10_000);
        busy.status = crate::agents::domain::AgentSessionStatus::Busy;
        let mut agent = FakeAgent::new("opencode");
        agent.sessions = vec![busy];
        agent.session_timelines.insert(
            "ses_shared".into(),
            vec![crate::agents::domain::TimelineItem {
                id: "u-new".into(),
                message_id: "m-new".into(),
                role: crate::agents::domain::TimelineRole::User,
                part: crate::agents::domain::AgentPart::Text {
                    text: "follow-up turn".into(),
                },
                seq: 1,
                updated_ms: now_ms() + 5_000,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
        );
        state.agent_runtime.attach_for_test(agent.manager()).await;

        let now = now_ms();
        let mut t1 = delegation("ses_shared");
        t1.created_ms = now - 30_000;
        let id1 = working(&state, t1).await;
        state
            .tasks
            .move_to(
                &id1,
                TaskChange {
                    to: TaskState::IdleUnconfirmed,
                    source: "test".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let mut t2 = delegation("ses_shared");
        t2.created_ms = now - 20_000;
        let id2 = working(&state, t2).await;
        state
            .tasks
            .move_to(
                &id2,
                TaskChange {
                    to: TaskState::Done,
                    summary: Some("earlier turn done".into()),
                    source: "test".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let mut t3 = delegation("ses_shared");
        t3.created_ms = now - 10_000;
        let id3 = working(&state, t3).await;

        // First reconcile supersedes the older IdleUnconfirmed task (id1) and NEVER
        // reopens the older Done task (id2), leaving only id3 Working!
        assert_eq!(reconcile(&state).await, 1);
        assert_eq!(state_of(&state, &id1).await.state, TaskState::Done);
        assert_eq!(state_of(&state, &id2).await.state, TaskState::Done);
        assert_eq!(state_of(&state, &id3).await.state, TaskState::Working);

        // Subsequent reconcile stays completely stable (0 moves, no zombie resurrection).
        assert_eq!(reconcile(&state).await, 0);
        assert_eq!(state_of(&state, &id1).await.state, TaskState::Done);
        assert_eq!(state_of(&state, &id2).await.state, TaskState::Done);
        assert_eq!(state_of(&state, &id3).await.state, TaskState::Working);
    }

    #[tokio::test]
    async fn reconcile_preserves_run_bot_waiting_on_429_quota_instead_of_marking_failed() {
        let state = test_state("admin", Vec::new());
        let mut failed_429 = fake_session("ses_429_bot", 1);
        failed_429.status = crate::agents::domain::AgentSessionStatus::Failed;
        failed_429.error = Some(crate::agents::domain::AgentErrorInfo {
            retry_after_ms: None,
            name: "APIError".into(),
            message: "OpenCode's model provider refused the request (429)".into(),
            status: None,
        });
        let mut agent = FakeAgent::new("opencode");
        agent.sessions = vec![failed_429];
        state.agent_runtime.attach_for_test(agent.manager()).await;

        // Seed an active orchestration run and seat the Bot task inside it.
        let run_id = "o_test_429_driver_quota";
        let id = working(&state, delegation("ses_429_bot")).await;
        state
            .db
            .call(move |db| {
                let request = serde_json::json!({
                    "client_ref": "driver-429",
                    "goal": "verify 429 quota wait survives reconcile",
                    "cwd": "/work",
                    "coordinator": "opencode",
                    "asid": "lead"
                });
                db.execute(
                    "INSERT OR IGNORE INTO orchestration_runs(id,owner,client_ref,request,created_ms) \
                     VALUES(?1,'admin','driver-429',?2,0)",
                    rusqlite::params![run_id, request.to_string()],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        state.tasks.assign_run(&id, run_id).await.unwrap();

        // Background 60s reconcile runs while session.status == Failed (429):
        // must route through `on_session_end` -> `ended: quota` (`Working`), NEVER `Failed`!
        let _ = reconcile(&state).await;
        let after_first = state_of(&state, &id).await;
        assert_eq!(
            after_first.state,
            TaskState::Working,
            "run Bot hitting 429 must stay open for quota retry/failover, not turn Failed: {after_first:?}"
        );

        // Even a second 60s reconcile pass while waiting on quota backoff keeps it Working!
        assert_eq!(reconcile(&state).await, 0);
        assert_eq!(state_of(&state, &id).await.state, TaskState::Working);
    }

    #[tokio::test]
    async fn reconcile_never_resurrects_older_done_task_after_newer_task_failed_over_to_another_session(
    ) {
        let state = test_state("admin", Vec::new());
        let now = now_ms();
        let mut old_ses = fake_session("ses_noon_shipping", now + 20_000);
        old_ses.time_idle = Some(now + 20_000);
        let new_ses = fake_session("ses_failover_claude", now + 30_000);
        let mut agent = FakeAgent::new("opencode");
        agent.sessions = vec![old_ses, new_ses];
        agent.session_timelines.insert(
            "ses_noon_shipping".into(),
            vec![crate::agents::domain::TimelineItem {
                id: "u-later".into(),
                message_id: "m-later".into(),
                role: crate::agents::domain::TimelineRole::User,
                part: crate::agents::domain::AgentPart::Text {
                    text: "reused turn before quota failover".into(),
                },
                seq: 2,
                updated_ms: now + 15_000,
                ordinal: 1,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
        );
        state.agent_runtime.attach_for_test(agent.manager()).await;

        // Task 1 completed cleanly at noon on `ses_noon_shipping`.
        let mut t1 = delegation("ses_noon_shipping");
        t1.created_ms = now - 60_000;
        let id1 = working(&state, t1).await;
        state
            .tasks
            .move_to(
                &id1,
                TaskChange {
                    to: TaskState::Done,
                    summary: Some("noon merged shipping rework done".into()),
                    source: "tasks_complete".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Task 2 reused `ses_noon_shipping` on attempt #1, then failed over on
        // attempt #2 to `ses_failover_claude` (so its `tasks.binding` moved to
        // `ses_failover_claude`, leaving `ses_noon_shipping` in `task_attempts`).
        let mut t2 = delegation("ses_failover_claude");
        t2.created_ms = now - 10_000;
        let id2 = working(&state, t2).await;
        state
            .tasks
            .move_to(
                &id2,
                TaskChange {
                    to: TaskState::Done,
                    summary: Some("later task done after failover".into()),
                    source: "tasks_complete".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let id2_str = id2.0.clone();
        state
            .db
            .call(move |db| {
                db.execute(
                    "INSERT INTO task_attempts(task_id,n,agent,model,asid,started_ms,ended_ms,end_reason) \
                     VALUES(?1,1,'opencode','nexus-fireworks/auto','ses_noon_shipping',?2,?3,'quota')",
                    rusqlite::params![id2_str, (now - 10_000) as i64, (now - 5_000) as i64],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        assert_eq!(
            state
                .tasks
                .latest_task_id_for_session("ses_noon_shipping")
                .await,
            Some(id2.clone())
        );
        assert_eq!(reconcile(&state).await, 0);
        assert_eq!(state_of(&state, &id1).await.state, TaskState::Done);
        assert_eq!(state_of(&state, &id2).await.state, TaskState::Done);
    }

    #[tokio::test]
    async fn warm_session_finishing_after_boot_without_complete_uses_reconcile_source() {
        let state = test_state("admin", Vec::new());
        let now = now_ms();
        let mut warm = fake_session("warm-opencode", now + 5_000);
        warm.time_idle = Some(now + 5_000);
        let mut agent = FakeAgent::new("opencode");
        agent.sessions = vec![warm];
        agent.session_timelines.insert(
            "warm-opencode".into(),
            vec![crate::agents::domain::TimelineItem {
                id: "a-1".into(),
                message_id: "m-1".into(),
                role: crate::agents::domain::TimelineRole::Assistant,
                part: crate::agents::domain::AgentPart::Text {
                    text: "Finished my edits without calling complete".into(),
                },
                seq: 1,
                updated_ms: now + 5_000,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
        );
        state.agent_runtime.attach_for_test(agent.manager()).await;

        let mut task = delegation("warm-opencode");
        task.created_ms = now - 30_000;
        let id = working(&state, task).await;
        let backdate = (state.tasks.started_ms() - 20_000) as i64;
        let id_str = id.0.clone();
        state
            .db
            .call(move |db| {
                db.execute(
                    "UPDATE tasks SET updated_ms = ?1 WHERE id = ?2",
                    rusqlite::params![backdate, id_str],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        assert_eq!(reconcile(&state).await, 1);
        assert_eq!(
            state_of(&state, &id).await.state,
            TaskState::IdleUnconfirmed
        );
        let events = state.tasks.events_of(&id).await.unwrap();
        let settled_event = events
            .iter()
            .rev()
            .find(|e| e.to == TaskState::IdleUnconfirmed)
            .expect("idle_unconfirmed event");
        assert_eq!(settled_event.source, SOURCE);
    }
}
