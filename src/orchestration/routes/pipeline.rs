use axum::{http::StatusCode, Json};
use serde_json::Value;

use super::control::format_findings_for_rework;
use super::tasks_view::{
    collect_deliverables, is_active_subtask, is_internal_step_task, latest_assistant_text,
};
use super::{agent_asid, internal, link_child_session};
use crate::orchestration::candidates::{
    check_candidate_quota, dispatch_cwd_for_machine, mark_candidate_exhausted,
    select_fallback_candidate,
};
use crate::orchestration::{
    candidate_display, concise_excerpt, is_quota_or_capacity_error, parse_verdict, PipelineStep,
    Run,
};
use crate::tasks::{
    domain::{
        now_ms, ForwardingContext, PrincipalKind, Requested, TaskBinding, TaskId, TaskOrigin,
        TaskPrincipal, TaskState,
    },
    service::{DelegateRequest, Delivery, TaskView},
};
use crate::AppState;

fn pool_instruction_for(run: &Run) -> Option<String> {
    if !run.state.worker_statuses.is_empty() {
        let text = super::router::format_shepherd_lead_instruction(
            &run.state.worker_statuses,
            run.effective_reviewer().as_ref(),
            &[],
        );
        if !text.is_empty() {
            return Some(text);
        }
    }
    if let Some(ref rd) = run.state.route_decision {
        if !rd.candidates.is_empty() {
            let text = super::router::format_advisor_coordinator_instruction(
                &rd.candidates,
                run.effective_reviewer().as_ref(),
            );
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    if run.request.agent_pool.is_empty() {
        return None;
    }
    let text = super::format_agent_pool_instruction(&run.request.agent_pool);
    (!text.is_empty()).then_some(text)
}

pub(in crate::orchestration) fn task_failure_reason(task: &TaskView) -> String {
    let mut parts = Vec::new();
    if let Some(summary) = task
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(summary);
    }
    if let Some(progress) = task
        .progress
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !parts.contains(&progress) {
            parts.push(progress);
        }
    }
    if let Some(reason) = task.reason.map(str::trim).filter(|s| !s.is_empty()) {
        if !parts.contains(&reason) {
            parts.push(reason);
        }
    }
    parts.join(" · ")
}

