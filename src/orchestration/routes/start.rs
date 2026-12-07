use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use futures::future::FutureExt;
use serde_json::{json, Value};

use super::write::write_run;
use super::{agent_asid, internal, repeated, view};
use crate::orchestration::candidates::{
    check_candidate_quota, dispatch_cwd_for_machine, is_self_machine, mark_candidate_exhausted,
    select_fallback_candidate,
};
use crate::orchestration::intake::{classify, Intake};
use crate::orchestration::{
    attention, candidate_display, candidate_key, concise_excerpt, is_quota_or_capacity_error,
    settings, store, PipelineStep, ReviewerSpec, Run, Start,
};
use crate::tasks::{
    domain::{now_ms, ForwardingContext, PrincipalKind, Requested, TaskOrigin, TaskPrincipal},
    service::{DelegateRequest, Delivery},
};
use crate::{api_error, require_device, ApiResult, AppState};

/// Add how the gateway took the message to an answer that carries a run.
fn routed(answer: ApiResult<Json<Value>>, how: &str) -> ApiResult<Json<Value>> {
    answer.map(|Json(mut view)| {
        view["routed"] = json!(how);
        Json(view)
    })
}

/// `POST /api/orchestrations`. A body without `coordinator` leaves the
/// routing to the gateway: in a session whose run is unfinished the message
/// is a requirement for that run, a question is answered as a plain message
/// (`routed: "plain"`, no run), and anything else starts a run whose Lead is
/// the first available entry of the Shepherd pool. A body that names its
/// `coordinator` starts a run as it always did.
pub(super) async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let invalid = || {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid orchestration request",
        )
    };
    let Json(mut body) = body.map_err(|_| invalid())?;
    let picks_lead = body.get("coordinator").is_none_or(Value::is_null);
    if picks_lead {
        // Named once the Lead is picked, below.
        if let Some(fields) = body.as_object_mut() {
            fields.insert("coordinator".into(), json!(""));
        }
    }
    // A request that names neither pool runs on the stored ones.
    let sends_pools = ["shepherd_pool", "agent_pool", "worker_pool"]
        .iter()
        .any(|key| body.get(key).is_some());
    let mut request: Start = serde_json::from_value(body).map_err(|_| invalid())?;
    use crate::tasks::service::{task_directory, valid_goal, valid_name};
    let reviewer_valid = request.reviewer.as_ref().is_none_or(|rev| {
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
    let pool_valid =
        valid_pool_slice(&request.shepherd_pool) && valid_pool_slice(&request.agent_pool);
    let rounds_valid = request
        .max_review_rounds
        .is_none_or(|rounds| (1..=5).contains(&rounds));
    if !valid_goal(&request.goal)
        || request.goal.len() > 24 * 1024
        || !valid_name(&request.client_ref)
        || (!picks_lead && !valid_name(&request.coordinator))
        || request.model.as_deref().is_some_and(|v| !valid_name(v))
        || request.variant.as_deref().is_some_and(|v| !valid_name(v))
        || request.asid.as_deref().is_some_and(|v| !valid_name(v))
        || request.mode.as_deref().is_some_and(|v| !valid_name(v))
        || !reviewer_valid
        || !pool_valid
        || !rounds_valid
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Supply a goal, client_ref and coordinator; goal maximum is 24 KiB",
        ));
    }
    // Replay is a read, even when the original workspace or agent is gone.
    if let Some(existing) = store::by_ref(&state.db, owner.clone(), request.client_ref.clone())
        .await
        .map_err(internal)?
    {
        // A retry is the request it repeats, whatever the settings say now.
        if !sends_pools {
            request.shepherd_pool = existing.request.shepherd_pool.clone();
            request.agent_pool = existing.request.agent_pool.clone();
        }
        if picks_lead {
            take_lead(&mut request, &existing.request);
        }
        return routed(repeated(&state, existing, request).await, "run");
    }
    if let Some(asid) = request.asid.as_deref() {
        if settings::session_switch(&state.db, asid)
            .await
            .map_err(internal)?
            == Some(false)
        {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "shepherd_off",
                "Orchestration is switched off for this session",
            ));
        }
    }
    if picks_lead {
        if let Some(asid) = request.asid.as_deref() {
            let active = store::latest_for_caller(&state.db, Some(asid), None)
                .await
                .map_err(internal)?
                .filter(|run| !attention::finished(run));
            if let Some(run) = active {
                let answer = super::intake::submit_requirement(
                    &state,
                    &run,
                    request.goal,
                    Some(request.client_ref),
                )
                .await;
                return routed(answer, "requirement");
            }
        }
        if classify(&request.goal) == Intake::Conversational {
            return Ok(Json(json!({"routed": "plain"})));
        }
    }
    // Before anything is routed or reserved, so the stored request shows the
    // pools the run actually used.
    if !sends_pools {
        let stored = super::settings::read(&state.db).await.map_err(internal)?;
        request.shepherd_pool = stored.shepherd_pool;
        request.agent_pool = stored.agent_pool;
    }
    if picks_lead {
        let Some(lead) = pick_lead(&state, &request).await else {
            return Err(api_error(
                StatusCode::CONFLICT,
                "coordinator_unavailable",
                "No Lead in the Shepherd pool is available",
            ));
        };
        request.coordinator = lead.agent;
        request.model = lead.model;
        request.variant = lead.variant;
        if lead.machine.is_some() {
            request.machine = lead.machine;
        }
    }
    let expanded =
        crate::agents::directories::expand_directory_param(Some(&request.cwd)).unwrap_or_default();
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
    let requires_mcp = request.reviewer.is_none() && request.auto_review.is_none();
    let lead_pool = if !request.shepherd_pool.is_empty() {
        &request.shepherd_pool
    } else {
        &request.agent_pool
    };
    let auto_failover = request
        .auto_failover
        .unwrap_or(!request.shepherd_pool.is_empty() || !request.agent_pool.is_empty());
    let start_max_failovers = if lead_pool.is_empty() {
        4usize
    } else {
        lead_pool.len().min(6)
    };
    let primary_coder = ReviewerSpec {
        agent: request.coordinator.clone(),
        model: request.model.clone(),
        variant: request.variant.clone(),
        machine: request.machine.clone(),
    };
    // Probe existing session timestamp for Sticky-Parent warm-cache affinity.
    let mut session_updated_ms: Option<u64> = None;
    let mut original_coder_title: Option<String> = None;
    if let Some(asid) = request.asid.as_deref() {
        if let Some(manager) = state
            .agent_runtime
            .manager_for_agent(&primary_coder.agent)
            .await
        {
            if let Ok(info) = manager.sessions().get_session(asid).await {
                session_updated_ms = Some(info.updated_ms);
                let existing_title = info.title.trim();
                if !existing_title.is_empty()
                    && existing_title != asid
                    && !existing_title.starts_with("[Shepherd ")
                    && !existing_title.starts_with("[MAO ")
                {
                    original_coder_title = Some(existing_title.to_string());
                }
            }
        }
    }

    // Run 2-layer Signal-Cascade Router (0ms hard signals + warm cache affinity + optional fail-open System 1).
    let (chosen_coder, decision) = super::router::decide_route(
        &state,
        &request,
        &primary_coder,
        session_updated_ms,
        now_ms(),
        &[],
        requires_mcp,
    )
    .await;

    let mut effective_coder = chosen_coder.clone();
    let switched = candidate_key(&effective_coder) != candidate_key(&primary_coder);
    let effective_asid = if switched { None } else { request.asid.clone() };
    let primary_candidate_status = decision
        .candidates
        .iter()
        .find(|c| candidate_key(&c.spec) == candidate_key(&primary_coder))
        .or_else(|| {
            decision
                .candidates
                .iter()
                .find(|c| c.spec.agent.eq_ignore_ascii_case(&primary_coder.agent))
        });
    let primary_was_healthy = primary_candidate_status.is_some_and(|c| c.health == "healthy");

    let pre_failover: Option<(ReviewerSpec, ReviewerSpec, String, bool)> =
        if switched && !primary_was_healthy {
            let reason = primary_candidate_status
                .and_then(|c| c.reason.clone())
                .unwrap_or_else(|| decision.reason.clone());
            Some((primary_coder.clone(), effective_coder.clone(), reason, true))
        } else {
            None
        };

    // If we stayed on primary and it targets this computer, verify coordinator is connected.
    let coder_target_machine = effective_coder
        .machine
        .clone()
        .or_else(|| request.machine.clone());
    if !switched && is_self_machine(&state, coder_target_machine.as_deref()) {
        let manager = state
            .agent_runtime
            .request_manager_for_agent(&effective_coder.agent)
            .await;
        if manager.is_none()
            || (requires_mcp
                && (!crate::mcp::inject::enabled(&state.config)
                    || manager
                        .as_ref()
                        .is_none_or(|m| !m.agent().adds_mcp_servers())))
        {
            return Err(api_error(
                StatusCode::CONFLICT,
                "coordinator_unavailable",
                if requires_mcp {
                    "Coordinator requires a connected native agent with Muqun MCP tools"
                } else {
                    "Coordinator agent is not connected"
                },
            ));
        }
    }

    if let Some(asid) = effective_asid.as_deref() {
        let manager = state
            .agent_runtime
            .manager_for_agent(&effective_coder.agent)
            .await
            .ok_or_else(|| {
                api_error(
                    StatusCode::CONFLICT,
                    "coordinator_unavailable",
                    "Coordinator agent is not connected",
                )
            })?;
        let info = manager.sessions().get_session(asid).await.map_err(|_| {
            api_error(
                StatusCode::CONFLICT,
                "coordinator_unavailable",
                "The current agent session is unavailable",
            )
        })?;
        if info.status != crate::agents::AgentSessionStatus::Idle {
            return Err(api_error(
                StatusCode::CONFLICT,
                "coordinator_unavailable",
                "Wait for the current session to become idle",
            ));
        }
        if original_coder_title.is_none() {
            let existing_title = info.title.trim();
            if !existing_title.is_empty()
                && existing_title != asid
                && !existing_title.starts_with("[Shepherd ")
                && !existing_title.starts_with("[MAO ")
            {
                original_coder_title = Some(existing_title.to_string());
            }
        }
    }
    // A briefing given inside an earlier prompt stays in the conversation, so a
    // later run in that session skips it. One given as the session's
    // instruction does not survive: the instruction is dropped when its task
    // ends and replaced by the next task's, so that Lead is briefed every run.
    let briefed_by_instruction = crate::mcp::inject::enabled(&state.config)
        && state
            .agent_runtime
            .manager_for_agent(&effective_coder.agent)
            .await
            .is_some_and(|manager| {
                let agent = manager.agent();
                agent.takes_session_instructions() && !agent.task_sentence_in_prompt()
            });
    let already_briefed = match effective_asid.as_deref() {
        Some(asid) if !briefed_by_instruction => store::session_has_run(&state.db, asid)
            .await
            .unwrap_or(false),
        _ => false,
    };
    let (reserved, fresh) = store::reserve(&state.db, owner.clone(), request.clone())
        .await
        .map_err(internal)?;
    if !fresh {
        let mut request = request;
        if picks_lead {
            take_lead(&mut request, &reserved.request);
        }
        return routed(repeated(&state, reserved, request).await, "run");
    }
    // Resolve linked computers so the Lead Coordinator can start remote sessions / commands across the fleet.
    let mut resolved_mentions = request.mentions.clone();
    let mut online_peer_names: Vec<String> = Vec::new();
    if let Ok(peers) = state.peers.list().await {
        let now = now_ms();
        for peer in peers {
            if request.computer_ids.is_empty()
                && state.peers.reachability(&peer, now) != Some(false)
            {
                online_peer_names.push(format!("{}(machine={})", peer.name, peer.server_id));
            }
            if request
                .computer_ids
                .iter()
                .any(|cid| cid == &peer.server_id || cid == &peer.peer_id || cid == &peer.name)
                && !resolved_mentions
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(&peer.name))
            {
                resolved_mentions.push(peer.name);
            }
        }
    }
    let worker_statuses = super::router::probe_worker_pool(&state, &request).await;
    let body_state = state.clone();
    let (run, _) = write_run(
        &state,
        &reserved.id,
        "started",
        Box::new(move |run: &mut Run| {
            async move {
                let state = body_state;
        if original_coder_title.is_some() {
            run.state.original_coder_title = original_coder_title;
        }
        run.state.route_decision = Some(decision.clone());
        run.state.skip_review = decision.skip_review;
        if let Some((from_spec, to_spec, reason, agent_wide)) = pre_failover {
            mark_candidate_exhausted(&mut run.state.exhausted_candidates, &from_spec, agent_wide);
            run.state.active_coder = Some(to_spec.clone());
            run.state.coder_asid = None;
            run.state.failover_count = 1;
            if let Some(first) = run.state.steps.first_mut() {
                first.title = format!("Coding #1 · {}", to_spec.agent);
                first.asid = None;
            }
            run.state.steps.insert(
                0,
                PipelineStep {
                    kind: "failover".into(),
                    round: 1,
                    title: format!(
                        "Auto-switched Coder: {} → {}",
                        candidate_display(&from_spec),
                        candidate_display(&to_spec)
                    ),
                    detail: concise_excerpt(&reason, 220),
                    status: "warning".into(),
                    asid: None,
                    task_id: None,
                    time_ms: now_ms(),
                },
            );
        } else if switched {
            run.state.active_coder = Some(effective_coder.clone());
            run.state.coder_asid = None;
            if let Some(first) = run.state.steps.first_mut() {
                first.title = format!("Coding #1 · {}", effective_coder.agent);
                first.asid = None;
            }
            run.state.steps.insert(
                0,
                PipelineStep {
                    kind: "route".into(),
                    round: 1,
                    title: format!(
                        "System-1 routed: {} → {}",
                        candidate_display(&primary_coder),
                        candidate_display(&effective_coder)
                    ),
                    detail: concise_excerpt(&decision.reason, 220),
                    status: "completed".into(),
                    asid: None,
                    task_id: None,
                    time_ms: now_ms(),
                },
            );
        }
        let by = Requested {
            forwarding: ForwardingContext::Unknown,
            by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: owner,
            },
            origin: TaskOrigin::Device,
            parent: None,
            name: None,
            server_id: None,
        };
        // `reviewer`, `auto_review` and `max_review_rounds` are kept on the
        // request but no longer choose how the Lead is started.
        let dispatch_goal = run.coding_prompt();
        run.state.worker_statuses = worker_statuses.clone();
        // Deliver a compact Shepherd Lead briefing with the live quota % of the
        // Bot pool and how to talk to a running Bot through `tasks.send`
        // (skipped when an earlier prompt in this session already carries it).
        let extra_pool_inst = if !already_briefed
            && !decision.skip_review
            && (!run.request.agent_pool.is_empty()
                || !run.request.shepherd_pool.is_empty()
                || worker_statuses.len() >= 2
                || !online_peer_names.is_empty())
        {
            let inst = super::router::format_shepherd_lead_instruction(
                &worker_statuses,
                run.effective_reviewer().as_ref(),
                &online_peer_names,
            );
            (!inst.is_empty()).then_some(inst)
        } else {
            None
        };
        let start_auto_approve = request.auto_approve.unwrap_or(true);
        let dispatch_cwd =
            dispatch_cwd_for_machine(&state, &cwd, coder_target_machine.as_deref(), false);
        let mut delegated = state
            .tasks
            .delegate_in_session(
                &state,
                by.clone(),
                DelegateRequest {
                    goal: dispatch_goal.clone(),
                    cwd: dispatch_cwd,
                    agent_id: Some(effective_coder.agent.clone()),
                    model: effective_coder.model.clone(),
                    variant: effective_coder.variant.clone(),
                    client_ref: Some(run.task_ref()),
                    label: None,
                    delivery: Some(Delivery::Session),
                    computer_ids: request.computer_ids.clone(),
                    mode: request.mode.clone(),
                    machine: coder_target_machine,
                    mentions: resolved_mentions.clone(),
                    session_id: None,
                    attachments: request.attachments.clone(),
                },
                effective_asid.as_deref(),
                Some(&request.goal),
                start_auto_approve,
                extra_pool_inst.as_deref(),
            )
            .await;
        if let Err(ref error) = delegated {
            let err_msg = error.to_string();
            if auto_failover
                && (run.state.failover_count as usize) < start_max_failovers
                && is_quota_or_capacity_error(&err_msg)
            {
                mark_candidate_exhausted(&mut run.state.exhausted_candidates, &effective_coder, true);
                if let Some(fallback) = select_fallback_candidate(
                    &state,
                    run.lead_failover_pool(),
                    &run.state.exhausted_candidates,
                    Some(&effective_coder.agent),
                    requires_mcp,
                )
                .await
                {
                    let prev_label = candidate_display(&effective_coder);
                    let next_label = candidate_display(&fallback);
                    run.state.failover_count = run.state.failover_count.saturating_add(1);
                    let fo_num = run.state.failover_count;
                    run.state.active_coder = Some(fallback.clone());
                    run.state.coder_asid = None;
                    run.state.steps.insert(
                        run.state.steps.len().saturating_sub(1),
                        PipelineStep {
                            kind: "failover".into(),
                            round: 1,
                            title: format!("Auto-switched Coder: {prev_label} → {next_label}"),
                            detail: concise_excerpt(&err_msg, 220),
                            status: "warning".into(),
                            asid: None,
                            task_id: None,
                            time_ms: now_ms(),
                        },
                    );
                    if let Some(last) = run.state.steps.last_mut() {
                        if last.kind == "coding" {
                            last.title = format!("Coding #1 · {}", fallback.agent);
                            last.asid = None;
                        }
                    }
                    effective_coder = fallback;
                    let fo_machine = effective_coder
                        .machine
                        .clone()
                        .or_else(|| request.machine.clone());
                    let fo_cwd = dispatch_cwd_for_machine(&state, &cwd, fo_machine.as_deref(), false);
                    delegated = state
                        .tasks
                        .delegate_in_session(
                            &state,
                            by,
                            DelegateRequest {
                                goal: dispatch_goal,
                                cwd: fo_cwd,
                                agent_id: Some(effective_coder.agent.clone()),
                                model: effective_coder.model.clone(),
                                variant: effective_coder.variant.clone(),
                                client_ref: Some(format!("{}:failover:{fo_num}", run.task_ref())),
                                label: None,
                                delivery: Some(Delivery::Session),
                                computer_ids: request.computer_ids,
                                mode: request.mode,
                                machine: fo_machine,
                                mentions: resolved_mentions,
                                session_id: None,
                                attachments: request.attachments,
                            },
                            None,
                            Some(&request.goal),
                            start_auto_approve,
                            extra_pool_inst.as_deref(),
                        )
                        .await;
                }
            }
        }
        match &delegated {
            Ok(task) => {
                run.task_id = Some(task.task_id.clone());
                if let Ok(rev) =
                    store::set_task_id(&state.db, run.id.clone(), task.task_id.clone()).await
                {
                    run.rev = rev;
                }
                if let Some((_, asid)) = agent_asid(&task.binding) {
                    run.state.coder_asid = Some(asid.clone());
                    if let Some(coding_step) = run
                        .state
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|s| s.kind == "coding")
                    {
                        coding_step.asid = Some(asid);
                    }
                }
                if let Some(coding_step) = run
                    .state
                    .steps
                    .iter_mut()
                    .rev()
                    .find(|s| s.kind == "coding")
                {
                    coding_step.task_id = Some(task.task_id.clone());
                }
            }
            Err(error) => {
                // Persisted reservation is deliberately not removed: a failed reply
                // cannot establish that no side effect happened in the agent runtime.
                tracing::warn!(run_id = %run.id, %error, "coordinator dispatch did not acknowledge success");
            }
        }
        Ok(())
            }
            .boxed()
        }),
    )
    .await?;
    routed(view(&state, &run.id).await, "run")
}

