//! Telling a parent how its delegation ended, so it need not poll.
//!
//! `tasks.delegate` records where it was asked from ([`NoticeTarget`]): the
//! agent service's session. (A pane target, recorded for a terminal agent
//! by gateways that drove them, is given up: nothing is typed into panes.)
//! When the
//! child reaches a reported state ([`REPORTED_STATES`]) and that session is
//! idle -- its turn over -- a marked Markdown result goes into it through
//! the prompt channel. Clients present it as a folded task notice. A parent still in its turn (inside a
//! `tasks.wait`, say) is sent nothing; the wait answers it, and a state a
//! wait returned is not sent again. Each state is told once, recorded on
//! the child in the store, so a restart does not tell it twice.

use std::time::Duration;

use super::domain::{now_ms, NoticeTarget, Task, TaskBinding, TaskState, REPORTED_STATES};
use super::events::TaskDomainEvent;
use crate::agents::domain::{AgentDomainEvent, AgentSessionStatus};
use crate::agents::ports::agent::{task_notice_body, TASK_NOTICE_PREFIX};
use crate::AppState;

/// How far back an untold state is still worth telling.
const LOOKBACK: Duration = Duration::from_secs(24 * 60 * 60);
/// Untold states looked at per pass, newest first: one a parent cannot take
/// yet never keeps a newer one waiting, and one it never will is resolved
/// at once.
const BATCH: usize = 50;
/// A pass also runs this often, so a waiting parent's line stays current.
const SWEEP: Duration = Duration::from_secs(30);
/// How long a failed send is tried again before its result is given up.
const RETRY_WITHIN: Duration = Duration::from_secs(60 * 60);
/// Maximum file paths inlined in notices and summary `answer` before pointing
/// to `result.files` / `tasks.read(what: "changes")`.
const INLINE_FILES_CAP: usize = 6;

fn format_compact_file_list(heading: &str, files: &[&str]) -> String {
    let shown: Vec<String> = files
        .iter()
        .take(INLINE_FILES_CAP)
        .map(|p| format!("`{p}`"))
        .collect();
    if files.len() <= INLINE_FILES_CAP {
        format!("**{heading} ({}):** {}", files.len(), shown.join(", "))
    } else {
        let more = files.len() - INLINE_FILES_CAP;
        format!(
            "**{heading} ({}):** {} (+{more} more)",
            files.len(),
            shown.join(", ")
        )
    }
}

/// Maximum characters for a single task notice delivered to a parent session.
/// Matches `MAX_SUMMARY_BYTES` (32 KiB) so full multi-section Bot reports are
/// never cut off mid-sentence.
pub(crate) const MAX_RESULT_CHARS: usize = 32_000;
/// Maximum combined characters for a parallel batch notice (`barrier_group`),
/// giving a 4-Bot batch up to ~32k characters per Bot instead of <1k.
pub(crate) const MAX_BATCH_RESULT_CHARS: usize = 128_000;

/// Tell parents for the life of the gateway: on every child update to a
/// reported state, every session going idle, and every [`SWEEP`].
pub(crate) fn spawn(state: AppState) {
    let mut tasks = state.task_events.subscribe();
    let mut agents = state.agent_runtime.subscribe_events();
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        let mut sweep = tokio::time::interval(SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = sweep.tick() => {
                    state.tasks.republish_waiting_parents().await;
                }
                event = tasks.recv() => match event {
                    Ok(TaskDomainEvent::Updated { task, .. }) if REPORTED_STATES.contains(&task.state) => {}
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
                event = agents.recv() => match event {
                    Ok(AgentDomainEvent::StatusChanged { status: AgentSessionStatus::Idle, .. }) => {}
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
            deliver(&state).await;
        }
    });
}

/// One pass: tell every idle parent its child's untold state. How many were told.
pub(crate) async fn deliver(state: &AppState) -> usize {
    let since = now_ms().saturating_sub(LOOKBACK.as_millis() as u64);
    let pending = match state.tasks.pending_notices_with_barrier(since, BATCH).await {
        Ok(pending) => pending,
        Err(error) => {
            tracing::debug!(%error, "notices: pending lookup failed");
            return 0;
        }
    };
    let mut immediate = Vec::new();
    let mut group_index: std::collections::HashMap<(NoticeTarget, String), usize> =
        std::collections::HashMap::new();
    let mut barrier_groups: Vec<(NoticeTarget, String, Vec<Task>)> = Vec::new();
    for item in pending {
        // A child waiting for input surfaces right away so it never deadlocks a batch.
        if item.task.state != TaskState::Waiting {
            if let Some(group) = item.barrier_group {
                let key = (item.target.clone(), group.clone());
                if let Some(&idx) = group_index.get(&key) {
                    barrier_groups[idx].2.push(item.task);
                } else {
                    group_index.insert(key, barrier_groups.len());
                    barrier_groups.push((item.target, group, vec![item.task]));
                }
                continue;
            }
        }
        immediate.push((item.task, item.target));
    }

    let mut told = 0;
    for (child, target) in immediate {
        told += deliver_one(state, child, &target).await;
    }
    for (target, group, mut children) in barrier_groups {
        children.sort_by_key(|t| (t.created_ms, t.seq));
        let all_members = match state
            .tasks
            .barrier_group_tasks(&target, &group, since)
            .await
        {
            Ok(members) => members,
            Err(error) => {
                tracing::debug!(%error, barrier_group = %group, "notices: barrier lookup failed");
                continue;
            }
        };
        // Group results already available into one wakeup. A running sibling
        // must not prevent the Lead from reviewing a finished Bot's work.
        told += deliver_barrier_group(state, &target, &group, all_members.len(), children).await;
    }
    told
}

async fn deliver_one(state: &AppState, child: Task, target: &NoticeTarget) -> usize {
    let child = match state.tasks.task(&child.id).await {
        Ok(Some(now)) if REPORTED_STATES.contains(&now.state) => now,
        _ => return 0,
    };
    if state.tasks.is_told(&child).await {
        return 0;
    }
    if let Some(why) = stale_pre_restart_notice(state, &child, target).await {
        tracing::info!(task = %child.id.0, why, "notices: suppressing stale pre-restart notice");
        state.tasks.told_task(&child).await;
        return 0;
    }
    let readiness = match parent_ended(state, &child).await {
        Some(why) => Ready::Never(why),
        None => ready(state, target).await,
    };
    match readiness {
        Ready::NotYet => return 0,
        // The record is the Home row and the parent's own summary.
        Ready::Never(why) => {
            tracing::info!(task = %child.id.0, why, "notices: the parent is not told");
            state.tasks.told_task(&child).await;
            return 0;
        }
        Ready::Now => {}
    }
    let line = message(state, &child).await;
    // The child may have been reopened or moved to a failover attempt while
    // we prepared the message: never tell a stale reported state.
    match state.tasks.task(&child.id).await {
        Ok(Some(now)) if now.seq == child.seq && REPORTED_STATES.contains(&now.state) => {}
        _ => return 0,
    }
    // The run's own message may have listed it since it was read.
    if state.tasks.is_told(&child).await {
        return 0;
    }
    // Its parent may have been stopped since it was read.
    if let Some(why) = parent_ended(state, &child).await {
        tracing::info!(task = %child.id.0, why, "notices: the parent is not told");
        state.tasks.told_task(&child).await;
        return 0;
    }
    if let NoticeTarget::Session { asid, .. } = target {
        state
            .tasks
            .settle_unrelated_idle_tasks_before_notice(state, asid, std::slice::from_ref(&child))
            .await;
    }
    match send(state, target, &line).await {
        Ok(()) => {
            state.tasks.told_task(&child).await;
            1
        }
        // A send that failed is tried again within the same hour, no longer.
        Err(error) if recent(&child) => {
            tracing::debug!(task = %child.id.0, %error, "notices: not told yet");
            0
        }
        Err(error) => {
            tracing::info!(task = %child.id.0, %error, "notices: the parent is not told");
            state.tasks.told_task(&child).await;
            0
        }
    }
}

