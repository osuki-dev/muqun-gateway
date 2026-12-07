use serde_json::{json, Value};

use crate::agents::domain::{AgentPart, AgentSessionId, TimelineRole};
use crate::orchestration::{concise_excerpt, ChangedFile, Run};
use crate::tasks::{
    domain::{TaskBinding, TaskId, TaskKind, TaskState},
    service::TaskView,
};
use crate::AppState;

fn extract_task_ids_from_text(raw: &str, out: &mut Vec<String>) {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 10 < bytes.len() {
        if bytes[i] == b't'
            && bytes[i + 1] == b'_'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut end = i + 2;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            let len = end - i;
            if (16..=40).contains(&len) {
                let candidate = &raw[i..end];
                if !out.iter().any(|existing| existing == candidate) {
                    out.push(candidate.to_string());
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// The Lead session's timeline (`coder_asid`), if it can be read.
async fn lead_timeline(
    state: &AppState,
    run: &Run,
) -> Option<Vec<crate::agents::domain::TimelineItem>> {
    let asid = run.state.coder_asid.as_ref()?;
    let manager = state
        .agent_runtime
        .manager_for_agent(&run.effective_coder().agent)
        .await?;
    let snapshot = manager
        .sessions()
        .get_snapshot(&AgentSessionId(asid.clone()))
        .await
        .ok()?;
    Some(snapshot.timeline)
}

/// Load the orchestration task tree plus any top-level subtasks spawned from
/// `coder_asid` via shared-runtime Muqun MCP tools (`TokenBinding::Runtime`
/// intentionally files `tasks.delegate` and `exec.run` with `parent = None`):
/// any task id the Lead's task tool calls mention counts, with its sub-tasks
/// created no earlier than 5 s before the run. No cap: this list also decides
/// whether the run still has active sub-tasks (`reconcile_pipeline`).
pub(super) async fn load_orchestration_tasks(
    state: &AppState,
    run: &Run,
    root_id: &str,
) -> anyhow::Result<Vec<TaskView>> {
    let mut tasks = state
        .tasks
        .tree(&TaskId(root_id.to_string()), None, 1000)
        .await?;
    let Some(timeline) = lead_timeline(state, run).await else {
        return Ok(tasks);
    };
    let mut candidate_tids: Vec<String> = Vec::new();
    for item in &timeline {
        if let AgentPart::Tool(tc) = &item.part {
            let lname = tc.name.to_ascii_lowercase();
            if lname.contains("tasks_delegate")
                || lname.contains("tasks.delegate")
                || lname.contains("tasks_send")
                || lname.contains("tasks.send")
                || lname.contains("exec_run")
                || lname.contains("exec.run")
                || lname.contains("tasks_wait")
                || lname.contains("tasks.wait")
            {
                if let Some(ref out) = tc.output {
                    extract_task_ids_from_text(&out.to_string(), &mut candidate_tids);
                }
                if let Some(ref content) = tc.content {
                    extract_task_ids_from_text(&content.to_string(), &mut candidate_tids);
                }
                extract_task_ids_from_text(&tc.input.to_string(), &mut candidate_tids);
            }
        }
    }
    candidate_tids.retain(|tid| tid != root_id);
    add_sub_trees(state, run, &mut tasks, candidate_tids).await;
    Ok(tasks)
}

/// Add the trees of `ids` not already in `tasks`, keeping only tasks created
/// no earlier than 5 s before the run.
async fn add_sub_trees(state: &AppState, run: &Run, tasks: &mut Vec<TaskView>, ids: Vec<String>) {
    let min_created = run.created_ms.saturating_sub(5_000);
    for tid in ids {
        if tasks.iter().any(|t| t.task_id == tid) {
            continue;
        }
        if let Ok(sub_tree) = state.tasks.tree(&TaskId(tid), None, 32).await {
            for view in sub_tree {
                if view.created_ms >= min_created
                    && !tasks
                        .iter()
                        .any(|existing| existing.task_id == view.task_id)
                {
                    tasks.push(view);
                }
            }
        }
    }
}

/// The `task_id` a tool call returned, as the task view the tool answers.
/// The view may arrive as:
/// - a JSON object with `task_id` at its top level, or that object as a
///   JSON string;
/// - a list of parts, one of which holds that string: a text part
///   `{"type":"text","text":…}` or a content part
///   `{"type":"content","content":{"type":"text","text":…}}`;
/// - the MCP result object holding the view: its `structuredContent`, else
///   its `content` parts.
///
/// No text is scanned for ids.
fn returned_task_id(result: &Value) -> Option<String> {
    fn of_object(value: &Value) -> Option<String> {
        value
            .as_object()?
            .get("task_id")?
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }
    fn of_text(text: &str) -> Option<String> {
        of_object(&serde_json::from_str::<Value>(text.trim()).ok()?)
    }
    fn of_parts(parts: &[Value]) -> Option<String> {
        parts.iter().find_map(|part| {
            let text = match part.get("type")?.as_str()? {
                "text" => part.get("text")?,
                "content" if part.pointer("/content/type")?.as_str()? == "text" => {
                    part.pointer("/content/text")?
                }
                _ => return None,
            };
            of_text(text.as_str()?)
        })
    }
    match result {
        Value::Object(object) => of_object(result)
            .or_else(|| object.get("structuredContent").and_then(of_object))
            .or_else(|| {
                object
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|parts| of_parts(parts))
            }),
        Value::String(text) => of_text(text),
        Value::Array(parts) => of_parts(parts),
        _ => None,
    }
}

/// Every unsettled task that belongs to the run, for Stop: the root's tree,
/// and the tasks the Lead's own `tasks.delegate` and `exec.run` calls
/// returned (with their sub-tasks), created no earlier than 5 s before the
/// run. Ids the Lead only mentions (a goal, a command's output, a wait or a
/// send) are not the run's to stop.
pub(super) async fn run_tasks_to_stop(
    state: &AppState,
    run: &Run,
    root_id: &str,
) -> anyhow::Result<Vec<String>> {
    let mut tasks = state
        .tasks
        .tree(&TaskId(root_id.to_string()), None, 1000)
        .await?;
    let mut started: Vec<String> = Vec::new();
    for item in lead_timeline(state, run).await.unwrap_or_default() {
        let AgentPart::Tool(tc) = &item.part else {
            continue;
        };
        let lname = tc.name.to_ascii_lowercase();
        if !(lname.contains("tasks_delegate")
            || lname.contains("tasks.delegate")
            || lname.contains("exec_run")
            || lname.contains("exec.run"))
        {
            continue;
        }
        let id = tc
            .output
            .as_ref()
            .and_then(returned_task_id)
            .or_else(|| tc.content.as_ref().and_then(returned_task_id));
        if let Some(id) = id {
            if !started.contains(&id) {
                started.push(id);
            }
        }
    }
    add_sub_trees(state, run, &mut tasks, started).await;
    Ok(tasks
        .into_iter()
        .filter(|task| !task.state.is_terminal())
        .map(|task| task.task_id)
        .collect())
}

pub(super) async fn collect_session_user_goals(
    state: &AppState,
    coder_agent: &str,
    coder_asid: Option<&str>,
    fallback_goal: &str,
) -> String {
    let Some(asid) = coder_asid else {
        return fallback_goal.to_string();
    };
    let Some(manager) = state.agent_runtime.manager_for_agent(coder_agent).await else {
        return fallback_goal.to_string();
    };
    let Ok(snapshot) = manager
        .sessions()
        .get_snapshot(&AgentSessionId(asid.to_string()))
        .await
    else {
        return fallback_goal.to_string();
    };
    let mut prompts: Vec<String> = Vec::new();
    for item in &snapshot.timeline {
        if item.role == TimelineRole::User {
            if let AgentPart::Text { text } = &item.part {
                let clean = text.trim();
                if !clean.is_empty() && !clean.starts_with("You coordinate this software task") {
                    prompts.push(concise_excerpt(clean, 360));
                }
            }
        }
    }
    if prompts.is_empty() {
        return fallback_goal.to_string();
    }
    let start = prompts.len().saturating_sub(6);
    prompts[start..]
        .iter()
        .enumerate()
        .map(|(i, p)| format!("{}. {p}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(in crate::orchestration) async fn latest_assistant_text(
    state: &AppState,
    agent_id: &str,
    asid: &str,
) -> Option<String> {
    let manager = state.agent_runtime.manager_for_agent(agent_id).await?;
    let snapshot = manager
        .sessions()
        .get_snapshot(&AgentSessionId(asid.to_string()))
        .await
        .ok()?;
    let last_msg_id = snapshot
        .timeline
        .iter()
        .rev()
        .find(|item| {
            item.role == TimelineRole::Assistant && matches!(item.part, AgentPart::Text { .. })
        })?
        .message_id
        .clone();
    let mut text = String::new();
    for item in &snapshot.timeline {
        if item.role == TimelineRole::Assistant && item.message_id == last_msg_id {
            if let AgentPart::Text { text: chunk } = &item.part {
                if !text.is_empty() && !chunk.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
    }
    (!text.trim().is_empty()).then_some(text)
}

/// A sub-task the run waits for: not its root, not one of its own step tasks,
/// and still running. The pipeline holds the coder's settlement on these and
/// `attention` counts them, so both read the same rule.
pub(in crate::orchestration) fn is_active_subtask(
    task: &TaskView,
    root: &str,
    run_task_ref: &str,
) -> bool {
    task.task_id != root
        && !is_internal_step_task(task, run_task_ref)
        && matches!(
            task.state,
            TaskState::Queued | TaskState::Dispatching | TaskState::Working
        )
}

pub(in crate::orchestration) fn is_internal_step_task(task: &TaskView, run_task_ref: &str) -> bool {
    let review_prefix = format!("{run_task_ref}:review:");
    let rework_prefix = format!("{run_task_ref}:rework:");
    let failover_prefix = format!("{run_task_ref}:failover:");
    let advisor_prefix = format!("{run_task_ref}:advisor:");
    task.client_ref.as_deref().is_some_and(|cref| {
        cref.starts_with(&review_prefix)
            || cref.starts_with(&rework_prefix)
            || cref.starts_with(&failover_prefix)
            || cref.starts_with(&advisor_prefix)
    })
}

pub(super) fn extract_subtasks_view(
    tasks: &[TaskView],
    root_id: &str,
    run_task_ref: &str,
) -> Vec<Value> {
    tasks
        .iter()
        .filter(|task| task.task_id != root_id && !is_internal_step_task(task, run_task_ref))
        .take(32)
        .map(|task| {
            let (agent_id, asid, machine) = match &task.binding {
                TaskBinding::AgentSession { agent_id, asid } => {
                    (Some(agent_id.clone()), Some(asid.clone()), None)
                }
                TaskBinding::Peer { peer_name, .. } => (None, None, Some(peer_name.clone())),
                TaskBinding::Pane { agent_id, .. } => (agent_id.clone(), None, None),
                TaskBinding::None => (None, None, None),
            };
            json!({
                "task_id": task.task_id,
                "title": task.title,
                "goal": concise_excerpt(&task.goal, 180),
                "kind": match task.kind {
                    TaskKind::Delegation => "delegation",
                    TaskKind::Command => "command",
                },
                "state": task.state,
                "agent_id": agent_id,
                "asid": asid,
                "machine": machine,
                "summary": task.summary.as_deref().map(|s| concise_excerpt(s, 220)),
                "progress": task.progress,
                "updated_ms": task.updated_ms,
            })
        })
        .collect()
}

fn collect_task_tree_evidence(tasks: &[TaskView], root_id: &str, run_task_ref: &str) -> String {
    let mut lines = Vec::new();
    for task in tasks {
        if is_internal_step_task(task, run_task_ref) {
            continue;
        }
        if task.task_id == root_id && !matches!(task.binding, TaskBinding::Peer { .. }) {
            continue;
        }
        let target_label = match &task.binding {
            TaskBinding::Peer {
                peer_name,
                remote_task_id,
                ..
            } => {
                if remote_task_id.is_empty() {
                    format!("peer:{peer_name}")
                } else {
                    format!("peer:{peer_name}#{remote_task_id}")
                }
            }
            TaskBinding::AgentSession { agent_id, asid } => format!("session:{agent_id}#{asid}"),
            TaskBinding::Pane {
                session_id,
                pane_id,
                agent_id,
                ..
            } => match agent_id.as_deref() {
                Some(agent) => format!("pane:{agent}@{session_id}/{pane_id}"),
                None => format!("pane:{session_id}/{pane_id}"),
            },
            TaskBinding::None => "local".to_string(),
        };
        let kind_label = match task.kind {
            TaskKind::Delegation => "delegation",
            TaskKind::Command => "command",
        };
        let exit_note = task
            .exit_code
            .map(|c| format!(" exit={c}"))
            .unwrap_or_default();
        let goal_excerpt = concise_excerpt(&task.goal, 140);
        let summary_excerpt = task
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!(" | summary: {}", concise_excerpt(s, 200)))
            .unwrap_or_default();
        lines.push(format!(
            "- {} [{}, {}, {:?}{}] target={} | {}{}",
            task.task_id,
            kind_label,
            target_label,
            task.state,
            exit_note,
            target_label,
            goal_excerpt,
            summary_excerpt
        ));
        if lines.len() >= 24 {
            break;
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!(
            "=== Muqun MCP & Remote Computer Tasks ===\n{}\n",
            lines.join("\n")
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn collect_deliverables(
    state: &AppState,
    agent_id: &str,
    asid: Option<&str>,
    cwd: &str,
    goal: &str,
    coder_summary: &str,
    base_commit: Option<&str>,
    base_commits: &std::collections::BTreeMap<String, String>,
    base_worktree_fingerprints: &std::collections::BTreeMap<String, String>,
    tasks: &[TaskView],
    root_task_id: &str,
    run_task_ref: &str,
) -> (Vec<ChangedFile>, String) {
    let mut files = Vec::new();
    let mut summary = String::new();
    let combined_goal = if coder_summary.trim().is_empty() {
        goal.to_string()
    } else {
        format!("{goal}\n{coder_summary}")
    };
    let discovered = super::discover_git_repos(cwd, &combined_goal);
    let has_local_git = !discovered.is_empty() || !base_commits.is_empty();
    let had_local_baseline = !base_worktree_fingerprints.is_empty();

    if has_local_git {
        let dir = cwd.trim().to_string();
        let goal_owned = combined_goal;
        let base_map = base_commits.clone();
        let fp_map = base_worktree_fingerprints.clone();
        let base = base_commit.map(str::to_string);
        if let Ok((local_files, local_summary)) = tokio::task::spawn_blocking(move || {
            super::collect_local_repos_diff_since(
                &dir,
                &goal_owned,
                &base_map,
                &fp_map,
                base.as_deref(),
            )
        })
        .await
        {
            super::merge_changed_files(cwd, &mut files, local_files);
            if !local_summary.trim().is_empty() {
                summary.push_str(local_summary.trim());
                summary.push('\n');
            }
        }
    }
    let local_repos_changed = !files.is_empty() || !summary.trim().is_empty();

    let mut timeline_evidence = String::new();
    let mut turn_had_file_edits = false;
    if let Some(asid) = asid {
        if let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await {
            if let Ok(snapshot) = manager
                .sessions()
                .get_snapshot(&AgentSessionId(asid.to_string()))
                .await
            {
                let turn_start = snapshot
                    .timeline
                    .iter()
                    .rposition(|item| item.role == TimelineRole::User)
                    .map_or(0, |idx| idx + 1);
                let (tl_files, tl_summary) = super::extract_timeline_evidence(
                    snapshot.timeline[turn_start..].iter().map(|i| &i.part),
                );
                turn_had_file_edits = !tl_files.is_empty();
                super::merge_changed_files(cwd, &mut files, tl_files);
                timeline_evidence = tl_summary;
            }

            if local_repos_changed || turn_had_file_edits || !had_local_baseline {
                if let Ok(diffs) = manager
                    .sessions()
                    .get_vcs_diff(&AgentSessionId(asid.to_string()), "working")
                    .await
                {
                    let non_empty: Vec<_> = diffs
                        .iter()
                        .filter(|item| !item.path.trim().is_empty())
                        .collect();
                    if !non_empty.is_empty() {
                        let prev_count = files.len();
                        let vcs_files: Vec<ChangedFile> = non_empty
                            .iter()
                            .take(32)
                            .map(|item| ChangedFile {
                                path: item.path.clone(),
                                additions: item.additions,
                                deletions: item.deletions,
                            })
                            .collect();
                        super::merge_changed_files(cwd, &mut files, vcs_files);
                        if summary.is_empty() || files.len() > prev_count {
                            if !summary.is_empty() {
                                summary.push('\n');
                            }
                            summary.push_str("=== Changed files (session diff) ===\n");
                            for item in non_empty.iter().take(32) {
                                summary.push_str(&format!(
                                    "- {} (+{} -{})\n",
                                    super::normalize_changed_path(cwd, &item.path),
                                    item.additions,
                                    item.deletions
                                ));
                            }
                            let mut patches = String::new();
                            for item in non_empty {
                                if item.patch.trim().is_empty() {
                                    continue;
                                }
                                let chunk = format!("\n--- {}\n{}", item.path, item.patch);
                                if patches.len() + chunk.len() > 24000 {
                                    break;
                                }
                                patches.push_str(&chunk);
                            }
                            if !patches.is_empty() {
                                summary.push_str("\nDiff excerpt:\n");
                                summary.push_str(&patches);
                                summary.push('\n');
                            }
                        }
                    }
                }
            }
        }
    }

    if !timeline_evidence.is_empty()
        && (summary.trim().is_empty()
            || timeline_evidence.contains("tasks.")
            || timeline_evidence.contains("exec.")
            || timeline_evidence.contains("muqun"))
    {
        if !summary.is_empty() {
            summary.push('\n');
        }
        summary.push_str(timeline_evidence.trim());
        summary.push('\n');
    }

    let task_evidence = collect_task_tree_evidence(tasks, root_task_id, run_task_ref);
    if !task_evidence.is_empty() {
        if !summary.is_empty() {
            summary.push('\n');
        }
        summary.push_str(task_evidence.trim());
        summary.push('\n');
    }

    let (summary, _) = crate::mcp::reducer::redact_secrets(&summary);
    (files, summary)
}