/// A repeat of a start whose Lead the gateway picked names the Lead it
/// picked then, whatever the pool says now.
fn take_lead(request: &mut Start, stored: &Start) {
    request.coordinator = stored.coordinator.clone();
    request.model = stored.model.clone();
    request.variant = stored.variant.clone();
    request.machine = stored.machine.clone();
}

/// The Lead of a start that names none. In an existing session it is that
/// session's agent and model, as the person chose them (a Lead out of quota
/// is replaced from the pool further on, as for a named one). Otherwise it
/// is the first entry of the Shepherd pool that is connected, has the Muqun
/// tools and has quota left.
async fn pick_lead(state: &AppState, request: &Start) -> Option<ReviewerSpec> {
    if let Some(asid) = request.asid.as_deref() {
        if let Some(manager) = state.agent_runtime.manager_for_session(asid).await {
            let model = match manager.sessions().get_session(asid).await {
                Ok(info) => info.model,
                Err(_) => None,
            };
            return Some(ReviewerSpec {
                agent: manager.agent().kind().to_string(),
                model: model.as_ref().map(|model| {
                    if model.provider_id.is_empty() {
                        model.model_id.clone()
                    } else {
                        format!("{}/{}", model.provider_id, model.model_id)
                    }
                }),
                variant: model.and_then(|model| model.variant),
                machine: None,
            });
        }
    }
    for spec in &request.shepherd_pool {
        if check_candidate_quota(state, spec, true).await.is_ok() {
            return Some(spec.clone());
        }
    }
    None
}
