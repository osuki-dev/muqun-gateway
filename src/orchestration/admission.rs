//! Admission of a new delegation into a run: the run's pools fill in the
//! agent, and an agent outside them is refused.
#![allow(dead_code)]

use super::kernel::types::WorkSpec;
use super::{attention, candidate_key, store, ReviewerSpec, Run};
use crate::mcp::run_tokens::RunCaller;
use crate::AppState;

/// Admit a delegation: the run it belongs to (`None` when it belongs to
/// none), or why it is refused. Until the `mcp-tools` track it does what
/// [`apply_worker_pool_defaults`] does and attributes no run.
pub(crate) async fn admit_delegation(
    state: &AppState,
    _caller: Option<&RunCaller>,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
    request: &mut crate::tasks::service::DelegateRequest,
    _spec: &WorkSpec,
    remote: bool,
) -> Result<Option<String>, String> {
    apply_worker_pool_defaults(&state.db, caller_asid, parent_task_id, request, remote).await?;
    Ok(None)
}

fn model_id_matches(configured: &str, requested: &str) -> bool {
    let cfg = configured.trim().to_ascii_lowercase();
    let req = requested.trim().to_ascii_lowercase();
    if cfg.is_empty() || req.is_empty() {
        return false;
    }
    if cfg == req {
        return true;
    }
    let cfg_bare = cfg.rsplit_once('/').map_or(cfg.as_str(), |(_, b)| b);
    let req_bare = req.rsplit_once('/').map_or(req.as_str(), |(_, b)| b);
    cfg_bare == req_bare
}

fn normalized_opt(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

fn normalized_machine(val: Option<&str>) -> Option<&str> {
    normalized_opt(val).filter(|m| !m.eq_ignore_ascii_case("self"))
}

fn find_matching_spec<'a>(
    specs: &[&'a ReviewerSpec],
    agent: Option<&str>,
    req_model: &str,
) -> Option<&'a ReviewerSpec> {
    let agent_ok = |s: &&ReviewerSpec| match agent {
        Some(a) => s.agent.eq_ignore_ascii_case(a),
        None => true,
    };
    // Exact match wins so an explicit qualified provider in the pool stays pinned.
    specs
        .iter()
        .copied()
        .find(|s| {
            agent_ok(s)
                && normalized_opt(s.model.as_deref())
                    .is_some_and(|m| m.eq_ignore_ascii_case(req_model))
        })
        .or_else(|| {
            // Bare or differently-prefixed model matching a configured pool entry
            // (e.g. `deepseek-v4.1-flash` or `deepseek/deepseek-v4.1-flash` ->
            // `opencode-go/deepseek-v4.1-flash`) canonicalizes to the pool's provider.
            specs.iter().copied().find(|s| {
                agent_ok(s)
                    && normalized_opt(s.model.as_deref())
                        .is_some_and(|m| model_id_matches(m, req_model))
            })
        })
}