/// Whether `child` settled before this Gateway process booted and its parent
/// run or session had already finished, heard, or progressed past that state
/// before the restart (preventing day-old pre-restart tasks from waking Lead
/// on reboot while still delivering fresh post-boot `RESTART_INTERRUPTED` moves).
async fn stale_pre_restart_notice(
    state: &AppState,
    child: &Task,
    target: &NoticeTarget,
) -> Option<&'static str> {
    let boot_ms = state.tasks.started_ms();
    if child.updated_ms >= boot_ms {
        return None;
    }
    if let Some(run_id) = state.tasks.run_of(&child.id).await.ok().flatten() {
        if let Ok(Some(run)) = crate::orchestration::store::read(&state.db, run_id).await {
            if crate::orchestration::attention::finished(&run) {
                return Some("orchestration run already finished before restart");
            }
            let gates = &run.state.gates;
            if let Some(note) = gates.notes.iter().rev().find(|n| n.task_id == child.id.0) {
                if note.read || note.seq <= gates.heard {
                    return Some("result already heard by run Lead before restart");
                }
            } else if gates.heard > 0 && gates.unheard() == 0 {
                return Some("all pre-restart Bot settles already heard by Lead");
            }
        }
    }
    if matches!(child.state, TaskState::IdleUnconfirmed | TaskState::Waiting)
        && state.tasks.pending_queued_sends(&child.id) == 0
    {
        if boot_ms.saturating_sub(child.updated_ms) > 6 * 60 * 60 * 1000
            && child.state == TaskState::IdleUnconfirmed
        {
            return Some("stale pre-restart idle_unconfirmed task");
        }
        if let NoticeTarget::Session { agent_id, asid } = target {
            if let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await {
                if let Ok(parent_session) = manager.sessions().get_session(asid).await {
                    if parent_session.updated_ms < boot_ms
                        && parent_session.updated_ms > child.updated_ms.saturating_add(5_000)
                    {
                        return Some(
                            "parent session already progressed after child settled before restart",
                        );
                    }
                }
            }
        }
    }
    None
}

async fn deliver_barrier_group(
    state: &AppState,
    target: &NoticeTarget,
    group: &str,
    total_members: usize,
    children: Vec<Task>,
) -> usize {
    if children.is_empty() {
        return 0;
    }
    let mut active_children = Vec::with_capacity(children.len());
    for child in children {
        if state.tasks.is_told(&child).await {
            continue;
        }
        match state.tasks.task(&child.id).await {
            Ok(Some(now)) if now.seq == child.seq && REPORTED_STATES.contains(&now.state) => {}
            _ => continue,
        }
        if let Some(why) = stale_pre_restart_notice(state, &child, target).await {
            tracing::info!(task = %child.id.0, barrier_group = %group, why, "notices: suppressing stale pre-restart notice");
            state.tasks.told_task(&child).await;
            continue;
        }
        if let Some(why) = parent_ended(state, &child).await {
            tracing::info!(task = %child.id.0, barrier_group = %group, why, "notices: the parent is not told");
            state.tasks.told_task(&child).await;
        } else {
            active_children.push(child);
        }
    }
    if active_children.is_empty() {
        return 0;
    }
    match ready(state, target).await {
        Ready::NotYet => return 0,
        Ready::Never(why) => {
            for child in &active_children {
                tracing::info!(task = %child.id.0, barrier_group = %group, why, "notices: the parent is not told");
                state.tasks.told_task(child).await;
            }
            return 0;
        }
        Ready::Now => {}
    }
    let line = if active_children.len() == 1 {
        message(state, &active_children[0]).await
    } else {
        batch_message(
            state,
            group,
            total_members.max(active_children.len()),
            &active_children,
        )
        .await
    };
    let any_recent = active_children.iter().any(recent);
    // Its parent may have been stopped since it was read.
    if let Some(why) = parent_ended(state, &active_children[0]).await {
        for child in &active_children {
            tracing::info!(task = %child.id.0, barrier_group = %group, why, "notices: the parent is not told");
            state.tasks.told_task(child).await;
        }
        return 0;
    }
    if let NoticeTarget::Session { asid, .. } = target {
        state
            .tasks
            .settle_unrelated_idle_tasks_before_notice(state, asid, &active_children)
            .await;
    }
    match send(state, target, &line).await {
        Ok(()) => {
            let count = active_children.len();
            for child in &active_children {
                state.tasks.told_task(child).await;
            }
            count
        }
        Err(error) if any_recent => {
            tracing::debug!(barrier_group = %group, %error, "notices: batch not told yet");
            0
        }
        Err(error) => {
            for child in &active_children {
                tracing::info!(task = %child.id.0, barrier_group = %group, %error, "notices: the parent is not told");
                state.tasks.told_task(child).await;
            }
            0
        }
    }
}

/// Consolidated parent wakeup for the available results in a parallel group.
pub(crate) async fn batch_message(
    state: &AppState,
    group: &str,
    total_members: usize,
    children: &[Task],
) -> String {
    let label = one_plain_line(group, 80);
    let label = label.trim_start_matches(['/', '!', ':', ' ']);
    let header = format!(
        "Parallel batch \"{label}\": {} new results from {} tasks\n\n",
        children.len(),
        total_members
    );
    let per_item_budget = (MAX_BATCH_RESULT_CHARS.saturating_sub(header.len())
        / children.len().max(1))
    .clamp(8_000, MAX_RESULT_CHARS);
    let mut parts = Vec::with_capacity(children.len());
    for child in children {
        let message = message(state, child).await;
        let body = task_notice_body(&message).unwrap_or(&message);
        let (_, body) = crate::agents::ports::agent::split_task_notice_source(body);
        parts.push(markdown_result_with_hint(
            body,
            per_item_budget,
            Some(&child.id.0),
        ));
    }
    format!(
        "{TASK_NOTICE_PREFIX}{}",
        markdown_result_with_hint(
            &format!("{header}{}", parts.join("\n\n---\n\n")),
            MAX_BATCH_RESULT_CHARS,
            None,
        )
    )
}

