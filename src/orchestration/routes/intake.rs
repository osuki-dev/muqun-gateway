//! A new requirement for a running run, and the per-session orchestration
//! switch.
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{internal, run_not_found, view};
use crate::orchestration::kernel::{self, types::Input, KernelError};
use crate::orchestration::{settings, store, Run};
use crate::tasks::service::{valid_goal, valid_name};
use crate::{api_error, require_device, ApiResult, AppState};

/// The largest requirement, as the largest goal of a start.
const MAX_TEXT_BYTES: usize = 24 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RequirementBody {
    text: String,
    #[serde(default)]
    client_ref: Option<String>,
}

/// `POST /api/orchestrations/{id}/requirement`
pub(super) async fn requirement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<RequirementBody>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let body = match body {
        Ok(Json(body))
            if valid_requirement(&body.text)
                && body
                    .client_ref
                    .as_deref()
                    .is_none_or(|r| valid_name(r) && !kernel::store::is_reserved_ref(r)) =>
        {
            body
        }
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Supply the requirement text; maximum is 24 KiB",
            ))
        }
    };
    let run = store::read(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    submit_requirement(&state, &run, body.text, body.client_ref).await
}

pub(super) fn valid_requirement(text: &str) -> bool {
    valid_goal(text) && text.len() <= MAX_TEXT_BYTES
}

/// Hand `text` to the run's kernel as a requirement and answer the run view.
/// The kernel keeps `client_ref`, so a repeat records nothing twice.
pub(super) async fn submit_requirement(
    state: &AppState,
    run: &Run,
    text: String,
    client_ref: Option<String>,
) -> ApiResult<Json<Value>> {
    let lead_busy = lead_busy(state, run).await;
    match kernel::submit(
        state,
        &run.id,
        Input::Requirement { text, lead_busy },
        client_ref,
    )
    .await
    {
        Ok(run) => view(state, &run.id).await,
        Err(KernelError::NotFound) => Err(run_not_found()),
        Err(KernelError::Refused(code)) => {
            let Json(run) = view(state, &run.id).await?;
            let (status, Json(mut answer)) = api_error(
                StatusCode::CONFLICT,
                code,
                "This action is not available for the run now",
            );
            answer["code"] = json!(code);
            answer["run"] = run;
            Err((status, Json(answer)))
        }
        Err(KernelError::Unavailable) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "The run could not take the requirement now; try again",
        )),
        Err(KernelError::Store(error)) => Err(internal(error)),
    }
}

/// Whether the Lead is in a turn now, so a requirement steers it: its task
/// is working (whichever attempt's session runs it), or its session says it
/// is busy. Unknown counts as idle.
async fn lead_busy(state: &AppState, run: &Run) -> bool {
    let lead = run
        .state
        .lead_task_id
        .clone()
        .or_else(|| run.task_id.clone());
    if let Some(lead) = lead {
        let task = state
            .tasks
            .task(&crate::tasks::domain::TaskId(lead))
            .await
            .ok()
            .flatten();
        if task.is_some_and(|task| {
            matches!(
                task.state,
                crate::tasks::domain::TaskState::Queued
                    | crate::tasks::domain::TaskState::Dispatching
                    | crate::tasks::domain::TaskState::Working
            )
        }) {
            return true;
        }
    }
    let Some(asid) = run.state.coder_asid.as_deref() else {
        return false;
    };
    let Some(manager) = state
        .agent_runtime
        .manager_for_agent(&run.effective_coder().agent)
        .await
    else {
        return false;
    };
    manager
        .sessions()
        .get_session(asid)
        .await
        .is_ok_and(|info| info.status != crate::agents::AgentSessionStatus::Idle)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SwitchBody {
    enabled: bool,
}

/// The agent that owns session `asid`, as the start route finds the Lead of
/// a session (`manager_for_session`): a session id is only unique within its
/// agent, and the route does not name one.
async fn session_owner(state: &AppState, asid: &str) -> Option<String> {
    let manager = state.agent_runtime.manager_for_session(asid).await?;
    Some(manager.agent().kind().to_owned())
}

/// No connected agent owns the session, so its switch cannot be told.
fn session_not_found() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::NOT_FOUND,
        "session_not_found",
        "No connected agent owns this session",
    )
}

fn invalid_session() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Supply a session id and enabled",
    )
}

/// `GET /api/orchestrations/sessions/{asid}`: `enabled` is `null` when no
/// device has set the switch of that session.
pub(super) async fn read_session_switch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(asid): Path<String>,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    if !valid_name(&asid) {
        return Err(invalid_session());
    }
    let agent = session_owner(&state, &asid)
        .await
        .ok_or_else(session_not_found)?;
    let enabled = settings::session_switch(&state.db, &agent, &asid)
        .await
        .map_err(internal)?;
    Ok(Json(json!({"asid": asid, "enabled": enabled})))
}

/// `PUT /api/orchestrations/sessions/{asid}`
pub(super) async fn write_session_switch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(asid): Path<String>,
    body: Result<Json<SwitchBody>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<Value>> {
    let caller = require_device(&state, &headers)?;
    let Ok(Json(SwitchBody { enabled })) = body else {
        return Err(invalid_session());
    };
    if !valid_name(&asid) {
        return Err(invalid_session());
    }
    let agent = session_owner(&state, &asid)
        .await
        .ok_or_else(session_not_found)?;
    let changed = settings::set_session_switch(&state.db, &agent, &asid, enabled, &caller)
        .await
        .map_err(internal)?;
    if changed {
        let _ = state.orchestration_events.send(
            crate::orchestration::events::OrchestrationEvent::SessionSwitch {
                asid: asid.clone(),
                enabled,
            },
        );
    }
    Ok(Json(json!({"asid": asid, "enabled": enabled})))
}
