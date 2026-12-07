use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use futures::future::FutureExt;
use serde::Deserialize;
use serde_json::Value;

use super::tasks_view::{
    collect_deliverables, collect_session_user_goals, latest_assistant_text,
    load_orchestration_tasks,
};
use super::write::write_run;
use super::{agent_asid, internal, link_child_session, view};
use crate::orchestration::candidates::{
    check_candidate_quota, dispatch_cwd_for_machine, mark_candidate_exhausted,
    select_fallback_candidate,
};
use crate::orchestration::{
    candidate_display, concise_excerpt, store, ChangedFile, PipelineStep, ReviewerSpec, Run, Start,
};
use crate::tasks::{
    domain::{
        now_ms, ForwardingContext, PrincipalKind, Requested, TaskId, TaskOrigin, TaskPrincipal,
    },
    service::{DelegateRequest, Delivery, TaskView},
};
use crate::{api_error, require_device, ApiResult, AppState};

#[derive(Deserialize, Default)]
pub(super) struct TriggerReviewBody {
    #[serde(default)]
    reviewer: Option<ReviewerSpec>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    focus: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct AuditStartBody {
    client_ref: String,
    cwd: String,
    coordinator: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    asid: Option<String>,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    reviewer: Option<ReviewerSpec>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    focus: Option<String>,
    #[serde(default)]
    max_review_rounds: Option<u8>,
    #[serde(default)]
    shepherd_pool: Vec<ReviewerSpec>,
    #[serde(default)]
    agent_pool: Vec<ReviewerSpec>,
    #[serde(default)]
    auto_failover: Option<bool>,
}

async fn collect_audit_deliverables(
    state: &AppState,
    run: &Run,
    coder_agent: &str,
    coder_summary: &str,
    scope: Option<&str>,
    tasks: &[TaskView],
) -> (Vec<ChangedFile>, String) {
    let dir = run.request.cwd.trim().to_string();
    let goal_owned = run.request.goal.clone();
    let branch_scope = scope.is_some_and(|s| s.trim().eq_ignore_ascii_case("branch"));
    let bases = if branch_scope {
        let dir_for_mb = dir.clone();
        let goal_for_mb = goal_owned.clone();
        tokio::task::spawn_blocking(move || {
            super::capture_branch_base_commits(&dir_for_mb, &goal_for_mb)
        })
        .await
        .unwrap_or_default()
    } else {
        run.state.base_commits.clone()
    };
    // Empty fingerprint map ensures ALL uncommitted working changes (or full branch changes)
    // are audited, including work done in earlier turns before Audit was clicked.
    let empty_fps = std::collections::BTreeMap::new();
    let root_ref = run.task_id.as_deref().unwrap_or("");
    let task_ref = run.task_ref();
    collect_deliverables(
        state,
        coder_agent,
        run.state.coder_asid.as_deref(),
        &run.request.cwd,
        &run.request.goal,
        coder_summary,
        if branch_scope {
            None
        } else {
            run.state.base_commit.as_deref()
        },
        &bases,
        &empty_fps,
        tasks,
        root_ref,
        &task_ref,
    )
    .await
}

async fn dispatch_on_demand_review(
    state: &AppState,
    run: &mut Run,
    owner: &str,
    requested_reviewer: Option<ReviewerSpec>,
    scope: Option<&str>,
    focus: Option<&str>,
) -> Result<(), (StatusCode, Json<Value>)> {
    let active_coder = run.effective_coder();
    let mut rev_spec = match requested_reviewer.or_else(|| run.effective_reviewer()) {
        Some(spec) => spec,
        None => select_fallback_candidate(
            state,
            run.lead_failover_pool(),
            &run.state.exhausted_candidates,
            Some(&active_coder.agent),
            false,
        )
        .await
        .ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "reviewer_unavailable",
                "No healthy reviewer agent is currently available",
            )
        })?,
    };
    let auto_failover = run.auto_failover_enabled();
    let lead_pool_len = run.lead_failover_pool().len();
    let max_failovers = if lead_pool_len == 0 {
        4
    } else {
        lead_pool_len.min(6) as u8
    };
    let now = now_ms();
    let round = run.state.round.max(1);
    run.state.round = round;
    run.state.reviewed_round = round;
    run.state.accepted = false;

    if auto_failover && run.state.failover_count < max_failovers {
        if let Err((reason, agent_wide)) = check_candidate_quota(state, &rev_spec, false).await {
            mark_candidate_exhausted(&mut run.state.exhausted_candidates, &rev_spec, agent_wide);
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
                run.state.reviewer_asid = None;
            }
        }
    }
    run.state.active_reviewer = Some(rev_spec.clone());

    let coder_summary = if let Some(ref asid) = run.state.coder_asid {
        latest_assistant_text(state, &active_coder.agent, asid)
            .await
            .or_else(|| run.state.coder_summary.clone())
            .unwrap_or_else(|| "(On-demand workspace audit requested by user.)".into())
    } else {
        run.state
            .coder_summary
            .clone()
            .unwrap_or_else(|| "(On-demand workspace audit requested by user.)".into())
    };
    run.state.coder_summary = Some(concise_excerpt(&coder_summary, 4000));

    let existing_tasks = if let Some(ref root) = run.task_id {
        load_orchestration_tasks(state, run, root)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let (files, diff_summary) = collect_audit_deliverables(
        state,
        run,
        &active_coder.agent,
        &coder_summary,
        scope,
        &existing_tasks,
    )
    .await;
    if !files.is_empty() {
        run.state.files = files;
    }

    let session_goals = collect_session_user_goals(
        state,
        &active_coder.agent,
        run.state.coder_asid.as_deref(),
        &run.request.goal,
    )
    .await;
    let prompt = run.build_review_prompt(
        round,
        run.state.max_rounds,
        &coder_summary,
        &diff_summary,
        focus,
        true,
        Some(&session_goals),
    );
    let by = Requested {
        forwarding: ForwardingContext::Unknown,
        by: TaskPrincipal {
            kind: PrincipalKind::Device,
            id: owner.to_string(),
        },
        origin: TaskOrigin::Device,
        parent: run.task_id.clone().map(TaskId),
        name: None,
        server_id: None,
    };
    let rev_machine = rev_spec
        .machine
        .clone()
        .or_else(|| run.request.machine.clone());
    let rev_cwd = dispatch_cwd_for_machine(state, &run.request.cwd, rev_machine.as_deref(), true);
    let client_ref = format!("{}:review:{round}:audit:{now}", run.task_ref());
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
                label: Some(format!("Audit #{round}")),
                delivery: Some(Delivery::Session),
                computer_ids: run.request.computer_ids.clone(),
                mode: None,
                machine: rev_machine.clone(),
                mentions: run.request.mentions.clone(),
                session_id: None,
                attachments: vec![],
            },
            run.state.reviewer_asid.as_deref(),
            Some(&format!("Shepherd Code Audit #{round}")),
            true,
            None,
        )
        .await;
    if delegated.is_err() && run.state.reviewer_asid.is_some() {
        run.state.reviewer_asid = None;
        delegated = state
            .tasks
            .delegate_in_session(
                state,
                by,
                DelegateRequest {
                    goal: prompt,
                    cwd: rev_cwd,
                    agent_id: Some(rev_spec.agent.clone()),
                    model: rev_spec.model.clone(),
                    variant: rev_spec.variant.clone(),
                    client_ref: Some(format!("{client_ref}:fresh")),
                    label: Some(format!("Audit #{round}")),
                    delivery: Some(Delivery::Session),
                    computer_ids: run.request.computer_ids.clone(),
                    mode: None,
                    machine: rev_machine,
                    mentions: run.request.mentions.clone(),
                    session_id: None,
                    attachments: vec![],
                },
                None,
                Some(&format!("Shepherd Code Audit #{round}")),
                true,
                None,
            )
            .await;
    }
    let task = delegated.map_err(|err| {
        api_error(
            StatusCode::CONFLICT,
            "reviewer_dispatch_failed",
            &format!("Could not dispatch code audit: {err}"),
        )
    })?;
    if run.task_id.is_none() {
        run.task_id = Some(task.task_id.clone());
        if let Ok(rev) = store::set_task_id(&state.db, run.id.clone(), task.task_id.clone()).await {
            run.rev = rev;
        }
    }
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
    run.state.mao_phase = "reviewing".into();
    run.state.steps.push(PipelineStep {
        kind: "review".into(),
        round,
        title: format!("Code audit #{round} · {}", candidate_display(&rev_spec)),
        detail: if diff_summary.trim().is_empty() {
            "Auditing workspace implementation…".into()
        } else {
            concise_excerpt(&diff_summary, 220)
        },
        status: "running".into(),
        asid: run.state.reviewer_asid.clone(),
        task_id: Some(task.task_id),
        time_ms: now,
    });
    Ok(())
}