/// Why a child's parent task will never take its result: it ended (the
/// owner cancelled it, say) -- telling it would start a turn nobody wants.
/// The Lead of a run under way that nobody stopped has not: its run waits
/// for it to hear its Bots, and its attempt is kept open for that. A Lead
/// whose run has finished takes no more of that run's results, even while
/// its task stays open.
async fn parent_ended(state: &AppState, child: &Task) -> Option<&'static str> {
    let parent = child.parent.as_ref()?;
    let parent = state.tasks.task(parent).await.ok()??;
    match crate::orchestration::run_led_by(state, &parent.id).await {
        Some((run, true)) => {
            let childs = state.tasks.run_of(&child.id).await.ok().flatten();
            if childs.as_deref() == Some(run.as_str()) {
                return Some("the run has ended");
            }
        }
        Some((_, false)) if parent.state != TaskState::Cancelled => return None,
        _ => {}
    }
    parent
        .state
        .is_terminal()
        .then_some("the parent task has ended")
}

/// Whether a target can be told now.
enum Ready {
    Now,
    /// Its turn is not over yet.
    NotYet,
    /// It never will be: the session is gone, or the target is a pane.
    Never(&'static str),
}

/// Whether `child`'s untold move is recent enough to try a failed send again.
fn recent(child: &Task) -> bool {
    now_ms().saturating_sub(child.updated_ms) < RETRY_WITHIN.as_millis() as u64
}

async fn ready(state: &AppState, target: &NoticeTarget) -> Ready {
    // A paused run's Lead is woken by nothing until it resumes, and a run
    // task waiting for its next attempt is told in that attempt's session.
    if let NoticeTarget::Session { asid, .. } = target {
        if crate::orchestration::kernel::holds_wakes(state, asid).await
            || state.tasks.holds_notices(asid).await
        {
            return Ready::NotYet;
        }
    }
    match target {
        NoticeTarget::Session { agent_id, asid } => {
            if state.tasks.is_busy(asid) {
                return Ready::NotYet;
            }
            let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
                return Ready::NotYet;
            };
            match manager.sessions().get_session(asid).await {
                Ok(session)
                    if !matches!(
                        session.status,
                        AgentSessionStatus::Busy | AgentSessionStatus::Retry
                    ) =>
                {
                    Ready::Now
                }
                Err(error) if super::driver::session_gone(&error) => {
                    Ready::Never("the parent session is gone")
                }
                _ => Ready::NotYet,
            }
        }
        // Recorded for a terminal agent by an older gateway: nothing is
        // typed into a pane any more.
        NoticeTarget::Pane { .. } => Ready::Never("pane agents are no longer supported"),
    }
}

async fn send(state: &AppState, target: &NoticeTarget, line: &str) -> anyhow::Result<()> {
    let NoticeTarget::Session { agent_id, asid } = target else {
        anyhow::bail!("pane agents are no longer supported");
    };
    let manager = state
        .agent_runtime
        .manager_for_agent(agent_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("{agent_id} is not attached"))?;
    manager
        .prompts()
        .send_prompt(
            &crate::agents::domain::AgentSessionId(asid.clone()),
            line,
            &[],
            None,
        )
        .await?;
    Ok(())
}

/// `text` as one line of plain prose: escape sequences (CSI, OSC and other
/// `ESC` forms) and control characters gone, line breaks and tabs turned
/// into single spaces, at most `max` characters.
pub(crate) fn one_plain_line(text: &str, max: usize) -> String {
    clean_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// Keep Markdown structure while dropping terminal controls. Notices only go
/// to agent prompts, never to a terminal or shell command parser. When an
/// unusually large output exceeds `max`, append an explicit `tasks.read` hint
/// instead of silently chopping mid-sentence.
fn markdown_result_with_hint(text: &str, max: usize, task_id: Option<&str>) -> String {
    let cleaned = clean_text(text);
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_owned();
    }
    let hint = match task_id {
        Some(id) => format!(
            "\n\n… [truncated in notice; call tasks.read(task_id: \"{id}\", what: \"timeline\") for full output]"
        ),
        None => "\n\n… [truncated in notice; call tasks.read with what: \"timeline\" for full output]".to_owned(),
    };
    let hint_chars = hint.chars().count();
    if max <= hint_chars {
        return trimmed.chars().take(max).collect();
    }
    let head: String = trimmed.chars().take(max - hint_chars).collect();
    format!("{}{hint}", head.trim_end())
}

fn clean_text(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let normalized = text.replace("\r\n", "\n");
    let mut chars = normalized.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters, then one final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC, DCS, SOS, PM, APC: up to BEL or ST.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\t' => plain.push(c),
            '\r' => plain.push('\n'),
            c if c.is_control() => {}
            c => plain.push(c),
        }
    }
    plain
}

/// Choose the fuller report between a session's final assistant message and the
/// un-squashed summary passed to `tasks.complete`.
pub(crate) fn prefer_fuller_report(
    timeline_answer: Option<String>,
    event_note: Option<String>,
) -> Option<String> {
    let answer = timeline_answer
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let note = event_note
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    match (answer, note) {
        (Some(a), Some(n)) => {
            if a.contains(&n) {
                Some(a)
            } else if n.contains(&a) || n.chars().count() > a.chars().count() {
                Some(n)
            } else {
                Some(a)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(n)) => Some(n),
        (None, None) => None,
    }
}

fn append_work_result(
    mut body: String,
    result: &crate::orchestration::kernel::types::WorkResult,
    is_review_task: bool,
) -> String {
    if let Some(question) = result.question.as_deref().map(str::trim) {
        if !question.is_empty() && !body.contains(question) {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str("**Question:** ");
            body.push_str(question);
        }
    }
    if let Some(review) = &result.review {
        let verdict = match review.outcome {
            crate::orchestration::kernel::types::ReviewOutcome::Pass => "pass",
            crate::orchestration::kernel::types::ReviewOutcome::ChangesRequested => {
                "changes_requested"
            }
        };
        let label = if is_review_task {
            format!("**Review ({verdict}):**")
        } else {
            format!("**Author self-check ({verdict}, not independent review):**")
        };
        let summary = review.summary.trim();
        if !summary.is_empty() && !body.contains(summary) {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(&format!("{label} {summary}"));
        }
        let missing_issues: Vec<String> = review
            .issues
            .iter()
            .filter(|issue| !issue.note.trim().is_empty() && !body.contains(issue.note.trim()))
            .map(|issue| match (&issue.file, issue.line) {
                (Some(file), Some(line)) => {
                    format!(
                        "- [{}] `{file}:{line}`: {}",
                        issue.severity,
                        issue.note.trim()
                    )
                }
                (Some(file), None) => {
                    format!("- [{}] `{file}`: {}", issue.severity, issue.note.trim())
                }
                _ => format!("- [{}] {}", issue.severity, issue.note.trim()),
            })
            .collect();
        if !missing_issues.is_empty() {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(&missing_issues.join("\n"));
        }
    }
    let missing_files: Vec<&str> = result
        .files
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !body.contains(*s))
        .collect();
    if !missing_files.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&format_compact_file_list("Files", &missing_files));
    }
    let missing_verify: Vec<String> = result
        .verification
        .iter()
        .filter(|v| !v.command.trim().is_empty() && !body.contains(v.command.trim()))
        .map(|v| match v.passed {
            Some(true) => format!("`{}` (passed)", v.command.trim()),
            Some(false) => format!("`{}` (**failed**)", v.command.trim()),
            None => format!("`{}`", v.command.trim()),
        })
        .collect();
    if !missing_verify.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        if missing_verify.len() == 1 {
            body.push_str("**Verification:** ");
            body.push_str(&missing_verify[0]);
        } else {
            body.push_str("**Verification:**\n");
            for (idx, item) in missing_verify.iter().enumerate() {
                if idx > 0 {
                    body.push('\n');
                }
                body.push_str("- ");
                body.push_str(item);
            }
        }
    }
    let missing_open: Vec<String> = result
        .open_issues
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !body.contains(*s))
        .map(|s| format!("- {s}"))
        .collect();
    if !missing_open.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str("**Open issues:**\n");
        body.push_str(&missing_open.join("\n"));
    }
    body
}

