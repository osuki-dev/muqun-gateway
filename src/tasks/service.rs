//! The task use cases: delegate a goal to an agent session, wait for it,
//! read it, cancel it, and run commands through `run_command`.
//!
//! Every change the service records -- its own and `run_command`'s, which
//! write through [`Publishing`] -- is broadcast as a [`TaskDomainEvent`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::time::Instant;

use super::domain::{
    clip, now_ms, one_line, ChildCounts, NoticeTarget, PendingNotice, PrincipalKind, Requested,
    Task, TaskBinding, TaskChange, TaskEvent, TaskFilter, TaskId, TaskKind, TaskOrigin,
    TaskPrincipal, TaskState, REPORTED_STATES,
};
use super::events::TaskDomainEvent;
use super::marker;
use super::ports::{TaskFuture, TaskStore, TaskStoreError};
use super::run_command::{self, RunHandle, RunRequest};
use crate::agents::domain::{
    AgentDomainEvent, AgentErrorInfo, AgentPart, AgentSessionId, AgentSessionInfo,
    AgentSessionStatus, ModelInfo, ModelRef, TimelineItem, TimelineRole, ToolCall,
};
use crate::agents::manager::AgentManager;
use crate::agents::ports::agent::AgentError;
use crate::agents::ports::mirror::SessionMirrorPort;
use crate::agents::runtime::AGENT_PREFERENCE;

use crate::fleet::manifest::is_self;
use crate::fleet::peers::PeerPresence;
use crate::AppState;

/// The longest a `wait` blocks, and the shortest.
const MAX_WAIT: Duration = Duration::from_secs(45);
const MIN_WAIT: Duration = Duration::from_secs(1);
/// The longest `agent_id`, `mode`, `model` or `variant` accepted.
pub(crate) const MAX_NAME_BYTES: usize = 256;
/// Whether `name` is usable as an `agent_id`, `mode`, `model` or `variant`.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= MAX_NAME_BYTES
}
/// The largest goal a delegation takes.
const MAX_GOAL_BYTES: usize = 32 * 1024;
/// Whether `goal` is usable: not blank, at most [`MAX_GOAL_BYTES`].
pub(crate) fn valid_goal(goal: &str) -> bool {
    !goal.trim().is_empty() && goal.len() <= MAX_GOAL_BYTES
}

/// Why a task's working directory was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BadDirectory {
    NotAbsolute,
    Missing,
    NotADirectory,
}

/// `dir` as a task's working directory: absolute, existing, a directory,
/// canonicalized. There is deliberately no other fence: the caller is the
/// same user.
pub(crate) fn task_directory(dir: &str) -> Result<PathBuf, BadDirectory> {
    let path = Path::new(dir);
    if !path.is_absolute() {
        return Err(BadDirectory::NotAbsolute);
    }
    let canonical = path.canonicalize().map_err(|_| BadDirectory::Missing)?;
    canonical
        .is_dir()
        .then_some(canonical)
        .ok_or(BadDirectory::NotADirectory)
}

/// Timeline items read for a summary.
pub(crate) const SUMMARY_ITEMS: usize = 50;
/// A delegation's `summary`: its result as one line of at most this many
/// characters.
pub(crate) const SUMMARY_CHARS: usize = 240;
/// Timeline items read from the agent for a timeline page, and the page size.
const TIMELINE_READ: usize = 200;
const TIMELINE_PAGE: usize = 50;
/// A timeline page's items stop at about this many bytes of JSON, newest
/// kept, so the page fits an MCP result whole.
const TIMELINE_PAGE_BYTES: usize = 12 * 1024;
const SOURCE: &str = "task_service";
/// Event `source` recorded when a task that was `Working` before a Gateway
/// restart settles to `IdleUnconfirmed` because the restart interrupted its turn.
pub(crate) const RESTART_INTERRUPTED: &str = "gateway_restart";
/// The largest completion summary taken (`tasks.complete`, `/complete`),
/// before it is cut to one line of [`SUMMARY_CHARS`].
pub(crate) const MAX_SUMMARY_BYTES: usize = 32 * 1024;
/// How long an ended task (done, failed, cancelled) and its events are kept:
/// long enough to look back on, short of an ever-growing ledger (an
/// `exec.run` summary alone holds up to 8 KiB of output).
pub(crate) const TASK_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// [`TaskError::UnknownVariant`] as a caller reads it, in `locale`.
pub(crate) fn unknown_variant_message(
    locale: crate::i18n::Locale,
    wanted: &str,
    offered: &str,
) -> String {
    crate::i18n::t_slots(
        locale,
        "Unknown variant '{variant}' (the model offers: {offered}).",
        &[("variant", wanted), ("offered", offered)],
    )
}

/// A completion summary as stored: one line of at most [`SUMMARY_CHARS`];
/// `None` when it is blank. Larger than [`MAX_SUMMARY_BYTES`] is refused.
pub(crate) fn summary_line(text: &str) -> Result<Option<String>, TaskError> {
    if text.len() > MAX_SUMMARY_BYTES {
        return Err(TaskError::InvalidSummary);
    }
    let line = one_line(text, SUMMARY_CHARS);
    Ok((!line.is_empty()).then_some(line))
}

/// A task's `progress`: one line of at most this many characters.
pub(crate) const PROGRESS_CHARS: usize = 120;
/// The most often a task's progress alone publishes it, and the most often a
/// session's timeline is read for it.
const PROGRESS_EVERY: Duration = Duration::from_secs(2);

pub(crate) struct TaskService {
    pub(super) store: Arc<dyn TaskStore>,
    events: broadcast::Sender<TaskDomainEvent>,
    machine_id: String,
    /// When each linked computer last answered: a mirror's view says
    /// whether its computer answers (`peer_reachable`, §10.12).
    presence: Arc<PeerPresence>,
    /// When this gateway started ([`TaskService::holds`]).
    started_ms: u64,
    /// Pane delegations a follower is running for (see pane followers).
    following: Mutex<HashSet<TaskId>>,
    /// What each open task is doing now (see [`TaskService::note_progress`]).
    /// Kept in memory: it is live state, gone with the task's end or a restart.
    live: Mutex<Live>,
    /// Stops that answered an error, tried again (see
    /// [`TaskService::retry_owed_stops`]): the task's `seq` when it was owed,
    /// and since when. Kept in memory: a restart forgets them.
    stops_owed: Mutex<HashMap<TaskId, (u64, Instant)>>,
    /// Cancelled mirrors whose task over there was found ended or was
    /// cancelled, at the change (`seq`) they were then: the driver's pass
    /// reads them no more until they change. Kept in memory: after a restart
    /// each is read there once again.
    stopped_there: Mutex<HashSet<(TaskId, u64)>>,
}

/// How many mirrors stopped over there are remembered.
const MAX_STOPPED_THERE: usize = 4096;

/// How many sessions' last prompt by the person are kept.
const MAX_PERSON_PROMPTS: usize = 4096;

type SendReceiptEntry = (
    (TaskPrincipal, String, String),
    u64,
    (TaskView, &'static str),
);

#[derive(Default)]
struct Live {
    lines: HashMap<TaskId, LiveLine>,
    /// The open task each agent session works for, as last looked up: `None`
    /// for a session no open task is bound to (a chat), asked again after
    /// [`UNBOUND_RECHECK`].
    sessions: HashMap<String, (Option<TaskId>, Instant)>,
    /// The name each open session delegation's agent session gave itself,
    /// as last seen (see [`TaskService::session_named`]); kept on the task
    /// when it ends.
    titles: HashMap<TaskId, String>,
    /// The open session delegations whose session the follower saw go idle
    /// since their last `tasks.complete` block (cleared by the block): the
    /// reporting turn ended ([`TaskService::holds`]). Presence, not a time,
    /// so a block and an idle in the same millisecond are still ordered.
    idled: HashSet<TaskId>,
    /// Whether a task is bound to each agent session asked about
    /// ([`TaskService::is_task_session`]); a delegation's session is marked
    /// when it is bound, before its first prompt.
    task_sessions: HashMap<String, bool>,
    /// The agent sessions running a turn now (their last status was busy):
    /// their last line may still be being written ([`super::transcript`]).
    busy: HashSet<String>,
    /// Agent sessions observed running at least once since this Gateway booted.
    seen_busy: HashSet<String>,
    /// Whether the attempts ledger's sweep runs now ([`TaskService::sweep_turn`]).
    sweeping: bool,
    /// The child each open parent last delegated and has not been told the
    /// end of yet: its `progress` while it waits ([`TaskService::progress_of`]).
    waiting_on: HashMap<TaskId, WaitingOn>,
    /// When the person last sent each agent session a prompt through the
    /// prompt route ([`TaskService::person_prompted`]); the gateway's own
    /// messages are never stamped here.
    person_prompts: HashMap<String, u64>,
    /// Bounded recent `(principal, task_id, idempotency_key)` receipts so
    /// retrying a timed-out `tasks.send` returns the prior delivery without
    /// injecting the message into the Bot session a second time.
    send_receipts: VecDeque<SendReceiptEntry>,
    /// Number of `tasks.send(delivery: "queue")` messages accepted while a task
    /// was actively running that have not yet started a follow-up turn, paired
    /// with the timestamp (`ms`) when the earliest pending queued send arrived.
    queued_sends: HashMap<TaskId, (u32, u64)>,
    /// Agent sessions detached from prior delegated/Bot sub-tasks by a direct
    /// interactive user chat prompt (`detach_idle_callback_tasks`), cleared
    /// only when a task explicitly binds or sends to the session again.
    detached_sessions: HashSet<String>,
}

/// A running sweep of the attempts ledger ([`TaskService::sweep_turn`]).
pub(super) struct SweepTurn<'a>(&'a TaskService);

impl Drop for SweepTurn<'_> {
    fn drop(&mut self) {
        let mut live = self
            .0
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        live.sweeping = false;
    }
}

/// A parent's untold delegation: which, to whom, and since when.
struct WaitingOn {
    child: TaskId,
    who: String,
    since_ms: u64,
}

/// One open task's progress.
#[derive(Default)]
struct LiveLine {
    line: String,
    updated_ms: u64,
    /// The line last published, and when.
    published: Option<String>,
    at: Option<Instant>,
    /// A trailing publish is scheduled.
    armed: bool,
}

/// How long a session found bound to no open task is not asked again.
const UNBOUND_RECHECK: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub(crate) struct DelegateRequest {
    pub computer_ids: Vec<String>,
    pub goal: String,
    pub cwd: Option<String>,
    pub agent_id: Option<String>,
    pub mode: Option<String>,
    pub model: Option<String>,
    /// The model's variant (reasoning effort); applied only together with `model`.
    pub variant: Option<String>,
    pub machine: Option<String>,
    /// A short title for the task.
    pub label: Option<String>,
    /// The computers the user named for it (see [`Task::mentions`]).
    pub mentions: Vec<String>,
    /// See [`Task::client_ref`].
    pub client_ref: Option<String>,
    /// The terminal session a terminal agent starts in (a tmux session or
    /// Herdr, by its id in the config); `None`: the first that answers.
    pub session_id: Option<String>,
    /// Files sent with the goal, as the session prompt takes them (uploaded
    /// asset references or file paths on this computer): handed to a
    /// session agent with its first prompt.
    pub attachments: Vec<String>,
    /// Where the task runs when the device said: a native agent session or
    /// a terminal pane. `None`: as the agent kind decides (a session agent's
    /// session, a terminal agent's pane).
    pub delivery: Option<Delivery>,
    /// The work spec a run's Bot was given (`tasks.delegate`): stored with
    /// the task from its first write.
    pub spec: Option<crate::orchestration::kernel::types::WorkSpec>,
}

/// How a delegation is delivered to its agent (`POST /api/tasks` `delivery`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// A native agent session, through the agent's session adapter.
    Session,
    /// A terminal pane the agent is started in.
    Pane,
}

/// Who asked for a task, as a task view shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RequestedBy {
    pub kind: PrincipalKind,
    pub id: String,
    pub name: String,
    /// Another computer's own id, as it paired here: how the phone tells
    /// which of its computers asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TaskView {
    pub task_id: String,
    /// Internal ledger revision, used to acknowledge only the result read.
    #[serde(skip)]
    pub seq: u64,
    pub state: TaskState,
    pub kind: TaskKind,
    /// The delegated goal, or the command line of a command task.
    pub goal: String,
    pub summary: Option<String>,
    pub exit_code: Option<i32>,
    pub binding: TaskBinding,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub reopened_ms: Option<u64>,
    pub reopen_count: u64,
    /// The open task this one was started from, if any.
    pub parent_task_id: Option<String>,
    pub origin: TaskOrigin,
    pub label: Option<String>,
    /// What to call the task: its label, else its agent session's own name,
    /// else its goal's first sentence (see [`marker::title`]). Made when
    /// the view is, so it follows the session's name.
    pub title: String,
    /// The device that opened the task (`origin: device`); otherwise null.
    pub requested_by: Option<RequestedBy>,
    /// The direct children, counted by state when the view is made.
    pub children: ChildCounts,
    /// What an open task is doing now, one line: the agent's current tool
    /// call or the start of its latest message (a session), or the pane's
    /// last prose line (a terminal agent). Absent when nothing is known yet,
    /// and once the task has ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// When this progress line changed, rather than the last ledger transition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_updated_ms: Option<u64>,
    /// A mirror's computer answered within the last two minutes; absent on
    /// every task that is not a mirror (§10.12).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_reachable: Option<bool>,
    /// When a mirror's computer last answered, if it ever did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_last_seen_ms: Option<u64>,
    /// The computers the user named for it; absent when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    /// The requester's reference for it, when it gave one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ref: Option<String>,
    /// A terminal delegation's model and effort: those its launch passed,
    /// else (Codex) its own config's, else `default` (the agent's own).
    /// Absent on every other task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// A mirror's why, for the phone to word (its summary is prose):
    /// `peer_unlinked`, `peer_lost_task` or `peer_not_confirmed` on a failed
    /// one, `peer_unreachable` on an open one. Made when the view is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// How the agent working on a task says it ended (`tasks.complete`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// Finished: the task is `done`.
    #[default]
    Done,
    /// Stopped because it needs the user (a missing file, an unclear
    /// request, a permission it cannot get): the task is `waiting`.
    Blocked,
}

/// Why a task is blocked ([`TaskService::blocked_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Blocked {
    /// When it was recorded.
    pub at_ms: u64,
    /// By the blocked marker (read once the reporting turn had ended), not
    /// by `tasks.complete` (called while it still ran).
    pub by_marker: bool,
}

/// A task as [`TaskService::wait`] leaves it, with a command's
/// output so far.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Waited {
    #[serde(flatten)]
    pub task: TaskView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_tail: Option<String>,
    /// A finished delegation's last assistant message in full; `summary` is
    /// only its first line's worth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadWhat {
    Summary,
    Timeline,
}

#[derive(Debug)]
pub(crate) enum TaskError {
    NotFound,
    /// Someone else's task. Callers outside the gateway are told
    /// [`TaskError::NotFound`]'s answer, so ids cannot be probed.
    NotYours,
    /// `machine` names neither this computer nor a linked one: what was
    /// asked for, and the linked computers' names.
    UnknownMachine {
        wanted: String,
        known: Vec<String>,
    },
    /// The linked computer of that name has not answered lately.
    MachineUnreachable(String),
    /// The linked computer of that name takes no work from other computers.
    DelegationsDisabled(String),
    /// The linked computer of that name no longer knows this one's token.
    PeerUnauthorized(String),
    /// The caller's task came from another computer: it may not hand work
    /// to one in turn (one hop only). The computer it named.
    DelegationLoop(String),
    /// The caller or an ancestor could not be established reliably.
    LineageUnresolved,
    /// A shared provider cannot isolate credentials for restricted work.
    DelegationScopeUnsupported,
    /// The linked computer's Gateway lacks the required capability.
    FeatureUnsupported(String),
    /// The linked computer refused the task with its own error code.
    PeerRefused {
        machine: String,
        code: String,
    },
    AgentUnavailable(String),
    /// `agent_id` is an agent that runs only in a terminal (no session
    /// adapter serves it), or the delivery asked for a terminal pane: this
    /// gateway no longer starts agents in panes.
    PaneAgentsUnsupported(String),
    /// `model` names nothing in the agent's catalog for that directory.
    UnknownModel(String),
    /// `variant` is not one the resolved model lists: the variant asked
    /// for, and the ones it offers, comma-separated.
    UnknownVariant {
        wanted: String,
        offered: String,
    },
    /// No configured terminal session answers, so a command has nowhere to run.
    NoTerminal,
    /// The request named a terminal session this computer has no such id for.
    TerminalUnknown(String),
    /// Attachments sent where they cannot go along: a terminal agent, or
    /// another computer (they are references on this one).
    AttachmentsUnsupported,
    /// An attachment that is no file uploaded to this computer.
    InvalidAttachment(String),
    /// A timeline was asked of a task that has none (a command).
    NoTimeline,
    /// The device confirmed a task that is not its own paused or waiting
    /// delegation.
    NotConfirmable,
    /// The device deleted a task that has not ended ([`TaskState::ended`]).
    NotEnded,
    /// `tasks.complete` (done) on a task whose sub-tasks are not all over:
    /// a plain sentence naming them.
    ChildrenOpen(String),
    /// `tasks.complete` (done) called while `tasks.send(delivery: "queue")`
    /// follow-up messages are still waiting to start the session's next turn.
    QueuedMessagesPending(u32),
    /// A completion summary that is empty (where one is required) or larger
    /// than [`MAX_SUMMARY_BYTES`].
    InvalidSummary,
    /// Invalid arguments for `tasks.send` or HTTP task operations.
    InvalidRequest(String),
    /// `tasks.send` to a run's task whose last attempt ended or is ending:
    /// no session takes work for it until its next attempt starts (code
    /// `between_attempts`).
    BetweenAttempts,
    /// A delegation into a run that ended after it was admitted (code
    /// `run_closed`): nothing runs for it.
    RunClosed,
    Store(anyhow::Error),
    Agent(AgentError),
    /// The agent said it is not available when asked to open the session
    /// (signed out, say): nothing was sent to it.
    SessionRefused(AgentError),
    Backend(String),
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChildrenOpen(which) => write!(f, "{which}"),
            Self::QueuedMessagesPending(count) => write!(
                f,
                "{count} queued follow-up message(s) from the caller are waiting for your next turn; \
                 end this turn now without calling tasks.complete again so the queued message starts \
                 automatically, then call tasks.complete after handling it."
            ),
            Self::NotFound => write!(f, "task not found"),
            Self::NotYours => write!(f, "task belongs to someone else"),
            Self::UnknownMachine { wanted, .. } => write!(f, "unknown machine '{wanted}'"),
            Self::MachineUnreachable(name) => write!(f, "{name} is not reachable"),
            Self::DelegationsDisabled(name) => {
                write!(f, "{name} takes no work from other computers")
            }
            Self::PeerUnauthorized(name) => write!(f, "{name} no longer accepts this link"),
            Self::DelegationLoop(name) => {
                write!(f, "a task from another computer cannot hand work to {name}")
            }
            Self::LineageUnresolved => write!(
                f,
                "caller lineage could not be resolved; nothing was forwarded"
            ),
            Self::DelegationScopeUnsupported => write!(
                f,
                "This agent gives all its sessions one shared tool credential, so it cannot take work from another computer"
            ),
            Self::FeatureUnsupported(why) => write!(f, "{why}"),
            Self::PeerRefused { machine, code } => write!(f, "{machine} refused the task ({code})"),
            Self::AgentUnavailable(agent) => write!(f, "agent '{agent}' is not available"),
            Self::PaneAgentsUnsupported(agent) => write!(
                f,
                "agent '{agent}' cannot take tasks here: this gateway no longer starts agents \
                 in terminal panes, and no agent session adapter serves '{agent}'"
            ),
            Self::UnknownModel(model) => write!(f, "unknown model '{model}'"),
            Self::UnknownVariant { wanted, offered } => {
                write!(
                    f,
                    "unknown variant '{wanted}' (the model offers: {offered})"
                )
            }
            Self::NoTerminal => write!(f, "{}", run_command::NO_TERMINAL),
            Self::TerminalUnknown(id) => write!(f, "no terminal session '{id}'"),
            Self::AttachmentsUnsupported => {
                write!(f, "attachments go only to a session agent on this computer")
            }
            Self::InvalidAttachment(why) => write!(f, "{why}"),
            Self::NoTimeline => write!(f, "only a delegated task has a timeline"),
            Self::InvalidSummary => write!(f, "summary must be non-empty and at most 32 KiB"),
            Self::InvalidRequest(why) => write!(f, "{why}"),
            Self::NotConfirmable => write!(
                f,
                "only a paused or waiting task the device opened can be confirmed"
            ),
            Self::NotEnded => write!(f, "only an ended task can be deleted"),
            Self::BetweenAttempts => write!(
                f,
                "this piece of work is waiting for its next attempt: no session works on it now, \
                 so the message was not sent. The run starts the next attempt; send it then, \
                 or include it in what the next attempt is told"
            ),
            Self::RunClosed => write!(
                f,
                "the orchestration run ended (stopped or finished) while this was being \
                 handed out, so it takes no new work; nothing was started"
            ),
            Self::Store(error) => write!(f, "task store: {error:#}"),
            Self::Agent(error) | Self::SessionRefused(error) => write!(f, "agent: {error}"),
            Self::Backend(message) => write!(f, "{message}"),
        }
    }
}

impl From<anyhow::Error> for TaskError {
    fn from(error: anyhow::Error) -> Self {
        Self::Store(error)
    }
}

impl From<AgentError> for TaskError {
    fn from(error: AgentError) -> Self {
        Self::Agent(error)
    }
}

/// The store as the service writes to it: every insert and transition is
/// published once it is stored. `run_command` writes through it too.
struct Publishing<'a>(&'a TaskService);

impl Publishing<'_> {
    /// Tell listeners about `task` and, since its counts moved, its parent.
    async fn publish(&self, task: &Task) {
        let service = self.0;
        if task.state.is_terminal() || paused(task.state) {
            service.forget_progress(task);
        }
        if service.events.receiver_count() == 0 {
            return;
        }
        let _ = service.events.send(TaskDomainEvent::Updated {
            task: Box::new(service.present(task).await),
            seq: task.seq,
        });
        let Some(parent) = &task.parent else {
            return;
        };
        match service.store.get(parent).await {
            Ok(Some(parent)) => {
                let _ = service.events.send(TaskDomainEvent::Updated {
                    task: Box::new(service.present(&parent).await),
                    seq: parent.seq,
                });
            }
            Ok(None) => {}
            Err(error) => tracing::debug!(%error, "task parent not re-published"),
        }
    }
}

/// What a task is bound to, for the log: the kind and the agent or
/// computer, never a pane's shell pid or a session's id.
fn binding_for_log(binding: &TaskBinding) -> String {
    match binding {
        TaskBinding::None => "none".to_owned(),
        TaskBinding::AgentSession { agent_id, .. } => format!("agent_session/{agent_id}"),
        TaskBinding::Pane { agent_id, .. } => match agent_id {
            Some(agent_id) => format!("pane/{agent_id}"),
            None => "pane".to_owned(),
        },
        TaskBinding::Peer { peer_name, .. } => format!("peer/{peer_name}"),
    }
}

impl TaskStore for Publishing<'_> {
    fn sqlite(&self) -> Option<Arc<crate::platform::store::sqlite::SqliteStore>> {
        self.0.store.sqlite()
    }

    fn insert<'a>(&'a self, task: &'a Task) -> TaskFuture<'a, Task> {
        self.insert_with_spec(task, None)
    }

    fn insert_with_spec<'a>(
        &'a self,
        task: &'a Task,
        spec: Option<&'a str>,
    ) -> TaskFuture<'a, Task> {
        Box::pin(async move {
            let task = self.0.store.insert_with_spec(task, spec).await?;
            // One line per task the host can answer "where did my task go"
            // from: ids, kinds and names, never the goal, a body or a token.
            tracing::info!(
                task = %task.id.0,
                kind = ?task.kind,
                state = ?task.state,
                origin = ?task.origin,
                requested_by = task.requester_name.as_deref().unwrap_or("-"),
                binding = %binding_for_log(&task.binding),
                mentions = task.mentions.len(),
                "task created"
            );
            self.publish(&task).await;
            Ok(task)
        })
    }

    fn get<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Option<Task>> {
        self.0.store.get(id)
    }

    fn latest_device_cwd<'a>(
        &'a self,
        device: &'a TaskPrincipal,
    ) -> TaskFuture<'a, Option<String>> {
        self.0.store.latest_device_cwd(device)
    }

    fn list<'a>(&'a self, filter: TaskFilter) -> TaskFuture<'a, Vec<Task>> {
        self.0.store.list(filter)
    }

    fn transition<'a>(&'a self, id: &'a TaskId, mut change: TaskChange) -> TaskFuture<'a, Task> {
        Box::pin(async move {
            // An ending task keeps its session's last name.
            if change.to.is_terminal() && change.session_title.is_none() {
                change.session_title = self.0.live_title(id);
            }
            let (source, reason, exit_code) = (
                change.source.clone(),
                change
                    .note
                    .as_deref()
                    .map(|note| one_line(note, SUMMARY_CHARS)),
                change.exit_code,
            );
            let task = self.0.store.transition(id, change).await?;
            tracing::info!(
                task = %task.id.0,
                state = ?task.state,
                source = %source,
                reason = reason.as_deref().unwrap_or("-"),
                exit_code = ?exit_code.or(task.exit_code),
                binding = %binding_for_log(&task.binding),
                "task moved"
            );
            if task.state.is_terminal() {
                self.0.on_task_settled(&task).await;
                if let Ok(mut live) = self.0.live.lock() {
                    live.titles.remove(id);
                    live.idled.remove(id);
                    // Asked about again, it is read from the store again.
                    if let TaskBinding::AgentSession { asid, .. } = &task.binding {
                        live.task_sessions.remove(asid);
                    }
                }
            }
            self.publish(&task).await;
            Ok(task)
        })
    }

    fn events<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Vec<TaskEvent>> {
        self.0.store.events(id)
    }

    fn child_counts<'a>(
        &'a self,
        ids: Vec<TaskId>,
    ) -> TaskFuture<'a, HashMap<TaskId, ChildCounts>> {
        self.0.store.child_counts(ids)
    }

    fn purge_ended<'a>(&'a self, before_ms: u64) -> TaskFuture<'a, usize> {
        self.0.store.purge_ended(before_ms)
    }

    fn delete_ended<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, (Task, u64)> {
        self.0.store.delete_ended(id)
    }
}

fn change(to: TaskState) -> TaskChange {
    TaskChange {
        to,
        source: SOURCE.into(),
        ..Default::default()
    }
}

/// A move to `waiting` on a pending request whose text is `text`.
fn asking(text: &str) -> TaskChange {
    let line = one_line(text, SUMMARY_CHARS);
    TaskChange {
        summary: (!line.is_empty()).then_some(line),
        ..change(TaskState::Waiting)
    }
}

fn noted(to: TaskState, note: impl Into<String>) -> TaskChange {
    TaskChange {
        note: Some(note.into()),
        ..change(to)
    }
}

/// What a session event means for the task bound to it.
enum Step {
    /// Nothing changes.
    Stay,
    /// The agent picked the prompt up.
    Busy,
    /// Idle: the turn ended, if the agent went busy first (see [`turn_end`]).
    Idle,
    /// The session failed, with the agent's error if it gave one.
    Failed(Option<AgentErrorInfo>),
    /// A tool permission request is pending.
    Permission {
        action: String,
        tool: Option<String>,
        prompt: String,
    },
    /// A question form is pending, with its title ([`form_waiting`]).
    Form(String),
    /// The session was interrupted: the task is cancelled, unless the
    /// gateway asked for it ([`TaskService::on_session_end`]).
    Interrupted,
    Move(Box<TaskChange>),
}

/// Whether a session is running a turn.
pub(crate) fn is_running(status: AgentSessionStatus) -> bool {
    matches!(status, AgentSessionStatus::Busy | AgentSessionStatus::Retry)
}

fn step(event: &AgentDomainEvent, asid: &str) -> Step {
    let ours = |id: &AgentSessionId| id.0 == asid;
    match event {
        AgentDomainEvent::StatusChanged {
            asid: id,
            status,
            error,
            ..
        } if ours(id) => match status {
            AgentSessionStatus::Busy | AgentSessionStatus::Retry => Step::Busy,
            AgentSessionStatus::Idle => Step::Idle,
            AgentSessionStatus::Failed => Step::Failed(error.clone()),
            AgentSessionStatus::Interrupted => Step::Interrupted,
            AgentSessionStatus::Unknown => Step::Stay,
        },
        // A permission request prefers the Bot's assistant text in this turn
        // and never dumps raw shell scripts into `summary` ([`permission_waiting`]).
        AgentDomainEvent::PermissionPending {
            asid: id, request, ..
        } if ours(id) => Step::Permission {
            action: request.action.clone(),
            tool: request.tool.clone(),
            prompt: request.prompt.clone(),
        },
        AgentDomainEvent::FormPending {
            asid: id, request, ..
        } if ours(id) => Step::Form(request.title.clone()),
        AgentDomainEvent::PermissionResolved { asid: id, .. }
        | AgentDomainEvent::FormResolved { asid: id, .. }
            if ours(id) =>
        {
            Step::Move(Box::new(change(TaskState::Working)))
        }
        _ => Step::Stay,
    }
}

/// How long a cancel waits for the work it cancelled to take the interrupt.
const CANCEL_INTERRUPT_BOUND: std::time::Duration = std::time::Duration::from_secs(3);
/// How long a stop runs on, detached, once its caller stopped waiting.
const STOP_LIMIT: Duration = Duration::from_secs(120);
/// How long a stop that answered an error is tried again.
const STOP_OWED_FOR: Duration = Duration::from_secs(10 * 60);

/// Ask what runs for `task` to stop, once: Ctrl-C into a command's pane, an
/// interrupt to an agent session, a cancel to the computer a mirror's task
/// runs on. Nothing to stop, or nothing there any more, is no failure.
async fn work_stopped(state: &AppState, task: &Task) -> Result<(), String> {
    match &task.binding {
        // A pane agent's delegation from an older gateway: nothing is typed
        // into its pane.
        TaskBinding::Pane { .. } if task.kind == TaskKind::Delegation => Ok(()),
        TaskBinding::Pane { .. } => run_command::interrupt(state, task).await,
        TaskBinding::AgentSession { agent_id, asid } => {
            // No agent to ask here: nothing of it runs here either.
            let Ok(manager) = session_manager(state, agent_id, asid).await else {
                return Ok(());
            };
            match manager
                .prompts()
                .interrupt(&AgentSessionId(asid.clone()))
                .await
            {
                Ok(()) | Err(AgentError::NothingToInterrupt(_)) => Ok(()),
                Err(error) if super::driver::session_gone(&error) => Ok(()),
                Err(error) => Err(format!("the agent session did not stop ({error})")),
            }
        }
        TaskBinding::Peer { .. } => crate::fleet::mirror::forward_cancel(state, task).await,
        TaskBinding::None => Ok(()),
    }
}

impl TaskService {
    /// Resume the same assignment only after its observer verified a new turn.
    /// The sequence check prevents a delayed observer from reviving a cancelled
    /// task or overwriting another completion.
    pub(crate) async fn reopen(&self, task: &Task, at: u64) -> Result<Task, TaskError> {
        self.reopen_with_note(task, None, Some(at)).await
    }

    pub(crate) async fn reopen_with_note(
        &self,
        task: &Task,
        note: Option<String>,
        reopened_ms: Option<u64>,
    ) -> Result<Task, TaskError> {
        self.reopen_with_options(task, note, reopened_ms, false)
            .await
    }

    pub(crate) async fn reopen_clearing_round(
        &self,
        task: &Task,
        note: Option<String>,
        reopened_ms: Option<u64>,
    ) -> Result<Task, TaskError> {
        self.reopen_with_options(task, note, reopened_ms, true)
            .await
    }

    async fn reopen_with_options(
        &self,
        task: &Task,
        note: Option<String>,
        reopened_ms: Option<u64>,
        clear_round: bool,
    ) -> Result<Task, TaskError> {
        let now = self
            .store()
            .transition(
                &task.id,
                TaskChange {
                    to: TaskState::Working,
                    source: "new_user_turn".into(),
                    note,
                    reopen: true,
                    clear_round,
                    reopened_ms,
                    expected_seq: Some(task.seq),
                    ..Default::default()
                },
            )
            .await?;
        if let Ok(mut live) = self.live.lock() {
            live.idled.remove(&task.id);
            if let TaskBinding::AgentSession { asid, .. } = &task.binding {
                live.sessions.remove(asid);
            }
        }
        Ok(now)
    }

    /// The end task `id` was last reopened from by a new user turn.
    pub(crate) async fn reopened_from(&self, id: &TaskId) -> Option<TaskState> {
        self.store
            .events(id)
            .await
            .ok()?
            .into_iter()
            .rev()
            .find(|event| event.source == "new_user_turn")?
            .from
            .filter(|state| state.is_terminal())
    }

    /// Whether session `asid` has run a turn after `since_ms`: running one
    /// now (as the agent or this gateway's events say), or idle since a
    /// time after it. A user row's own time is no evidence: an ACP agent
    /// replays a loaded session's history as rows stamped with the load's
    /// time, so after a gateway restart every old prompt looks new.
    pub(crate) async fn ran_since(
        &self,
        manager: &AgentManager,
        asid: &str,
        since_ms: u64,
    ) -> bool {
        manager
            .sessions()
            .get_session(asid)
            .await
            .is_ok_and(|session| {
                is_running(session.status)
                    || self.is_busy(asid)
                    || session.time_idle.is_some_and(|idle| idle > since_ms)
            })
    }

