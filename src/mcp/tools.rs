//! The MCP tool surface: thin adapters over `FleetService` and `TaskService`.
//! Every result is one JSON text block of at most [`MAX_RESULT_BYTES`];
//! long work returns a handle that `tasks.wait` polls.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, CancelTaskParams, ContentBlock, DetailedTask, GetSkillRequestParams,
    GetSkillResult, GetTaskParams, GetTaskResult, Implementation, JsonObject, ListResourcesResult,
    ListSkillsResult, PaginatedRequestParams, ReadResourceDirectoryRequestParams,
    ReadResourceDirectoryResult, ReadResourceRequestParams, ReadResourceResponse,
    ServerCapabilities, ServerConfig, Task as McpTask, TaskPayload, TaskStatus,
};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::lineage;
use super::tokens::AssistantSession;
use crate::agents::ports::agent::AgentError;
use crate::fleet::manifest::{is_self, DescribeError};
use crate::orchestration::admission;
use crate::orchestration::kernel::types::{
    Isolation, ReviewIssue, ReviewOutcome, ReviewVerdict, Tier, VerifyClaim, WorkResult, WorkSpec,
};
use crate::tasks::domain::{clip, TaskBinding, TaskId, TaskPrincipal, REPORTED_STATES};
use crate::tasks::run_command::{RunHandle, RunRequest};
use crate::tasks::service::{
    summary_line, task_directory, valid_goal, valid_name, DelegateRequest, Outcome, ReadWhat,
    TaskError,
};
use crate::AppState;

pub(crate) const MAX_RESULT_BYTES: usize = 16 * 1024;
pub(crate) const MAX_WAIT_S: u64 = 45;
pub(crate) const DEFAULT_WAIT_S: u64 = 30;
const MAX_COMMAND_BYTES: usize = 16 * 1024;
/// Room left for `"truncated":true` when a result is clipped.
const CLIP_BUDGET: usize = MAX_RESULT_BYTES - 32;

pub(crate) fn wait_slice(timeout_s: Option<u64>) -> Duration {
    Duration::from_secs(timeout_s.unwrap_or(DEFAULT_WAIT_S).clamp(1, MAX_WAIT_S))
}

/// A JSON tool result. One too large is cut down by [`fit`] and says
/// `"truncated": true`.
pub(crate) fn ok(mut value: Value) -> CallToolResult {
    if fit(&mut value) {
        if let Some(fields) = value.as_object_mut() {
            fields.insert("truncated".into(), Value::Bool(true));
        }
    }
    let text = value.to_string();
    if text.len() > MAX_RESULT_BYTES {
        tracing::warn!("an MCP result of {} bytes did not fit", text.len());
        return fail("internal", "The call failed.");
    }
    CallToolResult::structured(value)
}

/// Format an upstream `hub.call_tool` payload while forwarding native MCP
/// `ImageContent` blocks outside the 16 KiB JSON text budget so screenshots
/// from browser/computer-use tools arrive intact instead of truncated base64 text.
pub(crate) fn ok_hub_call(mut flat: Value) -> CallToolResult {
    const MAX_HUB_IMAGES: usize = 4;
    const MAX_HUB_IMAGE_BASE64_BYTES: usize = 4 * 1024 * 1024;

    let mut extracted_images: Vec<(String, String)> = Vec::new();
    let mut total_image_bytes = 0usize;

    if let Some(obj) = flat.as_object_mut() {
        if let Some(Value::Array(blocks)) = obj.remove("content") {
            let mut remaining = Vec::new();
            let mut summaries = Vec::new();
            for block in blocks {
                let maybe_img = block.as_object().and_then(|b| {
                    if b.get("type").and_then(Value::as_str) != Some("image") {
                        return None;
                    }
                    let data = b.get("data").and_then(Value::as_str)?.trim();
                    let mime = b
                        .get("mimeType")
                        .or_else(|| b.get("mime_type"))
                        .and_then(Value::as_str)?
                        .trim();
                    if data.is_empty() || !mime.starts_with("image/") {
                        return None;
                    }
                    Some((data.to_owned(), mime.to_owned()))
                });
                if let Some((data, mime)) = maybe_img {
                    if extracted_images.len() < MAX_HUB_IMAGES
                        && total_image_bytes.saturating_add(data.len())
                            <= MAX_HUB_IMAGE_BASE64_BYTES
                    {
                        total_image_bytes += data.len();
                        summaries.push(json!({
                            "mimeType": mime,
                            "base64Bytes": data.len(),
                        }));
                        extracted_images.push((data, mime));
                        continue;
                    }
                }
                remaining.push(block);
            }
            if !remaining.is_empty() {
                obj.insert("content".into(), Value::Array(remaining));
            }
            if !summaries.is_empty() {
                obj.insert("images".into(), Value::Array(summaries));
            }
        }
    }

    let mut res = ok(flat);
    for (data, mime) in extracted_images {
        res.content.push(ContentBlock::image(data, mime));
    }
    res
}

/// An error result: `{error: <code>, message}`, also as structured content.
pub(crate) fn fail(code: &str, message: &str) -> CallToolResult {
    CallToolResult::structured_error(json!({ "error": code, "message": message }))
}

/// Bring `value` within [`CLIP_BUDGET`] bytes of JSON: first drop tail items
/// of its largest array (keeping one), then clip its longest strings,
/// keeping their ends. Each step is one linear pass over the value, never a
/// re-serialisation per cut. Whether anything was cut.
fn fit(value: &mut Value) -> bool {
    let mut index = Index::default();
    let size = index.measure(value, &mut String::new());
    let mut excess = size.saturating_sub(CLIP_BUDGET);
    if excess == 0 {
        return false;
    }
    let largest = index.arrays.iter().max_by_key(|(_, len)| *len);
    if let Some(Value::Array(items)) = largest.and_then(|(at, _)| value.pointer_mut(at)) {
        while excess > 0 && items.len() > 1 {
            let dropped = items.pop().expect("more than one item");
            // The item and the comma before it.
            excess = excess.saturating_sub(dropped.to_string().len() + 1);
        }
    }
    if excess == 0 {
        return true;
    }
    let mut index = Index::default();
    index.measure(value, &mut String::new());
    // Longest first; of equally long strings, the first in the document.
    index
        .strings
        .sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    for (at, len) in index.strings {
        let Some(Value::String(text)) = value.pointer_mut(&at) else {
            continue;
        };
        if excess == 0 || text.len() <= "…".len() {
            break;
        }
        let clipped = clip(text, text.len().saturating_sub(excess + "…".len()));
        excess = excess.saturating_sub(len.saturating_sub(json_len(&clipped)));
        *text = clipped;
    }
    true
}

/// The serialised length of a JSON string holding `text`.
fn json_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(text.len() + 2, |json| json.len())
}

/// Where a value's arrays and strings are (JSON pointers) and how many bytes
/// of JSON each takes.
#[derive(Default)]
struct Index {
    arrays: Vec<(String, usize)>,
    strings: Vec<(String, usize)>,
}

impl Index {
    /// The serialised length of `value` (at pointer `at`), recording its
    /// arrays and strings on the way.
    fn measure(&mut self, value: &Value, at: &mut String) -> usize {
        let nested = |index: &mut Self, at: &mut String, step: &str, item: &Value| {
            let parent = at.len();
            at.push('/');
            at.push_str(&step.replace('~', "~0").replace('/', "~1"));
            let len = index.measure(item, at);
            at.truncate(parent);
            len
        };
        match value {
            Value::String(text) => {
                let len = json_len(text);
                self.strings.push((at.clone(), len));
                len
            }
            Value::Array(items) => {
                let mut len = 2 + items.len().saturating_sub(1);
                for (i, item) in items.iter().enumerate() {
                    len += nested(self, at, &i.to_string(), item);
                }
                self.arrays.push((at.clone(), len));
                len
            }
            Value::Object(fields) => {
                let mut len = 2 + fields.len().saturating_sub(1);
                for (key, item) in fields {
                    len += json_len(key) + 1 + nested(self, at, key, item);
                }
                len
            }
            scalar => scalar.to_string().len(),
        }
    }
}

fn invalid(message: &str) -> CallToolResult {
    fail("invalid_arguments", message)
}

/// Generic answers; the details go to the log.
fn task_error(error: TaskError) -> CallToolResult {
    match error {
        // Someone else's task is not found either, so ids cannot be probed.
        TaskError::NotFound | TaskError::NotYours => {
            fail("task_not_found", "No task with that task_id.")
        }
        TaskError::UnknownMachine { known, .. } => {
            let known: Vec<String> = std::iter::once("self".to_owned()).chain(known).collect();
            fail(
                "machine_unknown",
                &format!("Unknown machine. Known: {}.", known.join(", ")),
            )
        }
        TaskError::MachineUnreachable(name) => fail(
            "machine_unreachable",
            &format!("{name} has not answered in the last 2 minutes; nothing was started there."),
        ),
        TaskError::DelegationsDisabled(name) => fail(
            "delegations_disabled",
            &format!("{name} does not take work from other computers (its owner switched it off)."),
        ),
        TaskError::DelegationLoop(name) => fail(
            "delegation_loop",
            &format!(
                "Your task was handed to this computer by another one, so it cannot hand work on to {name}: one hop only. Do it here, or finish with tasks.complete (outcome blocked) and say what needs {name}."
            ),
        ),
        TaskError::DelegationScopeUnsupported => fail(
            "delegation_scope_unsupported",
            "This agent gives all its sessions one shared tool credential, so it cannot take work from another computer. Nothing was started.",
        ),
        TaskError::FeatureUnsupported(why) => fail("feature_unsupported", &why),
        // A linked computer said the agent there cannot take this
        // computer's work (or it runs a gateway that cannot at all).
        TaskError::PeerRefused { machine, code } if code == "delegation_scope_unsupported" => fail(
            &code,
            &format!(
                "{machine} cannot run that agent for another computer: its sessions share one tool credential there, or {machine} runs a gateway too old to isolate one. Nothing was started. Name an agent that gives each session its own credential (claude, grok, antigravity, copilot, qoder, fx), or leave agent_id out."
            ),
        ),
        TaskError::LineageUnresolved => fail(
            "lineage_unresolved",
            "The calling session or its task ancestry could not be resolved. Nothing was forwarded. Continue locally or ask the user to start the work from their own session.",
        ),
        TaskError::PeerUnauthorized(name) => fail(
            "unauthorized",
            &format!(
                "{name} no longer accepts this computer; link again from your phone."
            ),
        ),
        // An argument the computer there refused is the same mistake as here.
        TaskError::PeerRefused { machine, code }
            if matches!(
                code.as_str(),
                "invalid_request" | "unknown_model" | "unknown_variant" | "terminal_unknown"
            ) =>
        {
            invalid(&format!("{machine} refused the arguments ({code})."))
        }
        // The code is the peer's own, already bounded to `[a-z0-9_]{1,64}`.
        TaskError::PeerRefused { machine, code } => {
            fail(&code, &format!("{machine} refused the task ({code})."))
        }
        TaskError::AgentUnavailable(_) => fail(
            "agent_unavailable",
            "That agent is not available on this computer.",
        ),
        TaskError::PaneAgentsUnsupported(agent) => fail(
            "feature_unsupported",
            &format!(
                "'{agent}' cannot take tasks here: this computer cannot run it as an agent \
                 session. Delegate to an agent fleet.describe lists, such as claude or codex."
            ),
        ),
        TaskError::UnknownModel(model) => invalid(&format!(
            "Unknown model '{model}' for that agent. Use a model id from its catalog, or <provider_id>/<model_id>.",
        )),
        TaskError::UnknownVariant { wanted, offered } => invalid(
            &crate::tasks::service::unknown_variant_message(Default::default(), &wanted, &offered),
        ),
        TaskError::NoTimeline => invalid("Only a delegated task has a timeline."),
        TaskError::InvalidSummary => invalid("summary must be non-empty and at most 32 KiB"),
        TaskError::InvalidRequest(why) => invalid(&why),
        TaskError::ChildrenOpen(which) => fail("children_open", &which),
        error @ TaskError::QueuedMessagesPending(_) => {
            fail("queued_messages_pending", &error.to_string())
        }
        error @ TaskError::BetweenAttempts => fail("between_attempts", &error.to_string()),
        TaskError::RunClosed => admission_refusal(admission::RUN_CLOSED),
        TaskError::NoTerminal => fail(
            "no_terminal",
            "No terminal session is reachable on this computer.",
        ),
        TaskError::TerminalUnknown(id) => invalid(&format!(
            "No terminal session '{id}' on this computer; leave terminal out to use the first that answers."
        )),
        TaskError::Agent(error) | TaskError::SessionRefused(error) => agent_error(None, &error),
        error => {
            tracing::warn!("MCP task call failed: {error}");
            fail("internal", "The call failed.")
        }
    }
}

/// An agent's own failure, as the caller is told it: a refusal in the
/// agent's own words (not signed in, not installed) is `agent_unavailable`;
/// anything else is `agent_failed` with the first line of why. `agent` names
/// the agent that was asked to start, when the caller knows it.
fn agent_error(agent: Option<&str>, error: &AgentError) -> CallToolResult {
    match error {
        AgentError::NotAvailable(sentence) => fail("agent_unavailable", &first_line(sentence)),
        // A sign-in refusal relayed from the agent's protocol: the sentence
        // after `<Provider> ACP request rejected (code N): `.
        AgentError::RequestFailed(text) if refuses_sign_in(text) => {
            let sentence = text.split_once("): ").map_or(text.as_str(), |(_, s)| s);
            fail("agent_unavailable", &first_line(sentence))
        }
        error => {
            let why = first_line(&error.to_string());
            let message = match agent {
                Some(agent) => format!("{agent} could not start: {why}"),
                None => format!("The agent failed: {why}"),
            };
            fail("agent_failed", &message)
        }
    }
}

/// Whether an agent's error text says it is not signed in on this computer.
fn refuses_sign_in(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("not signed in") || text.contains("authentication required")
}