/// Start an immediate Read-Only Strong-Model Audit (`POST /api/orchestrations/audit`)
/// on an existing coding session or workspace without sending a new coding turn first.
pub(super) async fn start_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<AuditStartBody>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let Json(req) = body.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid audit request",
        )
    })?;
    use crate::tasks::service::{task_directory, valid_name};
    let reviewer_valid = req.reviewer.as_ref().is_none_or(|rev| {
        valid_name(&rev.agent)
            && rev.model.as_deref().is_none_or(valid_name)
            && rev.variant.as_deref().is_none_or(valid_name)
            && rev.machine.as_deref().is_none_or(valid_name)
    });
    let valid_pool_slice = |slice: &[ReviewerSpec]| {
        slice.len() <= 12
            && slice.iter().all(|item| {
                valid_name(&item.agent)
                    && item.model.as_deref().is_none_or(valid_name)
                    && item.variant.as_deref().is_none_or(valid_name)
                    && item.machine.as_deref().is_none_or(valid_name)
            })
    };
    let pool_valid = valid_pool_slice(&req.shepherd_pool) && valid_pool_slice(&req.agent_pool);
    if !valid_name(&req.client_ref)
        || !valid_name(&req.coordinator)
        || req.model.as_deref().is_some_and(|v| !valid_name(v))
        || req.variant.as_deref().is_some_and(|v| !valid_name(v))
        || req.asid.as_deref().is_some_and(|v| !valid_name(v))
        || !reviewer_valid
        || !pool_valid
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid audit parameters",
        ));
    }
    if let Some(existing) = store::by_ref(&state.db, owner.clone(), req.client_ref.clone())
        .await
        .map_err(internal)?
    {
        return view(&state, &existing.id).await;
    }
    let expanded =
        crate::agents::directories::expand_directory_param(Some(&req.cwd)).unwrap_or_default();
    let cwd = task_directory(&expanded)
        .map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_directory",
                "An existing absolute working directory is required",
            )
        })?
        .to_string_lossy()
        .into_owned();

    let mut inferred_title: Option<String> = None;
    if let Some(asid) = req.asid.as_deref() {
        if let Some(manager) = state
            .agent_runtime
            .manager_for_agent(&req.coordinator)
            .await
        {
            if let Ok(info) = manager.sessions().get_session(asid).await {
                let t = info.title.trim();
                if !t.is_empty()
                    && t != asid
                    && !t.starts_with("[Shepherd ")
                    && !t.starts_with("[MAO ")
                {
                    inferred_title = Some(t.to_string());
                }
            }
        }
    }
    let goal = req
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(str::to_string)
        .or_else(|| inferred_title.clone())
        .unwrap_or_else(|| {
            "Audit current workspace changes for correctness, edge cases, regressions, and security."
                .to_string()
        });

    let start_req = Start {
        client_ref: req.client_ref,
        goal,
        cwd,
        coordinator: req.coordinator,
        model: req.model,
        variant: req.variant,
        asid: req.asid.clone(),
        attachments: Vec::new(),
        mode: None,
        reviewer: req.reviewer.clone(),
        max_review_rounds: Some(req.max_review_rounds.unwrap_or(2).clamp(1, 5)),
        computer_ids: Vec::new(),
        mentions: Vec::new(),
        machine: None,
        auto_approve: Some(true),
        shepherd_pool: req.shepherd_pool,
        agent_pool: req.agent_pool,
        auto_failover: Some(req.auto_failover.unwrap_or(true)),
        auto_review: Some(false),
    };
    let (reserved, fresh) = store::reserve(&state.db, owner.clone(), start_req)
        .await
        .map_err(internal)?;
    if !fresh {
        return view(&state, &reserved.id).await;
    }
    let body_state = state.clone();
    let (run, dispatched) = write_run(
        &state,
        &reserved.id,
        "review_started",
        Box::new(move |run: &mut Run| {
            async move {
                let state = body_state;
                let before = run.state.clone();
                run.state.coder_asid = req.asid;
                run.state.original_coder_title = inferred_title;
                if let Some(first) = run.state.steps.first_mut() {
                    first.status = "completed".into();
                    first.title = format!("Workspace ready · {}", run.request.coordinator);
                    first.detail = "Auditing session changes with configured Reviewer…".into();
                }
                let dispatched = dispatch_on_demand_review(
                    &state,
                    run,
                    &owner,
                    req.reviewer,
                    req.scope.as_deref(),
                    req.focus.as_deref(),
                )
                .await;
                if dispatched.is_err() {
                    // Nothing was delegated: leave the run as it was reserved.
                    run.state = before;
                }
                dispatched
            }
            .boxed()
        }),
    )
    .await?;
    dispatched?;
    view(&state, &run.id).await
}