/// Assemble the full un-squashed report body for `child` (redacted of secrets).
///
/// When `child` completed via `tasks.complete`, only assistant messages emitted
/// *after* the `tasks.complete` tool call are considered alongside the
/// `tasks.complete` summary, preventing pre-completion progress narration from
/// replacing the actual final report.
pub(crate) async fn task_report_body(state: &AppState, child: &Task) -> Option<String> {
    if let Some(frozen) = state.tasks.turn_settled_note(child).await {
        return Some(frozen);
    }
    let completion = state.tasks.completion_event(child).await;
    let completion_at_ms = completion.as_ref().map(|(at_ms, _)| *at_ms);
    let event_note = completion.map(|(_, note)| note);
    let timeline_answer = match &child.binding {
        TaskBinding::AgentSession { .. }
            if matches!(child.state, TaskState::Done | TaskState::IdleUnconfirmed) =>
        {
            super::service::task_timeline_answer(state, child, completion_at_ms).await
        }
        _ => None,
    };
    let mut raw = prefer_fuller_report(timeline_answer, event_note)
        .or_else(|| child.summary.clone())
        .unwrap_or_default();
    if let Ok(Some(work_result)) = state.tasks.result_of(&child.id).await {
        let is_review_task = state
            .tasks
            .spec_of(&child.id)
            .await
            .ok()
            .flatten()
            .is_some_and(|s| s.purpose == crate::orchestration::kernel::types::WorkPurpose::Review);
        raw = append_work_result(raw, &work_result, is_review_task);
    }
    let observed_changes = super::service::extract_task_changes(state, child).await;
    let missing_observed: Vec<&str> = observed_changes
        .unreported_files
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty() && !raw.contains(*p))
        .collect();
    if !missing_observed.is_empty() {
        let (still_modified, reverted_touches) =
            partition_observed_files(child.cwd.as_deref(), child.created_ms, &missing_observed)
                .await;
        if !still_modified.is_empty() {
            if !raw.is_empty() {
                raw.push_str("\n\n");
            }
            raw.push_str(&format_compact_file_list(
                "Observed modified files (session timeline)",
                &still_modified,
            ));
        }
        if !reverted_touches.is_empty() {
            if !raw.is_empty() {
                raw.push_str("\n\n");
            }
            raw.push_str(&format_compact_file_list(
                "Touched during turn, clean at finish (session timeline)",
                &reverted_touches,
            ));
        }
    }
    let (redacted, _) = crate::mcp::reducer::redact_secrets(&raw);
    let trimmed = redacted.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Partition timeline-observed files in a git worktree into files still dirty
