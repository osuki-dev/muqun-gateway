//! Session status, rework, findings toggles, approval and cancel.

use super::*;

pub(super) fn latest_assistant_entry(
    timelines: &HashMap<String, super::timeline::SessionTimeline>,
    asid: &str,
) -> Option<(String, String)> {
    let tl = timelines.get(asid)?;
    let last_item = tl.items.iter().rev().find(|item| {
        item.role == TimelineRole::Assistant && matches!(item.part, AgentPart::Text { .. })
    })?;
    let target_msg = last_item.message_id.clone();
    let mut text = String::new();
    for item in &tl.items {
        if item.role == TimelineRole::Assistant && item.message_id == target_msg {
            if let AgentPart::Text { text: chunk } = &item.part {
                if !text.is_empty() && !chunk.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
    }
    if text.trim().is_empty() {
        return None;
    }
    Some((target_msg, text))
}

pub fn on_session_status(s: &mut UiState, asid: &str, status: AgentSessionStatus) {
    if runs_arrive_live(s) {
        return;
    }
    let mut gateway_reads: Vec<String> = Vec::new();
    for run in &s.orchestration.runs {
        if !run.id.starts_with("o_") || !run.is_active() {
            continue;
        }
        let matches_role = run.coder_asid == asid || run.reviewer_asid.as_deref() == Some(asid);
        if matches_role
            && matches!(
                status,
                AgentSessionStatus::Idle
                    | AgentSessionStatus::Failed
                    | AgentSessionStatus::Interrupted
            )
            && !gateway_reads.contains(&run.id)
        {
            gateway_reads.push(run.id.clone());
        }
    }
    for run_id in &gateway_reads {
        request_gateway_read(s, run_id);
    }
}

pub fn continue_rework(s: &mut UiState, run_id: &str) {
    let extra_note = if s
        .orchestration
        .rework_note_run
        .as_deref()
        .is_none_or(|id| id == run_id)
    {
        let trimmed = s.orchestration.rework_note.text.trim().to_string();
        if !trimmed.is_empty() {
            s.orchestration.rework_note = TextEdit::new("");
            s.orchestration.rework_note_run = None;
            Some(trimmed)
        } else {
            None
        }
    } else {
        None
    };

    let computer = s.current_computer().to_string();
    if computer.is_empty() || computer == "all" {
        return;
    }
    let run_ref = s.orchestration.runs.iter().find(|r| r.id == run_id);
    let feedback = extra_note.map(|note| {
        let prior = run_ref
            .map(|r| r.review_summary.trim())
            .filter(|summary| !summary.is_empty());
        match prior {
            Some(prev) => format!("{prev}\n\nAdditional user guidance:\n{note}"),
            None => note,
        }
    });
    let selected_findings = run_ref.and_then(|r| {
        if r.findings.is_empty() {
            return None;
        }
        let excluded = s.orchestration.excluded_findings.get(run_id);
        let indices: Vec<usize> = (0..r.findings.len())
            .filter(|i| excluded.is_none_or(|ex| !ex.contains(i)))
            .collect();
        Some(indices)
    });
    let ticket = s.next_token;
    s.next_token += 1;
    s.send(Command::Orchestration {
        computer,
        ticket,
        request: crate::hub::OrchestrationRequest::Rework {
            run: run_id.to_string(),
            feedback,
            selected_findings,
        },
    });
    s.notify(
        ToastLevel::Info,
        tr(s.cfg.general.language, "Shepherd rework dispatched"),
        None,
    );
}

pub(super) fn toggle_finding_selected(s: &mut UiState, run_id: &str, index: usize) {
    let entry = s
        .orchestration
        .excluded_findings
        .entry(run_id.to_string())
        .or_default();
    if !entry.remove(&index) {
        entry.insert(index);
    }
}

pub(super) fn select_high_findings_only(s: &mut UiState, run_id: &str) {
    let Some(run) = s.orchestration.runs.iter().find(|r| r.id == run_id) else {
        return;
    };
    let excluded: HashSet<usize> = run
        .findings
        .iter()
        .enumerate()
        .filter(|(_, f)| f.severity != "high")
        .map(|(idx, _)| idx)
        .collect();
    s.orchestration
        .excluded_findings
        .insert(run_id.to_string(), excluded);
}

pub(super) fn select_all_findings(s: &mut UiState, run_id: &str) {
    s.orchestration.excluded_findings.remove(run_id);
}

pub(super) fn toggle_finding_expanded(s: &mut UiState, run_id: &str, index: usize) {
    let entry = s
        .orchestration
        .expanded_findings
        .entry(run_id.to_string())
        .or_default();
    if !entry.remove(&index) {
        entry.insert(index);
    }
}

pub(super) fn toggle_file_group(s: &mut UiState, run_id: &str, dir: &str) {
    let entry = s
        .orchestration
        .expanded_file_groups
        .entry(run_id.to_string())
        .or_default();
    if !entry.remove(dir) {
        entry.insert(dir.to_string());
    }
}

pub(super) fn details_expanded(s: &UiState, run: &MaoRun) -> bool {
    s.orchestration
        .expanded_details
        .get(&run.id)
        .copied()
        .unwrap_or(false)
}

pub(super) fn toggle_details_expanded(s: &mut UiState, run_id: &str, currently_open: bool) {
    s.orchestration
        .expanded_details
        .insert(run_id.to_string(), !currently_open);
}

pub(super) fn toggle_turns_expanded(s: &mut UiState, group_key: &str) {
    if !s.orchestration.expanded_turns.remove(group_key) {
        s.orchestration.expanded_turns.insert(group_key.to_string());
    }
}

/// Whether this orchestration run operates on workspace/code artifacts vs.
/// general writing, analysis, or research deliverables.
pub(super) fn is_code_task(run: &MaoRun) -> bool {
    !run.files.is_empty()
        || run.base_commit.is_some()
        || !run.base_commits.is_empty()
        || run
            .findings
            .iter()
            .any(|f| f.location.contains('/') || f.location.contains(':'))
}

pub(super) fn is_reviewer_failure(run: &MaoRun, error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("reviewer")
        || lower.contains("review ")
        || (!run.files.is_empty() && !run.findings.is_empty())
        || run
            .steps
            .last()
            .is_some_and(|st| st.kind == MaoStepKind::Review && st.status == "failed")
}

/// Translate raw internal dispatch errors (such as missing terminal session
/// UUIDs) into plain, calm guidance while preserving the raw error inside the
/// collapsible technical trace.
pub(super) fn humanize_failure_reason(run: &MaoRun, raw: &str, language: Language) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("no terminal session") || lower.contains("session not found") {
        if is_reviewer_failure(run, raw) {
            if !run.findings.is_empty() {
                return tr(
                    language,
                    "The review session disconnected before finishing. Earlier findings were preserved — you can fix selected issues or accept the current result.",
                );
            }
            return tr(
                language,
                "The review session disconnected before finishing. You can retry the review or accept the current result.",
            );
        }
        return tr(
            language,
            "The previous agent session is no longer available. Retry to continue seamlessly in a fresh session.",
        );
    }
    if lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("429")
        || lower.contains("exhausted")
    {
        return tr(
            language,
            "The selected agent reached its usage limit. Add backup agents to your pool or retry with another model.",
        );
    }
    if lower.contains("reviewer dispatch failed") {
        return tr(
            language,
            "Could not start the independent review pass. Check that your reviewer agent is connected, or accept the current result.",
        );
    }
    clean_one_line(raw)
}

pub fn mark_approved(s: &mut UiState, run_id: &str) {
    if run_id.starts_with("o_") {
        let computer = s.current_computer().to_string();
        if !computer.is_empty() && computer != "all" {
            let ticket = s.next_token;
            s.next_token += 1;
            s.send(Command::Orchestration {
                computer,
                ticket,
                request: crate::hub::OrchestrationRequest::Approve(run_id.to_string()),
            });
        }
    }
    let lang = s.cfg.general.language;
    let now = now_ms();
    if let Some(run) = s.orchestration.runs.iter_mut().find(|r| r.id == run_id) {
        let round = run.round;
        run.phase = MaoPhase::Approved {
            round,
            summary: tr(lang, "Accepted manually."),
        };
        run.updated_ms = now;
        run.steps.push(MaoStep {
            kind: MaoStepKind::Verdict,
            round,
            title: tr(lang, "Accepted"),
            detail: tr(lang, "Marked approved manually."),
            status: "completed",
            asid: None,
            time_ms: now,
        });
        s.sync_watch();
        persist_runs(s);
    }
}

pub fn cancel_run(s: &mut UiState, run_id: &str) {
    if run_id.starts_with("o_") {
        let computer = s.current_computer().to_string();
        if !computer.is_empty() && computer != "all" {
            let ticket = s.next_token;
            s.next_token += 1;
            s.send(Command::Orchestration {
                computer,
                ticket,
                request: crate::hub::OrchestrationRequest::Cancel(run_id.to_string()),
            });
        }
    }
    let lang = s.cfg.general.language;
    let now = now_ms();
    let Some((coder, reviewer)) = (|| {
        let run = s.orchestration.runs.iter_mut().find(|r| r.id == run_id)?;
        run.phase = MaoPhase::Cancelled;
        // The gateway's account still describes the run before the stop.
        run.attention = None;
        run.updated_ms = now;
        for step in &mut run.steps {
            if step.status == "running" {
                step.status = "cancelled";
            }
        }
        run.steps.push(MaoStep {
            kind: MaoStepKind::System,
            round: run.round,
            title: tr(lang, "Stopped"),
            detail: tr(lang, "Orchestration stopped by user."),
            status: "cancelled",
            asid: None,
            time_ms: now,
        });
        Some((run.coder_asid.clone(), run.reviewer_asid.clone()))
    })() else {
        return;
    };

    if !coder.is_empty() && !coder.starts_with("new-") {
        s.send(Command::Interrupt(AgentSessionId(coder)));
    }
    if let Some(rev) = reviewer {
        if !rev.is_empty() && !rev.starts_with("new-") {
            s.send(Command::Interrupt(AgentSessionId(rev)));
        }
    }
    s.sync_watch();
    persist_runs(s);
}