fn apply_worker_pool_defaults_from_run(
    run: &Run,
    request: &mut crate::tasks::service::DelegateRequest,
    remote: bool,
) {
    let req_machine = normalized_machine(request.machine.as_deref());
    let machine_matches = |spec: &ReviewerSpec| -> bool {
        match (
            remote,
            req_machine,
            normalized_machine(spec.machine.as_deref()),
        ) {
            (false, _, None) => true,
            (false, _, Some(_)) => false,
            (true, Some(req_m), Some(spec_m)) => req_m.eq_ignore_ascii_case(spec_m),
            (true, _, None) => normalized_opt(request.agent_id.as_deref()).is_some(),
            (true, None, Some(_)) => false,
        }
    };

    let mut worker_specs: Vec<&ReviewerSpec> = Vec::new();
    for status in &run.state.worker_statuses {
        if status.health == "healthy" && machine_matches(&status.spec) {
            worker_specs.push(&status.spec);
        }
    }
    for spec in &run.request.agent_pool {
        if machine_matches(spec)
            && !worker_specs
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(spec))
        {
            worker_specs.push(spec);
        }
    }

    let mut fallback_specs: Vec<&ReviewerSpec> = worker_specs.clone();
    for spec in &run.request.shepherd_pool {
        if machine_matches(spec)
            && !fallback_specs
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(spec))
        {
            fallback_specs.push(spec);
        }
    }
    if let Some(ref rev) = run.request.reviewer {
        if machine_matches(rev)
            && !fallback_specs
                .iter()
                .any(|existing| candidate_key(existing) == candidate_key(rev))
        {
            fallback_specs.push(rev);
        }
    }

    if normalized_opt(request.model.as_deref()).is_none() {
        request.model = None;
    }
    if normalized_opt(request.variant.as_deref()).is_none() {
        request.variant = None;
    }

    match normalized_opt(request.agent_id.as_deref()).map(str::to_owned) {
        None if !remote => {
            if let Some(req_model) = request.model.as_deref().map(str::trim).map(str::to_owned) {
                if let Some(spec) = find_matching_spec(&worker_specs, None, &req_model) {
                    request.agent_id = Some(spec.agent.clone());
                    if normalized_opt(spec.model.as_deref()).is_some() {
                        request.model = spec.model.clone();
                    }
                    if request.variant.is_none() {
                        request.variant = spec.variant.clone();
                    }
                    return;
                }
            }
            if let Some(spec) = worker_specs.first() {
                request.agent_id = Some(spec.agent.clone());
                if request.model.is_none() {
                    request.model = spec.model.clone();
                }
                if request.variant.is_none() {
                    request.variant = spec.variant.clone();
                }
            }
        }
        Some(agent_owned) => {
            if let Some(req_model) = request.model.as_deref().map(str::trim).map(str::to_owned) {
                if let Some(spec) =
                    find_matching_spec(&fallback_specs, Some(&agent_owned), &req_model)
                {
                    if normalized_opt(spec.model.as_deref()).is_some() {
                        request.model = spec.model.clone();
                    }
                    if request.variant.is_none() {
                        request.variant = spec.variant.clone();
                    }
                }
            } else if let Some(spec) = fallback_specs
                .iter()
                .find(|s| s.agent.eq_ignore_ascii_case(&agent_owned))
            {
                request.model = spec.model.clone();
                if request.variant.is_none() {
                    request.variant = spec.variant.clone();
                }
            }
        }
        _ => {}
    }
}

/// Why the running `run` refuses a new delegation to `request.agent_id`: a
/// run with a worker pool hands work only to agents in its `agent_pool`,
/// `shepherd_pool` or `reviewer` (agent id, any case, any machine). `None`
/// when no agent is named, the pool is empty, or the run has finished.
fn pool_refusal(run: &Run, request: &crate::tasks::service::DelegateRequest) -> Option<String> {
    let named = normalized_opt(request.agent_id.as_deref())?;
    if run.request.agent_pool.is_empty() || attention::finished(run) {
        return None;
    }
    let mut allowed: Vec<&str> = Vec::new();
    for spec in run
        .request
        .agent_pool
        .iter()
        .chain(&run.request.shepherd_pool)
        .chain(run.request.reviewer.as_ref())
    {
        let agent = spec.agent.trim();
        if !agent.is_empty() && !allowed.iter().any(|a| a.eq_ignore_ascii_case(agent)) {
            allowed.push(agent);
        }
    }
    if allowed.iter().any(|a| a.eq_ignore_ascii_case(named)) {
        return None;
    }
    Some(format!(
        "agent `{named}` is not in this run's pools; delegate to one of: {}",
        allowed.join(", ")
    ))
}