/// Trigger an on-demand Strong-Model Review & Audit (`POST /api/orchestrations/{id}/review`)
/// on an existing orchestration run (e.g., after coding in model-led / manual-review mode).
pub(super) async fn trigger_review(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Option<TriggerReviewBody>>>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let body_state = state.clone();
    let (run, dispatched) = write_run(
        &state,
        &id,
        "review_started",
        Box::new(move |run: &mut Run| {
            async move {
                let state = body_state;
                if run.state.mao_phase == "reviewing" {
                    return Err(api_error(
                        StatusCode::CONFLICT,
                        "review_busy",
                        "A code review is already running for this orchestration",
                    ));
                }
                let req_body = body.and_then(|Json(b)| b).unwrap_or_default();
                if let Some(ref rev) = req_body.reviewer {
                    use crate::tasks::service::valid_name;
                    if !valid_name(&rev.agent)
                        || rev.model.as_deref().is_some_and(|v| !valid_name(v))
                        || rev.variant.as_deref().is_some_and(|v| !valid_name(v))
                        || rev.machine.as_deref().is_some_and(|v| !valid_name(v))
                    {
                        return Err(api_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_request",
                            "Invalid reviewer specification",
                        ));
                    }
                }
                let before = run.state.clone();
                let dispatched = dispatch_on_demand_review(
                    &state,
                    run,
                    &owner,
                    req_body.reviewer,
                    req_body.scope.as_deref(),
                    req_body.focus.as_deref(),
                )
                .await;
                if dispatched.is_err() {
                    // Nothing was delegated: leave the run as it was.
                    run.state = before;
                }
                dispatched
            }
            .boxed()
        }),
    )
    .await?;
    dispatched?;
    view(&state, &run.id).await
}