    pub(crate) async fn reopen_session(
        &self,
        state: &AppState,
        task: &Task,
        items: &[TimelineItem],
    ) -> bool {
        if task.kind != TaskKind::Delegation
            || !matches!(task.state, TaskState::Done | TaskState::Failed)
        {
            return false;
        }
        let Some(started_ms) = items
            .iter()
            .filter(|item| {
                item.role == TimelineRole::User
                    && item.updated_ms > task.updated_ms
                    && !matches!(
                        &item.part,
                        AgentPart::Text { text }
                            if crate::agents::ports::agent::task_notice_body(text).is_some()
                                || crate::agents::ports::agent::orchestration_notice_body(text)
                                    .is_some()
                    )
            })
            .map(|item| item.updated_ms)
            .min()
        else {
            return false;
        };
        let TaskBinding::AgentSession { agent_id, asid } = &task.binding else {
            return false;
        };
        if self.latest_task_id_for_session(asid).await.as_ref() != Some(&task.id) {
            return false;
        }
        // A finished delegated sub-task (Named Bot, Shepherd Bot, or callback
        // child reporting to another session) only reopens through `tasks.send`
        // or a new attempt, never from an unattributed direct chat message.
        if self.pending_queued_sends(&task.id) == 0
            && (self.is_session_detached(asid) || self.is_delegated_subtask(state, task).await)
        {
            return false;
        }
        let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
            return false;
        };
        let since_ms =
            if task.updated_ms < self.started_ms && self.pending_queued_sends(&task.id) == 0 {
                self.started_ms
            } else {
                task.updated_ms
            };
        if !self.ran_since(&manager, asid, since_ms).await {
            return false;
        }
        // Reconciliation may discover a turn after its answer already arrived.
        // Filtering from observation time would discard that turn's completion.
        let had_queued = self.take_queued_sends(&task.id) > 0;
        if had_queued {
            self.reopen_clearing_round(
                task,
                Some("queued tasks.send message started follow-up turn".into()),
                Some(started_ms),
            )
            .await
            .is_ok()
        } else {
            self.reopen(task, started_ms).await.is_ok()
        }
    }

    pub(crate) fn new(
        store: Arc<dyn TaskStore>,
        events: broadcast::Sender<TaskDomainEvent>,
        machine_id: String,
        presence: Arc<PeerPresence>,
    ) -> Self {
        Self {
            store,
            events,
            machine_id,
            presence,
            started_ms: now_ms(),
            following: Mutex::new(HashSet::new()),
            live: Mutex::default(),
            stops_owed: Mutex::default(),
            stopped_there: Mutex::default(),
        }
    }

    pub(crate) fn started_ms(&self) -> u64 {
        self.started_ms
    }

    /// `line` is what open task `id` is doing now: kept for its views at
    /// once, and published as `task.updated` at most once per
    /// [`PROGRESS_EVERY`] -- a line held back is published when that time is
    /// up (one trailing publish per task). A state change publishes it anyway.
    pub(crate) async fn note_progress(&self, state: &AppState, id: &TaskId, line: &str) {
        let line = one_line(line, PROGRESS_CHARS);
        if line.is_empty() {
            return;
        }
        let next = {
            let Ok(mut live) = self.live.lock() else {
                return;
            };
            let entry = live.lines.entry(id.clone()).or_default();
            if entry.line == line {
                return;
            }
            entry.line = line;
            entry.updated_ms = now_ms();
            match entry.at {
                Some(at) if at.elapsed() < PROGRESS_EVERY => {
                    if entry.armed {
                        None
                    } else {
                        entry.armed = true;
                        Some(Some(at + PROGRESS_EVERY))
                    }
                }
                _ => Some(None),
            }
        };
        match next {
            // Published recently: once that time is up.
            Some(Some(when)) => {
                let (state, id) = (state.clone(), id.clone());
                tokio::spawn(async move {
                    tokio::time::sleep_until(when).await;
                    state.tasks.flush_progress(&id).await;
                });
            }
            Some(None) => self.publish_progress(id).await,
            // A trailing publish is already scheduled.
            None => {}
        }
    }

    /// The trailing publish of a held-back line.
    async fn flush_progress(&self, id: &TaskId) {
        let changed = match self.live.lock() {
            Ok(mut live) => match live.lines.get_mut(id) {
                Some(entry) => {
                    entry.armed = false;
                    entry.published.as_ref() != Some(&entry.line)
                }
                None => false,
            },
            Err(_) => false,
        };
        if changed {
            self.publish_progress(id).await;
        }
    }

    /// Publish `id` for its progress, unless it has stopped (then its line
    /// is dropped: its summary says why it stopped).
    async fn publish_progress(&self, id: &TaskId) {
        let task = match self.store.get(id).await {
            Ok(Some(task)) => task,
            Ok(None) => {
                self.forget_line(id);
                return;
            }
            Err(error) => {
                tracing::debug!(task = %id.0, %error, "task progress not published");
                return;
            }
        };
        if task.state.is_terminal() || paused(task.state) {
            self.forget_progress(&task);
            return;
        }
        if let Ok(mut live) = self.live.lock() {
            if let Some(entry) = live.lines.get_mut(id) {
                entry.published = Some(entry.line.clone());
                entry.at = Some(Instant::now());
            }
        }
        self.store().publish(&task).await;
    }

    fn progress_of(&self, task: &Task) -> Option<(String, u64)> {
        if task.state.is_terminal() {
            return None;
        }
        let live = self.live.lock().ok()?;
        let line = (!paused(task.state))
            .then(|| {
                live.lines
                    .get(&task.id)
                    .map(|entry| (entry.line.clone(), entry.updated_ms))
            })
            .flatten();
        // Its own turn is over (or quiet) while a child it delegated works.
        line.or_else(|| {
            live.waiting_on.get(&task.id).map(|waiting| {
                (
                    waiting_line(&waiting.who, now_ms().saturating_sub(waiting.since_ms)),
                    waiting.since_ms,
                )
            })
        })
    }

    /// `parent` now waits on `child`: until the child's end is told, the
    /// parent's progress reads `Waiting for <who> · <elapsed>`.
    pub(crate) async fn waits_on(&self, parent: &TaskId, child: &Task) {
        let who = match &child.binding {
            TaskBinding::Peer { peer_name, .. } => peer_name.clone(),
            TaskBinding::AgentSession { agent_id, .. } => agent_id.clone(),
            TaskBinding::Pane {
                agent_id: Some(agent_id),
                ..
            } => agent_id.clone(),
            _ => String::from("a sub-task"),
        };
        if let Ok(mut live) = self.live.lock() {
            live.waiting_on.insert(
                parent.clone(),
                WaitingOn {
                    child: child.id.clone(),
                    who,
                    since_ms: child.created_ms,
                },
            );
        }
        if let Ok(Some(parent)) = self.store.get(parent).await {
            self.store().publish(&parent).await;
        }
    }

    /// Publish every parent still waiting on a child, so its elapsed time
    /// moves on the phone.
    pub(crate) async fn republish_waiting_parents(&self) {
        let parents: Vec<TaskId> = self
            .live
            .lock()
            .map(|live| live.waiting_on.keys().cloned().collect())
            .unwrap_or_default();
        for id in parents {
            match self.store.get(&id).await {
                Ok(Some(parent)) if !parent.state.is_terminal() => {
                    self.store().publish(&parent).await
                }
                _ => {
                    if let Ok(mut live) = self.live.lock() {
                        live.waiting_on.remove(&id);
                    }
                }
            }
        }
    }

    fn forget_line(&self, id: &TaskId) {
        if let Ok(mut live) = self.live.lock() {
            live.lines.remove(id);
        }
    }

    /// Drop `task`'s progress; once it has ended, its session's binding too.
    fn forget_progress(&self, task: &Task) {
        if let Ok(mut live) = self.live.lock() {
            live.lines.remove(&task.id);
            if let (true, TaskBinding::AgentSession { asid, .. }) =
                (task.state.is_terminal(), &task.binding)
            {
                live.sessions.remove(asid);
            }
        }
    }

    /// Agent session `asid` now works for task `id` (it was just bound).
    pub(super) fn bind_session(&self, asid: &str, id: &TaskId) {
        if let Ok(mut live) = self.live.lock() {
            live.sessions
                .insert(asid.to_owned(), (Some(id.clone()), Instant::now()));
            live.task_sessions.insert(asid.to_owned(), true);
            live.detached_sessions.remove(asid);
        }
    }

    pub(crate) fn is_session_detached(&self, asid: &str) -> bool {
        self.live
            .lock()
            .ok()
            .is_some_and(|live| live.detached_sessions.contains(asid))
    }

    pub(crate) fn mark_session_detached(&self, asid: &str) {
        if let Ok(mut live) = self.live.lock() {
            live.detached_sessions.insert(asid.to_owned());
            live.sessions.remove(asid);
        }
    }

    pub(crate) fn take_session_detached(&self, asid: &str) -> bool {
        self.live
            .lock()
            .ok()
            .is_some_and(|mut live| live.detached_sessions.remove(asid))
    }

    /// Whether `task` is a delegated sub-task (callback-bound child, parented
    /// sub-task, or Shepherd Bot/Review item rather than a top-level user or
    /// Lead conversation).
    pub(crate) async fn is_delegated_subtask(&self, state: &AppState, task: &Task) -> bool {
        if task.kind != TaskKind::Delegation {
            return false;
        }
        if task.parent.is_some() || self.notice_of(&task.id).await.is_some() {
            return true;
        }
        if let Some(run_id) = self.run_of(&task.id).await.ok().flatten() {
            if let Ok(Some(run)) = crate::orchestration::store::read(&state.db, run_id).await {
                let is_lead = run.task_id.as_deref() == Some(task.id.0.as_str())
                    || run.state.lead_task_id.as_deref() == Some(task.id.0.as_str());
                return !is_lead;
            }
        }
        false
    }

    pub(crate) fn mark_task_session(&self, asid: &str) {
        if let Ok(mut live) = self.live.lock() {
            live.task_sessions.insert(asid.to_owned(), true);
        }
    }

    /// Tell `target` how task `id` ends (`tasks::notices`).
    pub(crate) async fn notify(&self, id: &TaskId, target: &NoticeTarget) {
        self.notify_with_barrier(id, target, None).await;
    }

    pub(crate) async fn notify_with_barrier(
        &self,
        id: &TaskId,
        target: &NoticeTarget,
        barrier_group: Option<&str>,
    ) {
        if let NoticeTarget::Session {
            asid: target_asid, ..
        } = target
        {
            if let Ok(Some(task)) = self.store.get(id).await {
                if matches!(
                    &task.binding,
                    TaskBinding::AgentSession { asid: bound_asid, .. } if bound_asid == target_asid
                ) {
                    tracing::debug!(
                        task = %id.0,
                        asid = %target_asid,
                        "skipping self-referential task notice target"
                    );
                    return;
                }
            }
        }
        if let Err(error) = self
            .store
            .set_notice_with_barrier(id, target, barrier_group)
            .await
        {
            tracing::warn!(task = %id.0, %error, "the parent will not be told how this task ends");
        }
    }

    /// Whether `child`, as it is now, has been told already (read again just
    /// before a notice goes: another sender may have listed it meanwhile).
    pub(crate) async fn is_told(&self, child: &Task) -> bool {
        self.store.is_told(child).await.unwrap_or(false)
    }

    /// Where task `id`'s end is told, if anywhere.
    pub(crate) async fn notice_of(&self, id: &TaskId) -> Option<NoticeTarget> {
        self.store.notice_of(id).await.ok().flatten()
    }

    /// Untold reported states of tasks with a notice target (`tasks::notices`).
    #[cfg(test)]
    pub(crate) async fn pending_notices(
        &self,
        since_ms: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<(Task, NoticeTarget)>> {
        self.store.pending_notices(since_ms, limit).await
    }

    /// Like [`Self::pending_notices`], including optional `barrier_group`.
    pub(crate) async fn pending_notices_with_barrier(
        &self,
        since_ms: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<PendingNotice>> {
        self.store
            .pending_notices_with_barrier(since_ms, limit)
            .await
    }

    /// All tasks registered under `(target, barrier_group)` updated since `since_ms`.
    pub(crate) async fn barrier_group_tasks(
        &self,
        target: &NoticeTarget,
        barrier_group: &str,
        since_ms: u64,
    ) -> anyhow::Result<Vec<Task>> {
        self.store
            .barrier_group_tasks(target, barrier_group, since_ms)
            .await
    }

    /// Task `id`'s `state` has reached its parent: delivered, or answered by
    /// a wait. It is not told again.
    pub(crate) async fn told(&self, id: &TaskId, state: TaskState) {
        if !REPORTED_STATES.contains(&state) {
            return;
        }
        let Ok(Some(child)) = self.store.get(id).await else {
            return;
        };
        // Moved on since: that newer state is still to be told.
        if child.state != state {
            return;
        }
        self.told_task(&child).await;
    }

    /// `child`, as it was when its line was sent (captured before the send),
    /// has been told: a move it made meanwhile is still to be told.
    pub(crate) async fn told_task(&self, child: &Task) {
        if let Err(error) = self.store.mark_told(child, now_ms()).await {
            tracing::warn!(task = %child.id.0, %error, "could not record that the parent was told");
        }
        // Its parent waits no more: the progress line goes.
        let Some(parent) = child.parent.clone() else {
            return;
        };
        let cleared = self.live.lock().is_ok_and(|mut live| {
            let ours = live
                .waiting_on
                .get(&parent)
                .is_some_and(|waiting| waiting.child == child.id);
            ours && live.waiting_on.remove(&parent).is_some()
        });
        if cleared {
            if let Ok(Some(parent)) = self.store.get(&parent).await {
                self.store().publish(&parent).await;
            }
        }
    }

    /// A wait/cancel response acknowledges its exact revision, never a
    /// later completion of a task that was reopened while it was in flight.
    pub(crate) async fn told_view(&self, view: &TaskView) {
        if !REPORTED_STATES.contains(&view.state) {
            return;
        }
        if let Ok(Some(task)) = self.store.get(&TaskId(view.task_id.clone())).await {
            if task.seq == view.seq {
                self.told_task(&task).await;
            }
        }
    }

    /// The person sends session `asid` a prompt now: answers the stamp, for
    /// [`TaskService::person_prompt_failed`].
    pub(crate) fn person_prompted(&self, asid: &str) -> u64 {
        let at = now_ms();
        if let Ok(mut live) = self.live.lock() {
            if live.person_prompts.len() >= MAX_PERSON_PROMPTS {
                let oldest = live
                    .person_prompts
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(asid, _)| asid.clone());
                if let Some(oldest) = oldest {
                    live.person_prompts.remove(&oldest);
                }
            }
            live.person_prompts.insert(asid.to_owned(), at);
        }
        at
    }

    /// The prompt stamped `at` never reached session `asid`.
    pub(crate) fn person_prompt_failed(&self, asid: &str, at: u64) {
        if let Ok(mut live) = self.live.lock() {
            if live.person_prompts.get(asid) == Some(&at) {
                live.person_prompts.remove(asid);
            }
        }
    }

    /// When the person last prompted session `asid` (since this start).
    pub(crate) fn person_prompt_ms(&self, asid: &str) -> Option<u64> {
        self.live
            .lock()
            .ok()
            .and_then(|live| live.person_prompts.get(asid).copied())
    }

    /// The agent sessions running a turn now, as the follower last saw them.
    pub(crate) fn busy_sessions(&self) -> Vec<String> {
        self.live
            .lock()
            .map(|live| live.busy.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The turn of the one sweep of the attempts ledger that runs at a time,
    /// over when dropped; `None` while another runs.
    pub(super) fn sweep_turn(&self) -> Option<SweepTurn<'_>> {
        let mut live = self
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if live.sweeping {
            return None;
        }
        live.sweeping = true;
        Some(SweepTurn(self))
    }

    /// Whether agent session `asid` is running a turn, as the follower last
    /// saw its status.
    pub(crate) fn is_busy(&self, asid: &str) -> bool {
        self.live.lock().is_ok_and(|live| live.busy.contains(asid))
    }

    pub(crate) fn note_busy_seen(&self, asid: &str) {
        if let Ok(mut live) = self.live.lock() {
            live.seen_busy.insert(asid.to_owned());
        }
    }

    pub(crate) fn saw_busy_since_boot(&self, asid: &str) -> bool {
        self.live
            .lock()
            .is_ok_and(|live| live.seen_busy.contains(asid))
    }

    /// Whether an open task is bound to pane `pane_id` of terminal session
    /// `session_id`: its agent was started for that task.
    pub(crate) async fn open_task_in_pane(&self, session_id: &str, pane_id: &str) -> bool {
        self.open_task_of_pane(session_id, pane_id).await.is_some()
    }

    /// The open task bound to a pane, if one is.
    pub(crate) async fn open_task_of_pane(&self, session_id: &str, pane_id: &str) -> Option<Task> {
        let filter = TaskFilter {
            pane: Some((session_id.to_owned(), pane_id.to_owned())),
            states: Some(OPEN_STATES.to_vec()),
            limit: 1,
            ..Default::default()
        };
        self.store.list(filter).await.ok()?.into_iter().next()
    }

    /// Whether any task, open or ended, is bound to agent session `asid`:
    /// its transcript is served without the task plumbing
    /// ([`super::transcript`]). Read from the store once per session, then
    /// remembered.
    pub(crate) async fn is_task_session(&self, asid: &str) -> bool {
        let known = self
            .live
            .lock()
            .ok()
            .and_then(|live| live.task_sessions.get(asid).copied());
        if let Some(known) = known {
            return known;
        }
        let filter = TaskFilter {
            asid: Some(asid.to_owned()),
            limit: 1,
            ..Default::default()
        };
        let Ok(bound) = self.store.list(filter).await.map(|tasks| !tasks.is_empty()) else {
            return false;
        };
        if let Ok(mut live) = self.live.lock() {
            // Bounded: the "not a task" answers are dropped first (read
            // again when asked); a task's session stays until its task ends.
            if live.task_sessions.len() >= TASK_SESSION_CACHE {
                live.task_sessions.retain(|_, bound| *bound);
            }
            // A bind meanwhile wins over the read.
            let entry = live.task_sessions.entry(asid.to_owned()).or_insert(bound);
            return *entry;
        }
        bound
    }

    /// Whether agent session `asid` works for a sub-task: a task another
    /// task delegated, whose end that task is told about. The session is
    /// the task's own, or the one its pane's agent drives.
    pub(crate) async fn is_subtask_session(&self, asid: &str) -> bool {
        let filters = [
            TaskFilter {
                asid: Some(asid.to_owned()),
                limit: 1,
                ..Default::default()
            },
            TaskFilter {
                agent_session: Some(asid.to_owned()),
                limit: 1,
                ..Default::default()
            },
        ];
        for filter in filters {
            if let Ok(tasks) = self.store.list(filter).await {
                if let Some(task) = tasks.first() {
                    return task.parent.is_some();
                }
            }
        }
        false
    }

    /// A session's timeline changed: the open task bound to it is doing
    /// what its newest item says.
    async fn follow_progress(&self, state: &AppState, asid: &str, items: &[TimelineItem]) {
        let Some(task) = self.task_for_session(asid).await else {
            return;
        };
        if let Some(line) = items.iter().rev().find_map(progress_line) {
            self.note_progress(state, &task, &line).await;
        }
    }

    /// The open task agent session `asid` works for, looked up once per
    /// session (a session bound to none is asked again after
    /// [`UNBOUND_RECHECK`]).
    async fn task_for_session(&self, asid: &str) -> Option<TaskId> {
        let known = self.live.lock().ok()?.sessions.get(asid).cloned();
        match known {
            Some((Some(id), _)) => Some(id),
            Some((None, at)) if at.elapsed() < UNBOUND_RECHECK => None,
            _ => {
                let found = self.open_task_for(asid).await.map(|task| task.id);
                if let Ok(mut live) = self.live.lock() {
                    live.sessions
                        .insert(asid.to_owned(), (found.clone(), Instant::now()));
                }
                found
            }
        }
    }

    /// Whether the caller is now the one follower of `id`'s pane agent.
    pub(crate) fn claim_follow(&self, id: &TaskId) -> bool {
        self.following
            .lock()
            .map(|mut ids| ids.insert(id.clone()))
            .unwrap_or(false)
    }

    pub(crate) fn release_follow(&self, id: &TaskId) {
        if let Ok(mut ids) = self.following.lock() {
            ids.remove(id);
        }
    }

    /// Refuse peer ancestry and any unresolved lineage before forwarding.
    /// This is a workflow boundary, not a sandbox for same-user shell code.
    pub(crate) async fn allow_forwarding(
        &self,
        by: &Requested,
        machine: &str,
    ) -> Result<(), TaskError> {
        if by.origin == TaskOrigin::Peer || by.by.kind == PrincipalKind::Gateway {
            return Err(TaskError::DelegationLoop(machine.to_owned()));
        }
        if by.forwarding == crate::tasks::domain::ForwardingContext::Runtime {
            return Ok(());
        }
        if by.by.kind == PrincipalKind::Assistant
            && by.forwarding != crate::tasks::domain::ForwardingContext::Resolved
        {
            return Err(TaskError::LineageUnresolved);
        }
        let mut next = by.parent.clone();
        let mut visited = std::collections::HashSet::new();
        for _ in 0..64 {
            let Some(id) = next else {
                return Ok(());
            };
            if !visited.insert(id.clone()) {
                return Err(TaskError::LineageUnresolved);
            }
            let task = self
                .store
                .get(&id)
                .await
                .map_err(|_| TaskError::LineageUnresolved)?
                .ok_or(TaskError::LineageUnresolved)?;
            match task.forwarding_ancestry() {
                super::domain::ForwardingAncestry::Parent(parent) => next = Some(parent.clone()),
                super::domain::ForwardingAncestry::LeadOf(run) => {
                    next = Some(
                        self.lead_task_of_run(run)
                            .await
                            .ok_or(TaskError::LineageUnresolved)?,
                    )
                }
                super::domain::ForwardingAncestry::Local => return Ok(()),
                super::domain::ForwardingAncestry::Remote => {
                    return Err(TaskError::DelegationLoop(machine.to_owned()))
                }
                super::domain::ForwardingAncestry::Unknown => {
                    return Err(TaskError::LineageUnresolved)
                }
            }
        }
        Err(TaskError::LineageUnresolved)
    }

    /// The task `id` as stored.
    pub(crate) async fn task(&self, id: &TaskId) -> anyhow::Result<Option<Task>> {
        self.store.get(id).await
    }

    /// The state history of task `id`, oldest first.
    pub(crate) async fn events_of(&self, id: &TaskId) -> anyhow::Result<Vec<TaskEvent>> {
        self.store.events(id).await
    }

    /// The task the run kernel created for its action under `client_ref`:
    /// filed under run `run_id` (or not filed yet: the kernel files it right
    /// after creating it), of `kind`, opened by the run's owner `by` as a
    /// device. A task anyone else made under that reference is never taken
    /// for the kernel's own; no device route accepts a reserved reference.
    pub(crate) async fn kernel_created(
        &self,
        client_ref: &str,
        run_id: &str,
        kind: TaskKind,
        by: &TaskPrincipal,
    ) -> anyhow::Result<Option<Task>> {
        let Some(db) = self.store.sqlite() else {
            return Ok(None);
        };
        let (client_ref, run_id) = (client_ref.to_owned(), run_id.to_owned());
        let ids: Vec<String> = db
            .call(move |c| {
                let mut query = c.prepare(
                    "SELECT id FROM tasks WHERE client_ref = ?1 \
                     AND (run_id = ?2 OR run_id IS NULL) ORDER BY created_ms ASC",
                )?;
                let ids = query
                    .query_map(rusqlite::params![client_ref, run_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await?;
        for id in ids {
            if let Some(task) = self.store.get(&TaskId(id)).await? {
                if task.kind == kind && task.created_by == *by && task.origin == TaskOrigin::Device
                {
                    return Ok(Some(task));
                }
            }
        }
        Ok(None)
    }

    /// Find an existing non-cancelled delegation created by `by` under
    /// caller-supplied `client_ref` (`idem:<key>`) for idempotent retries.
    pub(crate) async fn find_idempotent_delegation(
        &self,
        by: &TaskPrincipal,
        client_ref: &str,
    ) -> Result<Option<TaskView>, TaskError> {
        let Some(db) = self.store.sqlite() else {
            return Ok(None);
        };
        let key = client_ref.to_owned();
        let ids: Vec<String> = db
            .call(move |c| {
                let mut query = c.prepare(
                    "SELECT id FROM tasks WHERE client_ref = ?1 \
                     AND state != 'cancelled' ORDER BY created_ms DESC LIMIT 8",
                )?;
                let ids = query
                    .query_map([key], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await?;
        for id in ids {
            if let Some(task) = self.store.get(&TaskId(id)).await? {
                if task.kind == TaskKind::Delegation && task.created_by == *by {
                    return Ok(Some(self.present(&task).await));
                }
            }
        }
        Ok(None)
    }

    pub(crate) async fn find_auto_delegation(
        &self,
        by: &TaskPrincipal,
        auto_ref: &str,
        window_ms: u64,
    ) -> Result<Option<TaskView>, TaskError> {
        let Some(db) = self.store.sqlite() else {
            return Ok(None);
        };
        let cutoff_ms = now_ms().saturating_sub(window_ms) as i64;
        let key = auto_ref.to_owned();
        let ids: Vec<String> = db
            .call(move |c| {
                let mut query = c.prepare(
                    "SELECT id FROM tasks WHERE client_ref = ?1 \
                     AND created_ms >= ?2 \
                     AND state IN ('queued', 'dispatching', 'working') \
                     ORDER BY created_ms DESC LIMIT 4",
                )?;
                let ids = query
                    .query_map(rusqlite::params![key, cutoff_ms], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await?;
        for id in ids {
            if let Some(task) = self.store.get(&TaskId(id)).await? {
                if task.kind == TaskKind::Delegation && task.created_by == *by {
                    return Ok(Some(self.present(&task).await));
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn note_queued_send(&self, task_id: &TaskId) {
        let at_ms = now_ms();
        if let Ok(mut live) = self.live.lock() {
            let entry = live
                .queued_sends
                .entry(task_id.clone())
                .or_insert((0, at_ms));
            entry.0 += 1;
        }
    }

    pub(crate) async fn save_report(&self, id: &TaskId, content: &str) -> Result<(), TaskError> {
        const MAX_REPORT_BYTES: usize = 256 * 1024;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed.len() > MAX_REPORT_BYTES {
            return Err(TaskError::InvalidRequest(
                "report must be at most 256 KiB".into(),
            ));
        }
        let Some(db) = self.store.sqlite() else {
            return Ok(());
        };
        let (tid, body, at_ms) = (id.0.clone(), trimmed.to_owned(), now_ms() as i64);
        db.call(move |c| {
            c.execute(
                "INSERT INTO task_reports(task_id, report, updated_ms) VALUES(?1, ?2, ?3) \
                 ON CONFLICT(task_id) DO UPDATE SET report = excluded.report, updated_ms = excluded.updated_ms",
                rusqlite::params![tid, body, at_ms],
            )?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    pub(crate) async fn report_of(&self, id: &TaskId) -> Option<(String, u64)> {
        let db = self.store.sqlite()?;
        let tid = id.0.clone();
        db.call(move |c| {
            use rusqlite::OptionalExtension as _;
            Ok(c.query_row(
                "SELECT report, updated_ms FROM task_reports WHERE task_id = ?1",
                [tid],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()?)
        })
        .await
        .ok()
        .flatten()
    }

    pub(crate) async fn has_report(&self, id: &TaskId) -> bool {
        let Some(db) = self.store.sqlite() else {
            return false;
        };
        let tid = id.0.clone();
        db.call(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_reports WHERE task_id = ?1)",
                [tid],
                |r| r.get::<_, bool>(0),
            )?)
        })
        .await
        .unwrap_or(false)
    }

    pub(crate) async fn ingest_staged_report_if_present(&self, id: &TaskId) -> bool {
        let Some(path) = staging_report_path(id) else {
            return false;
        };
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return false;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > 256 * 1024 {
            return false;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            return false;
        };
        if content.trim().is_empty() {
            return false;
        }
        self.save_report(id, &content).await.is_ok()
    }

    /// Ensure an interrupted (`Failed` or `IdleUnconfirmed`) task has a
    /// factual handoff report in `task_reports` even when the Bot stopped
    /// mid-turn (e.g. HTTP 429) before writing `report_file`.
    pub(crate) async fn ensure_interrupted_handoff_report(&self, state: &AppState, task: &Task) {
        self.ingest_staged_report_if_present(&task.id).await;
        if self.has_report(&task.id).await {
            return;
        }
        let changes = extract_task_changes(state, task).await;
        let last_text = match &task.binding {
            TaskBinding::AgentSession { .. } => task_timeline_answer(state, task, None).await,
            _ => None,
        };
        if changes.touched_files.is_empty()
            && changes.tool_evidence.trim().is_empty()
            && last_text.as_deref().unwrap_or("").trim().is_empty()
        {
            return;
        }
        let mut md = format!(
            "# Gateway Handoff Snapshot (auto-archived on {:?})\n\n## Status\n- Task: `{}`\n- Summary: {}\n",
            task.state,
            task.id.0,
            task.summary.as_deref().unwrap_or("(none)")
        );
        if !changes.touched_files.is_empty() {
            md.push_str("\n## Modified Files\n");
            for f in &changes.touched_files {
                md.push_str(&format!(
                    "- `{}` ({}, +{} / -{})\n",
                    f.path, f.source, f.additions, f.deletions
                ));
            }
        }
        if !changes.tool_evidence.trim().is_empty() {
            md.push_str("\n## Executed Tools & Diffs\n");
            md.push_str(changes.tool_evidence.trim());
            md.push('\n');
        }
        if let Some(text) = last_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            md.push_str("\n## Last Assistant Progress\n");
            md.push_str(text);
            md.push('\n');
        }
        let (clean, _) = crate::mcp::reducer::redact_secrets(&md);
        let _ = self.save_report(&task.id, &clean).await;
    }

    /// Structured attempt/failover provenance when a run task switched
    /// executors (`attempts.len() > 1`), so the Lead always sees the original
    /// agent/model, why it stopped, and who took over.
    pub(crate) async fn task_failover_json(&self, id: &TaskId) -> Option<Value> {
        let rows = self.attempts(id).await.ok()?;
        if rows.len() <= 1 {
            return None;
        }
        let first = &rows[0];
        let current = rows.last()?;
        Some(json!({
            "attempts_count": rows.len(),
            "initial_agent": first.agent,
            "initial_model": first.model,
            "initial_end_reason": first.end_reason,
            "current_agent": current.agent,
            "current_model": current.model,
            "current_attempt": current.n,
            "attempts": rows.iter().map(|r| json!({
                "n": r.n,
                "agent": r.agent,
                "model": r.model,
                "asid": r.asid,
                "end_reason": r.end_reason,
            })).collect::<Vec<_>>(),
        }))
    }

    pub(crate) fn pending_queued_sends(&self, task_id: &TaskId) -> u32 {
        self.live
            .lock()
            .ok()
            .and_then(|live| live.queued_sends.get(task_id).map(|(n, _)| *n))
            .unwrap_or(0)
    }

    pub(crate) fn take_queued_sends(&self, task_id: &TaskId) -> u32 {
        self.live
            .lock()
            .ok()
            .and_then(|mut live| live.queued_sends.remove(task_id).map(|(n, _)| n))
            .unwrap_or(0)
    }

    /// Clear `queued_sends` once the adapter's inbox has drained and the queued
    /// prompt has already entered the session's timeline as a follow-up user turn.
    pub(crate) async fn refresh_queued_sends_before_complete(
        &self,
        state: &AppState,
        task_id: &TaskId,
    ) {
        let Some((_, first_queued_ms)) = self
            .live
            .lock()
            .ok()
            .and_then(|live| live.queued_sends.get(task_id).copied())
            .filter(|(n, _)| *n > 0)
        else {
            return;
        };
        let Ok(Some(task)) = self.store.get(task_id).await else {
            return;
        };
        let TaskBinding::AgentSession { agent_id, asid } = &task.binding else {
            return;
        };
        let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
            return;
        };
        if manager
            .agent()
            .get_inbox(asid)
            .await
            .is_ok_and(|items| !items.is_empty())
        {
            return;
        }
        let items = manager
            .agent()
            .get_timeline(asid, SUMMARY_ITEMS)
            .await
            .unwrap_or_default();
        let started_follow_up = items.iter().any(|item| {
            item.role == TimelineRole::User
                && item.updated_ms >= first_queued_ms
                && !matches!(
                    &item.part,
                    AgentPart::Text { text }
                        if crate::agents::ports::agent::task_notice_body(text).is_some()
                )
        });
        if started_follow_up {
            self.take_queued_sends(task_id);
        }
    }

    pub(crate) fn find_send_receipt(
        &self,
        by: &TaskPrincipal,
        task_id: &str,
        idempotency_key: &str,
    ) -> Option<(TaskView, &'static str)> {
        let live = self.live.lock().ok()?;
        live.send_receipts
            .iter()
            .find(|((owner, tid, key), _, _)| {
                owner == by && tid == task_id && key == idempotency_key
            })
            .map(|(_, _, receipt)| receipt.clone())
    }

    pub(crate) async fn find_auto_send_receipt(
        &self,
        by: &TaskPrincipal,
        task_id: &str,
        auto_key: &str,
        window_ms: u64,
    ) -> Option<(TaskView, &'static str)> {
        let cutoff = now_ms().saturating_sub(window_ms);
        let cached = {
            let live = self.live.lock().ok()?;
            live.send_receipts
                .iter()
                .rev()
                .find(|((owner, tid, key), at_ms, _)| {
                    owner == by && tid == task_id && key == auto_key && *at_ms >= cutoff
                })
                .map(|(_, _, receipt)| receipt.clone())
        }?;
        let current = self.store.get(&TaskId(task_id.to_owned())).await.ok()??;
        if matches!(
            current.state,
            TaskState::Queued | TaskState::Dispatching | TaskState::Working
        ) && current.seq >= cached.0.seq
        {
            Some(cached)
        } else {
            None
        }
    }

    pub(crate) fn remember_send_receipt(
        &self,
        by: TaskPrincipal,
        task_id: String,
        idempotency_key: String,
        receipt: (TaskView, &'static str),
    ) {
        const MAX_SEND_RECEIPTS: usize = 256;
        let at_ms = now_ms();
        if let Ok(mut live) = self.live.lock() {
            if live.send_receipts.len() >= MAX_SEND_RECEIPTS {
                live.send_receipts.pop_front();
            }
            live.send_receipts
                .push_back(((by, task_id, idempotency_key), at_ms, receipt));
        }
    }

    /// Warn when open sibling tasks in the same run/parent/workspace declare
    /// overlapping `scope` paths so parallel Bots sharing a checkout do not
    /// silently clobber the same files.
    pub(crate) async fn overlapping_scope_warnings(
        &self,
        exclude: &TaskId,
        run_id: Option<&str>,
        parent: Option<&TaskId>,
        cwd: Option<&str>,
        scope: &[String],
    ) -> Vec<Value> {
        if scope.is_empty() {
            return Vec::new();
        }
        let Ok(open) = self
            .store
            .list(TaskFilter {
                states: Some(OPEN_STATES.to_vec()),
                limit: 100,
                ..Default::default()
            })
            .await
        else {
            return Vec::new();
        };
        let norm = |p: &str| {
            p.trim()
                .trim_start_matches("./")
                .trim_end_matches('/')
                .to_owned()
        };
        let paths_overlap = |a: &str, b: &str| {
            let (na, nb) = (norm(a), norm(b));
            if na.is_empty() || nb.is_empty() {
                return false;
            }
            na == nb
                || na
                    .strip_prefix(&nb)
                    .is_some_and(|rest| rest.starts_with('/'))
                || nb
                    .strip_prefix(&na)
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        let mut warnings = Vec::new();
        for sibling in open {
            if sibling.id == *exclude || sibling.kind != TaskKind::Delegation {
                continue;
            }
            let same_context = if let Some(rid) = run_id {
                self.run_of(&sibling.id).await.ok().flatten().as_deref() == Some(rid)
            } else {
                (parent.is_some() && sibling.parent.as_ref() == parent)
                    || (cwd.is_some() && sibling.cwd.as_deref() == cwd)
            };
            if !same_context {
                continue;
            }
            let Some(sib_spec) = self.spec_of(&sibling.id).await.ok().flatten() else {
                continue;
            };
            let Some(sib_scope) = sib_spec.scope else {
                continue;
            };
            let mut overlaps = Vec::new();
            for want in scope {
                if sib_scope.iter().any(|held| paths_overlap(want, held))
                    && !overlaps.contains(want)
                {
                    overlaps.push(want.clone());
                }
            }
            if !overlaps.is_empty() {
                let title = self.title_of(&sibling).unwrap_or_else(|| {
                    marker::title(
                        sibling.label.as_deref(),
                        sibling.session_title.as_deref(),
                        &sibling.goal,
                    )
                });
                warnings.push(json!({
                    "task_id": sibling.id.0,
                    "state": sibling.state,
                    "title": title,
                    "overlapping_paths": overlaps,
                }));
            }
        }
        warnings
    }

    /// Move task `id` as its agent would (a turn began or ended), through
    /// the publishing store.
    #[cfg(test)]
    pub(crate) async fn move_for_test(
        &self,
        id: &TaskId,
        to: TaskState,
        summary: Option<&str>,
    ) -> Task {
        let mut moved = change(to);
        moved.summary = summary.map(str::to_owned);
        self.store().transition(id, moved).await.unwrap()
    }

    pub(crate) async fn latest_device_cwd(
        &self,
        device: &TaskPrincipal,
    ) -> anyhow::Result<Option<String>> {
        self.store.latest_device_cwd(device).await
    }

    fn store(&self) -> Publishing<'_> {
        Publishing(self)
    }

    /// Hand `request.goal` to an agent on this machine in a new session.
    ///
    /// The task is recorded before the session exists, so a store that
    /// refuses the task leaves no session behind; once the session exists,
    /// any later failure interrupts it (best effort) and fails the task.
    #[cfg(test)]
    pub(crate) async fn delegate(
        &self,
        state: &AppState,
        by: Requested,
        request: DelegateRequest,
    ) -> Result<TaskView, TaskError> {
        self.delegate_in_session(state, by, request, None, None, false, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn delegate_in_session(
        &self,
        state: &AppState,
        by: Requested,
        request: DelegateRequest,
        existing: Option<&str>,
        display_goal: Option<&str>,
        auto_approve: bool,
        extra_instruction: Option<&str>,
    ) -> Result<TaskView, TaskError> {
        self.delegate_with(
            state,
            by,
            request,
            existing,
            display_goal,
            auto_approve,
            extra_instruction,
            None,
        )
        .await
    }

    /// [`Self::delegate_in_session`], for run `seat.run_id` as `seat.role`
    /// when `seat` is given: the task is filed under the run before its
    /// session exists, and its first attempt gets a run credential of its
    /// own, minted before the session is opened and recorded for it before
    /// its first prompt (a person's session the run takes over is recorded
    /// without one: its next load gives it one). Work for another computer
    /// is not seated: that computer's own credentials apply to it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn delegate_with(
        &self,
        state: &AppState,
        by: Requested,
        request: DelegateRequest,
        existing: Option<&str>,
        display_goal: Option<&str>,
        auto_approve: bool,
        extra_instruction: Option<&str>,
        seat: Option<&super::attempts::RunSeat>,
    ) -> Result<TaskView, TaskError> {
        if !is_self(
            request.machine.as_deref(),
            &self.machine_id,
            &state.config.label,
            &state.peers.selectors(),
        ) {
            if !request.attachments.is_empty() {
                return Err(TaskError::AttachmentsUnsupported);
            }
            let wanted = request.machine.clone().unwrap_or_default();
            let Some(peer) = state.peers.resolve(&wanted).await else {
                let known = state.peers.names();
                return Err(TaskError::UnknownMachine { wanted, known });
            };
            self.allow_forwarding(&by, &peer.name).await?;
            return crate::fleet::mirror::delegate_with_auto_approve(
                state,
                by,
                peer,
                request,
                auto_approve.then_some(true),
            )
            .await;
        }
        if let Some(id) = request.session_id.as_deref() {
            if !state.config.sessions.iter().any(|session| session.id == id) {
                return Err(TaskError::TerminalUnknown(id.to_owned()));
            }
        }
        if let Some(kind) = request.agent_id.as_deref() {
            // Agents are no longer started in terminal panes: a pane delivery,
            // or a terminal agent no session adapter serves, is refused
            // before anything is recorded.
            if request.delivery == Some(Delivery::Pane)
                || (state.agent_runtime.manager_for_agent(kind).await.is_none()
                    && !AGENT_PREFERENCE.contains(&kind)
                    && crate::agents::tasks::is_known_agent_kind(
                        kind,
                        &state.config.agent_commands,
                    ))
            {
                return Err(TaskError::PaneAgentsUnsupported(kind.to_owned()));
            }
        }
        // Work another computer handed here may not hold this computer's
        // shared agent credential: its session gets a token of its own,
        // bound to this task (`mcp::session_tokens`), on an agent that can
        // give one session its own MCP servers. Any other refusal of
        // forwarding (an unresolved lineage) stays a refusal.
        let scoped = match self.allow_forwarding(&by, "shared agent runtime").await {
            Ok(()) => false,
            Err(TaskError::DelegationLoop(_)) => true,
            Err(_) => return Err(TaskError::DelegationScopeUnsupported),
        };
        if scoped
            && (existing.is_some()
                || !request.computer_ids.is_empty()
                || !crate::mcp::inject::enabled(&state.config))
        {
            return Err(TaskError::DelegationScopeUnsupported);
        }
        let manager = if scoped && request.agent_id.is_none() {
            scoped_agent(state).await?
        } else {
            agent_for(state, request.agent_id.as_deref()).await?
        };
        if scoped && !manager.agent().scoped_session_credentials() {
            return Err(TaskError::DelegationScopeUnsupported);
        }
        let agent_id = manager.agent().kind();
        let existing_session = if let Some(asid) = existing {
            let info = manager.sessions().get_session(asid).await?;
            if is_running(info.status) {
                let msg = if seat
                    .is_some_and(|s| s.role == crate::orchestration::kernel::types::Role::Lead)
                {
                    "Wait for this session to become idle before enabling orchestration"
                } else {
                    "Wait for this session to finish its active turn before reusing it"
                };
                return Err(AgentError::InvalidRequest(msg.into()).into());
            }
            Some(info)
        } else {
            None
        };
        let has_mcp = if seat.is_some() {
            manager.agent().supports_run_mcp_servers()
        } else {
            manager.agent().adds_mcp_servers()
        };
        if !request.computer_ids.is_empty()
            && (!has_mcp || !crate::mcp::inject::enabled(&state.config))
        {
            return Err(crate::agents::ports::agent::AgentError::InvalidRequest(
                "Computer tools are unavailable for this agent".into(),
            )
            .into());
        }
        // Checked before anything is made: a reference the prompt would
        // refuse is a refusal here, never a failed task and a stray session.
        if !request.attachments.is_empty() {
            let uploads = crate::uploads_dir()
                .map_err(|_| TaskError::InvalidAttachment("no upload directory".into()))?;
            crate::agents::use_cases::prompt_service::checked_attachments(
                manager.agent().attachment_mode(),
                &request.attachments,
                &uploads,
            )
            .map_err(|error| TaskError::InvalidAttachment(error.to_string()))?;
        }
        let variant = request
            .variant
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let model = match request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => {
                let mut catalog = manager
                    .sessions()
                    .get_catalog(request.cwd.as_deref())
                    .await?;
                // An ACP agent lists models only inside a session: use the
                // list its last session showed, and with none at all let the
                // agent judge the model rather than refuse it here.
                crate::agents::session_defaults::with_cached_models(
                    &state.db,
                    agent_id,
                    manager.version(),
                    &mut catalog,
                )
                .await;
                Some(if catalog.models.is_empty() {
                    crate::agents::session_defaults::unlisted_model(agent_id, id, variant)
                } else {
                    resolve_model(&catalog.models, id, variant)
                        .ok_or_else(|| TaskError::UnknownModel(id.to_owned()))?
                        .map_err(|(wanted, offered)| TaskError::UnknownVariant {
                            wanted,
                            offered,
                        })?
                })
            }
            None => None,
        };
        let now = now_ms();
        let task = self
            .record_with_spec(
                &Task {
                    id: TaskId::new(),
                    kind: TaskKind::Delegation,
                    goal: request.goal.clone(),
                    cwd: request.cwd.clone(),
                    binding: TaskBinding::None,
                    state: TaskState::Queued,
                    summary: None,
                    exit_code: None,
                    created_by: by.by,
                    created_ms: now,
                    updated_ms: now,
                    seq: 0,
                    parent: by.parent,
                    origin: by.origin,
                    label: request.label.clone(),
                    requester_name: by.name,
                    session_title: None,
                    mentions: request.mentions.clone(),
                    client_ref: request.client_ref.clone(),
                    requester_server_id: by.server_id.clone(),
                    reopened_ms: None,
                    reopen_count: 0,
                },
                request.spec.as_ref(),
            )
            .await?;
        // Configure the shared provider before starting a native thread so its
        // initial tool catalog includes Muqun. No extra MCP process is started.
        if !scoped
            && (seat.is_none()
                || existing_session.is_some()
                || !manager.agent().scoped_session_credentials())
            && manager.agent().adds_mcp_servers()
            && crate::mcp::inject::enabled(&state.config)
        {
            if let Err(error) = crate::mcp::inject::prepare_session_agent(
                &state.config,
                state.mcp_tokens.as_ref(),
                manager.agent().as_ref(),
                request.cwd.as_deref(),
            )
            .await
            {
                let error = TaskError::from(error);
                self.record_failure(&task, noted(TaskState::Failed, error.to_string()))
                    .await;
                if seat.is_some() {
                    self.unseat(state, &task.id).await;
                }
                return Err(error);
            }
        }
        let first_attempt = super::attempts::AttemptSpec {
            agent: agent_id.to_owned(),
            model: request.model.clone(),
            variant: variant.map(str::to_owned),
            cwd: request.cwd.clone(),
            ..Default::default()
        };
        // A run's session: filed, its attempt claimed and its credential
        // minted before the session exists.
        let run_credential = match seat {
            Some(seat) => match self
                .seat_first_attempt(
                    state,
                    &task,
                    seat,
                    agent_id,
                    manager.agent().scoped_session_credentials(),
                    &first_attempt,
                    existing,
                )
                .await
            {
                Ok(minted) => minted,
                Err(error) => {
                    let ended = match error {
                        TaskError::RunClosed => TaskState::Cancelled,
                        _ => TaskState::Failed,
                    };
                    self.record_failure(&task, noted(ended, error.to_string()))
                        .await;
                    self.unseat(state, &task.id).await;
                    return Err(error);
                }
            },
            None => None,
        };
        let credential = match &run_credential {
            Some(minted) => super::attempts::SessionCredential::Run(&minted.servers),
            None if scoped => super::attempts::SessionCredential::Task,
            None => super::attempts::SessionCredential::Shared,
        };
        let opening = super::attempts::Opening {
            existing: existing_session,
            cwd: request.cwd.as_deref(),
            model: model.as_ref(),
            mode: request.mode.as_deref(),
            auto_approve,
            credential,
            extra_instruction,
        };
        let super::attempts::Opened {
            asid,
            binding,
            session_title: initial_session_title,
            unannounced,
            prompt_sentence,
        } = match self.open_session(state, &task, &manager, opening).await {
            Ok(opened) => opened,
            Err(error) => {
                self.record_failure(&task, noted(TaskState::Failed, error.to_string()))
                    .await;
                if seat.is_some() {
                    self.unseat(state, &task.id).await;
                }
                return Err(match error {
                    TaskError::Agent(error @ AgentError::NotAvailable(_)) => {
                        TaskError::SessionRefused(error)
                    }
                    error => error,
                });
            }
        };
        let dispatched = async {
            let dispatching = TaskChange {
                binding: Some(binding.clone()),
                note: unannounced.clone(),
                session_title: initial_session_title.clone(),
                ..change(TaskState::Dispatching)
            };
            self.store().transition(&task.id, dispatching).await?;
            self.record_first_attempt(&task.id, &binding, &first_attempt)
                .await;
            if let Some(seat) = seat {
                self.seat_session(
                    state,
                    &task.id,
                    seat,
                    agent_id,
                    manager.agent().scoped_session_credentials(),
                    &asid.0,
                    run_credential.as_ref(),
                )
                .await?;
            }
            if existing.is_some() {
                let _ = self.supersede_older_session_tasks(&asid.0, &task.id).await;
                if seat.is_none() {
                    crate::mcp::run_tokens::release_reused_ordinary_session(
                        state, agent_id, &asid.0,
                    )
                    .await;
                }
                // Seating a reused session (even after its previous task is
                // already Done), or reusing a session whose previous run or
                // attempt has ended, updates or releases the credential its
                // live child process was started with. Refresh before sending
                // the prompt so an idle live child reloads cleanly; a failed
                // refresh aborts before sending the takeover prompt.
                if manager.agent().scoped_session_credentials()
                    && (seat.is_some()
                        || crate::mcp::run_tokens::session_released(&state.db, agent_id, &asid.0)
                            .await)
                {
                    manager.agent().refresh_session_credentials(&asid.0).await?;
                }
            }
            self.bind_session(&asid.0, &task.id);
            if let Some(title) = initial_session_title.as_deref() {
                self.session_named(&asid.0, title).await;
            }
            // The goal alone: how to say it ended is the MCP server's, which
            // the agent's service is given now if it does not have it.
            let context = crate::agents::computer_context::context(state, &request.computer_ids)
                .await
                .map_err(crate::agents::ports::agent::AgentError::from)?;
            let goal = if let Some(context) = context {
                crate::agents::computer_context::require_ready(
                    manager.agent().as_ref(),
                    &asid.0,
                    request.cwd.as_deref(),
                )
                .await
                .map_err(crate::agents::ports::agent::AgentError::from)?;
                format!("{}\n\n{}", request.goal, context)
            } else {
                request.goal.clone()
            };
            let goal = match &prompt_sentence {
                Some(sentence) => crate::mcp::inject::with_task_sentence(&goal, sentence),
                None => goal,
            };
            manager
                .prompts()
                .send_prompt_with_display(
                    &asid,
                    &goal,
                    display_goal.unwrap_or(&request.goal),
                    &request.attachments,
                    None,
                )
                .await?;
            let task = self
                .store()
                .transition(&task.id, change(TaskState::Working))
                .await?;
            Ok::<_, TaskError>(task)
        };
        match dispatched.await {
            Ok(task) => Ok(self
                .present(&self.settle_if_finished(state, task).await)
                .await),
            // The follower moved the task first, from the session's own events
            // (it failed, was interrupted or already finished): the task and
            // its session exist and the task says where it stands. Nothing
            // to interrupt.
            Err(error) if is_illegal_transition(&error) => {
                let now = self.store.get(&task.id).await?.ok_or(TaskError::NotFound)?;
                if !matches!(now.state, TaskState::Queued | TaskState::Dispatching) {
                    return Ok(self.present(&now).await);
                }
                Err(error)
            }
            Err(error) => {
                if existing.is_none() {
                    if let Err(interrupt) = manager.prompts().interrupt(&asid).await {
                        tracing::warn!(
                            "task {}: could not stop the session: {interrupt}",
                            task.id.0
                        );
                    }
                }
                let failed = TaskChange {
                    binding: Some(binding),
                    ..noted(TaskState::Failed, error.to_string())
                };
                self.record_failure(&task, failed).await;
                if seat.is_some() {
                    self.unseat(state, &task.id).await;
                }
                Err(error)
            }
        }
    }
}

/// The computers a task's agent is told about: for a task the owner opened
/// here, the linked computers and the ones the owner named; a task another
/// computer sent over is told nothing (one hop, and no further names).
pub(crate) async fn fleet_line(state: &AppState, task: &Task) -> Option<String> {
    if task.origin != TaskOrigin::Device {
        return None;
    }
    crate::fleet::manifest::prompt_line(state, &task.mentions).await
}

impl TaskService {
    /// Move `task` as `to` says, through whatever states lie between
    /// (Queued passes Dispatching, Waiting passes Working), reading the
    /// task's current state first. The steps carry `to`'s source.
    pub(crate) async fn move_to(&self, task: &TaskId, to: TaskChange) -> Result<Task, TaskError> {
        // A verified new generation is one atomic transition, including a
        // peer that completed and reopened between two Working snapshots.
        if to.reopen {
            return Ok(self.store().transition(task, to).await?);
        }
        let now = self.store.get(task).await?.ok_or(TaskError::NotFound)?;
        for step in steps_between(now.state, to.to) {
            let step = TaskChange {
                to: step,
                source: to.source.clone(),
                ..Default::default()
            };
            self.store().transition(task, step).await?;
        }
        Ok(self.store().transition(task, to).await?)
    }

    /// A just-dispatched task whose session already finished its turn (its
    /// idle event came before the task was Working, when the follower could
    /// not settle it): settled now (see [`turn_end`]), not at the driver's
    /// next pass.
    async fn settle_if_finished(&self, state: &AppState, task: Task) -> Task {
        let Some(done) = self.finished_change(state, &task).await else {
            return task;
        };
        match self.settle(&task, done).await {
            Ok(done) => done,
            Err(error) => {
                tracing::debug!(task = %task.id.0, %error, "a finished task was not settled");
                self.store
                    .get(&task.id)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(task)
            }
        }
    }

    /// Store a new task as it is given, and publish it.
    pub(crate) async fn record(&self, task: &Task) -> Result<Task, TaskError> {
        self.record_with_spec(task, None).await
    }

    /// [`record`](Self::record) with the task's work spec, stored in the
    /// write that creates the task: whoever sees the task sees its spec.
    pub(crate) async fn record_with_spec(
        &self,
        task: &Task,
        spec: Option<&crate::orchestration::kernel::types::WorkSpec>,
    ) -> Result<Task, TaskError> {
        let spec = spec
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| TaskError::Store(error.into()))?;
        Ok(self.store().insert_with_spec(task, spec.as_deref()).await?)
    }

    /// One `task.updated` with `task`'s current view, though nothing about
    /// it moved: what its view derives (a mirror's `peer_reachable`) did.
    pub(crate) async fn republish(&self, task: &Task) {
        let task = match self.store.get(&task.id).await {
            Ok(Some(now)) => now,
            _ => task.clone(),
        };
        let _ = self.events.send(TaskDomainEvent::Updated {
            task: Box::new(self.present(&task).await),
            seq: task.seq,
        });
    }

    /// Whether `task` mirrors a task on a computer that has not answered lately.
    fn peer_quiet(&self, task: &Task) -> bool {
        match &task.binding {
            TaskBinding::Peer { peer_id, .. } => !self.presence.of(peer_id, now_ms()).0,
            _ => false,
        }
    }

    /// [`Self::move_to`], logging instead of failing: the caller is already
    /// reporting an error. The failure's note is its summary, unless it has one.
    pub(crate) async fn record_failure(&self, task: &Task, mut failed: TaskChange) {
        if failed.summary.is_none() {
            failed.summary = failed
                .note
                .as_deref()
                .map(|note| one_line(note, SUMMARY_CHARS));
        }
        if let Err(store) = self.move_to(&task.id, failed).await {
            tracing::warn!("task {}: could not record the failure: {store}", task.id.0);
        }
    }

    /// Wait up to `timeout` (1..=45 s) for the task to move: to done, failed
    /// or cancelled, to waiting on the user, or (a delegation) to
    /// `idle_unconfirmed`, its agent stopped without saying it is finished. A
    /// command's answer carries what it printed so far; a session
    /// delegation's, done or paused, the agent's last message (`answer`).
    pub(crate) async fn wait(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        id: &TaskId,
        timeout: Duration,
    ) -> Result<Waited, TaskError> {
        let deadline = Instant::now() + timeout.clamp(MIN_WAIT, MAX_WAIT);
        let task = self.owned(by, id).await?;
        let view = match &task.binding {
            _ if task.state.is_terminal()
                && !(task.kind == TaskKind::Command
                    && matches!(task.binding, TaskBinding::Peer { .. })) =>
            {
                self.present(&task).await
            }
            TaskBinding::Pane { .. } if task.kind == TaskKind::Delegation => {
                self.wait_published(&task.id, deadline).await?
            }
            // A mirror whose computer is quiet is answered at once, saying
            // so (`peer_reachable: false`); the agent decides (§10.14).
            TaskBinding::Peer { .. } if self.peer_quiet(&task) => self.present(&task).await,
            // A command on another computer: its tail and exit code come
            // from there once it has ended, or live for a named resident command.
            TaskBinding::Peer { .. } if task.kind == TaskKind::Command => {
                let mut view = self.wait_published(&task.id, deadline).await?;
                let mut stdout_tail = None;
                if view.state.is_terminal() || task.label.is_some() {
                    if let Some(now) = self.task(&task.id).await.ok().flatten() {
                        if let Some((code, tail)) =
                            crate::fleet::mirror::command_result(state, &now).await
                        {
                            stdout_tail = Some(tail);
                            if let Some(updated) = self.task(&task.id).await.ok().flatten() {
                                view = self.present(&updated).await;
                            }
                            view.exit_code = view.exit_code.or(code);
                        }
                    }
                }
                return Ok(Waited {
                    task: view,
                    stdout_tail,
                    answer: None,
                });
            }
            TaskBinding::Peer { .. } => self.wait_published(&task.id, deadline).await?,
            TaskBinding::Pane { .. } => {
                let handle = self.poll_command(state, &task, deadline).await?;
                return Ok(Waited {
                    task: self.present(&handle.task).await,
                    stdout_tail: Some(handle.stdout_tail),
                    answer: None,
                });
            }
            TaskBinding::AgentSession { agent_id, asid } => {
                self.wait_session(state, task.clone(), agent_id, asid, deadline)
                    .await?
            }
            TaskBinding::None => self.present(&task).await,
        };
        let now_task = self
            .store
            .get(&task.id)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| task.clone());
        let answer = if let Some(frozen) = self.turn_settled_note(&now_task).await {
            Some(frozen)
        } else {
            let completion = self.completion_event(&now_task).await;
            let completion_at_ms = completion.as_ref().map(|(at_ms, _)| *at_ms);
            let note = completion.map(|(_, note)| note);
            match &view.binding {
                TaskBinding::AgentSession { .. }
                    if matches!(view.state, TaskState::Done | TaskState::IdleUnconfirmed) =>
                {
                    let timeline_answer =
                        task_timeline_answer(state, &now_task, completion_at_ms).await;
                    match (timeline_answer, note) {
                        (Some(a), Some(n)) => {
                            if a.contains(n.trim())
                                || a.trim().chars().count() >= n.trim().chars().count()
                            {
                                Some(a)
                            } else {
                                Some(n)
                            }
                        }
                        (Some(a), None) => Some(a),
                        (None, Some(n)) => Some(n),
                        (None, None) => None,
                    }
                }
                _ => note,
            }
        };
        // A Lead's own wait handed it a Bot's result: its run hears of it.
        crate::orchestration::kernel::feed::waited(state, by, &view).await;
        Ok(Waited {
            task: view,
            stdout_tail: None,
            answer,
        })
    }

    async fn wait_session(
        &self,
        state: &AppState,
        mut task: Task,
        agent_id: &str,
        asid: &str,
        deadline: Instant,
    ) -> Result<TaskView, TaskError> {
        // Subscribe before reading the session, so nothing falls between.
        let mut events = state.agent_runtime.subscribe_events();
        let mut task_events = self.events.subscribe();
        task = self.store.get(&task.id).await?.ok_or(TaskError::NotFound)?;
        if task.state.is_terminal() {
            return Ok(self.present(&task).await);
        }
        let manager = session_manager(state, agent_id, asid).await?;
        let since = task.reopened_ms.unwrap_or(task.created_ms);
        let mut pending: VecDeque<_> = snapshot(&manager, asid, since, task.state).await?.into();
        let mut seen_busy = false;
        loop {
            let event = match pending.pop_front() {
                Some(event) => event,
                None => tokio::select! {
                    // Explicit completion/cancellation can arrive without an
                    // agent status change. The ledger is authoritative.
                    update = task_events.recv() => {
                        match update {
                            Ok(TaskDomainEvent::Updated { task: updated, .. })
                                if updated.task_id == task.id.0 => {}
                            Err(RecvError::Lagged(_)) => {}
                            Err(RecvError::Closed) => return self.own_view(&task.id).await,
                            _ => continue,
                        }
                        task = self.store.get(&task.id).await?.ok_or(TaskError::NotFound)?;
                        if task.state.is_terminal() || paused(task.state) {
                            return Ok(self.present(&task).await);
                        }
                        continue;
                    }
                    event = events.recv() => match event {
                    Ok(event) => event,
                    // Skipped events may have held the busy spell: ask again.
                    Err(RecvError::Lagged(_)) => {
                        pending.extend(snapshot(&manager, asid, since, task.state).await?);
                        continue;
                    }
                    Err(RecvError::Closed) => return self.own_view(&task.id).await,
                    },
                    _ = tokio::time::sleep_until(deadline) => return self.own_view(&task.id).await,
                },
            };
            let to = match step(&event, asid) {
                Step::Stay => continue,
                Step::Busy => {
                    seen_busy = true;
                    continue;
                }
                Step::Idle if !seen_busy => continue,
                Step::Idle => {
                    if self.on_session_idle(state, &task, asid).await {
                        continue;
                    }
                    turn_end(&turn_timeline(&manager, asid, &task).await)
                }
                Step::Failed(error) => match self
                    .on_session_end(
                        state,
                        &task,
                        asid,
                        super::attempts::SessionEnd::Failed(error.as_ref()),
                    )
                    .await
                {
                    Some(to) => to,
                    None => failed_change(&manager, &task, error.as_ref()).await,
                },
                Step::Permission {
                    action,
                    tool,
                    prompt,
                } => permission_waiting(&manager, &task, &action, tool.as_deref(), &prompt).await,
                Step::Form(title) => form_waiting(&manager, &task, &title).await,
                Step::Interrupted => self
                    .on_session_end(
                        state,
                        &task,
                        asid,
                        super::attempts::SessionEnd::Interrupted { by_follower: false },
                    )
                    .await
                    .unwrap_or_else(|| {
                        noted(
                            TaskState::Cancelled,
                            "it was cancelled because its agent session was interrupted.",
                        )
                    }),
                Step::Move(to) => *to,
            };
            if to.to == task.state {
                // The follower may have moved it since it was read (a paused
                // task working again).
                let now = self.store.get(&task.id).await?.ok_or(TaskError::NotFound)?;
                if now.state == task.state {
                    // Still waiting on the user, or still paused: say so now,
                    // there is nothing to wait for until someone acts.
                    if paused(task.state) {
                        return Ok(self.present(&task).await);
                    }
                    continue;
                }
                task = now;
            }
            task = match self.settle(&task, to).await {
                Ok(task) => {
                    if matches!(task.state, TaskState::Failed | TaskState::IdleUnconfirmed) {
                        self.ensure_interrupted_handoff_report(state, &task).await;
                    }
                    task
                }
                // Moved meanwhile (another waiter, a cancel): that is the answer.
                Err(error) if is_illegal_transition(&error) => {
                    let now = self.store.get(&task.id).await?.ok_or(TaskError::NotFound)?;
                    return Ok(self.present(&now).await);
                }
                Err(error) => return Err(error),
            };
            if task.state.is_terminal() || paused(task.state) {
                return Ok(self.present(&task).await);
            }
        }
    }

    /// Wait for the task to be recorded as finished, waiting on the user or
    /// paused (by whoever moves it), or -- a mirror -- for its computer to go
    /// quiet, or for `deadline`; the task as it then stands.
    async fn wait_published(&self, id: &TaskId, deadline: Instant) -> Result<TaskView, TaskError> {
        let settled =
            |task: &Task| task.state.is_terminal() || paused(task.state) || self.peer_quiet(task);
        // Subscribe before reading, so nothing falls between.
        let mut events = self.events.subscribe();
        loop {
            let task = self.store.get(id).await?.ok_or(TaskError::NotFound)?;
            if settled(&task) {
                return Ok(self.present(&task).await);
            }
            loop {
                match tokio::time::timeout_at(deadline, events.recv()).await {
                    Ok(Ok(TaskDomainEvent::Updated { task, .. })) if task.task_id == id.0 => break,
                    Ok(Ok(_)) => {}
                    Ok(Err(RecvError::Lagged(_))) => break,
                    Ok(Err(RecvError::Closed)) | Err(_) => return Ok(self.present(&task).await),
                }
            }
        }
    }

    /// Move `task` as `to` says, through the states between (a task waiting
    /// on the user that finishes passes Working; so does an unconfirmed idle
    /// one that fails) -- unless it is blocked and stays ([`Self::holds`]):
    /// then it is answered as it stands.
    pub(crate) async fn settle(&self, task: &Task, to: TaskChange) -> Result<Task, TaskError> {
        if self.holds(task, to.to).await {
            return Ok(self
                .store
                .get(&task.id)
                .await?
                .unwrap_or_else(|| task.clone()));
        }
        let moved = self.move_to(&task.id, to).await?;
        if matches!(moved.state, TaskState::IdleUnconfirmed | TaskState::Failed) {
            self.ingest_staged_report_if_present(&moved.id).await;
        }
        Ok(moved)
    }

    /// `Summary`: the task as it stands. `Timeline`: the agent session's
    /// items after `cursor`, the last [`TIMELINE_PAGE`] of them, and the
    /// cursor to read on from.
    #[cfg(test)]
    pub(crate) async fn read(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        id: &TaskId,
        what: ReadWhat,
        cursor: Option<u64>,
    ) -> Result<Value, TaskError> {
        self.read_observed(state, by, id, what, cursor)
            .await
            .map(|(_, value)| value)
    }

    /// Keep the exact snapshot returned to an MCP reader, so acknowledging
    /// that result cannot consume a newer completion that arrived meanwhile.
    #[cfg(test)]
    pub(crate) async fn read_observed(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        id: &TaskId,
        what: ReadWhat,
        cursor: Option<u64>,
    ) -> Result<(Task, Value), TaskError> {
        self.read_observed_with_limit(state, by, id, what, cursor, None)
            .await
    }

    pub(crate) async fn read_observed_with_limit(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        id: &TaskId,
        what: ReadWhat,
        cursor: Option<u64>,
        limit: Option<usize>,
    ) -> Result<(Task, Value), TaskError> {
        let task = self.owned(by, id).await?;
        let value = self
            .read_task(state, task.clone(), what, cursor, limit)
            .await?;
        Ok((task, value))
    }

    /// [`read`](Self::read) of the task the caller is working on, which it
    /// did not create (a device did): the caller showed it is its own
    /// (`mcp::lineage::own_task`).
    pub(crate) async fn read_own_with_limit(
        &self,
        state: &AppState,
        id: &TaskId,
        what: ReadWhat,
        cursor: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Value, TaskError> {
        let task = self.store.get(id).await?.ok_or(TaskError::NotFound)?;
        self.read_task(state, task, what, cursor, limit).await
    }

    async fn read_task(
        &self,
        state: &AppState,
        mut task: Task,
        what: ReadWhat,
        cursor: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Value, TaskError> {
        if what == ReadWhat::Summary {
            use sha2::{Digest, Sha256};
            if !task.state.is_terminal() && matches!(task.binding, TaskBinding::Peer { .. }) {
                if crate::fleet::mirror::converge(state, &task).await {
                    if let Ok(Some(fresh)) = self.store.get(&task.id).await {
                        task = fresh;
                    }
                } else if self.progress_of(&task).is_none() {
                    crate::fleet::mirror::refresh_progress_if_missing(state, &task).await;
                    if let Ok(Some(fresh)) = self.store.get(&task.id).await {
                        task = fresh;
                    }
                }
            }
            let mut view = json!(self.present(&task).await);
            if let Some(usage) = session_usage_json(state, &task.binding).await {
                view["usage"] = usage;
            }
            let live_activity = session_activity_json(
                state,
                &task.binding,
                task.state,
                task.reopened_ms.unwrap_or(task.created_ms),
            )
            .await;
            if let Some(ref act) = live_activity {
                if act.get("stalled") == Some(&json!(true)) {
                    view["stalled"] = json!(true);
                }
            }
            let queued = self.pending_queued_sends(&task.id);
            if queued > 0 {
                view["pending_queued_messages"] = json!(queued);
            }
            if let Some(waiting_on) = self
                .waiting_state_json(state, &task.id, task.state, &task.binding)
                .await
            {
                view["waiting_on"] = waiting_on;
            }
            if self.has_report(&task.id).await {
                view["has_report"] = json!(true);
            }
            if let Some(failover) = self.task_failover_json(&task.id).await {
                view["failover"] = failover;
            }
            if REPORTED_STATES.contains(&task.state) {
                let is_review_task = self
                    .spec_of(&task.id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|s| {
                        s.purpose == crate::orchestration::kernel::types::WorkPurpose::Review
                    });
                if let Ok(Some(result)) = self.result_of(&task.id).await {
                    if result.review.is_some() {
                        view["review_source"] = json!(if is_review_task {
                            "independent_review_task"
                        } else {
                            "author_self_report"
                        });
                    }
                    view["result"] = json!(result);
                }
                if let Some(report) = super::notices::task_report_body(state, &task).await {
                    if view["summary"].as_str() != Some(report.as_str()) {
                        view["answer"] = json!(report);
                    }
                }
            }
            // Include transient progress and child counts, not only task.seq.
            // Compute cursor digest BEFORE live `elapsed_ms` and `activity.inactive_ms`
            // so repeated cursor reads of an unchanged open task still return `unchanged: true`.
            let digest = Sha256::digest(view.to_string().as_bytes());
            let revision = (u64::from_be_bytes(digest[..8].try_into().expect("eight bytes"))
                & ((1_u64 << 53) - 1))
                | 1;
            if cursor == Some(revision) {
                return Ok(json!({
                    "task_id": task.id.0, "state": task.state,
                    "cursor": revision, "unchanged": true,
                }));
            }
            if let Some(activity) = live_activity {
                view["activity"] = activity;
            }
            let start_ms = task.reopened_ms.unwrap_or(task.created_ms);
            let end_ms = if OPEN_STATES.contains(&task.state) {
                now_ms()
            } else {
                task.updated_ms
            };
            view["elapsed_ms"] = json!(end_ms.saturating_sub(start_ms));
            view["cursor"] = json!(revision);
            return Ok(view);
        }
        if matches!(task.binding, TaskBinding::Peer { .. }) {
            return crate::fleet::mirror::forward_read_timeline(state, &task, cursor, limit).await;
        }
        let TaskBinding::AgentSession { agent_id, asid } = &task.binding else {
            return Err(TaskError::NoTimeline);
        };
        let manager = session_manager(state, agent_id, asid).await?;
        let mut items = manager
            .agent()
            .get_timeline(asid, TIMELINE_READ)
            .await
            .unwrap_or_default();
        if items.is_empty() {
            if let Some(snapshot) = manager
                .mirror()
                .get_snapshot(&AgentSessionId(asid.clone()))
                .await
            {
                items = snapshot.timeline;
            }
        }
        if items.is_empty() {
            if let Ok(Some(preview)) = manager.agent().preview_timeline(asid, TIMELINE_READ).await {
                items = preview;
            }
        }
        // Adapters such as `AcpDriver::get_timeline` answer `seq = 0` on
        // direct reads. Number unsequenced rows monotonically so `cursor`
        // pagination works and an omitted `cursor` never drops every item.
        let mut numbered: Vec<(u64, &TimelineItem)> = Vec::with_capacity(items.len());
        let mut synth = 0u64;
        for item in &items {
            synth = if item.seq > synth {
                item.seq
            } else {
                synth + 1
            };
            numbered.push((synth, item));
        }
        let fresh: Vec<(u64, &TimelineItem)> = numbered
            .into_iter()
            .filter(|(seq, _)| cursor.is_none_or(|after| *seq > after))
            .collect();
        let cap = limit.map_or(TIMELINE_PAGE, |n| n.clamp(1, TIMELINE_PAGE));
        let page = &fresh[fresh.len().saturating_sub(cap)..];
        let next = page
            .iter()
            .map(|(seq, _)| *seq)
            .max()
            .unwrap_or(cursor.unwrap_or(0));
        let mut items: Vec<Value> = page.iter().map(|(_, item)| compact_item(item)).collect();
        // Newest first until the byte bound; at least the newest item.
        let mut used = 0;
        let kept = items
            .iter()
            .rev()
            .take_while(|item| {
                used += item.to_string().len() + 1;
                used <= TIMELINE_PAGE_BYTES
            })
            .count()
            .max(items.len().min(1));
        let left_out = items.len() - kept;
        items.drain(..left_out);
        let mut page = json!({ "task_id": task.id.0, "items": items, "cursor": next });
        if left_out > 0 {
            page["truncated"] = Value::Bool(true);
        }
        Ok(page)
    }

    /// Interrupt the agent (or Ctrl-C the command), best effort, and mark the
    /// task Cancelled: an agent or pane that cannot be reached must not keep
    /// a task open that its owner gave up on.
    pub(crate) async fn cancel(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        id: &TaskId,
    ) -> Result<TaskView, TaskError> {
        Ok(self.cancel_stopping(state, by, id).await?.0)
    }

    /// [`Self::cancel`], with what asking its work to stop came to.
    pub(crate) async fn cancel_stopping(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        id: &TaskId,
    ) -> Result<(TaskView, Result<(), String>), TaskError> {
        let task = self.owned(by, id).await?;
        if task.kind == TaskKind::Command {
            if let Some(ref name) = task.label {
                self.disable_resident_command(&task.created_by, name).await;
            }
        }
        if task.state.is_terminal() {
            return Ok((self.ended_as_seen(state, by, &task).await, Ok(())));
        }
        // The stored state is the truth: marked first, so an agent that
        // never answers the interrupt cannot keep the task open.
        let (cancel_source, cancel_note) = match by.kind {
            PrincipalKind::Assistant => (
                "assistant_cancel",
                "it was cancelled by the parent assistant (tasks.cancel).",
            ),
            PrincipalKind::Gateway => (
                "peer_cancel",
                "it was cancelled by the requesting computer.",
            ),
            PrincipalKind::Device => ("user_cancel", "it was cancelled by the user."),
        };
        let cancel_change = TaskChange {
            note: Some(cancel_note.to_owned()),
            source: cancel_source.to_owned(),
            ..change(TaskState::Cancelled)
        };
        let cancelled = match self.store().transition(&task.id, cancel_change).await {
            Ok(cancelled) => {
                self.pay_revocations(state).await;
                cancelled
            }
            // It ended meanwhile: that is the answer, nothing to interrupt.
            Err(error) => {
                return match self.store.get(&task.id).await? {
                    Some(ended) if ended.state.is_terminal() => {
                        Ok((self.ended_as_seen(state, by, &ended).await, Ok(())))
                    }
                    _ => Err(error.into()),
                }
            }
        };
        // Then what runs is asked to stop, bounded; a failure is owed.
        let stopped = self.stop_work(state, &cancelled).await;
        if let Err(error) = &stopped {
            tracing::warn!(task = %task.id.0, %error, "a cancelled task's work was not stopped");
        }
        let view = self.present(&cancelled).await;
        // A Lead that cancelled its own Bot knows how it ended: its run
        // hears of it, as of a wait that returned it.
        crate::orchestration::kernel::feed::waited(state, by, &view).await;
        Ok((view, stopped))
    }

    /// A cancel that found `task` ended answers it as it ended; a Lead that
    /// asked has read that end, as from a wait.
    async fn ended_as_seen(&self, state: &AppState, by: &TaskPrincipal, task: &Task) -> TaskView {
        let view = self.present(task).await;
        crate::orchestration::kernel::feed::waited(state, by, &view).await;
        view
    }

    /// Ask what runs for `task` to stop. An answer within
    /// [`CANCEL_INTERRUPT_BOUND`] is the answer: an error (not "nothing to
    /// stop", not "gone") is returned and the stop is owed. No answer by
    /// then is no failure: the stop goes on, detached, up to [`STOP_LIMIT`],
    /// and is owed if it fails there.
    pub(crate) async fn stop_work(&self, state: &AppState, task: &Task) -> Result<(), String> {
        let work = tokio::spawn({
            let (state, task) = (state.clone(), task.clone());
            async move {
                let stopped = tokio::time::timeout(STOP_LIMIT, work_stopped(&state, &task))
                    .await
                    .unwrap_or_else(|_| Err("the stop had no answer".into()));
                match &stopped {
                    Ok(()) => state.tasks.stop_paid(&task.id),
                    Err(_) => state.tasks.owe_stop(&task),
                }
                stopped
            }
        });
        match tokio::time::timeout(CANCEL_INTERRUPT_BOUND, work).await {
            Ok(Ok(stopped)) => stopped,
            Ok(Err(error)) => {
                self.owe_stop(task);
                Err(format!("the stop did not run ({error})"))
            }
            Err(_) => {
                tracing::warn!(task = %task.id.0, "a stop had no answer in time; it goes on");
                Ok(())
            }
        }
    }

    fn owe_stop(&self, task: &Task) {
        let mut owed = self.stops_owed.lock().unwrap_or_else(|e| e.into_inner());
        owed.entry(task.id.clone())
            .or_insert((task.seq, Instant::now()));
    }

    pub(crate) fn stop_paid(&self, id: &TaskId) {
        let mut owed = self.stops_owed.lock().unwrap_or_else(|e| e.into_inner());
        owed.remove(id);
    }

    /// Mirror `mirror`'s task over there is known stopped.
    pub(crate) fn mark_stopped_there(&self, mirror: &Task) {
        let mut stopped = self.stopped_there.lock().unwrap_or_else(|e| e.into_inner());
        if stopped.len() >= MAX_STOPPED_THERE {
            stopped.clear();
        }
        stopped.insert((mirror.id.clone(), mirror.seq));
    }

    pub(crate) fn stopped_there(&self, mirror: &Task) -> bool {
        let stopped = self.stopped_there.lock().unwrap_or_else(|e| e.into_inner());
        stopped.contains(&(mirror.id.clone(), mirror.seq))
    }

    /// Whether a stop of `id` is still owed.
    pub(crate) fn stop_owed(&self, id: &TaskId) -> bool {
        let owed = self.stops_owed.lock().unwrap_or_else(|e| e.into_inner());
        owed.contains_key(id)
    }

    /// Try each owed stop `of` picks again, once: a task that ended is
    /// stopped whatever happened since; an open one only while it is as it
    /// was when the stop was owed (a turn since is not the one to stop). A
    /// mirror is read from its computer first, and cancelled there only
    /// while its task there is open. Given up after [`STOP_OWED_FOR`].
    /// What still failed.
    pub(crate) async fn retry_owed_stops(
        &self,
        state: &AppState,
        of: impl Fn(&TaskId) -> bool,
    ) -> Vec<String> {
        let owed: Vec<(TaskId, u64, Instant)> = {
            let owed = self.stops_owed.lock().unwrap_or_else(|e| e.into_inner());
            owed.iter()
                .filter(|(id, _)| of(id))
                .map(|(id, (seq, since))| (id.clone(), *seq, *since))
                .collect()
        };
        let mut failures = Vec::new();
        for (id, seq, since) in owed {
            let task = match self.store.get(&id).await {
                Ok(Some(task)) => task,
                Ok(None) => {
                    self.stop_paid(&id);
                    continue;
                }
                Err(error) => {
                    failures.push(format!("{} ({error})", id.0));
                    continue;
                }
            };
            if since.elapsed() > STOP_OWED_FOR || (!task.state.is_terminal() && task.seq != seq) {
                self.stop_paid(&id);
                continue;
            }
            let stopped = match &task.binding {
                TaskBinding::Peer { .. } => {
                    crate::fleet::mirror::converge(state, &task).await;
                    match self.stop_owed(&id) {
                        true => Err("the computer it runs on did not take the cancel".to_owned()),
                        false => Ok(()),
                    }
                }
                _ => self.stop_work(state, &task).await,
            };
            if let Err(error) = stopped {
                failures.push(format!("{} ({error})", id.0));
            }
        }
        failures
    }

    /// Tasks `by` may see, newest first: all of them for a device or no one
    /// in particular, otherwise only the ones `by` created.
    pub(crate) async fn list_for(
        &self,
        by: Option<&TaskPrincipal>,
        states: Option<Vec<TaskState>>,
        limit: usize,
    ) -> anyhow::Result<Vec<TaskView>> {
        let created_by = by.filter(|by| by.kind != PrincipalKind::Device).cloned();
        let tasks = self
            .store
            .list(TaskFilter {
                created_by,
                states,
                limit,
                ..Default::default()
            })
            .await?;
        self.present_all(&tasks).await
    }

    /// Home's running-task feed, filtered before the limit; history is untouched.
    pub(crate) async fn list_home(&self, limit: usize) -> anyhow::Result<Vec<TaskView>> {
        let tasks = self
            .store
            .list(TaskFilter {
                home: true,
                limit,
                ..Default::default()
            })
            .await?;
        self.present_all(&tasks).await
    }

    /// `root` and every task started from it or from its descendants, newest
    /// first; empty when `root` does not exist. For devices, who see every task.
    pub(crate) async fn tree(
        &self,
        root: &TaskId,
        states: Option<Vec<TaskState>>,
        limit: usize,
    ) -> anyhow::Result<Vec<TaskView>> {
        let tasks = self
            .store
            .list(TaskFilter {
                root: Some(root.clone()),
                states,
                limit,
                ..Default::default()
            })
            .await?;
        self.present_all(&tasks).await
    }

    /// The task `id` and its state history, if `by` may see it.
    pub(crate) async fn history(
        &self,
        by: &TaskPrincipal,
        id: &TaskId,
    ) -> Result<(TaskView, Vec<TaskEvent>), TaskError> {
        let task = self.owned(by, id).await?;
        let events = self.store.events(id).await?;
        Ok((self.present(&task).await, events))
    }

    /// The task `id`, if `by` may see it.
    pub(crate) async fn owned(&self, by: &TaskPrincipal, id: &TaskId) -> Result<Task, TaskError> {
        let task = self.store.get(id).await?.ok_or(TaskError::NotFound)?;
        if by.kind == PrincipalKind::Device || task.created_by == *by {
            Ok(task)
        } else {
            Err(TaskError::NotYours)
        }
    }

    /// Deliver an instruction update or review rework message directly into a
    /// running (`steer` / `queue`) or settled warm Bot session (`tasks.send`).
    pub(crate) async fn send_to_task(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        allow_local_assistant: bool,
        id: &TaskId,
        message: &str,
        delivery: Option<&str>,
    ) -> Result<TaskView, TaskError> {
        self.send_to_task_with_delivery(state, by, allow_local_assistant, id, message, delivery)
            .await
            .map(|(view, _)| view)
    }

    pub(crate) async fn waiting_state_json(
        &self,
        state: &AppState,
        task_id: &TaskId,
        task_state: TaskState,
        binding: &TaskBinding,
    ) -> Option<Value> {
        if task_state != TaskState::Waiting {
            return None;
        }
        if self.blocked_at(task_id).await.is_some() {
            return Some(json!({
                "kind": "caller_reply",
                "detail": "Bot called tasks.complete(outcome: \"blocked\") and is waiting for instructions via tasks.send.",
            }));
        }
        if let TaskBinding::AgentSession { agent_id, asid } = binding {
            if let Ok(manager) = session_manager(state, agent_id, asid).await {
                if let Ok(perms) = manager.agent().get_pending_permissions(asid).await {
                    if let Some(first) = perms.first() {
                        return Some(json!({
                            "kind": "tool_permission",
                            "count": perms.len(),
                            "tool": first.tool,
                            "action": first.action,
                            "detail": "Waiting for tool permission approval (or send a steer message via tasks.send to interrupt and redirect).",
                        }));
                    }
                }
                if let Ok(forms) = manager.agent().get_pending_forms(asid).await {
                    let blocking: Vec<_> = forms.iter().filter(|f| !f.nonblocking).collect();
                    if let Some(first) = blocking.first() {
                        return Some(json!({
                            "kind": "question_form",
                            "count": blocking.len(),
                            "title": first.title,
                            "detail": "Waiting for question form answer via tasks.send.",
                        }));
                    }
                }
            }
        }
        if self.task_failover_json(task_id).await.is_some() {
            return Some(json!({
                "kind": "quota_hold",
                "detail": "Waiting for model quota window reset or pool failover.",
            }));
        }
        Some(json!({
            "kind": "idle_no_pending_prompt",
            "detail": "No active permission or question prompt remains; send a follow-up via tasks.send to resume.",
        }))
    }

    pub(crate) async fn send_to_task_with_delivery(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        allow_local_assistant: bool,
        id: &TaskId,
        message: &str,
        delivery: Option<&str>,
    ) -> Result<(TaskView, &'static str), TaskError> {
        self.send_to_task_with_options(
            state,
            by,
            allow_local_assistant,
            id,
            message,
            delivery,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_to_task_with_options(
        &self,
        state: &AppState,
        by: &TaskPrincipal,
        allow_local_assistant: bool,
        id: &TaskId,
        message: &str,
        delivery: Option<&str>,
        remind_complete_on_reopen: bool,
    ) -> Result<(TaskView, &'static str), TaskError> {
        let clean = message.trim();
        if clean.is_empty() || clean.len() > 32 * 1024 {
            return Err(TaskError::InvalidRequest(
                "message must be non-empty and at most 32 KiB".into(),
            ));
        }
        let delivery_mode = match delivery.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("steer") => "steer",
            Some("queue") => "queue",
            Some(_) => {
                return Err(TaskError::InvalidRequest(
                    "delivery must be 'steer' or 'queue'".into(),
                ))
            }
        };
        let task = self.store.get(id).await?.ok_or(TaskError::NotFound)?;
        let authorized = by.kind == PrincipalKind::Device
            || task.created_by == *by
            || (allow_local_assistant && task.origin != TaskOrigin::Peer);
        if !authorized {
            return Err(TaskError::NotYours);
        }
        if task.state == TaskState::Cancelled {
            return Err(TaskError::InvalidRequest(
                "cannot send a message to a cancelled task".into(),
            ));
        }
        let prior_state = task.state;
        // The attempt first: an end after this read is caught by the refusal
        // below, or after the send.
        let attempt = self.sending_attempt(&task).await;
        if self.refuses_sends(&task, attempt.as_ref()).await {
            return Err(TaskError::BetweenAttempts);
        }
        let delivery_state = match (prior_state, delivery_mode) {
            (TaskState::Queued | TaskState::Dispatching | TaskState::Working, "queue") => {
                "queued_after_turn"
            }
            (TaskState::Queued | TaskState::Dispatching | TaskState::Working, _) => {
                "steered_active_turn"
            }
            _ => "started_new_turn",
        };
        match &task.binding {
            TaskBinding::Peer { .. } => {
                crate::fleet::mirror::forward_send(state, &task, clean, Some(delivery_mode))
                    .await?;
                let updated = if matches!(task.state, TaskState::Done | TaskState::Failed) {
                    self.reopen_clearing_round(
                        &task,
                        Some("message sent to peer session".into()),
                        Some(now_ms()),
                    )
                    .await
                    .unwrap_or(task)
                } else if matches!(task.state, TaskState::IdleUnconfirmed | TaskState::Waiting) {
                    let mut fresh = change(TaskState::Working);
                    fresh.clear_round = true;
                    fresh.reopened_ms = Some(now_ms());
                    fresh.note = Some("resumed via tasks.send".into());
                    self.store()
                        .transition(&task.id, fresh)
                        .await
                        .unwrap_or(task)
                } else {
                    task
                };
                self.note_progress(state, &updated.id, "Sent update to remote session")
                    .await;
                if delivery_state == "queued_after_turn" {
                    self.note_queued_send(&updated.id);
                } else if delivery_state == "started_new_turn" {
                    self.take_queued_sends(&updated.id);
                }
                Ok((self.present(&updated).await, delivery_state))
            }
            TaskBinding::AgentSession { agent_id, asid } => {
                if task.origin == TaskOrigin::Peer && task.state.is_terminal() {
                    return Err(TaskError::InvalidRequest(
                        "remote peer task has already finished; delegate a new task for follow-up"
                            .into(),
                    ));
                }
                let manager = session_manager(state, agent_id, asid).await?;
                let session_id = AgentSessionId(asid.clone());
                let was_detached = self.take_session_detached(asid);
                if let Some(pool) =
                    crate::orchestration::admission::continuation_pool(state, id, agent_id, asid)
                        .await?
                {
                    let info = manager.sessions().get_session(asid).await?;
                    if let Some(selected) = crate::orchestration::admission::select_continuation(
                        &pool,
                        info.model.as_ref(),
                    ) {
                        if let Some(model) = selected.model.as_deref() {
                            let wanted_variant = selected
                                .variant
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if !current_model_matches_exact(
                                info.model.as_ref(),
                                model,
                                wanted_variant,
                            ) {
                                let mut catalog = tokio::time::timeout(
                                    Duration::from_secs(10),
                                    manager.sessions().get_catalog(task.cwd.as_deref()),
                                )
                                .await
                                .map_err(|_| {
                                    TaskError::Agent(AgentError::Network(
                                        "catalog lookup timed out before sending prompt".into(),
                                    ))
                                })??;
                                crate::agents::session_defaults::with_cached_models(
                                    &state.db,
                                    agent_id,
                                    manager.version(),
                                    &mut catalog,
                                )
                                .await;
                                let target = if catalog.models.is_empty() {
                                    crate::agents::session_defaults::unlisted_model(
                                        agent_id,
                                        model,
                                        wanted_variant,
                                    )
                                } else {
                                    resolve_model(&catalog.models, model, wanted_variant)
                                        .ok_or_else(|| TaskError::UnknownModel(model.into()))?
                                        .map_err(|(wanted, offered)| TaskError::UnknownVariant {
                                            wanted,
                                            offered,
                                        })?
                                };
                                if info.model.as_ref() != Some(&target) {
                                    manager
                                        .sessions()
                                        .switch_model(&session_id, &target)
                                        .await?;
                                }
                            }
                        }
                    }
                }
                if matches!(
                    task.state,
                    TaskState::Queued
                        | TaskState::Dispatching
                        | TaskState::Working
                        | TaskState::Waiting
                ) {
                    if task.state == TaskState::Waiting && self.blocked_at(&task.id).await.is_none()
                    {
                        let has_perm = manager
                            .agent()
                            .get_pending_permissions(asid)
                            .await
                            .is_ok_and(|p| !p.is_empty());
                        let has_form = manager
                            .agent()
                            .get_pending_forms(asid)
                            .await
                            .is_ok_and(|f| !f.is_empty());
                        if has_perm || has_form {
                            let _ = manager.prompts().interrupt(&session_id).await;
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                    }
                    let sent_at_ms = now_ms();
                    let mut append_resume_notice = false;
                    if task.state == TaskState::Waiting
                        && crate::mcp::inject::enabled(&state.config)
                        && self.is_delegated_subtask(state, &task).await
                    {
                        if manager.agent().takes_session_instructions() {
                            let fleet = fleet_line(state, &task).await;
                            let mut instruction =
                                crate::mcp::inject::task_sentence(fleet.as_deref());
                            instruction.push_str(
                                "\n\nThis task was resumed via tasks.send; call tasks.complete (outcome \"done\" or \"blocked\") with an updated summary when finished.",
                            );
                            if !matches!(
                                manager
                                    .agent()
                                    .set_session_instruction(
                                        asid,
                                        crate::mcp::inject::SESSION_INSTRUCTION_KEY,
                                        &instruction,
                                    )
                                    .await,
                                Ok(true)
                            ) {
                                append_resume_notice = true;
                            }
                        } else {
                            append_resume_notice = true;
                        }
                    }
                    let wire_prompt = if append_resume_notice {
                        format!(
                            "{clean}\n\n[Muqun task resumed: call tasks.complete (outcome \"done\" or \"blocked\") with an updated summary when this round is finished.]"
                        )
                    } else {
                        clean.to_owned()
                    };
                    manager
                        .prompts()
                        .send_prompt_with_display(
                            &session_id,
                            &wire_prompt,
                            clean,
                            &[],
                            Some(delivery_mode),
                        )
                        .await
                        .map_err(TaskError::from)?;
                    self.refuse_if_ended(state, attempt.as_ref()).await?;
                    self.on_turn_sent(&task.id).await;
                    let updated = if task.state == TaskState::Waiting {
                        let mut fresh = change(TaskState::Working);
                        fresh.clear_round = true;
                        fresh.reopened_ms = Some(sent_at_ms);
                        fresh.note = Some("answered via tasks.send".into());
                        if let Ok(mut live) = self.live.lock() {
                            live.idled.remove(&task.id);
                        }
                        let reactivate_asid = asid.clone();
                        let updated = self
                            .store()
                            .transition(&task.id, fresh)
                            .await
                            .unwrap_or(task);
                        self.reactivate_session_attempt(&updated.id, &reactivate_asid)
                            .await;
                        updated
                    } else {
                        task
                    };
                    self.note_progress(
                        state,
                        &updated.id,
                        &format!("Message accepted for delivery ({delivery_mode})"),
                    )
                    .await;
                    if delivery_state == "queued_after_turn" {
                        self.note_queued_send(&updated.id);
                    } else if delivery_state == "started_new_turn" {
                        self.take_queued_sends(&updated.id);
                    }
                    Ok((self.present(&updated).await, delivery_state))
                } else {
                    // The session keeps the permission it was started with.
                    let was_terminal = task.state.is_terminal();
                    let sent_at_ms = now_ms();
                    let reopened = if was_terminal {
                        self.reopen_clearing_round(
                            &task,
                            Some("resumed via tasks.send".into()),
                            Some(sent_at_ms),
                        )
                        .await?
                    } else {
                        let mut fresh = change(TaskState::Working);
                        fresh.clear_round = true;
                        fresh.reopened_ms = Some(sent_at_ms);
                        fresh.note = Some("resumed via tasks.send".into());
                        if let Ok(mut live) = self.live.lock() {
                            live.idled.remove(&task.id);
                        }
                        self.store().transition(&task.id, fresh).await?
                    };
                    self.reactivate_session_attempt(&reopened.id, asid).await;
                    self.bind_session(asid, &reopened.id);
                    // Re-install the `muqun-task` session instruction that
                    // `drop_task_instruction` removed when the task first settled,
                    // including an explicit reopen reminder to call `tasks.complete`
                    // again when this follow-up round ends. Agents without
                    // per-session instructions receive the reminder on the wire.
                    let _ = was_detached;
                    let is_subtask = self.is_delegated_subtask(state, &reopened).await;
                    let mut append_reopen_notice = false;
                    if crate::mcp::inject::enabled(&state.config) {
                        if manager.agent().takes_session_instructions() {
                            let fleet = fleet_line(state, &reopened).await;
                            let mut instruction =
                                crate::mcp::inject::task_sentence(fleet.as_deref());
                            if is_subtask {
                                instruction.push_str(
                                    "\n\nThis task was reopened for a follow-up round; call tasks.complete again (outcome \"done\" or \"blocked\") with an updated summary when this round is finished.",
                                );
                            }
                            let scope = if reopened.origin == TaskOrigin::Peer
                                || reopened.requester_server_id.is_some()
                            {
                                crate::mcp::hub::CallerScope::RemoteOrRestricted
                            } else {
                                crate::mcp::hub::CallerScope::LocalTask
                            };
                            if let Some(hint) = state.mcp_hub.discovery_hint(scope) {
                                instruction.push_str("\n\n");
                                instruction.push_str(&hint);
                            }
                            match manager
                                .agent()
                                .set_session_instruction(
                                    asid,
                                    crate::mcp::inject::SESSION_INSTRUCTION_KEY,
                                    &instruction,
                                )
                                .await
                            {
                                Ok(true) => {}
                                Ok(false) => {
                                    append_reopen_notice = is_subtask
                                        && (remind_complete_on_reopen
                                            || manager.agent().task_sentence_in_prompt());
                                }
                                Err(error) => {
                                    tracing::debug!(%error, "could not restore task session instruction on reopen");
                                    append_reopen_notice = is_subtask
                                        && (remind_complete_on_reopen
                                            || manager.agent().task_sentence_in_prompt());
                                }
                            }
                        } else if (is_subtask && remind_complete_on_reopen)
                            || manager.agent().task_sentence_in_prompt()
                        {
                            append_reopen_notice = true;
                        }
                    }
                    let wire_prompt = if append_reopen_notice {
                        format!(
                            "{clean}\n\n[Muqun task reopened: call tasks.complete again (outcome \"done\" or \"blocked\") with an updated summary when this follow-up round is finished.]"
                        )
                    } else {
                        clean.to_owned()
                    };
                    manager
                        .prompts()
                        .send_prompt_with_display(&session_id, &wire_prompt, clean, &[], None)
                        .await
                        .map_err(TaskError::from)?;
                    self.refuse_if_ended(state, attempt.as_ref()).await?;
                    self.on_turn_sent(&task.id).await;
                    self.take_queued_sends(&reopened.id);
                    Ok((
                        self.present(&self.settle_if_finished(state, reopened).await)
                            .await,
                        delivery_state,
                    ))
                }
            }
            _ => Err(TaskError::InvalidRequest(
                "tasks.send requires an agent session task".into(),
            )),
        }
    }

    /// Start a command task (`exec.run`) on this machine and wait up to
    /// `request.timeout` for it to finish.
    pub(crate) async fn run(
        &self,
        state: &AppState,
        by: Requested,
        request: RunRequest,
    ) -> Result<RunHandle, TaskError> {
        let handle = run_command::start(state, &self.store(), by, request)
            .await
            .map_err(command_error)?;
        run_command::follow_peer_command(state, &handle.task);
        Ok(handle)
    }

    /// The commands `by` started with `exec.run` `name`, still running
    /// first, then newest first; with `name`, only that name's.
    pub(crate) async fn named_commands(
        &self,
        by: &TaskPrincipal,
        name: Option<&str>,
    ) -> anyhow::Result<Vec<Task>> {
        let mut found: Vec<Task> = self
            .store
            .list(TaskFilter {
                created_by: Some(by.clone()),
                limit: 200,
                ..Default::default()
            })
            .await?
            .into_iter()
            .filter(|task| {
                task.kind == TaskKind::Command
                    && task.label.is_some()
                    && name.is_none_or(|name| task.label.as_deref() == Some(name))
            })
            .collect();
        found.sort_by_key(|task| (task.state.is_terminal(), std::cmp::Reverse(task.created_ms)));
        Ok(found)
    }

    /// Run `command` on the linked computer `machine` (`exec.run` with
    /// `machine`): a command task in that computer's ledger, mirrored here
    /// under the caller's task, waited for up to `timeout` in all. One hop
    /// only, as for a delegation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_on(
        &self,
        state: &AppState,
        by: Requested,
        machine: &str,
        command: String,
        cwd: Option<String>,
        timeout: Duration,
        name: Option<String>,
        ready: Option<String>,
        client_ref: Option<String>,
    ) -> Result<crate::fleet::mirror::RemoteRun, TaskError> {
        let Some(peer) = state.peers.resolve(machine).await else {
            let known = state.peers.names();
            return Err(TaskError::UnknownMachine {
                wanted: machine.to_owned(),
                known,
            });
        };
        self.allow_forwarding(&by, &peer.name).await?;
        let owner = by.by.clone();
        let wait_for_ready = ready.is_some();
        let started = Instant::now();
        let mut run = crate::fleet::mirror::run_command(
            state, by, peer, command, cwd, timeout, name, ready, client_ref,
        )
        .await?;
        if wait_for_ready {
            if run.task.state.is_terminal() && run.exit_code.is_none() {
                run.exit_code = run.task.exit_code;
            }
            return Ok(run);
        }
        let left = timeout.saturating_sub(started.elapsed());
        if !run.task.state.is_terminal() && left >= MIN_WAIT {
            let id = TaskId(run.task.task_id.clone());
            let waited = self.wait(state, &owner, &id, left).await?;
            run.task = waited.task;
            run.stdout_tail = waited.stdout_tail.or(run.stdout_tail);
        }
        if run.task.state.is_terminal() && run.exit_code.is_none() {
            run.exit_code = run.task.exit_code;
        }
        Ok(run)
    }

    /// Open tasks for the driver, as stored.
    pub(crate) async fn open_tasks(&self, filter: TaskFilter) -> anyhow::Result<Vec<Task>> {
        self.store.list(filter).await
    }

    /// Forget the tasks that ended more than [`TASK_RETENTION`] ago, with
    /// their events. How many went.
    pub(crate) async fn purge_ended(&self) -> anyhow::Result<usize> {
        let before = now_ms().saturating_sub(TASK_RETENTION.as_millis() as u64);
        let purged = self.store.purge_ended(before).await;
        self.forget_purged_attempts().await;
        purged
    }

    /// Read a command task's pane once: it completes if it has exited.
    pub(crate) async fn poll_once(
        &self,
        state: &AppState,
        task: &Task,
    ) -> Result<RunHandle, TaskError> {
        self.poll_command(state, task, Instant::now()).await
    }

    #[cfg(test)]
    pub(crate) async fn insert_for_test(&self, task: &Task) -> TaskId {
        self.store().insert(task).await.unwrap().id
    }

    #[cfg(test)]
    pub(crate) async fn events_for_test(&self, id: &TaskId) -> Vec<TaskEvent> {
        self.store.events(id).await.unwrap()
    }

    #[cfg(test)]
    pub(crate) async fn get_for_test(&self, id: &TaskId) -> Task {
        self.store.get(id).await.unwrap().unwrap()
    }

    /// Read a command task's pane until it exits or `deadline` passes.
    async fn poll_command(
        &self,
        state: &AppState,
        task: &Task,
        deadline: Instant,
    ) -> Result<RunHandle, TaskError> {
        run_command::poll(state, &self.store(), task, deadline)
            .await
            .map_err(command_error)
    }

    /// Task `id` as clients see it, whoever asks: for a session reading its
    /// own task (`tasks.read` without a task_id).
    pub(crate) async fn own_view(&self, id: &TaskId) -> Result<TaskView, TaskError> {
        let task = self.store.get(id).await?.ok_or(TaskError::NotFound)?;
        Ok(self.present(&task).await)
    }

    /// `task` as clients see it, with its children counted.
    pub(crate) async fn present(&self, task: &Task) -> TaskView {
        let counts = match self.store.child_counts(vec![task.id.clone()]).await {
            Ok(mut counts) => counts.remove(&task.id).unwrap_or_default(),
            Err(error) => {
                tracing::warn!(task = %task.id.0, %error, "task children not counted");
                ChildCounts::default()
            }
        };
        let mut view = self.presented(task, counts);
        // The model its session runs, as far as this computer knows: the
        // one it started the session's attempt with, or the one the
        // computer over there reported for a mirror.
        if view.model.is_none() {
            view.model = match &task.binding {
                TaskBinding::AgentSession { .. } => self
                    .attempts(&task.id)
                    .await
                    .ok()
                    .and_then(|rows| rows.into_iter().max_by_key(|row| row.n))
                    .and_then(|row| row.model),
                TaskBinding::Peer { model, .. } => model.clone(),
                _ => None,
            };
        }
        view
    }

    /// Mirror `id` is bound as `binding` now (what its computer reported),
    /// republished when that changed it. An ended mirror stays as it is.
    pub(crate) async fn mirror_rebound(&self, id: &TaskId, binding: &TaskBinding) {
        let Ok(db) = self.sql() else {
            return;
        };
        let Ok(text) = serde_json::to_string(binding) else {
            return;
        };
        let task = id.0.clone();
        let changed = db
            .call(move |c| {
                let tx = c.transaction()?;
                let seq: i64 = tx.query_row(
                    "UPDATE tasks_seq SET value = value + 1 RETURNING value",
                    [],
                    |r| r.get(0),
                )?;
                let changed = tx.execute(
                    "UPDATE tasks SET binding = ?2, updated_ms = ?3, seq = ?4 \
                     WHERE id = ?1 AND binding != ?2 \
                     AND state NOT IN ('done', 'failed', 'cancelled')",
                    rusqlite::params![task, text, now_ms() as i64, seq],
                )?;
                if changed == 1 {
                    tx.commit()?;
                }
                Ok(changed == 1)
            })
            .await;
        if matches!(changed, Ok(true)) {
            if let Ok(Some(task)) = self.store.get(id).await {
                self.store().publish(&task).await;
            }
        }
    }

    /// Mirror `id`, which ended before its bind was written, is bound as
    /// `binding` after all: what stops its task over there later (an owed
    /// stop, the driver's pass) needs that task's id. Only a mirror still
    /// unbound; its state, seq and time stay as they are.
    pub(crate) async fn bind_ended_mirror(&self, id: &TaskId, binding: &TaskBinding) {
        let (Ok(db), Ok(text)) = (self.sql(), serde_json::to_string(binding)) else {
            return;
        };
        let task = id.0.clone();
        let written = db
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE tasks SET binding = ?2 WHERE id = ?1 \
                     AND json_extract(binding, '$.kind') = 'none' \
                     AND state IN ('done', 'failed', 'cancelled')",
                    rusqlite::params![task, text],
                )?)
            })
            .await;
        if let Err(error) = written {
            tracing::warn!(task = %id.0, %error, "an ended mirror's binding was not written");
        }
    }

    /// [`Self::view`] with what only the service knows: the live progress
    /// line and title, and a mirror's computer's presence.
    fn presented(&self, task: &Task, children: ChildCounts) -> TaskView {
        let view = Self::view(task, children);
        let (progress, progress_updated_ms) = self.progress_of(task).unzip();
        let (peer_reachable, peer_last_seen_ms) = match &task.binding {
            TaskBinding::Peer { peer_id, .. } => {
                let (reachable, seen) = self.presence.of(peer_id, now_ms());
                (Some(reachable), seen)
            }
            _ => (None, None),
        };
        TaskView {
            progress,
            progress_updated_ms,
            title: self.title_of(task).unwrap_or(view.title),
            peer_reachable,
            peer_last_seen_ms,
            reason: crate::fleet::mirror::reason(task, peer_reachable),
            ..view
        }
    }

    /// [`Self::present`] for a page of tasks, counted in one query.
    pub(super) async fn present_all(&self, tasks: &[Task]) -> anyhow::Result<Vec<TaskView>> {
        let ids = tasks.iter().map(|task| task.id.clone()).collect();
        let counts = self.store.child_counts(ids).await?;
        Ok(tasks
            .iter()
            .map(|task| self.presented(task, counts.get(&task.id).copied().unwrap_or_default()))
            .collect())
    }

    pub(crate) fn view(task: &Task, children: ChildCounts) -> TaskView {
        let requested_by = match (&task.origin, &task.requester_name) {
            (TaskOrigin::Device | TaskOrigin::Peer, Some(name)) => Some(RequestedBy {
                kind: task.created_by.kind,
                id: task.created_by.id.clone(),
                name: name.clone(),
                server_id: task.requester_server_id.clone(),
            }),
            _ => None,
        };
        let (model, variant) = match &task.binding {
            TaskBinding::Pane {
                agent_id: Some(_),
                model,
                variant,
                ..
            } => (
                Some(model.clone().unwrap_or_else(|| "default".to_owned())),
                variant.clone(),
            ),
            _ => (None, None),
        };
        let label = effective_label(task);
        TaskView {
            task_id: task.id.0.clone(),
            seq: task.seq,
            state: task.state,
            kind: task.kind,
            goal: task.goal.clone(),
            summary: task.summary.clone(),
            exit_code: task.exit_code,
            binding: task.binding.clone(),
            created_ms: task.created_ms,
            updated_ms: task.updated_ms,
            reopened_ms: task.reopened_ms,
            reopen_count: task.reopen_count,
            parent_task_id: task.parent.as_ref().map(|id| id.0.clone()),
            origin: task.origin,
            label: label.map(str::to_owned),
            title: marker::title(label, None, &task.goal),
            requested_by,
            children,
            progress: None,
            progress_updated_ms: None,
            peer_reachable: None,
            peer_last_seen_ms: None,
            mentions: task.mentions.clone(),
            client_ref: task.client_ref.clone(),
            model,
            variant,
            reason: None,
        }
    }

    /// `task`'s title from its session's name -- for a mirror, the title the
    /// task over there shows: the live name for an open task, the one kept
    /// when it ended for the rest; never its asid, nor its goal restated or
    /// cut short.
    fn title_of(&self, task: &Task) -> Option<String> {
        let asid = match &task.binding {
            TaskBinding::AgentSession { asid, .. } => asid.as_str(),
            TaskBinding::Peer { .. } => "",
            _ => return None,
        };
        if effective_label(task).is_some() {
            return None;
        }
        let name = match task.state.is_terminal() {
            true => task.session_title.clone()?,
            false => self
                .live_title(&task.id)
                .or_else(|| task.session_title.clone())?,
        };
        let name = one_line(&name, usize::MAX);
        let short = name.trim_end_matches(['…', '.']).trim_end();
        let goal = one_line(&task.goal, usize::MAX);
        let says_more = !short.is_empty() && name != asid && !goal.starts_with(short);
        says_more.then(|| marker::title(None, Some(&name), &task.goal))
    }

    fn live_title(&self, id: &TaskId) -> Option<String> {
        self.live.lock().ok()?.titles.get(id).cloned()
    }

    /// Mirror `id`'s task over there shows `title`: the mirror shows it too,
    /// so one task reads the same on both computers' cards.
    pub(crate) async fn mirror_titled(&self, id: &TaskId, title: &str) {
        let title = one_line(title, SUMMARY_CHARS);
        if title.is_empty() {
            return;
        }
        let changed = self.live.lock().is_ok_and(|mut live| {
            live.titles.insert(id.clone(), title.clone()).as_deref() != Some(title.as_str())
        });
        if changed {
            if let Ok(Some(task)) = self.store.get(id).await {
                self.store().publish(&task).await;
            }
        }
    }

    /// Agent session `asid` is named `title` now: remembered, when an open
    /// task works in it, for that task's title, and the task re-published
    /// when that changes it. A session the provider has not named carries
    /// its adapter's placeholder (OpenCode's id, DeepSeek's
    /// "DeepSeek Agent Session", T3's "New thread"; see
    /// `untitled_placeholder`), which never names a task, as an empty title
    /// does not.
    pub(crate) async fn session_named(&self, asid: &str, title: &str) {
        let title = title.trim();
        if title.is_empty() || untitled_placeholder(asid, title) {
            return;
        }
        let Some(id) = self.task_for_session(asid).await else {
            return;
        };
        let changed = match self.live.lock() {
            Ok(mut live) => {
                live.titles.insert(id.clone(), title.to_owned()).as_deref() != Some(title)
            }
            Err(_) => return,
        };
        if !changed {
            return;
        }
        if let Ok(Some(task)) = self.store.get(&id).await {
            self.store().publish(&task).await;
        }
    }

    /// Settle the open task bound to the session an agent event is about, as
    /// it happens, so the ledger moves without anyone waiting: a finished
    /// turn is done on its completion marker and `idle_unconfirmed` without
    /// one (see [`turn_end`]), a paused task whose session runs again
    /// working, a failed session failed with its error line, an interrupted
    /// one cancelled, a pending request waiting. Whether a task moved.
    pub(crate) async fn follow(&self, state: &AppState, event: &AgentDomainEvent) -> bool {
        if let AgentDomainEvent::StatusChanged { asid, status, .. } = event {
            if let Ok(mut live) = self.live.lock() {
                if matches!(status, AgentSessionStatus::Busy | AgentSessionStatus::Retry) {
                    live.busy.insert(asid.0.clone());
                    live.seen_busy.insert(asid.0.clone());
                } else {
                    live.busy.remove(&asid.0);
                }
            }
            self.on_session_status(state, &asid.0, *status).await;
        }
        match event {
            AgentDomainEvent::TimelineUpsert { asid, items, .. } => {
                let latest = self
                    .store
                    .list(TaskFilter {
                        asid: Some(asid.0.clone()),
                        limit: 1,
                        ..Default::default()
                    })
                    .await
                    .unwrap_or_default();
                let mut reopened = false;
                if let Some(task) = latest.first() {
                    reopened = self.reopen_session(state, task, items).await;
                }
                self.follow_progress(state, &asid.0, items).await;
                return reopened;
            }
            AgentDomainEvent::SessionUpdated { asid, info, .. } => {
                self.session_named(&asid.0, &info.title).await;
                return false;
            }
            _ => {}
        }
        let asid = match event {
            AgentDomainEvent::StatusChanged {
                asid,
                status:
                    AgentSessionStatus::Idle
                    | AgentSessionStatus::Busy
                    | AgentSessionStatus::Retry
                    | AgentSessionStatus::Failed
                    | AgentSessionStatus::Interrupted,
                ..
            }
            | AgentDomainEvent::PermissionPending { asid, .. }
            | AgentDomainEvent::FormPending { asid, .. }
            | AgentDomainEvent::PermissionResolved { asid, .. }
            | AgentDomainEvent::FormResolved { asid, .. } => asid,
            _ => return false,
        };
        let Some(task) = self.open_task_for(&asid.0).await else {
            return false;
        };
        if self.is_session_detached(&asid.0)
            && self.pending_queued_sends(&task.id) == 0
            && !matches!(
                task.state,
                TaskState::Queued | TaskState::Dispatching | TaskState::Working
            )
        {
            return false;
        }
        let to = match step(event, &asid.0) {
            Step::Idle => {
                if self.on_session_idle(state, &task, &asid.0).await {
                    return false;
                }
                self.idle_seen(&task);
                match self.finished_change(state, &task).await {
                    Some(done) => done,
                    None => return false,
                }
            }
            // A new turn after a pause: the user (or the agent) went on. A
            // blocked task's own turn may still be running ([`Self::settle`]).
            Step::Busy if task.state == TaskState::IdleUnconfirmed => {
                self.take_queued_sends(&task.id);
                TaskChange {
                    clear_round: true,
                    ..change(TaskState::Working)
                }
            }
            Step::Busy
                if task.state == TaskState::Waiting
                    && self.blocked_at(&task.id).await.is_some() =>
            {
                self.take_queued_sends(&task.id);
                TaskChange {
                    clear_round: true,
                    ..change(TaskState::Working)
                }
            }
            Step::Permission {
                action,
                tool,
                prompt,
            } if task.state != TaskState::Waiting => {
                match state.agent_runtime.manager_for_session(&asid.0).await {
                    Some(manager) => {
                        permission_waiting(&manager, &task, &action, tool.as_deref(), &prompt).await
                    }
                    None => asking(&fallback_permission_summary(
                        &action,
                        tool.as_deref(),
                        &prompt,
                    )),
                }
            }
            Step::Form(title) if task.state != TaskState::Waiting => {
                match state.agent_runtime.manager_for_session(&asid.0).await {
                    Some(manager) => form_waiting(&manager, &task, &title).await,
                    None => asking(&title),
                }
            }
            Step::Failed(error) => match self
                .on_session_end(
                    state,
                    &task,
                    &asid.0,
                    super::attempts::SessionEnd::Failed(error.as_ref()),
                )
                .await
            {
                Some(to) if to.to != task.state => to,
                Some(_) => return false,
                None => match state.agent_runtime.manager_for_session(&asid.0).await {
                    Some(manager) => failed_change(&manager, &task, error.as_ref()).await,
                    None => failed(
                        session_failure(None, error.as_ref(), &asid.0, 0).await,
                        error,
                    ),
                },
            },
            Step::Interrupted => match self
                .on_session_end(
                    state,
                    &task,
                    &asid.0,
                    super::attempts::SessionEnd::Interrupted { by_follower: true },
                )
                .await
            {
                Some(to) if to.to != task.state => to,
                Some(_) => return false,
                None => noted(
                    TaskState::Cancelled,
                    "it was cancelled because its agent session was interrupted.",
                ),
            },
            Step::Move(to) if to.to != task.state => *to,
            _ => return false,
        };
        match self.settle(&task, sourced(to, FOLLOWER)).await {
            Ok(now) => {
                if matches!(now.state, TaskState::Failed | TaskState::IdleUnconfirmed) {
                    self.ensure_interrupted_handoff_report(state, &now).await;
                }
                now.seq != task.seq
            }
            Err(error) => {
                // Moved meanwhile by a waiter or the driver: nothing to do.
                tracing::debug!(task = %task.id.0, %error, "task follower: move refused");
                false
            }
        }
    }

    /// Clear `ended_ms` on the latest attempt row bound to `asid` when a
    /// finished or paused task is reopened in-place via `tasks.send` / verify
    /// retry, keeping its `TokenBinding::Run` seat active for `tasks.complete`.
    pub(crate) async fn reactivate_session_attempt(&self, id: &TaskId, asid: &str) {
        let Ok(sql) = self.sql() else {
            return;
        };
        let (task_id, asid) = (id.0.clone(), asid.to_owned());
        let _ = sql
            .call(move |c| {
                c.execute(
                    "UPDATE task_attempts SET ended_ms = NULL, end_reason = NULL, \
                     end_requested = NULL \
                     WHERE task_id = ?1 AND asid = ?2 AND ended_ms IS NOT NULL \
                       AND NOT EXISTS ( \
                         SELECT 1 FROM task_attempts newer \
                         WHERE newer.task_id = ?1 AND newer.n > task_attempts.n \
                           AND (newer.asid IS NOT NULL OR newer.ended_ms IS NULL) \
                       )",
                    rusqlite::params![task_id, asid],
                )?;
                Ok(())
            })
            .await;
    }

    /// Record or update a named `exec.run` command in `resident_commands` so
    /// `restart_on_boot: true` commands recover automatically after a reboot.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_resident_command(
        &self,
        by: &TaskPrincipal,
        name: &str,
        command: &str,
        cwd: &str,
        machine: Option<&str>,
        ready: Option<&str>,
        run_id: Option<&str>,
        restart_on_boot: bool,
        last_task_id: &TaskId,
    ) {
        let Ok(sql) = self.sql() else {
            return;
        };
        let kind = match by.kind {
            PrincipalKind::Device => "device",
            PrincipalKind::Assistant => "assistant",
            PrincipalKind::Gateway => "gateway",
        }
        .to_owned();
        let pid = by.id.clone();
        let name = name.to_owned();
        let command = command.to_owned();
        let cwd = cwd.to_owned();
        let machine = machine.map(str::to_owned);
        let ready = ready.map(str::to_owned);
        let run_id = run_id.map(str::to_owned);
        let flag = i64::from(restart_on_boot);
        let tid = last_task_id.0.clone();
        let now = now_ms() as i64;
        let _ = sql
            .call(move |c| {
                c.execute(
                    "INSERT INTO resident_commands(
                       name, principal_kind, principal_id, command, cwd, machine, ready,
                       run_id, restart_on_boot, last_task_id, updated_ms
                     ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(principal_kind, principal_id, name) DO UPDATE SET
                       command = excluded.command,
                       cwd = excluded.cwd,
                       machine = excluded.machine,
                       ready = excluded.ready,
                       run_id = COALESCE(excluded.run_id, resident_commands.run_id),
                       restart_on_boot = excluded.restart_on_boot,
                       last_task_id = excluded.last_task_id,
                       updated_ms = excluded.updated_ms",
                    rusqlite::params![
                        name, kind, pid, command, cwd, machine, ready, run_id, flag, tid, now
                    ],
                )?;
                Ok(())
            })
            .await;
    }

    pub(crate) async fn disable_resident_command(&self, by: &TaskPrincipal, name: &str) {
        let Ok(sql) = self.sql() else {
            return;
        };
        let kind = match by.kind {
            PrincipalKind::Device => "device",
            PrincipalKind::Assistant => "assistant",
            PrincipalKind::Gateway => "gateway",
        }
        .to_owned();
        let pid = by.id.clone();
        let name = name.to_owned();
        let _ = sql
            .call(move |c| {
                c.execute(
                    "UPDATE resident_commands SET restart_on_boot = 0 \
                     WHERE principal_kind = ?1 AND principal_id = ?2 AND name = ?3",
                    rusqlite::params![kind, pid, name],
                )?;
                Ok(())
            })
            .await;
    }

    pub(crate) async fn resident_restart_flags(&self, by: &TaskPrincipal) -> HashMap<String, bool> {
        let Ok(sql) = self.sql() else {
            return HashMap::new();
        };
        let kind = match by.kind {
            PrincipalKind::Device => "device",
            PrincipalKind::Assistant => "assistant",
            PrincipalKind::Gateway => "gateway",
        }
        .to_owned();
        let pid = by.id.clone();
        sql.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT name, restart_on_boot FROM resident_commands \
                 WHERE principal_kind = ?1 AND principal_id = ?2",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![kind, pid], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
                })?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
            Ok(rows)
        })
        .await
        .unwrap_or_default()
    }

    /// Re-launch any `restart_on_boot = 1` local resident command whose prior
    /// task failed because its terminal pane closed across a reboot.
    pub(crate) async fn recover_resident_commands(&self, state: &AppState) -> usize {
        let Ok(sql) = self.sql() else {
            return 0;
        };
        #[allow(clippy::type_complexity)]
        let candidates: Vec<(
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            String,
        )> = sql
            .call(|c| {
                let mut stmt = c.prepare(
                    "SELECT name, principal_kind, principal_id, command, cwd, ready, run_id, last_task_id \
                     FROM resident_commands \
                     WHERE restart_on_boot = 1 AND (machine IS NULL OR machine = '' OR machine = 'self')",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .unwrap_or_default();
        if candidates.is_empty() {
            return 0;
        }
        let mut recovered = 0usize;
        for (name, pkind, pid, command, cwd, ready, run_id, last_tid) in candidates {
            let Ok(Some(last)) = self.store.get(&TaskId(last_tid.clone())).await else {
                continue;
            };
            if !last.state.is_terminal() {
                continue;
            }
            if last.state == TaskState::Done || last.state == TaskState::Cancelled {
                // Clean exit 0 or explicit cancel ends auto-restart.
                let by = TaskPrincipal {
                    kind: match pkind.as_str() {
                        "device" => PrincipalKind::Device,
                        "gateway" => PrincipalKind::Gateway,
                        _ => PrincipalKind::Assistant,
                    },
                    id: pid,
                };
                self.disable_resident_command(&by, &name).await;
                continue;
            }
            // Only auto-recover when the pane disappeared (host/terminal restart),
            // not when the command itself exited non-zero on a live pane.
            if last.exit_code.is_some() {
                continue;
            }
            let by_principal = TaskPrincipal {
                kind: match pkind.as_str() {
                    "device" => PrincipalKind::Device,
                    "gateway" => PrincipalKind::Gateway,
                    _ => PrincipalKind::Assistant,
                },
                id: pid,
            };
            if let Ok(existing) = self.named_commands(&by_principal, Some(&name)).await {
                if existing.iter().any(|t| !t.state.is_terminal()) {
                    continue;
                }
            }
            let req = Requested {
                forwarding: super::domain::ForwardingContext::Unknown,
                by: by_principal.clone(),
                origin: last.origin,
                parent: last.parent.clone(),
                name: Some(name.clone()),
                server_id: None,
            };
            let started = self
                .run(
                    state,
                    req,
                    RunRequest {
                        cwd: PathBuf::from(&cwd),
                        command: command.clone(),
                        timeout: Duration::from_secs(2),
                        client_ref: None,
                        name: Some(name.clone()),
                        ready: ready.clone(),
                    },
                )
                .await;
            if let Ok(handle) = started {
                if let Some(ref rid) = run_id {
                    let _ = self.assign_run(&handle.task.id, rid).await;
                }
                self.record_resident_command(
                    &by_principal,
                    &name,
                    &command,
                    &cwd,
                    None,
                    ready.as_deref(),
                    run_id.as_deref(),
                    true,
                    &handle.task.id,
                )
                .await;
                recovered += 1;
            }
        }
        recovered
    }

    /// Newest `(created_ms, task_id)` for every agent session `asid` ever
    /// recorded in `task_attempts`, so a session whose task later failed over
    /// to a second session still knows a newer task ran on it.
    pub(crate) async fn attempt_session_owners(&self) -> HashMap<String, (u64, String)> {
        let Ok(sql) = self.sql() else {
            return HashMap::new();
        };
        sql.call(|c| {
            let mut stmt = c.prepare(
                "SELECT a.asid, t.created_ms, t.id
                 FROM task_attempts a
                 JOIN tasks t ON t.id = a.task_id
                 WHERE a.asid IS NOT NULL AND a.asid != ''",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut out: HashMap<String, (u64, String)> = HashMap::new();
            for row in rows {
                let (asid, created_ms, task_id) = row?;
                let cand = (created_ms, task_id);
                out.entry(asid)
                    .and_modify(|best| {
                        if cand > *best {
                            *best = cand.clone();
                        }
                    })
                    .or_insert(cand);
            }
            Ok(out)
        })
        .await
        .unwrap_or_default()
    }

    /// The newest-created task ever bound to agent session `asid` (either via
    /// its current `binding` or an earlier `task_attempts.asid` before failover).
    pub(crate) async fn latest_task_id_for_session(&self, asid: &str) -> Option<TaskId> {
        let tasks = self
            .store
            .list(TaskFilter {
                asid: Some(asid.to_owned()),
                limit: 50,
                ..Default::default()
            })
            .await
            .ok()?;
        let from_bindings = tasks
            .into_iter()
            .filter(|t| {
                t.kind == TaskKind::Delegation
                    && !matches!(t.state, TaskState::Queued | TaskState::Dispatching)
            })
            .max_by_key(|t| (t.created_ms, t.id.0.clone()))
            .map(|t| (t.created_ms, t.id));
        let from_attempts = match self.sql() {
            Ok(sql) => {
                let asid_owned = asid.to_owned();
                sql.call(move |c| {
                    let mut stmt = c.prepare(
                        "SELECT t.created_ms, t.id
                         FROM task_attempts a
                         JOIN tasks t ON t.id = a.task_id
                         WHERE a.asid = ?1",
                    )?;
                    let rows = stmt.query_map([asid_owned], |row| {
                        Ok((row.get::<_, i64>(0)? as u64, TaskId(row.get(1)?)))
                    })?;
                    let mut best: Option<(u64, TaskId)> = None;
                    for row in rows {
                        let cand = row?;
                        if best
                            .as_ref()
                            .is_none_or(|b| (cand.0, &cand.1 .0) > (b.0, &b.1 .0))
                        {
                            best = Some(cand);
                        }
                    }
                    Ok(best)
                })
                .await
                .ok()
                .flatten()
            }
            Err(_) => None,
        };
        from_bindings
            .into_iter()
            .chain(from_attempts)
            .max_by(|a, b| (a.0, &a.1 .0).cmp(&(b.0, &b.1 .0)))
            .map(|(_, id)| id)
    }

    /// Close one superseded open task bound to a session that now has a newer turn.
    pub(crate) async fn supersede_task(&self, task: &Task) -> bool {
        if task.state.is_terminal() {
            return false;
        }
        self.take_queued_sends(&task.id);
        let to = match task.state {
            TaskState::Queued | TaskState::Dispatching => TaskState::Cancelled,
            _ => TaskState::Done,
        };
        let mut mv = change(to);
        mv.source = "superseded".into();
        mv.note = Some("superseded by a newer turn in the same session".into());
        match self.settle(task, mv).await {
            Ok(settled) => {
                self.told_task(&settled).await;
                true
            }
            Err(_) => false,
        }
    }

    /// Settle any older open tasks still bound to `asid` when a newer task takes over.
    pub(crate) async fn supersede_older_session_tasks(&self, asid: &str, keep: &TaskId) -> usize {
        let Ok(open) = self
            .store
            .list(TaskFilter {
                asid: Some(asid.to_owned()),
                states: Some(OPEN_STATES.to_vec()),
                limit: 50,
                ..Default::default()
            })
            .await
        else {
            return 0;
        };
        let mut closed = 0;
        for older in open {
            if older.id == *keep || older.kind != TaskKind::Delegation {
                continue;
            }
            if self.supersede_task(&older).await {
                closed += 1;
            }
        }
        closed
    }

    /// Frozen report captured when an `IdleUnconfirmed` callback task yielded its
    /// resident session to another caller, direct user prompt, or notice turn.
    pub(crate) async fn turn_settled_note(&self, task: &Task) -> Option<String> {
        let since = task.reopened_ms.unwrap_or(task.created_ms);
        let events = self.store.events(&task.id).await.ok()?;
        events.into_iter().rev().find_map(|event| {
            if event.at_ms < since || event.source != TURN_SETTLED {
                return None;
            }
            event
                .note
                .as_deref()
                .map(str::trim)
                .filter(|note| !note.is_empty())
                .map(str::to_owned)
        })
    }

    /// Seal an `IdleUnconfirmed` delegation task before an unrelated turn runs
    /// in the same session, preserving any untold report for its original caller
    /// while preventing the new turn from reopening it into a stale or cyclic notice.
    pub(crate) async fn settle_idle_callback_task(&self, state: &AppState, task: &Task) -> bool {
        if task.kind != TaskKind::Delegation || task.state != TaskState::IdleUnconfirmed {
            return false;
        }
        if self.notice_of(&task.id).await.is_none() || self.is_told(task).await {
            return self.supersede_task(task).await;
        }
        self.take_queued_sends(&task.id);
        let frozen = super::notices::task_report_body(state, task).await;
        let mut mv = change(TaskState::Done);
        mv.source = TURN_SETTLED.into();
        mv.summary = task.summary.clone();
        mv.note = frozen.or_else(|| task.summary.clone());
        self.settle(task, mv).await.is_ok()
    }

    /// Detach finished or idle delegated/Bot sub-tasks on `asid` before a
    /// direct user prompt or one-way `@session` handoff starts a standalone
    /// interactive turn, preventing the chat from reopening or triggering
    /// Shepherd verification on a prior Bot assignment.
    pub(crate) async fn detach_idle_callback_tasks(&self, state: &AppState, asid: &str) {
        let Ok(recent) = self
            .store
            .list(TaskFilter {
                asid: Some(asid.to_owned()),
                limit: 20,
                ..Default::default()
            })
            .await
        else {
            return;
        };
        let mut has_active_turn = false;
        let mut latest_is_subtask = false;
        let mut latest_agent: Option<String> = None;
        if let Some(latest) = recent
            .iter()
            .filter(|t| t.kind == TaskKind::Delegation)
            .max_by(|a, b| (a.created_ms, &a.id.0).cmp(&(b.created_ms, &b.id.0)))
        {
            has_active_turn = matches!(
                latest.state,
                TaskState::Queued | TaskState::Dispatching | TaskState::Working
            ) || self.pending_queued_sends(&latest.id) > 0;
            latest_is_subtask = self.is_delegated_subtask(state, latest).await;
            if let TaskBinding::AgentSession { agent_id, .. } = &latest.binding {
                latest_agent = Some(agent_id.clone());
            }
        }
        for task in &recent {
            if task.kind != TaskKind::Delegation
                || task.state != TaskState::IdleUnconfirmed
                || self.pending_queued_sends(&task.id) > 0
            {
                continue;
            }
            if self.notice_of(&task.id).await.is_some()
                && self.run_of(&task.id).await.ok().flatten().is_none()
            {
                self.settle_idle_callback_task(state, task).await;
            }
        }
        if latest_is_subtask && !has_active_turn {
            self.mark_session_detached(asid);
            if let Some(agent_id) = latest_agent {
                crate::mcp::run_tokens::release_reused_ordinary_session(state, &agent_id, asid)
                    .await;
                if let Some(manager) = state.agent_runtime.manager_for_agent(&agent_id).await {
                    if manager.agent().takes_session_instructions() {
                        let _ = manager
                            .agent()
                            .remove_session_instruction(
                                asid,
                                crate::mcp::inject::SESSION_INSTRUCTION_KEY,
                            )
                            .await;
                    }
                    let _ = manager.agent().refresh_session_mcp(asid).await;
                }
            }
        }
    }

    /// Before reusing `asid` for a new Bot assignment reporting to `incoming_target`,
    /// freeze any untold `IdleUnconfirmed` task belonging to a different caller so
    /// `supersede_older_session_tasks` does not swallow that earlier caller's report.
    pub(crate) async fn settle_prior_idle_tasks_for_new_caller(
        &self,
        state: &AppState,
        asid: &str,
        incoming_target: Option<&NoticeTarget>,
    ) {
        let Ok(open) = self
            .store
            .list(TaskFilter {
                asid: Some(asid.to_owned()),
                states: Some(vec![TaskState::IdleUnconfirmed]),
                limit: 20,
                ..Default::default()
            })
            .await
        else {
            return;
        };
        for older in open {
            if older.kind != TaskKind::Delegation {
                continue;
            }
            let prev_target = self.notice_of(&older.id).await;
            if prev_target.is_some() && prev_target.as_ref() != incoming_target {
                self.settle_idle_callback_task(state, &older).await;
            }
        }
    }

    /// Before injecting `[Muqun task update]` for `children` into `target_asid`,
    /// seal any `IdleUnconfirmed` callback-bound task on `target_asid` that is
    /// not an acyclic direct parent of `children`, breaking `A <-> B` notice loops.
    pub(crate) async fn settle_unrelated_idle_tasks_before_notice(
        &self,
        state: &AppState,
        target_asid: &str,
        children: &[Task],
    ) {
        let Ok(open) = self
            .store
            .list(TaskFilter {
                asid: Some(target_asid.to_owned()),
                states: Some(vec![TaskState::IdleUnconfirmed]),
                limit: 20,
                ..Default::default()
            })
            .await
        else {
            return;
        };
        let child_asids: Vec<String> = children
            .iter()
            .filter_map(|c| match &c.binding {
                TaskBinding::AgentSession { asid, .. } => Some(asid.clone()),
                _ => None,
            })
            .collect();
        for task in open {
            if task.kind != TaskKind::Delegation || self.notice_of(&task.id).await.is_none() {
                continue;
            }
            let is_direct_parent = children
                .iter()
                .any(|child| child.parent.as_ref() == Some(&task.id));
            let acyclic = is_direct_parent
                && self
                    .check_session_notice_chain(
                        target_asid,
                        None,
                        &child_asids,
                        MAX_LOCAL_DELEGATION_DEPTH,
                    )
                    .await
                    .is_ok();
            if !acyclic {
                self.settle_idle_callback_task(state, &task).await;
            }
        }
    }

    async fn active_callback_task_for(&self, asid: &str) -> Option<Task> {
        if self.is_session_detached(asid) {
            return None;
        }
        let latest_for_session = self.latest_task_id_for_session(asid).await;
        let open = self
            .store
            .list(TaskFilter {
                asid: Some(asid.to_owned()),
                states: Some(OPEN_STATES.to_vec()),
                limit: 20,
                ..Default::default()
            })
            .await
            .ok()?;
        let mut candidates = open;
        candidates.sort_by(|a, b| (b.created_ms, &b.id.0).cmp(&(a.created_ms, &a.id.0)));
        for task in candidates {
            if task.kind != TaskKind::Delegation {
                continue;
            }
            if latest_for_session
                .as_ref()
                .is_some_and(|latest| *latest != task.id)
            {
                continue;
            }
            let Some(NoticeTarget::Session {
                asid: ref target_asid,
                ..
            }) = self.notice_of(&task.id).await
            else {
                // Newest task on this session is not callback-bound (e.g. a
                // top-level Lead or user task), so older tasks do not chain it.
                return None;
            };
            if target_asid == asid {
                continue;
            }
            if matches!(
                task.state,
                TaskState::Queued
                    | TaskState::Dispatching
                    | TaskState::Working
                    | TaskState::Waiting
            ) {
                return Some(task);
            }
            if task.state == TaskState::IdleUnconfirmed {
                let has_active_children = self
                    .store
                    .child_counts(vec![task.id.clone()])
                    .await
                    .ok()
                    .and_then(|mut map| map.remove(&task.id))
                    .is_some_and(|counts| counts.active > 0 || counts.waiting > 0);
                if !self.is_told(&task).await || has_active_children {
                    return Some(task);
                }
            }
        }
        None
    }

    /// Walk active `NoticeTarget::Session` edges upward from `caller_asid` to
    /// reject cyclic delegations (`A -> B -> A`) and unbounded nested chains.
    pub(crate) async fn check_session_notice_chain(
        &self,
        caller_asid: &str,
        target_asid: Option<&str>,
        target_bot_asids: &[String],
        max_depth: usize,
    ) -> Result<(), &'static str> {
        let has_explicit_target = target_asid.is_some() || !target_bot_asids.is_empty();
        let matches_target = |asid: &str| {
            target_asid.is_some_and(|t| t == asid) || target_bot_asids.iter().any(|b| b == asid)
        };
        if matches_target(caller_asid) {
            return Err("Delegation loop refused: cannot delegate to the calling session itself.");
        }
        let mut visited = HashSet::new();
        visited.insert(caller_asid.to_owned());
        let mut cur = caller_asid.to_owned();
        let mut depth = 0usize;
        loop {
            let Some(active) = self.active_callback_task_for(&cur).await else {
                return Ok(());
            };
            let Some(NoticeTarget::Session {
                asid: parent_asid, ..
            }) = self.notice_of(&active.id).await
            else {
                return Ok(());
            };
            if parent_asid == cur {
                return Ok(());
            }
            depth += 1;
            if matches_target(&parent_asid) {
                return Err(
                    "Delegation loop refused: target session is already waiting on this caller chain.",
                );
            }
            if depth >= max_depth {
                return Err(
                    "Maximum nested delegation depth reached; complete this task and let the parent coordinate further work.",
                );
            }
            if !visited.insert(parent_asid.clone()) {
                if has_explicit_target {
                    return Err(
                        "Delegation loop refused: cyclic session reporting chain detected.",
                    );
                }
                // A brand-new session has no outgoing callback edges and cannot
                // introduce a cycle; stop walking a stale historical cycle.
                return Ok(());
            }
            cur = parent_asid;
        }
    }

    /// Whether an open task is bound to agent session `asid`.
    pub(crate) async fn session_has_open_task(&self, asid: &str) -> bool {
        self.open_task_for(asid).await.is_some()
    }

    /// Active running (`Queued | Dispatching | Working`) task id bound to `asid`, if any.
    pub(crate) async fn running_task_for_session(&self, asid: &str) -> Option<TaskId> {
        self.open_task_for(asid)
            .await
            .filter(|t| {
                matches!(
                    t.state,
                    TaskState::Queued | TaskState::Dispatching | TaskState::Working
                )
            })
            .map(|t| t.id)
    }

    /// The newest open task bound to agent session `asid`, if any.
    async fn open_task_for(&self, asid: &str) -> Option<Task> {
        let open = self
            .store
            .list(TaskFilter {
                asid: Some(asid.to_owned()),
                states: Some(OPEN_STATES.to_vec()),
                limit: 20,
                ..Default::default()
            })
            .await;
        match open {
            Ok(tasks) => tasks
                .into_iter()
                .max_by_key(|t| (t.created_ms, t.id.0.clone())),
            Err(error) => {
                tracing::debug!(%error, "task lookup by session failed");
                None
            }
        }
    }

    /// What the ended turn makes of `task` ([`turn_end`]), if its session
    /// went idle after the task was created (it worked on the prompt in
    /// between) and that moves the task.
    async fn finished_change(&self, state: &AppState, task: &Task) -> Option<TaskChange> {
        let TaskBinding::AgentSession { agent_id, asid } = &task.binding else {
            return None;
        };
        let manager = state.agent_runtime.manager_for_agent(agent_id).await?;
        let session = manager.sessions().get_session(asid).await.ok()?;
        if !finished_since(&session, task.reopened_ms.unwrap_or(task.created_ms)) {
            return None;
        }
        let to = turn_end(&turn_timeline(&manager, asid, task).await);
        self.moves(task, &to).await.then_some(to)
    }

    /// Whether `to` moves `task`: a change of state, or a task blocked by
    /// its agent blocked again for a new reason (which replaces the old).
    pub(crate) async fn moves(&self, task: &Task, to: &TaskChange) -> bool {
        if to.to != task.state {
            return true;
        }
        to.to == TaskState::Waiting
            && to.summary.is_some()
            && to.summary != task.summary
            && self.blocked_at(&task.id).await.is_some()
    }

    /// The agent working on `id` says how it ended (`tasks.complete`; the
    /// caller has checked the agent owns the task): done, or blocked
    /// (`waiting`), with `summary`. A task that has already ended, or is
    /// already where it would move, is answered as it stands.
    #[cfg(test)] // `tasks.complete` calls `complete_with`.
    pub(crate) async fn complete(
        &self,
        id: &TaskId,
        summary: &str,
        outcome: Outcome,
    ) -> Result<TaskView, TaskError> {
        self.complete_with(id, summary, outcome, None).await
    }

    /// [`Self::complete`], storing the structured `result` the agent gave
    /// (`tasks.complete`) before the task moves, so whoever hears it move
    /// reads it. A task that has already ended keeps the result it had. A
    /// call without one clears a question left by an earlier `blocked`.
    pub(crate) async fn complete_with(
        &self,
        id: &TaskId,
        summary: &str,
        outcome: Outcome,
        result: Option<&crate::orchestration::kernel::types::WorkResult>,
    ) -> Result<TaskView, TaskError> {
        let (to, source) = match outcome {
            Outcome::Done => (TaskState::Done, "tasks_complete"),
            Outcome::Blocked => (TaskState::Waiting, COMPLETE_BLOCKED),
        };
        let full_summary = summary.trim();
        let to = TaskChange {
            summary: Some(summary_line(summary)?.ok_or(TaskError::InvalidSummary)?),
            note: (!full_summary.is_empty()).then(|| full_summary.to_owned()),
            source: source.into(),
            ..change(to)
        };
        if outcome == Outcome::Blocked {
            // The reporting turn has not been seen to end yet.
            if let Ok(mut live) = self.live.lock() {
                live.idled.remove(id);
            }
        } else if let Some(open) = self.open_children(id).await {
            // Done means the whole of it: a child still out (working,
            // paused, waiting) is finished or cancelled first.
            return Err(TaskError::ChildrenOpen(open));
        }
        let stored = match result {
            Some(result) => Some(result.clone()),
            // A store that keeps no results has no question to clear.
            None => self
                .result_of(id)
                .await
                .ok()
                .flatten()
                .filter(|stored| stored.question.is_some())
                .map(|stored| crate::orchestration::kernel::types::WorkResult {
                    question: None,
                    ..stored
                }),
        };
        if let Some(stored) = stored {
            // Only while the task has not ended: the first completion's
            // result stands.
            let json =
                serde_json::to_string(&stored).map_err(|error| TaskError::Store(error.into()))?;
            let [done, failed, cancelled] =
                [TaskState::Done, TaskState::Failed, TaskState::Cancelled].map(|state| {
                    serde_json::to_value(state)
                        .ok()
                        .and_then(|text| text.as_str().map(str::to_owned))
                        .unwrap_or_default()
                });
            let sql = self.store.sqlite().ok_or_else(|| {
                TaskError::Store(anyhow::anyhow!("the task store keeps no results"))
            })?;
            let id = id.0.clone();
            sql.call(move |c| {
                Ok(c.execute(
                    "UPDATE tasks SET result_json = ?2 WHERE id = ?1 AND state NOT IN (?3, ?4, ?5)",
                    rusqlite::params![id, json, done, failed, cancelled],
                )?)
            })
            .await?;
        }
        if outcome == Outcome::Done {
            let queued = self.pending_queued_sends(id);
            if queued > 0 {
                return Err(TaskError::QueuedMessagesPending(queued));
            }
        }
        self.finish(id, to).await
    }

    /// A sentence naming task `id`'s sub-tasks that have not ended, if any:
    /// `mini is still on 'Checking Xcode version'; wait for it or cancel it.`
    async fn open_children(&self, id: &TaskId) -> Option<String> {
        let filter = TaskFilter {
            root: Some(id.clone()),
            states: Some(OPEN_STATES.to_vec()),
            limit: 20,
            ..Default::default()
        };
        let candidates = self.store.list(filter).await.ok()?;
        let mut open = Vec::new();
        for child in candidates {
            if child.id == *id {
                continue;
            }
            if child.state == TaskState::IdleUnconfirmed
                && matches!(child.binding, TaskBinding::AgentSession { .. })
                && self.pending_queued_sends(&child.id) == 0
                && self.is_told(&child).await
            {
                continue;
            }
            let who = match &child.binding {
                TaskBinding::Peer { peer_name, .. } => peer_name.clone(),
                _ => String::from("A sub-task"),
            };
            let title = self.title_of(&child).unwrap_or_else(|| {
                marker::title(
                    child.label.as_deref(),
                    child.session_title.as_deref(),
                    &child.goal,
                )
            });
            open.push(format!("{who} is still on '{title}'"));
        }
        (!open.is_empty()).then(|| {
            let it = if open.len() == 1 { "it" } else { "them" };
            format!("{}; wait for {it} or cancel {it}.", open.join("; "))
        })
    }

    /// Recorded provenance note on the task's latest cancellation transition,
    /// so parent notices and readers can tell who cancelled a task and why.
    pub(crate) async fn cancellation_note(&self, task: &Task) -> Option<String> {
        if task.state != TaskState::Cancelled {
            return None;
        }
        let since = task.reopened_ms.unwrap_or(task.created_ms);
        let events = self.store.events(&task.id).await.ok()?;
        events.into_iter().rev().find_map(|event| {
            if event.at_ms < since || event.to != TaskState::Cancelled {
                return None;
            }
            let note = event.note.as_deref().map(str::trim).unwrap_or_default();
            if !note.is_empty() {
                return Some(note.to_owned());
            }
            match event.source.as_str() {
                "assistant_cancel" => {
                    Some("it was cancelled by the parent assistant (tasks.cancel).".into())
                }
                "peer_cancel" => Some("it was cancelled by the requesting computer.".into()),
                "user_cancel" => Some("it was cancelled by the user.".into()),
                "superseded" => {
                    Some("it was cancelled because a newer task took over its session.".into())
                }
                FOLLOWER => {
                    Some("it was cancelled because its agent session was interrupted.".into())
                }
                _ => None,
            }
        })
    }

    /// Full un-squashed `summary` or blocked reason (with event timestamp)
    /// recorded on the task's completion/blocking event in the current round.
    pub(crate) async fn completion_event(&self, task: &Task) -> Option<(u64, String)> {
        let since = task.reopened_ms.unwrap_or(task.created_ms);
        let events = self.store.events(&task.id).await.ok()?;
        events.into_iter().rev().find_map(|event| {
            if event.at_ms < since
                || !matches!(
                    event.source.as_str(),
                    "tasks_complete" | COMPLETE_BLOCKED | marker::MARKER_BLOCKED
                )
            {
                return None;
            }
            let note = event
                .note
                .as_deref()
                .map(str::trim)
                .filter(|note| !note.is_empty())?
                .to_owned();
            Some((event.at_ms, note))
        })
    }

    /// Whether the task `id` is `waiting` because its agent said it is
    /// blocked (`tasks.complete` with outcome `blocked`, or the blocked
    /// marker), and how: its last event says so.
    pub(crate) async fn blocked_at(&self, id: &TaskId) -> Option<Blocked> {
        let events = self.store.events(id).await.ok()?;
        let last = events.last()?;
        let by_marker = last.source == marker::MARKER_BLOCKED;
        let blocked =
            last.to == TaskState::Waiting && (by_marker || last.source == COMPLETE_BLOCKED);
        blocked.then_some(Blocked {
            at_ms: last.at_ms,
            by_marker,
        })
    }

    /// Whether a blocked task stays `waiting` instead of moving `to`: a
    /// turn that ends without the done marker does not pause it, and only a
    /// turn of its session after the one that reported the block (the user
    /// answered) is work again -- for a marker, any turn that runs, as the
    /// reporting one had ended when it was read; for `tasks.complete`, one
    /// after the follower saw the session go idle since the call, or any
    /// once this gateway started after it. A pane task's follower keeps the
    /// same rule itself.
    async fn holds(&self, task: &Task, to: TaskState) -> bool {
        if !matches!(to, TaskState::Working | TaskState::IdleUnconfirmed) {
            return false;
        }
        let Some(blocked) = self.blocked_at(&task.id).await else {
            return false;
        };
        if !matches!(task.binding, TaskBinding::AgentSession { .. }) {
            return false;
        }
        // `working` is only ever proposed on a sign of a running turn (a busy
        // event, a running session); a session read need not agree -- an
        // OpenCode v2 read always says idle -- so only the order of events
        // decides which turn it is. One after a marker block is a new turn:
        // the marker was read on its turn's idle. One after a `tasks.complete`
        // block is, once its session was seen idle since; a gateway started
        // after the block never saw the reporting turn run, so takes the next
        // turn it sees as the answer.
        if to == TaskState::IdleUnconfirmed {
            return true;
        }
        let ended = blocked.by_marker
            || self.started_ms > blocked.at_ms
            || self
                .live
                .lock()
                .ok()
                .is_some_and(|live| live.idled.contains(&task.id));
        !ended
    }

    /// The follower saw `task`'s session go idle now.
    fn idle_seen(&self, task: &Task) {
        if let Ok(mut live) = self.live.lock() {
            live.idled.insert(task.id.clone());
        }
    }

    /// What `default_cwd` is for `device`: the folder its newest task ran
    /// in while that is still a directory, else the home directory -- named
    /// from `~` (`~`, `~/<path>`), so no user name is shown. `None` when the
    /// task store cannot be read.
    pub(crate) async fn default_cwd(&self, device: &TaskPrincipal) -> Option<String> {
        match self.store.latest_device_cwd(device).await {
            Ok(Some(dir)) if Path::new(&dir).is_dir() => {
                Some(home_relative(&dir, dirs::home_dir().as_deref()))
            }
            Ok(_) => Some("~".to_owned()),
            Err(error) => {
                tracing::debug!(%error, "default folder not read");
                None
            }
        }
    }

    /// The device confirms that a delegation it opened, paused
    /// (`idle_unconfirmed`) or waiting on the user, is finished: done, with
    /// `summary` when one is given and the hint it had otherwise. Confirming
    /// a done task again answers it as it stands.
    pub(crate) async fn confirm(
        &self,
        id: &TaskId,
        summary: Option<&str>,
    ) -> Result<TaskView, TaskError> {
        if let Some(summary) = summary {
            summary_line(summary)?;
        }
        let task = self.store.get(id).await?.ok_or(TaskError::NotFound)?;
        // A mirror is settled here in any open state (its computer may be
        // quiet, §10.11); the task over there is left as it is.
        let mirror = matches!(task.binding, TaskBinding::Peer { .. });
        // Opened by a device, or by another of the owner's computers: the
        // phone owns both, and confirms either.
        let opened_by_owner = matches!(task.origin, TaskOrigin::Device | TaskOrigin::Peer);
        if task.state == TaskState::Done && (opened_by_owner || mirror) {
            return Ok(self.present(&task).await);
        }
        let confirmable = task.kind == TaskKind::Delegation
            && ((opened_by_owner && paused(task.state)) || (mirror && !task.state.is_terminal()));
        if !confirmable {
            return Err(TaskError::NotConfirmable);
        }
        // A blank summary keeps the hint.
        let summary = summary.map(summary_line).transpose()?.flatten();
        let done = TaskChange {
            summary,
            source: "device_confirm".into(),
            ..change(TaskState::Done)
        };
        self.finish(id, done).await
    }

    /// The device deletes ended task `id` with its history, as retention
    /// would; the agent session it was bound to is left alone. Published as
    /// `task.deleted`, then its parent, whose children moved.
    pub(crate) async fn delete(&self, id: &TaskId) -> Result<(), TaskError> {
        let (task, seq) =
            self.store
                .delete_ended(id)
                .await
                .map_err(|error| match error.downcast_ref() {
                    Some(TaskStoreError::NotFound) => TaskError::NotFound,
                    Some(TaskStoreError::Open(_)) => TaskError::NotEnded,
                    Some(TaskStoreError::ChildrenOpen) => {
                        TaskError::ChildrenOpen("a sub-task of it has not ended".into())
                    }
                    _ => TaskError::Store(error),
                })?;
        tracing::info!(task = %id.0, state = ?task.state, "task deleted");
        if let Ok(mut live) = self.live.lock() {
            live.lines.remove(id);
            live.titles.remove(id);
            live.idled.remove(id);
            live.waiting_on.remove(id);
            if let TaskBinding::AgentSession { asid, .. } = &task.binding {
                live.sessions.remove(asid);
                live.task_sessions.remove(asid);
            }
        }
        let _ = self.events.send(TaskDomainEvent::Deleted {
            task_id: id.0.clone(),
            seq,
        });
        if let Some(parent) = &task.parent {
            if let Ok(Some(parent)) = self.store.get(parent).await {
                let _ = self.events.send(TaskDomainEvent::Updated {
                    task: Box::new(self.present(&parent).await),
                    seq: parent.seq,
                });
            }
        }
        Ok(())
    }

    /// `to` (done, or waiting when blocked) through the states between; a
    /// task that ended meanwhile, or already stands there, is answered as
    /// it stands.
    async fn finish(&self, id: &TaskId, to: TaskChange) -> Result<TaskView, TaskError> {
        let target = to.to;
        match self.move_to(id, to).await {
            Ok(task) => Ok(self.present(&task).await),
            Err(error) if is_illegal_transition(&error) => {
                let now = self.store.get(id).await?.ok_or(TaskError::NotFound)?;
                if now.state.is_terminal() || now.state == target {
                    return Ok(self.present(&now).await);
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

/// What a timeline item says an agent is doing, as a progress line: a tool
/// call (see [`tool_line`]; a failed call with its error), or the start of
/// an assistant message. Nothing for the rest, or for a call that says
/// nothing more than its tool's name (the line before stands).
fn progress_line(item: &TimelineItem) -> Option<String> {
    match &item.part {
        AgentPart::Tool(call) => {
            let what = tool_line(call)?;
            Some(match &call.error {
                Some(error) => format!("{what} failed: {}: {}", error.name, error.message),
                None => what,
            })
        }
        // The marker line is the end, said to the gateway, not progress.
        AgentPart::Text { text } if item.role == TimelineRole::Assistant => {
            super::transcript::without_any_marker(text)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        }
        _ => None,
    }
}

/// A tool call in words: its title when that says more than its argument,
/// else `<tool>` and the argument it acts on -- a file (a patch's too), else
/// a command's first line, a pattern, a query or a url -- as inline code.
/// A title that only restates that argument (OpenCode's adapter derives
/// titles from them) is the argument. Never a bare name: a call whose
/// arguments name nothing readable (or have not streamed in yet) has no
/// line, and the line before stands.
fn tool_line(call: &ToolCall) -> Option<String> {
    let arg = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| call.input.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    // A patch names its files inside its text (`*** Update File: <path>`).
    let patched = || {
        arg(&["patchText", "patch"])?.lines().find_map(|line| {
            ["*** Update File:", "*** Add File:", "*** Delete File:"]
                .iter()
                .find_map(|head| line.strip_prefix(head))
                .map(str::trim)
        })
    };
    let whole = arg(&["filePath", "file_path", "path"])
        .or_else(patched)
        .or_else(|| arg(&["command", "pattern", "query", "url"]));
    let title = call
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty() && *title != call.name);
    let Some(whole) = whole else {
        return title.map(str::to_owned);
    };
    let target = whole.lines().next().unwrap_or(whole).trim();
    let restates = |title: &str| target.ends_with(title) || whole.ends_with(title);
    let line = match title {
        Some(title) if !restates(title) => title.to_owned(),
        // The whole line fits the progress line, so its fence is never cut.
        _ => {
            let room = PROGRESS_CHARS.saturating_sub(call.name.chars().count() + 1);
            format!("{} {}", call.name, code(target, room))
        }
    };
    Some(line)
}

/// `text` as inline code of at most `room` characters, `text` cut with `…`
/// to fit: the app reads progress as markdown, and a path like
/// `src/__tests__/a.ts` must not turn bold. The fence is one backtick
/// longer than any run inside.
fn code(text: &str, room: usize) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let text = one_line(text, room.saturating_sub(2 * fence.len() + 2).max(1));
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// How many sessions' "is it a task's?" answers are remembered before the
/// negative ones are dropped.
const TASK_SESSION_CACHE: usize = 4096;

/// Whether `title` is what an adapter shows for a session that has not been
/// named (its id, T3's "New thread", DeepSeek's placeholder): never a
/// task's title.
pub fn untitled_placeholder(asid: &str, title: &str) -> bool {
    title == asid
        || title == crate::agents::adapters::t3::driver::NEW_THREAD_TITLE
        || title == crate::agents::adapters::deepseek::mapper::UNTITLED
}

/// Generic `"Orchestration"` labels written by earlier builds on top-level
/// orchestration tasks should not hide the bound session's real title.
fn effective_label(task: &Task) -> Option<&str> {
    let label = task.label.as_deref()?;
    if label == "Orchestration"
        && task
            .client_ref
            .as_deref()
            .is_some_and(|client_ref| client_ref.starts_with("orchestration:"))
    {
        return None;
    }
    Some(label)
}

/// A parent's progress while a child works: `Waiting for mini · 3 min`.
fn waiting_line(who: &str, elapsed_ms: u64) -> String {
    let minutes = elapsed_ms / 60_000;
    let elapsed = match minutes {
        0 => String::from("under a minute"),
        1..=59 => format!("{minutes} min"),
        _ => format!("{} h {} min", minutes / 60, minutes % 60),
    };
    format!("Waiting for {who} · {elapsed}")
}

/// Stopped short of an end: waiting on the user, or paused without saying
/// it is finished.
fn paused(state: TaskState) -> bool {
    matches!(state, TaskState::Waiting | TaskState::IdleUnconfirmed)
}

/// What an ended turn makes of a session delegation. A stop is not an end
/// -- the agent may be asking something, have stopped early, or go on after
/// a tool round -- so only the completion marker ([`marker::DONE_MARKER`]
/// at the start of a line of its last message, the rule a terminal agent's
/// screen is read by) is `done`, with the marker's summary, and the blocked
/// marker is `waiting` with its reason. Without one the task is
/// `idle_unconfirmed`, its summary the last message's line as a hint.
pub(crate) fn turn_end(items: &[TimelineItem]) -> TaskChange {
    let last = last_assistant_text(items);
    match last.as_deref().and_then(marker::marker) {
        Some(marker::Marker::Done(summary)) => TaskChange {
            summary: Some(summary),
            ..change(TaskState::Done)
        },
        Some(marker::Marker::Blocked { reason, .. }) => TaskChange {
            summary: Some(reason.clone()),
            note: Some(reason),
            source: marker::MARKER_BLOCKED.into(),
            ..change(TaskState::Waiting)
        },
        // The hint is what the reader sees: never a marker's text.
        None => TaskChange {
            summary: last
                .map(|text| one_line(&super::transcript::without_any_marker(&text), SUMMARY_CHARS)),
            ..change(TaskState::IdleUnconfirmed)
        },
    }
}

fn looks_like_shell_command(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('\n')
        || trimmed.contains("<<")
        || trimmed.contains("$(")
        || trimmed.contains("&&")
        || trimmed.contains("||")
        || trimmed.contains("; ")
        || trimmed.len() > 140
    {
        return true;
    }
    let prefixes = [
        "cd ", "mkdir ", "cat ", "rm ", "cp ", "mv ", "git ", "bun ", "npm ", "pnpm ", "yarn ",
        "cargo ", "python", "node ", "bash ", "sh ", "curl ", "ssh ", "scp ", "rg ", "grep ",
        "sed ", "awk ", "chmod ", "export ", "for ", "while ", "if ", "echo ", "find ", "ls ",
        "test ",
    ];
    if prefixes.iter().any(|p| trimmed.starts_with(p)) {
        return true;
    }
    if trimmed.contains("$(") || trimmed.contains(" && ") || trimmed.contains(" || ") {
        return true;
    }
    // Variable assignment prefix like `R=/home/ryu/...; ...` or `FOO=bar cmd`
    if let Some((lhs, rhs)) = trimmed.split_once('=') {
        if !lhs.is_empty()
            && lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && (rhs.starts_with('/') || rhs.starts_with('~') || rhs.contains(';'))
        {
            return true;
        }
    }
    false
}

fn current_model_matches_exact(
    current: Option<&ModelRef>,
    wanted_model: &str,
    wanted_variant: Option<&str>,
) -> bool {
    let Some(cur) = current else {
        return false;
    };
    let wanted_model = wanted_model.trim();
    let model_matches = if let Some((prov, mid)) = wanted_model.split_once('/') {
        cur.provider_id.eq_ignore_ascii_case(prov) && cur.model_id.eq_ignore_ascii_case(mid)
    } else {
        cur.provider_id.is_empty() && cur.model_id.eq_ignore_ascii_case(wanted_model)
    };
    model_matches && cur.variant.as_deref() == wanted_variant
}

fn fallback_permission_summary(action: &str, tool: Option<&str>, prompt: &str) -> String {
    if looks_like_shell_command(prompt) {
        let label = tool
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(if action.trim().is_empty() {
                "tool"
            } else {
                action.trim()
            });
        format!("Waiting for {label} permission")
    } else {
        prompt.to_owned()
    }
}

/// A session task's move to `waiting` on a tool permission request: keeps a
/// human question prompt as-is, and replaces raw shell command payloads
/// (`cat > $R <<'E' ...`) with the Bot's own assistant line or a clean
/// `"Waiting for <tool> permission"` label.
async fn permission_waiting(
    manager: &AgentManager,
    task: &Task,
    action: &str,
    tool: Option<&str>,
    prompt: &str,
) -> TaskChange {
    if !looks_like_shell_command(prompt) {
        return asking(prompt);
    }
    if let TaskBinding::AgentSession { asid, .. } = &task.binding {
        let items = turn_timeline(manager, asid, task).await;
        if let Some(last_line) = last_assistant_text(&items)
            .map(|text| super::transcript::without_any_marker(&text))
            .and_then(|text| {
                text.lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .map(str::to_owned)
            })
        {
            return asking(&last_line);
        }
    }
    asking(&fallback_permission_summary(action, tool, prompt))
}

/// A session task's move to `waiting` on a question form titled `title`:
/// its `summary` is the agent's own question -- the last line of its last
/// message, when that came after the turn's last tool call -- else the
/// form's title. (A permission request's line is [`permission_waiting`].)
async fn form_waiting(manager: &AgentManager, task: &Task, title: &str) -> TaskChange {
    let TaskBinding::AgentSession { asid, .. } = &task.binding else {
        return asking(&fallback_permission_summary("form", None, title));
    };
    let items = turn_timeline(manager, asid, task).await;
    let last_tool = items
        .iter()
        .rposition(|item| matches!(item.part, AgentPart::Tool(_)));
    let last_text = items.iter().rposition(|item| {
        item.role == TimelineRole::Assistant
            && matches!(&item.part, AgentPart::Text { text } if !text.trim().is_empty())
    });
    let asked = match (last_text, last_tool) {
        (Some(text), tool)
            if tool.is_none_or(|tool| text > tool) || looks_like_shell_command(title) =>
        {
            last_assistant_text(&items)
                .map(|text| super::transcript::without_any_marker(&text))
                .and_then(|text| {
                    text.lines()
                        .rev()
                        .find(|line| !line.trim().is_empty())
                        .map(str::to_owned)
                })
        }
        _ => None,
    };
    let fallback = fallback_permission_summary("form", None, title);
    asking(asked.as_deref().unwrap_or(&fallback))
}

/// `dir` named from the home directory: `~` itself, `~/<rest>` below it,
/// else as it is. Both are canonicalized first, so a home reached through a
/// symlink still reads `~`.
pub fn home_relative(dir: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return dir.to_owned();
    };
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    match real(Path::new(dir)).strip_prefix(real(home)) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => dir.to_owned(),
    }
}

/// `task`'s session failed (`error`, if the agent gave one).
async fn failed_change(
    manager: &AgentManager,
    task: &Task,
    error: Option<&AgentErrorInfo>,
) -> TaskChange {
    let asid = match &task.binding {
        TaskBinding::AgentSession { asid, .. } => asid.as_str(),
        _ => "",
    };
    let why = session_failure(Some(manager), error, asid, task.created_ms).await;
    failed(why, error.cloned())
}

fn failed(why: String, error: Option<AgentErrorInfo>) -> TaskChange {
    TaskChange {
        summary: Some(why),
        note: error.map(|e| format!("{}: {}", e.name, e.message)),
        ..change(TaskState::Failed)
    }
}

/// The states a task is still open in.
pub(crate) const OPEN_STATES: [TaskState; 5] = [
    TaskState::Queued,
    TaskState::Dispatching,
    TaskState::Working,
    TaskState::Waiting,
    TaskState::IdleUnconfirmed,
];
pub(crate) const MAX_LOCAL_DELEGATION_DEPTH: usize = 8;
pub(crate) const TURN_SETTLED: &str = "turn_settled";
const FOLLOWER: &str = "task_follower";
/// The source of a move to `waiting` by `tasks.complete` with outcome
/// `blocked`.
pub(crate) const COMPLETE_BLOCKED: &str = "tasks_complete_blocked";

/// `to` recorded as from `source`, unless it is a blocked marker's move,
/// which keeps saying so ([`TaskService::blocked_at`] reads it).
pub(crate) fn sourced(to: TaskChange, source: &str) -> TaskChange {
    if to.source == marker::MARKER_BLOCKED {
        return to;
    }
    TaskChange {
        source: source.into(),
        ..to
    }
}
/// A failed session's summary when the agent gave no error.
pub(crate) const SESSION_FAILED: &str = "the agent session failed";

/// A failed session's summary, never just "failed": the agent's own error
/// (`<name>: <message>`), else the last thing the session's timeline says
/// went wrong (a failed tool call, a status line) or said.
pub(crate) async fn session_failure(
    manager: Option<&AgentManager>,
    error: Option<&AgentErrorInfo>,
    asid: &str,
    since_ms: u64,
) -> String {
    if let Some(error) = error {
        let agent = manager.map_or("the agent", |manager| {
            crate::agents::runtime::agent_display_name(manager.agent().kind())
                .unwrap_or("the agent")
        });
        return provider_failure(agent, error).unwrap_or_else(|| {
            one_line(&format!("{}: {}", error.name, error.message), SUMMARY_CHARS)
        });
    }
    let Some(manager) = manager else {
        return SESSION_FAILED.to_owned();
    };
    let items = summary_timeline(manager, asid, since_ms).await;
    let detail = items.iter().rev().find_map(|item| match &item.part {
        AgentPart::Tool(call) if call.error.is_some() => progress_line(item),
        AgentPart::Status { text } if !text.trim().is_empty() => Some(text.clone()),
        AgentPart::Text { .. } => progress_line(item),
        _ => None,
    });
    match detail {
        Some(detail) => one_line(&format!("{SESSION_FAILED}: {detail}"), SUMMARY_CHARS),
        None => SESSION_FAILED.to_owned(),
    }
}

/// A model provider's refusal (`provider.auth …`, `ProviderAuthError`,
/// `provider.*`) in words for a person, never the raw error:
/// `OpenCode could not reach its model provider (HTTP 403)`, or `OpenCode's
/// model provider refused the request (429)`. `None`: not a provider error.
fn provider_failure(agent: &str, error: &AgentErrorInfo) -> Option<String> {
    let name = error.name.to_ascii_lowercase();
    if !name.starts_with("provider") && name != "apierror" {
        return None;
    }
    // An HTTP error status, never a port (`…:443`) that happens to have three digits.
    let status = error.status.or_else(|| {
        let message = error.message.as_bytes();
        (0..message.len().saturating_sub(2)).find_map(|at| {
            let digits = &message[at..at + 3];
            let whole = digits.iter().all(u8::is_ascii_digit)
                && (at == 0 || !message[at - 1].is_ascii_digit() && message[at - 1] != b':')
                && message
                    .get(at + 3)
                    .is_none_or(|next| !next.is_ascii_digit());
            let code: u16 = std::str::from_utf8(digits).ok()?.parse().ok()?;
            (whole && (400..600).contains(&code)).then_some(code)
        })
    });
    let mut capital = agent.chars();
    let agent = match capital.next() {
        Some(first) => first.to_uppercase().chain(capital).collect::<String>(),
        None => String::new(),
    };
    Some(if name.contains("auth") {
        let status = status
            .map(|status| format!(" (HTTP {status})"))
            .unwrap_or_default();
        format!("{agent} could not reach its model provider{status}")
    } else {
        let status = status
            .map(|status| format!(" ({status})"))
            .unwrap_or_default();
        format!("{agent}'s model provider refused the request{status}")
    })
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TaskTouchedFile {
    pub path: String,
    /// `"observed"`, `"observed+declared"`, or `"declared"`.
    pub source: &'static str,
    pub additions: usize,
    pub deletions: usize,
    pub has_session_diff: bool,
    #[serde(skip)]
    pub session_diff: Option<String>,
}

pub(crate) struct TaskChangesExtract {
    pub touched_files: Vec<TaskTouchedFile>,
    pub unreported_files: Vec<String>,
    pub tool_evidence: String,
}

fn push_session_diff(slot: &mut Option<String>, incoming: &str) {
    const MAX_DIFF_PER_FILE: usize = 128 * 1024;
    let trimmed = incoming.trim();
    if trimmed.is_empty() {
        return;
    }
    match slot {
        Some(existing) if existing.len() < MAX_DIFF_PER_FILE && !existing.contains(trimmed) => {
            existing.push_str("\n\n");
            let remain = MAX_DIFF_PER_FILE.saturating_sub(existing.len());
            existing.push_str(&trimmed.chars().take(remain).collect::<String>());
        }
        None => {
            *slot = Some(trimmed.chars().take(MAX_DIFF_PER_FILE).collect::<String>());
        }
        _ => {}
    }
}

fn is_file_write_tool_name(raw_name: &str) -> bool {
    let lower = raw_name.trim().to_ascii_lowercase();
    let tail = lower
        .rsplit(['.', ':', '/'])
        .next()
        .unwrap_or(lower.as_str())
        .trim_start_matches("mcp__");
    matches!(
        tail,
        "write"
            | "edit"
            | "multiedit"
            | "notebookedit"
            | "write_file"
            | "edit_file"
            | "create_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "str_replace_editor"
    ) || tail.ends_with("__write_file")
        || tail.ends_with("__edit_file")
}

/// Extract per-task modified files and per-file session diffs from the Bot's
/// timeline during this task round, merged with `tasks.complete(result.files)`.
pub(crate) async fn extract_task_changes(state: &AppState, task: &Task) -> TaskChangesExtract {
    use std::collections::BTreeMap;

    let cwd = task.cwd.as_deref().unwrap_or("");
    let mut map: BTreeMap<String, TaskTouchedFile> = BTreeMap::new();
    let mut tool_evidence = String::new();

    if let TaskBinding::AgentSession { agent_id, asid } = &task.binding {
        if let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await {
            let items = turn_timeline(&manager, asid, task).await;
            let (_, evidence) =
                crate::orchestration::extract_timeline_evidence(items.iter().map(|i| &i.part));
            tool_evidence = evidence;

            let mut record_observed =
                |raw_path: &str, add: usize, del: usize, diff: Option<&str>| {
                    if crate::orchestration::is_ephemeral_scratch_path(cwd, raw_path) {
                        return;
                    }
                    let norm = crate::orchestration::normalize_changed_path(cwd, raw_path);
                    if norm.is_empty() {
                        return;
                    }
                    let entry = map.entry(norm.clone()).or_insert_with(|| TaskTouchedFile {
                        path: norm,
                        source: "observed",
                        additions: 0,
                        deletions: 0,
                        has_session_diff: false,
                        session_diff: None,
                    });
                    entry.additions = entry.additions.max(add);
                    entry.deletions = entry.deletions.max(del);
                    if let Some(d) = diff {
                        push_session_diff(&mut entry.session_diff, d);
                        entry.has_session_diff = entry.session_diff.is_some();
                    }
                };

            for item in &items {
                match &item.part {
                    AgentPart::Diff { file, diff } => {
                        let (mut add, mut del) = (0usize, 0usize);
                        for line in diff.lines() {
                            if line.starts_with("+++") || line.starts_with("---") {
                                continue;
                            }
                            if line.starts_with('+') {
                                add += 1;
                            } else if line.starts_with('-') {
                                del += 1;
                            }
                        }
                        record_observed(file, add, del, Some(diff));
                    }
                    AgentPart::Tool(tc) => {
                        if let Some(meta_files) = tc
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("files"))
                            .and_then(|v| v.as_array())
                        {
                            for f in meta_files {
                                if let Some(path) = f.get("path").and_then(|v| v.as_str()) {
                                    let add =
                                        f.get("additions").and_then(|v| v.as_u64()).unwrap_or(0)
                                            as usize;
                                    let del =
                                        f.get("deletions").and_then(|v| v.as_u64()).unwrap_or(0)
                                            as usize;
                                    let diff = f.get("diff").and_then(|v| v.as_str());
                                    record_observed(path, add, del, diff);
                                }
                            }
                        }
                        if is_file_write_tool_name(&tc.name) {
                            if let Some(raw_path) = tc
                                .input
                                .get("file_path")
                                .or_else(|| tc.input.get("path"))
                                .or_else(|| tc.input.get("target_file"))
                                .and_then(|v| v.as_str())
                            {
                                let old_s = tc
                                    .input
                                    .get("old_string")
                                    .or_else(|| tc.input.get("old_str"))
                                    .or_else(|| tc.input.get("Target"))
                                    .and_then(|v| v.as_str());
                                let new_s = tc
                                    .input
                                    .get("new_string")
                                    .or_else(|| tc.input.get("new_str"))
                                    .or_else(|| tc.input.get("Replacement"))
                                    .or_else(|| tc.input.get("content"))
                                    .or_else(|| tc.input.get("Content"))
                                    .and_then(|v| v.as_str());
                                let (del, add, synth) = match (old_s, new_s) {
                                    (Some(o), Some(n)) => {
                                        let del_c = o.lines().count();
                                        let add_c = n.lines().count();
                                        let mut patch =
                                            format!("--- a/{raw_path}\n+++ b/{raw_path}\n");
                                        for l in o.lines().take(120) {
                                            patch.push('-');
                                            patch.push_str(l);
                                            patch.push('\n');
                                        }
                                        for l in n.lines().take(120) {
                                            patch.push('+');
                                            patch.push_str(l);
                                            patch.push('\n');
                                        }
                                        (del_c, add_c, Some(patch))
                                    }
                                    (None, Some(n)) => (0, n.lines().count(), None),
                                    _ => (0, 0, None),
                                };
                                record_observed(raw_path, add, del, synth.as_deref());
                            }
                        } else if tc.name.to_ascii_lowercase().contains("apply_patch") {
                            if let Some(patch_str) = tc
                                .input
                                .as_str()
                                .or_else(|| tc.input.get("patch").and_then(|v| v.as_str()))
                                .or_else(|| tc.input.get("input").and_then(|v| v.as_str()))
                            {
                                for line in patch_str.lines() {
                                    for prefix in
                                        ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
                                    {
                                        if let Some(rest) = line.strip_prefix(prefix) {
                                            record_observed(rest.trim(), 0, 0, Some(patch_str));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if let Ok(Some(result)) = state.tasks.result_of(&task.id).await {
        for raw_path in &result.files {
            if crate::orchestration::is_ephemeral_scratch_path(cwd, raw_path) {
                continue;
            }
            let norm = crate::orchestration::normalize_changed_path(cwd, raw_path);
            if norm.is_empty() {
                continue;
            }
            match map.get_mut(&norm) {
                Some(existing) => existing.source = "observed+declared",
                None => {
                    map.insert(
                        norm.clone(),
                        TaskTouchedFile {
                            path: norm,
                            source: "declared",
                            additions: 0,
                            deletions: 0,
                            has_session_diff: false,
                            session_diff: None,
                        },
                    );
                }
            }
        }
    }

    let touched_files: Vec<TaskTouchedFile> = map.into_values().collect();
    let unreported_files: Vec<String> = touched_files
        .iter()
        .filter(|f| f.source == "observed")
        .map(|f| f.path.clone())
        .collect();

    TaskChangesExtract {
        touched_files,
        unreported_files,
        tool_evidence,
    }
}

/// Read the unified diff for one workspace-relative `requested_file` touched by
/// a task, preferring the Bot session's captured tool diff and falling back to
/// bounded `git diff HEAD -- <file>` inside `cwd`.
pub(crate) async fn read_task_file_diff(
    cwd: Option<&str>,
    entry: Option<&TaskTouchedFile>,
    requested_file: &str,
) -> (&'static str, String) {
    if let Some(diff) = entry
        .and_then(|e| e.session_diff.as_deref())
        .filter(|d| !d.trim().is_empty())
    {
        return ("session_timeline", diff.to_owned());
    }
    let Some(dir) = cwd.map(Path::new).filter(|p| p.is_dir()) else {
        return ("none", String::new());
    };
    let clean = requested_file.trim();
    let safe_rel = !clean.is_empty()
        && !clean.starts_with('-')
        && !clean.starts_with('/')
        && !Path::new(clean).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        });
    if !safe_rel {
        return ("refused_path", String::new());
    }
    let git_out = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new("git")
            .args(["diff", "HEAD", "--", clean])
            .current_dir(dir)
            .output(),
    )
    .await;
    if let Ok(Ok(output)) = git_out {
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !text.is_empty() {
            return ("workspace_git_diff", text);
        }
    }
    ("none", String::new())
}

/// The timeline a finished delegation's summary is read from.
///
/// The agent's own read is asked first (OpenCode persists its answer before
/// it goes idle). It can lag the stream, though: DeepSeek reports the turn's
/// end from its live stream while `session/page` has yet to commit the final
/// assistant message, and then holds no answer for this turn at all. The
/// gateway's mirror of the session has the streamed rows by then, so when the
/// agent's read lacks an assistant answer written since `since_ms` (the
/// task's start), the mirror is read instead.
pub(crate) async fn turn_timeline(
    manager: &AgentManager,
    asid: &str,
    task: &Task,
) -> Vec<TimelineItem> {
    let since = task.reopened_ms.unwrap_or(task.created_ms);
    summary_timeline(manager, asid, since)
        .await
        .into_iter()
        .filter(|item| task.reopened_ms.is_none() || item.updated_ms >= since)
        .collect()
}

pub(crate) async fn summary_timeline(
    manager: &AgentManager,
    asid: &str,
    since_ms: u64,
) -> Vec<TimelineItem> {
    let read = match manager.agent().get_timeline(asid, SUMMARY_ITEMS).await {
        Ok(items) => items,
        Err(error) => {
            tracing::warn!(asid, %error, "task summary: timeline read failed");
            Vec::new()
        }
    };
    let streamed = manager
        .mirror()
        .get_snapshot(&AgentSessionId(asid.to_owned()))
        .await
        .map(|snapshot| snapshot.timeline)
        .unwrap_or_default();
    // The newer answer wins; the agent's read wins a tie, or when it has no times.
    match (
        newest_answer(&read, since_ms),
        newest_answer(&streamed, since_ms),
    ) {
        (Some(agent), Some(mirror)) if agent != 0 && mirror > agent => streamed,
        (None, Some(_)) => streamed,
        _ => read,
    }
}

/// The time of the newest assistant text row in `items` written at or after
/// `since_ms`, if any. A row without a time (0) is taken to be current: a
/// delegation's session is created for it, so no earlier turn is in it.
fn newest_answer(items: &[TimelineItem], since_ms: u64) -> Option<u64> {
    items
        .iter()
        .filter(|item| {
            item.role == TimelineRole::Assistant
                && matches!(&item.part, AgentPart::Text { text } if !text.trim().is_empty())
                && (item.updated_ms == 0 || item.updated_ms >= since_ms)
        })
        .map(|item| item.updated_ms)
        .max()
}

fn is_tasks_complete_tool(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed == "tasks.complete"
        || trimmed == "tasks_complete"
        || trimmed.ends_with("__tasks_complete")
        || trimmed.ends_with("_tasks_complete")
        || trimmed.ends_with(".tasks.complete")
}

/// Final assistant report for `task`'s current round.
///
/// When `tasks.complete` was called during the round, any assistant text
/// emitted *before* that tool call is mid-turn progress narration (e.g.
/// "regenerating README now, then reporting") rather than the final report,
/// so only post-`tasks.complete` assistant prose is eligible.
pub(crate) async fn task_timeline_answer(
    state: &AppState,
    task: &Task,
    completion_at_ms: Option<u64>,
) -> Option<String> {
    let TaskBinding::AgentSession { agent_id, asid } = &task.binding else {
        return None;
    };
    let manager = match state.agent_runtime.manager_for_session(asid).await {
        Some(mgr) => mgr,
        None => state.agent_runtime.manager_for_agent(agent_id).await?,
    };
    let since_ms = task.reopened_ms.unwrap_or(task.created_ms);
    let items: Vec<_> = summary_timeline(&manager, asid, since_ms)
        .await
        .into_iter()
        .filter(|item| {
            if task.reopened_ms.is_some() {
                item.updated_ms >= since_ms
            } else {
                item.updated_ms == 0 || item.updated_ms >= since_ms
            }
        })
        .collect();
    let slice = match items.iter().rposition(
        |item| matches!(&item.part, AgentPart::Tool(call) if is_tasks_complete_tool(&call.name)),
    ) {
        Some(idx) => &items[idx + 1..],
        None => &items[..],
    };
    let filtered: Vec<TimelineItem> = slice
        .iter()
        .filter(|item| match completion_at_ms {
            Some(at_ms) if item.updated_ms > 0 => item.updated_ms + 500 >= at_ms,
            _ => true,
        })
        .cloned()
        .collect();
    // Never the child's marker: a parent quoting it would complete itself.
    last_assistant_text(&filtered).map(|text| super::transcript::without_any_marker(&text))
}

/// Read in-memory token spend, cost, and resolved model for a bound agent
/// session without waking dormant processes or issuing network requests.
pub(crate) async fn session_usage_json(state: &AppState, binding: &TaskBinding) -> Option<Value> {
    let TaskBinding::AgentSession { agent_id, asid } = binding else {
        return None;
    };
    let manager = state.agent_runtime.manager_for_agent(agent_id).await?;
    let info = manager
        .mirror()
        .session_info(&AgentSessionId(asid.clone()))
        .await?;
    let session_model = info.model.as_ref().map(|m| {
        if m.provider_id.is_empty() {
            m.model_id.clone()
        } else {
            format!("{}/{}", m.provider_id, m.model_id)
        }
    });
    if info.tokens.is_none() && info.cost.is_none() && session_model.is_none() {
        return None;
    }
    let mut out = serde_json::Map::new();
    if let Some(ref tokens) = info.tokens {
        out.insert("input_tokens".into(), json!(tokens.input));
        out.insert("output_tokens".into(), json!(tokens.output));
        if let Some(r) = tokens.reasoning {
            out.insert("reasoning_tokens".into(), json!(r));
        }
        if let Some(c) = tokens.cache_read {
            out.insert("cache_read_tokens".into(), json!(c));
        }
    }
    if let Some(cost) = info.cost {
        out.insert("cost_usd".into(), json!(cost));
    }
    if let Some(model) = session_model {
        out.insert("session_model".into(), json!(model));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn safe_task_report_stem(id: &TaskId) -> Option<&str> {
    let s = id.0.as_str();
    (!s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some(s)
}

pub(crate) fn task_reports_root() -> anyhow::Result<std::path::PathBuf> {
    let dir = if cfg!(test) {
        std::env::temp_dir().join(format!("muqun-test-task-reports-{}", std::process::id()))
    } else {
        crate::state_dir()?.join("task-reports")
    };
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

pub(crate) fn staging_report_path(id: &TaskId) -> Option<std::path::PathBuf> {
    let stem = safe_task_report_stem(id)?;
    let dir = task_reports_root().ok()?.join("staging");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!("{stem}.md")))
}

pub(crate) fn materialize_report_cache(id: &TaskId, content: &str) -> Option<std::path::PathBuf> {
    let stem = safe_task_report_stem(id)?;
    let dir = task_reports_root().ok()?.join("cache");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{stem}.md"));
    std::fs::write(&path, content).ok()?;
    Some(path)
}

fn command_error(error: anyhow::Error) -> TaskError {
    if error.to_string() == run_command::NO_TERMINAL {
        TaskError::NoTerminal
    } else {
        TaskError::Backend(format!("{error:#}"))
    }
}

/// The states a task passes on its way from `from` to `to`, `to` excluded:
/// the shortest legal path, or none when `to` is directly reachable (or not
/// reachable at all -- the store then refuses the move).
fn steps_between(from: TaskState, to: TaskState) -> Vec<TaskState> {
    use TaskState::*;
    const ALL: [TaskState; 8] = [
        Queued,
        Dispatching,
        Working,
        Waiting,
        IdleUnconfirmed,
        Done,
        Failed,
        Cancelled,
    ];
    let mut paths: VecDeque<Vec<TaskState>> = VecDeque::from([vec![from]]);
    while let Some(path) = paths.pop_front() {
        let last = *path.last().expect("a path is never empty");
        if last.can_move_to(to) {
            return path[1..].to_vec();
        }
        for next in ALL {
            if last.can_move_to(next) && !path.contains(&next) && !next.is_terminal() {
                let mut longer = path.clone();
                longer.push(next);
                paths.push_back(longer);
            }
        }
    }
    Vec::new()
}

fn is_illegal_transition(error: &TaskError) -> bool {
    matches!(
        error,
        TaskError::Store(e)
            if matches!(e.downcast_ref(), Some(TaskStoreError::IllegalTransition { .. }))
    )
}

/// A session read as the events that would have led to it. Idle since
/// before `since_ms` (the prompt) says nothing; idle after it means the
/// agent was busy in between, which is how a task that finished before
/// anyone waited is still seen to finish.
fn status_events(session: AgentSessionInfo, since_ms: u64) -> Vec<AgentDomainEvent> {
    let status = |status| AgentDomainEvent::StatusChanged {
        asid: session.asid.clone(),
        status,
        error: session.error.clone(),
        seq: 0,
    };
    if finished_since(&session, since_ms) {
        return vec![
            status(AgentSessionStatus::Busy),
            status(AgentSessionStatus::Idle),
        ];
    }
    vec![status(session.status)]
}

/// Whether `session` went idle after `since_ms`: it was busy in between, so
/// a prompt sent at `since_ms` has been answered.
pub(crate) fn finished_since(session: &AgentSessionInfo, since_ms: u64) -> bool {
    session.status == AgentSessionStatus::Idle
        && session.time_idle.is_some_and(|idle| idle > since_ms)
}

/// The session as it stands, read as events: its status (see
/// [`status_events`]), then a pending permission or form request -- one
/// raised while nobody waited would otherwise go unseen. A task waiting on
/// the user whose session runs with nothing pending was answered meanwhile.
async fn snapshot(
    manager: &AgentManager,
    asid: &str,
    since_ms: u64,
    task_state: TaskState,
) -> Result<Vec<AgentDomainEvent>, TaskError> {
    let session = manager.sessions().get_session(asid).await?;
    let running = is_running(session.status);
    let id = session.asid.clone();
    let mut events = status_events(session, since_ms);
    let agent = manager.agent();
    let unsupported = |what: &str, error: AgentError| {
        tracing::debug!("task wait: no pending {what} for {asid}: {error}");
    };
    let permission = agent
        .get_pending_permissions(asid)
        .await
        .unwrap_or_else(|e| {
            unsupported("permissions", e);
            Vec::new()
        })
        .into_iter()
        .next();
    let form = agent
        .get_pending_forms(asid)
        .await
        .unwrap_or_else(|e| {
            unsupported("forms", e);
            Vec::new()
        })
        .into_iter()
        .next();
    if let Some(request) = permission {
        events.push(AgentDomainEvent::PermissionPending {
            asid: id,
            request,
            seq: 0,
        });
    } else if let Some(request) = form {
        events.push(AgentDomainEvent::FormPending {
            asid: id,
            request,
            seq: 0,
        });
    } else if task_state == TaskState::Waiting && running {
        events.push(AgentDomainEvent::PermissionResolved {
            asid: id,
            request_id: String::new(),
            seq: 0,
        });
    }
    Ok(events)
}

/// The manager `agent_id` names, or the first attached agent in preference
/// order.
async fn agent_for(
    state: &AppState,
    agent_id: Option<&str>,
) -> Result<Arc<AgentManager>, TaskError> {
    let runtime = &state.agent_runtime;
    match agent_id {
        Some(id) => runtime
            .manager_for_agent(id)
            .await
            .ok_or_else(|| TaskError::AgentUnavailable(id.to_owned())),
        None => {
            for id in AGENT_PREFERENCE {
                if let Some(manager) = runtime.manager_for_agent(id).await {
                    return Ok(manager);
                }
            }
            runtime
                .manager()
                .await
                .ok_or_else(|| TaskError::AgentUnavailable("any".into()))
        }
    }
}

/// The agent another computer's goal runs on when it names none: the first
/// attached one, by the usual preference, that can give a session MCP
/// servers of its own.
async fn scoped_agent(state: &AppState) -> Result<Arc<AgentManager>, TaskError> {
    let runtime = &state.agent_runtime;
    for id in AGENT_PREFERENCE {
        if let Some(manager) = runtime.manager_for_agent(id).await {
            if manager.agent().scoped_session_credentials() {
                return Ok(manager);
            }
        }
    }
    let managers = runtime.all_managers().await;
    if managers.is_empty() {
        return Err(TaskError::AgentUnavailable("any".into()));
    }
    managers
        .into_iter()
        .find(|manager| manager.agent().scoped_session_credentials())
        .ok_or(TaskError::DelegationScopeUnsupported)
}

async fn session_manager(
    state: &AppState,
    agent_id: &str,
    asid: &str,
) -> Result<Arc<AgentManager>, TaskError> {
    state
        .agent_runtime
        .manager_for_session(asid)
        .await
        .ok_or_else(|| TaskError::AgentUnavailable(agent_id.to_owned()))
}

/// Lightweight activity & stall diagnostic for an agent-session task so Leads
/// can distinguish an actively working Bot from one that has stalled with zero
/// tool calls or messages for 10+ minutes.
pub(crate) async fn session_activity_json(
    state: &AppState,
    binding: &TaskBinding,
    task_state: TaskState,
    fallback_ms: u64,
) -> Option<Value> {
    use crate::agents::ports::mirror::SessionMirrorPort as _;
    const STALLED_WORKING_MS: u64 = 10 * 60 * 1000;
    let TaskBinding::AgentSession { agent_id, asid } = binding else {
        return None;
    };
    let manager = state.agent_runtime.manager_for_agent(agent_id).await?;
    let snapshot = manager
        .mirror()
        .get_snapshot(&AgentSessionId(asid.clone()))
        .await;
    let (last_tool_call_ms, last_item_ms) = match snapshot {
        Some(ref snap) => {
            let tool_ms = snap
                .timeline
                .iter()
                .filter(|it| matches!(it.part, AgentPart::Tool(_)))
                .map(|it| it.updated_ms)
                .max()
                .filter(|&ms| ms > 0);
            let any_ms = snap
                .timeline
                .iter()
                .map(|it| it.updated_ms)
                .max()
                .filter(|&ms| ms > 0);
            (tool_ms, any_ms)
        }
        None => (None, None),
    };
    if !OPEN_STATES.contains(&task_state) && last_tool_call_ms.is_none() {
        return None;
    }
    let anchor_ms = last_item_ms.unwrap_or(fallback_ms).max(fallback_ms);
    let now = now_ms();
    let inactive_ms = now.saturating_sub(anchor_ms);
    let mut out = json!({
        "last_tool_call_ms": last_tool_call_ms,
        "last_activity_ms": anchor_ms,
        "inactive_ms": inactive_ms,
    });
    if task_state == TaskState::Working && inactive_ms >= STALLED_WORKING_MS {
        out["stalled"] = json!(true);
        out["stalled_hint"] = json!(
            "No tool call or message activity for over 10 minutes while marked working; \
             the session may be hung — consider tasks.cancel and delegating a fresh task."
        );
    }
    Some(out)
}

/// The text of the last assistant message: its text parts, in order.
pub(crate) fn last_assistant_text(items: &[TimelineItem]) -> Option<String> {
    let last = items.iter().rev().find(|item| {
        item.role == TimelineRole::Assistant
            && matches!(&item.part, AgentPart::Text { text } if !text.trim().is_empty())
    })?;
    let text: Vec<&str> = items
        .iter()
        .filter(|item| item.message_id == last.message_id)
        .filter_map(|item| match &item.part {
            AgentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    Some(text.join("\n"))
}

/// One timeline item, reduced to what a calling model needs.
pub(crate) fn compact_item(item: &TimelineItem) -> Value {
    let role = serde_json::to_value(item.role).unwrap_or_default();
    let (kind, text) = match &item.part {
        AgentPart::Text { text } => ("text", text.clone()),
        AgentPart::Reasoning { .. } => ("reasoning", String::new()),
        AgentPart::Tool(call) => (
            "tool",
            format!(
                "{} [{}]",
                call.title.as_deref().unwrap_or(&call.name),
                serde_json::to_value(call.status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            ),
        ),
        AgentPart::Diff { file, .. } => ("diff", file.clone()),
        AgentPart::Status { text } => ("status", text.clone()),
        _ => ("other", String::new()),
    };
    // Never a marker: a parent agent reading it would quote it.
    let text = super::transcript::without_any_marker(&text);
    json!({ "role": role, "type": kind, "text": clip(&text, 2000) })
}

/// Provider preference tier for unqualified model lookups.
///
/// Subscription / first-party flat-rate providers (`opencode-go`, `opencode`)
/// rank ahead of direct vendor providers, which in turn rank ahead of paid
/// multi-vendor aggregators (`openrouter`, etc.) so bare or vendor-prefixed
/// model ids do not accidentally route to a paid aggregator when a subscription
/// provider offers the same model.
fn provider_preference_rank(provider_id: &str) -> u8 {
    let p = provider_id.trim().to_ascii_lowercase();
    match p.as_str() {
        "opencode-go" | "opencode" => 0,
        "openrouter"
        | "vercel"
        | "ai-gateway"
        | "cloudflare-ai-gateway"
        | "portkey"
        | "helicone"
        | "together"
        | "togetherai"
        | "fireworks"
        | "fireworks-ai"
        | "deepinfra"
        | "novita" => 2,
        _ => 1,
    }
}

/// Find `id` in an agent's model catalog: either `<provider_id>/<model_id>`
/// or a bare `<model_id>`. The qualified spelling wins, so a model id that
/// two providers share can still be pinned to one of them; an unqualified id
/// (or a vendor-prefixed id such as `deepseek/deepseek-v4.1-flash` where the
/// prefix is not a provider in the catalog) prefers subscription/first-party
/// providers ahead of paid aggregators like `openrouter`.
///
/// `variant` is kept as is when the model lists no variants (the catalog says
/// nothing against it) and must be one of them otherwise. The outer `None` is
/// an unknown model, the inner `Err` an unknown variant.
pub(super) fn resolve_model(
    models: &[ModelInfo],
    id: &str,
    variant: Option<&str>,
) -> Option<Result<ModelRef, (String, String)>> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let qualified = id.split_once('/').and_then(|(provider, model_id)| {
        models
            .iter()
            .find(|model| model.provider_id == provider && model.id == model_id)
            .or_else(|| {
                models.iter().find(|model| {
                    model.provider_id.eq_ignore_ascii_case(provider)
                        && model.id.eq_ignore_ascii_case(model_id)
                })
            })
    });
    // A provider-qualified selection must not become another provider when
    // the selected provider disappears. Vendor-prefixed native model IDs
    // (which themselves contain a slash) remain valid unqualified IDs.
    if id.contains('/')
        && qualified.is_none()
        && !models.iter().any(|model| model.id.eq_ignore_ascii_case(id))
    {
        return None;
    }
    let found = qualified.or_else(|| {
        let bare = id.rsplit_once('/').map(|(_, b)| b);
        models
            .iter()
            .enumerate()
            .filter_map(|(idx, model)| {
                let exact = model.id == id || model.id.eq_ignore_ascii_case(id);
                let bare_match = !exact
                    && bare.is_some_and(|b| {
                        let model_bare = model
                            .id
                            .rsplit_once('/')
                            .map_or(model.id.as_str(), |(_, mb)| mb);
                        model.id.eq_ignore_ascii_case(b) || model_bare.eq_ignore_ascii_case(b)
                    });
                if !exact && !bare_match {
                    return None;
                }
                let rank = provider_preference_rank(&model.provider_id);
                // Prefer better provider tier first (subscription < direct < paid aggregator),
                // then exact id match over bare-suffix match, then catalog order.
                Some(((rank, !exact, idx), model))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, model)| model)
    });
    found.map(|found| {
        if let (Some(wanted), Some(listed)) = (variant, found.variants.as_deref()) {
            if !listed.is_empty() && !listed.iter().any(|v| v.id == wanted) {
                let offered: Vec<&str> = listed.iter().map(|v| v.id.as_str()).collect();
                return Err((wanted.to_owned(), offered.join(", ")));
            }
        }
        Ok(ModelRef {
            provider_id: found.provider_id.clone(),
            model_id: found.id.clone(),
            variant: variant.map(str::to_owned),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::{AgentPart, AgentSessionId, TimelineRole};
    use crate::tasks::domain::PrincipalKind;
    use crate::test_support::{test_device, test_state, FakeAgent};

    const ASID: &str = "opencode_new";

    fn assistant(id: &str) -> TaskPrincipal {
        TaskPrincipal {
            kind: PrincipalKind::Assistant,
            id: id.into(),
        }
    }

    fn device() -> TaskPrincipal {
        TaskPrincipal {
            kind: PrincipalKind::Device,
            id: "phone".into(),
        }
    }

    fn request(machine: Option<&str>) -> DelegateRequest {
        DelegateRequest {
            computer_ids: Vec::new(),
            delivery: None,
            spec: None,
            goal: "fix the build".into(),
            cwd: Some("/work".into()),
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: machine.map(str::to_owned),
            label: None,
            mentions: Vec::new(),
            client_ref: None,
            session_id: None,
            attachments: Vec::new(),
        }
    }

    fn reply(message: &str, text: &str) -> TimelineItem {
        TimelineItem {
            id: uuid::Uuid::new_v4().to_string(),
            message_id: message.into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text { text: text.into() },
            seq: 1,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    fn status(status: AgentSessionStatus) -> AgentDomainEvent {
        AgentDomainEvent::StatusChanged {
            asid: AgentSessionId(ASID.into()),
            status,
            error: None,
            seq: 0,
        }
    }

    fn permission_request(asid: &str) -> crate::agents::domain::PermissionRequest {
        serde_json::from_value(json!({
            "id": "perm1", "asid": asid, "action": "bash", "resources": [],
            "prompt": "run it?", "options": []
        }))
        .unwrap()
    }

    fn permission(asid: &str) -> AgentDomainEvent {
        AgentDomainEvent::PermissionPending {
            asid: AgentSessionId(asid.into()),
            request: permission_request(asid),
            seq: 0,
        }
    }

    fn resolved() -> AgentDomainEvent {
        AgentDomainEvent::PermissionResolved {
            asid: AgentSessionId(ASID.into()),
            request_id: "perm1".into(),
            seq: 0,
        }
    }

    /// A model provider's refusal reads as a sentence; any other error keeps
    /// its own words.
    #[test]
    fn a_provider_failure_is_worded_for_a_person() {
        let error = |name: &str, message: &str, status: Option<u16>| AgentErrorInfo {
            retry_after_ms: None,
            name: name.into(),
            message: message.into(),
            status,
        };
        for (error, worded) in [
            (
                error("provider.auth", "Request failed: 403", None),
                Some("OpenCode could not reach its model provider (HTTP 403)"),
            ),
            (
                error("ProviderAuthError", "bad key", Some(401)),
                Some("OpenCode could not reach its model provider (HTTP 401)"),
            ),
            (
                error("provider.rate_limit", "Request failed: 429", None),
                Some("OpenCode's model provider refused the request (429)"),
            ),
            (
                error("APIError", "https://api.example:443 answered 503", None),
                Some("OpenCode's model provider refused the request (503)"),
            ),
            (error("UnknownError", "boom", None), None),
        ] {
            assert_eq!(
                provider_failure("OpenCode", &error).as_deref(),
                worded,
                "{error:?}"
            );
        }
    }

    /// A state with an OpenCode fake whose new session exists (idle, unless
    /// the fake already lists its sessions), and a task delegated to it by
    /// `assistant("a")`.
    async fn delegated(agent: FakeAgent) -> (AppState, TaskId) {
        let state = test_state("admin", vec![test_device("d1", "token")]);
        let agent = if agent.sessions.is_empty() {
            agent.with_sessions(&[(ASID, 1)])
        } else {
            agent
        };
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let view = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await
            .unwrap();
        (state, TaskId(view.task_id))
    }

    /// `wait` by the owner, with `events` published once it has subscribed.
    async fn wait_through(
        state: &AppState,
        id: &TaskId,
        events: Vec<AgentDomainEvent>,
    ) -> TaskView {
        let waiting = {
            let (state, id) = (state.clone(), id.clone());
            tokio::spawn(async move {
                state
                    .tasks
                    .wait(&state, &assistant("a"), &id, Duration::from_secs(2))
                    .await
                    .map(|waited| waited.task)
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        for event in events {
            state.agent_runtime.publish_for_test(event);
        }
        waiting.await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_new_user_turn_reopens_only_a_live_finished_session() {
        // `ran`: the session ran a turn after the task ended (idle since).
        // Without one, a fresh user row is a replayed history: ACP stamps a
        // loaded session's old rows with the load's time.
        for (ended, live, fresh, ran, expected) in [
            (TaskState::Done, true, true, true, true),
            (TaskState::Failed, true, true, true, true),
            (TaskState::Cancelled, true, true, true, false),
            (TaskState::Done, false, true, true, false),
            (TaskState::Done, true, false, true, false),
            (TaskState::Done, true, true, false, false),
        ] {
            let (state, id) = if live {
                let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
                if ran {
                    agent.sessions[0].time_idle = Some(now_ms() + 60_000);
                }
                delegated(agent).await
            } else {
                tracked(FakeAgent::new("opencode")).await
            };
            let task = state
                .tasks
                .move_to(
                    &id,
                    TaskChange {
                        to: ended,
                        summary: Some("first result".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let mut user = reply("follow-up", "Please continue");
            user.role = TimelineRole::User;
            user.updated_ms = task.updated_ms + u64::from(fresh);
            assert_eq!(
                state.tasks.reopen_session(&state, &task, &[user]).await,
                expected
            );
            let now = state.tasks.task(&id).await.unwrap().unwrap();
            assert_eq!(now.state, if expected { TaskState::Working } else { ended });
            assert_eq!(now.summary.as_deref(), Some("first result"));
            assert_eq!(now.reopen_count, u64::from(expected));
            if expected {
                assert_eq!(now.reopened_ms, Some(task.updated_ms + 1));
                // A duplicate observer cannot reopen the same finish twice.
                assert!(state
                    .tasks
                    .reopen(&task, task.updated_ms + 1)
                    .await
                    .is_err());
                let done = state
                    .tasks
                    .move_to(
                        &id,
                        TaskChange {
                            to: TaskState::Done,
                            summary: Some("second result".into()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(done.id, task.id);
                assert_eq!(done.summary.as_deref(), Some("second result"));
                assert_eq!(done.reopen_count, 1);
            }
        }
    }

    #[tokio::test]
    async fn delegate_creates_a_session_and_a_working_task() {
        let agent = FakeAgent::new("opencode");
        let (calls, prompts) = (agent.calls.clone(), agent.prompts.clone());
        let (state, id) = delegated(agent).await;
        assert_eq!(*calls.lock().unwrap(), ["create_session", "send_prompt"]);
        // Asked for an explicit end; the goal is stored as given.
        let sent = ["fix the build"];
        assert_eq!(
            prompts
                .lock()
                .unwrap()
                .iter()
                .map(|text| crate::agents::ports::prompt_display_body(text))
                .collect::<Vec<_>>(),
            sent
        );
        let view = state
            .tasks
            .list_for(None, None, 10)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(view.task_id, id.0);
        assert_eq!(view.goal, "fix the build");
        assert_eq!(view.state, TaskState::Working);
        assert_eq!(view.kind, TaskKind::Delegation);
        assert_eq!(
            view.binding,
            TaskBinding::AgentSession {
                agent_id: "opencode".into(),
                asid: ASID.into(),
            }
        );
        let routed = state.agent_runtime.manager_for_session(ASID).await;
        assert_eq!(routed.map(|m| m.agent().kind()), Some("opencode"));
    }

    fn model(provider_id: &str, id: &str) -> ModelInfo {
        serde_json::from_value(json!({ "id": id, "name": id, "provider_id": provider_id })).unwrap()
    }

    #[test]
    fn a_missing_selected_provider_never_falls_back_to_paid_api() {
        let models = [model("opencode", "deepseek-v4.1-flash")];
        assert!(resolve_model(&models, "opencode-go/deepseek-v4.1-flash", Some("max")).is_none());
    }

    #[test]
    fn a_model_is_named_by_its_id_or_by_provider_and_id() {
        let models = [
            model("openrouter", "claude-haiku-5-5"),
            model("anthropic", "claude-haiku-5-5"),
            model("openrouter", "anthropic/claude-opus"),
        ];
        // Bare id prefers direct provider over paid aggregator `openrouter`.
        let bare = resolve_model(&models, "claude-haiku-5-5", None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (bare.provider_id.as_str(), bare.model_id.as_str()),
            ("anthropic", "claude-haiku-5-5")
        );
        // Explicitly qualifying `openrouter/` still pins `openrouter`.
        let pinned_openrouter = resolve_model(&models, "openrouter/claude-haiku-5-5", None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                pinned_openrouter.provider_id.as_str(),
                pinned_openrouter.model_id.as_str()
            ),
            ("openrouter", "claude-haiku-5-5")
        );
        let pinned = resolve_model(&models, "anthropic/claude-haiku-5-5", None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (pinned.provider_id.as_str(), pinned.model_id.as_str()),
            ("anthropic", "claude-haiku-5-5")
        );
        // An id that itself carries a slash still matches as a bare id.
        let slashed = resolve_model(&models, "anthropic/claude-opus", None)
            .unwrap()
            .unwrap();
        assert_eq!(slashed.provider_id, "openrouter");
        assert_eq!(resolve_model(&models, "gpt-9", None), None);
        assert_eq!(resolve_model(&models, "anthropic/gpt-9", None), None);
    }

    #[tokio::test]
    async fn an_agent_that_lists_no_models_judges_the_requested_one_itself() {
        let state = test_state("admin", Vec::new());
        let agent = FakeAgent::new("claude").with_sessions(&[("claude_old", 1)]);
        let created_with = agent.created_with.clone();
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let mut asked = request(None);
        asked.agent_id = Some("claude".into());
        asked.delivery = Some(Delivery::Session);
        asked.model = Some("haiku".into());
        asked.variant = Some("medium".into());
        state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), asked)
            .await
            .unwrap();
        let created = created_with.lock().unwrap().clone();
        assert_eq!(
            created,
            [Some(ModelRef {
                provider_id: "claude".into(),
                model_id: "haiku".into(),
                variant: Some("medium".into()),
            })]
        );
    }

    #[tokio::test]
    async fn delegate_with_an_unknown_model_creates_nothing() {
        let state = test_state("admin", Vec::new());
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.catalog.models = vec![model("anthropic", "claude-haiku-5-5")];
        let calls = agent.calls.clone();
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let mut unknown = request(None);
        unknown.model = Some("gpt-9".into());
        let error = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), unknown)
            .await
            .unwrap_err();
        assert!(matches!(error, TaskError::UnknownModel(ref id) if id == "gpt-9"));
        assert!(calls.lock().unwrap().is_empty());
        assert!(state
            .tasks
            .list_for(None, None, 10)
            .await
            .unwrap()
            .is_empty());

        let mut known = request(None);
        known.model = Some("anthropic/claude-haiku-5-5".into());
        state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), known)
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), ["create_session", "send_prompt"]);
    }

    #[tokio::test]
    async fn every_recorded_change_is_published() {
        let state = test_state("admin", Vec::new());
        let agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let mut events = state.task_events.subscribe();
        let view = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await
            .unwrap();
        let mut states = Vec::new();
        while let Ok(event) = events.try_recv() {
            assert_eq!(event.event_name(), "task.updated");
            assert!(event.seq() > 0);
            let TaskDomainEvent::Updated { task, .. } = event else {
                panic!("only updates");
            };
            assert_eq!(task.task_id, view.task_id);
            states.push(task.state);
        }
        assert_eq!(
            states,
            [
                TaskState::Queued,
                TaskState::Dispatching,
                TaskState::Working
            ]
        );
    }

    #[tokio::test]
    async fn wait_needs_busy_before_idle() {
        let agent = FakeAgent::new("opencode")
            .with_timeline(vec![reply("m1", "looking"), reply("m2", "all green")]);
        let (state, id) = delegated(agent).await;
        // Idle from the start and never busy: the prompt is still being
        // picked up, not done.
        let waited = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(1))
            .await
            .map(|waited| waited.task)
            .unwrap();
        assert_eq!(waited.state, TaskState::Working);
        let idle_only = wait_through(&state, &id, vec![status(AgentSessionStatus::Idle)]).await;
        assert_eq!(idle_only.state, TaskState::Working);

        let busy_then_idle = vec![
            status(AgentSessionStatus::Busy),
            status(AgentSessionStatus::Idle),
        ];
        let done = wait_through(&state, &id, busy_then_idle).await;
        assert_eq!(done.state, TaskState::IdleUnconfirmed);
        assert_eq!(done.summary.as_deref(), Some("all green"));
    }

    #[tokio::test]
    async fn a_session_idle_since_the_prompt_finished_before_the_wait() {
        let mut idle_after = crate::test_support::fake_session(ASID, 1);
        idle_after.time_idle = Some(now_ms() + 60_000);
        let mut agent = FakeAgent::new("opencode").with_timeline(vec![reply("m1", "ok")]);
        agent.sessions = vec![idle_after];
        let state = test_state("admin", Vec::new());
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let view = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await
            .unwrap();
        let id = TaskId(view.task_id);
        let done = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(1))
            .await
            .map(|waited| waited.task)
            .unwrap();
        assert_eq!(done.state, TaskState::IdleUnconfirmed);
        assert_eq!(done.summary.as_deref(), Some("ok"));
    }

    /// A waiter sees a request raised while it waits (its own session's,
    /// not another's), and one raised before it began.
    #[tokio::test]
    async fn a_pending_request_makes_a_waiter_answer_waiting() {
        let (state, id) = delegated(FakeAgent::new("opencode")).await;
        let pending = vec![permission("someone_else"), permission(ASID)];
        let waited = wait_through(&state, &id, pending).await;
        assert_eq!(waited.state, TaskState::Waiting);

        let agent = FakeAgent::new("opencode");
        agent
            .permissions
            .lock()
            .unwrap()
            .push(permission_request(ASID));
        let (state, id) = delegated(agent).await;
        let waited = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(5))
            .await
            .map(|waited| waited.task)
            .unwrap();
        assert_eq!(waited.state, TaskState::Waiting);
    }

    /// Already waiting with the request still pending: answer at once.
    #[tokio::test]
    async fn a_waiting_task_with_its_request_still_pending_answers_at_once() {
        let agent = FakeAgent::new("opencode");
        agent
            .permissions
            .lock()
            .unwrap()
            .push(permission_request(ASID));
        let (state, id) = delegated(agent).await;
        let first = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(45))
            .await
            .map(|waited| waited.task)
            .unwrap();
        assert_eq!(first.state, TaskState::Waiting);
        let started = std::time::Instant::now();
        let again = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(45))
            .await
            .map(|waited| waited.task)
            .unwrap();
        assert_eq!(again.state, TaskState::Waiting);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
    }

    /// Answered while nobody waited: running with nothing pending is working.
    #[tokio::test]
    async fn a_waiting_task_whose_session_runs_again_is_working() {
        let mut busy = crate::test_support::fake_session(ASID, 1);
        busy.status = AgentSessionStatus::Busy;
        let mut agent = FakeAgent::new("opencode");
        agent.sessions = vec![busy];
        let state = test_state("admin", Vec::new());
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let view = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await
            .unwrap();
        let id = TaskId(view.task_id);
        let waited = wait_through(&state, &id, vec![permission(ASID)]).await;
        assert_eq!(waited.state, TaskState::Waiting);
        let again = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(1))
            .await
            .map(|waited| waited.task)
            .unwrap();
        assert_eq!(again.state, TaskState::Working);
    }

    #[tokio::test]
    async fn wait_observes_completion_without_an_agent_status_event() {
        let (state, id) = delegated(FakeAgent::new("opencode")).await;
        let waiting = {
            let (state, id) = (state.clone(), id.clone());
            tokio::spawn(async move {
                state
                    .tasks
                    .wait(&state, &assistant("a"), &id, Duration::from_secs(5))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        state
            .tasks
            .complete(&id, "Verified and finished", Outcome::Done)
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("task completion must wake its waiter without an agent event")
            .unwrap()
            .unwrap();
        assert_eq!(result.task.state, TaskState::Done);
        assert_eq!(
            result.task.summary.as_deref(),
            Some("Verified and finished")
        );
    }

    #[tokio::test]
    async fn an_old_wait_response_does_not_acknowledge_a_reopened_completion() {
        let (state, id) = delegated(FakeAgent::new("opencode")).await;
        state
            .tasks
            .notify(
                &id,
                &NoticeTarget::Session {
                    agent_id: "opencode".into(),
                    asid: "parent".into(),
                },
            )
            .await;
        state
            .tasks
            .complete(&id, "first result", Outcome::Done)
            .await
            .unwrap();
        let before = state.tasks.get_for_test(&id).await;
        let old_view = state.tasks.present(&before).await;
        state
            .tasks
            .reopen_with_note(&before, None, Some(now_ms()))
            .await
            .unwrap();
        state
            .tasks
            .complete(&id, "second result", Outcome::Done)
            .await
            .unwrap();
        state.tasks.told_view(&old_view).await;
        let pending = state.tasks.pending_notices(0, 10).await.unwrap();
        assert_eq!(pending.len(), 1);
        let current = state.tasks.own_view(&id).await.unwrap();
        assert_eq!(current.summary.as_deref(), Some("second result"));
        state.tasks.told_view(&current).await;
        assert!(state.tasks.pending_notices(0, 10).await.unwrap().is_empty());
    }

    /// Two waiters on one task: the one that loses the race to record the
    /// change answers with what the other recorded.
    #[tokio::test]
    async fn concurrent_waiters_both_see_the_change() {
        let (state, id) = delegated(FakeAgent::new("opencode")).await;
        let spawn = || {
            let (state, id) = (state.clone(), id.clone());
            tokio::spawn(async move {
                state
                    .tasks
                    .wait(&state, &assistant("a"), &id, Duration::from_secs(2))
                    .await
                    .map(|waited| waited.task)
            })
        };
        let (first, second) = (spawn(), spawn());
        tokio::time::sleep(Duration::from_millis(200)).await;
        state.agent_runtime.publish_for_test(permission(ASID));
        for waiter in [first, second] {
            let view = waiter.await.unwrap().unwrap();
            assert_eq!(view.state, TaskState::Waiting);
        }
    }

    #[tokio::test]
    async fn another_principal_cannot_read_or_cancel() {
        let (state, id) = delegated(FakeAgent::new("opencode")).await;
        let other = assistant("b");
        let read = state
            .tasks
            .read(&state, &other, &id, ReadWhat::Summary, None)
            .await;
        assert!(matches!(read, Err(TaskError::NotYours)), "{read:?}");
        let cancel = state.tasks.cancel(&state, &other, &id).await;
        assert!(matches!(cancel, Err(TaskError::NotYours)), "{cancel:?}");
        let wait = state
            .tasks
            .wait(&state, &other, &id, Duration::from_secs(1))
            .await
            .map(|waited| waited.task);
        assert!(matches!(wait, Err(TaskError::NotYours)), "{wait:?}");
        assert!(state
            .tasks
            .list_for(Some(&other), None, 10)
            .await
            .unwrap()
            .is_empty());

        let summary = state
            .tasks
            .read(&state, &device(), &id, ReadWhat::Summary, None)
            .await
            .unwrap();
        assert_eq!(summary["task_id"], id.0);
        assert_eq!(summary["state"], "working");
        let all = state
            .tasks
            .list_for(Some(&device()), None, 10)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        let missing = TaskId("t_missing".into());
        let missing = state
            .tasks
            .read(&state, &device(), &missing, ReadWhat::Summary, None)
            .await;
        assert!(matches!(missing, Err(TaskError::NotFound)), "{missing:?}");
    }

    #[tokio::test]
    async fn unknown_machine_is_refused() {
        let state = test_state("admin", Vec::new());
        let agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let refused = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(Some("mac")))
            .await;
        assert!(
            matches!(&refused, Err(TaskError::UnknownMachine { wanted, .. }) if wanted == "mac"),
            "{refused:?}"
        );
        for machine in ["self", "server-1"] {
            let view = state
                .tasks
                .delegate(
                    &state,
                    Requested::mcp(assistant("a")),
                    request(Some(machine)),
                )
                .await
                .unwrap();
            assert_eq!(view.state, TaskState::Working);
        }
    }

    #[tokio::test]
    async fn forwarding_refuses_unknown_peer_and_broken_ancestry() {
        use crate::tasks::domain::ForwardingContext;
        let (state, id) = delegated(FakeAgent::new("opencode")).await;
        let mut by = Requested::mcp(assistant("a"));
        by.forwarding = ForwardingContext::Unknown;
        assert!(matches!(
            state.tasks.allow_forwarding(&by, "mini").await,
            Err(TaskError::LineageUnresolved)
        ));
        by.forwarding = ForwardingContext::Resolved;
        assert!(state.tasks.allow_forwarding(&by, "mini").await.is_ok());
        by.parent = Some(TaskId("missing".into()));
        assert!(matches!(
            state.tasks.allow_forwarding(&by, "mini").await,
            Err(TaskError::LineageUnresolved)
        ));
        // A child created locally while its caller was unknown cannot wash
        // that missing lineage into a known local root on its next call.
        by.parent = Some(id.clone());
        assert!(matches!(
            state.tasks.allow_forwarding(&by, "mini").await,
            Err(TaskError::LineageUnresolved)
        ));
        let mut root = state.tasks.get_for_test(&id).await;
        root.id = TaskId::new();
        root.origin = TaskOrigin::Device;
        root.created_by = device();
        let local = state.tasks.insert_for_test(&root).await;
        by.parent = Some(local.clone());
        assert!(state.tasks.allow_forwarding(&by, "mini").await.is_ok());
        root.id = TaskId::new();
        root.origin = TaskOrigin::Peer;
        let peer = state.tasks.insert_for_test(&root).await;
        by.parent = Some(peer);
        assert!(matches!(
            state.tasks.allow_forwarding(&by, "mini").await,
            Err(TaskError::DelegationLoop(_))
        ));
        root.id = TaskId::new();
        root.origin = TaskOrigin::Device;
        root.parent = Some(root.id.clone());
        by.parent = Some(state.tasks.insert_for_test(&root).await);
        assert!(matches!(
            state.tasks.allow_forwarding(&by, "mini").await,
            Err(TaskError::LineageUnresolved)
        ));
        by.parent = Some(local);
        state
            .db
            .call(|db| {
                db.execute_batch("DROP TABLE tasks")?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(matches!(
            state.tasks.allow_forwarding(&by, "mini").await,
            Err(TaskError::LineageUnresolved)
        ));
    }

    /// A store that refuses every move to `refuse`.
    struct Refusing {
        inner: Arc<dyn TaskStore>,
        refuse: TaskState,
    }

    impl TaskStore for Refusing {
        fn insert<'a>(&'a self, task: &'a Task) -> TaskFuture<'a, Task> {
            self.inner.insert(task)
        }
        fn get<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Option<Task>> {
            self.inner.get(id)
        }
        fn latest_device_cwd<'a>(
            &'a self,
            device: &'a TaskPrincipal,
        ) -> TaskFuture<'a, Option<String>> {
            self.inner.latest_device_cwd(device)
        }
        fn list<'a>(&'a self, filter: TaskFilter) -> TaskFuture<'a, Vec<Task>> {
            self.inner.list(filter)
        }
        fn transition<'a>(&'a self, id: &'a TaskId, change: TaskChange) -> TaskFuture<'a, Task> {
            if change.to == self.refuse {
                return Box::pin(async { Err(anyhow::anyhow!("the store is full")) });
            }
            self.inner.transition(id, change)
        }
        fn events<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Vec<TaskEvent>> {
            self.inner.events(id)
        }
        fn child_counts<'a>(
            &'a self,
            ids: Vec<TaskId>,
        ) -> TaskFuture<'a, HashMap<TaskId, ChildCounts>> {
            self.inner.child_counts(ids)
        }
        fn purge_ended<'a>(&'a self, before_ms: u64) -> TaskFuture<'a, usize> {
            self.inner.purge_ended(before_ms)
        }
        fn delete_ended<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, (Task, u64)> {
            self.inner.delete_ended(id)
        }
    }

    /// The store fails once the session exists: the session is interrupted
    /// and the task does not stay half-dispatched.
    #[tokio::test]
    async fn a_store_failure_after_the_session_exists_interrupts_it() {
        let mut state = test_state("admin", Vec::new());
        let inner: Arc<dyn TaskStore> = Arc::new(crate::tasks::store_sqlite::SqliteTaskStore::new(
            state.db.clone(),
        ));
        state.tasks = Arc::new(TaskService::new(
            Arc::new(Refusing {
                inner: inner.clone(),
                refuse: TaskState::Dispatching,
            }),
            state.task_events.clone(),
            state.config.server_id.clone(),
            state.peers.presence.clone(),
        ));
        let agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        let calls = agent.calls.clone();
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let refused = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await;
        assert!(matches!(refused, Err(TaskError::Store(_))), "{refused:?}");
        assert_eq!(*calls.lock().unwrap(), ["create_session", "interrupt"]);
        // Queued is all the store took; it never claims a live session.
        let tasks = inner.list(TaskFilter::default()).await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].state, TaskState::Queued);
        assert_eq!(tasks[0].binding, TaskBinding::None);
    }

    /// The session cannot be created: the recorded task fails and nothing
    /// is left to interrupt.
    #[tokio::test]
    async fn a_session_that_cannot_be_created_fails_the_task() {
        let state = test_state("admin", Vec::new());
        let agent = FakeAgent::new("opencode").failing();
        let calls = agent.calls.clone();
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let refused = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await;
        assert!(matches!(refused, Err(TaskError::Agent(_))), "{refused:?}");
        assert!(calls.lock().unwrap().is_empty());
        let task = state
            .tasks
            .list_for(None, None, 10)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(task.state, TaskState::Failed);
        assert_eq!(task.goal, "fix the build");
        let summary = task.summary.expect("the failure is the summary");
        assert!(
            summary.starts_with("agent: ") && !summary.contains('\n'),
            "{summary}"
        );
    }

    #[test]
    fn the_way_to_a_state_passes_the_states_between() {
        use TaskState::*;
        assert_eq!(steps_between(Queued, Failed), [Dispatching]);
        assert!(steps_between(Waiting, Failed).is_empty(), "a direct move");
        assert_eq!(steps_between(Dispatching, Done), [Working]);
        assert_eq!(steps_between(Queued, Done), [Dispatching, Working]);
        assert!(steps_between(Working, Done).is_empty());
        assert!(steps_between(Done, Working).is_empty(), "terminal stays");
    }

    #[tokio::test]
    async fn no_attached_agent_is_agent_unavailable() {
        let state = test_state("admin", Vec::new());
        let refused = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await;
        assert!(
            matches!(refused, Err(TaskError::AgentUnavailable(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn cancel_interrupts_and_marks_cancelled() {
        let agent = FakeAgent::new("opencode");
        let calls = agent.calls.clone();
        let (state, id) = delegated(agent).await;
        let cancelled = state
            .tasks
            .cancel(&state, &assistant("a"), &id)
            .await
            .unwrap();
        assert_eq!(cancelled.state, TaskState::Cancelled);
        assert_eq!(
            calls.lock().unwrap().last().map(String::as_str),
            Some("interrupt")
        );
        // A finished task answers at once.
        let waited = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(30))
            .await
            .map(|waited| waited.task)
            .unwrap();
        assert_eq!(waited.state, TaskState::Cancelled);

        // An agent that no longer has the session cannot be interrupted, and
        // the task is cancelled all the same.
        let agent = FakeAgent::new("opencode");
        let calls = agent.calls.clone();
        let (state, id) = tracked(agent).await;
        let cancelled = state.tasks.cancel(&state, &assistant("a"), &id).await;
        assert_eq!(cancelled.unwrap().state, TaskState::Cancelled);
        assert!(!calls.lock().unwrap().iter().any(|call| call == "interrupt"));
    }

    #[tokio::test]
    async fn the_timeline_reads_after_the_cursor() {
        let mut first = reply("m1", "first");
        first.seq = 3;
        let mut second = reply("m2", "second");
        second.seq = 7;
        let agent = FakeAgent::new("opencode").with_timeline(vec![first, second]);
        let (state, id) = delegated(agent).await;
        let page = state
            .tasks
            .read(&state, &assistant("a"), &id, ReadWhat::Timeline, Some(3))
            .await
            .unwrap();
        assert_eq!(
            page["items"],
            json!([{"role": "assistant", "type": "text", "text": "second"}])
        );
        assert_eq!(page["cursor"], 7);
    }

    #[test]
    fn the_summary_is_the_last_assistant_message_text() {
        let mut user = reply("u1", "do it");
        user.role = TimelineRole::User;
        let mut thinking = reply("a2", "");
        thinking.part = AgentPart::Reasoning {
            text: "hmm".into(),
            duration_ms: None,
        };
        let items = vec![
            user,
            reply("a1", "first"),
            reply("a2", "done:"),
            thinking,
            reply("a2", "all green"),
        ];
        assert_eq!(
            last_assistant_text(&items).as_deref(),
            Some("done:\nall green")
        );
        assert_eq!(last_assistant_text(&items[..1]), None);
        assert_eq!(
            compact_item(&items[1]),
            json!({"role": "assistant", "type": "text", "text": "first"})
        );
        // A child's marker never reaches the agent reading it.
        assert_eq!(
            compact_item(&reply("a3", "Built.\nMUQUN_TASK_DONE: built")),
            json!({"role": "assistant", "type": "text", "text": "Built."})
        );
    }

    /// A delegation whose session finished its turn after the task began.
    fn finished_agent(timeline: Vec<TimelineItem>) -> FakeAgent {
        let mut session = crate::test_support::fake_session(ASID, 1);
        session.time_idle = Some(now_ms() + 60_000);
        let mut agent = FakeAgent::new("opencode").with_timeline(timeline);
        agent.sessions = vec![session];
        agent
    }

    #[tokio::test]
    async fn a_finished_turn_pauses_the_task_with_its_result_line_as_it_happens() {
        let long = format!("Fixed it.\n\nThe build was {}", "very ".repeat(80));
        let (state, id) = tracked(finished_agent(vec![reply("m1", &long)])).await;
        let mut updates = state.task_events.subscribe();
        // Not about this session, or not a settling event: nothing moves.
        assert!(
            !state
                .tasks
                .follow(&state, &status(AgentSessionStatus::Busy))
                .await
        );
        let elsewhere = AgentDomainEvent::StatusChanged {
            asid: AgentSessionId("ses_other".into()),
            status: AgentSessionStatus::Idle,
            error: None,
            seq: 0,
        };
        assert!(!state.tasks.follow(&state, &elsewhere).await);

        assert!(
            state
                .tasks
                .follow(&state, &status(AgentSessionStatus::Idle))
                .await
        );
        let task = state.tasks.get_for_test(&id).await;
        let summary = task.summary.unwrap();
        assert!(
            summary.starts_with("Fixed it. The build was very"),
            "{summary}"
        );
        assert!(!summary.contains('\n'));
        assert!(summary.chars().count() <= SUMMARY_CHARS && summary.ends_with('…'));
        assert_eq!(task.exit_code, None);
        let Ok(TaskDomainEvent::Updated { task: frame, .. }) = updates.try_recv() else {
            panic!("an update");
        };
        assert_eq!(frame.state, TaskState::IdleUnconfirmed);
        assert_eq!(frame.summary.as_deref(), Some(summary.as_str()));
        let sources: Vec<String> = state
            .tasks
            .events_for_test(&id)
            .await
            .into_iter()
            .map(|e| e.source)
            .collect();
        assert_eq!(sources.last().unwrap(), "task_follower");

        // A waiter still gets the whole message.
        let waited = state
            .tasks
            .wait(&state, &assistant("a"), &id, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(waited.answer.as_deref(), Some(long.as_str()));
        assert!(
            !state
                .tasks
                .follow(&state, &status(AgentSessionStatus::Idle))
                .await
        );
    }

    /// `agent` attached, and a Working delegation by `assistant("a")` bound
    /// to its session [`ASID`], recorded without going through `delegate`.
    async fn tracked(agent: FakeAgent) -> (AppState, TaskId) {
        tracked_since(agent, None).await
    }

    async fn tracked_since(agent: FakeAgent, since: Option<u64>) -> (AppState, TaskId) {
        let state = test_state("admin", Vec::new());
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let now = since.unwrap_or_else(now_ms);
        let id = state
            .tasks
            .insert_for_test(&Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "fix the build".into(),
                cwd: None,
                binding: TaskBinding::AgentSession {
                    agent_id: "opencode".into(),
                    asid: ASID.into(),
                },
                state: TaskState::Queued,
                summary: None,
                exit_code: None,
                created_by: assistant("a"),
                created_ms: now,
                updated_ms: now,
                seq: 0,
                parent: None,
                origin: TaskOrigin::Mcp,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await;
        state
            .tasks
            .move_to(&id, change(TaskState::Working))
            .await
            .unwrap();
        (state, id)
    }

    /// The turn ended before `delegate` recorded Working (the follower could
    /// not settle a task that was still dispatching): `delegate` settles it.
    #[tokio::test]
    async fn a_turn_that_ends_during_dispatch_is_settled_when_delegate_returns() {
        let state = test_state("admin", Vec::new());
        let agent = finished_agent(vec![reply("m1", "quick")]);
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let view = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await
            .unwrap();
        assert_eq!(view.state, TaskState::IdleUnconfirmed);
        assert_eq!(view.summary.as_deref(), Some("quick"));
    }

    /// A store that, on the move to Working, first records `Failed` as the
    /// follower would on the session's failure event.
    struct Racing {
        inner: Arc<dyn TaskStore>,
    }

    impl TaskStore for Racing {
        fn insert<'a>(&'a self, task: &'a Task) -> TaskFuture<'a, Task> {
            self.inner.insert(task)
        }
        fn get<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Option<Task>> {
            self.inner.get(id)
        }
        fn latest_device_cwd<'a>(
            &'a self,
            device: &'a TaskPrincipal,
        ) -> TaskFuture<'a, Option<String>> {
            self.inner.latest_device_cwd(device)
        }
        fn list<'a>(&'a self, filter: TaskFilter) -> TaskFuture<'a, Vec<Task>> {
            self.inner.list(filter)
        }
        fn transition<'a>(&'a self, id: &'a TaskId, change: TaskChange) -> TaskFuture<'a, Task> {
            Box::pin(async move {
                if change.to == TaskState::Working {
                    let failed = TaskChange {
                        to: TaskState::Failed,
                        source: FOLLOWER.into(),
                        summary: Some("ProviderError: overloaded".into()),
                        ..Default::default()
                    };
                    self.inner.transition(id, failed).await?;
                }
                self.inner.transition(id, change).await
            })
        }
        fn events<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Vec<TaskEvent>> {
            self.inner.events(id)
        }
        fn child_counts<'a>(
            &'a self,
            ids: Vec<TaskId>,
        ) -> TaskFuture<'a, HashMap<TaskId, ChildCounts>> {
            self.inner.child_counts(ids)
        }
        fn purge_ended<'a>(&'a self, before_ms: u64) -> TaskFuture<'a, usize> {
            self.inner.purge_ended(before_ms)
        }
        fn delete_ended<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, (Task, u64)> {
            self.inner.delete_ended(id)
        }
    }

    /// The session fails while the prompt is being sent and the follower
    /// records it first: `delegate` answers the failed task, does not call it
    /// an error, and does not interrupt a session that already stopped.
    #[tokio::test]
    async fn a_session_failing_during_dispatch_is_answered_not_an_error() {
        let mut state = test_state("admin", Vec::new());
        let inner: Arc<dyn TaskStore> = Arc::new(crate::tasks::store_sqlite::SqliteTaskStore::new(
            state.db.clone(),
        ));
        state.tasks = Arc::new(TaskService::new(
            Arc::new(Racing { inner }),
            state.task_events.clone(),
            state.config.server_id.clone(),
            state.peers.presence.clone(),
        ));
        let agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        let calls = agent.calls.clone();
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let view = state
            .tasks
            .delegate(&state, Requested::mcp(assistant("a")), request(None))
            .await
            .unwrap();
        assert_eq!(view.state, TaskState::Failed);
        assert_eq!(view.summary.as_deref(), Some("ProviderError: overloaded"));
        assert!(matches!(view.binding, TaskBinding::AgentSession { .. }));
        assert_eq!(*calls.lock().unwrap(), ["create_session", "send_prompt"]);
    }

    /// A session delegation is done only on an explicit end: the marker in
    /// the agent's last message, or `tasks.complete`. A turn that just stops
    /// is a pause; a new turn takes it back to working.
    #[tokio::test]
    async fn a_session_task_is_done_only_when_the_agent_says_so() {
        enum Input {
            Event(Box<AgentDomainEvent>),
            Complete(&'static str, Outcome),
            /// Blocked by the marker of a turn that has ended.
            Marked(&'static str),
            /// A tool call after the agent's last message.
            ToolAfter,
        }
        use Input::*;
        use TaskState::*;
        let idle = || Event(Box::new(status(AgentSessionStatus::Idle)));
        let busy = || Event(Box::new(status(AgentSessionStatus::Busy)));
        let blocked = || Complete("notes.md does not exist", Outcome::Blocked);
        let form = || {
            Event(Box::new(AgentDomainEvent::FormPending {
                asid: AgentSessionId(ASID.into()),
                request: serde_json::from_value(json!({
                    "id": "form1", "asid": ASID, "title": "Pick a branch", "fields": []
                }))
                .unwrap(),
                seq: 0,
            }))
        };
        let marked = "Done.\n\nMUQUN_TASK_DONE: the build is green";
        let rows = [
            (
                "a turn that stops",
                Working,
                "Shall I update the docs too?",
                vec![idle()],
                IdleUnconfirmed,
                Some("Shall I update the docs too?"),
            ),
            (
                "the marker",
                Working,
                marked,
                vec![idle()],
                Done,
                Some("the build is green"),
            ),
            (
                "the marker after the agent's words on its line",
                Working,
                "Hello. How can I help?MUQUN_TASK_DONE: Greeted the user",
                vec![idle()],
                Done,
                Some("Greeted the user"),
            ),
            (
                "a hint never carries marker text",
                Working,
                "Shall I go on? `MUQUN_TASK_DONE: <one-line summary>`",
                vec![idle()],
                IdleUnconfirmed,
                Some("Shall I go on?"),
            ),
            (
                "the marker's placeholder",
                Working,
                "MUQUN_TASK_DONE: <one-line summary>",
                vec![idle()],
                IdleUnconfirmed,
                None,
            ),
            (
                "a permission request: its prompt, whatever the agent said before",
                Working,
                "Let me clean the build dir.",
                vec![Event(Box::new(permission(ASID)))],
                Waiting,
                Some("run it?"),
            ),
            (
                "a question form: the agent's own question",
                Working,
                "I need one detail.\nWhich branch should I use?",
                vec![form()],
                Waiting,
                Some("Which branch should I use?"),
            ),
            (
                "a question form after a tool call: its title",
                Working,
                "Let me look at the branches.",
                vec![ToolAfter, form()],
                Waiting,
                Some("Pick a branch"),
            ),
            (
                "a new turn after a pause",
                IdleUnconfirmed,
                "",
                vec![busy()],
                Working,
                None,
            ),
            (
                "the marker after a pause",
                IdleUnconfirmed,
                marked,
                vec![idle()],
                Done,
                Some("the build is green"),
            ),
            (
                "tasks.complete",
                Working,
                "",
                vec![Complete("tests pass", Outcome::Done)],
                Done,
                Some("tests pass"),
            ),
            (
                "a question answered",
                Waiting,
                "",
                vec![Event(Box::new(resolved()))],
                Working,
                None,
            ),
            (
                "tasks.complete while waiting",
                Waiting,
                "",
                vec![Complete("tests pass", Outcome::Done)],
                Done,
                Some("tests pass"),
            ),
            (
                "the blocked marker",
                Working,
                "MUQUN_TASK_BLOCKED: notes.md does not exist",
                vec![idle()],
                Waiting,
                Some("notes.md does not exist"),
            ),
            (
                "tasks.complete blocked, then its turn ends without the marker",
                Working,
                "I could not find notes.md.",
                vec![blocked(), idle()],
                Waiting,
                Some("notes.md does not exist"),
            ),
            (
                "tasks.complete blocked: the rest of its own turn is no answer",
                Working,
                "",
                vec![blocked(), busy()],
                Waiting,
                None,
            ),
            (
                "tasks.complete blocked: a turn after it ended (the user answered) works",
                Working,
                "",
                vec![blocked(), idle(), busy()],
                Working,
                None,
            ),
            (
                "marker blocked: the session running again (the user answered) works",
                Working,
                "",
                vec![Marked("notes.md does not exist"), busy()],
                Working,
                None,
            ),
            (
                "waiting on a permission: an old blocked line does not re-block it",
                Working,
                "MUQUN_TASK_BLOCKED: notes.md does not exist",
                vec![Event(Box::new(permission(ASID))), idle()],
                Waiting,
                Some("run it?"),
            ),
            (
                "marker blocked, then blocked for a new reason",
                Working,
                "MUQUN_TASK_BLOCKED: the config is missing too",
                vec![Marked("notes.md does not exist"), idle()],
                Waiting,
                Some("the config is missing too"),
            ),
            (
                "tasks.complete blocked, then done",
                IdleUnconfirmed,
                "",
                vec![blocked(), Complete("tests pass", Outcome::Done)],
                Done,
                Some("tests pass"),
            ),
        ];
        for (name, from, last, inputs, to, summary) in rows {
            let mut timeline = if last.is_empty() {
                Vec::new()
            } else {
                vec![reply("m1", last)]
            };
            if inputs.iter().any(|input| matches!(input, ToolAfter)) {
                let mut call = reply("m2", "");
                call.part = AgentPart::Tool(
                    serde_json::from_value(json!({
                        "id": "c1", "name": "bash", "input": { "command": "git branch" },
                        "state": "completed", "status": "completed"
                    }))
                    .unwrap(),
                );
                timeline.push(call);
            }
            let (state, id) = tracked(finished_agent(timeline)).await;
            if from != Working {
                state.tasks.move_to(&id, change(from)).await.unwrap();
            }
            for input in inputs {
                match input {
                    Event(event) => {
                        state.tasks.follow(&state, &event).await;
                    }
                    Complete(text, outcome) => {
                        state.tasks.complete(&id, text, outcome).await.unwrap();
                    }
                    Marked(reason) => {
                        let block = TaskChange {
                            summary: Some(reason.into()),
                            note: Some(reason.into()),
                            source: marker::MARKER_BLOCKED.into(),
                            ..change(Waiting)
                        };
                        state.tasks.move_to(&id, block).await.unwrap();
                    }
                    ToolAfter => {}
                }
            }
            let task = state.tasks.get_for_test(&id).await;
            assert_eq!(task.state, to, "{name}");
            if summary.is_some() || to == Done {
                assert_eq!(task.summary.as_deref(), summary, "{name}");
            }
        }

        // While it works, the view says what it is doing: the running tool.
        let (state, id) = tracked(finished_agent(Vec::new())).await;
        let mut call = reply("m1", "");
        call.part = AgentPart::Tool(
            serde_json::from_value(json!({
                "id": "c1", "name": "bash", "title": "cargo test",
                "input": { "command": "cargo test" }, "state": "running", "status": "running"
            }))
            .unwrap(),
        );
        let upsert = AgentDomainEvent::TimelineUpsert {
            asid: AgentSessionId(ASID.into()),
            items: vec![call],
            groups: Vec::new(),
            seq: 1,
        };
        let mut updates = state.task_events.subscribe();
        let progress = || async {
            let task = state.tasks.get_for_test(&id).await;
            state.tasks.present(&task).await.progress
        };
        state.tasks.follow(&state, &upsert).await;
        assert_eq!(progress().await.as_deref(), Some("bash `cargo test`"));
        // The next line, within the throttle: kept at once, published once
        // the 2 s are up.
        let text = AgentDomainEvent::TimelineUpsert {
            asid: AgentSessionId(ASID.into()),
            items: vec![reply("m2", "All 12 tests pass.\nNext: docs")],
            groups: Vec::new(),
            seq: 2,
        };
        state.tasks.follow(&state, &text).await;
        assert_eq!(progress().await.as_deref(), Some("All 12 tests pass."));
        let published = |updates: &mut broadcast::Receiver<TaskDomainEvent>| {
            std::iter::from_fn(|| updates.try_recv().ok())
                .filter_map(|event| match event {
                    TaskDomainEvent::Updated { task, .. } => Some(task.progress),
                    TaskDomainEvent::Deleted { .. } => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            published(&mut updates),
            [Some("bash `cargo test`".to_owned())]
        );
        tokio::time::sleep(PROGRESS_EVERY + Duration::from_millis(300)).await;
        assert_eq!(
            published(&mut updates),
            [Some("All 12 tests pass.".to_owned())]
        );
        // A pause drops it: the hint says why it stopped.
        state
            .tasks
            .move_to(&id, change(TaskState::IdleUnconfirmed))
            .await
            .unwrap();
        assert_eq!(progress().await, None);

        // The title follows the session's own name -- not an untitled
        // session's placeholder (its asid, "New thread", DeepSeek's), or the
        // goal restated or cut short; a renamed session re-publishes its task.
        let title = || async {
            let task = state.tasks.get_for_test(&id).await;
            state.tasks.present(&task).await.title
        };
        for (name, expected) in [
            ("", "fix the build"),
            (ASID, "fix the build"),
            ("New thread", "fix the build"),
            ("DeepSeek Agent Session", "fix the build"),
            ("fix the…", "fix the build"),
            ("fix the build", "fix the build"),
            ("Fix the CI build", "Fix the CI build"),
        ] {
            let mut info = crate::test_support::fake_session(ASID, 1);
            info.title = name.into();
            let renamed = AgentDomainEvent::SessionUpdated {
                asid: AgentSessionId(ASID.into()),
                info: Box::new(info),
                seq: 3,
            };
            state.tasks.follow(&state, &renamed).await;
            assert_eq!(title().await, expected, "{name}");
        }
        let titles: Vec<String> = std::iter::from_fn(|| updates.try_recv().ok())
            .filter_map(|event| match event {
                TaskDomainEvent::Updated { task, .. } => Some(task.title),
                TaskDomainEvent::Deleted { .. } => None,
            })
            .collect();
        assert!(
            titles.contains(&"Fix the CI build".to_owned()),
            "{titles:?}"
        );
        // An ended task keeps the name it had, stored, not held in memory.
        state
            .tasks
            .move_to(&id, change(TaskState::Done))
            .await
            .unwrap();
        let ended = state.tasks.get_for_test(&id).await;
        assert_eq!(ended.session_title.as_deref(), Some("Fix the CI build"));
        assert_eq!(state.tasks.live_title(&id), None);
        assert_eq!(title().await, "Fix the CI build");
    }

    #[tokio::test]
    async fn legacy_orchestration_label_yields_to_session_title() {
        const ASID: &str = "orch-titled-1";
        let state = crate::test_state("admin", vec![]);
        let now = now_ms();
        let id = TaskId::new();
        state
            .tasks
            .store()
            .insert(&Task {
                id: id.clone(),
                kind: TaskKind::Delegation,
                goal: "Implement and verify the user goal carefully.".into(),
                cwd: None,
                binding: TaskBinding::AgentSession {
                    agent_id: "antigravity".into(),
                    asid: ASID.into(),
                },
                state: TaskState::Working,
                summary: None,
                exit_code: None,
                created_by: TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: "d1".into(),
                },
                created_ms: now,
                updated_ms: now,
                seq: 0,
                parent: None,
                origin: TaskOrigin::Device,
                label: Some("Orchestration".into()),
                requester_name: None,
                session_title: Some("Casual Greeting".into()),
                mentions: vec![],
                client_ref: Some("orchestration:o_legacy".into()),
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await
            .unwrap();

        let view = state
            .tasks
            .present(&state.tasks.get_for_test(&id).await)
            .await;
        assert_eq!(view.label, None);
        assert_eq!(view.title, "Casual Greeting");

        state.tasks.session_named(ASID, "Venue api & mini").await;
        let view = state
            .tasks
            .present(&state.tasks.get_for_test(&id).await)
            .await;
        assert_eq!(view.label, None);
        assert_eq!(view.title, "Venue api & mini");

        state
            .tasks
            .move_to(&id, change(TaskState::Done))
            .await
            .unwrap();
        let ended = state
            .tasks
            .present(&state.tasks.get_for_test(&id).await)
            .await;
        assert_eq!(ended.label, None);
        assert_eq!(ended.title, "Venue api & mini");

        // Even when a legacy orchestration task ended with no persisted session_title,
        // `view.title` must fall back to the goal instead of showing "Orchestration".
        let untitled = TaskId::new();
        state
            .tasks
            .store()
            .insert(&Task {
                id: untitled.clone(),
                kind: TaskKind::Delegation,
                goal: "Check legacy fallback title".into(),
                cwd: None,
                binding: TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: "orch-untitled-1".into(),
                },
                state: TaskState::Failed,
                summary: None,
                exit_code: None,
                created_by: TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: "d1".into(),
                },
                created_ms: now,
                updated_ms: now,
                seq: 0,
                parent: None,
                origin: TaskOrigin::Device,
                label: Some("Orchestration".into()),
                requester_name: None,
                session_title: None,
                mentions: vec![],
                client_ref: Some("orchestration:o_legacy_untitled".into()),
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            })
            .await
            .unwrap();
        let untitled_view = state
            .tasks
            .present(&state.tasks.get_for_test(&untitled).await)
            .await;
        assert_eq!(untitled_view.label, None);
        assert_eq!(untitled_view.title, "Check legacy fallback title");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_is_named_from_home() {
        // A home of its own, reached through a symlink as some are.
        let root = crate::test_state_dir().join(format!("home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("real/src/app")).unwrap();
        let home = root.join("home");
        std::os::unix::fs::symlink(root.join("real"), &home).unwrap();
        let under = |rest: &str| home.join(rest).to_str().unwrap().to_owned();
        for (dir, named) in [
            (under(""), "~"),
            (under("src/app"), "~/src/app"),
            ("/opt/elsewhere".to_owned(), "/opt/elsewhere"),
        ] {
            assert_eq!(home_relative(&dir, Some(&home)), named, "{dir}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_tool_call_reads_as_what_the_agent_is_doing() {
        let call = |name: &str, title: Option<&str>, input: Value| ToolCall {
            name: name.into(),
            title: title.map(str::to_owned),
            ..serde_json::from_value(json!({
                "id": "c1", "name": name, "input": input,
                "state": "running", "status": "running"
            }))
            .unwrap()
        };
        let patch = "*** Begin Patch\n*** Update File: release-notes/v3.1.0.md\n@@\n-a\n+b";
        for (tool, expected) in [
            (
                call(
                    "edit",
                    Some("Editing the notes"),
                    json!({ "filePath": "notes.md" }),
                ),
                Some("Editing the notes"),
            ),
            (
                call(
                    "read",
                    Some("README.md"),
                    json!({ "filePath": "docs/README.md" }),
                ),
                Some("read `docs/README.md`"),
            ),
            (
                call("patch", None, json!({ "patchText": patch })),
                Some("patch `release-notes/v3.1.0.md`"),
            ),
            (
                call(
                    "bash",
                    Some("cargo test"),
                    json!({ "command": "cargo test\ncargo fmt" }),
                ),
                Some("bash `cargo test`"),
            ),
            (
                call(
                    "bash",
                    None,
                    json!({ "command": "bun test src/lib/__tests__/cards.test.ts" }),
                ),
                Some("bash `bun test src/lib/__tests__/cards.test.ts`"),
            ),
            (
                call("glob", Some("a`b"), json!({ "pattern": "a`b" })),
                Some("glob ``a`b``"),
            ),
            // A long command is cut inside its fence, which stays closed.
            (
                call("bash", None, json!({ "command": "x".repeat(200) })),
                Some(&*format!("bash `{}…`", "x".repeat(110))),
            ),
            (call("todowrite", None, json!({ "todos": [] })), None),
            (call("execute", None, json!({})), None),
        ] {
            assert_eq!(tool_line(&tool).as_deref(), expected, "{}", tool.name);
        }
    }

    #[tokio::test]
    async fn an_idle_session_that_never_worked_is_not_done() {
        // `time_idle` is unset: the session has not been busy since.
        let (state, id) = delegated(FakeAgent::new("opencode")).await;
        assert!(
            !state
                .tasks
                .follow(&state, &status(AgentSessionStatus::Idle))
                .await
        );
        assert_eq!(
            state.tasks.get_for_test(&id).await.state,
            TaskState::Working
        );
    }

    #[tokio::test]
    async fn a_child_s_change_re_publishes_its_parent_with_fresh_counts() {
        let (state, parent) = delegated(FakeAgent::new("opencode")).await;
        let mut updates = state.task_events.subscribe();
        let by = Requested {
            forwarding: crate::tasks::domain::ForwardingContext::Runtime,
            by: assistant("runtime:opencode"),
            origin: TaskOrigin::Agent,
            parent: Some(parent.clone()),
            name: None,
            server_id: None,
        };
        let mut second = request(None);
        second.label = Some("sub".into());
        let child = state.tasks.delegate(&state, by, second).await.unwrap();
        assert_eq!(child.parent_task_id.as_deref(), Some(parent.0.as_str()));
        assert_eq!(child.origin, TaskOrigin::Agent);
        assert_eq!(child.label.as_deref(), Some("sub"));
        let mut frames = Vec::new();
        while let Ok(TaskDomainEvent::Updated { task, .. }) = updates.try_recv() {
            frames.push(*task);
        }
        // Queued, Dispatching, Working: each the child's frame, then the parent's.
        assert_eq!(frames.len(), 6);
        let parents: Vec<&TaskView> = frames.iter().filter(|f| f.task_id == parent.0).collect();
        assert_eq!(parents.len(), 3);
        assert_eq!(
            parents[2].children,
            ChildCounts {
                total: 1,
                active: 1,
                waiting: 0,
                failed: 0
            }
        );
        let listed = state.tasks.list_for(None, None, 10).await.unwrap();
        let listed_parent = listed.iter().find(|t| t.task_id == parent.0).unwrap();
        assert_eq!(listed_parent.children.total, 1);
        assert_eq!(listed_parent.parent_task_id, None);
        let tree = state.tasks.tree(&parent, None, 10).await.unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(
            state
                .tasks
                .tree(&TaskId(child.task_id), None, 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    /// A failed or interrupted session ends its task; a failed one says why,
    /// in the agent's words or, without them, the timeline's.
    #[tokio::test]
    async fn a_failed_session_says_why_and_an_interrupted_one_is_cancelled() {
        use AgentSessionStatus::{Failed, Interrupted};
        use TaskState::*;
        let error = crate::agents::domain::AgentErrorInfo {
            retry_after_ms: None,
            name: "ProviderError".into(),
            message: "rate limited:\n try again later".into(),
            status: Some(429),
        };
        let rows = [
            (
                "the agent's error",
                Working,
                Failed,
                Some(error),
                "",
                Some("OpenCode's model provider refused the request (429)"),
            ),
            (
                "no error: what the session last said",
                Working,
                Failed,
                None,
                "Error: 401 Unauthorized",
                Some("the agent session failed: Error: 401 Unauthorized"),
            ),
            (
                "from a pause",
                IdleUnconfirmed,
                Failed,
                None,
                "",
                Some("the agent session failed"),
            ),
            ("interrupted", Working, Interrupted, None, "", None),
        ];
        for (name, from, status, error, said, summary) in rows {
            let timeline = if said.is_empty() {
                Vec::new()
            } else {
                vec![reply("m1", said)]
            };
            let agent = FakeAgent::new("opencode")
                .with_sessions(&[(ASID, 1)])
                .with_timeline(timeline);
            let (state, id) = tracked(agent).await;
            if from != Working {
                state.tasks.move_to(&id, change(from)).await.unwrap();
            }
            let event = AgentDomainEvent::StatusChanged {
                asid: AgentSessionId(ASID.into()),
                status,
                error,
                seq: 0,
            };
            assert!(state.tasks.follow(&state, &event).await, "{name}");
            let task = state.tasks.get_for_test(&id).await;
            let to = if status == Interrupted {
                Cancelled
            } else {
                TaskState::Failed
            };
            assert_eq!(task.state, to, "{name}");
            if summary.is_some() {
                assert_eq!(task.summary.as_deref(), summary, "{name}");
            }
        }
    }

    /// A turn's summary comes from the agent's own read or from the gateway's
    /// mirror of its stream, whichever holds this turn's newer answer.
    #[tokio::test]
    async fn the_summary_is_this_turns_newest_answer_from_the_page_or_the_stream() {
        let at = |mut item: TimelineItem, ms: u64| {
            item.updated_ms = ms;
            item
        };
        // Fix the task and reply timestamps relative to one another. Database
        // setup under a busy test runner must not make this turn look stale.
        let started = now_ms();
        let now = started + 1_000;
        let rows = [
            (
                "the page lags the stream",
                vec![],
                at(reply("s8~a", "PONG\n"), now),
                "PONG",
            ),
            (
                "the page holds the last turn",
                vec![at(reply("m1", "an old answer"), 1)],
                at(reply("m2~a", "fresh"), now),
                "fresh",
            ),
            (
                "the page has this turn",
                vec![reply("m1", "from the agent")],
                at(reply("m0", "x"), now),
                "from the agent",
            ),
            (
                "the page has only commentary",
                vec![at(reply("m1", "Let me look."), now + 1_000)],
                at(reply("m2", "Fixed: green."), now + 2_000),
                "Fixed: green.",
            ),
        ];
        for (name, page, streamed, summary) in rows {
            let (state, id) = tracked_since(finished_agent(page), Some(started)).await;
            let manager = state
                .agent_runtime
                .manager_for_agent("opencode")
                .await
                .unwrap();
            manager
                .mirror()
                .upsert_timeline_items(&AgentSessionId(ASID.into()), vec![streamed])
                .await;
            assert!(
                state
                    .tasks
                    .follow(&state, &status(AgentSessionStatus::Idle))
                    .await,
                "{name}"
            );
            let task = state.tasks.get_for_test(&id).await;
            assert_eq!(task.summary.as_deref(), Some(summary), "{name}");
            if name == "the page lags the stream" {
                let waited = state
                    .tasks
                    .wait(&state, &assistant("a"), &id, Duration::from_secs(1))
                    .await
                    .unwrap();
                assert_eq!(
                    waited.answer.as_deref(),
                    Some("PONG\n"),
                    "a waiter gets it whole"
                );
            }
        }
    }

    fn model_with_variants(provider_id: &str, id: &str, variants: &[&str]) -> ModelInfo {
        serde_json::from_value(json!({
            "id": id, "name": id, "provider_id": provider_id,
            "variants": variants.iter().map(|v| json!({ "id": v })).collect::<Vec<_>>()
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn the_variant_reaches_the_create_request_and_is_checked_against_the_catalog() {
        let state = test_state("admin", Vec::new());
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.catalog.models = vec![
            model_with_variants("openai", "gpt-6", &["low", "high"]),
            model("anthropic", "claude-haiku-5-5"),
        ];
        let calls = agent.calls.clone();
        let created = agent.created_with.clone();
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let open = |model: Option<&str>, variant: Option<&str>| {
            let mut asked = request(None);
            asked.model = model.map(str::to_owned);
            asked.variant = variant.map(str::to_owned);
            asked
        };
        let delegate = |asked| {
            state
                .tasks
                .delegate(&state, Requested::mcp(assistant("a")), asked)
        };

        // A variant the model lists, a variant of a model that lists none
        // (passed through), and no variant at all.
        delegate(open(Some("openai/gpt-6"), Some("high")))
            .await
            .unwrap();
        delegate(open(Some("claude-haiku-5-5"), Some("max")))
            .await
            .unwrap();
        delegate(open(Some("gpt-6"), None)).await.unwrap();
        let variants: Vec<_> = created
            .lock()
            .unwrap()
            .iter()
            .map(|model| model.as_ref().and_then(|m| m.variant.clone()))
            .collect();
        assert_eq!(
            variants,
            [Some("high".to_owned()), Some("max".to_owned()), None]
        );

        // Not one of the model's variants: refused, and nothing more is
        // created. Without a model the variant is dropped.
        let before = calls.lock().unwrap().len();
        let unlisted = delegate(open(Some("gpt-6"), Some("max")))
            .await
            .unwrap_err();
        assert!(
            matches!(unlisted, TaskError::UnknownVariant { ref wanted, ref offered } if wanted == "max" && offered == "low, high")
        );
        assert_eq!(calls.lock().unwrap().len(), before);
        delegate(open(None, Some("high"))).await.unwrap();
        assert_eq!(created.lock().unwrap().last().unwrap(), &None);
    }

    /// A goal another computer handed here, as `POST /api/tasks` records it
    /// for a gateway caller.
    fn from_peer() -> Requested {
        Requested {
            forwarding: crate::tasks::domain::ForwardingContext::Unknown,
            by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "studio".into(),
            },
            origin: TaskOrigin::Peer,
            parent: None,
            name: Some("studio".into()),
            server_id: Some("server-studio".into()),
        }
    }

    /// A goal from another computer runs only on an agent that gives its
    /// session a credential of its own, bound to the task; an agent whose
    /// sessions share one credential refuses it, typed, before anything is
    /// made. A local goal runs on either with the agent's own credential.
    #[tokio::test]
    async fn a_peer_goal_needs_a_per_session_credential_a_local_one_does_not() {
        for (kind, scoped) in [("codex", false), ("opencode", false), ("claude", true)] {
            let state = test_state("admin", Vec::new());
            assert!(crate::mcp::inject::enabled(&state.config));
            let mut agent = FakeAgent::new(kind).with_sessions(&[("native_new", 1)]);
            let servers = Arc::new(std::sync::Mutex::new(Vec::new()));
            if scoped {
                agent.scoped = Some(servers.clone());
            }
            let calls = agent.calls.clone();
            state.agent_runtime.attach_for_test(agent.manager()).await;
            let asked = || {
                let mut asked = request(None);
                asked.agent_id = Some(kind.into());
                asked
            };

            let peer = state.tasks.delegate(&state, from_peer(), asked()).await;
            if scoped {
                let peer = peer.unwrap();
                assert!(matches!(peer.binding, TaskBinding::AgentSession { .. }));
                assert_eq!(*calls.lock().unwrap(), ["create_session", "send_prompt"]);
                let given = servers.lock().unwrap()[0].clone();
                let bearer = given[0]["headers"][0]["value"].as_str().unwrap();
                let session = state
                    .mcp_tokens
                    .resolve(bearer.strip_prefix("Bearer ").unwrap())
                    .await
                    .unwrap()
                    .live()
                    .expect("a live token");
                assert_eq!(
                    session.binding,
                    crate::mcp::tokens::TokenBinding::Task {
                        task_id: peer.task_id.clone()
                    }
                );
                calls.lock().unwrap().clear();
            } else {
                assert!(
                    matches!(peer, Err(TaskError::DelegationScopeUnsupported)),
                    "{kind}: {peer:?}"
                );
                assert!(calls.lock().unwrap().is_empty(), "{kind}");
                assert!(state
                    .tasks
                    .open_tasks(Default::default())
                    .await
                    .unwrap()
                    .is_empty());
            }

            // From this computer: the agent's native session, no own token.
            let local = state
                .tasks
                .delegate(&state, Requested::mcp(assistant("a")), asked())
                .await
                .unwrap();
            assert!(
                matches!(local.binding, TaskBinding::AgentSession { .. }),
                "{kind}: {:?}",
                local.binding
            );
            assert_eq!(*calls.lock().unwrap(), ["create_session", "send_prompt"]);
            assert!(servers.lock().unwrap().len() <= 1, "{kind}");
        }
    }

    /// Without an agent named, another computer's goal goes to an attached
    /// agent that can isolate it, not to the primary one.
    #[tokio::test]
    async fn a_peer_goal_without_an_agent_picks_one_that_isolates_it() {
        let state = test_state("admin", Vec::new());
        state
            .agent_runtime
            .attach_for_test(FakeAgent::new("opencode").manager())
            .await;
        let mut claude = FakeAgent::new("claude");
        claude.scoped = Some(Arc::default());
        state.agent_runtime.attach_for_test(claude.manager()).await;
        let peer = state
            .tasks
            .delegate(&state, from_peer(), request(None))
            .await
            .unwrap();
        assert!(
            matches!(&peer.binding, TaskBinding::AgentSession { agent_id, .. } if agent_id == "claude"),
            "{:?}",
            peer.binding
        );
    }

    #[test]
    fn resolve_model_prefers_subscription_and_direct_providers_over_paid_aggregators() {
        let model = |provider_id: &str, id: &str, variants: &[&str]| -> ModelInfo {
            serde_json::from_value(json!({
                "id": id,
                "name": id,
                "provider_id": provider_id,
                "variants": variants.iter().map(|v| json!({ "id": v })).collect::<Vec<_>>()
            }))
            .unwrap()
        };
        // Put paid `openrouter` BEFORE `opencode-go` and `anthropic` to match
        // live OpenCode catalog order.
        let catalog = vec![
            model(
                "openrouter",
                "deepseek/deepseek-v4.1-flash",
                &["none", "low", "high", "max"],
            ),
            model("openrouter", "deepseek-v4.1-flash", &["low", "high", "max"]),
            model(
                "opencode-go",
                "deepseek-v4.1-flash",
                &["low", "high", "max"],
            ),
            model("openrouter", "claude-sonnet-4", &[]),
            model("anthropic", "claude-sonnet-4", &[]),
            model("openrouter", "deepseek/deepseek-chat", &[]),
        ];

        // 1. Qualified subscription provider wins.
        let qualified_go = resolve_model(&catalog, "opencode-go/deepseek-v4.1-flash", Some("max"))
            .unwrap()
            .unwrap();
        assert_eq!(qualified_go.provider_id, "opencode-go");
        assert_eq!(qualified_go.model_id, "deepseek-v4.1-flash");
        assert_eq!(qualified_go.variant.as_deref(), Some("max"));

        // 2. Explicitly qualified openrouter (with slash in model id) is still honored.
        let qualified_or = resolve_model(
            &catalog,
            "openrouter/deepseek/deepseek-v4.1-flash",
            Some("high"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(qualified_or.provider_id, "openrouter");
        assert_eq!(qualified_or.model_id, "deepseek/deepseek-v4.1-flash");

        // 3. Bare model id prefers `opencode-go` over earlier `openrouter`.
        let bare = resolve_model(&catalog, "deepseek-v4.1-flash", Some("max"))
            .unwrap()
            .unwrap();
        assert_eq!(bare.provider_id, "opencode-go");
        assert_eq!(bare.model_id, "deepseek-v4.1-flash");

        // 4. Vendor-prefixed id without explicit `openrouter/` prefers `opencode-go`.
        let vendor_prefixed = resolve_model(&catalog, "deepseek/deepseek-v4.1-flash", Some("max"))
            .unwrap()
            .unwrap();
        assert_eq!(vendor_prefixed.provider_id, "opencode-go");
        assert_eq!(vendor_prefixed.model_id, "deepseek-v4.1-flash");

        // 5. Direct provider beats paid aggregator for bare model id.
        let direct = resolve_model(&catalog, "claude-sonnet-4", None)
            .unwrap()
            .unwrap();
        assert_eq!(direct.provider_id, "anthropic");

        // 6. OpenRouter-only model still resolves when no cheaper tier offers it.
        let or_only = resolve_model(&catalog, "deepseek/deepseek-chat", None)
            .unwrap()
            .unwrap();
        assert_eq!(or_only.provider_id, "openrouter");
        assert_eq!(or_only.model_id, "deepseek/deepseek-chat");
    }

    #[test]
    fn shell_command_permission_prompt_never_leaks_raw_script_into_summary() {
        let raw_script = "R=/home/ryu/.local/share/muqun-gateway/task-reports/staging/rep.md; mkdir -p $(dirname $R); cat > $R <<'E'\n# Design fixes\nE";
        assert!(looks_like_shell_command(raw_script));
        assert_eq!(
            fallback_permission_summary("exec", Some("bash"), raw_script),
            "Waiting for bash permission"
        );
        let loop_script = "cd /home/ryu/.cache/osuki-merchant; for w in wt s0 s1; do git worktree remove --force $w; done";
        assert!(looks_like_shell_command(loop_script));
        assert_eq!(
            fallback_permission_summary("exec", Some("bash"), loop_script),
            "Waiting for bash permission"
        );
        let compound_script =
            "(git status --porcelain | head -5) && echo $(git rev-parse HEAD) || exit 1";
        assert!(looks_like_shell_command(compound_script));
        assert!(!looks_like_shell_command("run it?"));
        assert_eq!(
            fallback_permission_summary("exec", Some("bash"), "run it?"),
            "run it?"
        );
    }
}