/// Advance `run` from its task tree. It only mutates `run`; the caller's
/// `write_run` commits it, including on an error exit.
pub(super) async fn reconcile_pipeline(
    state: &AppState,
    run: &mut Run,
    tasks: &mut Vec<TaskView>,
    root: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    let now = now_ms();

    // Reconcile any active on-demand Advisor consultation (runs independently so the
    // Sticky Parent keeps its warm prompt cache undisturbed).
    if let Some(adv_tid) = run.state.advisor_task_id.clone() {
        let adv_task = tasks.iter().find(|t| t.task_id == adv_tid).cloned();
        if let Some(at) = adv_task {
            if let Some((_, ref asid)) = agent_asid(&at.binding) {
                if run.state.advisor_asid.as_deref() != Some(asid.as_str()) {
                    run.state.advisor_asid = Some(asid.clone());
                }
            }
            match at.state {
                TaskState::Done | TaskState::IdleUnconfirmed => {
                    let adv_agent = run
                        .state
                        .advisor_agent
                        .clone()
                        .or_else(|| agent_asid(&at.binding).map(|(a, _)| a))
                        .unwrap_or_default();
                    let reply = if let Some(ref asid) = run.state.advisor_asid {
                        latest_assistant_text(state, &adv_agent, asid)
                            .await
                            .or_else(|| at.summary.clone())
                            .unwrap_or_default()
                    } else {
                        at.summary.clone().unwrap_or_default()
                    };
                    let clean_summary = if reply.trim().is_empty() {
                        "Advisor completed without text summary.".to_string()
                    } else {
                        concise_excerpt(&reply, 1200)
                    };
                    run.state.advisor_summary = Some(clean_summary.clone());
                    if let Some(step) = run
                        .state
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|s| s.kind == "advisor" && s.status == "running")
                    {
                        step.status = "completed".into();
                        step.detail = concise_excerpt(&clean_summary, 220);
                        step.asid = run.state.advisor_asid.clone();
                    }
                    run.state.advisor_task_id = None;
                }
                TaskState::Failed | TaskState::Cancelled => {
                    let reason = task_failure_reason(&at);
                    if let Some(step) = run
                        .state
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|s| s.kind == "advisor" && s.status == "running")
                    {
                        step.status = if at.state == TaskState::Failed {
                            "failed"
                        } else {
                            "cancelled"
                        }
                        .into();
                        if !reason.is_empty() {
                            step.detail = concise_excerpt(&reason, 220);
                        }
                    }
                    run.state.advisor_task_id = None;
                }
                _ => {}
            }
        }
    }
    let root_task = tasks.iter().find(|t| t.task_id == root).cloned();
    let coder_root_task = root_task.as_ref().filter(|rt| {
        run.state.reviewer_task_id.as_deref() != Some(rt.task_id.as_str())
            && !is_internal_step_task(rt, &run.task_ref())
    });
    let active_coder_task = run
        .state
        .steps
        .iter()
        .rev()
        .find(|s| matches!(s.kind.as_str(), "coding" | "rework") && s.task_id.is_some())
        .and_then(|s| s.task_id.as_deref())
        .and_then(|tid| tasks.iter().find(|t| t.task_id == tid))
        .cloned()
        .or_else(|| coder_root_task.cloned());

    let mut active_coder = run.effective_coder();
    let lead_pool_len = run.lead_failover_pool().len();
    let max_failovers = if lead_pool_len == 0 {
        4
    } else {
        lead_pool_len.min(6) as u8
    };
    let auto_failover = run.auto_failover_enabled();
    let requires_mcp = run.request.reviewer.is_none() && run.request.auto_review.is_none();

    if let Some(ref ct) = active_coder_task {
        if let Some((_, ref asid)) = agent_asid(&ct.binding) {
            if run.state.coder_asid.as_deref() != Some(asid.as_str()) {
                run.state.coder_asid = Some(asid.clone());
                for step in &mut run.state.steps {
                    if step.asid.is_none()
                        && (step.kind == "coding" || step.kind == "rework")
                        && step.task_id.as_deref() == Some(ct.task_id.as_str())
                    {
                        step.asid = Some(asid.clone());
                    }
                }
            }
        }
    }
    if let Some(rt) = coder_root_task {
        if let Some((_, ref asid)) = agent_asid(&rt.binding) {
            if run.state.coder_asid.is_none() {
                run.state.coder_asid = Some(asid.clone());
            }
            for step in &mut run.state.steps {
                if step.asid.is_none()
                    && (step.kind == "coding" || step.kind == "rework")
                    && (step.task_id.is_none()
                        || step.task_id.as_deref() == Some(rt.task_id.as_str()))
                {
                    step.asid = Some(asid.clone());
                }
            }
        }
        if let Some(first_step) = run.state.steps.first_mut() {
            if first_step.task_id.is_none() && first_step.kind == "coding" {
                first_step.task_id = Some(rt.task_id.clone());
            }
        }
    }

    if let Some(ref ct) = active_coder_task {
        if ct.state == TaskState::Failed && run.state.mao_phase == "coding" {
            let mut reason = task_failure_reason(ct);
            let quota_err = check_candidate_quota(state, &active_coder, requires_mcp)
                .await
                .err();
            let agent_wide = quota_err.as_ref().is_none_or(|(_, wide)| *wide);
            if reason.is_empty() {
                if let Some((ref q, _)) = quota_err {
                    reason = q.clone();
                }
            }
            let should_failover = auto_failover
                && run.state.failover_count < max_failovers
                && (quota_err.is_some() || is_quota_or_capacity_error(&reason));
            if should_failover {
                mark_candidate_exhausted(
                    &mut run.state.exhausted_candidates,
                    &active_coder,
                    agent_wide,
                );
                if let Some(next_coder) = select_fallback_candidate(
                    state,
                    run.lead_failover_pool(),
                    &run.state.exhausted_candidates,
                    Some(&active_coder.agent),
                    requires_mcp,
                )
                .await
                {
                    let prev_label = candidate_display(&active_coder);
                    let next_label = candidate_display(&next_coder);
                    if let Some(step) = run.state.steps.iter_mut().rev().find(|s| {
                        (s.kind == "coding" || s.kind == "rework") && s.status == "running"
                    }) {
                        step.status = "warning".into();
                        step.detail = concise_excerpt(
                            &format!("Quota/capacity failure; switching to {next_label}"),
                            220,
                        );
                    }
                    run.state.failover_count = run.state.failover_count.saturating_add(1);
                    let fo_num = run.state.failover_count;
                    let prev_asid = run.state.coder_asid.take();
                    let prev_partial = if let Some(ref pasid) = prev_asid {
                        latest_assistant_text(state, &active_coder.agent, pasid)
                            .await
                            .map(|t| concise_excerpt(&t, 900))
                    } else {
                        None
                    };
                    run.state.active_coder = Some(next_coder.clone());
                    let round = run.state.round;
                    run.state.steps.push(PipelineStep {
                        kind: "failover".into(),
                        round,
                        title: format!("Auto-switched Coder: {prev_label} → {next_label}"),
                        detail: if reason.is_empty() {
                            "Primary agent quota/rate limit reached; switched to configured fallback."
                                .into()
                        } else {
                            concise_excerpt(&reason, 220)
                        },
                        status: "warning".into(),
                        asid: None,
                        task_id: None,
                        time_ms: now,
                    });
                    let by = Requested {
                        forwarding: ForwardingContext::Unknown,
                        by: TaskPrincipal {
                            kind: PrincipalKind::Device,
                            id: run.owner.clone(),
                        },
                        origin: TaskOrigin::Device,
                        parent: Some(TaskId(root.to_string())),
                        name: None,
                        server_id: None,
                    };
                    let is_rework_round = round > 1;
                    let partial_block = prev_partial
                        .as_deref()
                        .filter(|p| !p.trim().is_empty())
                        .map(|p| format!("\n\nPrevious agent partial progress:\n{p}"))
                        .unwrap_or_default();
                    let failover_goal = if run.request.reviewer.is_some()
                        || run.request.auto_review == Some(false)
                    {
                        if is_rework_round {
                            let feedback =
                                run.state.review_summary.as_deref().unwrap_or(
                                    "Address the review findings from the previous round.",
                                );
                            let issues_block = format_findings_for_rework(&run.state.findings);
                            format!(
                                "[Shepherd Automated Rework · Round {round}/{}]\n\n\
                                 Previous agent ({prev_label}) reached a quota/rate limit during rework. \
                                 Inspect `git status` / `git diff` in the workspace so completed edits are preserved, and finish addressing all review feedback for task:\n{}{partial_block}\n\n\
                                 Review feedback:\n{feedback}{issues_block}\n\n\
                                 Fix every raised issue, re-run verification checks, and summarize your changes.",
                                run.state.max_rounds,
                                run.request.goal.trim()
                            )
                        } else {
                            format!(
                                "Previous agent ({prev_label}) reached a quota/rate limit. Inspect `git status` / `git diff` in the workspace for any partial changes already made, avoid redoing completed work, and finish the user goal:\n\n{}{partial_block}",
                                run.request.goal.trim()
                            )
                        }
                    } else {
                        run.prompt()
                    };
                    let extra_inst = (run.request.reviewer.is_some()
                        || run.request.auto_review == Some(false))
                    .then(|| pool_instruction_for(run))
                    .flatten();
                    let target_machine = next_coder
                        .machine
                        .clone()
                        .or_else(|| run.request.machine.clone());
                    let target_cwd = dispatch_cwd_for_machine(
                        state,
                        &run.request.cwd,
                        target_machine.as_deref(),
                        false,
                    );
                    let delegated = state
                        .tasks
                        .delegate_in_session(
                            state,
                            by,
                            DelegateRequest {
                                goal: failover_goal,
                                cwd: target_cwd,
                                agent_id: Some(next_coder.agent.clone()),
                                model: next_coder.model.clone(),
                                variant: next_coder.variant.clone(),
                                client_ref: Some(format!("{}:failover:{fo_num}", run.task_ref())),
                                label: Some(format!("Failover #{fo_num}")),
                                delivery: Some(Delivery::Session),
                                computer_ids: run.request.computer_ids.clone(),
                                mode: run.request.mode.clone(),
                                machine: target_machine,
                                mentions: run.request.mentions.clone(),
                                session_id: None,
                                attachments: vec![],
                            },
                            None,
                            Some(&run.request.goal),
                            run.request.auto_approve.unwrap_or(true),
                            extra_inst.as_deref(),
                        )
                        .await;
                    let step_kind = if is_rework_round { "rework" } else { "coding" };
                    let step_title = if is_rework_round {
                        format!("Rework #{round} · {}", next_coder.agent)
                    } else {
                        format!("Coding #{round} · {}", next_coder.agent)
                    };
                    match delegated {
                        Ok(task) => {
                            if let Some((_, asid)) = agent_asid(&task.binding) {
                                run.state.coder_asid = Some(asid);
                            }
                            run.state.steps.push(PipelineStep {
                                kind: step_kind.into(),
                                round,
                                title: step_title,
                                detail: if is_rework_round {
                                    run.state
                                        .review_summary
                                        .as_deref()
                                        .map(|s| concise_excerpt(s, 220))
                                        .unwrap_or_else(|| concise_excerpt(&run.request.goal, 180))
                                } else {
                                    concise_excerpt(&run.request.goal, 180)
                                },
                                status: "running".into(),
                                asid: run.state.coder_asid.clone(),
                                task_id: Some(task.task_id.clone()),
                                time_ms: now,
                            });
                            *tasks = state
                                .tasks
                                .tree(&TaskId(root.to_string()), None, 1000)
                                .await
                                .map_err(internal)?;
                            return Ok(());
                        }
                        Err(error) => {
                            tracing::warn!(
                                run_id = %run.id,
                                %error,
                                "fallback coder dispatch failed"
                            );
                            run.state.mao_phase = "failed".into();
                            run.state.review_summary =
                                Some(format!("Fallback coder dispatch failed: {error}"));
                            run.state.steps.push(PipelineStep {
                                kind: step_kind.into(),
                                round,
                                title: step_title,
                                detail: error.to_string(),
                                status: "failed".into(),
                                asid: None,
                                task_id: None,
                                time_ms: now,
                            });
                            return Ok(());
                        }
                    }
                }
            }

            run.state.mao_phase = "failed".into();
            if !reason.is_empty() {
                run.state.review_summary = Some(concise_excerpt(&reason, 400));
            }
            if let Some(step) = run.state.steps.last_mut() {
                if step.status == "running" {
                    step.status = "failed".into();
                }
            }
        } else if ct.state == TaskState::Cancelled && run.state.mao_phase == "coding" {
            run.state.mao_phase = "cancelled".into();
            if let Some(step) = run.state.steps.last_mut() {
                if step.status == "running" {
                    step.status = "cancelled".into();
                }
            }
        }
    }
    active_coder = run.effective_coder();

    let run_ref = run.task_ref();
    let has_active_subtasks = tasks.iter().any(|t| is_active_subtask(t, root, &run_ref));

    if run.request.auto_review == Some(false) && run.state.mao_phase == "coding" {
        let coder_settled = !has_active_subtasks
            && active_coder_task
                .as_ref()
                .is_some_and(|t| matches!(t.state, TaskState::Done | TaskState::IdleUnconfirmed));
        if coder_settled {
            if let Some(step) = run
                .state
                .steps
                .iter_mut()
                .rev()
                .find(|s| (s.kind == "coding" || s.kind == "rework") && s.status == "running")
            {
                step.status = "completed".into();
            }
            let coder_asid = run.state.coder_asid.clone();
            let coder_reply = if let Some(ref asid) = coder_asid {
                latest_assistant_text(state, &active_coder.agent, asid).await
            } else {
                None
            };
            let coder_summary = coder_reply
                .or_else(|| active_coder_task.as_ref().and_then(|t| t.summary.clone()))
                .unwrap_or_else(|| "(No summary recorded yet.)".into());
            run.state.coder_summary = Some(concise_excerpt(&coder_summary, 4000));
            let (files, _) = collect_deliverables(
                state,
                &active_coder.agent,
                coder_asid.as_deref(),
                &run.request.cwd,
                &run.request.goal,
                &coder_summary,
                run.state.base_commit.as_deref(),
                &run.state.base_commits,
                &run.state.base_worktree_fingerprints,
                tasks,
                root,
                &run.task_ref(),
            )
            .await;
            if !files.is_empty() {
                run.state.files = files;
            }
            let round = run.state.round;
            run.state.reviewed_round = round;
            run.state.mao_phase = "approved".into();
            run.state.accepted = true;
            run.state.verdict = Some("model_led".into());
            run.state.review_summary = None;
            run.state.steps.push(PipelineStep {
                kind: "verdict".into(),
                round,
                title: "Completed by Shepherd".into(),
                detail: concise_excerpt(&coder_summary, 220),
                status: "completed".into(),
                asid: coder_asid,
                task_id: root_task.as_ref().map(|t| t.task_id.clone()),
                time_ms: now,
            });
            return Ok(());
        }
    } else if let Some(mut rev_spec) = run.effective_reviewer() {
        let coder_settled = !has_active_subtasks
            && active_coder_task
                .as_ref()
                .is_some_and(|t| matches!(t.state, TaskState::Done | TaskState::IdleUnconfirmed));
        if run.state.mao_phase == "coding"
            && coder_settled
            && run.state.reviewed_round < run.state.round
        {
            if let Some(step) = run
                .state
                .steps
                .iter_mut()
                .rev()
                .find(|s| (s.kind == "coding" || s.kind == "rework") && s.status == "running")
            {
                step.status = "completed".into();
            }
            let coder_asid = run.state.coder_asid.clone();
            let coder_reply = if let Some(ref asid) = coder_asid {
                latest_assistant_text(state, &active_coder.agent, asid).await
            } else {
                None
            };
            let coder_summary = coder_reply
                .or_else(|| active_coder_task.as_ref().and_then(|t| t.summary.clone()))
                .unwrap_or_else(|| "(No summary recorded yet.)".into());
            run.state.coder_summary = Some(concise_excerpt(&coder_summary, 4000));

            let (files, diff_summary) = collect_deliverables(
                state,
                &active_coder.agent,
                coder_asid.as_deref(),
                &run.request.cwd,
                &run.request.goal,
                &coder_summary,
                run.state.base_commit.as_deref(),
                &run.state.base_commits,
                &run.state.base_worktree_fingerprints,
                tasks,
                root,
                &run.task_ref(),
            )
            .await;
            let has_child_or_peer_tasks = tasks.iter().any(|t| {
                !is_internal_step_task(t, &run.task_ref())
                    && (t.task_id != root || matches!(t.binding, TaskBinding::Peer { .. }))
            });
            let fast_path_no_edits = run.state.skip_review
                && files.is_empty()
                && run.state.files.is_empty()
                && !has_child_or_peer_tasks;
            if fast_path_no_edits
                || (files.is_empty()
                    && diff_summary.trim().is_empty()
                    && run.state.files.is_empty()
                    && !has_child_or_peer_tasks)
            {
                let round = run.state.round;
                run.state.reviewed_round = round;
                run.state.mao_phase = "approved".into();
                run.state.accepted = true;
                run.state.verdict = Some("approved".into());
                run.state.review_summary = Some(if fast_path_no_edits {
                    "Lightweight Q&A fast path; skipped independent code review.".into()
                } else {
                    "No code changes detected; skipped code review.".into()
                });
                run.state.steps.push(PipelineStep {
                    kind: "verdict".into(),
                    round,
                    title: if fast_path_no_edits {
                        "Fast path · skipped review".into()
                    } else {
                        "Skipped review (no code changes)".into()
                    },
                    detail: if fast_path_no_edits {
                        "Lightweight read-only query with no file edits; completed in 1 warm session."
                            .into()
                    } else {
                        "No workspace diff detected after coder finished; accepted directly.".into()
                    },
                    status: "completed".into(),
                    asid: coder_asid.clone(),
                    task_id: root_task.as_ref().map(|t| t.task_id.clone()),
                    time_ms: now,
                });
                return Ok(());
            }
            if !files.is_empty() {
                run.state.files = files;
            }

            let round = run.state.round;
            let max_rounds = run.state.max_rounds;
            let fp = super::diff_fingerprint(&run.state.files, &diff_summary);
            if round > 1 && run.state.last_diff_fingerprint.as_deref() == Some(fp.as_str()) {
                run.state.reviewed_round = round;
                run.state.mao_phase = "changes_requested".into();
                run.state.accepted = false;
                run.state.verdict = Some("changes_requested".into());
                let summary = format!(
                    "Rework round #{round} produced no new workspace changes; paused for user decision."
                );
                run.state.review_summary = Some(summary.clone());
                run.state.steps.push(PipelineStep {
                    kind: "verdict".into(),
                    round,
                    title: format!("Stagnant rework #{round} (paused)"),
                    detail: summary,
                    status: "warning".into(),
                    asid: coder_asid.clone(),
                    task_id: root_task.as_ref().map(|t| t.task_id.clone()),
                    time_ms: now,
                });
                return Ok(());
            }
            run.state.last_diff_fingerprint = Some(fp);
            // Proactive pre-dispatch quota / availability failover for Reviewer.
            if auto_failover && run.state.failover_count < max_failovers {
                if let Err((reason, agent_wide)) =
                    check_candidate_quota(state, &rev_spec, false).await
                {
                    mark_candidate_exhausted(
                        &mut run.state.exhausted_candidates,
                        &rev_spec,
                        agent_wide,
                    );
                    if let Some(next_rev) = select_fallback_candidate(
                        state,
                        run.lead_failover_pool(),
                        &run.state.exhausted_candidates,
                        Some(&active_coder.agent),
                        false,
                    )
                    .await
                    {
                        let prev_label = candidate_display(&rev_spec);
                        let next_label = candidate_display(&next_rev);
                        run.state.failover_count = run.state.failover_count.saturating_add(1);
                        run.state.active_reviewer = Some(next_rev.clone());
                        run.state.reviewer_asid = None;
                        run.state.steps.push(PipelineStep {
                            kind: "failover".into(),
                            round,
                            title: format!("Auto-switched Reviewer: {prev_label} → {next_label}"),
                            detail: concise_excerpt(&reason, 220),
                            status: "warning".into(),
                            asid: None,
                            task_id: None,
                            time_ms: now,
                        });
                        rev_spec = next_rev;
                    }
                }
            }
            let prompt = run.review_prompt(round, max_rounds, &coder_summary, &diff_summary);
            let by = Requested {
                forwarding: ForwardingContext::Unknown,
                by: TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: run.owner.clone(),
                },
                origin: TaskOrigin::Device,
                parent: Some(TaskId(root.to_string())),
                name: None,
                server_id: None,
            };
            let client_ref = format!("{}:review:{round}", run.task_ref());
            let rev_machine = rev_spec
                .machine
                .clone()
                .or_else(|| run.request.machine.clone());
            let rev_cwd =
                dispatch_cwd_for_machine(state, &run.request.cwd, rev_machine.as_deref(), true);
            let mut delegated = state
                .tasks
                .delegate_in_session(
                    state,
                    by.clone(),
                    DelegateRequest {
                        goal: prompt.clone(),
                        cwd: rev_cwd.clone(),
                        agent_id: Some(rev_spec.agent.clone()),
                        model: rev_spec.model.clone(),
                        variant: rev_spec.variant.clone(),
                        client_ref: Some(client_ref.clone()),
                        label: Some(format!("Review #{round}")),
                        delivery: Some(Delivery::Session),
                        computer_ids: run.request.computer_ids.clone(),
                        mode: None,
                        machine: rev_machine.clone(),
                        mentions: run.request.mentions.clone(),
                        session_id: None,
                        attachments: vec![],
                    },
                    run.state.reviewer_asid.as_deref(),
                    Some(&format!("Shepherd Code Review #{round}")),
                    run.request.auto_approve.unwrap_or(true),
                    None,
                )
                .await;
            if delegated.is_err() && run.state.reviewer_asid.is_some() {
                // Previous reviewer session may have expired or disappeared across a
                // Gateway restart; retry cleanly in a fresh reviewer session.
                run.state.reviewer_asid = None;
                delegated = state
                    .tasks
                    .delegate_in_session(
                        state,
                        by.clone(),
                        DelegateRequest {
                            goal: prompt.clone(),
                            cwd: rev_cwd,
                            agent_id: Some(rev_spec.agent.clone()),
                            model: rev_spec.model.clone(),
                            variant: rev_spec.variant.clone(),
                            client_ref: Some(format!("{client_ref}:fresh")),
                            label: Some(format!("Review #{round}")),
                            delivery: Some(Delivery::Session),
                            computer_ids: run.request.computer_ids.clone(),
                            mode: None,
                            machine: rev_machine,
                            mentions: run.request.mentions.clone(),
                            session_id: None,
                            attachments: vec![],
                        },
                        None,
                        Some(&format!("Shepherd Code Review #{round}")),
                        run.request.auto_approve.unwrap_or(true),
                        None,
                    )
                    .await;
            }
            if let Err(ref err) = delegated {
                let err_msg = err.to_string();
                if auto_failover && run.state.failover_count < max_failovers {
                    mark_candidate_exhausted(&mut run.state.exhausted_candidates, &rev_spec, true);
                    if let Some(next_rev) = select_fallback_candidate(
                        state,
                        run.lead_failover_pool(),
                        &run.state.exhausted_candidates,
                        Some(&active_coder.agent),
                        false,
                    )
                    .await
                    {
                        let prev_label = candidate_display(&rev_spec);
                        let next_label = candidate_display(&next_rev);
                        run.state.failover_count = run.state.failover_count.saturating_add(1);
                        let fo_num = run.state.failover_count;
                        run.state.active_reviewer = Some(next_rev.clone());
                        run.state.reviewer_asid = None;
                        run.state.steps.push(PipelineStep {
                            kind: "failover".into(),
                            round,
                            title: format!("Auto-switched Reviewer: {prev_label} → {next_label}"),
                            detail: concise_excerpt(&err_msg, 220),
                            status: "warning".into(),
                            asid: None,
                            task_id: None,
                            time_ms: now,
                        });
                        rev_spec = next_rev;
                        let fo_machine = rev_spec
                            .machine
                            .clone()
                            .or_else(|| run.request.machine.clone());
                        let fo_cwd = dispatch_cwd_for_machine(
                            state,
                            &run.request.cwd,
                            fo_machine.as_deref(),
                            true,
                        );
                        delegated = state
                            .tasks
                            .delegate_in_session(
                                state,
                                by,
                                DelegateRequest {
                                    goal: prompt,
                                    cwd: fo_cwd,
                                    agent_id: Some(rev_spec.agent.clone()),
                                    model: rev_spec.model.clone(),
                                    variant: rev_spec.variant.clone(),
                                    client_ref: Some(format!(
                                        "{}:review:{round}:fo:{fo_num}",
                                        run.task_ref()
                                    )),
                                    label: Some(format!("Review #{round}")),
                                    delivery: Some(Delivery::Session),
                                    computer_ids: run.request.computer_ids.clone(),
                                    mode: None,
                                    machine: fo_machine,
                                    mentions: run.request.mentions.clone(),
                                    session_id: None,
                                    attachments: vec![],
                                },
                                None,
                                Some(&format!("Shepherd Code Review #{round}")),
                                run.request.auto_approve.unwrap_or(true),
                                None,
                            )
                            .await;
                    }
                }
            }

            run.state.reviewed_round = round;
            run.state.mao_phase = "reviewing".into();
            match delegated {
                Ok(task) => {
                    if let Some((_, asid)) = agent_asid(&task.binding) {
                        run.state.reviewer_asid = Some(asid);
                    }
                    link_child_session(
                        state,
                        run.state.coder_asid.as_deref(),
                        &rev_spec.agent,
                        run.state.reviewer_asid.as_deref(),
                        Some(&task.task_id),
                    )
                    .await;
                    run.state.reviewer_task_id = Some(task.task_id.clone());
                    run.state.steps.push(PipelineStep {
                        kind: "review".into(),
                        round,
                        title: format!("Code review #{round} · {}", rev_spec.agent),
                        detail: if diff_summary.trim().is_empty() {
                            "Reviewing workspace implementation…".into()
                        } else {
                            concise_excerpt(&diff_summary, 220)
                        },
                        status: "running".into(),
                        asid: run.state.reviewer_asid.clone(),
                        task_id: Some(task.task_id.clone()),
                        time_ms: now,
                    });
                    *tasks = state
                        .tasks
                        .tree(&TaskId(root.to_string()), None, 1000)
                        .await
                        .map_err(internal)?;
                }
                Err(error) => {
                    tracing::warn!(run_id = %run.id, %error, "failed to dispatch reviewer");
                    run.state.mao_phase = "failed".into();
                    run.state.review_summary = Some(format!("Reviewer dispatch failed: {error}"));
                    run.state.steps.push(PipelineStep {
                        kind: "review".into(),
                        round,
                        title: format!("Code review #{round} · {}", rev_spec.agent),
                        detail: error.to_string(),
                        status: "failed".into(),
                        asid: None,
                        task_id: None,
                        time_ms: now,
                    });
                }
            }
        } else if run.state.mao_phase == "reviewing" {
            let rev_task = run
                .state
                .reviewer_task_id
                .as_deref()
                .and_then(|tid| tasks.iter().find(|t| t.task_id == tid))
                .cloned();
            if let Some(ref rt) = rev_task {
                if let Some((_, asid)) = agent_asid(&rt.binding) {
                    if run.state.reviewer_asid.as_deref() != Some(asid.as_str()) {
                        run.state.reviewer_asid = Some(asid);
                    }
                }
                match rt.state {
                    TaskState::Done | TaskState::IdleUnconfirmed => {
                        let reply = if let Some(ref rev_asid) = run.state.reviewer_asid {
                            latest_assistant_text(state, &rev_spec.agent, rev_asid)
                                .await
                                .or_else(|| rt.summary.clone())
                                .unwrap_or_default()
                        } else {
                            rt.summary.clone().unwrap_or_default()
                        };
                        let (verdict, excerpt) = parse_verdict(&reply);
                        run.state.review_summary = Some(excerpt.clone());
                        run.state.verdict = Some(verdict.into());
                        run.state.findings = super::parse_findings(&reply);
                        let round = run.state.round;
                        if let Some(step) = run
                            .state
                            .steps
                            .iter_mut()
                            .rev()
                            .find(|s| s.kind == "review" && s.round == round)
                        {
                            step.status = if verdict == "approved" {
                                "completed".into()
                            } else {
                                "warning".into()
                            };
                            step.detail = concise_excerpt(&excerpt, 220);
                        }

                        if verdict == "approved" {
                            run.state.mao_phase = "approved".into();
                            run.state.accepted = true;
                            run.state.steps.push(PipelineStep {
                                kind: "verdict".into(),
                                round,
                                title: format!("Review approved #{round}"),
                                detail: if excerpt.is_empty() {
                                    "MAO_VERDICT: APPROVED".into()
                                } else {
                                    excerpt
                                },
                                status: "completed".into(),
                                asid: run.state.reviewer_asid.clone(),
                                task_id: Some(rt.task_id.clone()),
                                time_ms: now,
                            });
                        } else if run.auto_review_enabled() && round < run.state.max_rounds {
                            let next_round = round + 1;
                            run.state.round = next_round;
                            run.state.mao_phase = "coding".into();
                            let issues_block = format_findings_for_rework(&run.state.findings);
                            let rework_goal = format!(
                                "[Shepherd Automated Rework · Round {next_round}/{}]\n\n\
                                 Reviewer ({}) requested changes for task:\n{}\n\n\
                                 Review feedback:\n{excerpt}{issues_block}\n\n\
                                 Fix every raised issue, re-run verification checks, and summarize your changes.",
                                run.state.max_rounds, rev_spec.agent, run.request.goal
                            );
                            let by = Requested {
                                forwarding: ForwardingContext::Unknown,
                                by: TaskPrincipal {
                                    kind: PrincipalKind::Device,
                                    id: run.owner.clone(),
                                },
                                origin: TaskOrigin::Device,
                                parent: Some(TaskId(root.to_string())),
                                name: None,
                                server_id: None,
                            };
                            let delegated = state
                                .tasks
                                .delegate_in_session(
                                    state,
                                    by,
                                    DelegateRequest {
                                        goal: rework_goal,
                                        cwd: Some(run.request.cwd.clone()),
                                        agent_id: Some(active_coder.agent.clone()),
                                        model: active_coder.model.clone(),
                                        variant: active_coder.variant.clone(),
                                        client_ref: Some(format!(
                                            "{}:rework:{next_round}",
                                            run.task_ref()
                                        )),
                                        label: Some(format!("Rework #{next_round}")),
                                        delivery: Some(Delivery::Session),
                                        computer_ids: run.request.computer_ids.clone(),
                                        mode: run.request.mode.clone(),
                                        machine: active_coder
                                            .machine
                                            .clone()
                                            .or_else(|| run.request.machine.clone()),
                                        mentions: run.request.mentions.clone(),
                                        session_id: None,
                                        attachments: vec![],
                                    },
                                    run.state.coder_asid.as_deref(),
                                    Some(&format!("Shepherd Rework #{next_round}")),
                                    run.request.auto_approve.unwrap_or(true),
                                    None,
                                )
                                .await;
                            let rework_tid = delegated.as_ref().ok().map(|t| t.task_id.clone());
                            let rework_detail = match &delegated {
                                Ok(_) => concise_excerpt(&excerpt, 220),
                                Err(err) => {
                                    tracing::warn!(
                                        run_id = %run.id,
                                        round = next_round,
                                        %err,
                                        "failed to dispatch automated rework"
                                    );
                                    concise_excerpt(&format!("Rework dispatch failed: {err}"), 220)
                                }
                            };
                            run.state.steps.push(PipelineStep {
                                kind: "rework".into(),
                                round: next_round,
                                title: format!("Rework #{next_round} · {}", active_coder.agent),
                                detail: rework_detail,
                                status: if delegated.is_ok() {
                                    "running".into()
                                } else {
                                    "failed".into()
                                },
                                asid: run.state.coder_asid.clone(),
                                task_id: rework_tid,
                                time_ms: now,
                            });
                            if delegated.is_err() {
                                run.state.mao_phase = "changes_requested".into();
                            } else {
                                *tasks = state
                                    .tasks
                                    .tree(&TaskId(root.to_string()), None, 1000)
                                    .await
                                    .map_err(internal)?;
                            }
                        } else {
                            run.state.mao_phase = "changes_requested".into();
                            run.state.steps.push(PipelineStep {
                                kind: "verdict".into(),
                                round,
                                title: format!(
                                    "Changes requested ({round}/{})",
                                    run.state.max_rounds
                                ),
                                detail: concise_excerpt(&excerpt, 220),
                                status: "warning".into(),
                                asid: run.state.reviewer_asid.clone(),
                                task_id: Some(rt.task_id.clone()),
                                time_ms: now,
                            });
                        }
                    }
                    TaskState::Failed => {
                        let round = run.state.round;
                        let mut reason = task_failure_reason(rt);
                        let quota_err = check_candidate_quota(state, &rev_spec, false).await.err();
                        let agent_wide = quota_err.as_ref().is_none_or(|(_, wide)| *wide);
                        if reason.is_empty() {
                            if let Some((ref q, _)) = quota_err {
                                reason = q.clone();
                            }
                        }
                        let should_failover = auto_failover
                            && run.state.failover_count < max_failovers
                            && (quota_err.is_some() || is_quota_or_capacity_error(&reason));
                        if should_failover {
                            mark_candidate_exhausted(
                                &mut run.state.exhausted_candidates,
                                &rev_spec,
                                agent_wide,
                            );
                            if let Some(next_rev) = select_fallback_candidate(
                                state,
                                run.lead_failover_pool(),
                                &run.state.exhausted_candidates,
                                Some(&active_coder.agent),
                                false,
                            )
                            .await
                            {
                                let prev_label = candidate_display(&rev_spec);
                                let next_label = candidate_display(&next_rev);
                                if let Some(step) = run
                                    .state
                                    .steps
                                    .iter_mut()
                                    .rev()
                                    .find(|s| s.kind == "review" && s.status == "running")
                                {
                                    step.status = "warning".into();
                                    step.detail = concise_excerpt(
                                        &format!(
                                            "Quota/capacity failure; switching to {next_label}"
                                        ),
                                        220,
                                    );
                                }
                                run.state.failover_count =
                                    run.state.failover_count.saturating_add(1);
                                let fo_num = run.state.failover_count;
                                run.state.active_reviewer = Some(next_rev.clone());
                                run.state.reviewer_asid = None;
                                run.state.steps.push(PipelineStep {
                                    kind: "failover".into(),
                                    round,
                                    title: format!(
                                        "Auto-switched Reviewer: {prev_label} → {next_label}"
                                    ),
                                    detail: if reason.is_empty() {
                                        "Reviewer quota/rate limit reached; switched to configured fallback."
                                            .into()
                                    } else {
                                        concise_excerpt(&reason, 220)
                                    },
                                    status: "warning".into(),
                                    asid: None,
                                    task_id: None,
                                    time_ms: now,
                                });
                                let coder_summary = run
                                    .state
                                    .coder_summary
                                    .clone()
                                    .unwrap_or_else(|| "(See changed workspace files.)".into());
                                let (_, diff_summary) = collect_deliverables(
                                    state,
                                    &active_coder.agent,
                                    run.state.coder_asid.as_deref(),
                                    &run.request.cwd,
                                    &run.request.goal,
                                    &coder_summary,
                                    run.state.base_commit.as_deref(),
                                    &run.state.base_commits,
                                    &run.state.base_worktree_fingerprints,
                                    tasks,
                                    root,
                                    &run.task_ref(),
                                )
                                .await;
                                let prompt = run.review_prompt(
                                    round,
                                    run.state.max_rounds,
                                    &coder_summary,
                                    &diff_summary,
                                );
                                let by = Requested {
                                    forwarding: ForwardingContext::Unknown,
                                    by: TaskPrincipal {
                                        kind: PrincipalKind::Device,
                                        id: run.owner.clone(),
                                    },
                                    origin: TaskOrigin::Device,
                                    parent: Some(TaskId(root.to_string())),
                                    name: None,
                                    server_id: None,
                                };
                                let fo_machine = next_rev
                                    .machine
                                    .clone()
                                    .or_else(|| run.request.machine.clone());
                                let fo_cwd = dispatch_cwd_for_machine(
                                    state,
                                    &run.request.cwd,
                                    fo_machine.as_deref(),
                                    true,
                                );
                                let delegated = state
                                    .tasks
                                    .delegate_in_session(
                                        state,
                                        by,
                                        DelegateRequest {
                                            goal: prompt,
                                            cwd: fo_cwd,
                                            agent_id: Some(next_rev.agent.clone()),
                                            model: next_rev.model.clone(),
                                            variant: next_rev.variant.clone(),
                                            client_ref: Some(format!(
                                                "{}:review:{round}:fo:{fo_num}",
                                                run.task_ref()
                                            )),
                                            label: Some(format!("Review #{round}")),
                                            delivery: Some(Delivery::Session),
                                            computer_ids: run.request.computer_ids.clone(),
                                            mode: None,
                                            machine: fo_machine,
                                            mentions: run.request.mentions.clone(),
                                            session_id: None,
                                            attachments: vec![],
                                        },
                                        None,
                                        Some(&format!("Shepherd Code Review #{round}")),
                                        run.request.auto_approve.unwrap_or(true),
                                        None,
                                    )
                                    .await;
                                match delegated {
                                    Ok(task) => {
                                        if let Some((_, asid)) = agent_asid(&task.binding) {
                                            run.state.reviewer_asid = Some(asid);
                                        }
                                        run.state.reviewer_task_id = Some(task.task_id.clone());
                                        run.state.steps.push(PipelineStep {
                                            kind: "review".into(),
                                            round,
                                            title: format!(
                                                "Code review #{round} · {}",
                                                next_rev.agent
                                            ),
                                            detail: if diff_summary.trim().is_empty() {
                                                "Reviewing workspace implementation…".into()
                                            } else {
                                                concise_excerpt(&diff_summary, 220)
                                            },
                                            status: "running".into(),
                                            asid: run.state.reviewer_asid.clone(),
                                            task_id: Some(task.task_id.clone()),
                                            time_ms: now,
                                        });
                                        *tasks = state
                                            .tasks
                                            .tree(&TaskId(root.to_string()), None, 1000)
                                            .await
                                            .map_err(internal)?;
                                        return Ok(());
                                    }
                                    Err(error) => {
                                        run.state.mao_phase = "failed".into();
                                        run.state.review_summary = Some(format!(
                                            "Fallback reviewer dispatch failed: {error}"
                                        ));
                                        return Ok(());
                                    }
                                }
                            }
                        }
                        run.state.mao_phase = "failed".into();
                        run.state.review_summary = if reason.is_empty() {
                            rt.summary.clone()
                        } else {
                            Some(concise_excerpt(&reason, 400))
                        };
                        if let Some(step) = run
                            .state
                            .steps
                            .iter_mut()
                            .rev()
                            .find(|s| s.kind == "review" && s.status == "running")
                        {
                            step.status = "failed".into();
                        }
                    }
                    TaskState::Cancelled => {
                        run.state.mao_phase = "cancelled".into();
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}