#[derive(Deserialize, Default)]
pub(super) struct AdvisorBody {
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

/// On-demand Advisor consultation (`POST /api/orchestrations/{id}/advisor`):
/// asks a different strong healthy agent for concise read-only advice without
/// breaking the Sticky Parent's warm prompt cache.
pub(super) async fn ask_advisor(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Option<AdvisorBody>>>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let body_state = state.clone();
    let (run, consulted) = write_run(
        &state,
        &id,
        "advisor_started",
        Box::new(move |run: &mut Run| {
            async move {
                let state = body_state;
                if run.state.advisor_task_id.is_some() {
                    return Err(api_error(
                        StatusCode::CONFLICT,
                        "advisor_busy",
                        "An advisor consultation is already running for this orchestration",
                    ));
                }
                let req_body = body.and_then(|Json(b)| b).unwrap_or_default();
                let active_coder = run.effective_coder();
                let candidates = super::router::probe_pool(&state, &run.request, false).await;
                let healthy: Vec<&super::router::CandidateStatus> = candidates
                    .iter()
                    .filter(|c| c.health == "healthy")
                    .collect();

                let advisor_spec = if let Some(ref requested_agent) = req_body.agent {
                    healthy
                        .iter()
                        .find(|c| c.spec.agent.eq_ignore_ascii_case(requested_agent))
                        .map(|c| c.spec.clone())
                } else {
                    // Prefer a healthy reviewer or a different healthy agent from the pool so we get
                    // a genuine second opinion without duplicating the active coder model.
                    run.effective_reviewer()
                        .filter(|r| {
                            !r.agent.eq_ignore_ascii_case(&active_coder.agent)
                                && healthy
                                    .iter()
                                    .any(|c| c.spec.agent.eq_ignore_ascii_case(&r.agent))
                        })
                        .or_else(|| {
                            healthy
                                .iter()
                                .find(|c| !c.spec.agent.eq_ignore_ascii_case(&active_coder.agent))
                                .map(|c| c.spec.clone())
                        })
                        .or_else(|| healthy.first().map(|c| c.spec.clone()))
                }
                .ok_or_else(|| {
                    api_error(
                        StatusCode::CONFLICT,
                        "advisor_unavailable",
                        "No healthy advisor agent is currently available",
                    )
                })?;

                let (_, diff_summary) = if !run.state.base_commits.is_empty() {
                    let dir = run.request.cwd.clone();
                    let goal = run.request.goal.clone();
                    let bases = run.state.base_commits.clone();
                    let fps = run.state.base_worktree_fingerprints.clone();
                    let legacy = run.state.base_commit.clone();
                    tokio::task::spawn_blocking(move || {
                        super::collect_local_repos_diff_since(
                            &dir,
                            &goal,
                            &bases,
                            &fps,
                            legacy.as_deref(),
                        )
                    })
                    .await
                    .unwrap_or_default()
                } else {
                    (Vec::new(), String::new())
                };

                let prompt = super::router::build_advisor_prompt(
                    &run.request.goal,
                    req_body.question.as_deref(),
                    run.state.coder_summary.as_deref(),
                    &diff_summary,
                );
                let now = now_ms();
                let by = Requested {
                    forwarding: ForwardingContext::Unknown,
                    by: TaskPrincipal {
                        kind: PrincipalKind::Device,
                        id: owner,
                    },
                    origin: TaskOrigin::Device,
                    parent: run.task_id.clone().map(TaskId),
                    name: None,
                    server_id: None,
                };
                let delegated = state
                    .tasks
                    .delegate_in_session(
                        &state,
                        by,
                        DelegateRequest {
                            goal: prompt,
                            cwd: Some(run.request.cwd.clone()),
                            agent_id: Some(advisor_spec.agent.clone()),
                            model: advisor_spec.model.clone(),
                            variant: advisor_spec.variant.clone(),
                            client_ref: Some(format!("{}:advisor:{now}", run.task_ref())),
                            label: Some("Advisor".into()),
                            delivery: Some(Delivery::Session),
                            computer_ids: run.request.computer_ids.clone(),
                            mode: None,
                            machine: advisor_spec
                                .machine
                                .clone()
                                .or_else(|| run.request.machine.clone()),
                            mentions: run.request.mentions.clone(),
                            session_id: None,
                            attachments: vec![],
                        },
                        run.state.advisor_asid.as_deref(),
                        Some("Shepherd Advisor"),
                        true,
                        None,
                    )
                    .await
                    .map_err(|err| {
                        api_error(
                            StatusCode::CONFLICT,
                            "advisor_dispatch_failed",
                            &format!("Could not dispatch advisor: {err}"),
                        )
                    })?;

                if let Some((_, asid)) = agent_asid(&delegated.binding) {
                    run.state.advisor_asid = Some(asid);
                }
                link_child_session(
                    &state,
                    run.state.coder_asid.as_deref(),
                    &advisor_spec.agent,
                    run.state.advisor_asid.as_deref(),
                    Some(&delegated.task_id),
                )
                .await;
                run.state.advisor_agent = Some(advisor_spec.agent.clone());
                run.state.advisor_task_id = Some(delegated.task_id.clone());
                run.state.steps.push(PipelineStep {
                    kind: "advisor".into(),
                    round: run.state.round,
                    title: format!("Advisor · {}", candidate_display(&advisor_spec)),
                    detail: req_body
                        .question
                        .as_deref()
                        .map(|q| concise_excerpt(q, 200))
                        .unwrap_or_else(|| {
                            "Consulting read-only advisor for second opinion…".into()
                        }),
                    status: "running".into(),
                    asid: run.state.advisor_asid.clone(),
                    task_id: Some(delegated.task_id.clone()),
                    time_ms: now,
                });
                Ok(())
            }
            .boxed()
        }),
    )
    .await?;
    consulted?;
    view(&state, &run.id).await
}