/// The first non-empty line of `text`, at most 200 characters.
fn first_line(text: &str) -> String {
    const MAX_CHARS: usize = 200;
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= MAX_CHARS {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(MAX_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// A delegation that failed to start: an agent's own failure names the
/// agent that was asked (`agent`, when the request named one), and an unknown
/// model names both the selected agent and model.
fn delegate_error(agent: Option<&str>, error: TaskError) -> CallToolResult {
    match error {
        TaskError::UnknownModel(model) => {
            let who = agent.map_or_else(|| "that agent".to_owned(), |a| format!("agent '{a}'"));
            invalid(&format!(
                "Unknown model '{model}' for {who}. Use a model id from its catalog, or <provider_id>/<model_id>. (No task was started; safe to retry.)"
            ))
        }
        TaskError::UnknownVariant { wanted, offered } => {
            let base = crate::tasks::service::unknown_variant_message(
                Default::default(),
                &wanted,
                &offered,
            );
            let who = agent.map_or_else(String::new, |a| format!(" on agent '{a}'"));
            invalid(&format!(
                "{base}{who} (No task was started; safe to retry.)"
            ))
        }
        TaskError::Agent(error) | TaskError::SessionRefused(error) => {
            agent_error(Some(agent.unwrap_or("The agent")), &error)
        }
        error => task_error(error),
    }
}

/// Format an error from `tasks.send`, explicitly stating that no message was
/// delivered or queued whenever the failure happened before prompt submission.
fn send_task_error(error: TaskError) -> CallToolResult {
    let undelivered = matches!(
        error,
        TaskError::NotFound
            | TaskError::NotYours
            | TaskError::AgentUnavailable(_)
            | TaskError::UnknownModel(_)
            | TaskError::UnknownVariant { .. }
            | TaskError::InvalidRequest(_)
            | TaskError::BetweenAttempts
            | TaskError::Agent(_)
            | TaskError::SessionRefused(_)
    );
    let res = task_error(error);
    if undelivered {
        if let Some(mut structured) = res.structured_content.clone() {
            if let Some(msg) = structured
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                if !msg.contains("No message was") {
                    let next =
                        format!("{msg} (No message was delivered or queued; safe to retry.)");
                    structured["message"] = json!(next);
                    structured["delivered"] = json!(false);
                    return CallToolResult::structured_error(structured);
                }
            }
        }
    }
    res
}

fn auto_idempotency_fingerprint(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            hasher.update([0u8]);
        }
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(5 + 32);
    out.push_str("auto:");
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Why a delegation was not admitted into the caller's run
/// ([`admission::admit_delegation`]); nothing was started.
fn admission_refusal(refusal: &str) -> CallToolResult {
    match refusal {
        admission::RUN_CLOSED => fail(
            refusal,
            "Your orchestration run has ended (stopped or finished), so it takes no new work. \
             Nothing was started.",
        ),
        admission::RUN_PAUSED => fail(
            refusal,
            "Your orchestration run is paused; it takes no new work until it is resumed. \
             Nothing was started.",
        ),
        admission::BOTS_CANNOT_DELEGATE => fail(
            refusal,
            "You are a Bot of an orchestration run: only its Lead hands out work. Do this part \
             yourself, or finish with tasks.complete (outcome blocked, with a question) and say \
             what else is needed. Nothing was started.",
        ),
        sentence => invalid(sentence),
    }
}

/// What a session started for another computer's task is told: its own
/// task and how to end it, since nothing else is open to it.
const TASK_SESSION_INSTRUCTIONS: &str = "Muqun Gateway on this computer. This session was \
     started for one Muqun task that another computer sent: tasks.read without a task_id \
     shows it. When the whole task is finished, call tasks.complete with a one-line summary; \
     when blocked on the user, call it with outcome \"blocked\" and the reason (fallback: end \
     with MUQUN_TASK_DONE: <summary> or MUQUN_TASK_BLOCKED: <reason>). This session cannot \
     start commands or tasks through Muqun, here or on another computer; do the work with \
     your own tools.";

/// The reminder a delegating agent reads with its child's result.
pub(crate) const CHILD_REMINDER: &str =
    "If this result finishes your own task, call tasks.complete with a one-line summary.";

fn is_run_lead(session: &AssistantSession) -> bool {
    matches!(
        &session.binding,
        super::tokens::TokenBinding::Run { role, .. } if role == "lead"
    )
}

/// `answer` about `child` (a `tasks.read` or `tasks.wait`) with
/// [`CHILD_REMINDER`] as `when_finished`, when the child has a result and was
/// delegated by a non-Lead task still open. The line typed into a parent's pane
/// stays plain prose; the reminder rides on what the agent reads.
pub(crate) async fn with_reminder(state: &AppState, mut answer: Value, child: &TaskId) -> Value {
    let Ok(Some(task)) = state.tasks.task(child).await else {
        return answer;
    };
    let (source, machine) = match &task.binding {
        TaskBinding::Peer {
            peer_server_id,
            peer_name,
            ..
        } => (peer_server_id.as_str(), peer_name.as_str()),
        _ => (state.config.server_id.as_str(), state.config.label.as_str()),
    };
    super::files::attach_output(
        &mut answer,
        source,
        machine,
        source == state.config.server_id,
    );
    if !REPORTED_STATES.contains(&task.state) {
        return answer;
    }
    let Some(parent) = task.parent.as_ref() else {
        return answer;
    };
    if let Ok(Some(parent)) = state.tasks.task(parent).await {
        if !parent.state.is_terminal() && answer.is_object() {
            answer["when_finished"] = json!(CHILD_REMINDER);
        }
    }
    answer
}

fn reply<T: Serialize>(result: Result<T, TaskError>) -> Result<CallToolResult, ErrorData> {
    Ok(match result {
        Ok(value) => ok(json!(value)),
        Err(error) => task_error(error),
    })
}

/// What `exec.run` answers: the handle, redacted/reduced output, and the pane.
fn command_result(handle: RunHandle) -> Value {
    let pane = match &handle.task.binding {
        TaskBinding::Pane {
            session_id,
            pane_id,
            ..
        } => json!({ "session_id": session_id, "pane_id": pane_id }),
        _ => Value::Null,
    };
    let reduced =
        super::reducer::reduce_command_output(&handle.stdout_tail, handle.exit_code, 10 * 1024);
    let mut out = json!({
        "task_id": handle.task.id.0,
        "state": handle.task.state,
        "exit_code": handle.exit_code,
        "stdout_tail": reduced.stdout_tail,
        "duration_ms": handle.duration_ms,
        "pane": pane,
    });
    if let Some(name) = &handle.task.label {
        out["name"] = json!(name);
        out["ready"] = json!(handle.ready);
    }
    if !reduced.key_errors.is_empty() {
        out["key_errors"] = json!(reduced.key_errors);
    }
    if reduced.omitted_lines > 0 {
        out["omitted_lines"] = json!(reduced.omitted_lines);
        out["original_bytes"] = json!(reduced.original_bytes);
    }
    if reduced.redacted {
        out["redacted"] = json!(true);
    }
    out
}

fn sanitize_waited(waited: &mut crate::tasks::service::Waited) -> Vec<String> {
    let mut key_errors = Vec::new();
    if let Some(ref mut tail) = waited.stdout_tail {
        let reduced = super::reducer::reduce_command_output(tail, waited.task.exit_code, 8 * 1024);
        *tail = reduced.stdout_tail;
        key_errors.extend(reduced.key_errors);
    }
    if let Some(ref mut answer) = waited.answer {
        let (clean, _) = super::reducer::redact_secrets(answer);
        if key_errors.is_empty() {
            key_errors.extend(super::reducer::extract_key_errors(&clean, 6));
        }
        *answer = clean;
    }
    if let Some(ref mut summary) = waited.task.summary {
        let (clean, _) = super::reducer::redact_secrets(summary);
        *summary = clean;
    }
    if let Some(ref mut progress) = waited.task.progress {
        *progress = super::reducer::redact_secrets(progress).0;
    }
    key_errors
}

/// An absolute, existing directory, canonicalized.
fn directory(cwd: &str) -> Result<PathBuf, CallToolResult> {
    task_directory(cwd).map_err(|_| invalid("cwd must be an existing absolute directory"))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DescribeArgs {
    /// The computer to describe: "self" (default), or a linked computer's name (from `peers`) or machineId (from fleet.list).
    #[serde(default)]
    pub machine: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct PresentFileArgs {
    /// Exact regular file inside the computer's home (absolute or ~/), including symlinks under $HOME pointing to mounted user volumes (/Volumes, /mnt, /media). Hidden dot-paths are refused. Maximum 25 MiB.
    pub path: String,
    /// This computer (self), or a linked computer name or ID.
    pub machine: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TransferFileArgs {
    /// Transfer direction: "push" (this computer -> machine) or "pull" (machine -> this computer).
    pub direction: String,
    /// Linked computer name or ID (from fleet.describe).
    pub machine: String,
    /// Path on this computer (absolute or ~/).
    pub local_path: String,
    /// Path on the linked computer (absolute or ~/).
    pub remote_path: String,
    /// Replace an existing destination file (default false; refuses with already_exists otherwise).
    #[serde(default)]
    pub overwrite: Option<bool>,
    /// Resume from an existing partial transfer if present (default true).
    #[serde(default)]
    pub resume: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct GitSyncArgs {
    /// Sync direction: "push" (this computer -> machine) or "pull" (machine -> this computer).
    pub direction: String,
    /// Linked computer name or ID (from fleet.describe).
    pub machine: String,
    /// Git repository working directory on this computer (absolute or ~/).
    pub local_cwd: String,
    /// Git repository working directory on the linked computer (absolute or ~/).
    pub remote_cwd: String,
    /// Also transfer tracked staged/unstaged binary diff (`git diff HEAD --binary`, default true).
    #[serde(default)]
    pub include_uncommitted: Option<bool>,
    /// Discard uncommitted changes on the destination repo before syncing (default false; refuses with target_dirty otherwise).
    #[serde(default)]
    pub allow_dirty_target: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct ExecRunArgs {
    /// Absolute working directory on this computer; with machine, a directory on that computer inside its home or an owner-configured fleet.command_roots entry ("~" allowed).
    pub cwd: String,
    /// Shell command, run as `sh -c <command>`.
    pub command: String,
    /// Seconds to wait before returning a task handle (1..=45, default 30). The command keeps running after that.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// The computer to run on: "self" (default), or the name of a linked computer from fleet.describe (e.g. "mini"). The command runs in a Terminal there; no agent is started.
    #[serde(default)]
    pub machine: Option<String>,
    /// A name for a long-running command (a dev server, a watcher) on this computer or a linked machine: 1-64 of letters, digits, "." "_" "-". tasks.wait, tasks.cancel and tasks.read(what: "commands") find it by this name, in this or a later session. A second exec.run with a name that is still running is refused (name_in_use) with its task_id.
    #[serde(default)]
    pub name: Option<String>,
    /// Return as soon as the output contains this text (e.g. "Listening on", "ready in"); the command keeps running on this computer or the linked machine. The answer says ready: true, or false if timeout_s passed first.
    #[serde(default)]
    pub ready: Option<String>,
    /// With `name` (on this computer): automatically re-launch this resident command after a Gateway or host restart if its terminal pane closed (cleared when cancelled via tasks.cancel or when the command exits 0).
    #[serde(default)]
    pub restart_on_boot: Option<bool>,
}

/// The longest `ready` text.
pub(crate) const MAX_READY_BYTES: usize = 256;

/// Whether `name` is a command name `exec.run` takes.
pub(crate) fn valid_command_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

impl ExecRunArgs {
    fn request(self) -> Result<RunRequest, CallToolResult> {
        if self.command.trim().is_empty() || self.command.len() > MAX_COMMAND_BYTES {
            return Err(invalid("command must be non-empty and at most 16 KiB"));
        }
        if self
            .name
            .as_deref()
            .is_some_and(|name| !valid_command_name(name))
        {
            return Err(invalid(
                "name must be 1-64 letters, digits, '.', '_' or '-'",
            ));
        }
        if self
            .ready
            .as_deref()
            .is_some_and(|ready| ready.is_empty() || ready.len() > MAX_READY_BYTES)
        {
            return Err(invalid("ready must be non-empty text of at most 256 bytes"));
        }
        Ok(RunRequest {
            cwd: directory(&self.cwd)?,
            command: self.command,
            timeout: wait_slice(self.timeout_s),
            client_ref: None,
            name: self.name,
            ready: self.ready,
        })
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct DelegateArgs {
    /// What the agent should do, in plain language.
    pub goal: String,
    /// "work" (default) or "review". Always use "review" for code review or acceptance review: the Gateway selects from the Shepherd pool, never the coding Bot pool. Omit agent_id/model to use the configured priority.
    #[serde(default)]
    pub purpose: crate::orchestration::kernel::types::WorkPurpose,
    /// Optional name or id of a named Bot configured on this Gateway: fills agent_id, model, variant, machine, and reuses that Bot's single resident session when idle.
    #[serde(default)]
    pub bot: Option<String>,
    /// Absolute project directory on this computer (any existing one; when parallel Bots need isolated checkouts, create a git worktree yourself and pass its directory here).
    #[serde(default)]
    pub cwd: Option<String>,
    /// Agent to use, e.g. "claude", "codex", "opencode" or "grok", run as an agent session. An agent this computer cannot run as a session is refused (feature_unsupported). Default: the primary agent. On a linked computer (machine) only agents that give each session its own tool credential take the goal (claude, grok, antigravity, copilot, qoder, fx); default there: the first of those it has.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Agent mode, e.g. "build" or "plan".
    #[serde(default)]
    pub mode: Option<String>,
    /// Model id for the agent, e.g. "claude-haiku-5-5" (or "<provider_id>/<model_id>"). Default: the agent's default.
    #[serde(default)]
    pub model: Option<String>,
    /// Model variant (reasoning effort) from the model's catalog entry, e.g. "high". Applied only together with `model`; ignored otherwise.
    #[serde(default)]
    pub variant: Option<String>,
    /// The computer to run on: "self" (default), or the name of a linked computer from fleet.describe (e.g. "mini"); cwd is then a directory on that computer.
    #[serde(default)]
    pub machine: Option<String>,
    /// Ignored when placing the agent; a Terminal session id this computer does not have is refused.
    #[serde(default)]
    pub terminal: Option<String>,
    /// Optional task_id of a previous completed/idle sub-task you created: sends this goal as a follow-up in that same warm agent session instead of cold-starting a new session.
    #[serde(default)]
    pub reuse_task_id: Option<String>,
    /// Optional parallel group key (<=128 chars): Muqun combines available results into one notice when you are idle. Each finished task is reported without waiting for running siblings.
    #[serde(default)]
    pub barrier_group: Option<String>,
    /// Task ids of earlier delegations this work waits for (up to 32). Not available yet: a non-empty list is refused.
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
    /// The paths this work will roughly change (up to 64, each at most 1 KiB).
    #[serde(default)]
    pub scope: Option<Vec<String>>,
    /// Shell command(s) that verify this work when it is done: one string or a list (up to 8, each at most 4 KiB).
    #[serde(default)]
    pub verify: Option<OneOrMany>,
    /// Legacy wire tolerance only (hidden from schema): `purpose` ("work" vs "review") alone selects Bot pool vs Shepherd pool.
    #[serde(default)]
    #[schemars(skip)]
    pub tier: Option<TierArg>,
    /// What "done" means for this work, for handover and review (at most 8 KiB).
    #[serde(default)]
    pub acceptance: Option<String>,
    /// "auto" (default), "shared" (work in the project directory) or "worktree" (creates an isolated Git worktree and `muqun/<slug>` branch on this computer automatically and runs the Bot there).
    #[serde(default)]
    pub isolation: Option<IsolationArg>,
    /// Optional cross-pool escalation control (default true, using all user-configured pools): set false only if this sub-task must wait/hold on the fast Bot pool rather than escalating to the Shepherd pool when every fast Bot is exhausted.
    #[serde(default)]
    pub allow_escalation: Option<bool>,
    /// Optional caller-supplied idempotency key (1..=96 letters, digits, '-', '_', '.'): retrying a timed-out call with the same key returns the existing task instead of starting a second Bot.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// One string or a list of strings.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(one) => vec![one],
            Self::Many(many) => many,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TierArg {
    Fast,
    Strong,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IsolationArg {
    Auto,
    Shared,
    Worktree,
}

/// Limits on what a model may put in a work spec or a work result: they
/// travel in run views and handover prompts, so they stay small.
const MAX_DEPENDS_ON: usize = 32;
const MAX_TASK_ID_BYTES: usize = 128;
const MAX_SCOPE: usize = 64;
const MAX_PATH_BYTES: usize = 1024;
const MAX_VERIFY: usize = 8;
const MAX_VERIFY_BYTES: usize = 4 * 1024;
const MAX_TEXT_BYTES: usize = 8 * 1024;
const MAX_FILES: usize = 100;
const MAX_CLAIMS: usize = 16;
const MAX_OPEN_ISSUES: usize = 20;
const MAX_NOTE_BYTES: usize = 2 * 1024;
const MAX_REVIEW_ISSUES: usize = 50;
const MAX_SEVERITY_BYTES: usize = 32;

/// `items` (named `field`) as trimmed, non-empty strings: at most `count` of
/// them, each at most `bytes` long; or the tool error that says which limit
/// was passed.
fn bounded_list(
    field: &str,
    items: Vec<String>,
    count: usize,
    bytes: usize,
) -> Result<Vec<String>, CallToolResult> {
    if items.len() > count {
        return Err(invalid(&format!("{field} takes at most {count} entries")));
    }
    items
        .into_iter()
        .map(|item| bounded_text(field, item, bytes))
        .collect()
}

/// `text` (named `field`) trimmed: non-empty and at most `bytes` long, or the
/// tool error that says so.
fn bounded_text(field: &str, text: String, bytes: usize) -> Result<String, CallToolResult> {
    let text = text.trim();
    if text.is_empty() || text.len() > bytes {
        return Err(invalid(&format!(
            "each {field} must be non-empty and at most {bytes} bytes"
        )));
    }
    Ok(text.to_owned())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SkillReadArgs {
    /// Skill name, slug, or URI (`skill://muqun/<slug>/SKILL.md`). Omit to list available Muqun playbooks.
    #[serde(default)]
    pub name: Option<String>,
}

impl DelegateArgs {
    /// The work spec the caller gave (all of it optional), checked against
    /// its limits; or the tool error.
    fn spec(&mut self) -> Result<WorkSpec, CallToolResult> {
        let depends_on = bounded_list(
            "depends_on",
            self.depends_on.take().unwrap_or_default(),
            MAX_DEPENDS_ON,
            MAX_TASK_ID_BYTES,
        )?;
        let scope = match self.scope.take() {
            Some(scope) => Some(bounded_list("scope", scope, MAX_SCOPE, MAX_PATH_BYTES)?),
            None => None,
        };
        let verify = bounded_list(
            "verify",
            self.verify
                .take()
                .map(OneOrMany::into_vec)
                .unwrap_or_default(),
            MAX_VERIFY,
            MAX_VERIFY_BYTES,
        )?;
        // Each runs as one shell command line in the run's workspace.
        if verify
            .iter()
            .any(|command| command.chars().any(char::is_control))
        {
            return Err(invalid(
                "each verify command must be one line without control characters",
            ));
        }
        let acceptance = match self.acceptance.take() {
            Some(text) => Some(bounded_text("acceptance", text, MAX_TEXT_BYTES)?),
            None => None,
        };
        let isolation = match self.isolation {
            None | Some(IsolationArg::Auto) => Isolation::Auto,
            Some(IsolationArg::Shared) => Isolation::Shared,
            Some(IsolationArg::Worktree) => Isolation::Worktree,
        };
        if !depends_on.is_empty() {
            return Err(invalid(
                "depends_on is not available yet; delegate independent sub-tasks or sequence dependent steps after tasks.wait",
            ));
        }
        // Legacy callers may still pass `tier` on the wire; consume and ignore
        // it so `purpose` alone governs Bot pool vs Shepherd review pool.
        let _ = self.tier.take();
        Ok(WorkSpec {
            purpose: self.purpose,
            depends_on,
            scope,
            verify,
            tier: (self.purpose == crate::orchestration::kernel::types::WorkPurpose::Review)
                .then_some(Tier::Strong),
            acceptance,
            isolation,
            allow_escalation: self.allow_escalation,
        })
    }

    /// `machine_id`/`label`: this computer's, so `cwd` is checked here only
    /// when the task runs here; another computer checks its own (`~` too).
    fn request(
        self,
        machine_id: &str,
        label: &str,
        peers: &[String],
    ) -> Result<DelegateRequest, CallToolResult> {
        if !valid_goal(&self.goal) {
            return Err(invalid("goal must be non-empty and at most 32 KiB"));
        }
        let names = [
            &self.agent_id,
            &self.mode,
            &self.model,
            &self.variant,
            &self.terminal,
        ];
        if !names.iter().filter_map(|n| n.as_deref()).all(valid_name) {
            return Err(invalid(
                "agent_id, mode, model, variant and terminal must be non-empty and at most 256 bytes",
            ));
        }
        let here = is_self(self.machine.as_deref(), machine_id, label, peers);
        let cwd = match self.cwd {
            Some(cwd) if here => Some(directory(&cwd)?.to_string_lossy().into_owned()),
            Some(cwd) if !cwd.is_empty() && cwd.len() <= 4096 => Some(cwd),
            Some(_) => return Err(invalid("cwd must be a directory path")),
            None => None,
        };
        Ok(DelegateRequest {
            computer_ids: Vec::new(),
            delivery: None,
            spec: None,
            goal: if self.purpose == crate::orchestration::kernel::types::WorkPurpose::Review {
                format!("{}\n\nRead-only review: inspect the changes and run relevant verification. Do not edit implementation files. Report findings and verification evidence to the Lead; return fixes to the original coding Bot.", self.goal)
            } else {
                self.goal
            },
            cwd,
            agent_id: self.agent_id,
            mode: self.mode,
            model: self.model,
            variant: self.variant,
            machine: self.machine,
            label: None,
            mentions: Vec::new(),
            client_ref: None,
            session_id: self.terminal,
            attachments: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaitFor {
    #[default]
    All,
    Any,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct WaitArgs {
    /// A single task_id from tasks.delegate or exec.run.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Instead of task_id: the name an exec.run command was started with (the running one, else the newest). Use timeout_s 1 to read a server's latest output without waiting.
    #[serde(default)]
    pub name: Option<String>,
    /// Batch parallel wait: up to 16 task_ids to wait on concurrently in one call (avoids multi-turn polling loops).
    #[serde(default)]
    pub task_ids: Option<Vec<String>>,
    /// With task_ids: "all" (default) waits until every task settles or timeout; "any" returns as soon as the first task settles.
    #[serde(default)]
    pub wait_for: Option<WaitFor>,
    /// Seconds to wait (1..=45, default 30). Call again while work is still running.
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum What {
    #[default]
    Summary,
    /// Lightweight status-only view (~200 bytes): state, one-line summary, elapsed_ms, has_report, pending_queued_messages, and failover, without repeating full answer or file lists.
    Status,
    /// Full un-truncated final report (`answer`) and structured `WorkResult` (`result`), without echoing `goal`.
    Result,
    /// Archived Markdown report stored in Gateway DB (`tasks.complete(report | report_path)`), readable by `section` or line `offset`/`limit` and materialized to `local_cache_path` on the reader's computer.
    Report,
    /// Isolated touched-file manifest and per-file unified diff (`file`, `offset`, `limit`) for this specific task, extracted from the Bot session's timeline and declared `result.files`.
    Changes,
    Timeline,
    /// The named commands this caller started with exec.run.
    Commands,
    /// Compact dashboard of the orchestration run this session works in: sub-tasks (with supersede status, progress, elapsed time, token spend), live pool quota health, and Named Bots.
    Run,
    /// Standalone live Shepherd & Bot model pool health and Named Bots without sub-task rows.
    Pools,
    /// Full workspace git status/diff handover summary of the orchestration run.
    RunChanges,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct ReadArgs {
    /// A task_id you created. Leave it out to ask whether this session is
    /// working on a Muqun task, and which (its summary lists the computers
    /// the user named, `mentions`).
    #[serde(default)]
    pub task_id: Option<String>,
    /// "summary": the task as it stands (includes `idle_unconfirmed` when a turn ended without `tasks.complete`). "status": ultra-compact state/one-line summary without full answer or file lists. "result": full un-truncated final report and structured `WorkResult`. "timeline": its recent agent items. "commands" (no task_id): the named long-running commands you started with exec.run. "run" (no task_id): the orchestration run you work in, including current model pools.
    #[serde(default = "summary")]
    pub what: What,
    /// Reuse the cursor from the same task and what: timeline returns only newer items; summary returns unchanged:true until its content changes. Omit for a full read. Never reuse a summary cursor for timeline or vice versa.
    #[serde(default)]
    pub cursor: Option<u64>,
    /// With what: "timeline" (1..=50 items) or what: "report" (1..=500 lines, default 200): maximum items/lines to return.
    #[serde(default)]
    pub limit: Option<u32>,
    /// With what: "report": 0-based starting line number for paginated reading.
    #[serde(default)]
    pub offset: Option<u32>,
    /// With what: "report": optional Markdown heading substring (e.g. "Findings") to read only that section.
    #[serde(default)]
    pub section: Option<String>,
    /// With what: "changes": optional workspace-relative file path to read that file's unified diff (supports `offset`/`limit` lines). Omit to list all files touched by this task.
    #[serde(default)]
    pub file: Option<String>,
}

fn summary() -> What {
    What::Summary
}

impl ReadArgs {
    fn what(&self) -> ReadWhat {
        match self.what {
            What::Summary
            | What::Status
            | What::Result
            | What::Report
            | What::Changes
            | What::Commands
            | What::Run
            | What::Pools
            | What::RunChanges => ReadWhat::Summary,
            What::Timeline => ReadWhat::Timeline,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CancelArgs {
    /// A task_id you created.
    #[serde(default)]
    pub task_id: String,
    /// Instead of task_id: the name of a running exec.run command you started. Cancelling sends it Ctrl-C.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct CompleteArgs {
    /// The task you are working on; default: the one this session was given.
    #[serde(default)]
    pub task_id: Option<String>,
    /// What was done -- or, blocked, why you stopped -- in one line (cut to
    /// 240 characters).
    pub summary: String,
    /// `done` (the default) when the task is finished; `blocked` when you
    /// stopped because you need the user: a missing file, an unclear
    /// request, a permission you cannot get. The user answers in this
    /// session and you go on; call tasks.complete again when it is done.
    #[serde(default)]
    pub outcome: Outcome,
    /// What the work left behind, for whoever reviews or takes it over:
    /// changed files (up to 100), the verification you ran (up to 16), open
    /// issues (up to 20), and, when you reviewed someone's work, your verdict.
    #[serde(default)]
    pub result: Option<ResultArgs>,
    /// With outcome "blocked" only: the question you need answered (at most
    /// 8 KiB). In an orchestration run it goes to the Lead first.
    #[serde(default)]
    pub question: Option<String>,
    /// Optional detailed Markdown report (up to 256 KiB) archived in the Gateway
    /// database so the Lead, reviewers, or follow-up Bots on any computer can
    /// read sections on demand via `tasks.read(what: "report")`.
    #[serde(default)]
    pub report: Option<String>,
    /// Optional path to a Markdown report file inside your workspace `cwd` or
    /// your assigned `report_file` to archive into the Gateway database.
    #[serde(default)]
    pub report_path: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultArgs {
    /// Paths you changed.
    #[serde(default)]
    pub files: Vec<String>,
    /// Commands you ran to check the work, and whether each passed.
    #[serde(default)]
    pub verification: Vec<ClaimArgs>,
    /// What is still wrong or left to do.
    #[serde(default)]
    pub open_issues: Vec<String>,
    /// Reviewer verdict ONLY when this task was delegated as a read-only review
    /// (`purpose="review"` or gateway final review). Coding Bots should omit
    /// this field and report via `summary` / `open_issues` instead.
    #[serde(default)]
    pub review: Option<ReviewArgs>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClaimArgs {
    pub command: String,
    #[serde(default)]
    pub passed: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewArgs {
    /// "pass" or "changes_requested".
    pub outcome: ReviewOutcomeArg,
    pub summary: String,
    /// Up to 50 findings.
    #[serde(default)]
    pub issues: Vec<ReviewIssueArgs>,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReviewOutcomeArg {
    Pass,
    ChangesRequested,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewIssueArgs {
    /// e.g. "blocker", "major", "minor".
    pub severity: String,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    pub note: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct SessionsListArgs {
    /// The computer to query: "self" (default), or a linked computer's name or ID from fleet.describe (e.g. "mini").
    #[serde(default)]
    pub machine: Option<String>,
    /// Optional agent filter (e.g. "claude", "codex", "antigravity", "opencode", "pi"). Omit to search all attached agents.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Optional workspace directory filter (absolute or ~/...). Matches the directory or subdirectories inside it.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Optional case-insensitive search substring matched against session title, asid, or directory.
    #[serde(default)]
    pub query: Option<String>,
    /// Maximum sessions to return (1..=100, default 30), sorted newest first.
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SessionsReadArgs {
    /// Target conversation session ID (asid) from sessions.list.
    pub asid: String,
    /// Optional agent_id hint when reading an unrouted dormant session.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// The computer where the session lives: "self" (default), or a linked computer's name or ID (e.g. "mini").
    #[serde(default)]
    pub machine: Option<String>,
    /// Maximum recent timeline items to return (1..=50, default 20).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Optional cursor from an earlier sessions.read call to return only newer items.
    #[serde(default)]
    pub cursor: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SessionsMoveArgs {
    /// Target conversation session ID (asid) whose working directory (cwd) should be updated.
    pub asid: String,
    /// Existing absolute directory path (or `~/...`) on the target computer.
    pub cwd: String,
    /// Optional agent_id hint when targeting an unrouted dormant session.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// The computer where the session lives: "self" (default), or a linked computer's name or ID (e.g. "mini").
    #[serde(default)]
    pub machine: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SessionsSendArgs {
    /// Target conversation session ID (asid) to deliver the message to.
    pub asid: String,
    /// Non-empty message text (up to 32 KiB) delivered directly into that conversation.
    pub message: String,
    /// Optional agent_id hint when targeting an unrouted dormant session.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// The computer where the session lives: "self" (default), or a linked computer's name or ID (e.g. "mini").
    #[serde(default)]
    pub machine: Option<String>,
    /// Delivery mode when the target session is busy: "queue" (default, runs after its active turn finishes) or "steer" (injects into the active turn).
    #[serde(default)]
    pub delivery: Option<String>,
}

impl CompleteArgs {
    /// The structured result to store (with the question inside), if the
    /// caller gave one, checked against its limits; or the tool error.
    fn work_result(&mut self) -> Result<Option<WorkResult>, CallToolResult> {
        let question = match self.question.take() {
            Some(_) if self.outcome != Outcome::Blocked => {
                return Err(invalid("question goes only with outcome \"blocked\""));
            }
            Some(text) => Some(bounded_text("question", text, MAX_TEXT_BYTES)?),
            None => None,
        };
        let Some(result) = self.result.take() else {
            return Ok(question.map(|question| WorkResult {
                question: Some(question),
                ..Default::default()
            }));
        };
        if result.verification.len() > MAX_CLAIMS {
            return Err(invalid(&format!(
                "result.verification takes at most {MAX_CLAIMS} entries"
            )));
        }
        let verification = result
            .verification
            .into_iter()
            .map(|claim| {
                Ok(VerifyClaim {
                    command: bounded_text(
                        "result.verification command",
                        claim.command,
                        MAX_VERIFY_BYTES,
                    )?,
                    passed: claim.passed,
                })
            })
            .collect::<Result<Vec<_>, CallToolResult>>()?;
        let review = match result.review {
            Some(review) => {
                if review.issues.len() > MAX_REVIEW_ISSUES {
                    return Err(invalid(&format!(
                        "result.review.issues takes at most {MAX_REVIEW_ISSUES} entries"
                    )));
                }
                let issues = review
                    .issues
                    .into_iter()
                    .map(|issue| {
                        Ok(ReviewIssue {
                            severity: bounded_text(
                                "result.review issue severity",
                                issue.severity,
                                MAX_SEVERITY_BYTES,
                            )?,
                            file: match issue.file {
                                Some(file) => Some(bounded_text(
                                    "result.review issue file",
                                    file,
                                    MAX_PATH_BYTES,
                                )?),
                                None => None,
                            },
                            line: issue.line,
                            note: bounded_text(
                                "result.review issue note",
                                issue.note,
                                MAX_NOTE_BYTES,
                            )?,
                        })
                    })
                    .collect::<Result<Vec<_>, CallToolResult>>()?;
                Some(ReviewVerdict {
                    outcome: match review.outcome {
                        ReviewOutcomeArg::Pass => ReviewOutcome::Pass,
                        ReviewOutcomeArg::ChangesRequested => ReviewOutcome::ChangesRequested,
                    },
                    summary: bounded_text("result.review summary", review.summary, MAX_TEXT_BYTES)?,
                    issues,
                })
            }
            None => None,
        };
        Ok(Some(WorkResult {
            files: bounded_list("result.files", result.files, MAX_FILES, MAX_PATH_BYTES)?,
            verification,
            open_issues: bounded_list(
                "result.open_issues",
                result.open_issues,
                MAX_OPEN_ISSUES,
                MAX_NOTE_BYTES,
            )?,
            review,
            question,
        }))
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct SendArgs {
    /// Target Bot task_id returned by tasks.delegate.
    pub task_id: String,
    /// Message to deliver into that Bot's session (mid-turn requirement update, steering correction, or code-review rework instructions).
    pub message: String,
    /// When the target session is currently working: "steer" (default, inject into the active turn at the next tool boundary) or "queue" (deliver right after the current turn). When idle/completed, resumes the same warm session immediately.
    #[serde(default)]
    pub delivery: Option<String>,
    /// Optional barrier group key (<=128 chars) for wakeup coalescing when the target settles.
    #[serde(default)]
    pub barrier_group: Option<String>,
    /// Optional caller-supplied idempotency key (1..=96 letters, digits, '-', '_', '.'): retrying a timed-out send with the same key returns the prior receipt without re-sending the message.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct HubSearchToolsArgs {
    /// Optional keywords to search across upstream MCP tool names, servers, and descriptions. Omit to list available servers and top tools.
    #[serde(default)]
    pub query: Option<String>,
    /// Optional upstream server id to restrict search to.
    #[serde(default)]
    pub server: Option<String>,
    /// "summary" (default, compact name + description) or "schema" (includes inputSchema for calling).
    #[serde(default)]
    pub detail: Option<String>,
    /// Maximum tools to return (1..=50, default 20).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct HubCallToolArgs {
    /// Registered upstream MCP server id (from hub.search_tools).
    pub server: String,
    /// Upstream tool name (from hub.search_tools).
    pub tool: String,
    /// JSON object of arguments for the upstream tool.
    #[serde(default)]
    pub arguments: Option<Value>,
}

#[derive(Clone)]
pub(crate) struct MuqunMcp {
    state: AppState,
    /// Who is calling; work is attributed to it.
    session: AssistantSession,
    /// Whether the caller was started for a task ([`started_for_task`]):
    /// its instructions then say so plainly.
    in_task: bool,
    /// The computers the task's agent may hand work to ([`fleet_line`]),
    /// told in its instructions.
    fleet: Option<String>,
    discovery: Option<String>,
    /// Whether `tools/list`, `get_tool`, and instructions expose underscore
    /// tool names (`exec_run`, `fleet_list`, …) for strict hosts like
    /// Antigravity whose tool-name validator forbids dots. `tools/call`
    /// always accepts both dotted and underscore spellings.
    underscore_tool_names: bool,
    /// Which tools are listed and served ([`super::run_tokens::ToolScope`]).
    scope: super::run_tokens::ToolScope,
    tool_router: ToolRouter<Self>,
}

/// Canonical dotted built-in tool names paired with their underscore aliases
/// (`^[a-zA-Z0-9_-]{1,64}$`, even with host prefixes like `mcp_muqun_`).
const BUILTIN_TOOL_ALIASES: &[(&str, &str)] = &[
    ("exec.run", "exec_run"),
    ("files.present", "files_present"),
    ("files.transfer", "files_transfer"),
    ("fleet.describe", "fleet_describe"),
    ("fleet.list", "fleet_list"),
    ("git.sync", "git_sync"),
    ("hub.call_tool", "hub_call_tool"),
    ("hub.search_tools", "hub_search_tools"),
    ("sessions.list", "sessions_list"),
    ("sessions.move", "sessions_move"),
    ("sessions.read", "sessions_read"),
    ("sessions.send", "sessions_send"),
    ("skills.read", "skills_read"),
    ("tasks.cancel", "tasks_cancel"),
    ("tasks.complete", "tasks_complete"),
    ("tasks.delegate", "tasks_delegate"),
    ("tasks.read", "tasks_read"),
    ("tasks.send", "tasks_send"),
    ("tasks.wait", "tasks_wait"),
];

pub(crate) fn canonical_tool_name(name: &str) -> Option<&'static str> {
    BUILTIN_TOOL_ALIASES
        .iter()
        .find(|&&(dotted, underscored)| name == dotted || name == underscored)
        .map(|&(dotted, _)| dotted)
}

fn underscore_tool_name(name: &str) -> Option<&'static str> {
    BUILTIN_TOOL_ALIASES
        .iter()
        .find(|&&(dotted, underscored)| name == dotted || name == underscored)
        .map(|&(_, underscored)| underscored)
}

fn rewrite_tool_names_to_underscore(text: &str) -> String {
    let mut out = text.to_owned();
    for &(dotted, underscored) in BUILTIN_TOOL_ALIASES {
        out = out.replace(dotted, underscored);
    }
    out
}

pub(crate) fn agent_uses_underscore_tool_names(agent_id: &str) -> bool {
    agent_id == "antigravity"
}

fn session_uses_underscore_tool_names(session: &AssistantSession) -> bool {
    match &session.binding {
        crate::mcp::tokens::TokenBinding::Runtime { agent_id }
        | crate::mcp::tokens::TokenBinding::Agent { agent_id } => {
            agent_uses_underscore_tool_names(agent_id)
        }
        crate::mcp::tokens::TokenBinding::Pane { .. }
        | crate::mcp::tokens::TokenBinding::Task { .. } => false,
        crate::mcp::tokens::TokenBinding::Run { agent_id, .. } => {
            agent_uses_underscore_tool_names(agent_id)
        }
    }
}

pub(crate) async fn uses_underscore_tool_names(
    state: &AppState,
    session: &AssistantSession,
) -> bool {
    if session_uses_underscore_tool_names(session) {
        return true;
    }
    if let crate::mcp::tokens::TokenBinding::Task { .. } = &session.binding {
        if super::session_tokens::agent_of_label(&session.label)
            .is_some_and(agent_uses_underscore_tool_names)
        {
            return true;
        }
    }
    let Some(task) = task_of(state, session).await else {
        return false;
    };
    match &task.binding {
        TaskBinding::AgentSession { agent_id, .. } => agent_uses_underscore_tool_names(agent_id),
        TaskBinding::Pane {
            agent_id: Some(agent_id),
            ..
        } => agent_uses_underscore_tool_names(agent_id),
        _ => false,
    }
}

static CACHED_TOOL_ROUTER: OnceLock<ToolRouter<MuqunMcp>> = OnceLock::new();

/// Preview metadata for every built-in tool served on `/mcp`, derived directly
/// from the cached `ToolRouter` so the management UI stays in sync.
pub(crate) fn builtin_tool_previews() -> Vec<super::hub::UpstreamToolPreview> {
    let mut tools: Vec<super::hub::UpstreamToolPreview> = CACHED_TOOL_ROUTER
        .get_or_init(MuqunMcp::tool_router)
        .list_all()
        .into_iter()
        .map(|tool| super::hub::UpstreamToolPreview {
            name: tool.name.to_string(),
            description: tool.description.map(|d| d.to_string()).unwrap_or_default(),
            input_schema: super::hub::preview_input_schema(Value::Object(
                (*tool.input_schema).clone(),
            )),
        })
        .collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools
}

#[tool_router(router = tool_router)]
impl MuqunMcp {
    async fn acknowledge_wait(
        &self,
        view: &crate::tasks::service::TaskView,
        caller: Option<&crate::tasks::domain::NoticeTarget>,
    ) {
        if !crate::tasks::domain::REPORTED_STATES.contains(&view.state) {
            return;
        }
        let id = TaskId(view.task_id.clone());
        let Some(target) = self.state.tasks.notice_of(&id).await else {
            return;
        };
        if caller == Some(&target) {
            self.state.tasks.told_view(view).await;
        }
    }

    /// The handler for `session`, serving the tools `scope` allows.
    pub(crate) fn serving(
        state: AppState,
        session: AssistantSession,
        scope: super::run_tokens::ToolScope,
    ) -> Self {
        let tool_router = CACHED_TOOL_ROUTER.get_or_init(Self::tool_router).clone();
        let underscore_tool_names = session_uses_underscore_tool_names(&session);
        Self {
            state,
            session,
            in_task: false,
            fleet: None,
            discovery: None,
            underscore_tool_names,
            scope,
            tool_router,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn new(state: AppState, session: AssistantSession) -> Self {
        Self::serving(state, session, super::run_tokens::ToolScope::All)
    }

    pub(crate) fn discovery(mut self, hint: Option<String>) -> Self {
        self.discovery = hint;
        self
    }

    /// Whether this caller may call (and see) the tool `name` (canonical).
    fn permits(&self, name: &str) -> bool {
        self.scope.permits(name)
    }

    /// The computers the task's agent may hand work to ([`fleet_line`]).
    pub(crate) fn fleet(mut self, fleet: Option<String>) -> Self {
        self.fleet = fleet;
        self
    }

    /// The handler for a caller that [`started_for_task`] says is a task.
    pub(crate) fn in_task(mut self, in_task: bool) -> Self {
        self.in_task = in_task;
        self
    }

    /// Expose underscore tool names (`exec_run`, `fleet_list`, …) to strict
    /// hosts whose MCP tool-name validator rejects dots.
    pub(crate) fn underscore_tool_names(mut self, enabled: bool) -> Self {
        self.underscore_tool_names = enabled;
        self
    }

    fn format_tool(&self, mut tool: rmcp::model::Tool) -> rmcp::model::Tool {
        if self.underscore_tool_names {
            if let Some(underscored) = underscore_tool_name(tool.name.as_ref()) {
                tool.name = std::borrow::Cow::Borrowed(underscored);
            }
            if let Some(desc) = tool.description {
                tool.description = Some(std::borrow::Cow::Owned(rewrite_tool_names_to_underscore(
                    desc.as_ref(),
                )));
            }
        }
        tool
    }

    fn by(&self) -> TaskPrincipal {
        self.session.principal()
    }

    /// The task id of the command this caller started as `name`: the one
    /// still running, else the newest; or the tool error to answer.
    async fn named(&self, name: &str) -> Result<String, CallToolResult> {
        match self.state.tasks.named_commands(&self.by(), Some(name)).await {
            Ok(found) => found
                .first()
                .map(|task| task.id.0.clone())
                .ok_or_else(|| {
                    fail(
                        "task_not_found",
                        &format!("You started no command named {name}; tasks.read(what: \"commands\") lists yours."),
                    )
                }),
            Err(error) => Err(task_error(TaskError::from(error))),
        }
    }

    /// `tasks.read(what: "pools")`: lightweight model pool health & Named Bots.
    async fn read_pools(&self) -> CallToolResult {
        let call = lineage::Call {
            tool: "tasks.read",
            args: vec![("what", "pools")],
        };
        let state = &self.state;
        let run_caller = super::run_tokens::run_caller(state, &self.session, &call).await;
        let own = match run_caller {
            Some(_) => None,
            None => lineage::own_task(state, &self.session, &call, None).await,
        };
        let asid = match (&run_caller, &own) {
            (None, None) => lineage::caller_asid(state, &self.session, &call).await,
            _ => None,
        };
        let standing = admission::standing(
            state,
            run_caller.as_ref(),
            asid.as_deref(),
            own.as_ref().map(|t| t.0.as_str()),
        )
        .await;
        let run_id = standing.as_ref().map(|s| s.run_id());
        match admission::pools_overview_json(state, run_id).await {
            Ok(mut pools) => {
                redact_json_strings(&mut pools);
                ok(pools)
            }
            Err(error) => {
                tracing::warn!("pools overview failed: {error}");
                fail("internal", "The model pools could not be read.")
            }
        }
    }

    /// Resolve a task `id` that the caller is permitted to inspect via `tasks.read`:
    /// tasks created by the caller, or tasks belonging to the same Shepherd
    /// orchestration run (such as `RunVerify` command tasks `t_xxx` opened as
    /// the run owner device so both the Lead and the verified Bot can read
    /// failure output).
    async fn readable_task(&self, id: &TaskId) -> Result<crate::tasks::domain::Task, TaskError> {
        match self.state.tasks.owned(&self.by(), id).await {
            Ok(task) => return Ok(task),
            Err(TaskError::NotYours) => {}
            Err(other) => return Err(other),
        }
        let task = self
            .state
            .tasks
            .task(id)
            .await?
            .ok_or(TaskError::NotFound)?;
        let Some(target_run_id) = self.state.tasks.run_of(id).await.ok().flatten() else {
            return Err(TaskError::NotYours);
        };
        if let super::tokens::TokenBinding::Run { ref run_id, .. } = self.session.binding {
            if *run_id == target_run_id {
                return Ok(task);
            }
        }
        let call = lineage::Call {
            tool: "tasks.read",
            args: vec![("task_id", &id.0)],
        };
        let run_caller = super::run_tokens::run_caller(&self.state, &self.session, &call).await;
        let own = match run_caller {
            Some(_) => None,
            None => lineage::own_task(&self.state, &self.session, &call, None).await,
        };
        if let Some(ref own_id) = own {
            if self
                .state
                .tasks
                .run_of(own_id)
                .await
                .ok()
                .flatten()
                .as_deref()
                == Some(target_run_id.as_str())
            {
                return Ok(task);
            }
        }
        let asid = match (&run_caller, &own) {
            (None, None) => lineage::caller_asid(&self.state, &self.session, &call).await,
            _ => None,
        };
        if let Some(standing) = admission::standing(
            &self.state,
            run_caller.as_ref(),
            asid.as_deref(),
            own.as_ref().map(|t| t.0.as_str()),
        )
        .await
        {
            if standing.run_id() == target_run_id {
                return Ok(task);
            }
        }
        if task.kind == crate::tasks::domain::TaskKind::Command
            && matches!(
                self.session.binding,
                super::tokens::TokenBinding::Runtime { .. }
                    | super::tokens::TokenBinding::Agent { .. }
            )
        {
            return Ok(task);
        }
        Err(TaskError::NotYours)
    }

    /// When a parent or Shepherd Lead reads a settled child task via `tasks.read`,
    /// mark both `task_notices` (`told_task`) and Shepherd's `gates.notes` (`Heard`)
    /// so already-inspected Bot results are not re-delivered or re-listed as unread.
    async fn acknowledge_read_child(&self, observed: &crate::tasks::domain::Task) {
        if !crate::tasks::domain::REPORTED_STATES.contains(&observed.state) {
            return;
        }
        let state = &self.state;
        let call = lineage::Call {
            tool: "tasks.read",
            args: vec![("task_id", &observed.id.0)],
        };
        let caller_target = lineage::caller_session(state, &self.session, &call).await;
        if let Some(target) = state.tasks.notice_of(&observed.id).await {
            if caller_target.as_ref() == Some(&target) {
                state.tasks.told_task(observed).await;
            }
        }
        let view = state.tasks.present(observed).await;
        if is_run_lead(&self.session) {
            state.tasks.told_task(observed).await;
            crate::orchestration::kernel::feed::heard_by_lead_read(state, &view).await;
            return;
        }
        crate::orchestration::kernel::feed::waited(state, &self.by(), &view).await;
        if let Some(crate::tasks::domain::NoticeTarget::Session { ref asid, .. }) = caller_target {
            if let Some(run_id) = state.tasks.run_of(&observed.id).await.ok().flatten() {
                if let Ok(Some(run)) = crate::orchestration::store::read(&state.db, run_id).await {
                    if let Some(lead_tid) =
                        run.state.lead_task_id.as_deref().or(run.task_id.as_deref())
                    {
                        if let Ok(Some(lead_task)) =
                            state.tasks.task(&TaskId(lead_tid.to_owned())).await
                        {
                            if matches!(
                                &lead_task.binding,
                                crate::tasks::domain::TaskBinding::AgentSession { asid: lead_asid, .. }
                                    if lead_asid == asid
                            ) {
                                state.tasks.told_task(observed).await;
                                crate::orchestration::kernel::feed::heard_by_lead_read(
                                    state, &view,
                                )
                                .await;
                            }
                        }
                    }
                }
            }
        }
    }

    /// `tasks.read(what: "run" | "run_changes")`: compact run dashboard or full handover diff.
    async fn read_run(&self, include_changes: bool) -> CallToolResult {
        let what_arg = if include_changes {
            "run_changes"
        } else {
            "run"
        };
        let call = lineage::Call {
            tool: "tasks.read",
            args: vec![("what", what_arg)],
        };
        let state = &self.state;
        let run_caller = super::run_tokens::run_caller(state, &self.session, &call).await;
        let own = match run_caller {
            Some(_) => None,
            None => lineage::own_task(state, &self.session, &call, None).await,
        };
        let asid = match (&run_caller, &own) {
            (None, None) => lineage::caller_asid(state, &self.session, &call).await,
            _ => None,
        };
        let standing = admission::standing(
            state,
            run_caller.as_ref(),
            asid.as_deref(),
            own.as_ref().map(|t| t.0.as_str()),
        )
        .await;
        let Some(standing) = standing else {
            return fail(
                "no_run",
                "This session works in no orchestration run; what: \"run\" has nothing to show.",
            );
        };
        if include_changes {
            return match crate::orchestration::handoff::run_summary(state, standing.run_id()).await
            {
                Ok(summary) => ok(json!({ "run_id": standing.run_id(), "summary": summary })),
                Err(error) => {
                    tracing::warn!(run = standing.run_id(), "run summary failed: {error}");
                    fail("internal", "The run summary could not be read.")
                }
            };
        }
        match admission::run_overview_json(state, standing.run_id()).await {
            Ok(mut overview) => {
                redact_json_strings(&mut overview);
                ok(overview)
            }
            Err(error) => {
                tracing::warn!(run = standing.run_id(), "run overview failed: {error}");
                fail("internal", "The run overview could not be read.")
            }
        }
    }

    /// A delegation admitted to run `run_id` from its Lead's session `asid`
    /// that names neither a parent nor where to tell the end: the session
    /// still holds the credential it had before this run took it over (an
    /// earlier run's Lead keeps it until its next load). It is the run's
    /// Lead, as in the run's first prompt: the child's parent is the run's
    /// Lead task, and its end is told to that session.
    async fn as_run_lead(
        &self,
        run_id: Option<&str>,
        asid: Option<&str>,
        by: &mut crate::tasks::domain::Requested,
        caller: &mut Option<crate::tasks::domain::NoticeTarget>,
    ) {
        let (Some(run_id), Some(asid)) = (run_id, asid) else {
            return;
        };
        if by.parent.is_some() {
            return;
        }
        let Some((lead, agent_id)) = admission::lead_in_session(&self.state, run_id, asid).await
        else {
            return;
        };
        let target = crate::tasks::domain::NoticeTarget::Session {
            agent_id,
            asid: asid.to_owned(),
        };
        if caller.as_ref().is_some_and(|existing| existing != &target) {
            return;
        }
        by.parent = Some(lead);
        *caller = Some(target);
    }

    /// File the new task `id` under run `run_id`. The task has started by
    /// now, so a failure here is logged, not answered.
    async fn file_under_run(&self, id: &TaskId, run_id: Option<&str>) {
        if let Some(run_id) = run_id {
            if let Err(error) = self.state.tasks.assign_run(id, run_id).await {
                tracing::warn!(task = %id.0, "could not file a delegation under its run: {error}");
            }
        }
    }

    #[tool(
        name = "fleet.list",
        description = "List this computer and linked computers with OS, reachability, and load.",
        annotations(title = "List computers", read_only_hint = true)
    )]
    async fn fleet_list(&self) -> Result<CallToolResult, ErrorData> {
        let machines = self.state.fleet.list(&self.state).await;
        Ok(ok(json!({ "machines": machines })))
    }

    #[tool(
        name = "fleet.describe",
        description = "Inspect a computer's agents, models, live quota health, toolchains, and peers (omit machine for self + peer summaries).",
        annotations(
            title = "Describe computer",
            read_only_hint = true,
            open_world_hint = true
        )
    )]
    async fn fleet_describe(
        &self,
        Parameters(args): Parameters<DescribeArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let fleet = &self.state.fleet;
        Ok(
            match fleet.describe(&self.state, args.machine.as_deref()).await {
                Ok(manifest) => ok(manifest),
                Err(DescribeError::Unknown(known)) => fail(
                    "machine_unknown",
                    &format!(
                        "Unknown machine. Known: self{}.",
                        known
                            .iter()
                            .map(|name| format!(", {name}"))
                            .collect::<String>()
                    ),
                ),
                Err(DescribeError::Unreachable(name)) => fail(
                    "machine_unreachable",
                    &format!("{name} cannot be reached right now."),
                ),
                Err(DescribeError::NoManifest(name)) => fail(
                    "manifest_unavailable",
                    &format!("{name} answers but did not say what it offers."),
                ),
                Err(DescribeError::Unauthorized(name)) => fail(
                    "unauthorized",
                    &format!("{name} no longer accepts this computer; link again from your phone."),
                ),
            },
        )
    }

    #[tool(
        name = "files.present",
        description = "Present a file on this computer or a linked machine for preview/download in Muqun Desktop/App. Raster images (PNG/JPEG/WebP/GIF up to 3 MiB) also attach an inline MCP image block so the calling agent can inspect screenshots directly without transferring them.",
        annotations(title = "Present file", read_only_hint = true, open_world_hint = false)
    )]
    async fn present_file(
        &self,
        Parameters(args): Parameters<PresentFileArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        const MAX_INLINE_AGENT_IMAGE_BYTES: usize = 3 * 1024 * 1024;
        fn inline_vision_mime(file: &Value) -> Option<&str> {
            let mime = file.get("mime").and_then(Value::as_str)?;
            matches!(
                mime,
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            )
            .then_some(mime)
        }

        let config = &self.state.config;
        if is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &self.state.peers.selectors(),
        ) {
            return Ok(match super::files::present(&self.state, args.path).await {
                Ok(value) => {
                    let inline_img = value.pointer("/files/0").and_then(|file| {
                        let mime = inline_vision_mime(file)?.to_owned();
                        let size = file.get("size").and_then(Value::as_u64)?;
                        if size == 0 || size > MAX_INLINE_AGENT_IMAGE_BYTES as u64 {
                            return None;
                        }
                        let path = file.get("path").and_then(Value::as_str)?;
                        let bytes = std::fs::read(path).ok()?;
                        if bytes.len() > MAX_INLINE_AGENT_IMAGE_BYTES {
                            return None;
                        }
                        use base64::Engine as _;
                        Some((
                            base64::engine::general_purpose::STANDARD.encode(&bytes),
                            mime,
                        ))
                    });
                    let mut res = ok(value);
                    if let Some((b64, mime)) = inline_img {
                        res.content.push(ContentBlock::image(b64, mime));
                    }
                    res
                }
                Err(_) => fail(
                    "file_unavailable",
                    "File unavailable; check this computer’s file permissions and the path",
                ),
            });
        }
        let machine = args.machine.as_deref().unwrap_or_default();
        let call = lineage::Call {
            tool: "files.present",
            args: vec![("path", &args.path), ("machine", machine)],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let client = match crate::fleet::peer_client::PeerClient::for_peer(&peer) {
            Ok(client) => client,
            Err(_) => return Ok(fail("unavailable", "Computer is unavailable")),
        };
        Ok(
            match client
                .json(
                    reqwest::Method::POST,
                    "/api/mcp/files/present",
                    Some(&json!({"path": args.path})),
                )
                .await
            {
                Ok(value) if value["server_id"].as_str() == Some(peer.server_id.as_str()) => {
                    let inline_meta = value.pointer("/files/0").and_then(|file| {
                        let mime = inline_vision_mime(file)?.to_owned();
                        let size = file.get("size").and_then(Value::as_u64)?;
                        let id = file
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty() && !id.contains('/'))?
                            .to_owned();
                        (size > 0 && size <= MAX_INLINE_AGENT_IMAGE_BYTES as u64)
                            .then_some((id, mime))
                    });
                    let mut res = ok(value);
                    if let Some((asset_id, mime)) = inline_meta {
                        if let Ok((bytes, _)) = client
                            .get_bytes(
                                &format!("/api/assets/{asset_id}/content"),
                                MAX_INLINE_AGENT_IMAGE_BYTES,
                            )
                            .await
                        {
                            use base64::Engine as _;
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            res.content.push(ContentBlock::image(b64, mime));
                        }
                    }
                    res
                }
                Ok(_) => fail("identity_mismatch", "Computer identity did not match"),
                Err(_) => fail(
                    "unavailable",
                    "File unavailable; check the computer connection, permissions and Gateway version",
                ),
            },
        )
    }

    #[tool(
        name = "files.transfer",
        description = "Transfer a file between this computer and a linked machine over Muqun's encrypted peer transport with chunked resumable upload/download and SHA-256 verification (no SSH required).",
        annotations(
            title = "Transfer file",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn files_transfer(
        &self,
        Parameters(args): Parameters<TransferFileArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let direction = match super::transfer::Direction::parse(&args.direction) {
            Ok(dir) => dir,
            Err(err) => return Ok(fail(&err.code, &err.message)),
        };
        let machine = args.machine.trim();
        let config = &self.state.config;
        if machine.is_empty()
            || is_self(
                Some(machine),
                &config.server_id,
                &config.label,
                &self.state.peers.selectors(),
            )
        {
            return Ok(invalid(
                "machine must name a linked computer, not this computer",
            ));
        }
        let call = lineage::Call {
            tool: "files.transfer",
            args: vec![
                ("direction", &args.direction),
                ("machine", machine),
                ("local_path", &args.local_path),
                ("remote_path", &args.remote_path),
            ],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let request = super::transfer::TransferRequest {
            direction,
            local_path: args.local_path,
            remote_path: args.remote_path,
            overwrite: args.overwrite.unwrap_or(false),
            resume: args.resume.unwrap_or(true),
        };
        Ok(match super::transfer::transfer_file(&peer, request).await {
            Ok(outcome) => ok(serde_json::to_value(outcome).unwrap_or_else(|_| json!({}))),
            Err(err) => fail(&err.code, &err.message),
        })
    }

    #[tool(
        name = "git.sync",
        description = "Sync Git commits (via incremental git bundle) and optional uncommitted diffs between this computer and a linked machine over Muqun's encrypted peer transport (no SSH required).",
        annotations(
            title = "Sync Git",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn git_sync(
        &self,
        Parameters(args): Parameters<GitSyncArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let direction = match super::transfer::Direction::parse(&args.direction) {
            Ok(dir) => dir,
            Err(err) => return Ok(fail(&err.code, &err.message)),
        };
        let machine = args.machine.trim();
        let config = &self.state.config;
        if machine.is_empty()
            || is_self(
                Some(machine),
                &config.server_id,
                &config.label,
                &self.state.peers.selectors(),
            )
        {
            return Ok(invalid(
                "machine must name a linked computer, not this computer",
            ));
        }
        let call = lineage::Call {
            tool: "git.sync",
            args: vec![
                ("direction", &args.direction),
                ("machine", machine),
                ("local_cwd", &args.local_cwd),
                ("remote_cwd", &args.remote_cwd),
            ],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let request = super::transfer::GitSyncRequest {
            direction,
            local_cwd: args.local_cwd,
            remote_cwd: args.remote_cwd,
            include_uncommitted: args.include_uncommitted.unwrap_or(true),
            allow_dirty_target: args.allow_dirty_target.unwrap_or(false),
        };
        Ok(match super::transfer::git_sync(&peer, request).await {
            Ok(outcome) => ok(serde_json::to_value(outcome).unwrap_or_else(|_| json!({}))),
            Err(err) => fail(&err.code, &err.message),
        })
    }

    #[tool(
        name = "exec.run",
        description = "Run a shell command in a Terminal on this computer or a linked one. Returns its exit code and output within timeout_s (<=45s), else a task_id while it keeps running. Output keeps only the last 8 KiB in Gateway memory (stdout_tail) and writes no task_id log file on disk; redirect verbose commands to your own file when full output is needed. Use it, with name and ready, for anything that must keep running (dev server, watcher, daemon, long build): a Terminal survives a Muqun Gateway restart, while what you start in the background with your own shell tool is stopped then. Prefer this over SSH or tasks.delegate for commands and scripts.",
        annotations(
            title = "Run command",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn exec_run(
        &self,
        Parameters(args): Parameters<ExecRunArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (command, cwd) = (args.command.clone(), args.cwd.clone());
        if args
            .name
            .as_deref()
            .is_some_and(|name| !valid_command_name(name))
        {
            return Ok(invalid(
                "name must be 1-64 letters, digits, '.', '_' or '-'",
            ));
        }
        if args
            .ready
            .as_deref()
            .is_some_and(|ready| ready.is_empty() || ready.len() > MAX_READY_BYTES)
        {
            return Ok(invalid("ready must be non-empty text of at most 256 bytes"));
        }
        if let Some(name) = args.name.as_deref() {
            match self
                .state
                .tasks
                .named_commands(&self.by(), Some(name))
                .await
            {
                Ok(found) => {
                    if let Some(running) = found.first().filter(|task| !task.state.is_terminal()) {
                        return Ok(CallToolResult::structured_error(json!({
                            "error": "name_in_use",
                            "message": format!(
                                "A command named {name} is still running. Read its output with tasks.wait(name), or stop it with tasks.cancel(name) before starting it again."
                            ),
                            "task_id": running.id.0,
                        })));
                    }
                }
                Err(error) => return Ok(task_error(TaskError::from(error))),
            }
        }
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        if !is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &peers,
        ) {
            return self.exec_run_on(args).await;
        }
        let requested_name = args.name.clone();
        let requested_ready = args.ready.clone();
        // Named background/resident commands default to auto-recovering across
        // Gateway or host restarts unless explicitly opted out (`restart_on_boot: false`).
        let restart_on_boot = args.restart_on_boot.unwrap_or(requested_name.is_some());
        let request = match args.request() {
            Ok(request) => request,
            Err(refused) => return Ok(refused),
        };
        let call = lineage::Call {
            tool: "exec.run",
            args: vec![("command", &command), ("cwd", &cwd)],
        };
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let by = lineage::requested(&self.state, &self.session, &call).await;
        let by_principal = by.by.clone();
        let run_caller = super::run_tokens::run_caller(&self.state, &self.session, &call).await;
        let standing = admission::standing(
            &self.state,
            run_caller.as_ref(),
            None,
            by.parent.as_ref().map(|t| t.0.as_str()),
        )
        .await;
        let run = self.state.tasks.run(&self.state, by, request).await;
        if let Ok(ref handle) = run {
            let id = handle.task.id.clone();
            if let Some(ref standing) = standing {
                if let Err(error) = self.state.tasks.assign_run(&id, standing.run_id()).await {
                    tracing::warn!(task = %id.0, "could not file a command under its run: {error}");
                }
            }
            if let Some(ref name) = requested_name {
                if !handle.task.state.is_terminal() {
                    if let Some(ref caller) = caller {
                        self.state.tasks.notify(&id, caller).await;
                    }
                }
                let keep = restart_on_boot && !handle.task.state.is_terminal();
                self.state
                    .tasks
                    .record_resident_command(
                        &by_principal,
                        name,
                        &command,
                        &cwd,
                        None,
                        requested_ready.as_deref(),
                        standing.as_ref().map(|s| s.run_id()),
                        keep,
                        &id,
                    )
                    .await;
            }
        }
        reply(run.map(|handle| {
            let mut result = command_result(handle);
            super::files::attach_output(&mut result, &config.server_id, &config.label, true);
            result
        }))
    }

    /// `exec.run` with `machine`: a command task on that computer, mirrored
    /// here; its exit code and output tail come back when it ends within the
    /// wait, else a handle for `tasks.wait`, and the caller is told when it
    /// ends.
    async fn exec_run_on(&self, args: ExecRunArgs) -> Result<CallToolResult, ErrorData> {
        if args.command.trim().is_empty() || args.command.len() > MAX_COMMAND_BYTES {
            return Ok(invalid("command must be non-empty and at most 16 KiB"));
        }
        if args.cwd.is_empty() || args.cwd.len() > 4096 {
            return Ok(invalid("cwd must be a directory path"));
        }
        let requested_name = args.name.clone();
        let requested_ready = args.ready.is_some();
        let machine = args.machine.clone().unwrap_or_default();
        let call = lineage::Call {
            tool: "exec.run",
            args: vec![
                ("command", &args.command),
                ("cwd", &args.cwd),
                ("machine", &machine),
            ],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let run = self
            .state
            .tasks
            .run_on(
                &self.state,
                by,
                &machine,
                args.command,
                Some(args.cwd),
                wait_slice(args.timeout_s),
                args.name,
                args.ready,
                None,
            )
            .await;
        let run = match run {
            Ok(run) => run,
            Err(error) => return Ok(task_error(error)),
        };
        let id = TaskId(run.task.task_id.clone());
        if !run.task.state.is_terminal() {
            if let Some(caller) = caller {
                self.state.tasks.notify(&id, &caller).await;
            }
        }
        let machine = match &run.task.binding {
            TaskBinding::Peer { peer_name, .. } => peer_name.clone(),
            _ => machine,
        };
        let server_id = match &run.task.binding {
            TaskBinding::Peer { peer_server_id, .. } => peer_server_id.as_str(),
            _ => "",
        };
        let remote_task_id = match &run.task.binding {
            TaskBinding::Peer { remote_task_id, .. } if !remote_task_id.is_empty() => {
                Some(remote_task_id.as_str())
            }
            _ => None,
        };
        let cleaned_tail = run.stdout_tail.as_deref().map(|raw| {
            if let Some(rtid) = remote_task_id {
                let marker = format!(" {rtid}");
                if let Some(pos) = raw.find(&marker) {
                    if let Some((_, after)) = raw[pos + marker.len()..].split_once('\n') {
                        return after;
                    }
                }
            }
            raw
        });
        let reduced = cleaned_tail
            .map(|raw| super::reducer::reduce_command_output(raw, run.exit_code, 10 * 1024));
        let stdout_tail = reduced.as_ref().map(|r| r.stdout_tail.as_str());
        let mut result = json!({
            "task_id": run.task.task_id, "state":run.task.state,
            "exit_code":run.exit_code, "stdout_tail":stdout_tail, "machine":machine,
        });
        if let Some(name) = run.task.label.as_ref().or(requested_name.as_ref()) {
            result["name"] = json!(name);
            result["ready"] = json!(run.ready);
        } else if requested_ready {
            result["ready"] = json!(run.ready);
        }
        if let Some(ref reduced) = reduced {
            if !reduced.key_errors.is_empty() {
                result["key_errors"] = json!(reduced.key_errors);
            }
            if reduced.omitted_lines > 0 {
                result["omitted_lines"] = json!(reduced.omitted_lines);
                result["original_bytes"] = json!(reduced.original_bytes);
            }
            if reduced.redacted {
                result["redacted"] = json!(true);
            }
        }
        super::files::attach_output(&mut result, server_id, &machine, false);
        Ok(ok(result))
    }

    #[tool(
        name = "tasks.delegate",
        description = "Delegate a goal to a coding agent session on this computer or a linked machine (supports reuse_task_id for warm local sessions and barrier_group for coalesced parallel results). Returns task_id; end your turn for long jobs. A session on a linked computer can only read and complete its own task there: it cannot run commands or hand work on through Muqun.",
        annotations(
            title = "Delegate task",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn tasks_delegate(
        &self,
        Parameters(mut args): Parameters<DelegateArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let spec = match args.spec() {
            Ok(spec) => spec,
            Err(refused) => return Ok(refused),
        };
        let idem_ref = match parse_idempotency_key(args.idempotency_key.as_deref()) {
            Ok(Some(key)) => Some(format!("idem:{key}")),
            Ok(None) => None,
            Err(refused) => return Ok(refused),
        };
        let auto_ref = if idem_ref.is_none() {
            let verify_key = spec.verify.join("\n");
            Some(auto_idempotency_fingerprint(&[
                "delegate",
                args.goal.trim(),
                args.cwd.as_deref().unwrap_or("").trim(),
                args.agent_id.as_deref().unwrap_or("").trim(),
                args.bot.as_deref().unwrap_or("").trim(),
                args.reuse_task_id.as_deref().unwrap_or("").trim(),
                args.machine.as_deref().unwrap_or("").trim(),
                args.model.as_deref().unwrap_or("").trim(),
                args.variant.as_deref().unwrap_or("").trim(),
                &verify_key,
            ]))
        } else {
            None
        };
        if let Some(ref client_ref) = idem_ref {
            if let Ok(Some(existing)) = self
                .state
                .tasks
                .find_idempotent_delegation(&self.by(), client_ref)
                .await
            {
                let mut body = json!(existing);
                compact_mcp_goal(&mut body);
                body["deduplicated"] = json!(true);
                return Ok(ok(body));
            }
        } else if let Some(ref auto_client_ref) = auto_ref {
            if let Ok(Some(existing)) = self
                .state
                .tasks
                .find_auto_delegation(&self.by(), auto_client_ref, 90_000)
                .await
            {
                let mut body = json!(existing);
                compact_mcp_goal(&mut body);
                body["deduplicated"] = json!(true);
                return Ok(ok(body));
            }
        }
        let requested_agent = args
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let requested_model = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let goal = args.goal.clone();
        let named_bot = args
            .bot
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let machine = args.machine.clone();
        let reuse_task_id = args
            .reuse_task_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let barrier_group = match args.barrier_group.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if !crate::tasks::domain::valid_barrier_group(trimmed) {
                    return Ok(invalid(
                        "barrier_group must be non-empty, at most 128 bytes, and contain no control characters",
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        let mut request = match args.request(&config.server_id, &config.label, &peers) {
            Ok(request) => request,
            Err(refused) => return Ok(refused),
        };
        request.client_ref = idem_ref.or(auto_ref);
        let mut call = lineage::Call {
            tool: "tasks.delegate",
            args: vec![("goal", &goal)],
        };
        let remote = !is_self(machine.as_deref(), &config.server_id, &config.label, &peers);
        let by = if remote {
            if let Some(machine) = machine.as_deref() {
                call.args.push(("machine", machine));
            }
            match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
                Ok(by) => by,
                Err(error) => return Ok(task_error(error)),
            }
        } else {
            lineage::requested(&self.state, &self.session, &call).await
        };
        let mut by = by;
        let mut caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let caller_parent_asid = match &caller {
            Some(crate::tasks::domain::NoticeTarget::Session { asid, .. }) => Some(asid.clone()),
            _ => lineage::caller_asid(&self.state, &self.session, &call).await,
        };
        let run_caller = super::run_tokens::run_caller(&self.state, &self.session, &call).await;
        let parent_task_id = by.parent.as_ref().map(|t| t.0.clone());
        let mut created_worktree: Option<crate::orchestration::kernel::types::WorktreeRef> = None;
        if spec.isolation == Isolation::Worktree {
            if remote {
                return Ok(invalid(
                    "isolation \"worktree\" is only supported on this computer; for a linked computer, create a worktree there with exec.run and pass its directory via cwd",
                ));
            }
            if reuse_task_id.is_some() || named_bot.is_some() {
                return Ok(invalid(
                    "isolation \"worktree\" creates a fresh isolated checkout and cannot be combined with reuse_task_id or bot",
                ));
            }
            let mut base_cwd = request.cwd.clone();
            if base_cwd.is_none() {
                if let Some(ref pid) = by.parent {
                    base_cwd = self
                        .state
                        .tasks
                        .task(pid)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|t| t.cwd);
                }
            }
            if base_cwd.is_none() {
                if let Some(ref pasid) = caller_parent_asid {
                    if let Ok(mgr) = self
                        .state
                        .agent_runtime
                        .request_manager_for_session(pasid)
                        .await
                    {
                        base_cwd = mgr
                            .sessions()
                            .get_session(pasid)
                            .await
                            .ok()
                            .and_then(|s| s.directory);
                    }
                }
            }
            let Some(base_cwd) = base_cwd.filter(|c| !c.trim().is_empty()) else {
                return Ok(invalid(
                    "cwd (inside a Git repository) is required for isolation \"worktree\"",
                ));
            };
            match crate::orchestration::workspace::prepare_delegation_worktree(
                std::path::Path::new(&base_cwd),
                &goal,
            )
            .await
            {
                Ok((wt, eff_cwd)) => {
                    request.cwd = Some(eff_cwd.to_string_lossy().into_owned());
                    created_worktree = Some(wt);
                }
                Err(err) => return Ok(invalid(&err.to_string())),
            }
        }
        if let Some(ref caller_asid) = caller_parent_asid {
            if let Err(why) = self
                .state
                .tasks
                .check_session_notice_chain(
                    caller_asid,
                    None,
                    &[],
                    crate::tasks::service::MAX_LOCAL_DELEGATION_DEPTH,
                )
                .await
            {
                return Ok(fail("delegation_loop", why));
            }
        }
        let (view, run_id) = if let Some(bot_query) = named_bot {
            let run_id = match admission::admit_named_bot(
                &self.state,
                run_caller.as_ref(),
                caller_parent_asid.as_deref(),
                parent_task_id.as_deref(),
            )
            .await
            {
                Ok(run_id) => run_id,
                Err(refusal) => return Ok(admission_refusal(&refusal)),
            };
            let auto_approve = crate::orchestration::bot_auto_approve(&self.state);
            let (bot, existing_asid, extra_role) =
                match crate::orchestration::bots::runtime::prepare_mcp_delegation(
                    &self.state,
                    &bot_query,
                    request.cwd.as_deref(),
                    auto_approve,
                )
                .await
                {
                    Ok(prepared) => prepared,
                    Err(msg) => return Ok(invalid(&msg)),
                };
            if let Some(ref caller_asid) = caller_parent_asid {
                if let Err(why) = self
                    .state
                    .tasks
                    .check_session_notice_chain(
                        caller_asid,
                        existing_asid.as_deref(),
                        &bot.backing_asids,
                        crate::tasks::service::MAX_LOCAL_DELEGATION_DEPTH,
                    )
                    .await
                {
                    return Ok(fail("delegation_loop", why));
                }
            }
            request.agent_id = Some(bot.spec.agent.clone());
            request.model = bot.spec.model.clone();
            request.variant = bot.spec.variant.clone();
            request.machine = bot.spec.machine.clone();
            request.label = Some(format!(
                "@{}: {}",
                bot.name,
                crate::orchestration::concise_excerpt(&goal, 96)
            ));
            self.as_run_lead(
                run_id.as_deref(),
                caller_parent_asid.as_deref(),
                &mut by,
                &mut caller,
            )
            .await;
            request.spec = run_id
                .is_some()
                .then(|| spec.clone())
                .filter(|spec| *spec != WorkSpec::default());
            let request_cwd = request.cwd.clone();
            let local_bot = crate::fleet::manifest::is_self(
                bot.spec.machine.as_deref(),
                &self.state.config.server_id,
                &self.state.config.label,
                &self.state.peers.selectors(),
            );
            let agent = request.agent_id.clone();
            let seat = bot_seat(run_id.as_deref());
            if let Some(ref asid) = existing_asid {
                self.state
                    .tasks
                    .settle_prior_idle_tasks_for_new_caller(&self.state, asid, caller.as_ref())
                    .await;
            }
            match self
                .state
                .tasks
                .delegate_with(
                    &self.state,
                    by,
                    request,
                    existing_asid.as_deref(),
                    None,
                    auto_approve,
                    extra_role.as_deref(),
                    seat.as_ref(),
                )
                .await
            {
                Ok(view) => {
                    if let (Some(ref asid), true) = (&existing_asid, extra_role.is_some()) {
                        let _ = crate::orchestration::bots::store::mark_role_delivered(
                            &self.state.db,
                            &bot.id,
                            &bot.spec.agent,
                            asid,
                            bot.rev,
                        )
                        .await;
                    } else if existing_asid.is_none() && local_bot {
                        if let crate::tasks::domain::TaskBinding::AgentSession {
                            ref agent_id,
                            ref asid,
                        } = view.binding
                        {
                            if let Ok(Some(updated)) =
                                crate::orchestration::bots::store::record_bot_session(
                                    &self.state.db,
                                    &bot.id,
                                    agent_id,
                                    asid,
                                    request_cwd.as_deref().unwrap_or(""),
                                    if extra_role.is_some() { bot.rev } else { 0 },
                                )
                                .await
                            {
                                let _ = self.state.orchestration_events.send(
                                    crate::orchestration::events::OrchestrationEvent::Bots(
                                        crate::orchestration::bots::BotsChange::Upsert(Box::new(
                                            updated,
                                        )),
                                    ),
                                );
                            }
                        }
                    }
                    (view, run_id)
                }
                Err(error) => return Ok(delegate_error(agent.as_deref(), error)),
            }
        } else if let Some(reuse_id) = reuse_task_id {
            if remote {
                return Ok(invalid(
                    "reuse_task_id is only supported for sub-tasks on this computer",
                ));
            }
            let prev = match self.state.tasks.owned(&self.by(), &TaskId(reuse_id)).await {
                Ok(task) => task,
                Err(error) => return Ok(task_error(error)),
            };
            let TaskBinding::AgentSession { agent_id, asid } = prev.binding else {
                return Ok(invalid(
                    "reuse_task_id must refer to an agent session sub-task",
                ));
            };
            if let Some(ref caller_asid) = caller_parent_asid {
                if let Err(why) = self
                    .state
                    .tasks
                    .check_session_notice_chain(
                        caller_asid,
                        Some(&asid),
                        &[],
                        crate::tasks::service::MAX_LOCAL_DELEGATION_DEPTH,
                    )
                    .await
                {
                    return Ok(fail("delegation_loop", why));
                }
            }
            if let Err(msg) =
                wait_for_reusable_session_idle(&self.state, &agent_id, &asid, &prev.id.0).await
            {
                return Ok(invalid(&msg));
            }
            // What the warm session runs unless this request names another
            // model: the pool rule judges that, not only what was asked.
            let running = match self.state.agent_runtime.manager_for_agent(&agent_id).await {
                Some(manager) => manager
                    .sessions()
                    .get_session(&asid)
                    .await
                    .ok()
                    .and_then(|info| info.model),
                None => None,
            }
            .filter(|running| !running.model_id.trim().is_empty());
            match admission::continuation(&self.state, &prev.id, &agent_id, &asid, running.as_ref())
                .await
            {
                Ok(Some(selected)) if request.model.is_none() => {
                    request.model = selected.model;
                    if request.variant.is_none() {
                        request.variant = selected.variant;
                    }
                }
                Ok(_) => {}
                Err(error) => return Ok(task_error(error)),
            }
            // A value that cannot be read is never taken for an allowed one:
            // the probe carries one no pool entry matches.
            const UNREAD: &str = "\u{0}unread";
            let unread_model = request.model.is_none() && running.is_none();
            let running_variant = running
                .as_ref()
                .and_then(|running| running.variant.clone())
                .filter(|variant| !variant.trim().is_empty());
            let named_variant = request
                .variant
                .clone()
                .filter(|variant| !variant.trim().is_empty());
            let unread_variant = named_variant.is_none() && running_variant.is_none();
            if request.agent_id.is_none() {
                request.agent_id = Some(agent_id);
            }
            // Readable settings supply today's selection; legacy runs without
            // saved settings still have their actual session judged by admission.
            let model = match (&request.model, running) {
                (Some(model), _) => model.clone(),
                (None, Some(running)) if running.provider_id.is_empty() => running.model_id,
                (None, Some(running)) => format!("{}/{}", running.provider_id, running.model_id),
                (None, None) => UNREAD.to_owned(),
            };
            let variant = named_variant
                .or(running_variant)
                .unwrap_or_else(|| UNREAD.to_owned());
            let mut probe = DelegateRequest {
                goal: request.goal.clone(),
                agent_id: request.agent_id.clone(),
                model: Some(model),
                variant: Some(variant),
                machine: request.machine.clone(),
                ..Default::default()
            };
            let admitted = admission::admit(
                &self.state,
                run_caller.as_ref(),
                caller_parent_asid.as_deref(),
                parent_task_id.as_deref(),
                &mut probe,
                &spec,
                remote,
            )
            .await;
            let run_id = match admitted {
                Ok(run_id) => run_id,
                Err(admission::Refusal::Pool(admission::PoolRefusal { reason, text }))
                    if (reason == admission::PoolReason::Model && unread_model)
                        || (reason == admission::PoolReason::Variant && unread_variant) =>
                {
                    let what = if reason == admission::PoolReason::Model {
                        "model"
                    } else {
                        "variant"
                    };
                    return Ok(invalid(&format!(
                        "the {what} of the reused session could not be read, and {text}; \
                         name one of them as {what}, or delegate without reuse_task_id. \
                         Nothing was started."
                    )));
                }
                Err(admission::Refusal::Pool(admission::PoolRefusal {
                    reason: admission::PoolReason::Agent,
                    text,
                })) => {
                    match admission::admit_same_run_warm_reuse(
                        &self.state,
                        run_caller.as_ref(),
                        caller_parent_asid.as_deref(),
                        parent_task_id.as_deref(),
                        &prev.id,
                        request.agent_id.as_deref().unwrap_or(""),
                    )
                    .await
                    {
                        Some(same_run) => Some(same_run),
                        None => return Ok(admission_refusal(&text)),
                    }
                }
                Err(refusal) => return Ok(admission_refusal(&refusal.into_text())),
            };
            // Admission may canonicalize the provider to the current pool.
            // Apply that exact selection to the session, not just the probe.
            request.model = probe.model.filter(|value| value != UNREAD);
            request.variant = probe.variant.filter(|value| value != UNREAD);
            self.as_run_lead(
                run_id.as_deref(),
                caller_parent_asid.as_deref(),
                &mut by,
                &mut caller,
            )
            .await;
            // Only the run's Lead declares how a Bot's work is checked: the
            // spec is part of the task from its first write, which files it
            // under the run, and is kept only for a delegation admitted to one.
            request.spec = run_id
                .is_some()
                .then(|| spec.clone())
                .filter(|spec| *spec != WorkSpec::default());
            let agent = request.agent_id.clone();
            let auto_approve = crate::orchestration::bot_auto_approve(&self.state);
            let seat = bot_seat(run_id.as_deref());
            match self
                .state
                .tasks
                .delegate_with(
                    &self.state,
                    by,
                    request,
                    Some(&asid),
                    None,
                    auto_approve,
                    None,
                    seat.as_ref(),
                )
                .await
            {
                Ok(view) => {
                    if let Some(ref rid) = run_id {
                        let _ = crate::orchestration::kernel::submit(
                            &self.state,
                            rid,
                            crate::orchestration::kernel::types::Input::SkipItem {
                                task_id: prev.id.0.clone(),
                            },
                            None,
                        )
                        .await;
                    }
                    (view, run_id)
                }
                Err(error) => return Ok(delegate_error(agent.as_deref(), error)),
            }
        } else {
            let admitted = admission::admit_delegation(
                &self.state,
                run_caller.as_ref(),
                caller_parent_asid.as_deref(),
                parent_task_id.as_deref(),
                &mut request,
                &spec,
                remote,
            )
            .await;
            let run_id = match admitted {
                Ok(run_id) => run_id,
                Err(refusal) => {
                    if let Some(ref wt) = created_worktree {
                        let _ = crate::orchestration::workspace::remove(wt).await;
                    }
                    return Ok(admission_refusal(&refusal));
                }
            };
            self.as_run_lead(
                run_id.as_deref(),
                caller_parent_asid.as_deref(),
                &mut by,
                &mut caller,
            )
            .await;
            // Only the run's Lead declares how a Bot's work is checked: the
            // spec is part of the task from its first write, which files it
            // under the run, and is kept only for a delegation admitted to one.
            request.spec = run_id
                .is_some()
                .then(|| spec.clone())
                .filter(|spec| *spec != WorkSpec::default());
            let mut agent = request.agent_id.clone();
            let auto_approve = crate::orchestration::bot_auto_approve(&self.state);
            let seat = bot_seat(run_id.as_deref());
            let first_try = self
                .state
                .tasks
                .delegate_with(
                    &self.state,
                    by.clone(),
                    request.clone(),
                    None,
                    None,
                    auto_approve,
                    None,
                    seat.as_ref(),
                )
                .await;
            let final_try = match first_try {
                Ok(view) => Ok(view),
                Err(ref err @ (TaskError::UnknownModel(_) | TaskError::UnknownVariant { .. }))
                    if requested_model.is_none() =>
                {
                    let _ = err;
                    let failed_pair = (
                        request.agent_id.clone().unwrap_or_default(),
                        request.model.clone().unwrap_or_default(),
                        request.variant.clone().unwrap_or_default(),
                    );
                    let mut fallbacks = admission::fallback_pool_entries(
                        &self.state,
                        run_id.as_deref(),
                        caller_parent_asid.as_deref(),
                        parent_task_id.as_deref(),
                        requested_agent.as_deref(),
                        request.machine.as_deref(),
                        &spec,
                        remote,
                    )
                    .await;
                    if run_id.is_none() {
                        if let Some(ref fallback_agent) = request.agent_id {
                            fallbacks.push(crate::orchestration::ReviewerSpec {
                                agent: fallback_agent.clone(),
                                model: None,
                                variant: None,
                                machine: request.machine.clone(),
                            });
                        }
                    }
                    let mut last_err = first_try.unwrap_err();
                    let mut recovered = None;
                    for cand in fallbacks {
                        let cand_pair = (
                            cand.agent.clone(),
                            cand.model.clone().unwrap_or_default(),
                            cand.variant.clone().unwrap_or_default(),
                        );
                        if cand_pair == failed_pair {
                            continue;
                        }
                        let mut retry_req = request.clone();
                        retry_req.agent_id = Some(cand.agent.clone());
                        retry_req.model = cand.model.clone();
                        retry_req.variant = cand.variant.clone();
                        agent = retry_req.agent_id.clone();
                        match self
                            .state
                            .tasks
                            .delegate_with(
                                &self.state,
                                by.clone(),
                                retry_req,
                                None,
                                None,
                                auto_approve,
                                None,
                                seat.as_ref(),
                            )
                            .await
                        {
                            Ok(view) => {
                                recovered = Some(view);
                                break;
                            }
                            Err(
                                next_err @ (TaskError::UnknownModel(_)
                                | TaskError::UnknownVariant { .. }),
                            ) => {
                                last_err = next_err;
                            }
                            Err(other_err) => {
                                last_err = other_err;
                                break;
                            }
                        }
                    }
                    recovered.ok_or(last_err)
                }
                other => other,
            };
            match final_try {
                Ok(view) => (view, run_id),
                Err(error) => {
                    if let Some(ref wt) = created_worktree {
                        let _ = crate::orchestration::workspace::remove(wt).await;
                    }
                    return Ok(delegate_error(agent.as_deref(), error));
                }
            }
        };
        if let (
            Some(parent_asid),
            TaskBinding::AgentSession {
                agent_id: child_agent,
                asid: child_asid,
            },
        ) = (&caller_parent_asid, &view.binding)
        {
            if child_asid != parent_asid {
                let _ = crate::orchestration::record_session_parent(
                    &self.state.db,
                    child_asid.clone(),
                    parent_asid.clone(),
                    Some(view.task_id.clone()),
                    crate::tasks::domain::now_ms(),
                )
                .await;
                if let Some(child_mgr) = self
                    .state
                    .agent_runtime
                    .manager_for_agent(child_agent)
                    .await
                {
                    let _ = child_mgr
                        .mirror()
                        .merge_session_fields(
                            &crate::agents::domain::AgentSessionId(child_asid.clone()),
                            crate::agents::adapters::memory_mirror::SessionPatch {
                                parent_id: Some(parent_asid.clone()),
                                ..Default::default()
                            },
                        )
                        .await;
                }
            }
        }
        let id = TaskId(view.task_id.clone());
        self.file_under_run(&id, run_id.as_deref()).await;
        if let Some(caller) = caller {
            self.state
                .tasks
                .notify_with_barrier(&id, &caller, barrier_group.as_deref())
                .await;
        }
        if let (Some(parent), Ok(Some(child))) = (
            view.parent_task_id.as_ref(),
            self.state.tasks.task(&id).await,
        ) {
            let parent = TaskId(parent.clone());
            self.state.tasks.waits_on(&parent, &child).await;
        }
        let mut body = json!(view);
        compact_mcp_goal(&mut body);
        let eff_agent = match &view.binding {
            TaskBinding::AgentSession { agent_id, .. } => Some(agent_id.as_str()),
            TaskBinding::Peer { agent_id, .. } => agent_id.as_deref(),
            _ => None,
        };
        if let Some(eff_agent) = eff_agent {
            body["effective_agent"] = json!(eff_agent);
            if requested_agent
                .as_deref()
                .is_some_and(|req| !req.eq_ignore_ascii_case(eff_agent))
            {
                body["routed_differently"] = json!(true);
            }
        }
        if let Some(ref eff_model) = view.model {
            body["effective_model"] = json!(eff_model);
            if requested_model
                .as_deref()
                .is_some_and(|req| !req.eq_ignore_ascii_case(eff_model))
            {
                body["routed_differently"] = json!(true);
            }
        }
        let effective_task_cwd = self
            .state
            .tasks
            .task(&id)
            .await
            .ok()
            .flatten()
            .and_then(|t| t.cwd);
        if let Some(ref eff_cwd) = effective_task_cwd {
            body["effective_cwd"] = json!(eff_cwd);
            let active_siblings: Vec<String> = self
                .state
                .tasks
                .open_tasks(crate::tasks::domain::TaskFilter {
                    states: Some(vec![
                        crate::tasks::domain::TaskState::Queued,
                        crate::tasks::domain::TaskState::Dispatching,
                        crate::tasks::domain::TaskState::Working,
                        crate::tasks::domain::TaskState::Waiting,
                    ]),
                    limit: 50,
                    ..Default::default()
                })
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|t| {
                    t.kind == crate::tasks::domain::TaskKind::Delegation
                        && t.id != id
                        && view.parent_task_id.as_deref() != Some(t.id.0.as_str())
                        && t.cwd.as_deref() == Some(eff_cwd.as_str())
                })
                .map(|t| t.id.0)
                .collect();
            body["shared_cwd"] = json!(!active_siblings.is_empty());
            if !active_siblings.is_empty() {
                body["shared_cwd_with"] = json!(active_siblings);
            }
        }
        if let Some(wt) = created_worktree {
            body["worktree"] = json!({
                "dir": wt.dir,
                "branch": wt.branch,
                "base": wt.base,
            });
        }
        if let Some(ref declared_scope) = spec.scope {
            let parent_ref = view.parent_task_id.as_deref().map(|p| TaskId(p.to_owned()));
            let task_cwd = self
                .state
                .tasks
                .task(&id)
                .await
                .ok()
                .flatten()
                .and_then(|t| t.cwd);
            let warnings = self
                .state
                .tasks
                .overlapping_scope_warnings(
                    &id,
                    run_id.as_deref(),
                    parent_ref.as_ref(),
                    task_cwd.as_deref(),
                    declared_scope,
                )
                .await;
            if !warnings.is_empty() {
                body["scope_warnings"] = json!(warnings);
            }
        }
        if let Some(ref p_asid) = caller_parent_asid {
            body["parent_asid"] = json!(p_asid);
        }
        if let Some(group) = barrier_group {
            body["barrier_group"] = json!(group);
        }
        // The create went out and got no answer: whether it started is unknown.
        if let TaskBinding::Peer {
            remote_task_id,
            peer_name,
            ..
        } = &view.binding
        {
            if remote_task_id.is_empty() {
                body["note"] = json!(format!(
                    "Unknown: {peer_name} did not answer in time, so the task may have started there. \
                     Wait on this task_id: it follows that task once {peer_name} answers, or fails if it never started. \
                     Do not delegate it again."
                ));
            }
        }
        Ok(ok(body))
    }

    #[tool(
        name = "tasks.send",
        description = "Send a message to a delegated Bot session by task_id (mid-turn update, answer to a waiting task, or follow-up to resume an idle_unconfirmed/done warm session). Returns delivery_state (\"steered_active_turn\", \"queued_after_turn\", or \"started_new_turn\"); starting a new turn clears the previous round's summary and result. Works across local and linked computers.",
        annotations(
            title = "Send to task",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn tasks_send(
        &self,
        Parameters(args): Parameters<SendArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let tid = args.task_id.trim();
        if tid.is_empty() {
            return Ok(invalid("task_id must not be empty"));
        }
        let idem_key = match parse_idempotency_key(args.idempotency_key.as_deref()) {
            Ok(key) => key.map(|k| format!("idem:{k}")),
            Err(refused) => return Ok(refused),
        };
        let auto_key = if idem_key.is_none() {
            Some(auto_idempotency_fingerprint(&[
                "send",
                tid,
                args.delivery.as_deref().unwrap_or("").trim(),
                args.message.trim(),
            ]))
        } else {
            None
        };
        if let Some(ref key) = idem_key {
            if let Some((cached_view, cached_delivery)) =
                self.state.tasks.find_send_receipt(&self.by(), tid, key)
            {
                let mut body = json!(cached_view);
                compact_mcp_goal(&mut body);
                body["delivery_state"] = json!(cached_delivery);
                body["deduplicated"] = json!(true);
                return Ok(ok(body));
            }
        } else if let Some(ref key) = auto_key {
            if let Some((cached_view, cached_delivery)) = self
                .state
                .tasks
                .find_auto_send_receipt(&self.by(), tid, key, 90_000)
                .await
            {
                let mut body = json!(cached_view);
                compact_mcp_goal(&mut body);
                body["delivery_state"] = json!(cached_delivery);
                body["deduplicated"] = json!(true);
                return Ok(ok(body));
            }
        }
        let barrier_group = match args.barrier_group.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if !crate::tasks::domain::valid_barrier_group(trimmed) {
                    return Ok(invalid(
                        "barrier_group must be non-empty, at most 128 bytes, and contain no control characters",
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let call = lineage::Call {
            tool: "tasks.send",
            args: vec![("task_id", tid)],
        };
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let id = TaskId(tid.to_owned());
        let (view, delivery_state) = match self
            .state
            .tasks
            .send_to_task_with_options(
                &self.state,
                &self.by(),
                self.scope == super::run_tokens::ToolScope::All,
                &id,
                &args.message,
                args.delivery.as_deref(),
                true,
            )
            .await
        {
            Ok(res) => res,
            Err(error) => return Ok(send_task_error(error)),
        };
        if let Some(key) = idem_key.or(auto_key) {
            self.state.tasks.remember_send_receipt(
                self.by(),
                tid.to_owned(),
                key,
                (view.clone(), delivery_state),
            );
        }
        if let Some(caller) = caller {
            self.state
                .tasks
                .notify_with_barrier(&id, &caller, barrier_group.as_deref())
                .await;
        }
        let mut body = json!(view);
        compact_mcp_goal(&mut body);
        body["delivery_state"] = json!(delivery_state);
        if let Some(group) = barrier_group {
            body["barrier_group"] = json!(group);
        }
        Ok(ok(body))
    }

    #[tool(
        name = "tasks.wait",
        description = "Wait <=45s for one task_id (or a named exec.run command: name) or parallel task_ids (up to 16, wait_for: \"all\"|\"any\") to settle; returns compact redacted summary, key_errors and a command's latest output (stdout_tail). For long jobs, end your turn instead of polling.",
        annotations(
            title = "Wait for task",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn tasks_wait(
        &self,
        Parameters(args): Parameters<WaitArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let slice = wait_slice(args.timeout_s);
        let task_ids_arg = args.task_ids.as_ref().map(|ids| json!(ids).to_string());
        let batch_ids: Vec<String> = args
            .task_ids
            .unwrap_or_default()
            .into_iter()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .fold(Vec::new(), |mut acc, id| {
                if !acc.contains(&id) {
                    acc.push(id);
                }
                acc
            });

        if !batch_ids.is_empty() {
            if batch_ids.len() > 16 {
                return Ok(invalid("task_ids accepts at most 16 tasks per call"));
            }
            // Attribute the original batch once, while its tool call is
            // running, rather than probing every session again for each result.
            let call = lineage::Call {
                tool: "tasks.wait",
                args: vec![("task_ids", task_ids_arg.as_deref().unwrap_or("[]"))],
            };
            let caller = lineage::caller_session(&self.state, &self.session, &call).await;
            let wait_for = args.wait_for.unwrap_or_default();
            let by = self.by();
            let tasks = &self.state.tasks;
            let results: Vec<(String, Result<crate::tasks::service::Waited, TaskError>)> =
                match wait_for {
                    WaitFor::All => {
                        let futs = batch_ids.iter().map(|raw_id| {
                            let id = TaskId(raw_id.clone());
                            let raw = raw_id.clone();
                            let by = by.clone();
                            async move {
                                let res = tasks.wait(&self.state, &by, &id, slice).await;
                                (raw, res)
                            }
                        });
                        futures::future::join_all(futs).await
                    }
                    WaitFor::Any => {
                        let mut futs: Vec<_> = batch_ids
                            .iter()
                            .enumerate()
                            .map(|(idx, raw_id)| {
                                let id = TaskId(raw_id.clone());
                                let raw = raw_id.clone();
                                let by = by.clone();
                                Box::pin(async move {
                                    let res = tasks.wait(&self.state, &by, &id, slice).await;
                                    (idx, raw, res)
                                })
                            })
                            .collect();
                        let ((winner_idx, winner_id, winner_res), _, _rest) =
                            futures::future::select_all(futs.drain(..)).await;
                        // Snapshot the other tasks immediately without waiting further.
                        let mut ordered: Vec<
                            Option<(String, Result<crate::tasks::service::Waited, TaskError>)>,
                        > = (0..batch_ids.len()).map(|_| None).collect();
                        ordered[winner_idx] = Some((winner_id, winner_res));
                        for (idx, raw_id) in batch_ids.iter().enumerate() {
                            if ordered[idx].is_some() {
                                continue;
                            }
                            let id = TaskId(raw_id.clone());
                            let snap = tasks
                                .wait(&self.state, &by, &id, Duration::from_millis(1))
                                .await;
                            ordered[idx] = Some((raw_id.clone(), snap));
                        }
                        ordered.into_iter().flatten().collect()
                    }
                };

            let mut entries = Vec::with_capacity(results.len());
            let mut settled_count = 0usize;
            for (raw_id, res) in results {
                match res {
                    Ok(mut waited) => {
                        self.acknowledge_wait(&waited.task, caller.as_ref()).await;
                        let key_errors = sanitize_waited(&mut waited);
                        let settled = waited.task.state.is_terminal()
                            || matches!(
                                waited.task.state,
                                crate::tasks::domain::TaskState::Waiting
                                    | crate::tasks::domain::TaskState::IdleUnconfirmed
                            );
                        if settled {
                            settled_count += 1;
                        }
                        let mut entry = json!({
                            "task_id": waited.task.task_id,
                            "state": waited.task.state,
                            "summary": waited.task.summary,
                            "updated_ms": waited.task.updated_ms,
                        });
                        if let Some(progress) = waited.task.progress {
                            entry["progress"] = json!(progress);
                            entry["progress_updated_ms"] = json!(waited.task.progress_updated_ms);
                        }
                        if let Some(code) = waited.task.exit_code {
                            entry["exit_code"] = json!(code);
                        }
                        if let Some(answer) = waited.answer {
                            entry["answer"] = json!(answer);
                        }
                        if settled {
                            if let Ok(Some(work_result)) = self
                                .state
                                .tasks
                                .result_of(&TaskId(waited.task.task_id.clone()))
                                .await
                            {
                                let mut res_json = json!(work_result);
                                redact_json_strings(&mut res_json);
                                entry["result"] = res_json;
                            }
                        }
                        if let Some(tail) = waited.stdout_tail {
                            entry["stdout_tail"] = json!(tail);
                        }
                        if !key_errors.is_empty() {
                            entry["key_errors"] = json!(key_errors);
                        }
                        entries.push(entry);
                    }
                    Err(err) => {
                        entries.push(json!({
                            "task_id": raw_id,
                            "error": err.to_string(),
                        }));
                    }
                }
            }
            let total = entries.len();
            return Ok(ok(json!({
                "wait_for": match wait_for {
                    WaitFor::All => "all",
                    WaitFor::Any => "any",
                },
                "all_settled": settled_count == total,
                "settled_count": settled_count,
                "total": total,
                "tasks": entries,
            })));
        }

        let named = match args.name.as_deref() {
            Some(name) => match self.named(name).await {
                Ok(id) => Some(id),
                Err(refused) => return Ok(refused),
            },
            None => None,
        };
        let Some(raw_id) = named.or_else(|| {
            args.task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }) else {
            return Ok(invalid("either task_id, task_ids or name must be provided"));
        };
        let id = TaskId(raw_id);
        let call = lineage::Call {
            tool: "tasks.wait",
            args: match args.name.as_deref() {
                Some(name) => vec![("name", name)],
                None => vec![("task_id", args.task_id.as_deref().unwrap_or(&id.0))],
            },
        };
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let tasks = &self.state.tasks;
        let waited = tasks.wait(&self.state, &self.by(), &id, slice).await;
        // What a wait answers is not told again into the caller's session.
        if let Ok(waited) = &waited {
            self.acknowledge_wait(&waited.task, caller.as_ref()).await;
        }
        Ok(match waited {
            Ok(mut waited) => {
                let key_errors = sanitize_waited(&mut waited);
                let mut payload = json!(waited);
                if let Some(task_obj) = payload.get_mut("task") {
                    compact_mcp_goal(task_obj);
                }
                if let Ok(Some(work_result)) = self.state.tasks.result_of(&id).await {
                    let mut res_json = json!(work_result);
                    redact_json_strings(&mut res_json);
                    payload["result"] = res_json;
                }
                if !key_errors.is_empty() {
                    payload["key_errors"] = json!(key_errors);
                }
                let mut payload = with_reminder(&self.state, payload, &id).await;
                if is_run_lead(&self.session) {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.remove("when_finished");
                    }
                }
                ok(payload)
            }
            Err(error) => task_error(error),
        })
    }

    #[tool(
        name = "tasks.read",
        description = "Read a task's summary, full result (what: \"result\"), isolated touched files and per-file diff (what: \"changes\", optional file/offset/limit), archived report (what: \"report\", optional section/offset/limit), or timeline (supports limit: N for tail items). Note: state \"idle_unconfirmed\" means the Bot's turn ended without calling tasks.complete. Reuse cursor on later reads to avoid repeating unchanged content. Omit task_id to check your own active task; what: \"commands\" lists named exec.run commands; what: \"run\" summarizes your orchestration run, auto_review gate, and current model pools.",
        annotations(title = "Read task", read_only_hint = true, open_world_hint = false)
    )]
    pub(crate) async fn tasks_read(
        &self,
        Parameters(args): Parameters<ReadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (state, what) = (&self.state, args.what());
        let timeline_limit = args.limit.map(|n| n.clamp(1, 50) as usize);
        if matches!(args.what, What::Commands) {
            let flags = state.tasks.resident_restart_flags(&self.by()).await;
            return Ok(match state.tasks.named_commands(&self.by(), None).await {
                Ok(found) => {
                    let commands: Vec<Value> = found
                        .iter()
                        .map(|task| {
                            let machine = match &task.binding {
                                TaskBinding::Peer { peer_name, .. } => peer_name.as_str(),
                                _ => self.state.config.label.as_str(),
                            };
                            let restart_on_boot = task
                                .label
                                .as_deref()
                                .and_then(|n| flags.get(n).copied())
                                .unwrap_or(false);
                            json!({
                                "name": task.label,
                                "task_id": task.id.0,
                                "state": task.state,
                                "machine": machine,
                                "command": task.goal,
                                "cwd": task.cwd,
                                "exit_code": task.exit_code,
                                "started_ms": task.created_ms,
                                "restart_on_boot": restart_on_boot,
                            })
                        })
                        .collect();
                    ok(json!({ "commands": commands }))
                }
                Err(error) => task_error(TaskError::from(error)),
            });
        }
        if matches!(args.what, What::Pools) {
            return Ok(self.read_pools().await);
        }
        if matches!(args.what, What::Run | What::RunChanges) {
            return Ok(self.read_run(matches!(args.what, What::RunChanges)).await);
        }
        let Some(task_id) = args.task_id.clone() else {
            let call = lineage::Call {
                tool: "tasks.read",
                args: Vec::new(),
            };
            let own = lineage::own_task(state, &self.session, &call, None).await;
            return Ok(match own {
                Some(id) => match state.tasks.own_view(&id).await {
                    Ok(task) => {
                        let mut payload = if is_run_lead(&self.session) {
                            json!({
                                "your_task": task,
                                "when_finished": "reply directly in chat once all delegated sub-tasks have settled; \
                                                  Shepherd runs final verification and review automatically",
                            })
                        } else {
                            json!({
                                "your_task": task,
                                "when_finished": "call tasks.complete with a one-line summary \
                                                  (outcome blocked and the reason if you need the user); \
                                                  pass report or write to report_file for long findings",
                            })
                        };
                        if let Some(report_file) = crate::tasks::service::staging_report_path(&id) {
                            payload["report_file"] = json!(report_file.to_string_lossy());
                        }
                        CallToolResult::structured(payload)
                    }
                    Err(error) => task_error(error),
                },
                None => CallToolResult::structured(json!({ "your_task": null, "note": NO_TASK })),
            });
        };
        let id = TaskId(task_id);
        if matches!(args.what, What::Changes) {
            if let Ok(observed) = self.readable_task(&id).await {
                self.acknowledge_read_child(&observed).await;
                let extracted = crate::tasks::service::extract_task_changes(state, &observed).await;
                if let Some(requested_file) = args
                    .file
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let cwd = observed.cwd.as_deref().unwrap_or("");
                    let norm = crate::orchestration::normalize_changed_path(cwd, requested_file);
                    let entry = extracted
                        .touched_files
                        .iter()
                        .find(|f| f.path == norm || f.path == requested_file);
                    let (diff_source, raw_diff) = crate::tasks::service::read_task_file_diff(
                        observed.cwd.as_deref(),
                        entry,
                        &norm,
                    )
                    .await;
                    let (clean_diff, _) = super::reducer::redact_secrets(&raw_diff);
                    let all_lines: Vec<&str> = clean_diff.lines().collect();
                    let total_lines = all_lines.len();
                    let start = (args.offset.unwrap_or(0) as usize).min(total_lines);
                    let max_lines = args.limit.unwrap_or(200).clamp(1, 500) as usize;
                    let end = (start + max_lines).min(total_lines);
                    let mut out = json!({
                        "task_id": id.0,
                        "state": observed.state,
                        "file": norm,
                        "in_task_manifest": entry.is_some(),
                        "diff_source": diff_source,
                        "total_lines": total_lines,
                        "offset": start,
                        "returned_lines": end.saturating_sub(start),
                        "truncated": end < total_lines,
                        "content": all_lines[start..end].join("\n"),
                    });
                    if end < total_lines {
                        out["next_offset"] = json!(end);
                    }
                    return Ok(CallToolResult::structured(out));
                }
                return Ok(CallToolResult::structured(json!({
                    "task_id": id.0,
                    "state": observed.state,
                    "cwd": observed.cwd,
                    "total_files": extracted.touched_files.len(),
                    "unreported_files": extracted.unreported_files,
                    "touched_files": extracted.touched_files,
                    "note": "Pass file: \"<path>\" (with optional offset/limit) to read that file's unified diff without loading unrelated workspace changes.",
                })));
            }
        }
        if matches!(args.what, What::Status) {
            if let Ok(mut observed) = self.readable_task(&id).await {
                if !observed.state.is_terminal()
                    && matches!(
                        observed.binding,
                        crate::tasks::domain::TaskBinding::Peer { .. }
                    )
                    && state.tasks.present(&observed).await.progress.is_none()
                {
                    crate::fleet::mirror::refresh_progress_if_missing(state, &observed).await;
                    if let Ok(Some(fresh)) = state.tasks.task(&id).await {
                        observed = fresh;
                    }
                }
                self.acknowledge_read_child(&observed).await;
                let view = state.tasks.present(&observed).await;
                let start_ms = observed.reopened_ms.unwrap_or(observed.created_ms);
                let end_ms = if crate::tasks::service::OPEN_STATES.contains(&observed.state) {
                    crate::tasks::domain::now_ms()
                } else {
                    observed.updated_ms
                };
                let mut out = json!({
                    "task_id": observed.id.0,
                    "state": view.state,
                    "summary": view.summary,
                    "has_report": state.tasks.has_report(&id).await,
                    "elapsed_ms": end_ms.saturating_sub(start_ms),
                });
                if let Some(progress) = view.progress {
                    out["progress"] = json!(progress);
                    out["progress_updated_ms"] = json!(view.progress_updated_ms);
                }
                match &observed.binding {
                    crate::tasks::domain::TaskBinding::AgentSession { agent_id, asid } => {
                        out["agent_id"] = json!(agent_id);
                        out["asid"] = json!(asid);
                        let current = state
                            .tasks
                            .latest_task_id_for_session(asid)
                            .await
                            .is_none_or(|latest| latest == observed.id);
                        out["current_for_session"] = json!(current);
                    }
                    crate::tasks::domain::TaskBinding::Peer {
                        peer_name,
                        remote_task_id,
                        agent_id,
                        ..
                    } => {
                        out["machine"] = json!(peer_name);
                        if !remote_task_id.is_empty() {
                            out["remote_task_id"] = json!(remote_task_id);
                        }
                        if let Some(reachable) = view.peer_reachable {
                            out["peer_reachable"] = json!(reachable);
                        }
                        if let Some(agent_id) = agent_id {
                            out["agent_id"] = json!(agent_id);
                        }
                        if let Some(model) = view.model {
                            out["model"] = json!(model);
                        }
                    }
                    _ => {}
                }
                let queued = state.tasks.pending_queued_sends(&id);
                if queued > 0 {
                    out["pending_queued_messages"] = json!(queued);
                }
                if let Some(failover) = state.tasks.task_failover_json(&id).await {
                    out["failover"] = failover;
                }
                if let Some(act) = crate::tasks::service::session_activity_json(
                    state,
                    &observed.binding,
                    observed.state,
                    start_ms,
                )
                .await
                {
                    out["activity"] = act;
                }
                redact_json_strings(&mut out);
                return Ok(CallToolResult::structured(out));
            }
        }
        if matches!(args.what, What::Report) {
            if let Ok(observed) = self.readable_task(&id).await {
                self.acknowledge_read_child(&observed).await;
                if matches!(
                    observed.state,
                    crate::tasks::domain::TaskState::Failed
                        | crate::tasks::domain::TaskState::IdleUnconfirmed
                ) {
                    state
                        .tasks
                        .ensure_interrupted_handoff_report(state, &observed)
                        .await;
                }
                let archived = state.tasks.report_of(&id).await;
                let has_report = archived.is_some();
                let raw_text = match archived {
                    Some((text, _)) => text,
                    None => crate::tasks::notices::task_report_body(state, &observed)
                        .await
                        .unwrap_or_default(),
                };
                let (clean_report, _) = super::reducer::redact_secrets(&raw_text);
                let cache_path = (!clean_report.is_empty())
                    .then(|| crate::tasks::service::materialize_report_cache(&id, &clean_report))
                    .flatten()
                    .map(|p| p.to_string_lossy().into_owned());
                let out = slice_markdown_report(
                    &id.0,
                    observed.state,
                    has_report,
                    cache_path,
                    &clean_report,
                    args.section.as_deref(),
                    args.offset,
                    args.limit,
                );
                return Ok(CallToolResult::structured(out));
            }
        }
        if matches!(args.what, What::Result) {
            if let Ok(observed) = self.readable_task(&id).await {
                self.acknowledge_read_child(&observed).await;
                let answer = crate::tasks::notices::task_report_body(state, &observed).await;
                let work_result = state.tasks.result_of(&id).await.ok().flatten();
                let is_review_task =
                    state
                        .tasks
                        .spec_of(&id)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|s| {
                            s.purpose == crate::orchestration::kernel::types::WorkPurpose::Review
                        });
                let view = state.tasks.present(&observed).await;
                let start_ms = observed.reopened_ms.unwrap_or(observed.created_ms);
                let end_ms = if crate::tasks::service::OPEN_STATES.contains(&observed.state) {
                    crate::tasks::domain::now_ms()
                } else {
                    observed.updated_ms
                };
                let mut out = json!({
                    "task_id": observed.id.0,
                    "state": view.state,
                    "summary": view.summary,
                    "answer": answer,
                    "result": work_result,
                    "has_report": state.tasks.has_report(&id).await,
                    "elapsed_ms": end_ms.saturating_sub(start_ms),
                    "truncated": false,
                });
                if let Some(progress) = view.progress {
                    out["progress"] = json!(progress);
                    out["progress_updated_ms"] = json!(view.progress_updated_ms);
                }
                if let crate::tasks::domain::TaskBinding::Peer { ref peer_name, .. } =
                    observed.binding
                {
                    out["machine"] = json!(peer_name);
                    if let Some(reachable) = view.peer_reachable {
                        out["peer_reachable"] = json!(reachable);
                    }
                }
                if work_result.as_ref().is_some_and(|res| res.review.is_some()) {
                    out["review_source"] = json!(if is_review_task {
                        "independent_review_task"
                    } else {
                        "author_self_report"
                    });
                }
                if let Some(usage) =
                    crate::tasks::service::session_usage_json(state, &observed.binding).await
                {
                    out["usage"] = usage;
                }
                let queued = state.tasks.pending_queued_sends(&id);
                if queued > 0 {
                    out["pending_queued_messages"] = json!(queued);
                }
                if let Some(failover) = state.tasks.task_failover_json(&id).await {
                    out["failover"] = failover;
                }
                redact_json_strings(&mut out);
                let mut out = with_reminder(state, out, &id).await;
                if is_run_lead(&self.session) {
                    if let Some(obj) = out.as_object_mut() {
                        obj.remove("when_finished");
                    }
                }
                return Ok(CallToolResult::structured(out));
            }
        }
        match self.readable_task(&id).await {
            Err(TaskError::NotYours) => {}
            Ok(observed) => match state
                .tasks
                .read_own_with_limit(state, &id, what, args.cursor, timeline_limit)
                .await
            {
                Ok(mut read) => {
                    if matches!(args.what, What::Summary) {
                        self.acknowledge_read_child(&observed).await;
                        compact_mcp_goal(&mut read);
                    }
                    redact_json_strings(&mut read);
                    let mut out = with_reminder(state, read, &id).await;
                    if is_run_lead(&self.session) {
                        if let Some(obj) = out.as_object_mut() {
                            obj.remove("when_finished");
                        }
                    }
                    return Ok(ok(out));
                }
                Err(error) => return reply(Err::<Value, _>(error)),
            },
            Err(error) => return reply(Err::<Value, _>(error)),
        }
        // Not one it created: the task this session works on, if it is that.
        let what_text = match args.what {
            What::Summary
            | What::Status
            | What::Result
            | What::Report
            | What::Changes
            | What::Commands
            | What::Run
            | What::Pools
            | What::RunChanges => "summary",
            What::Timeline => "timeline",
        };
        let call = lineage::Call {
            tool: "tasks.read",
            args: vec![("what", what_text), ("task_id", &id.0)],
        };
        match lineage::own_task(state, &self.session, &call, Some(&id)).await {
            Some(own) => match state
                .tasks
                .read_own_with_limit(state, &own, what, args.cursor, timeline_limit)
                .await
            {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    Ok(ok(val))
                }
                Err(error) => Ok(task_error(error)),
            },
            None => Ok(task_error(TaskError::NotFound)),
        }
    }

    #[tool(
        name = "tasks.complete",
        description = "Report your active Muqun task finished (outcome \"done\") or blocked on the user (\"blocked\") with a one-line summary; add result (files changed, verification run, open issues, a review verdict) when you have one, and with \"blocked\" the question you need answered. If task_not_found is returned, report a missing task binding to the Lead instead of retrying or looking for credentials.",
        annotations(
            title = "Complete task",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn tasks_complete(
        &self,
        Parameters(mut args): Parameters<CompleteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        if !matches!(summary_line(&args.summary), Ok(Some(_))) {
            return Ok(task_error(TaskError::InvalidSummary));
        }
        let result = match args.work_result() {
            Ok(result) => result,
            Err(refused) => return Ok(refused),
        };
        let mut call = lineage::Call {
            tool: "tasks.complete",
            args: vec![("summary", &args.summary)],
        };
        if let Some(id) = &args.task_id {
            call.args.push(("task_id", id));
        }
        let wanted = args.task_id.clone().map(TaskId);
        let own = lineage::own_task(&self.state, &self.session, &call, wanted.as_ref()).await;
        let Some(id) = own else {
            return Ok(fail(
                "task_not_found",
                "No active Muqun task could be identified for this call. If you were assigned \
                 a task, report the missing binding to your Lead; otherwise ignore the task protocol. \
                 Do not retry, print a completion marker, read credentials, or call guessed HTTP endpoints.",
            ));
        };
        let report_body = match resolve_completion_report(
            &self.state,
            &id,
            args.report.take(),
            args.report_path.take(),
        )
        .await
        {
            Ok(text) => text,
            Err(refused) => return Ok(refused),
        };
        if let Some(ref body) = report_body {
            if let Err(err) = self.state.tasks.save_report(&id, body).await {
                return Ok(task_error(err));
            }
        } else {
            self.state.tasks.ingest_staged_report_if_present(&id).await;
        }
        self.state
            .tasks
            .refresh_queued_sends_before_complete(&self.state, &id)
            .await;
        reply(
            self.state
                .tasks
                .complete_with(&id, &args.summary, args.outcome, result.as_ref())
                .await,
        )
    }

    #[tool(
        name = "tasks.cancel",
        description = "Interrupt a task you created, by task_id or (a command started with exec.run name) by name. A command gets Ctrl-C.",
        annotations(
            title = "Cancel task",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn tasks_cancel(
        &self,
        Parameters(args): Parameters<CancelArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let task_id = match args.name.as_deref() {
            Some(name) => match self.named(name).await {
                Ok(id) => id,
                Err(refused) => return Ok(refused),
            },
            None if args.task_id.trim().is_empty() => {
                return Ok(invalid("either task_id or name must be provided"))
            }
            None => args.task_id.clone(),
        };
        let id = TaskId(task_id.clone());
        let call = lineage::Call {
            tool: "tasks.cancel",
            args: vec![("task_id", &task_id)],
        };
        // Judged before the cancel ends the call: the session making it.
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let cancelled = self.state.tasks.cancel(&self.state, &self.by(), &id).await;
        // The session that would be told cancelled it itself: not told back.
        // Another session under the same token is not that parent.
        if let (Ok(view), Some(caller)) = (&cancelled, caller) {
            if self.state.tasks.notice_of(&id).await.as_ref() == Some(&caller) {
                self.state.tasks.told_view(view).await;
            }
        }
        reply(cancelled)
    }

    #[tool(
        name = "skills.read",
        description = "List or read Muqun orchestration playbooks on demand (fallback for clients without MCP Skills/Resources).",
        annotations(title = "Read skill", read_only_hint = true, open_world_hint = false)
    )]
    async fn skills_read(
        &self,
        Parameters(args): Parameters<SkillReadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(name) = args
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            let mut catalog = super::skills::skills_catalog_json();
            let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
            let hub_skills = self.state.mcp_hub.cached_skills(caller);
            if !hub_skills.is_empty() {
                catalog["upstream_skills"] = json!(hub_skills);
            }
            return Ok(ok(catalog));
        };
        if let Some(skill) = super::skills::find_skill(name) {
            return Ok(ok(json!({
                "uri": skill.uri(),
                "name": skill.name,
                "namespace": skill.namespace,
                "title": skill.title,
                "content": skill.skill_md_text(),
            })));
        }
        if let Some((server, skill_name)) = super::hub::parse_hub_skill_ref(name) {
            let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
            return Ok(
                match self
                    .state
                    .mcp_hub
                    .read_upstream_skill(caller, server, skill_name)
                    .await
                {
                    Ok(body) => ok(body),
                    Err(super::hub::HubCallError::ScopeDenied { server, scope }) => fail(
                        "scope_denied",
                        &format!("Upstream MCP server '{server}' is restricted ({scope:?})."),
                    ),
                    Err(super::hub::HubCallError::Disabled(id)) => fail(
                        "upstream_disabled",
                        &format!("Upstream MCP server '{id}' is disabled."),
                    ),
                    Err(super::hub::HubCallError::UpstreamFailed(msg)) => {
                        fail("upstream_failed", &msg)
                    }
                    Err(_) => fail(
                        "skill_not_found",
                        &format!("Unknown skill '{name}'. Call skills.read without arguments to list available playbooks."),
                    ),
                },
            );
        }
        Ok(fail(
            "skill_not_found",
            &format!("Unknown skill '{name}'. Call skills.read without arguments to list available playbooks."),
        ))
    }

    #[tool(
        name = "sessions.list",
        description = "List or search existing agent conversations (sessions) on this computer or a linked machine (pass machine: \"mini\" etc.) by agent_id, cwd, or title/query. Returns each session's asid, agent_id, title, status, cwd, model, and updated_ms so you can inspect it with sessions.read or message it directly by asid with sessions.send.",
        annotations(
            title = "List sessions",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    pub(crate) async fn sessions_list(
        &self,
        Parameters(args): Parameters<SessionsListArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let req = super::sessions::ListSessionsRequest {
            agent_id: args.agent_id,
            cwd: args.cwd,
            query: args.query,
            limit: args.limit,
        };
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        if is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &peers,
        ) {
            return Ok(match super::sessions::list_local(&self.state, req).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    ok(val)
                }
                Err(err) => fail(&err.code, &err.message),
            });
        }
        let machine = args.machine.as_deref().unwrap_or_default().trim();
        let call = lineage::Call {
            tool: "sessions.list",
            args: vec![("machine", machine)],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let body = serde_json::to_value(&req).unwrap_or_else(|_| json!({}));
        Ok(
            match super::sessions::remote_call(&peer, "/api/mcp/sessions/list", &body).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    ok(val)
                }
                Err(err) => fail(&err.code, &err.message),
            },
        )
    }

    #[tool(
        name = "sessions.read",
        description = "Read recent messages and status of any conversation session by asid on this computer or a linked machine (machine: \"mini\" etc.). Supports cursor for incremental reads.",
        annotations(title = "Read session", read_only_hint = true, open_world_hint = false)
    )]
    pub(crate) async fn sessions_read(
        &self,
        Parameters(args): Parameters<SessionsReadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let req = super::sessions::ReadSessionRequest {
            asid: args.asid.clone(),
            agent_id: args.agent_id,
            limit: args.limit,
            cursor: args.cursor,
        };
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        if is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &peers,
        ) {
            return Ok(match super::sessions::read_local(&self.state, req).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    ok(val)
                }
                Err(err) => fail(&err.code, &err.message),
            });
        }
        let machine = args.machine.as_deref().unwrap_or_default().trim();
        let call = lineage::Call {
            tool: "sessions.read",
            args: vec![("asid", &args.asid), ("machine", machine)],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let body = serde_json::to_value(&req).unwrap_or_else(|_| json!({}));
        Ok(
            match super::sessions::remote_call(&peer, "/api/mcp/sessions/read", &body).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    ok(val)
                }
                Err(err) => fail(&err.code, &err.message),
            },
        )
    }

    #[tool(
        name = "sessions.move",
        description = "Change an idle conversation session's working directory (cwd) by asid on this computer or a linked machine (machine: \"mini\" etc.), and synchronize any bound task or Shepherd orchestration run cwd.",
        annotations(
            title = "Change session cwd",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub(crate) async fn sessions_move(
        &self,
        Parameters(args): Parameters<SessionsMoveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let req = super::sessions::MoveSessionRequest {
            asid: args.asid.clone(),
            cwd: args.cwd.clone(),
            agent_id: args.agent_id,
        };
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        if is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &peers,
        ) {
            return Ok(match super::sessions::move_local(&self.state, req).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    ok(val)
                }
                Err(err) => fail(&err.code, &err.message),
            });
        }
        let machine = args.machine.as_deref().unwrap_or_default().trim();
        let call = lineage::Call {
            tool: "sessions.move",
            args: vec![
                ("asid", &args.asid),
                ("cwd", &args.cwd),
                ("machine", machine),
            ],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let body = serde_json::to_value(&req).unwrap_or_else(|_| json!({}));
        Ok(
            match super::sessions::remote_call(&peer, "/api/mcp/sessions/move", &body).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    ok(val)
                }
                Err(err) => fail(&err.code, &err.message),
            },
        )
    }

    #[tool(
        name = "sessions.send",
        description = "Send a message directly to any existing conversation session by asid on this computer or a linked machine (machine: \"mini\" etc.), without creating a sub-task. Defaults to delivery: \"queue\" (waits for an active turn to finish) or pass delivery: \"steer\" to steer a running turn.",
        annotations(
            title = "Send to session",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn sessions_send(
        &self,
        Parameters(args): Parameters<SessionsSendArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        let local = is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &peers,
        );
        let call = lineage::Call {
            tool: "sessions.send",
            args: vec![("asid", &args.asid)],
        };
        let caller_asid = match lineage::caller_session(&self.state, &self.session, &call).await {
            Some(crate::tasks::domain::NoticeTarget::Session { asid, .. }) => Some(asid),
            _ => None,
        };
        if local && caller_asid.as_deref() == Some(args.asid.trim()) {
            return Ok(invalid(
                "cannot send a message to the calling session itself",
            ));
        }
        let sender_label = match caller_asid {
            Some(ref sid) => format!("{} ({sid})", config.label),
            None => format!("{} Agent", config.label),
        };
        let req = super::sessions::SendSessionRequest {
            asid: args.asid.clone(),
            message: args.message,
            agent_id: args.agent_id,
            delivery: args.delivery,
            sender: Some(sender_label.clone()),
        };
        if local {
            return Ok(
                match super::sessions::send_local(&self.state, req, &sender_label).await {
                    Ok(mut val) => {
                        redact_json_strings(&mut val);
                        ok(val)
                    }
                    Err(err) => fail(&err.code, &err.message),
                },
            );
        }
        let machine = args.machine.as_deref().unwrap_or_default().trim();
        let fwd_call = lineage::Call {
            tool: "sessions.send",
            args: vec![("asid", &args.asid), ("machine", machine)],
        };
        let by =
            match lineage::requested_for_forwarding(&self.state, &self.session, &fwd_call).await {
                Ok(by) => by,
                Err(error) => return Ok(task_error(error)),
            };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let body = serde_json::to_value(&req).unwrap_or_else(|_| json!({}));
        Ok(
            match super::sessions::remote_call(&peer, "/api/mcp/sessions/send", &body).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    ok(val)
                }
                Err(err) => fail(&err.code, &err.message),
            },
        )
    }

    #[tool(
        name = "hub.search_tools",
        description = "Search external MCP tools registered in Muqun's unified MCP Hub. Returns compact summaries by default; pass detail=\"schema\" to inspect inputSchema before calling hub.call_tool.",
        annotations(
            title = "Search hub tools",
            read_only_hint = true,
            open_world_hint = true
        )
    )]
    async fn hub_search_tools(
        &self,
        Parameters(args): Parameters<HubSearchToolsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
        let include_schema = args
            .detail
            .as_deref()
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("schema"));
        let limit = args.limit.unwrap_or(20).clamp(1, 50) as usize;
        let result = self
            .state
            .mcp_hub
            .search_tools(
                caller,
                args.query.as_deref(),
                args.server.as_deref(),
                include_schema,
                limit,
            )
            .await;
        Ok(ok(result))
    }

    #[tool(
        name = "hub.call_tool",
        description = "Call a tool on an external MCP server registered in Muqun's unified MCP Hub (discover server/tool names via hub.search_tools first). Subject to scope isolation and secret redaction. Returns the upstream text under text, structuredContent when present, and only non-text blocks under content.",
        annotations(
            title = "Call hub tool",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn hub_call_tool(
        &self,
        Parameters(args): Parameters<HubCallToolArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let server = args.server.trim();
        let tool = args.tool.trim();
        if server.is_empty() || tool.is_empty() {
            return Ok(invalid("server and tool must be non-empty"));
        }
        let call = lineage::Call {
            tool: "hub.call_tool",
            args: vec![("server", server), ("tool", tool)],
        };
        let caller =
            super::hub::resolve_caller_scope(&self.state, &self.session, Some(&call)).await;
        match self
            .state
            .mcp_hub
            .call_tool(caller, server, tool, args.arguments.unwrap_or_else(|| json!({})))
            .await
        {
            Ok(result) => Ok(ok_hub_call(super::hub::present_call_result(&result))),
            Err(super::hub::HubCallError::NotFound(id)) => Ok(fail(
                "upstream_not_found",
                &format!("No upstream MCP server '{id}' is registered. Call hub.search_tools to list available servers."),
            )),
            Err(super::hub::HubCallError::Disabled(id)) => Ok(fail(
                "upstream_disabled",
                &format!("Upstream MCP server '{id}' is currently disabled."),
            )),
            Err(super::hub::HubCallError::ScopeDenied { server, scope }) => Ok(fail(
                "scope_denied",
                &format!("Upstream MCP server '{server}' is restricted ({scope:?}) and cannot be called from this session."),
            )),
            Err(super::hub::HubCallError::ToolDenied { server, tool }) => Ok(fail(
                "tool_denied",
                &format!("Tool '{tool}' on upstream MCP server '{server}' is blocked by tool ACL policy."),
            )),
            Err(super::hub::HubCallError::InvalidArguments(msg)) => Ok(invalid(&msg)),
            Err(super::hub::HubCallError::UpstreamFailed(msg)) => {
                Ok(fail("upstream_failed", &msg))
            }
        }
    }
}

fn parse_idempotency_key(raw: Option<&str>) -> Result<Option<String>, CallToolResult> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 96
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(invalid(
            "idempotency_key must be 1..=96 ASCII letters, digits, '-', '_' or '.'",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

const COMPACT_GOAL_CHARS: usize = 240;

async fn resolve_completion_report(
    state: &AppState,
    task_id: &TaskId,
    inline_report: Option<String>,
    report_path: Option<String>,
) -> Result<Option<String>, CallToolResult> {
    const MAX_REPORT_BYTES: usize = 256 * 1024;
    if let Some(inline) = inline_report {
        let trimmed = inline.trim();
        if trimmed.len() > MAX_REPORT_BYTES {
            return Err(invalid("report must be at most 256 KiB"));
        }
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_owned()));
        }
    }
    let Some(raw_path) = report_path
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
    else {
        return Ok(None);
    };
    let canonical = std::fs::canonicalize(&raw_path)
        .map_err(|_| invalid("report_path does not exist or could not be read"))?;
    let meta = std::fs::symlink_metadata(&canonical)
        .map_err(|_| invalid("report_path metadata could not be read"))?;
    if !meta.is_file() || meta.len() > MAX_REPORT_BYTES as u64 {
        return Err(invalid(
            "report_path must be a regular file of at most 256 KiB",
        ));
    }
    let allowed_staging = crate::tasks::service::task_reports_root()
        .ok()
        .and_then(|d| std::fs::canonicalize(d).ok());
    let allowed_cwd = state
        .tasks
        .task(task_id)
        .await
        .ok()
        .flatten()
        .and_then(|t| t.cwd)
        .and_then(|cwd| std::fs::canonicalize(cwd).ok());
    let permitted = allowed_staging
        .as_ref()
        .is_some_and(|root| canonical.starts_with(root))
        || allowed_cwd
            .as_ref()
            .is_some_and(|root| canonical.starts_with(root));
    if !permitted {
        return Err(invalid(
            "report_path must reside inside your assigned report_file directory or your task's workspace cwd",
        ));
    }
    let text = std::fs::read_to_string(&canonical)
        .map_err(|_| invalid("report_path must contain valid UTF-8 Markdown text"))?;
    let trimmed = text.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

#[allow(clippy::too_many_arguments)]
fn slice_markdown_report(
    task_id: &str,
    state: crate::tasks::domain::TaskState,
    has_report: bool,
    local_cache_path: Option<String>,
    full: &str,
    section: Option<&str>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> Value {
    let all_lines: Vec<&str> = full.lines().collect();
    let headings: Vec<String> = all_lines
        .iter()
        .copied()
        .filter(|line| line.trim_start().starts_with('#'))
        .take(64)
        .map(str::to_owned)
        .collect();
    let total_lines = all_lines.len();
    let total_chars = full.chars().count();

    let (start_idx, slice_lines): (usize, &[&str]) =
        if let Some(query) = section.map(str::trim).filter(|s| !s.is_empty()) {
            let q_lower = query.to_lowercase();
            if let Some(sec_start) = all_lines.iter().position(|line| {
                let trimmed = line.trim_start();
                trimmed.starts_with('#') && trimmed.to_lowercase().contains(&q_lower)
            }) {
                let level = all_lines[sec_start]
                    .trim_start()
                    .chars()
                    .take_while(|&c| c == '#')
                    .count();
                let sec_end = all_lines[sec_start + 1..]
                    .iter()
                    .position(|line| {
                        let trimmed = line.trim_start();
                        let h = trimmed.chars().take_while(|&c| c == '#').count();
                        h > 0 && h <= level && trimmed.chars().nth(h) == Some(' ')
                    })
                    .map_or(total_lines, |rel| sec_start + 1 + rel);
                (sec_start, &all_lines[sec_start..sec_end])
            } else {
                (0, &[])
            }
        } else {
            (0, &all_lines[..])
        };

    let rel_offset = (offset.unwrap_or(0) as usize).min(slice_lines.len());
    let max_lines = limit.unwrap_or(200).clamp(1, 500) as usize;
    let rel_end = (rel_offset + max_lines).min(slice_lines.len());
    let window = &slice_lines[rel_offset..rel_end];
    let truncated = rel_end < slice_lines.len();

    json!({
        "task_id": task_id,
        "state": state,
        "has_report": has_report,
        "local_cache_path": local_cache_path,
        "total_lines": total_lines,
        "total_chars": total_chars,
        "headings": headings,
        "offset_line": start_idx + rel_offset,
        "returned_lines": window.len(),
        "truncated": truncated,
        "content": window.join("\n"),
    })
}

fn compact_mcp_goal(payload: &mut Value) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let Some(goal) = obj.get("goal").and_then(Value::as_str) else {
        return;
    };
    let total = goal.chars().count();
    if total <= COMPACT_GOAL_CHARS {
        return;
    }
    let head: String = goal.chars().take(COMPACT_GOAL_CHARS).collect();
    let preview = format!("{}… [{total} chars total]", head.trim_end());
    obj.insert("goal".into(), json!(preview));
    obj.insert("goal_chars".into(), json!(total));
}

async fn wait_for_reusable_session_idle(
    state: &AppState,
    agent_id: &str,
    asid: &str,
    prev_task_id: &str,
) -> Result<(), String> {
    let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
        return Ok(());
    };
    let Ok(initial) = manager.sessions().get_session(asid).await else {
        return Ok(());
    };
    if !crate::tasks::service::is_running(initial.status) {
        return Ok(());
    }
    if let Some(open_id) = state.tasks.running_task_for_session(asid).await {
        return Err(format!(
            "Session is currently running open task {}; use tasks.send(task_id: \"{}\", message: ..., delivery: \"queue\") to queue follow-up instructions immediately, or wait for it to finish.",
            open_id.0, open_id.0
        ));
    }
    let mut events = state.agent_runtime.subscribe_events();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(info) = manager.sessions().get_session(asid).await {
            if !crate::tasks::service::is_running(info.status) {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "Session is still finishing its previous turn after 20s; use tasks.send(task_id: \"{prev_task_id}\", message: ..., delivery: \"queue\") to queue follow-up work immediately, or retry once idle."
            ));
        }
        let step_wait = Duration::from_millis(500).min(deadline - tokio::time::Instant::now());
        if let Ok(Ok(crate::agents::domain::AgentDomainEvent::StatusChanged {
            asid: ev_asid,
            status,
            ..
        })) = tokio::time::timeout(step_wait, events.recv()).await
        {
            if ev_asid.0 == asid && !crate::tasks::service::is_running(status) {
                return Ok(());
            }
        }
    }
}

pub(crate) fn redact_json_strings(value: &mut Value) {
    match value {
        Value::String(text) => {
            let (clean, redacted) = super::reducer::redact_secrets(text);
            if redacted {
                *text = clean;
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json_strings(item);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                redact_json_strings(v);
            }
        }
        _ => {}
    }
}

fn iso8601_utc(ms: u64) -> String {
    let total_secs = ms / 1000;
    let millis = ms % 1000;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    // Howard Hinnant's civil_from_days algorithm (Unix epoch 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn task_to_mcp_detailed(task: &crate::tasks::domain::Task) -> DetailedTask {
    use crate::tasks::domain::TaskState;
    let (summary, _) = super::reducer::redact_secrets(task.summary.as_deref().unwrap_or(""));
    let summary_opt = (!summary.is_empty()).then_some(summary.clone());
    let mut base = McpTask::new(
        task.id.0.clone(),
        TaskStatus::Working,
        iso8601_utc(task.created_ms),
        iso8601_utc(task.updated_ms),
    )
    .with_poll_interval_ms(2000);
    if let Some(msg) = summary_opt.clone() {
        base = base.with_status_message(msg);
    }
    let payload = match task.state {
        TaskState::Queued | TaskState::Dispatching | TaskState::Working => TaskPayload::Working,
        TaskState::Waiting => {
            // Surface waiting status cleanly without fabricating unrequested Elicitation IDs.
            base = base.with_status_message(
                summary_opt.unwrap_or_else(|| "Task is waiting for user input".into()),
            );
            TaskPayload::Working
        }
        TaskState::IdleUnconfirmed => {
            base = base.with_status_message(match summary_opt {
                Some(summary) => format!("Stopped without completion confirmation: {summary}"),
                None => "Stopped without completion confirmation".into(),
            });
            TaskPayload::Working
        }
        TaskState::Done => {
            let mut obj = JsonObject::new();
            obj.insert("task_id".into(), json!(task.id.0));
            obj.insert("state".into(), json!(task.state));
            if let Some(s) = summary_opt {
                obj.insert("summary".into(), json!(s));
            }
            if let Some(code) = task.exit_code {
                obj.insert("exit_code".into(), json!(code));
            }
            TaskPayload::Completed { result: obj }
        }
        TaskState::Failed => {
            let mut err = JsonObject::new();
            err.insert("code".into(), json!(-32000));
            err.insert(
                "message".into(),
                json!(summary_opt.unwrap_or_else(|| "Task failed".into())),
            );
            TaskPayload::Failed { error: err }
        }
        TaskState::Cancelled => TaskPayload::Cancelled,
    };
    DetailedTask::new(base, payload)
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for MuqunMcp {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_skills_with_directory_read()
            .enable_tasks()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(
                "muqun-gateway",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(if self.scope == super::run_tokens::ToolScope::TaskSession {
                let text = TASK_SESSION_INSTRUCTIONS.to_owned();
                if self.underscore_tool_names {
                    rewrite_tool_names_to_underscore(&text)
                } else {
                    text
                }
            } else {
                let is_shepherd_lead = matches!(
                    &self.session.binding,
                    crate::mcp::tokens::TokenBinding::Run { role, .. } if role == "lead"
                );
                let mut text = if is_shepherd_lead {
                    lead_instructions_for(self.fleet.as_deref(), self.underscore_tool_names)
                } else {
                    instructions_for(
                        self.in_task,
                        self.fleet.as_deref(),
                        self.underscore_tool_names,
                    )
                };
                if let Some(hint) = &self.discovery {
                    text.push_str("\n\n");
                    text.push_str(&if self.underscore_tool_names {
                        rewrite_tool_names_to_underscore(hint)
                    } else {
                        hint.clone()
                    });
                }
                text
            })
    }

    async fn call_tool(
        &self,
        mut request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        if !self.tool_router.map.contains_key(request.name.as_ref()) {
            if let Some(canonical) = canonical_tool_name(request.name.as_ref()) {
                request.name = std::borrow::Cow::Borrowed(canonical);
            }
        }
        if self.scope == super::run_tokens::ToolScope::Bot && !self.permits(request.name.as_ref()) {
            return Ok(fail(
                "tool_unavailable",
                "A Bot works on its own task: it cannot delegate, send to, wait on or cancel tasks.",
            )
            .into());
        }
        if !self.permits(request.name.as_ref()) {
            return Ok(fail(
                "not_permitted",
                "This session was started for a task another computer sent; it can read and \
                 complete its own task only (tasks.read, tasks.complete).",
            )
            .into());
        }
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
        let tools = self
            .tool_router
            .list_all()
            .into_iter()
            .filter(|tool| self.permits(tool.name.as_ref()))
            .map(|tool| self.format_tool(tool))
            .collect();
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(rmcp::model::CacheScope::Private),
        })
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        let lookup = canonical_tool_name(name).unwrap_or(name);
        self.tool_router
            .get(lookup)
            .filter(|_| self.permits(lookup))
            .cloned()
            .map(|tool| self.format_tool(tool))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(super::skills::list_resources())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if let Some((server, skill_name)) = super::hub::parse_hub_skill_ref(&request.uri) {
            let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
            let body = self
                .state
                .mcp_hub
                .read_upstream_skill(caller, server, skill_name)
                .await
                .map_err(|err| match err {
                    super::hub::HubCallError::ScopeDenied { .. } => {
                        ErrorData::invalid_params("upstream skill access denied by scope", None)
                    }
                    super::hub::HubCallError::NotFound(_)
                    | super::hub::HubCallError::Disabled(_) => ErrorData::resource_not_found(
                        format!("resource not found: {}", request.uri),
                        None,
                    ),
                    _ => ErrorData::internal_error("failed to read upstream skill", None),
                })?;
            let text = body["content"].as_str().unwrap_or_default().to_owned();
            return Ok(ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![
                    rmcp::model::ResourceContents::TextResourceContents {
                        uri: request.uri,
                        mime_type: Some("text/markdown".into()),
                        text,
                        meta: None,
                    },
                ]),
            ));
        }
        super::skills::read_resource(&request.uri)
    }

    async fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceDirectoryResult, ErrorData> {
        super::skills::read_resource_directory(&request.uri)
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        Ok(super::skills::list_skills())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, ErrorData> {
        super::skills::get_skill(&request.uri)
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, ErrorData> {
        let id = TaskId(request.task_id);
        // A task-session token owns no task (it cannot start one); a Bot
        // reads its own work through tasks.read only.
        if self.scope != super::run_tokens::ToolScope::All {
            return Err(ErrorData::resource_not_found(
                format!("task not found: {}", id.0),
                None,
            ));
        }
        let task = self.state.tasks.owned(&self.by(), &id).await.map_err(|_| {
            ErrorData::resource_not_found(format!("task not found: {}", id.0), None)
        })?;
        Ok(GetTaskResult::new(task_to_mcp_detailed(&task)))
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        let id = TaskId(request.task_id);
        if self.scope != super::run_tokens::ToolScope::All {
            return Err(ErrorData::resource_not_found(
                format!("task not found: {}", id.0),
                None,
            ));
        }
        self.state
            .tasks
            .cancel(&self.state, &self.by(), &id)
            .await
            .map_err(|err| match err {
                TaskError::NotFound | TaskError::NotYours => {
                    ErrorData::resource_not_found(format!("task not found: {}", id.0), None)
                }
                _ => ErrorData::internal_error("cannot cancel task", None),
            })?;
        Ok(())
    }
}

/// What the server tells a caller about itself and about finishing a task:
/// plainly to one started for a task (`in_task`), conditionally to anyone
/// else, who may never have been given one.
pub(crate) fn instructions_for(
    in_task: bool,
    fleet: Option<&str>,
    underscore_tool_names: bool,
) -> String {
    let about = "Muqun Gateway on this computer. Use fleet.describe for capabilities/peers, \
                 exec.run for commands/scripts (prefer over SSH), and tasks.delegate for \
                 sub-tasks (use barrier_group for coalesced parallel results; end your \
                 turn for long jobs). Anything that must keep running -- a dev server, a \
                 watcher, a daemon, a long build -- start with exec.run and a name (e.g. \
                 exec.run(cwd, command: \"npm run dev\", name: \"web\", ready: \"Local:\")), \
                 never in the background of your own shell tool: Muqun Gateway stops those \
                 when it restarts or updates, while an exec.run Terminal keeps running. Find \
                 it again with tasks.read(what: \"commands\"), read it with tasks.wait(name) \
                 and stop it with tasks.cancel(name). Restarting Gateway can interrupt this \
                 agent session and its in-flight MCP calls; a kept Terminal does not keep \
                 the agent session alive. Save progress before an authorized restart. \
                 Use hub.search_tools and hub.call_tool to discover \
                 and invoke external MCP servers configured in Muqun's unified MCP Hub. \
                 Detailed playbooks are published as Skills over MCP (skill://muqun/... \
                 or skills.read). Discover tools and use the returned schemas; never guess API routes, \
                 read credential files, print tokens, or substitute admin/device credentials to work \
                 around a missing tool or task_not_found. Report unavailable tools or lost task binding \
                 to the Lead/user. Do not restate the completion protocol in a delegated goal.";
    let finish = "call tasks.complete with a one-line summary; when blocked on the user, \
                  call it with outcome \"blocked\" and the reason; fallback if unavailable: \
                  end with MUQUN_TASK_DONE: <summary> or MUQUN_TASK_BLOCKED: <reason>. \
                  If tasks.complete answers task_not_found, report the missing task binding \
                  to the Lead and print no marker; do not retry or seek alternate credentials.";
    let text = if in_task {
        // First and imperative: a host may show this beside many other
        // instructions, and an agent that just stops leaves its task paused.
        let fleet = fleet.map(|fleet| format!(" {fleet}")).unwrap_or_default();
        format!(
            "IMPORTANT: Muqun started you to work on one task, given as your first \
             prompt, and the person who sent it sees it as unfinished until you report \
             back. As your last action for that task, after answering, call the muqun \
             tool tasks.complete -- {finish} {about}{fleet}"
        )
    } else {
        format!(
            "{about} If this session was started as a Muqun task -- tasks.read without a \
             task_id tells you -- then when the whole task is finished, {finish} If \
             tasks.read cannot identify a task you were assigned, report that binding failure; \
             an ordinary unassigned conversation can ignore the task protocol."
        )
    };
    if underscore_tool_names {
        rewrite_tool_names_to_underscore(&text)
    } else {
        text
    }
}

/// MCP server instructions for a Shepherd Lead (`TokenBinding::Run { role: "lead", .. }`):
/// orients the Lead as an orchestrator that dispatches research and coding to the
/// configured Bot pool early and replies directly in chat once sub-tasks settle.
pub(crate) fn lead_instructions_for(fleet: Option<&str>, underscore_tool_names: bool) -> String {
    let fleet = fleet.map(|fleet| format!(" {fleet}")).unwrap_or_default();
    let text = format!(
        "IMPORTANT: You are the Shepherd Lead orchestrator for this conversation. \
         Handle pure questions, discussions, screenshot inspection, or tiny single-spot edits (<~30 lines) directly when the user did not ask to use Bots. \
         For multi-file/multi-module/multi-repo work -- or whenever the user asks to use or arrange Bots -- act as an orchestrator, never a solo researcher or coder: \
         do at most a brief orientation pass (2-5 quick checks of top-level docs, git/worktree status, and disjoint file scopes), then immediately dispatch BOTH detailed doc/API/code investigation AND implementation/testing to Bots via tasks.delegate (keep purpose=\"work\", omit agent_id, model, and variant so Gateway selects from the user's configured Bot pool in priority order, or pass bot=<name> for a Named Bot; use barrier_group for parallel pieces) and end your turn promptly so you stay responsive to user messages and Bot completions. \
         Never spend dozens of tool calls reading every source file or running web searches yourself while zero Bots are working. \
         Use exec.run (with name and ready for long-running servers/watchers) for shell commands, tasks.read(task_id, what=\"changes\") to review each settled Bot's diff, and tasks.send to steer or request rework. \
         Use hub.search_tools and hub.call_tool to discover and invoke external MCP servers configured in Muqun's unified MCP Hub, and skills.read for playbooks. \
         Do not call tasks.complete to close your own Lead session; once all delegated sub-tasks have settled and you have reviewed them, reply directly in chat (Shepherd runs final verification and independent review automatically when your turn ends). \
         Never guess API routes, read credential files, print tokens, or restate the completion protocol in a delegated goal.{fleet}"
    );
    if underscore_tool_names {
        rewrite_tool_names_to_underscore(&text)
    } else {
        text
    }
}

/// What `tasks.read` without a task_id answers a session that has no task.
const NO_TASK: &str = "No active Muqun task could be identified for this call. Ordinary conversations \
    should ignore the task protocol. If you were assigned a task, report the missing binding to your Lead. \
    Do not call tasks.complete, print a completion marker, read credentials, or guess HTTP endpoints.";

/// The task the caller of `/mcp` was started for, if it was.
async fn task_of(
    state: &AppState,
    session: &AssistantSession,
) -> Option<crate::tasks::domain::Task> {
    match &session.binding {
        crate::mcp::tokens::TokenBinding::Pane {
            session_id,
            pane_id,
        } => state.tasks.open_task_of_pane(session_id, pane_id).await,
        crate::mcp::tokens::TokenBinding::Agent { .. }
        | crate::mcp::tokens::TokenBinding::Runtime { .. } => None,
        crate::mcp::tokens::TokenBinding::Task { task_id }
        | crate::mcp::tokens::TokenBinding::Run { task_id, .. } => {
            super::issue::task_authority(state, task_id)
                .await
                .ok()
                .flatten()
        }
    }
}

/// The line about linked computers for the caller's task, when it is one
/// the owner opened here (`tasks::service::fleet_line`).
pub(crate) async fn fleet_line(state: &AppState, session: &AssistantSession) -> Option<String> {
    let task = task_of(state, session).await?;
    crate::tasks::service::fleet_line(state, &task).await
}

/// Whether the caller of `/mcp` was started for a task: a pane-bound token
/// whose pane holds an open task. An agent-bound token is shared by every
/// session of its agent's service (task or not), so it never is: those
/// sessions get the conditional wording and ask `tasks.read`.
pub(crate) async fn started_for_task(state: &AppState, session: &AssistantSession) -> bool {
    match &session.binding {
        crate::mcp::tokens::TokenBinding::Pane {
            session_id,
            pane_id,
        } => state.tasks.open_task_in_pane(session_id, pane_id).await,
        crate::mcp::tokens::TokenBinding::Agent { .. }
        | crate::mcp::tokens::TokenBinding::Runtime { .. } => false,
        crate::mcp::tokens::TokenBinding::Task { task_id }
        | crate::mcp::tokens::TokenBinding::Run { task_id, .. } => {
            super::issue::task_authority(state, task_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|task| crate::tasks::service::OPEN_STATES.contains(&task.state))
        }
    }
}

/// `tasks.delegate` as an agent in a pane would call it, for other modules' tests.
#[cfg(all(test, unix))]
pub(crate) mod tests_support {
    use super::*;
    use crate::mcp::tokens::TokenBinding;

    /// The body `exec.run(machine, command)` answers: `Ok` unless it is an error.
    pub(crate) async fn run_as(
        state: &AppState,
        machine: &str,
        command: &str,
        timeout_s: u64,
    ) -> Result<Value, Value> {
        let session = AssistantSession {
            token_id: "tok-%1".into(),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
            },
            label: "test".into(),
            expires_ms: None,
        };
        let args = ExecRunArgs {
            cwd: "~".into(),
            command: command.into(),
            timeout_s: Some(timeout_s),
            machine: Some(machine.into()),
            name: None,
            ready: None,
            ..Default::default()
        };
        let result = MuqunMcp::new(state.clone(), session)
            .exec_run(Parameters(args))
            .await
            .unwrap();
        let result = serde_json::to_value(result).unwrap();
        let body = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        if result["isError"] == true {
            Err(body)
        } else {
            Ok(body)
        }
    }

    /// The body `tasks.delegate(machine, goal)` answers: `Ok` unless it is an error.
    pub(crate) async fn delegate_as(
        state: &AppState,
        machine: &str,
        goal: &str,
    ) -> Result<Value, Value> {
        let session = AssistantSession {
            token_id: "tok-%1".into(),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
            },
            label: "test".into(),
            expires_ms: None,
        };
        let args = DelegateArgs {
            goal: goal.into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: Some(machine.into()),
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
            ..Default::default()
        };
        let result = MuqunMcp::new(state.clone(), session)
            .tasks_delegate(Parameters(args))
            .await
            .unwrap();
        let result = serde_json::to_value(result).unwrap();
        let body = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        if result["isError"] == true {
            Err(body)
        } else {
            Ok(body)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agents::domain::{AgentPart, TimelineItem, TimelineRole};
    use crate::mcp::tokens::TokenBinding;
    use crate::test_support::{output_state, test_state, DispatchError, FakeAgent, FakeHerdr};

    const ASID: &str = "opencode_new";

    fn session(pane_id: &str) -> AssistantSession {
        AssistantSession {
            token_id: format!("tok-{pane_id}"),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: pane_id.into(),
            },
            label: "test".into(),
            expires_ms: None,
        }
    }

    /// The one JSON text block of `result`, its body, and whether it is an error.
    fn answer(result: Result<CallToolResult, ErrorData>) -> (bool, String, Value) {
        let result = serde_json::to_value(result.unwrap()).unwrap();
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "{result}");
        let text = content[0]["text"].as_str().unwrap().to_owned();
        let body = serde_json::from_str(&text).unwrap();
        (result["isError"] == true, text, body)
    }

    fn assistant_text(seq: u64, text: String) -> TimelineItem {
        TimelineItem {
            id: format!("part-{seq}"),
            message_id: "m1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text { text },
            seq,
            updated_ms: 0,
            ordinal: seq as _,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    /// Attach an OpenCode fake whose new session exists, and delegate a task
    /// to it as `mcp`.
    async fn delegated(agent: FakeAgent, mcp: &MuqunMcp) -> String {
        mcp.state
            .agent_runtime
            .attach_for_test(agent.with_sessions(&[(ASID, 1)]).manager())
            .await;
        let args = DelegateArgs {
            goal: "fix the build".into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: None,
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
            ..Default::default()
        };
        let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
        assert!(!error, "{body}");
        body["task_id"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn exec_run_returns_a_handle_after_timeout() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mcp = MuqunMcp::new(output_state(&herdr), session("%1"));
        let args = ExecRunArgs {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            command: "sleep 60".into(),
            timeout_s: Some(1),
            machine: None,
            name: None,
            ready: None,
            ..Default::default()
        };
        let (error, _, body) = answer(mcp.exec_run(Parameters(args)).await);
        assert!(!error, "{body}");
        assert_eq!(body["state"], "working", "{body}");
        assert!(body["task_id"].as_str().unwrap().starts_with("t_"));
        assert_eq!(body["exit_code"], Value::Null);
        assert_eq!(
            body["pane"],
            json!({ "session_id": "default", "pane_id": "w1:p9" })
        );
    }

    #[tokio::test]
    async fn the_timeline_of_a_command_is_an_invalid_argument() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mcp = MuqunMcp::new(output_state(&herdr), session("%1"));
        let args = ExecRunArgs {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            command: "sleep 60".into(),
            timeout_s: Some(1),
            machine: None,
            name: None,
            ready: None,
            ..Default::default()
        };
        let (_, _, run) = answer(mcp.exec_run(Parameters(args)).await);
        let args = ReadArgs {
            task_id: Some(run["task_id"].as_str().unwrap().into()),
            what: What::Timeline,
            cursor: None,
            ..Default::default()
        };
        let (error, _, body) = answer(mcp.tasks_read(Parameters(args)).await);
        assert!(error);
        assert_eq!(body["error"], "invalid_arguments", "{body}");
    }

    #[tokio::test]
    async fn tasks_read_of_someone_elses_task_says_not_found() {
        let owner = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        let id = delegated(FakeAgent::new("opencode"), &owner).await;
        let other = MuqunMcp::new(owner.state.clone(), session("%2"));
        let args = ReadArgs {
            task_id: Some(id),
            what: What::Summary,
            cursor: None,
            ..Default::default()
        };
        let (error, _, body) = answer(other.tasks_read(Parameters(args)).await);
        assert!(error);
        assert_eq!(body["error"], "task_not_found", "{body}");
        assert!(body["message"].is_string());
    }

    #[tokio::test]
    async fn protocol_task_does_not_complete_an_unconfirmed_idle_bot() {
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        let id = TaskId(delegated(FakeAgent::new("opencode"), &mcp).await);
        let mut task = mcp.state.tasks.get_for_test(&id).await;
        task.state = crate::tasks::domain::TaskState::IdleUnconfirmed;
        task.summary = Some("Still needs verification".into());
        let unconfirmed = task_to_mcp_detailed(&task);
        assert!(matches!(unconfirmed.payload, TaskPayload::Working));
        task.state = crate::tasks::domain::TaskState::Done;
        assert!(matches!(
            task_to_mcp_detailed(&task).payload,
            TaskPayload::Completed { .. }
        ));
    }

    #[tokio::test]
    async fn summary_cursor_avoids_repeated_content_but_keeps_new_results() {
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        let id = TaskId(delegated(FakeAgent::new("opencode"), &mcp).await);
        let read = |cursor| {
            mcp.tasks_read(Parameters(ReadArgs {
                task_id: Some(id.0.clone()),
                what: What::Summary,
                cursor,
                ..Default::default()
            }))
        };
        let (_, _, first) = answer(read(None).await);
        let cursor = first["cursor"].as_u64().unwrap();
        let (_, _, unchanged) = answer(read(Some(cursor)).await);
        assert_eq!(unchanged["unchanged"], true);
        assert!(unchanged.get("goal").is_none());
        mcp.state
            .tasks
            .complete(&id, "Built and verified with all details", Outcome::Done)
            .await
            .unwrap();
        let (_, _, changed) = answer(read(Some(cursor)).await);
        assert_eq!(changed["state"], "done");
        assert_eq!(changed["summary"], "Built and verified with all details");
        assert!(changed.get("unchanged").is_none());
        assert_ne!(changed["cursor"], first["cursor"]);
        let (_, _, reread) = answer(read(None).await);
        assert_eq!(changed, reread);
    }

    #[tokio::test]
    async fn reading_or_waiting_acknowledges_only_the_actual_parent() {
        use crate::tasks::domain::NoticeTarget;
        for mode in ["wait", "batch", "read"] {
            let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
            let id = TaskId(delegated(FakeAgent::new("opencode"), &mcp).await);
            mcp.state
                .tasks
                .complete(&id, "Built and verified", Outcome::Done)
                .await
                .unwrap();
            for (pane, expected_pending) in [("%2", 1), ("%1", 0)] {
                mcp.state
                    .tasks
                    .notify(
                        &id,
                        &NoticeTarget::Pane {
                            session_id: "default".into(),
                            pane_id: pane.into(),
                        },
                    )
                    .await;
                let response = if mode == "read" {
                    mcp.tasks_read(Parameters(ReadArgs {
                        task_id: Some(id.0.clone()),
                        what: What::Summary,
                        cursor: None,
                        ..Default::default()
                    }))
                    .await
                } else {
                    mcp.tasks_wait(Parameters(WaitArgs {
                        task_id: (mode == "wait").then(|| id.0.clone()),
                        task_ids: (mode == "batch").then(|| vec![id.0.clone()]),
                        name: None,
                        timeout_s: Some(1),
                        wait_for: None,
                    }))
                    .await
                };
                let (error, _, body) = answer(response);
                assert!(!error, "{body}");
                let body = if mode == "batch" {
                    &body["tasks"][0]
                } else {
                    &body
                };
                assert_eq!(body["summary"], "Built and verified");
                assert_eq!(body["state"], "done");
                assert_eq!(
                    mcp.state.tasks.pending_notices(0, 10).await.unwrap().len(),
                    expected_pending
                );
            }
        }
    }

    #[tokio::test]
    async fn a_session_without_a_task_is_told_to_ignore_the_protocol() {
        // No task in this pane: tasks.read says so plainly, and
        // tasks.complete answers not found without asking for a marker.
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%9"));
        let args = ReadArgs {
            task_id: None,
            what: What::Summary,
            cursor: None,
            ..Default::default()
        };
        let (error, _, body) = answer(mcp.tasks_read(Parameters(args)).await);
        assert!(!error, "{body}");
        assert!(
            body["your_task"].is_null() && body["note"] == NO_TASK,
            "{body}"
        );
        let args = CompleteArgs {
            summary: "done".into(),
            outcome: Outcome::Done,
            task_id: None,
            ..Default::default()
        };
        let (error, _, body) = answer(mcp.tasks_complete(Parameters(args)).await);
        assert!(error);
        assert_eq!(body["error"], "task_not_found", "{body}");
        assert!(!body["message"]
            .as_str()
            .unwrap()
            .contains("MUQUN_TASK_DONE:"));
    }

    /// A legacy shared credential cannot turn observed task attribution into
    /// authorization to start another session with owner-level credentials.
    #[tokio::test]
    async fn a_delegation_from_a_tracked_agent_session_names_its_parent() {
        let state = test_state("admin", Vec::new());
        let call = serde_json::from_value(json!({
            "id": "c1", "name": "muqun_tasks_delegate", "input": { "goal": "sub goal" },
            "state": "running", "status": "running"
        }))
        .unwrap();
        let mut item = assistant_text(1, String::new());
        item.part = AgentPart::Tool(call);
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.session_timelines.insert(ASID.into(), vec![item]);
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let agent_token = AssistantSession {
            token_id: "tok".into(),
            binding: TokenBinding::Agent {
                agent_id: "opencode".into(),
            },
            label: "opencode".into(),
            expires_ms: None,
        };
        let device = crate::tasks::domain::Requested {
            forwarding: crate::tasks::domain::ForwardingContext::Unknown,
            by: crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Device,
                id: "d1".into(),
            },
            origin: crate::tasks::domain::TaskOrigin::Device,
            parent: None,
            name: Some("phone".into()),
            server_id: None,
        };
        let goal = DelegateArgs {
            goal: "parent goal".into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: None,
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
            ..Default::default()
        }
        .request("srv-coding", "coding", &[])
        .unwrap();
        let parent = state.tasks.delegate(&state, device, goal).await.unwrap();

        let mcp = MuqunMcp::new(state, agent_token);
        let args = DelegateArgs {
            goal: "sub goal".into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: None,
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
            ..Default::default()
        };
        let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
        assert!(error, "{body}");
        assert_eq!(body["error"], "delegation_scope_unsupported");
        assert!(!parent.task_id.is_empty());
    }

    /// An agent learns the linked computers from fleet.describe and
    /// fleet.list, answered at once from what this gateway last heard (a
    /// peer not checked lately is `null` until a check in the background
    /// answers), and, from its own task, which of them the user named.
    #[tokio::test]
    async fn an_agent_sees_the_linked_computers_and_the_ones_the_user_named() {
        use crate::fleet::peers::Peer;
        use crate::tasks::domain::{PrincipalKind, Task, TaskKind, TaskOrigin, TaskState};

        let herdr = FakeHerdr::start(vec!["$ "]);
        let state = output_state(&herdr);
        let now = crate::tasks::domain::now_ms();
        let manifest = json!({
            "machineId": "srv-mini", "label": "mini", "os": "macos", "suitableFor": ["ios-build"],
            "tasks": { "active": 2, "waiting": 0 },
            "agents": [{ "id": "opencode", "kind": "opencode", "status": "connected", "modes": [], "modelCount": 3 }],
        });
        // old answers a ping but has no manifest to give (an older gateway);
        // slow takes connections and never answers.
        let old = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_url = format!("http://{}", old.local_addr().unwrap());
        let router = axum::Router::new()
            .route(
                "/api/tasks",
                axum::routing::get(|| async { axum::Json(json!({ "tasks": [] })) }),
            )
            .route(
                "/api/capabilities",
                axum::routing::get(|| async { axum::Json(json!({ "capabilities": [] })) }),
            );
        tokio::spawn(async move { axum::serve(old, router).await });
        let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_url = format!("http://{}", slow.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = slow.accept().await {
                held.push(socket);
            }
        });
        // nas never answered: nothing is known of it yet; pinged, 127.0.0.1:9 refuses at once.
        let refused = "http://127.0.0.1:9".to_owned();
        // gone answered invalid_token last: not offline, unauthorized.
        for (id, name, seen, url, unauthorized) in [
            ("srv-mini", "mini", Some(now), &refused, false),
            ("srv-nas", "nas", None, &refused, false),
            ("srv-old", "old", None, &old_url, false),
            ("srv-slow", "slow", None, &slow_url, false),
            ("srv-gone", "gone", Some(now), &refused, true),
        ] {
            state
                .peers
                .store_for_test(Peer {
                    peer_id: format!("peer-{name}"),
                    server_id: id.into(),
                    name: name.into(),
                    url: url.clone(),
                    token: "t".into(),
                    device_id: "d".into(),
                    transport_key: None,
                    transport_min_version: 1,
                    added_ms: 0,
                    last_seen_ms: seen,
                    capabilities: vec!["fleet_peers".into()],
                    manifest: seen.map(|_| manifest.clone()),
                    unauthorized,
                })
                .await;
        }
        let mcp = MuqunMcp::new(state.clone(), session("%1"));

        let describe = |machine: Option<&str>| {
            let machine = machine.map(str::to_owned);
            let mcp = mcp.clone();
            async move {
                answer(
                    mcp.fleet_describe(Parameters(DescribeArgs { machine }))
                        .await,
                )
            }
        };
        let (error, _, body) = describe(None).await;
        assert!(!error, "{body}");
        let peers: Vec<_> = body["peers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|peer| {
                (
                    peer["name"].clone(),
                    peer["reachable"].clone(),
                    peer["suitableFor"].clone(),
                )
            })
            .collect();
        assert_eq!(
            peers,
            [
                (json!("gone"), json!(false), json!(["ios-build"])),
                (json!("mini"), json!(true), json!(["ios-build"])),
                (json!("nas"), Value::Null, json!([])),
                (json!("old"), Value::Null, json!([])),
                (json!("slow"), Value::Null, json!([])),
            ]
        );
        assert_eq!(body["peers"][0]["unauthorized"], true);
        assert_eq!(body["peers"][0]["agents"][0]["id"], "opencode");

        for (machine, expected) in [
            ("MINI", Ok("srv-mini")),
            ("srv-mini", Ok("srv-mini")),
            ("nas", Err("machine_unreachable")),
            ("printer", Err("machine_unknown")),
            ("old", Err("manifest_unavailable")),
        ] {
            let (error, _, body) = describe(Some(machine)).await;
            match expected {
                Ok(id) => assert_eq!(
                    (error, body["machineId"].as_str()),
                    (false, Some(id)),
                    "{machine}: {body}"
                ),
                Err(code) => assert_eq!(
                    (error, body["error"].as_str()),
                    (true, Some(code)),
                    "{machine}: {body}"
                ),
            }
        }

        // slow's check runs in the background (3 s): it holds up nothing.
        let started = std::time::Instant::now();
        let (_, _, listed) = answer(mcp.fleet_list().await);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let machines: Vec<_> = listed["machines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["label"].clone(),
                    m["online"].clone(),
                    m["state"].clone(),
                    m["tasksActive"].clone(),
                )
            })
            .collect();
        assert_eq!(machines[0].2, json!("online"), "this computer");
        assert_eq!(
            machines[1..],
            [
                // Told apart from an offline one: it is there, refusing.
                (json!("gone"), json!(false), json!("unauthorized"), json!(2)),
                (json!("mini"), json!(true), json!("online"), json!(2)),
                (json!("nas"), json!(false), json!("offline"), json!(0)),
                (json!("old"), json!(true), json!("online"), json!(0)),
                (json!("slow"), Value::Null, json!("unknown"), json!(0)),
            ]
        );

        // The phone opened a task naming mini; the agent in its pane reads it
        // without knowing its id. Another pane's agent finds no task of its own.
        let task = Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "fix the build".into(),
            cwd: None,
            binding: TaskBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
                tab_id: None,
                shell_pid: None,
                agent_id: Some("claude".into()),
                agent_job: None,
                model: None,
                variant: None,
                agent_session_id: None,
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
            label: None,
            requester_name: Some("phone".into()),
            session_title: None,
            mentions: vec!["mini".into()],
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        let id = state.tasks.insert_for_test(&task).await;
        for (pane, task_id, expected) in [
            ("%1", None, Ok(json!(["mini"]))),
            ("%1", Some(id.0.clone()), Ok(json!(["mini"]))),
            ("%2", Some(id.0.clone()), Err("task_not_found")),
        ] {
            let mcp = MuqunMcp::new(state.clone(), session(pane));
            let args = ReadArgs {
                task_id: task_id.clone(),
                what: What::Summary,
                cursor: None,
                ..Default::default()
            };
            let (error, _, body) = answer(mcp.tasks_read(Parameters(args)).await);
            match expected {
                // Without a task_id the answer is `{your_task, when_finished}`.
                Ok(mentions) => assert_eq!(
                    (
                        error,
                        match task_id {
                            None => &body["your_task"]["mentions"],
                            Some(_) => &body["mentions"],
                        }
                    ),
                    (false, &mentions),
                    "{pane} {task_id:?}: {body}"
                ),
                Err(code) => assert_eq!(
                    (error, body["error"].as_str()),
                    (true, Some(code)),
                    "{pane}: {body}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn output_is_clipped_at_16_kib() {
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        // 40 KiB of one assistant message, in 2 KiB parts.
        let timeline = (1..=20)
            .map(|seq| assistant_text(seq, format!("{seq}:{}", "x".repeat(2048))))
            .collect();
        let id = delegated(FakeAgent::new("opencode").with_timeline(timeline), &mcp).await;
        let args = ReadArgs {
            task_id: Some(id),
            what: What::Timeline,
            cursor: None,
            ..Default::default()
        };
        let (error, text, body) = answer(mcp.tasks_read(Parameters(args)).await);
        assert!(!error, "{body}");
        assert_eq!(body["truncated"], true);
        assert!(text.len() <= MAX_RESULT_BYTES, "{} bytes", text.len());
        assert_eq!(body["cursor"], 20);
        // The newest items are the ones kept.
        let items = body["items"].as_array().unwrap();
        assert!(items.len() < 20);
        assert!(items.last().unwrap()["text"]
            .as_str()
            .unwrap()
            .starts_with("…"));
    }

    /// A manifest with thousands of models (OpenCode's catalog) still answers.
    #[tokio::test]
    async fn fleet_describe_answers_under_16_kib_with_a_3000_model_catalog() {
        let mut agent = FakeAgent::new("opencode");
        agent.catalog.models = (0..3000)
            .map(|i| {
                let model = json!({ "id": format!("model-{i}"), "name": format!("Model {i}"), "provider_id": "p" });
                serde_json::from_value(model).unwrap()
            })
            .collect();
        agent.catalog.modes = ["build", "plan"]
            .iter()
            .map(|id| serde_json::from_value(json!({ "id": id, "name": id })).unwrap())
            .collect();
        let mut state = test_state("admin", Vec::new());
        state.agent_runtime = crate::agents::AgentRuntime::with_configs(
            crate::agents::runtime::OpencodeConfig {
                enabled: true,
                autostart: false,
                binary: None,
            },
            Default::default(),
            Default::default(),
            None,
        );
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let mcp = MuqunMcp::new(state, session("%1"));
        let full = mcp.state.fleet.manifest(&mcp.state).await;
        let models: usize = full.agents.iter().map(|a| a.models.len()).sum();
        assert_eq!(models, 3000, "the fake catalog reaches the manifest");
        assert!(json!(full).to_string().len() > MAX_RESULT_BYTES);

        let args = DescribeArgs { machine: None };
        let (error, text, body) = answer(mcp.fleet_describe(Parameters(args)).await);
        assert!(!error, "{body}");
        assert!(text.len() < MAX_RESULT_BYTES, "{} bytes", text.len());
        let opencode = body["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["id"] == "opencode")
            .unwrap();
        assert_eq!(opencode["modelCount"], 3000, "{opencode}");
        assert_eq!(opencode["modes"], json!(["build", "plan"]));
        let listed_models = opencode["models"].as_array().expect("top models summary");
        assert_eq!(listed_models.len(), 10, "{opencode}");
        assert_eq!(listed_models[0], "p/model-0");
    }

    #[test]
    fn waits_and_delegations_are_checked_before_anything_runs() {
        for (asked, slice) in [(None, 30), (Some(600), 45), (Some(0), 1)] {
            assert_eq!(wait_slice(asked), Duration::from_secs(slice), "{asked:?}");
        }
        let long = "v".repeat(257);
        // (arguments, the variant the request carries; `None` when refused)
        for (args, variant) in [
            (
                json!({ "goal": "g", "model": "openai/gpt-6", "variant": "high", "later": true }),
                Some(Some("high")),
            ),
            (json!({ "goal": "g" }), Some(None)),
            (json!({ "goal": "g", "model": "m", "variant": "" }), None),
            (json!({ "goal": "g", "model": "m", "variant": "  " }), None),
            (json!({ "goal": "g", "model": "m", "variant": long }), None),
            (json!({ "goal": "g", "agent_id": "" }), None),
            (json!({ "goal": "g", "mode": long }), None),
            // A directory is checked on the computer that runs the task.
            (json!({ "goal": "g", "cwd": "~/src" }), None),
            (
                json!({ "goal": "g", "cwd": "~/src", "machine": "Coding" }),
                None,
            ),
            (
                json!({ "goal": "g", "cwd": "~/src", "machine": "mini" }),
                Some(None),
            ),
        ] {
            let parsed: DelegateArgs = serde_json::from_value(args.clone()).unwrap();
            let request = parsed.request("srv-coding", "coding", &[]).ok();
            assert_eq!(
                request.map(|request| request.variant),
                variant.map(|variant| variant.map(str::to_owned)),
                "{args}"
            );
        }
    }

    #[test]
    fn a_large_array_loses_its_tail_before_strings_are_clipped() {
        let ids: Vec<String> = (0..3000).map(|i| format!("model-{i}")).collect();
        let (error, text, body) = answer(Ok(ok(json!({ "note": "keep me", "ids": ids }))));
        assert!(!error);
        assert!(text.len() <= MAX_RESULT_BYTES);
        assert_eq!(body["truncated"], true);
        assert_eq!(body["note"], "keep me");
        let kept = body["ids"].as_array().unwrap();
        assert!(kept.len() > 1000 && kept.len() < 3000, "{}", kept.len());
        assert_eq!(kept[0], "model-0");
    }

    #[test]
    fn a_long_string_keeps_its_end_and_is_marked() {
        let long = json!({ "stdout_tail": format!("{}end", "y".repeat(40_000)) });
        let (error, text, body) = answer(Ok(ok(long)));
        assert!(!error);
        assert!(text.len() <= MAX_RESULT_BYTES);
        assert_eq!(body["truncated"], true);
        assert!(body["stdout_tail"].as_str().unwrap().ends_with("yend"));
        let (_, _, small) = answer(Ok(ok(json!({ "a": 1 }))));
        assert_eq!(small, json!({ "a": 1 }));
    }

    #[test]
    fn tool_results_carry_structured_content() {
        let success = serde_json::to_value(ok(json!({ "a": 1 }))).unwrap();
        assert_eq!(success["structuredContent"], json!({ "a": 1 }));
        assert_eq!(success["isError"], false);
        let error = serde_json::to_value(fail("bad", "no")).unwrap();
        assert_eq!(error["isError"], true);
        assert_eq!(
            error["structuredContent"],
            json!({ "error": "bad", "message": "no" })
        );
    }

    #[test]
    fn tool_names_keep_their_dots_in_tools_list() {
        let mut names: Vec<String> = MuqunMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "exec.run",
                "files.present",
                "files.transfer",
                "fleet.describe",
                "fleet.list",
                "git.sync",
                "hub.call_tool",
                "hub.search_tools",
                "sessions.list",
                "sessions.move",
                "sessions.read",
                "sessions.send",
                "skills.read",
                "tasks.cancel",
                "tasks.complete",
                "tasks.delegate",
                "tasks.read",
                "tasks.send",
                "tasks.wait"
            ]
        );
        for name in &names {
            let alias = underscore_tool_name(name)
                .unwrap_or_else(|| panic!("missing underscore alias for {name}"));
            assert_eq!(canonical_tool_name(alias), Some(name.as_str()));
            let prefixed = format!("mcp_muqun_{alias}");
            assert!(
                prefixed.len() <= 64
                    && prefixed
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "invalid strict host tool name: {prefixed}"
            );
        }
    }

    /// A send to a run's task that waits for its next attempt is refused
    /// with a code a model can act on.
    #[tokio::test]
    async fn a_send_between_attempts_answers_between_attempts() {
        use crate::tasks::domain::{Task, TaskBinding, TaskKind, TaskOrigin, TaskState};
        let state = test_state("admin", Vec::new());
        let now = crate::tasks::domain::now_ms();
        let task = Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "g".into(),
            cwd: None,
            binding: TaskBinding::AgentSession {
                agent_id: "opencode".into(),
                asid: "ses_old".into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Assistant,
                id: TokenBinding::Agent {
                    agent_id: "opencode".into(),
                }
                .owner_key(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        let id = state.tasks.insert_for_test(&task).await;
        state.tasks.assign_run(&id, "run-1").await.unwrap();
        let task_id = id.0.clone();
        state
            .db
            .call(move |c| {
                c.execute(
                    "INSERT INTO task_attempts(task_id, n, agent, asid, started_ms, ended_ms, \
                     end_reason) VALUES(?1, 1, 'opencode', 'ses_old', 1, 2, 'quota')",
                    [task_id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let session = AssistantSession {
            token_id: "tok".into(),
            binding: TokenBinding::Agent {
                agent_id: "opencode".into(),
            },
            label: "opencode".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(state.clone(), session);

        let (error, _, body) = answer(
            mcp.tasks_send(Parameters(SendArgs {
                task_id: id.0.clone(),
                message: "carry on".into(),
                delivery: None,
                barrier_group: None,
                ..Default::default()
            }))
            .await,
        );

        assert!(error);
        assert_eq!(body["error"], "between_attempts");
    }

    /// Another session under the same agent token cancelling a child is not
    /// its parent: the parent session is still told.
    #[tokio::test]
    async fn a_cancel_from_another_session_is_still_told_to_the_parent() {
        use crate::agents::domain::{AgentPart, TimelineItem, TimelineRole};
        use crate::tasks::domain::{NoticeTarget, Task, TaskKind, TaskOrigin, TaskState};
        let state = test_state("admin", Vec::new());
        let child = Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "g".into(),
            cwd: None,
            binding: TaskBinding::None,
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Assistant,
                id: TokenBinding::Agent {
                    agent_id: "opencode".into(),
                }
                .owner_key(),
            },
            created_ms: crate::tasks::domain::now_ms(),
            updated_ms: crate::tasks::domain::now_ms(),
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        let id = state.tasks.insert_for_test(&child).await;
        let running: crate::agents::domain::ToolCall = serde_json::from_value(serde_json::json!({
            "id": "c1", "name": "muqun_tasks_cancel", "input": { "task_id": id.0 },
            "state": "running", "status": "running"
        }))
        .unwrap();
        let mut agent =
            FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1), ("ses_other", 1)]);
        agent.session_timelines.insert(
            "ses_other".into(),
            vec![TimelineItem {
                id: "p1".into(),
                message_id: "m1".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Tool(running),
                seq: 1,
                updated_ms: 0,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
        );
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let busy = crate::agents::domain::AgentDomainEvent::StatusChanged {
            asid: crate::agents::domain::AgentSessionId("ses_other".into()),
            status: crate::agents::domain::AgentSessionStatus::Busy,
            error: None,
            seq: 1,
        };
        state.tasks.follow(&state, &busy).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        state.tasks.notify(&id, &parent).await;
        let session = AssistantSession {
            token_id: "tok".into(),
            binding: TokenBinding::Agent {
                agent_id: "opencode".into(),
            },
            label: "opencode".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(state.clone(), session);
        let (error, _, cancelled) = answer(
            mcp.tasks_cancel(Parameters(CancelArgs {
                task_id: id.0.clone(),
                name: None,
            }))
            .await,
        );
        assert!(!error, "{cancelled}");
        assert_eq!(
            state.tasks.pending_notices(0, 10).await.unwrap().len(),
            1,
            "the parent session is still told"
        );
    }

    /// The ACP adapter fake for [`a_native_acp_session_completes_its_own_task`]:
    /// its one prompt reports a muqun `tasks.complete` call the way
    /// `claude-agent-acp` does (`pending`, no `in_progress`) and stays open.
    const ACP_CALLER: &str = r#"#!/usr/bin/env python3
import json, sys
def send(value): print(json.dumps(value), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    method = message.get('method')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'protocolVersion': 1, 'agentCapabilities': {}, 'authMethods': []}})
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'sessionId': '00000000-0000-4000-8000-0000000000cc'}})
    elif method == 'session/prompt':
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': message['params']['sessionId'], 'update': {
            'sessionUpdate': 'tool_call', 'toolCallId': 'toolu_1', 'name': 'mcp__muqun__tasks_complete', 'kind': 'other',
            'title': 'tasks.complete', 'status': 'pending', 'rawInput': {'summary': 'Replied PONG.'}}}})
    elif 'id' in message:
        send({'jsonrpc': '2.0', 'id': message['id'], 'error': {'code': -32601, 'message': 'unsupported'}})
"#;

    /// A Home task bound to a native ACP session (Claude Code here; Cursor
    /// and Antigravity share the driver and the agent-bound token): the
    /// session's own `tasks.complete` call finds and ends that task, and a
    /// call the session is not making does not.
    #[tokio::test]
    async fn a_native_acp_session_completes_its_own_task() {
        use crate::agents::ports::agent::AgentPort;
        use crate::tasks::domain::{
            now_ms, PrincipalKind, Task, TaskBinding, TaskChange, TaskId, TaskKind, TaskOrigin,
            TaskPrincipal, TaskState,
        };
        use std::os::unix::fs::PermissionsExt;
        for (summary, completes) in [("Replied PONG.", true), ("Something else.", false)] {
            let directory =
                crate::test_state_dir().join(format!("acp-task-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let fake = directory.join("fake-claude-agent-acp");
            std::fs::write(&fake, ACP_CALLER).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cwd = directory.to_string_lossy().into_owned();
            let state = test_state("admin", Vec::new());
            let (tx, _) = tokio::sync::broadcast::channel(64);
            let (manager, driver) = crate::agents::manager::AgentManager::connect_claude(
                fake.to_string_lossy().into_owned(),
                cwd.clone(),
                None,
                tx,
            );
            state
                .agent_runtime
                .attach_for_test(std::sync::Arc::new(manager))
                .await;
            let info = driver.create_session(Some(&cwd), None, None).await.unwrap();
            let asid = info.asid.0.clone();
            let now = now_ms();
            let task = Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "Reply with exactly PONG".into(),
                cwd: Some(cwd.clone()),
                binding: TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: asid.clone(),
                },
                state: TaskState::Queued,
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
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            };
            let id = state.tasks.insert_for_test(&task).await;
            let working = TaskChange {
                to: TaskState::Working,
                source: "test".into(),
                ..Default::default()
            };
            state.tasks.move_to(&id, working).await.unwrap();
            driver
                .send_prompt(&asid, "Reply with exactly PONG", &[], None)
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !driver
                    .get_timeline(&asid, 20)
                    .await
                    .unwrap()
                    .iter()
                    .any(|item| matches!(&item.part, AgentPart::Tool(_)))
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the adapter reported its tool call");

            let token = AssistantSession {
                token_id: "tok-claude".into(),
                binding: TokenBinding::Agent {
                    agent_id: "claude".into(),
                },
                label: "claude (native sessions)".into(),
                expires_ms: None,
            };
            let args = CompleteArgs {
                summary: summary.into(),
                outcome: Outcome::Done,
                task_id: None,
                ..Default::default()
            };
            let (error, _, body) = answer(
                MuqunMcp::new(state.clone(), token)
                    .tasks_complete(Parameters(args))
                    .await,
            );
            let now = state.tasks.task(&id).await.unwrap().unwrap().state;
            if completes {
                assert!(!error, "{body}");
                assert_eq!(now, TaskState::Done, "{body}");
            } else {
                assert_eq!(body["error"], "task_not_found", "{body}");
                assert_eq!(now, TaskState::Working);
            }
            driver.shutdown().await;
        }
    }

    /// A long-running command (a server) through exec.run on a real
    /// terminal: the start returns once it says it is up, with a handle; a
    /// later session of the same agent finds it by name, reads its newer
    /// output and stops it; a second start under a running name is refused.
    #[cfg(herdr_core_embedded)]
    #[tokio::test]
    async fn a_named_server_is_started_found_again_read_and_stopped() {
        use crate::terminal::backend::herdr_core::test_core::TestCore;
        let core = TestCore::start();
        let mut state = test_state("admin", Vec::new());
        state.config.sessions[0].socket_path = core.socket().to_string_lossy().into_owned();
        let token = |id: &str| AssistantSession {
            token_id: id.into(),
            binding: TokenBinding::Runtime {
                agent_id: "claude".into(),
            },
            label: "claude (native sessions)".into(),
            expires_ms: None,
        };
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let start = |mcp: MuqunMcp, command: &'static str| {
            let cwd = cwd.clone();
            async move {
                answer(
                    mcp.exec_run(Parameters(ExecRunArgs {
                        cwd,
                        command: command.into(),
                        timeout_s: Some(30),
                        machine: None,
                        name: Some("web".into()),
                        ready: Some("LISTENING-ON-4242".into()),
                        ..Default::default()
                    }))
                    .await,
                )
            }
        };
        let server = "echo booting; sleep 1; echo LISTENING-ON-4242; \
                      while true; do sleep 1; echo tick-$(date +%s); done";
        let began = std::time::Instant::now();
        let (error, _, started) = start(MuqunMcp::new(state.clone(), token("first")), server).await;
        assert!(!error, "{started}");
        assert!(
            began.elapsed() < std::time::Duration::from_secs(20),
            "returned once up"
        );
        assert_eq!(started["ready"], true, "{started}");
        assert_eq!(started["state"], "working", "{started}");
        assert_eq!(started["name"], "web");
        let task_id = started["task_id"].as_str().unwrap().to_owned();

        // A later session of the same agent: the same name is refused...
        let later = MuqunMcp::new(state.clone(), token("second"));
        let (error, _, again) = start(later.clone(), "echo second").await;
        assert!(error, "{again}");
        assert_eq!(again["error"], "name_in_use");
        assert_eq!(again["task_id"], task_id);
        // ...and found by name, its newer output readable.
        let (_, _, listed) = answer(
            later
                .tasks_read(Parameters(ReadArgs {
                    task_id: None,
                    what: What::Commands,
                    cursor: None,
                    ..Default::default()
                }))
                .await,
        );
        assert_eq!(listed["commands"][0]["task_id"], task_id, "{listed}");
        assert_eq!(listed["commands"][0]["state"], "working", "{listed}");
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let (error, _, peek) = answer(
            later
                .tasks_wait(Parameters(WaitArgs {
                    name: Some("web".into()),
                    task_id: None,
                    task_ids: None,
                    wait_for: None,
                    timeout_s: Some(1),
                }))
                .await,
        );
        assert!(!error, "{peek}");
        assert_eq!(peek["state"], "working", "{peek}");
        assert!(
            peek["stdout_tail"].as_str().unwrap().contains("tick-"),
            "{peek}"
        );

        // Stopped by name: the task is cancelled and the loop no longer runs.
        let (error, _, cancelled) = answer(
            later
                .tasks_cancel(Parameters(CancelArgs {
                    task_id: String::new(),
                    name: Some("web".into()),
                }))
                .await,
        );
        assert!(!error, "{cancelled}");
        assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
        let task = state.tasks.task(&TaskId(task_id)).await.unwrap().unwrap();
        let TaskBinding::Pane { pane_id, .. } = &task.binding else {
            panic!("{:?}", task.binding)
        };
        let backend = crate::terminal_backend(&state.config.sessions[0]);
        let read = || async {
            backend
                .read_pane(&crate::backend::ReadPane {
                    pane_id: crate::backend::PaneId::new(pane_id.as_str()),
                    source: crate::backend::OutputSource::RecentUnwrapped,
                    format: crate::backend::OutputFormat::Text,
                    lines: 50,
                    start: None,
                    end: None,
                })
                .await
                .unwrap()
                .text
        };
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let after = read().await;
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        assert_eq!(read().await, after, "no more ticks after the cancel");
        // The name is free again.
        let (error, _, restarted) = start(later, "echo LISTENING-ON-4242; sleep 30").await;
        assert!(!error, "{restarted}");
        assert_eq!(restarted["ready"], true);
    }

    #[tokio::test]
    async fn tasks_wait_batch_all_and_any_returns_compact_redacted_summary() {
        use crate::tasks::domain::{
            now_ms, PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal,
            TaskState,
        };
        let state = test_state("admin", Vec::new());
        let sess = session("%1");
        let owner = sess.binding.owner_key();
        let now = now_ms();
        let make_task = |goal: &str, state_val: TaskState, summary: Option<&str>| Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: goal.into(),
            cwd: None,
            binding: TaskBinding::None,
            state: state_val,
            summary: summary.map(str::to_owned),
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Assistant,
                id: owner.clone(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        let done_id = state
            .tasks
            .insert_for_test(&make_task(
                "task one",
                TaskState::Done,
                Some("Finished with token ghp_1234567890abcdefghijklmnop1234567890"),
            ))
            .await;
        let working_id = state
            .tasks
            .insert_for_test(&make_task("task two", TaskState::Working, None))
            .await;
        let mcp = MuqunMcp::new(state, sess);

        mcp.state
            .tasks
            .note_progress(
                &mcp.state,
                &working_id,
                "Checking with Bearer fake-secret-123456789",
            )
            .await;

        // wait_for = "any" returns immediately as soon as the done task settles.
        let (error, _, body) = answer(
            mcp.tasks_wait(Parameters(WaitArgs {
                name: None,
                task_id: None,
                task_ids: Some(vec![working_id.0.clone(), done_id.0.clone()]),
                wait_for: Some(WaitFor::Any),
                timeout_s: Some(5),
            }))
            .await,
        );
        assert!(!error, "{body}");
        assert_eq!(body["wait_for"], "any");
        assert_eq!(body["total"], 2);
        assert_eq!(body["settled_count"], 1);
        assert_eq!(body["all_settled"], false);
        let working = &body["tasks"][0];
        assert_eq!(working["task_id"], working_id.0);
        assert_eq!(working["progress"], "Checking with Bearer [REDACTED]");
        assert!(working["progress_updated_ms"].as_u64().unwrap() >= now);
        assert_eq!(working["updated_ms"], now);
        let done_entry = body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_id"] == done_id.0)
            .unwrap();
        let summary_str = done_entry["summary"].as_str().unwrap();
        assert!(!summary_str.contains("ghp_1234567890"), "{summary_str}");
        assert!(summary_str.contains("[REDACTED]"), "{summary_str}");

        // wait_for = "all" with two already-settled tasks returns all_settled = true.
        let (error, _, body_all) = answer(
            mcp.tasks_wait(Parameters(WaitArgs {
                name: None,
                task_id: None,
                task_ids: Some(vec![done_id.0.clone(), done_id.0.clone()]),
                wait_for: Some(WaitFor::All),
                timeout_s: Some(1),
            }))
            .await,
        );
        assert!(!error, "{body_all}");
        assert_eq!(body_all["wait_for"], "all");
        assert_eq!(body_all["total"], 1, "duplicate task_ids are deduplicated");
        assert_eq!(body_all["all_settled"], true);
    }

    #[tokio::test]
    async fn tasks_delegate_reuse_task_id_continues_warm_session() {
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        let first_id = delegated(FakeAgent::new("opencode"), &mcp).await;

        let (error, _, second) = answer(
            mcp.tasks_delegate(Parameters(DelegateArgs {
                goal: "apply the follow-up fix".into(),
                cwd: None,
                agent_id: None,
                mode: None,
                model: None,
                variant: None,
                machine: None,
                terminal: None,
                reuse_task_id: Some(first_id.clone()),
                barrier_group: None,
                ..Default::default()
            }))
            .await,
        );
        assert!(!error, "{second}");
        assert_ne!(second["task_id"].as_str().unwrap(), first_id);
        assert_eq!(second["binding"]["kind"], "agent_session");
        assert_eq!(second["binding"]["asid"], ASID);
    }

    #[tokio::test]
    async fn remote_named_server_e2ee_lifecycle_and_capability_gate() {
        use crate::fleet::peers::Peer;
        use crate::tasks::domain::{TaskKind, TaskState};
        use crate::test_support::{
            named, peer_router, required_test_state, sealed, serve, test_peer_device, FakeHerdr,
        };

        // 1. Set up linked peer "mini" with transport_encryption: required (E2EE v2) and a FakeHerdr terminal.
        let mini_herdr = FakeHerdr::start(vec!["booting...\n", "booting...\nREADY-ON-MINI\n"]);
        let peer_device = sealed(test_peer_device("dev-osk", "peer-tok-e2ee"));
        let transport_key = peer_device.transport_key.clone();
        let mut mini_state = named(
            required_test_state("mini-admin", vec![peer_device]),
            "srv-mini",
            "mini",
        );
        mini_state.config.sessions = vec![mini_herdr.session()];
        let mini_url = serve(peer_router(mini_state.clone())).await;

        let osk_state = named(test_state("osk-admin", Vec::new()), "srv-osk", "osk");
        let mini_peer = Peer {
            peer_id: "peer-mini".into(),
            server_id: "srv-mini".into(),
            name: "mini".into(),
            url: mini_url,
            token: "peer-tok-e2ee".into(),
            device_id: "dev-osk".into(),
            transport_key,
            transport_min_version: crate::transport::VERSION_V2,
            added_ms: 0,
            last_seen_ms: Some(crate::tasks::domain::now_ms()),
            capabilities: vec![],
            manifest: None,
            unauthorized: false,
        };
        osk_state.peers.store_for_test(mini_peer).await;

        let token = |id: &str| AssistantSession {
            token_id: id.into(),
            binding: TokenBinding::Runtime {
                agent_id: "claude".into(),
            },
            label: "claude (native sessions)".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(osk_state.clone(), token("first"));

        // Start a resident command on linked peer "mini" with name + ready.
        let (error, _, started) = answer(
            mcp.exec_run(Parameters(ExecRunArgs {
                cwd: "~".into(),
                command: "npm run dev".into(),
                timeout_s: Some(10),
                machine: Some("mini".into()),
                name: Some("remote-web".into()),
                ready: Some("READY-ON-MINI".into()),
                ..Default::default()
            }))
            .await,
        );
        assert!(!error, "{started}");
        assert_eq!(started["ready"], true, "{started}");
        assert_eq!(started["state"], "working", "{started}");
        assert_eq!(started["machine"], "mini", "{started}");
        assert_eq!(started["name"], "remote-web", "{started}");
        let task_id = started["task_id"].as_str().unwrap().to_owned();

        // Both osk's and mini's task lists show the active Command task with label/title "remote-web".
        let osk_tasks = osk_state.tasks.list_for(None, None, 20).await.unwrap();
        let osk_entry = osk_tasks
            .iter()
            .find(|t| t.task_id == task_id)
            .expect("osk mirror task listed");
        assert_eq!(osk_entry.kind, TaskKind::Command);
        assert_eq!(osk_entry.state, TaskState::Working);
        assert_eq!(osk_entry.label.as_deref(), Some("remote-web"));
        assert_eq!(osk_entry.title, "remote-web");

        let mini_tasks = mini_state.tasks.list_for(None, None, 20).await.unwrap();
        let mini_entry = mini_tasks
            .iter()
            .find(|t| t.label.as_deref() == Some("remote-web"))
            .expect("mini command task listed");
        assert_eq!(mini_entry.kind, TaskKind::Command);
        assert_eq!(mini_entry.state, TaskState::Working);
        assert_eq!(mini_entry.title, "remote-web");
        let mini_task_id = mini_entry.task_id.clone();

        // 2. Starting a second exec.run with the same name while running is refused with name_in_use + task_id.
        let later = MuqunMcp::new(osk_state.clone(), token("second"));
        let (error, _, duplicate) = answer(
            later
                .exec_run(Parameters(ExecRunArgs {
                    cwd: "~".into(),
                    command: "npm run dev".into(),
                    timeout_s: Some(10),
                    machine: Some("mini".into()),
                    name: Some("remote-web".into()),
                    ready: Some("READY-ON-MINI".into()),
                    ..Default::default()
                }))
                .await,
        );
        assert!(error, "{duplicate}");
        assert_eq!(duplicate["error"], "name_in_use", "{duplicate}");
        assert_eq!(duplicate["task_id"], task_id, "{duplicate}");

        // 3. tasks.read(what: "commands") lists "remote-web" with machine: "mini" and state: "working".
        let (error, _, listed) = answer(
            later
                .tasks_read(Parameters(ReadArgs {
                    task_id: None,
                    what: What::Commands,
                    cursor: None,
                    ..Default::default()
                }))
                .await,
        );
        assert!(!error, "{listed}");
        let cmd = listed["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "remote-web")
            .expect("remote-web in tasks.read(what: commands)");
        assert_eq!(cmd["task_id"], task_id, "{cmd}");
        assert_eq!(cmd["machine"], "mini", "{cmd}");
        assert_eq!(cmd["state"], "working", "{cmd}");

        // 4. Emit new output into mini's FakeHerdr pane and read it live via tasks.wait(name, timeout_s: 1).
        mini_herdr.set_screens(vec![
            "booting...\nREADY-ON-MINI\nlive-output-from-mini-9876\n",
        ]);
        let (error, _, peek) = answer(
            later
                .tasks_wait(Parameters(WaitArgs {
                    name: Some("remote-web".into()),
                    task_id: None,
                    task_ids: None,
                    wait_for: None,
                    timeout_s: Some(1),
                }))
                .await,
        );
        assert!(!error, "{peek}");
        assert_eq!(peek["state"], "working", "{peek}");
        assert!(
            peek["stdout_tail"]
                .as_str()
                .unwrap_or_default()
                .contains("live-output-from-mini-9876"),
            "{peek}"
        );

        // 5. tasks.cancel(name: "remote-web") sends ctrl+c to mini's pane and cancels both tasks.
        let (error, _, cancelled) = answer(
            later
                .tasks_cancel(Parameters(CancelArgs {
                    task_id: String::new(),
                    name: Some("remote-web".into()),
                }))
                .await,
        );
        assert!(!error, "{cancelled}");
        assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
        let ctrl_c_sent = mini_herdr.enters().iter().any(|call| {
            call["params"]["keys"]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|k| k == "ctrl+c"))
        });
        assert!(
            ctrl_c_sent,
            "expected ctrl+c on mini pane: {:?}",
            mini_herdr.enters()
        );

        let osk_after = osk_state
            .tasks
            .task(&TaskId(task_id.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(osk_after.state, TaskState::Cancelled);
        let mini_after = mini_state
            .tasks
            .task(&TaskId(mini_task_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mini_after.state, TaskState::Cancelled);

        // Starting "remote-web" again on mini is now allowed.
        let (error, _, restarted) = answer(
            later
                .exec_run(Parameters(ExecRunArgs {
                    cwd: "~".into(),
                    command: "npm run dev".into(),
                    timeout_s: Some(10),
                    machine: Some("mini".into()),
                    name: Some("remote-web".into()),
                    ready: Some("READY-ON-MINI".into()),
                    ..Default::default()
                }))
                .await,
        );
        assert!(!error, "{restarted}");
        assert_eq!(restarted["ready"], true, "{restarted}");
        assert_eq!(restarted["state"], "working", "{restarted}");
        assert_ne!(restarted["task_id"].as_str().unwrap(), task_id);

        // 6. Older peer lacking remote_named_commands_v1 returns feature_unsupported without creating a mirror task.
        let legacy_router = axum::Router::new()
            .route(
                "/api/capabilities",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "capabilities": ["agent_mcp"],
                        "transport_versions": [1, 2],
                    }))
                }),
            )
            .route(
                "/api/tasks",
                axum::routing::get(|| async { axum::Json(json!({ "tasks": [] })) }),
            );
        let legacy_peer = Peer {
            peer_id: "peer-legacy".into(),
            server_id: "srv-legacy".into(),
            name: "legacy".into(),
            url: serve(legacy_router).await,
            token: "legacy-tok".into(),
            device_id: "dev-osk".into(),
            transport_key: None,
            transport_min_version: 1,
            added_ms: 0,
            last_seen_ms: Some(crate::tasks::domain::now_ms()),
            capabilities: vec![],
            manifest: None,
            unauthorized: false,
        };
        osk_state.peers.store_for_test(legacy_peer).await;
        let tasks_before = osk_state
            .tasks
            .list_for(None, None, 50)
            .await
            .unwrap()
            .len();
        let (error, _, unsupported) = answer(
            later
                .exec_run(Parameters(ExecRunArgs {
                    cwd: "~".into(),
                    command: "npm run dev".into(),
                    timeout_s: Some(10),
                    machine: Some("legacy".into()),
                    name: Some("legacy-web".into()),
                    ready: Some("READY".into()),
                    ..Default::default()
                }))
                .await,
        );
        assert!(error, "{unsupported}");
        assert_eq!(unsupported["error"], "feature_unsupported", "{unsupported}");
        assert!(
            unsupported["message"]
                .as_str()
                .unwrap_or_default()
                .contains("upgrade"),
            "{unsupported}"
        );
        let tasks_after = osk_state
            .tasks
            .list_for(None, None, 50)
            .await
            .unwrap()
            .len();
        assert_eq!(
            tasks_before, tasks_after,
            "feature_unsupported must fail before recording a mirror task"
        );
    }

    /// Delegations of an orchestration run: who may hand out work, to whom,
    /// and what is recorded with it.
    mod runs {
        use super::*;
        use crate::agents::domain::AgentSessionStatus;
        use crate::orchestration::admission::test_runs::{store_run, Setup};
        use crate::orchestration::ReviewerSpec;
        use crate::tasks::domain::{
            now_ms, PrincipalKind, Task, TaskChange, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
        };

        fn spec(agent: &str) -> ReviewerSpec {
            ReviewerSpec {
                agent: agent.into(),
                model: None,
                variant: None,
                machine: None,
            }
        }

        /// A working delegation bound to `binding`, as the owner's phone
        /// started it.
        async fn working_task(state: &AppState, binding: TaskBinding) -> TaskId {
            let now = now_ms();
            let task = Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "Lead the work".into(),
                cwd: None,
                binding,
                state: TaskState::Queued,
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
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            };
            let id = state.tasks.insert_for_test(&task).await;
            let working = TaskChange {
                to: TaskState::Working,
                source: "test".into(),
                ..Default::default()
            };
            state.tasks.move_to(&id, working).await.unwrap();
            id
        }

        /// A delegation working in pane `pane`, whose agent calls as `session(pane)`.
        async fn pane_task(state: &AppState, pane: &str) -> TaskId {
            let binding = TaskBinding::Pane {
                session_id: "default".into(),
                pane_id: pane.into(),
                tab_id: None,
                shell_pid: None,
                agent_id: None,
                agent_job: None,
                model: None,
                variant: None,
                agent_session_id: None,
            };
            working_task(state, binding).await
        }

        fn goal(text: &str) -> DelegateArgs {
            DelegateArgs {
                goal: text.into(),
                ..Default::default()
            }
        }

        async fn attach(state: &AppState, kinds: &[&'static str]) {
            for kind in kinds {
                let agent = FakeAgent::new(kind);
                state.agent_runtime.attach_for_test(agent.manager()).await;
            }
        }

        async fn run_task_ids(state: &AppState, run: &str) -> Vec<String> {
            state
                .tasks
                .tasks_of_run(run)
                .await
                .unwrap()
                .into_iter()
                .map(|task| task.task_id)
                .collect()
        }

        fn agent_of(body: &Value) -> &str {
            body["binding"]["agent_id"].as_str().unwrap_or_default()
        }

        /// The Lead of a run that was stopped (or a run frozen) gets no new
        /// Bot: a delegation in flight at Stop does not escape the run.
        #[tokio::test]
        async fn a_delegation_to_a_stopped_run_is_refused_and_creates_nothing() {
            let state = test_state("admin", Vec::new());
            let mut lead_agent = FakeAgent::new("claude").with_sessions(&[("lead-asid", 1)]);
            lead_agent.sessions[0].status = AgentSessionStatus::Busy;
            state
                .agent_runtime
                .attach_for_test(lead_agent.manager())
                .await;
            attach(&state, &["opencode"]).await;
            let lead = working_task(
                &state,
                TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: "lead-asid".into(),
                },
            )
            .await;
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: Some("lead-asid"),
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "cancelled",
                    frozen: false,
                },
            )
            .await;
            // What a Stop leaves: the Lead's task cancelled with the run, its
            // turn still running.
            state
                .tasks
                .move_for_test(&lead, TaskState::Cancelled, None)
                .await;
            let before = state.tasks.list_for(None, None, 50).await.unwrap().len();
            let mcp = MuqunMcp::new(
                state.clone(),
                AssistantSession {
                    token_id: "tok-claude".into(),
                    binding: TokenBinding::Runtime {
                        agent_id: "claude".into(),
                    },
                    label: "claude (native sessions)".into(),
                    expires_ms: None,
                },
            );
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(goal("more"))).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "run_closed", "{body}");
            assert_eq!(run_task_ids(&state, &run).await, vec![lead.0.clone()]);
            let after = state.tasks.list_for(None, None, 50).await.unwrap().len();
            assert_eq!(before, after);
        }

        /// A Bot of a run that calls with its agent's shared credential is
        /// told apart by its session, and may not hand work on.
        #[tokio::test]
        async fn a_bot_on_a_shared_credential_cannot_delegate() {
            let state = test_state("admin", Vec::new());
            let mut bot_agent = FakeAgent::new("opencode").with_sessions(&[("bot-asid", 1)]);
            bot_agent.sessions[0].status = AgentSessionStatus::Busy;
            state
                .agent_runtime
                .attach_for_test(bot_agent.manager())
                .await;
            let lead = pane_task(&state, "%7").await;
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let bot = working_task(
                &state,
                TaskBinding::AgentSession {
                    agent_id: "opencode".into(),
                    asid: "bot-asid".into(),
                },
            )
            .await;
            state.tasks.assign_run(&bot, &run).await.unwrap();
            let shared = AssistantSession {
                token_id: "tok-opencode".into(),
                binding: TokenBinding::Runtime {
                    agent_id: "opencode".into(),
                },
                label: "opencode (native sessions)".into(),
                expires_ms: None,
            };
            let call = lineage::Call {
                tool: "tasks.delegate",
                args: vec![("goal", "split it up")],
            };
            assert_eq!(
                lineage::caller_asid(&state, &shared, &call)
                    .await
                    .as_deref(),
                Some("bot-asid"),
                "the fixture's Bot is the calling session"
            );

            let mcp = MuqunMcp::new(state.clone(), shared);
            let args = DelegateArgs {
                agent_id: Some("opencode".into()),
                ..goal("split it up")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "bots_cannot_delegate", "{body}");
            assert_eq!(run_task_ids(&state, &run).await, vec![lead.0, bot.0]);
        }

        #[tokio::test]
        async fn warm_bots_follow_current_provider_before_reuse_or_send() {
            use crate::agents::domain::ModelRef;
            use crate::orchestration::settings;
            for (reuse, refused_switch, busy, in_run) in [
                (true, false, false, true),
                (true, true, false, true),
                (false, false, false, true),
                (false, true, false, true),
                (false, false, true, true),
                (true, false, false, false),
                (false, false, true, false),
            ] {
                let state = test_state("admin", Vec::new());
                let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
                if busy {
                    agent.sessions[0].status = AgentSessionStatus::Busy;
                }
                agent.sessions[0].model = Some(ModelRef {
                    provider_id: "opencode".into(),
                    model_id: "old-model".into(),
                    variant: Some("low".into()),
                });
                if refused_switch {
                    agent.switch_error =
                        Some(crate::agents::ports::agent::AgentError::NotAvailable(
                            "switch refused".into(),
                        ));
                }
                let switched = agent.switched_with.clone();
                let prompts = agent.prompts.clone();
                state.agent_runtime.attach_for_test(agent.manager()).await;
                let lead = pane_task(&state, "%7").await;
                if in_run {
                    store_run(
                        &state,
                        Setup {
                            lead_task: Some(&lead.0),
                            lead_asid: None,
                            agent_pool: vec![spec("opencode")],
                            shepherd_pool: Vec::new(),
                            reviewer: None,
                            phase: "coding",
                            frozen: false,
                        },
                    )
                    .await;
                }
                let mcp = MuqunMcp::new(state.clone(), session("%7"));
                let (error, _, first) = answer(mcp.tasks_delegate(Parameters(goal("first"))).await);
                assert!(!error, "{first}");
                let id = TaskId(first["task_id"].as_str().unwrap().into());
                state
                    .tasks
                    .complete(&id, "first done", Outcome::Done)
                    .await
                    .unwrap();
                settings::write(
                    &state.db,
                    settings::Patch {
                        enabled: Some(true),
                        agent_pool: Some(vec![ReviewerSpec {
                            agent: "opencode".into(),
                            model: Some("opencode-go/new-model".into()),
                            variant: Some("max".into()),
                            machine: None,
                        }]),
                        ..Default::default()
                    },
                    "owner",
                )
                .await
                .unwrap();
                let before = prompts.lock().unwrap().len();
                let (error, _, body) = if reuse {
                    answer(
                        mcp.tasks_delegate(Parameters(DelegateArgs {
                            reuse_task_id: Some(id.0),
                            ..goal("second")
                        }))
                        .await,
                    )
                } else {
                    answer(
                        mcp.tasks_send(Parameters(SendArgs {
                            task_id: id.0,
                            message: "second".into(),
                            delivery: None,
                            barrier_group: None,
                            ..Default::default()
                        }))
                        .await,
                    )
                };
                assert_eq!(error, refused_switch, "reuse={reuse}, busy={busy}: {body}");
                assert_eq!(
                    switched.lock().unwrap().last(),
                    Some(&ModelRef {
                        provider_id: "opencode-go".into(),
                        model_id: "new-model".into(),
                        variant: Some("max".into()),
                    })
                );
                assert_eq!(
                    prompts.lock().unwrap().len(),
                    before + usize::from(!refused_switch)
                );
            }
        }

        #[tokio::test]
        async fn new_bots_follow_saved_pool_edits_without_changing_existing_attempts() {
            use crate::orchestration::kernel::types::WorkPurpose;
            use crate::orchestration::{settings, ReviewerSpec};
            let state = test_state("admin", Vec::new());
            attach(&state, &["opencode", "codex", "claude"]).await;
            let lead = pane_task(&state, "%7").await;
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: vec![spec("codex")],
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let (error, _, first) =
                answer(mcp.tasks_delegate(Parameters(goal("First piece"))).await);
            assert!(!error, "{first}");
            assert_eq!(agent_of(&first), "opencode");
            let first_id = TaskId(first["task_id"].as_str().unwrap().into());
            let before = state.tasks.attempts(&first_id).await.unwrap();
            let configured = |agent: &str, model: &str, variant: &str| ReviewerSpec {
                agent: agent.into(),
                model: Some(model.into()),
                variant: Some(variant.into()),
                machine: None,
            };
            let next = configured("claude", "new-model", "high");
            settings::write(
                &state.db,
                settings::Patch {
                    agent_pool: Some(vec![next.clone(), spec("codex")]),
                    shepherd_pool: Some(vec![spec("codex")]),
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();
            let (error, _, second) =
                answer(mcp.tasks_delegate(Parameters(goal("Second piece"))).await);
            assert!(!error, "{second}");
            assert_eq!(agent_of(&second), "claude");
            let rows = state
                .tasks
                .attempts(&TaskId(second["task_id"].as_str().unwrap().into()))
                .await
                .unwrap();
            assert_eq!(rows[0].model.as_deref(), Some("new-model"));
            assert_eq!(rows[0].variant.as_deref(), Some("high"));
            settings::write(
                &state.db,
                settings::Patch {
                    agent_pool: Some(vec![spec("codex"), next]),
                    shepherd_pool: Some(vec![spec("claude")]),
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();
            let (error, _, third) =
                answer(mcp.tasks_delegate(Parameters(goal("Third piece"))).await);
            assert!(!error, "{third}");
            assert_eq!(agent_of(&third), "codex");
            let (error, _, review) = answer(
                mcp.tasks_delegate(Parameters(DelegateArgs {
                    purpose: WorkPurpose::Review,
                    ..goal("Review the finished piece")
                }))
                .await,
            );
            assert!(!error, "{review}");
            assert_eq!(agent_of(&review), "claude");
            let after = state.tasks.attempts(&first_id).await.unwrap();
            assert_eq!(after.len(), before.len());
            assert_eq!(after[0].asid, before[0].asid);
            assert_eq!(after[0].agent, before[0].agent);
            settings::write(
                &state.db,
                settings::Patch {
                    agent_pool: Some(vec![]),
                    shepherd_pool: Some(vec![]),
                    ..Default::default()
                },
                "test",
            )
            .await
            .unwrap();
            let (error, _, body) = answer(
                mcp.tasks_delegate(Parameters(goal("No configured model")))
                    .await,
            );
            assert!(error, "{body}");
        }

        #[tokio::test]
        async fn review_delegation_uses_shepherd_pool_and_refuses_a_coding_override() {
            use crate::orchestration::kernel::types::WorkPurpose;
            let state = test_state("admin", Vec::new());
            attach(&state, &["opencode", "codex"]).await;
            let lead = pane_task(&state, "%7").await;
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: vec![spec("codex")],
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let review = DelegateArgs {
                purpose: WorkPurpose::Review,
                ..goal("Review the changes")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(review)).await);
            assert!(!error, "{body}");
            assert_eq!(agent_of(&body), "codex");
            let override_bot = DelegateArgs {
                purpose: WorkPurpose::Review,
                agent_id: Some("opencode".into()),
                ..goal("Review the changes")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(override_bot)).await);
            assert!(error, "{body}");
            assert_eq!(run_task_ids(&state, &run).await.len(), 2);
        }

        /// The Lead reaches only the agents of the run's pools, even when it
        /// names one; with no agent named, the tier picks the pool.
        #[tokio::test]
        async fn tier_strong_picks_from_the_shepherd_pool() {
            let state = test_state("admin", Vec::new());
            attach(&state, &["opencode", "codex", "claude"]).await;
            let lead = pane_task(&state, "%7").await;
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: vec![spec("codex")],
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));

            // `tasks.delegate` JSON schema must not advertise `tier` to LLMs,
            // and a Shepherd Lead run token receives Lead-specific MCP instructions.
            let schema = schemars::schema_for!(DelegateArgs);
            let schema_json = serde_json::to_value(&schema).unwrap();
            assert!(
                schema_json["properties"].get("tier").is_none(),
                "tier must stay hidden from tasks.delegate schema: {schema_json}"
            );
            let lead_mcp = MuqunMcp::new(
                state.clone(),
                AssistantSession {
                    token_id: "tok-lead".into(),
                    binding: crate::mcp::tokens::TokenBinding::Run {
                        run_id: run.clone(),
                        task_id: lead.0.clone(),
                        attempt: 1,
                        role: "lead".into(),
                        agent_id: "antigravity".into(),
                    },
                    label: "lead".into(),
                    expires_ms: None,
                },
            );
            let lead_instructions = lead_mcp.get_info().instructions.unwrap_or_default();
            assert!(
                lead_instructions.contains("Shepherd Lead orchestrator")
                    && !lead_instructions.contains("Muqun started you to work on one task"),
                "unexpected Lead MCP instructions: {lead_instructions}"
            );

            let review = DelegateArgs {
                purpose: crate::orchestration::kernel::types::WorkPurpose::Review,
                ..goal("review the hard part")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(review)).await);
            assert!(!error, "{body}");
            assert_eq!(agent_of(&body), "codex", "{body}");

            // Legacy `tier: "strong"` on `purpose: "work"` must never bypass the
            // user's configured coding Bot pool (`agent_pool`).
            let strong_work = DelegateArgs {
                tier: Some(TierArg::Strong),
                ..goal("the hard coding part")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(strong_work)).await);
            assert!(!error, "{body}");
            assert_eq!(agent_of(&body), "opencode", "{body}");

            let (error, _, body) =
                answer(mcp.tasks_delegate(Parameters(goal("the easy part"))).await);
            assert!(!error, "{body}");
            assert_eq!(agent_of(&body), "opencode", "{body}");

            let outside = DelegateArgs {
                agent_id: Some("claude".into()),
                ..goal("anything")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(outside)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");
            assert!(
                body["message"].as_str().unwrap().contains("`claude`"),
                "{body}"
            );
            assert_eq!(run_task_ids(&state, &run).await.len(), 4);
        }

        /// The pool rule binds a run's Lead by agent (whatever its case),
        /// model, variant and machine, and any configured pool binds it. An
        /// entry for this computer, named by its label, is a local entry.
        #[tokio::test]
        async fn the_pools_bind_agent_spelling_model_and_machine() {
            let state = test_state("admin", Vec::new());
            attach(&state, &["opencode", "codex", "claude", "grok"]).await;
            let lead = pane_task(&state, "%7").await;
            let codex = ReviewerSpec {
                model: Some("openai/gpt-6.2-sol".into()),
                variant: Some("xhigh".into()),
                ..spec("Codex")
            };
            let claude = ReviewerSpec {
                machine: Some("mini".into()),
                ..spec("claude")
            };
            let grok = ReviewerSpec {
                machine: Some(state.config.label.clone()),
                ..spec("grok")
            };
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("opencode"), codex, claude, grok],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));

            let label = state.config.label.clone();
            let server_id = state.config.server_id.clone();
            let admitted = [
                // Another spelling of an agent in the pool is that agent.
                (Some("OpenCode"), None, None, "opencode"),
                // An entry spelled `Codex` runs the agent `codex`.
                (Some("codex"), Some("gpt-6.2-sol"), None, "codex"),
                // An entry that names this computer admits a call for this
                // computer: unnamed, by its label, by its server id.
                (Some("grok"), None, None, "grok"),
                (Some("grok"), None, Some(label.as_str()), "grok"),
                (Some("grok"), None, Some(server_id.as_str()), "grok"),
            ];
            for (agent, model, machine, runs) in admitted {
                let args = DelegateArgs {
                    agent_id: agent.map(str::to_owned),
                    model: model.map(str::to_owned),
                    machine: machine.map(str::to_owned),
                    ..goal("in the pool")
                };
                let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
                assert!(!error, "{agent:?} {machine:?}: {body}");
                assert_eq!(agent_of(&body), runs, "{body}");
            }

            let refused = [
                // An agent of the pool with a model none of its entries has.
                DelegateArgs {
                    agent_id: Some("codex".into()),
                    model: Some("gpt-4-mini".into()),
                    ..goal("other model")
                },
                // The right model with another variant than its entry's.
                DelegateArgs {
                    agent_id: Some("codex".into()),
                    model: Some("gpt-6.2-sol".into()),
                    variant: Some("low".into()),
                    ..goal("other effort")
                },
                // An agent whose only entry is for another computer, here.
                DelegateArgs {
                    agent_id: Some("claude".into()),
                    ..goal("wrong computer")
                },
                // Another computer, no agent named, and no entry there: its
                // default agent would run outside the pools.
                DelegateArgs {
                    machine: Some("studio".into()),
                    ..goal("elsewhere")
                },
                // An entry bound to this computer does not reach another one.
                DelegateArgs {
                    agent_id: Some("grok".into()),
                    machine: Some("mini".into()),
                    ..goal("this computer's Bot, elsewhere")
                },
            ];
            for args in refused {
                let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
                assert!(error, "{body}");
                assert_eq!(body["error"], "invalid_arguments", "{body}");
            }
            assert_eq!(run_task_ids(&state, &run).await.len(), 6);

            // Only a shepherd pool is configured: it binds too.
            let lead = pane_task(&state, "%8").await;
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: Vec::new(),
                    shepherd_pool: vec![spec("codex")],
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%8"));
            let outside = DelegateArgs {
                agent_id: Some("claude".into()),
                ..goal("outside both")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(outside)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");
        }

        /// The reviewer entry admits its agent when named, but is no pool to
        /// pick from: with no Bot pool, unnamed work goes to the default
        /// agent as in a run without pools.
        #[tokio::test]
        async fn a_reviewer_alone_is_not_a_pool_to_pick_from() {
            let state = test_state("admin", Vec::new());
            attach(&state, &["opencode", "codex"]).await;
            let lead = pane_task(&state, "%7").await;
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: Vec::new(),
                    shepherd_pool: Vec::new(),
                    reviewer: Some(spec("codex")),
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(goal("unnamed"))).await);
            assert!(!error, "{body}");

            let named = DelegateArgs {
                agent_id: Some("codex".into()),
                ..goal("the reviewer's agent")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(named)).await);
            assert!(!error, "{body}");
            assert_eq!(agent_of(&body), "codex", "{body}");

            let outside = DelegateArgs {
                agent_id: Some("opencode".into()),
                ..goal("not the reviewer's agent")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(outside)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");
        }

        /// A warm session whose model cannot be read is not reused into a
        /// pool that binds a model; one that runs a pool model is.
        #[tokio::test]
        async fn a_reused_session_whose_model_is_unknown_is_refused() {
            let state = test_state("admin", Vec::new());
            let unknown = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
            let mut known = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
            known.sessions[0].model = Some(crate::agents::domain::ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-6.2-sol".into(),
                variant: None,
            });
            for agent in [unknown, known] {
                state.agent_runtime.attach_for_test(agent.manager()).await;
            }
            let lead = pane_task(&state, "%7").await;
            let opencode = ReviewerSpec {
                model: Some("opencode-go/small-model".into()),
                ..spec("opencode")
            };
            let codex = ReviewerSpec {
                model: Some("openai/gpt-6.2-sol".into()),
                ..spec("codex")
            };
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![opencode, codex],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            for (agent, reused) in [("opencode", false), ("codex", true)] {
                let first = DelegateArgs {
                    agent_id: Some(agent.into()),
                    ..goal("part one")
                };
                let (error, _, first) = answer(mcp.tasks_delegate(Parameters(first)).await);
                assert!(!error, "{first}");
                let first = TaskId(first["task_id"].as_str().unwrap().into());
                state
                    .tasks
                    .complete(&first, "part one done", Outcome::Done)
                    .await
                    .unwrap();
                let again = DelegateArgs {
                    reuse_task_id: Some(first.0.clone()),
                    ..goal("part two")
                };
                let (error, _, body) = answer(mcp.tasks_delegate(Parameters(again)).await);
                assert_eq!(!error, reused, "{agent}: {body}");
                if !reused {
                    assert_eq!(body["error"], "invalid_arguments", "{body}");
                    let message = body["message"].as_str().unwrap_or_default();
                    assert!(message.contains("could not be read"), "{body}");
                    assert!(!message.contains('\u{0}'), "{body}");
                }
            }
        }

        /// A variant an entry binds holds on reuse too: a warm session whose
        /// variant cannot be read, reused by a call that names none, is
        /// refused; one running the bound variant is admitted (review M-2).
        #[tokio::test]
        async fn a_reused_session_whose_variant_is_unknown_is_refused() {
            let state = test_state("admin", Vec::new());
            let mut unknown = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
            let mut known = FakeAgent::new("codex").with_sessions(&[("codex_new", 1)]);
            for (agent, variant) in [(&mut unknown, None), (&mut known, Some("high"))] {
                agent.sessions[0].model = Some(crate::agents::domain::ModelRef {
                    provider_id: "openai".into(),
                    model_id: "gpt-6.2-sol".into(),
                    variant: variant.map(str::to_owned),
                });
            }
            for agent in [unknown, known] {
                state.agent_runtime.attach_for_test(agent.manager()).await;
            }
            let lead = pane_task(&state, "%7").await;
            let high = |agent: &str| ReviewerSpec {
                variant: Some("high".into()),
                ..spec(agent)
            };
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![high("opencode"), high("codex")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            for (agent, reused) in [("opencode", false), ("codex", true)] {
                let first = DelegateArgs {
                    agent_id: Some(agent.into()),
                    ..goal("part one")
                };
                let (error, _, first) = answer(mcp.tasks_delegate(Parameters(first)).await);
                assert!(!error, "{first}");
                let first = TaskId(first["task_id"].as_str().unwrap().into());
                state
                    .tasks
                    .complete(&first, "part one done", Outcome::Done)
                    .await
                    .unwrap();
                let again = DelegateArgs {
                    reuse_task_id: Some(first.0.clone()),
                    ..goal("part two")
                };
                let (error, _, body) = answer(mcp.tasks_delegate(Parameters(again)).await);
                assert_eq!(!error, reused, "{agent}: {body}");
                if !reused {
                    assert_eq!(body["error"], "invalid_arguments", "{body}");
                    let message = body["message"].as_str().unwrap_or_default();
                    assert!(message.contains("variant of the reused session"), "{body}");
                    assert!(!message.contains('\u{0}'), "{body}");
                }
            }
        }

        /// The "could not be read" refusal follows the reason the pool rule
        /// gives, not its words: an unread model refused for a variant the
        /// call named is refused for the variant (review M-1).
        #[tokio::test]
        async fn an_unread_model_refused_for_its_named_variant_is_not_called_unreadable() {
            let state = test_state("admin", Vec::new());
            state
                .agent_runtime
                .attach_for_test(
                    FakeAgent::new("opencode")
                        .with_sessions(&[(ASID, 1)])
                        .manager(),
                )
                .await;
            let lead = pane_task(&state, "%7").await;
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![ReviewerSpec {
                        variant: Some("high".into()),
                        ..spec("opencode")
                    }],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let first = DelegateArgs {
                agent_id: Some("opencode".into()),
                ..goal("part one")
            };
            let (error, _, first) = answer(mcp.tasks_delegate(Parameters(first)).await);
            assert!(!error, "{first}");
            let first = TaskId(first["task_id"].as_str().unwrap().into());
            state
                .tasks
                .complete(&first, "part one done", Outcome::Done)
                .await
                .unwrap();
            let again = DelegateArgs {
                reuse_task_id: Some(first.0.clone()),
                variant: Some("low".into()),
                ..goal("part two")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(again)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");
            let message = body["message"].as_str().unwrap_or_default();
            assert!(!message.contains("could not be read"), "{body}");
            assert!(message.contains("high"), "{body}");
        }

        /// A warm session reused through `reuse_task_id` is judged by the
        /// model it runs, not only by what the call names.
        #[tokio::test]
        async fn a_reused_session_on_a_model_outside_the_pool_is_refused() {
            let state = test_state("admin", Vec::new());
            let mut bot_agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
            bot_agent.sessions[0].model = Some(crate::agents::domain::ModelRef {
                provider_id: "other".into(),
                model_id: "big-model".into(),
                variant: None,
            });
            state
                .agent_runtime
                .attach_for_test(bot_agent.manager())
                .await;
            let lead = pane_task(&state, "%7").await;
            let pooled = ReviewerSpec {
                model: Some("opencode-go/small-model".into()),
                ..spec("opencode")
            };
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![pooled],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let (error, _, first) = answer(mcp.tasks_delegate(Parameters(goal("part one"))).await);
            assert!(!error, "{first}");
            let first = TaskId(first["task_id"].as_str().unwrap().into());
            state
                .tasks
                .complete(&first, "part one done", Outcome::Done)
                .await
                .unwrap();

            let again = DelegateArgs {
                reuse_task_id: Some(first.0.clone()),
                ..goal("part two")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(again)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");
        }

        /// A session reused through `reuse_task_id` joins the Lead's run, even
        /// when the Lead's credential leaves its new task without a parent.
        #[tokio::test]
        async fn a_reused_session_task_joins_the_run() {
            let state = test_state("admin", Vec::new());
            let mut lead_agent = FakeAgent::new("claude").with_sessions(&[("lead-asid", 1)]);
            lead_agent.sessions[0].status = AgentSessionStatus::Busy;
            state
                .agent_runtime
                .attach_for_test(lead_agent.manager())
                .await;
            let bot_agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
            state
                .agent_runtime
                .attach_for_test(bot_agent.manager())
                .await;
            let lead = working_task(
                &state,
                TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: "lead-asid".into(),
                },
            )
            .await;
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: Some("lead-asid"),
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let shared = AssistantSession {
                token_id: "tok-claude".into(),
                binding: TokenBinding::Runtime {
                    agent_id: "claude".into(),
                },
                label: "claude (native sessions)".into(),
                expires_ms: None,
            };
            let mcp = MuqunMcp::new(state.clone(), shared);
            let (error, _, first) = answer(mcp.tasks_delegate(Parameters(goal("part one"))).await);
            assert!(!error, "{first}");
            // The run's Lead session: its Bot's parent is the Lead's task.
            assert_eq!(first["parent_task_id"], lead.0.as_str(), "{first}");
            let first = TaskId(first["task_id"].as_str().unwrap().into());
            state
                .tasks
                .complete(&first, "part one done", Outcome::Done)
                .await
                .unwrap();

            let again = DelegateArgs {
                reuse_task_id: Some(first.0.clone()),
                ..goal("part two")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(again)).await);
            assert!(!error, "{body}");
            let reused = TaskId(body["task_id"].as_str().unwrap().into());
            assert_ne!(reused, first);
            assert_eq!(
                state.tasks.run_of(&reused).await.unwrap().as_deref(),
                Some(run.as_str())
            );
        }

        /// Once a run has ended and its Lead's task with it, the Lead's
        /// session starts no Bot until it is prompted again; then it is an
        /// ordinary session and delegates as before.
        #[tokio::test]
        async fn a_stopped_runs_lead_session_delegates_again_once_the_person_prompts_it() {
            let state = test_state(
                "admin",
                vec![crate::test_support::test_device("owner", "token")],
            );
            let lead_agent = busy_lead_agent();
            let gateway = lead_agent.prompts.clone();
            state
                .agent_runtime
                .attach_for_test(lead_agent.manager())
                .await;
            attach(&state, &["opencode"]).await;
            let lead = working_task(
                &state,
                TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: "lead-asid".into(),
                },
            )
            .await;
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: Some("lead-asid"),
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "cancelled",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), shared_claude());
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(new_idea())).await);
            assert_eq!(body["error"], "run_closed", "{body}");
            assert!(error);

            // Its task ended, but the turn live at the end still runs.
            state
                .tasks
                .complete(&lead, "stopped", Outcome::Done)
                .await
                .unwrap();
            let before = state.tasks.list_for(None, None, 50).await.unwrap().len();
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(new_idea())).await);
            assert_eq!(body["error"], "run_closed", "{body}");
            assert!(error);
            assert_eq!(
                state.tasks.list_for(None, None, 50).await.unwrap().len(),
                before
            );

            // A line the gateway sends that session lifts nothing.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            gateway_says(&state, "A Bot ended as cancelled").await;
            assert_eq!(gateway.lock().unwrap().len(), 1);
            let (_, _, body) = answer(mcp.tasks_delegate(Parameters(new_idea())).await);
            assert_eq!(body["error"], "run_closed", "{body}");

            // The person's prompt makes it an ordinary session in that turn.
            person_prompts(&state, "Try another idea").await;
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(new_idea())).await);
            assert!(!error, "{body}");
            let id = TaskId(body["task_id"].as_str().unwrap().into());
            assert_eq!(state.tasks.run_of(&id).await.unwrap(), None);
            assert_eq!(run_task_ids(&state, &run).await, vec![lead.0]);
        }

        /// An approved run keeps its Lead's task open: the person's next
        /// prompt in that session still makes it an ordinary session.
        #[tokio::test]
        async fn an_approved_runs_lead_session_delegates_again_once_the_person_prompts_it() {
            let state = test_state(
                "admin",
                vec![crate::test_support::test_device("owner", "token")],
            );
            state
                .agent_runtime
                .attach_for_test(busy_lead_agent().manager())
                .await;
            attach(&state, &["opencode"]).await;
            let lead = working_task(
                &state,
                TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: "lead-asid".into(),
                },
            )
            .await;
            let run = store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: Some("lead-asid"),
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "approved",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), shared_claude());
            let (_, _, body) = answer(mcp.tasks_delegate(Parameters(new_idea())).await);
            assert_eq!(body["error"], "run_closed", "{body}");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            person_prompts(&state, "Try another idea").await;
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(new_idea())).await);
            assert!(!error, "{body}");
            let id = TaskId(body["task_id"].as_str().unwrap().into());
            assert_eq!(state.tasks.run_of(&id).await.unwrap(), None);
            assert_eq!(run_task_ids(&state, &run).await, vec![lead.0]);
        }

        /// The Lead's session `lead-asid` of fake `claude`, mid-turn.
        fn busy_lead_agent() -> FakeAgent {
            let mut agent = FakeAgent::new("claude").with_sessions(&[("lead-asid", 1)]);
            agent.sessions[0].status = AgentSessionStatus::Busy;
            agent
        }

        /// The credential every `claude` session shares.
        fn shared_claude() -> AssistantSession {
            AssistantSession {
                token_id: "tok-claude".into(),
                binding: TokenBinding::Runtime {
                    agent_id: "claude".into(),
                },
                label: "claude (native sessions)".into(),
                expires_ms: None,
            }
        }

        fn new_idea() -> DelegateArgs {
            DelegateArgs {
                agent_id: Some("opencode".into()),
                ..goal("a new idea")
            }
        }

        /// The gateway's own line into `lead-asid`, as a notice sends it.
        async fn gateway_says(state: &AppState, text: &str) {
            let manager = state
                .agent_runtime
                .manager_for_agent("claude")
                .await
                .unwrap();
            manager
                .prompts()
                .send_prompt(
                    &crate::agents::domain::AgentSessionId("lead-asid".into()),
                    text,
                    &[],
                    None,
                )
                .await
                .unwrap();
        }

        /// The person types `text` into `lead-asid` through the prompt route.
        async fn person_prompts(state: &AppState, text: &str) {
            use tower::ServiceExt as _;
            let request = axum::extract::Request::post("/api/agent-sessions/lead-asid/prompt")
                .header("authorization", "Bearer token")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({ "text": text }).to_string()))
                .unwrap();
            let response = crate::agents::routes::mount(axum::Router::new())
                .with_state(state.clone())
                .oneshot(request)
                .await
                .unwrap();
            assert!(response.status().is_success(), "{}", response.status());
        }

        /// Only a run's Lead declares how a delegation is checked: a session
        /// in no run keeps no work spec, and a check that is not one plain
        /// command line is refused.
        #[tokio::test]
        async fn a_delegation_in_no_run_keeps_no_work_spec() {
            let state = test_state("admin", Vec::new());
            attach(&state, &["opencode"]).await;
            let mcp = MuqunMcp::new(state.clone(), session("%1"));
            let args: DelegateArgs = serde_json::from_value(json!({
                "goal": "fix the parser",
                "scope": ["src/parser.rs"],
                "verify": "cargo test parser",
            }))
            .unwrap();
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
            assert!(!error, "{body}");
            let id = TaskId(body["task_id"].as_str().unwrap().into());
            assert_eq!(state.tasks.spec_of(&id).await.unwrap(), None);

            let before = state.tasks.list_for(None, None, 50).await.unwrap().len();
            for command in [
                "cargo test\0; echo x",
                "cargo test\necho x",
                "true\u{1b}[2J",
            ] {
                let args: DelegateArgs = serde_json::from_value(json!({
                    "goal": "fix the parser",
                    "verify": command,
                }))
                .unwrap();
                let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
                assert!(error, "{body}");
                assert_eq!(body["error"], "invalid_arguments", "{body}");
            }
            assert_eq!(
                state.tasks.list_for(None, None, 50).await.unwrap().len(),
                before
            );
        }

        #[tokio::test]
        async fn dependent_delegations_are_refused_and_worktree_isolation_creates_isolated_checkout(
        ) {
            let state = test_state("admin", Vec::new());
            attach(&state, &["opencode"]).await;
            let mcp = MuqunMcp::new(state.clone(), session("%1"));

            // 1. `depends_on` remains refused cleanly.
            let dep_args: DelegateArgs = serde_json::from_value(
                json!({ "goal": "after the parser", "depends_on": ["t_parser"] }),
            )
            .unwrap();
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(dep_args)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");
            assert!(body["message"]
                .as_str()
                .unwrap()
                .contains("not available yet"));

            // 2. `isolation: "worktree"` without a git repository cwd is refused cleanly.
            let non_git = tempfile::tempdir().unwrap();
            let bad_wt: DelegateArgs = serde_json::from_value(json!({
                "goal": "on its own",
                "cwd": non_git.path().to_string_lossy(),
                "isolation": "worktree",
            }))
            .unwrap();
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(bad_wt)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");
            assert!(body["message"].as_str().unwrap().contains("Git repository"));

            assert!(state
                .tasks
                .list_for(None, None, 10)
                .await
                .unwrap()
                .is_empty());

            // 3. `isolation: "worktree"` inside a real git repo creates an isolated worktree & branch.
            let repo = tempfile::tempdir().unwrap();
            for cmd in [
                &["init"][..],
                &["config", "user.email", "test@example.com"][..],
                &["config", "user.name", "Test"][..],
                &["commit", "--allow-empty", "-m", "init"][..],
            ] {
                let status = tokio::process::Command::new("git")
                    .arg("-C")
                    .arg(repo.path())
                    .args(cmd)
                    .status()
                    .await
                    .unwrap();
                assert!(status.success());
            }
            let ok_wt: DelegateArgs = serde_json::from_value(json!({
                "goal": "fix orders module",
                "cwd": repo.path().to_string_lossy(),
                "isolation": "worktree",
            }))
            .unwrap();
            let (error, _, created) = answer(mcp.tasks_delegate(Parameters(ok_wt)).await);
            assert!(!error, "{created}");
            let wt_dir = created["worktree"]["dir"].as_str().expect("worktree.dir");
            let wt_branch = created["worktree"]["branch"]
                .as_str()
                .expect("worktree.branch");
            assert_eq!(created["effective_cwd"].as_str(), Some(wt_dir));
            assert_eq!(created["shared_cwd"], json!(false));
            assert!(wt_branch.starts_with("muqun/fix-orders-module-"));
            assert!(std::path::Path::new(wt_dir).join(".git").exists());
            let _ = crate::orchestration::workspace::remove(
                &crate::orchestration::kernel::types::WorktreeRef {
                    dir: wt_dir.to_owned(),
                    branch: wt_branch.to_owned(),
                    base: created["worktree"]["base"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                },
            )
            .await;
        }

        /// A Bot says what it changed and checked, and asks its question,
        /// in `tasks.complete`; the question goes only with `blocked` and
        /// does not outlive the block.
        #[tokio::test]
        async fn complete_stores_the_structured_result_and_question() {
            let state = test_state("admin", Vec::new());
            let id = pane_task(&state, "%5").await;
            let mcp = MuqunMcp::new(state.clone(), session("%5"));
            let blocked: CompleteArgs = serde_json::from_value(json!({
                "summary": "Parser fixed; one choice left",
                "outcome": "blocked",
                "question": "Keep the old error codes?",
                "result": {
                    "files": ["src/parser.rs"],
                    "verification": [{ "command": "cargo test parser", "passed": true }],
                    "open_issues": ["error codes undecided"],
                },
            }))
            .unwrap();
            let (error, _, body) = answer(mcp.tasks_complete(Parameters(blocked)).await);
            assert!(!error, "{body}");
            assert_eq!(
                state.tasks.result_of(&id).await.unwrap(),
                Some(WorkResult {
                    files: vec!["src/parser.rs".into()],
                    verification: vec![VerifyClaim {
                        command: "cargo test parser".into(),
                        passed: Some(true),
                    }],
                    open_issues: vec!["error codes undecided".into()],
                    review: None,
                    question: Some("Keep the old error codes?".into()),
                })
            );

            let asks_while_done: CompleteArgs = serde_json::from_value(json!({
                "summary": "done", "question": "anything else?",
            }))
            .unwrap();
            let (error, _, body) = answer(mcp.tasks_complete(Parameters(asks_while_done)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "invalid_arguments", "{body}");

            let done = CompleteArgs {
                summary: "Kept the old codes".into(),
                ..Default::default()
            };
            let (error, _, body) = answer(mcp.tasks_complete(Parameters(done)).await);
            assert!(!error, "{body}");
            let stored = state.tasks.result_of(&id).await.unwrap().unwrap();
            assert_eq!(stored.question, None);
            assert_eq!(stored.files, vec!["src/parser.rs".to_owned()]);
            assert_eq!(
                state.tasks.task(&id).await.unwrap().unwrap().state,
                TaskState::Done
            );

            // A second completion of the ended task leaves its result.
            let late = WorkResult {
                files: vec!["src/other.rs".into()],
                ..Default::default()
            };
            state
                .tasks
                .complete_with(&id, "again", Outcome::Done, Some(&late))
                .await
                .unwrap();
            assert_eq!(state.tasks.result_of(&id).await.unwrap().unwrap(), stored);
        }

        /// D6: an agent that cannot start says why, in its own words, instead
        /// of a bare "The call failed."
        #[tokio::test]
        async fn a_refused_agent_tells_the_lead_why() {
            let state = test_state("admin", Vec::new());
            state
                .agent_runtime
                .attach_for_test(FakeAgent::new("opencode").failing().manager())
                .await;
            let mcp = MuqunMcp::new(state, session("%1"));
            let args = DelegateArgs {
                agent_id: Some("opencode".into()),
                ..goal("fix the build")
            };
            let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
            assert!(error, "{body}");
            assert_eq!(body["error"], "agent_failed", "{body}");
            let message = body["message"].as_str().unwrap();
            assert!(message.starts_with("opencode "), "{body}");
            assert!(message.contains("fake agent is down"), "{body}");

            // The sign-in refusal an agent gives at dispatch is passed on as it is.
            let sentence =
                "Example is not signed in on this computer; run `example login` in a terminal";
            for refusal in [
                DispatchError::Unavailable(sentence.into()),
                DispatchError::Failure(format!(
                    "Example ACP request rejected (code -32000): {sentence}"
                )),
            ] {
                let state = test_state("admin", Vec::new());
                state
                    .agent_runtime
                    .attach_for_test(
                        FakeAgent::new("opencode")
                            .refusing_dispatch(refusal)
                            .manager(),
                    )
                    .await;
                let mcp = MuqunMcp::new(state, session("%1"));
                let args = DelegateArgs {
                    agent_id: Some("opencode".into()),
                    ..goal("fix the build")
                };
                let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
                assert!(error, "{body}");
                assert_eq!(body["error"], "agent_unavailable", "{body}");
                assert_eq!(body["message"], sentence, "{body}");
            }
        }

        /// Arguments come from a model: a wrong type, an unknown field in a
        /// result, or an oversized list is a tool error the model can read,
        /// over the real `/mcp` route.
        #[tokio::test]
        async fn malformed_work_arguments_are_tool_errors() {
            use axum::body::Body;
            use axum::extract::ConnectInfo;
            use axum::http::Request;
            use tower::ServiceExt as _;

            let state = test_state("admin", Vec::new());
            let token = state
                .mcp_tokens
                .issue(
                    TokenBinding::Pane {
                        session_id: "s1".into(),
                        pane_id: "%1".into(),
                    },
                    "test".into(),
                    60_000,
                )
                .await
                .unwrap()
                .token;
            let app = axum::Router::new()
                .merge(crate::mcp::mount(axum::Router::new()))
                .with_state(state.clone());
            let many: Vec<String> = (0..9).map(|n| format!("check {n}")).collect();
            let calls = [
                ("tasks.delegate", json!({ "goal": "g", "tier": 5 })),
                ("tasks.delegate", json!({ "goal": "g", "verify": many })),
                (
                    "tasks.complete",
                    json!({ "summary": "s", "result": { "files": [], "diff": "x" } }),
                ),
            ];
            for (name, arguments) in calls {
                let body = json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {
                        "name": name, "arguments": arguments,
                        "_meta": {
                            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
                            "io.modelcontextprotocol/clientCapabilities": {}
                        }
                    }
                });
                let mut request = Request::post(crate::mcp::MCP_PATH)
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("host", "127.0.0.1:23999")
                    .header("mcp-protocol-version", "2026-07-28")
                    .header("mcp-method", "tools/call")
                    .header("mcp-name", name)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(body.to_string()))
                    .unwrap();
                request.extensions_mut().insert(ConnectInfo(
                    "127.0.0.1:5".parse::<std::net::SocketAddr>().unwrap(),
                ));
                let response = app.clone().oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let answer: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(status, axum::http::StatusCode::OK, "{name}: {answer}");
                assert_eq!(answer["result"]["isError"], true, "{name}: {answer}");
                let text = answer["result"]["content"][0]["text"].as_str().unwrap();
                assert!(!text.is_empty(), "{name}: {answer}");
            }
            assert!(state
                .tasks
                .list_for(None, None, 10)
                .await
                .unwrap()
                .is_empty());
        }

        #[tokio::test]
        async fn warm_reuse_survives_mid_run_pool_agent_switch() {
            let state = test_state("admin", Vec::new());
            let claude_bot = FakeAgent::new("claude").with_sessions(&[("claude_new", 1)]);
            let opencode_bot = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
            state
                .agent_runtime
                .attach_for_test(claude_bot.manager())
                .await;
            state
                .agent_runtime
                .attach_for_test(opencode_bot.manager())
                .await;
            let lead = pane_task(&state, "%7").await;
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("claude")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let (error, _, first) = answer(
                mcp.tasks_delegate(Parameters(goal("implement merged shipping")))
                    .await,
            );
            assert!(!error, "{first}");
            assert_eq!(first["effective_agent"], "claude");
            let first_id = TaskId(first["task_id"].as_str().unwrap().into());
            state
                .tasks
                .complete(&first_id, "initial implementation complete", Outcome::Done)
                .await
                .unwrap();

            // Mid-run pool switch replaces `claude` with `opencode`!
            crate::orchestration::settings::write(
                &state.db,
                crate::orchestration::settings::Patch {
                    enabled: Some(true),
                    agent_pool: Some(vec![spec("opencode")]),
                    ..Default::default()
                },
                "owner",
            )
            .await
            .unwrap();

            // Continuing the existing warm `claude` Bot session for review rework MUST succeed!
            let (error, _, rework) = answer(
                mcp.tasks_delegate(Parameters(DelegateArgs {
                    reuse_task_id: Some(first_id.0.clone()),
                    ..goal("fix the 28 review findings in the same session")
                }))
                .await,
            );
            assert!(
                !error,
                "warm rework must be allowed after mid-run pool change: {rework}"
            );
            assert_eq!(rework["binding"]["asid"], "claude_new");
            assert_eq!(rework["effective_agent"], "claude");
        }

        #[tokio::test]
        async fn failed_429_session_stays_reusable_via_reuse_task_id() {
            let state = test_state("admin", Vec::new());
            let mut bot = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
            bot.sessions[0].status = crate::agents::domain::AgentSessionStatus::Failed;
            state.agent_runtime.attach_for_test(bot.manager()).await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let (error, _, first) = answer(
                mcp.tasks_delegate(Parameters(goal("implement aftersale")))
                    .await,
            );
            assert!(!error, "{first}");
            let first_id = first["task_id"].as_str().unwrap().to_owned();

            let (error, _, resumed) = answer(
                mcp.tasks_delegate(Parameters(DelegateArgs {
                    reuse_task_id: Some(first_id.clone()),
                    ..goal("continue aftersale after 429 cleared")
                }))
                .await,
            );
            assert!(
                !error,
                "failed session must remain reusable via reuse_task_id: {resumed}"
            );
            assert_ne!(resumed["task_id"].as_str().unwrap(), first_id);
            assert_eq!(resumed["binding"]["asid"], ASID);
        }

        #[tokio::test]
        async fn mcp_goal_compaction_idempotency_timeline_limit_result_and_scope_warnings() {
            let state = test_state("admin", Vec::new());
            let timeline: Vec<TimelineItem> = (1..=10)
                .map(|seq| assistant_text(seq, format!("step-{seq}")))
                .collect();
            let bot = FakeAgent::new("opencode")
                .with_sessions(&[("ses_a", 1), ("ses_b", 2)])
                .with_timeline(timeline);
            state.agent_runtime.attach_for_test(bot.manager()).await;
            let lead = pane_task(&state, "%7").await;
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("opencode")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;
            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let long_goal = format!("Implement card 992: {}", "detail ".repeat(120));

            // 1. Idempotent tasks.delegate + compact goal preview on parent reply.
            let (error, _, d1) = answer(
                mcp.tasks_delegate(Parameters(DelegateArgs {
                    goal: long_goal.clone(),
                    scope: Some(vec!["plugins/platform/order/src".into()]),
                    idempotency_key: Some("card-992-order-1".into()),
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{d1}");
            let t1 = d1["task_id"].as_str().unwrap().to_owned();
            assert_eq!(d1["goal_chars"], long_goal.chars().count());
            assert!(d1["goal"].as_str().unwrap().len() < long_goal.len());

            // Retry with same idempotency_key returns existing task without starting a second one.
            let (error, _, d1_retry) = answer(
                mcp.tasks_delegate(Parameters(DelegateArgs {
                    goal: long_goal.clone(),
                    idempotency_key: Some("card-992-order-1".into()),
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{d1_retry}");
            assert_eq!(d1_retry["task_id"], t1);
            assert_eq!(d1_retry["deduplicated"], true);

            // 2. Second sibling with overlapping scope produces scope_warnings.
            let (error, _, d2) = answer(
                mcp.tasks_delegate(Parameters(DelegateArgs {
                    goal: "edit order tests".into(),
                    scope: Some(vec!["plugins/platform/order/src/workbench.ts".into()]),
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{d2}");
            assert_eq!(d2["scope_warnings"][0]["task_id"], t1, "{d2}");

            // 3. timeline limit returns only tail N items.
            let (error, _, tl) = answer(
                mcp.tasks_read(Parameters(ReadArgs {
                    task_id: Some(t1.clone()),
                    what: What::Timeline,
                    limit: Some(3),
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{tl}");
            let items = tl["items"].as_array().unwrap();
            assert_eq!(items.len(), 3, "{tl}");

            // 4. tasks.send idempotency + delivery_state.
            let (error, _, s1) = answer(
                mcp.tasks_send(Parameters(SendArgs {
                    task_id: t1.clone(),
                    message: "also check permissions".into(),
                    idempotency_key: Some("send-key-1".into()),
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{s1}");
            assert_eq!(s1["delivery_state"], "steered_active_turn");
            let (error, _, s1_retry) = answer(
                mcp.tasks_send(Parameters(SendArgs {
                    task_id: t1.clone(),
                    message: "also check permissions".into(),
                    idempotency_key: Some("send-key-1".into()),
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{s1_retry}");
            assert_eq!(s1_retry["deduplicated"], true);

            // 5. tasks.read(what: "result") returns full un-truncated answer + result without goal bloat.
            let full_report = format!("Complete audit report:\n{}", "- verified line\n".repeat(40));
            state
                .tasks
                .complete_with(
                    &TaskId(t1.clone()),
                    &full_report,
                    Outcome::Done,
                    Some(&WorkResult {
                        files: vec!["plugins/platform/order/src/index.ts".into()],
                        ..Default::default()
                    }),
                )
                .await
                .unwrap();
            let (error, _, res_read) = answer(
                mcp.tasks_read(Parameters(ReadArgs {
                    task_id: Some(t1),
                    what: What::Result,
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{res_read}");
            assert!(res_read.get("goal").is_none(), "{res_read}");
            assert_eq!(res_read["truncated"], false);
            assert!(res_read["answer"]
                .as_str()
                .unwrap()
                .contains("Complete audit report:"));
            assert_eq!(
                res_read["result"]["files"][0],
                "plugins/platform/order/src/index.ts"
            );

            // 6. tasks.read(what: "run") returns compact subtask table, supersede status, and live pool health.
            let (error, _, run_view) = answer(
                mcp.tasks_read(Parameters(ReadArgs {
                    what: What::Run,
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{run_view}");
            assert_eq!(
                run_view["subtasks"].as_array().unwrap().len(),
                2,
                "{run_view}"
            );
            assert_eq!(run_view["totals"]["done_subtasks"], 1);
            assert_eq!(run_view["totals"]["active_subtasks"], 1);
            assert_eq!(
                run_view["current_pools"]["agent_pool"][0]["spec"]["agent"],
                "opencode"
            );
            assert_eq!(
                run_view["current_pools"]["agent_pool"][0]["health"],
                "healthy"
            );
            assert!(
                run_view["auto_review"]["review_gate"].is_string(),
                "{run_view}"
            );

            // 7. DB-archived report + section slicing + local reader cache materialization.
            state
                .tasks
                .save_report(
                    &TaskId(d2["task_id"].as_str().unwrap().to_owned()),
                    "# Audit Overview\nIntro line.\n\n## Must Fix\n- Fix lock order in shipping.ts:88\n\n## Verification\n- bun test passed",
                )
                .await
                .unwrap();
            let (error, _, rep_sec) = answer(
                mcp.tasks_read(Parameters(ReadArgs {
                    task_id: Some(d2["task_id"].as_str().unwrap().to_owned()),
                    what: What::Report,
                    section: Some("Must Fix".into()),
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{rep_sec}");
            assert_eq!(rep_sec["has_report"], true);
            assert!(rep_sec["local_cache_path"].as_str().is_some(), "{rep_sec}");
            assert!(
                rep_sec["content"]
                    .as_str()
                    .unwrap()
                    .contains("shipping.ts:88"),
                "{rep_sec}"
            );
            assert!(
                !rep_sec["content"]
                    .as_str()
                    .unwrap()
                    .contains("bun test passed"),
                "section filter must stop before next peer heading: {rep_sec}"
            );

            // 8. tasks.read(what: "changes") returns per-task touched files & per-file diff.
            let (error, _, changes_manifest) = answer(
                mcp.tasks_read(Parameters(ReadArgs {
                    task_id: Some(d2["task_id"].as_str().unwrap().to_owned()),
                    what: What::Changes,
                    ..Default::default()
                }))
                .await,
            );
            assert!(!error, "{changes_manifest}");
            assert!(
                changes_manifest["touched_files"].is_array(),
                "{changes_manifest}"
            );
        }

        #[tokio::test]
        async fn reusing_completed_scoped_bot_refreshes_credentials_updates_title_and_explains_cancellation(
        ) {
            let state = test_state("admin", Vec::new());
            let mut bot = FakeAgent::new("pi").with_sessions(&[("pi_new", 1)]);
            bot.sessions[0].title = "Research only — change no code, commit nothing".into();
            let scoped_servers = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            bot.scoped = Some(scoped_servers);
            let calls = bot.calls.clone();
            state.agent_runtime.attach_for_test(bot.manager()).await;

            let lead = pane_task(&state, "%7").await;
            store_run(
                &state,
                Setup {
                    lead_task: Some(&lead.0),
                    lead_asid: None,
                    agent_pool: vec![spec("pi")],
                    shepherd_pool: Vec::new(),
                    reviewer: None,
                    phase: "coding",
                    frozen: false,
                },
            )
            .await;

            let mcp = MuqunMcp::new(state.clone(), session("%7"));
            let (error, _, first) = answer(
                mcp.tasks_delegate(Parameters(goal(
                    "Research only — change no code, commit nothing",
                )))
                .await,
            );
            assert!(!error, "{first}");
            let first_id = TaskId(first["task_id"].as_str().unwrap().to_owned());
            state
                .tasks
                .complete(&first_id, "research findings ready", Outcome::Done)
                .await
                .unwrap();

            calls.lock().unwrap().clear();
            let (error, _, second) = answer(
                mcp.tasks_delegate(Parameters(DelegateArgs {
                    reuse_task_id: Some(first_id.0.clone()),
                    ..goal("Implement COS split-order storage and tests")
                }))
                .await,
            );
            assert!(!error, "{second}");
            let second_id = TaskId(second["task_id"].as_str().unwrap().to_owned());
            assert_ne!(second_id, first_id);
            assert_eq!(second["binding"]["asid"], "pi_new");
            assert_eq!(
                second["title"], "Implement COS split-order storage and tests",
                "reused task must carry its new goal title, not the previous session title: {second}"
            );
            assert!(
                calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|entry| entry == "refresh_credentials pi_new"),
                "reusing a completed scoped session must refresh credentials before prompting"
            );

            // Simulate the driver reload triggered by `refresh_session_credentials`:
            // it must mint a live token bound to the NEW task (`second_id`).
            let crate::mcp::run_tokens::RunSession::Fresh(servers) =
                crate::mcp::run_tokens::session_servers(&state.db, "pi", "pi_new").await
            else {
                panic!("expected a fresh run token for the reused session");
            };
            let header = servers[0]["headers"][0]["value"].as_str().unwrap();
            let raw_token = header.strip_prefix("Bearer ").unwrap();
            let crate::mcp::tokens::Resolved::Live(bot_session) =
                state.mcp_tokens.resolve(raw_token).await.unwrap()
            else {
                panic!("freshly rotated run token must resolve as live");
            };
            assert!(
                matches!(
                    &bot_session.binding,
                    crate::mcp::tokens::TokenBinding::Run { task_id, .. } if task_id == &second_id.0
                ),
                "rotated token must bind to the new task: {:?}",
                bot_session.binding
            );
            let bot_mcp = MuqunMcp::new(state.clone(), bot_session);
            let (bot_err, _, own_task) = answer(
                bot_mcp
                    .tasks_read(Parameters(ReadArgs {
                        task_id: Some(second_id.0.clone()),
                        ..Default::default()
                    }))
                    .await,
            );
            assert!(
                !bot_err,
                "bot must read its reused task without 403: {own_task}"
            );
            assert_eq!(own_task["task_id"], second_id.0);

            // Cancelling via tasks.cancel records explicit actor provenance in notices.
            let (cancel_err, _, _) = answer(
                mcp.tasks_cancel(Parameters(CancelArgs {
                    task_id: second_id.0.clone(),
                    name: None,
                }))
                .await,
            );
            assert!(!cancel_err);
            let cancelled = state.tasks.task(&second_id).await.unwrap().unwrap();
            assert_eq!(cancelled.state, TaskState::Cancelled);
            let notice = crate::tasks::notices::message(&state, &cancelled).await;
            assert!(
                notice.contains("it was cancelled by the parent assistant (tasks.cancel)."),
                "cancellation notice must state who cancelled and why: {notice}"
            );
            assert!(
                notice.contains("Implement COS split-order storage and tests"),
                "cancellation notice must name the new task title: {notice}"
            );
        }
    }

    #[test]
    fn ok_hub_call_attaches_native_image_content_without_truncating_base64() {
        let big_jpeg_b64 = "A".repeat(180_000);
        let upstream = json!({
            "server": "freefall",
            "tool": "freefall_observe",
            "isError": false,
            "result": {
                "content": [
                    { "type": "text", "text": "{\"seq\":1,\"width\":1280,\"height\":720}" },
                    { "type": "image", "data": big_jpeg_b64, "mimeType": "image/jpeg" }
                ],
                "structuredContent": { "seq": 1, "width": 1280, "height": 720 }
            }
        });
        let flat = crate::mcp::hub::present_call_result(&upstream);
        let res = ok_hub_call(flat);
        assert_ne!(res.is_error, Some(true));
        let structured = res.structured_content.expect("structured summary");
        assert!(
            structured.get("truncated").is_none(),
            "metadata summary must not be marked truncated: {structured}"
        );
        assert_eq!(structured["images"][0]["mimeType"], "image/jpeg");
        assert_eq!(structured["images"][0]["base64Bytes"], 180_000);
        assert_eq!(
            res.content.len(),
            2,
            "expected 1 JSON text block + 1 native ImageContent"
        );
        match &res.content[1] {
            ContentBlock::Image(img) => {
                assert_eq!(img.mime_type, "image/jpeg");
                assert_eq!(img.data.len(), 180_000);
            }
            other => panic!("expected ContentBlock::Image, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn omitted_idempotency_key_auto_deduplicates_active_delegate_and_send_and_reports_undelivered_errors(
    ) {
        use crate::tasks::service::Outcome;
        let state = test_state("admin", Vec::new());
        state
            .agent_runtime
            .attach_for_test(FakeAgent::new("opencode").manager())
            .await;
        let mcp = MuqunMcp::new(state.clone(), session("%9"));

        // 1. Retrying tasks.delegate without idempotency_key while open deduplicates.
        let (err1, _, d1) = answer(
            mcp.tasks_delegate(Parameters(DelegateArgs {
                goal: "Refactor refund sheet state".into(),
                ..Default::default()
            }))
            .await,
        );
        assert!(!err1, "{d1}");
        let tid = d1["task_id"].as_str().unwrap().to_owned();
        assert!(d1.get("deduplicated").is_none(), "{d1}");

        let (err2, _, d2) = answer(
            mcp.tasks_delegate(Parameters(DelegateArgs {
                goal: "Refactor refund sheet state".into(),
                ..Default::default()
            }))
            .await,
        );
        assert!(!err2, "{d2}");
        assert_eq!(d2["task_id"], tid);
        assert_eq!(d2["deduplicated"], true);

        // 2. Retrying tasks.send without idempotency_key while the Bot turn is active deduplicates.
        state
            .tasks
            .complete(&TaskId(tid.clone()), "round 1 done", Outcome::Done)
            .await
            .unwrap();
        let (err_s1, _, s1) = answer(
            mcp.tasks_send(Parameters(SendArgs {
                task_id: tid.clone(),
                message: "Please also cover concurrent cancel-return versions".into(),
                ..Default::default()
            }))
            .await,
        );
        assert!(!err_s1, "{s1}");
        assert!(s1.get("deduplicated").is_none(), "{s1}");

        let (err_s2, _, s2) = answer(
            mcp.tasks_send(Parameters(SendArgs {
                task_id: tid.clone(),
                message: "Please also cover concurrent cancel-return versions".into(),
                ..Default::default()
            }))
            .await,
        );
        assert!(!err_s2, "{s2}");
        assert_eq!(s2["deduplicated"], true);

        // Once the Bot finishes Round 2, an intentional new round with the same text is NOT blocked.
        state
            .tasks
            .complete(&TaskId(tid.clone()), "round 2 done", Outcome::Done)
            .await
            .unwrap();
        let (err_s3, _, s3) = answer(
            mcp.tasks_send(Parameters(SendArgs {
                task_id: tid.clone(),
                message: "Please also cover concurrent cancel-return versions".into(),
                ..Default::default()
            }))
            .await,
        );
        assert!(!err_s3, "{s3}");
        assert!(s3.get("deduplicated").is_none(), "{s3}");

        // 3. A failed tasks.send explicitly tells the caller nothing was delivered or queued.
        let (err_missing, _, missing_body) = answer(
            mcp.tasks_send(Parameters(SendArgs {
                task_id: "t_nonexistent_123".into(),
                message: "follow up".into(),
                ..Default::default()
            }))
            .await,
        );
        assert!(err_missing);
        assert_eq!(missing_body["delivered"], false, "{missing_body}");
        assert!(
            missing_body["message"]
                .as_str()
                .unwrap_or("")
                .contains("No message was delivered or queued"),
            "{missing_body}"
        );
    }

    #[tokio::test]
    async fn unnamed_model_delegation_skips_unlisted_pool_model_and_names_agent_and_model_on_error()
    {
        use crate::agents::domain::ModelInfo;
        use crate::orchestration::{settings, ReviewerSpec};

        let state = test_state("admin", Vec::new());
        let mut opencode = FakeAgent::new("opencode");
        opencode.catalog.models = vec![ModelInfo {
            provider_id: "nexus-fireworks".into(),
            id: "auto".into(),
            name: "Nexus Auto".into(),
            family: None,
            limit: None,
            variants: None,
            cost: None,
            enabled: true,
            status: None,
        }];
        state
            .agent_runtime
            .attach_for_test(opencode.manager())
            .await;

        // Pool entry 0 names a stale model not in opencode's catalog; entry 1 names a valid model.
        settings::write(
            &state.db,
            settings::Patch {
                enabled: Some(true),
                agent_pool: Some(vec![
                    ReviewerSpec {
                        agent: "opencode".into(),
                        model: Some("removed-provider/stale-model".into()),
                        variant: None,
                        machine: None,
                    },
                    ReviewerSpec {
                        agent: "opencode".into(),
                        model: Some("nexus-fireworks/auto".into()),
                        variant: None,
                        machine: None,
                    },
                ]),
                ..Default::default()
            },
            "owner",
        )
        .await
        .unwrap();

        let mcp = MuqunMcp::new(state.clone(), session("%11"));
        // 1. Unnamed-model delegation automatically skips the stale pool entry and succeeds on entry 1.
        let (error, _, body) = answer(
            mcp.tasks_delegate(Parameters(DelegateArgs {
                goal: "Verify merchant import counters".into(),
                ..Default::default()
            }))
            .await,
        );
        assert!(!error, "{body}");
        assert_eq!(body["effective_agent"], "opencode");
        assert_eq!(body["effective_model"], "nexus-fireworks/auto");

        // 2. Explicitly requesting an unknown model names both the agent and the model in the error.
        settings::write(
            &state.db,
            settings::Patch {
                enabled: Some(false),
                agent_pool: Some(Vec::new()),
                ..Default::default()
            },
            "owner",
        )
        .await
        .unwrap();
        let (err_bad, _, bad_body) = answer(
            mcp.tasks_delegate(Parameters(DelegateArgs {
                goal: "Run with bad model".into(),
                agent_id: Some("opencode".into()),
                model: Some("nonexistent-provider/ghost-v9".into()),
                ..Default::default()
            }))
            .await,
        );
        assert!(err_bad, "{bad_body}");
        let msg = bad_body["message"].as_str().unwrap_or("");
        assert!(msg.contains("nonexistent-provider/ghost-v9"), "{bad_body}");
        assert!(msg.contains("opencode"), "{bad_body}");
    }
}

/// The seat of a Bot a run's session delegates: in that run, as a Bot.
fn bot_seat(run_id: Option<&str>) -> Option<crate::tasks::attempts::RunSeat> {
    run_id.map(|run_id| crate::tasks::attempts::RunSeat {
        run_id: run_id.to_owned(),
        role: crate::orchestration::kernel::types::Role::Bot,
    })
}