/// or committed during the task versus files touched mid-turn and reverted
async fn git_stdout_in(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Partition timeline-observed files in a git worktree into files still dirty
/// or committed during the task versus files touched mid-turn and reverted
/// clean before completion. Non-git workspaces keep all paths in the first set.
async fn partition_observed_files<'a>(
    cwd: Option<&str>,
    created_ms: u64,
    paths: &[&'a str],
) -> (Vec<&'a str>, Vec<&'a str>) {
    use std::collections::HashSet;
    use std::path::Path;

    let Some(cwd_str) = cwd.filter(|s| !s.trim().is_empty()) else {
        return (paths.to_vec(), Vec::new());
    };
    let dir = Path::new(cwd_str);
    if !dir.is_dir() {
        return (paths.to_vec(), Vec::new());
    }
    let Some(toplevel_raw) = git_stdout_in(dir, &["rev-parse", "--show-toplevel"]).await else {
        return (paths.to_vec(), Vec::new());
    };
    let toplevel = Path::new(toplevel_raw.trim());
    if !toplevel.is_dir() {
        return (paths.to_vec(), Vec::new());
    }

    let mut active: HashSet<String> = HashSet::new();
    let mut record_repo_rel = |rel: &str| {
        let trimmed = rel.trim().trim_matches('"');
        if trimmed.is_empty() {
            return;
        }
        let abs = toplevel.join(trimmed);
        let norm = crate::orchestration::normalize_changed_path(cwd_str, &abs.to_string_lossy());
        if !norm.is_empty() {
            active.insert(norm);
        }
    };

    if let Some(status_out) = git_stdout_in(dir, &["status", "--porcelain=v1", "-uall"]).await {
        for line in status_out.lines() {
            if line.len() > 3 {
                let entry = &line[3..];
                if let Some((old_p, new_p)) = entry.split_once(" -> ") {
                    record_repo_rel(old_p);
                    record_repo_rel(new_p);
                } else {
                    record_repo_rel(entry);
                }
            }
        }
    } else {
        return (paths.to_vec(), Vec::new());
    }

    let since_arg = format!("--since=@{}", created_ms / 1000);
    if let Some(log_out) =
        git_stdout_in(dir, &["log", &since_arg, "--name-only", "--pretty=format:"]).await
    {
        for line in log_out.lines() {
            record_repo_rel(line);
        }
    }

    let mut modified = Vec::new();
    let mut reverted = Vec::new();
    for &path in paths {
        let norm = crate::orchestration::normalize_changed_path(cwd_str, path);
        if active.contains(path) || (!norm.is_empty() && active.contains(&norm)) {
            modified.push(path);
        } else {
            reverted.push(path);
        }
    }
    (modified, reverted)
}

/// The line a parent is told: who, how it ended, and what it said.
pub(crate) async fn message(state: &AppState, child: &Task) -> String {
    let who = match &child.binding {
        TaskBinding::Peer { peer_name, .. } => one_plain_line(peer_name, 80),
        _ => format!(
            "The task \"{}\"",
            one_plain_line(
                &super::marker::title(
                    child.label.as_deref(),
                    child.session_title.as_deref(),
                    &child.goal
                ),
                120
            )
        ),
    };
    // The line starts with `who`: never a slash command, a shell escape or
    // a vim-style command.
    let who = who.trim_start_matches(['/', '!', ':', ' ']);
    let who = if who.is_empty() { "A sub-task" } else { who };
    let mut raw = task_report_body(state, child).await.unwrap_or_default();
    if let Some(failover) = state.tasks.task_failover_json(&child.id).await {
        let init_agent = failover["initial_agent"].as_str().unwrap_or("unknown");
        let init_model = failover["initial_model"]
            .as_str()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        let reason = failover["initial_end_reason"]
            .as_str()
            .unwrap_or("failover");
        let cur_agent = failover["current_agent"].as_str().unwrap_or("unknown");
        let cur_model = failover["current_model"]
            .as_str()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        let cur_n = failover["current_attempt"].as_u64().unwrap_or(2);
        raw.push_str(&format!(
            "\n\n[Note: executor switched automatically from {init_agent}{init_model} ({reason}) to {cur_agent}{cur_model} on attempt #{cur_n}.]"
        ));
    }
    if let Some((archived, _)) = state.tasks.report_of(&child.id).await {
        let chars = archived.chars().count();
        raw.push_str(&format!(
            "\n\n[Archived report stored in Gateway ({chars} chars); call tasks.read(task_id: \"{}\", what: \"report\") with section/offset/limit to read on demand.]",
            child.id.0
        ));
    }
    let pending_queued = state.tasks.pending_queued_sends(&child.id);
    if pending_queued > 0 && matches!(child.state, TaskState::Done | TaskState::IdleUnconfirmed) {
        raw.push_str(&format!(
            "\n\n[Note: {pending_queued} queued tasks.send message(s) had not been processed when this turn ended; wait for the session's next turn or follow up via reuse_task_id if it remains idle.]"
        ));
    }
    if child.state == TaskState::Failed
        && (raw.contains("(429)") || crate::orchestration::is_quota_or_capacity_error(&raw))
        && state.tasks.run_of(&child.id).await.ok().flatten().is_some()
    {
        raw.push_str(
            "\n\n(No other healthy Bot remained in the active pool for automatic failover. \
             Once rate limits recover or another model is added to the Bot pool, resume this \
             warm session in place via tasks.send or tasks.delegate with reuse_task_id.)",
        );
    }
    let restart_interrupted = child.state == TaskState::IdleUnconfirmed
        && state
            .tasks
            .events_of(&child.id)
            .await
            .ok()
            .and_then(|evs| {
                evs.last()
                    .map(|e| e.source == super::service::RESTART_INTERRUPTED)
            })
            .unwrap_or(false);
    let cancel_note = if child.state == TaskState::Cancelled && raw.is_empty() {
        state.tasks.cancellation_note(child).await
    } else {
        None
    };
    let result = markdown_result_with_hint(&raw, MAX_RESULT_CHARS, Some(&child.id.0));
    let waiting_how = if child.state == TaskState::Waiting {
        match state
            .tasks
            .waiting_state_json(state, &child.id, child.state, &child.binding)
            .await
            .as_ref()
            .and_then(|v| v.get("kind").and_then(serde_json::Value::as_str))
        {
            Some("tool_permission") => {
                "needs an answer (waiting for tool permission approval; send instructions via tasks.send to interrupt and redirect, or approve in Desktop)"
            }
            Some("question_form") => {
                "needs an answer (waiting for question form reply via tasks.send)"
            }
            Some("caller_reply") => {
                "needs an answer (blocked via tasks.complete; reply via tasks.send)"
            }
            Some("quota_hold") => {
                "needs an answer (waiting for model quota reset or pool failover)"
            }
            _ => "needs an answer",
        }
    } else {
        "needs an answer"
    };
    let (how, fallback) = match child.state {
        TaskState::Done => ("finished", "it is done."),
        TaskState::Waiting => (waiting_how, "it is waiting for you."),
        TaskState::IdleUnconfirmed if restart_interrupted => (
            "was interrupted by a gateway restart before calling tasks.complete (its session is preserved; resume via tasks.send or reuse_task_id)",
            "its turn was interrupted by a gateway restart.",
        ),
        TaskState::IdleUnconfirmed if !result.is_empty() => (
            "finished its turn with a reply (without calling tasks.complete)",
            "it left no message.",
        ),
        TaskState::IdleUnconfirmed => (
            "stopped without leaving a reply or calling tasks.complete",
            "it left no message.",
        ),
        TaskState::Cancelled => (
            "could not finish",
            cancel_note.as_deref().unwrap_or("it was cancelled."),
        ),
        _ => ("could not finish", "it failed."),
    };
    let result = if result.is_empty() { fallback } else { &result };
    let source = match &child.binding {
        TaskBinding::AgentSession { agent_id, asid } => {
            let source = crate::agents::ports::agent::TaskNoticeSource {
                task_id: child.id.0.clone(),
                agent_id: agent_id.clone(),
                asid: asid.clone(),
            };
            format!(
                "<!-- muqun-task-source {} -->\n\n",
                serde_json::to_string(&source).expect("string fields serialize")
            )
        }
        _ => String::new(),
    };
    format!("{TASK_NOTICE_PREFIX}{source}{who} {how}:\n\n{result}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::AgentSessionId;
    use crate::tasks::domain::{PrincipalKind, TaskId, TaskKind, TaskOrigin, TaskPrincipal};
    use crate::test_support::{test_device, test_state, FakeAgent};

    fn child(state: TaskState, summary: Option<&str>) -> Task {
        let now = now_ms();
        Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "build it".into(),
            cwd: None,
            binding: TaskBinding::Peer {
                peer_id: "peer-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: "t_r".into(),
                peer_name: "mini".into(),
                agent_id: None,
                model: None,
            },
            state,
            summary: summary.map(Into::into),
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Assistant,
                id: "a".into(),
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
        }
    }

    #[tokio::test]
    async fn a_reopened_task_reports_this_round_instead_of_the_previous_answer() {
        use crate::agents::domain::{AgentPart, TimelineItem, TimelineRole};
        for answer_at in [50, 150] {
            let app = test_state("admin", vec![]);
            let agent = FakeAgent::new("opencode")
                .with_sessions(&[("bot", 1)])
                .with_timeline(vec![TimelineItem {
                    id: "answer".into(),
                    message_id: "message".into(),
                    role: TimelineRole::Assistant,
                    part: AgentPart::Text {
                        text: "Detailed verification result".into(),
                    },
                    seq: 1,
                    updated_ms: answer_at,
                    ordinal: 1,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                }]);
            app.agent_runtime.attach_for_test(agent.manager()).await;
            let task = Task {
                binding: TaskBinding::AgentSession {
                    agent_id: "opencode".into(),
                    asid: "bot".into(),
                },
                created_ms: 1,
                reopened_ms: Some(100),
                reopen_count: 1,
                ..child(TaskState::Done, Some("Current round completed"))
            };
            let text = message(&app, &task).await;
            let body = task_notice_body(&text).unwrap();
            assert!(
                body.ends_with(if answer_at < 100 {
                    "Current round completed"
                } else {
                    "Detailed verification result"
                }),
                "{body}"
            );
        }
    }

    /// The line typed into a parent stays plain prose; the reminder to finish
    /// its own task rides on what it reads of the child (`tasks.read`,
    /// `tasks.wait`): only for a child with a result whose parent is open.
    #[tokio::test]
    async fn a_parent_reading_its_child_s_result_is_reminded_to_finish() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        for (name, parent_state, child_state, reminded) in [
            (
                "an open parent, a finished child",
                TaskState::Working,
                TaskState::Done,
                true,
            ),
            (
                "an ended parent",
                TaskState::Cancelled,
                TaskState::Done,
                false,
            ),
            (
                "a child still working",
                TaskState::Working,
                TaskState::Working,
                false,
            ),
        ] {
            let parent = app.tasks.insert_for_test(&child(parent_state, None)).await;
            let id = app
                .tasks
                .insert_for_test(&Task {
                    parent: Some(parent),
                    ..child(child_state, Some("built"))
                })
                .await;
            let answer =
                crate::mcp::tools::with_reminder(&app, serde_json::json!({ "task_id": id.0 }), &id)
                    .await;
            assert_eq!(
                answer.get("when_finished").is_some(),
                reminded,
                "{name}: {answer}"
            );
        }
        let line = message(&app, &child(TaskState::Done, Some("built"))).await;
        assert!(
            !line.contains("t_") && !line.contains("tasks.complete"),
            "{line}"
        );
    }

    /// A child reaching each reported state, its parent session idle or in
    /// its turn: what the parent is told, once.
    #[tokio::test]
    async fn a_parent_is_told_once_and_only_when_its_turn_is_over() {
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        for (state, summary, parent_busy) in [
            (TaskState::Done, Some("built"), false),
            (TaskState::Cancelled, None, false),
            (TaskState::Waiting, Some("which branch?"), false),
            // Mid-turn: nothing is sent; the wait answers it.
            (TaskState::Done, Some("built"), true),
        ] {
            let app = test_state("admin", vec![test_device("d1", "token")]);
            let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
            let prompts = agent.prompts.clone();
            app.agent_runtime.attach_for_test(agent.manager()).await;
            if parent_busy {
                app.tasks
                    .follow(
                        &app,
                        &AgentDomainEvent::StatusChanged {
                            asid: AgentSessionId("ses_parent".into()),
                            status: AgentSessionStatus::Busy,
                            error: None,
                            seq: 1,
                        },
                    )
                    .await;
            }
            let id = app.tasks.insert_for_test(&child(state, summary)).await;
            app.tasks.notify(&id, &parent).await;
            // A second pass -- or a restart, which reads the same record --
            // tells nothing more.
            deliver(&app).await;
            deliver(&app).await;
            let sent = prompts.lock().unwrap().clone();
            assert_eq!(sent.len(), usize::from(!parent_busy), "{state:?}");
            if !parent_busy {
                let body = task_notice_body(&sent[0]).expect("marked task notice");
                if let Some(summary) = summary {
                    assert!(body.ends_with(summary));
                }
            }
            if parent_busy {
                // The wait that answered it marks it told.
                app.tasks.told(&id, state).await;
                assert!(app.tasks.pending_notices(0, 10).await.unwrap().is_empty());
            }
        }
    }

    /// A parent that ended (the owner cancelled it) or a session that is gone
    /// is never told -- and the row is resolved, not left to block newer ones.
    #[tokio::test]
    async fn an_ended_parent_or_a_gone_session_is_not_told_and_does_not_wait() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let cancelled = app
            .tasks
            .insert_for_test(&child(TaskState::Cancelled, None))
            .await;
        for (parent, asid) in [(Some(cancelled), "ses_parent"), (None, "ses_gone")] {
            let id = app
                .tasks
                .insert_for_test(&Task {
                    parent,
                    ..child(TaskState::Done, Some("built"))
                })
                .await;
            let target = NoticeTarget::Session {
                agent_id: "opencode".into(),
                asid: asid.into(),
            };
            app.tasks.notify(&id, &target).await;
        }
        deliver(&app).await;
        assert!(prompts.lock().unwrap().is_empty());
        assert!(
            app.tasks.pending_notices(0, 10).await.unwrap().is_empty(),
            "resolved"
        );
    }

    /// A second question after the first was answered is told too: what was
    /// told is the child's move, not just its state.
    #[tokio::test]
    async fn a_second_question_is_told_again() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let id = app
            .tasks
            .insert_for_test(&child(TaskState::Waiting, Some("which branch?")))
            .await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        app.tasks.notify(&id, &parent).await;
        deliver(&app).await;
        for (to, summary) in [
            (TaskState::Working, None),
            (TaskState::Waiting, Some("which remote?")),
        ] {
            let change = crate::tasks::domain::TaskChange {
                to,
                source: "test".into(),
                summary: summary.map(Into::into),
                ..Default::default()
            };
            app.tasks.move_to(&id, change).await.unwrap();
        }
        deliver(&app).await;
        let sent = prompts.lock().unwrap();
        let results: Vec<_> = sent
            .iter()
            .map(|text| {
                task_notice_body(text)
                    .unwrap()
                    .split_once("\n\n")
                    .unwrap()
                    .1
            })
            .collect();
        assert_eq!(results, ["which branch?", "which remote?"]);
    }

    /// While a child works, its waiting parent's progress says so; once
    /// the child's end is told, the line goes.
    #[tokio::test]
    async fn a_waiting_parent_shows_whom_it_waits_for_until_it_is_told() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = app
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::AgentSession {
                    agent_id: "opencode".into(),
                    asid: "ses_parent".into(),
                },
                ..child(TaskState::IdleUnconfirmed, None)
            })
            .await;
        let id = app
            .tasks
            .insert_for_test(&Task {
                parent: Some(parent.clone()),
                ..child(TaskState::Working, None)
            })
            .await;
        let progress = |app: AppState, id: TaskId| async move {
            let task = app.tasks.task(&id).await.unwrap().unwrap();
            app.tasks.present(&task).await.progress
        };
        let working = app.tasks.task(&id).await.unwrap().unwrap();
        app.tasks.waits_on(&parent, &working).await;
        assert_eq!(
            progress(app.clone(), parent.clone()).await.as_deref(),
            Some("Waiting for mini · under a minute")
        );
        let done = crate::tasks::domain::TaskChange {
            to: TaskState::Done,
            source: "test".into(),
            ..Default::default()
        };
        app.tasks.move_to(&id, done).await.unwrap();
        app.tasks.told(&id, TaskState::Done).await;
        assert_eq!(progress(app.clone(), parent).await, None);
    }

    /// Text the child wrote preserves its lines but not terminal controls;
    /// a pane whose agent is gone is never
    /// typed into, and that delivery is given up, not retried.
    #[tokio::test]
    async fn a_result_preserves_markdown_without_terminal_controls_or_shell_delivery() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let hostile = Task {
            binding: TaskBinding::Peer {
                peer_id: "peer-x".into(),
                peer_server_id: "srv-x".into(),
                remote_task_id: "t_r".into(),
                peer_name: "/evil".into(),
                agent_id: None,
                model: None,
            },
            ..child(
                TaskState::Done,
                Some("ok\r\n/exit\u{1b}[2J\u{1b}]0;title\u{7}\ttouch pwned\u{9b}"),
            )
        };
        let id = app.tasks.insert_for_test(&hostile).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        app.tasks.notify(&id, &parent).await;
        deliver(&app).await;
        assert_eq!(
            prompts.lock().unwrap().clone(),
            [format!(
                "{TASK_NOTICE_PREFIX}evil finished:\n\nok\n/exit\ttouch pwned"
            )]
        );

        // A pane delegation with no launched job recorded (an older binding,
        // or a launch whose job was not found).
        let pane = app
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::Pane {
                    session_id: "default".into(),
                    pane_id: "%9".into(),
                    tab_id: None,
                    shell_pid: None,
                    agent_id: Some("claude".into()),
                    agent_job: None,
                    model: None,
                    variant: None,
                    agent_session_id: None,
                },
                ..child(TaskState::IdleUnconfirmed, None)
            })
            .await;
        let target = NoticeTarget::Pane {
            session_id: "default".into(),
            pane_id: "%9".into(),
        };
        // Nothing typed, ever: never a guess at what holds the pane, so it is
        // given up at once, recent or not.
        for (age_ms, pending) in [(0, 0), (2 * 60 * 60 * 1000, 0)] {
            let id = app
                .tasks
                .insert_for_test(&Task {
                    parent: Some(pane.clone()),
                    updated_ms: now_ms() - age_ms,
                    ..child(TaskState::Done, Some("built"))
                })
                .await;
            app.tasks.notify(&id, &target).await;
            assert_eq!(deliver(&app).await, 0);
            let left = app.tasks.pending_notices(0, 10).await.unwrap();
            assert_eq!(
                left.iter().filter(|(task, _)| task.id == id).count(),
                pending,
                "{age_ms}"
            );
        }
    }

    #[tokio::test]
    async fn barrier_group_reports_finished_children_without_waiting_for_running_siblings() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };

        let first = app
            .tasks
            .insert_for_test(&child(TaskState::Done, Some("lint passed")))
            .await;
        let second = app
            .tasks
            .insert_for_test(&child(TaskState::Working, None))
            .await;
        app.tasks
            .notify_with_barrier(&first, &parent, Some("verify-batch"))
            .await;
        app.tasks
            .notify_with_barrier(&second, &parent, Some("verify-batch"))
            .await;

        // The Lead can review the first result while its sibling keeps working.
        assert_eq!(deliver(&app).await, 1);
        assert_eq!(deliver(&app).await, 0);
        assert_eq!(prompts.lock().unwrap().len(), 1);
        assert!(prompts.lock().unwrap()[0].contains("lint passed"));

        // The later result wakes the Lead without repeating the first result.
        app.tasks
            .complete(
                &second,
                "tests passed",
                crate::tasks::service::Outcome::Done,
            )
            .await
            .unwrap();
        assert_eq!(deliver(&app).await, 1);
        {
            let sent = prompts.lock().unwrap();
            assert_eq!(
                sent.len(),
                2,
                "expected each newly available result: {sent:?}"
            );
            let line = &sent[1];
            assert!(!line.contains("lint passed"), "{line}");
            assert!(line.contains("tests passed"), "{line}");
        }

        // Subsequent passes do not re-notify.
        assert_eq!(deliver(&app).await, 0);
        assert!(app.tasks.pending_notices(0, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn barrier_group_combines_available_results_and_does_not_repeat_them() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        for (status, result) in [
            (
                TaskState::Done,
                Some("## Verification\n\n- **lint passed**\n- checks passed"),
            ),
            (TaskState::Done, Some("tests passed")),
            (TaskState::Working, Some("still editing")),
        ] {
            let id = app.tasks.insert_for_test(&child(status, result)).await;
            app.tasks
                .notify_with_barrier(&id, &parent, Some("verify-batch"))
                .await;
        }
        assert_eq!(deliver(&app).await, 2);
        assert_eq!(deliver(&app).await, 0);
        let sent = prompts.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let body = task_notice_body(&sent[0]).expect("one marked batch notice");
        assert!(body.contains("## Verification\n\n- **lint passed**\n- checks passed"));
        assert!(!body.contains(TASK_NOTICE_PREFIX));
        assert!(sent[0].contains("tests passed"));
        assert!(!sent[0].contains("still editing"));
    }

    #[tokio::test]
    async fn barrier_group_surfaces_waiting_child_immediately() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };

        let blocked = app
            .tasks
            .insert_for_test(&child(TaskState::Waiting, Some("need API key")))
            .await;
        let running = app
            .tasks
            .insert_for_test(&child(TaskState::Working, None))
            .await;
        app.tasks
            .notify_with_barrier(&blocked, &parent, Some("deploy-batch"))
            .await;
        app.tasks
            .notify_with_barrier(&running, &parent, Some("deploy-batch"))
            .await;

        // Waiting child surfaces right away so the batch never deadlocks on user input.
        assert_eq!(deliver(&app).await, 1);
        let sent = prompts.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("need API key"), "{sent:?}");
    }

    #[tokio::test]
    async fn four_parallel_bot_reports_and_multiline_complete_summaries_are_not_truncated() {
        use crate::orchestration::kernel::types::{VerifyClaim, WorkResult};

        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };

        let mut expected_tails = Vec::new();
        for idx in 1..=4 {
            let id = app
                .tasks
                .insert_for_test(&child(TaskState::Working, None))
                .await;
            app.tasks
                .notify_with_barrier(&id, &parent, Some("four-bot-audit"))
                .await;
            let tail_marker = format!("END_OF_BOT_{idx}_REPORT_INTACT");
            let full_report = format!(
                "## Bot {idx} Audit Report\n\n{}\n\n- Final conclusion: {tail_marker}",
                "Detailed verification item covering batch shipping, address display, and after-sales filters. "
                    .repeat(40)
            );
            assert!(
                full_report.chars().count() > 3500,
                "each Bot report exceeds old 985-char batch budget and 240-char summary_line"
            );
            app.tasks
                .complete_with(
                    &id,
                    &full_report,
                    crate::tasks::service::Outcome::Done,
                    Some(&WorkResult {
                        files: vec![format!("src/orders/bot_{idx}.ts")],
                        verification: vec![VerifyClaim {
                            command: format!("bun test bot_{idx}"),
                            passed: Some(true),
                        }],
                        ..Default::default()
                    }),
                )
                .await
                .unwrap();
            let summary_read = app
                .tasks
                .read(
                    &app,
                    &TaskPrincipal {
                        kind: PrincipalKind::Device,
                        id: "d1".into(),
                    },
                    &id,
                    crate::tasks::service::ReadWhat::Summary,
                    None,
                )
                .await
                .unwrap();
            assert!(
                summary_read["answer"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(&tail_marker),
                "tasks.read(summary) exposes full un-squashed answer: {summary_read}"
            );
            expected_tails.push(tail_marker);
        }

        assert_eq!(deliver(&app).await, 4);
        let sent = prompts.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let delivered = &sent[0];
        for (idx, tail) in expected_tails.iter().enumerate() {
            let bot_num = idx + 1;
            assert!(
                delivered.contains(tail),
                "Bot {bot_num} report tail missing from batch notice (len={}): {delivered}",
                delivered.len()
            );
            assert!(
                delivered.contains(&format!("src/orders/bot_{bot_num}.ts")),
                "Bot {bot_num} WorkResult files missing from batch notice"
            );
        }
    }

    #[tokio::test]
    async fn pre_completion_progress_sentence_never_overrides_tasks_complete_summary() {
        use crate::agents::domain::{
            AgentPart, TimelineItem, TimelineRole, ToolCall, ToolCallStatus,
        };
        use crate::orchestration::kernel::types::WorkResult;
        use crate::tasks::service::Outcome;

        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("claude")
            .with_sessions(&[("bot-claude", 1), ("ses_parent", 1)])
            .with_timeline(vec![
                TimelineItem {
                    id: "progress".into(),
                    message_id: "m1".into(),
                    role: TimelineRole::Assistant,
                    part: AgentPart::Text {
                        text: "Everything passes except a stale generated shipping README; regenerating it now, then reporting.".into(),
                    },
                    seq: 1,
                    updated_ms: 100,
                    ordinal: 1,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                },
                TimelineItem {
                    id: "complete-call".into(),
                    message_id: "m2".into(),
                    role: TimelineRole::Assistant,
                    part: AgentPart::Tool(ToolCall {
                        id: "toolu_1".into(),
                        name: "mcp__muqun__tasks_complete".into(),
                        state: ToolCallStatus::Completed,
                        status: ToolCallStatus::Completed,
                        title: None,
                        input: serde_json::json!({}),
                        input_partial: None,
                        output: None,
                        content: None,
                        metadata: None,
                        error: None,
                        child_session_id: None,
                        background: false,
                        truncated: false,
                        time: crate::agents::domain::ToolTime::default(),
                    }),
                    seq: 2,
                    updated_ms: 200,
                    ordinal: 2,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                },
            ]);
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let id = app
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: "bot-claude".into(),
                },
                created_ms: 50,
                ..child(TaskState::Working, None)
            })
            .await;
        let result = WorkResult {
            files: vec!["plugins/platform/shipping/README.md".into()],
            ..Default::default()
        };
        app.tasks
            .complete_with(
                &id,
                "Merged shipping finished; cross-plugin flow uses compensating saga rollback",
                Outcome::Done,
                Some(&result),
            )
            .await
            .unwrap();

        let completed = app.tasks.get_for_test(&id).await;
        let notice = message(&app, &completed).await;
        assert!(
            notice.contains("compensating saga rollback"),
            "expected tasks.complete summary in notice, got: {notice}"
        );
        assert!(
            !notice.contains("regenerating it now"),
            "pre-tasks.complete intermediate progress leaked into notice: {notice}"
        );
        assert!(
            notice.contains("plugins/platform/shipping/README.md"),
            "expected WorkResult files in notice: {notice}"
        );
    }

    #[tokio::test]
    async fn answering_blocked_task_clears_stale_question_and_superseded_task_stays_silent() {
        use crate::orchestration::kernel::types::WorkResult;
        use crate::tasks::service::Outcome;

        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("bot-wait", 1), ("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;

        let owner = TaskPrincipal {
            kind: PrincipalKind::Assistant,
            id: "a".into(),
        };
        let id = app
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::AgentSession {
                    agent_id: "opencode".into(),
                    asid: "bot-wait".into(),
                },
                ..child(TaskState::Working, None)
            })
            .await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        app.tasks.notify(&id, &parent).await;

        let blocked_res = WorkResult {
            question: Some("Which courier sort order should win?".into()),
            ..Default::default()
        };
        app.tasks
            .complete_with(
                &id,
                "Blocked on courier sort order",
                Outcome::Blocked,
                Some(&blocked_res),
            )
            .await
            .unwrap();
        assert_eq!(deliver(&app).await, 1);

        // Answer via send_to_task_with_delivery -> clears summary & result.question, returns started_new_turn.
        let (resumed_view, delivery_state) = app
            .tasks
            .send_to_task_with_delivery(&app, &owner, true, &id, "Use displayOrder ASC", None)
            .await
            .unwrap();
        assert_eq!(delivery_state, "started_new_turn");
        assert_eq!(resumed_view.state, TaskState::Working);
        assert!(
            resumed_view.summary.is_none(),
            "stale blocked summary must be cleared: {resumed_view:?}"
        );
        assert!(
            app.tasks.result_of(&id).await.unwrap().is_none(),
            "stale blocked result.question must be cleared"
        );

        // Supersede the open task (as reuse_task_id does) -> must NOT emit a bogus finished notice!
        prompts.lock().unwrap().clear();
        let now_task = app.tasks.get_for_test(&id).await;
        assert!(app.tasks.supersede_task(&now_task).await);
        assert_eq!(
            deliver(&app).await,
            0,
            "superseded old task must never emit a finished notice"
        );
        assert!(prompts.lock().unwrap().is_empty());
    }

    #[test]
    fn author_self_report_review_field_is_labelled_distinct_from_independent_review() {
        use crate::orchestration::kernel::types::{ReviewOutcome, ReviewVerdict, WorkResult};
        let res = WorkResult {
            review: Some(ReviewVerdict {
                outcome: ReviewOutcome::Pass,
                summary: "Addressed all 28 shipping rework items.".into(),
                issues: Vec::new(),
            }),
            ..Default::default()
        };
        let coding_body = append_work_result("Finished rework.".into(), &res, false);
        assert!(
            coding_body.contains("**Author self-check (pass, not independent review):**"),
            "{coding_body}"
        );
        let review_body = append_work_result("Reviewed diff.".into(), &res, true);
        assert!(review_body.contains("**Review (pass):**"), "{review_body}");
    }

    #[cfg_attr(windows, ignore = "git test helper assumes POSIX env")]
    #[tokio::test]
    async fn partition_observed_files_separates_reverted_mid_turn_touches_from_real_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |args: &[&str], date: Option<&str>| {
            let mut cmd = std::process::Command::new("git");
            cmd.args(args)
                .current_dir(root)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com");
            if let Some(d) = date {
                cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
            }
            assert!(cmd.output().unwrap().status.success());
        };
        git(&["init"], None);
        std::fs::write(root.join("reverted.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(root.join("committed.ts"), "export const b = 1;\n").unwrap();
        std::fs::write(root.join("dirty.ts"), "export const c = 1;\n").unwrap();
        git(&["add", "."], None);
        git(&["commit", "-m", "baseline"], Some("2026-01-01T00:00:00Z"));

        let task_created_ms = crate::tasks::domain::now_ms();

        // Simulate Bot committing `committed.ts`, modifying `dirty.ts`, and touching then reverting `reverted.ts`.
        std::fs::write(root.join("committed.ts"), "export const b = 2;\n").unwrap();
        git(&["add", "committed.ts"], None);
        git(&["commit", "-m", "bot change"], None);

        std::fs::write(root.join("dirty.ts"), "export const c = 2;\n").unwrap();
        std::fs::write(root.join("reverted.ts"), "export const a = 999;\n").unwrap();
        std::fs::write(root.join("reverted.ts"), "export const a = 1;\n").unwrap();

        let observed = ["committed.ts", "dirty.ts", "reverted.ts"];
        let (modified, reverted) =
            partition_observed_files(Some(&root.to_string_lossy()), task_created_ms, &observed)
                .await;
        assert_eq!(modified, vec!["committed.ts", "dirty.ts"]);
        assert_eq!(reverted, vec!["reverted.ts"]);
    }
}