/// The caller's run fills in a new delegation's worker from its pools, or
/// refuses it when it names an agent outside them (`pool_refusal`).
pub(crate) async fn apply_worker_pool_defaults(
    db: &crate::platform::store::sqlite::SqliteStore,
    caller_asid: Option<&str>,
    parent_task_id: Option<&str>,
    request: &mut crate::tasks::service::DelegateRequest,
    remote: bool,
) -> Result<(), String> {
    if let Ok(Some(run)) = store::latest_for_caller(db, caller_asid, parent_task_id).await {
        if let Some(refusal) = pool_refusal(&run, request) {
            return Err(refusal);
        }
        apply_worker_pool_defaults_from_run(&run, request, remote);
    }
    Ok(())
}

#[cfg(test)]
mod worker_pool_defaults_tests {
    use super::*;
    use crate::orchestration::{RunState, Start};

    fn test_run_with_opencode_pool() -> Run {
        let req = Start {
            client_ref: "ref-1".into(),
            goal: "Implement feature".into(),
            cwd: "/work".into(),
            coordinator: "codex".into(),
            model: Some("openai/gpt-6.2-sol".into()),
            variant: Some("xhigh".into()),
            asid: None,
            attachments: Vec::new(),
            mode: None,
            reviewer: None,
            max_review_rounds: None,
            computer_ids: Vec::new(),
            mentions: Vec::new(),
            machine: None,
            auto_approve: Some(true),
            shepherd_pool: Vec::new(),
            agent_pool: vec![
                ReviewerSpec {
                    agent: "codex".into(),
                    model: Some("openai/gpt-6.2-sol".into()),
                    variant: Some("xhigh".into()),
                    machine: Some("self".into()),
                },
                ReviewerSpec {
                    agent: "opencode".into(),
                    model: Some("opencode-go/deepseek-v4.1-flash".into()),
                    variant: Some("max".into()),
                    machine: None,
                },
            ],
            auto_failover: None,
            auto_review: Some(false),
        };
        let state = RunState::for_request(&req);
        Run {
            id: "run-1".into(),
            owner: "owner".into(),
            request: req,
            created_ms: 1,
            task_id: None,
            state,
            rev: 0,
        }
    }

    #[test]
    fn canonicalizes_bare_and_vendor_prefixed_opencode_models_to_worker_pool_provider() {
        let run = test_run_with_opencode_pool();

        // Bare model with explicit variant still pins configured `opencode-go` provider.
        let mut bare_with_variant = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            agent_id: Some("opencode".into()),
            model: Some("deepseek-v4.1-flash".into()),
            variant: Some("high".into()),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut bare_with_variant, false);
        assert_eq!(
            bare_with_variant.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert_eq!(bare_with_variant.variant.as_deref(), Some("high"));

        // Vendor-prefixed OpenRouter-style id canonicalizes to configured `opencode-go` + variant.
        let mut vendor_prefixed = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            agent_id: Some("opencode".into()),
            model: Some("deepseek/deepseek-v4.1-flash".into()),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut vendor_prefixed, false);
        assert_eq!(
            vendor_prefixed.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert_eq!(vendor_prefixed.variant.as_deref(), Some("max"));

        // Blank model string behaves like None and inherits Worker Pool model & variant.
        let mut blank_model = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            agent_id: Some("opencode".into()),
            model: Some("   ".into()),
            variant: Some("".into()),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut blank_model, false);
        assert_eq!(
            blank_model.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert_eq!(blank_model.variant.as_deref(), Some("max"));

        // Local spec with machine="self" still matches local delegation.
        let mut local_default = crate::tasks::service::DelegateRequest {
            goal: "Subtask".into(),
            ..Default::default()
        };
        apply_worker_pool_defaults_from_run(&run, &mut local_default, false);
        assert_eq!(local_default.agent_id.as_deref(), Some("codex"));
        assert_eq!(local_default.model.as_deref(), Some("openai/gpt-6.2-sol"));
        assert_eq!(local_default.variant.as_deref(), Some("xhigh"));
    }
}
