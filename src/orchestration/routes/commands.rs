//! Run commands: pause, resume and the per-item retry and skip. Each turns
//! its body into a kernel `Input`; the kernel decides, commits and answers.
//! A repeated `client_ref` answers the first result and does nothing twice.
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use super::{internal, observe, run_not_found};
use crate::orchestration::kernel::{
    self,
    types::{Hold, Input, PauseMode},
    KernelError,
};
use crate::orchestration::{store, ReviewerSpec, Run};
use crate::{api_error, require_device, ApiResult, AppState};

#[derive(Deserialize, Default)]
struct PauseBody {
    #[serde(default)]
    mode: Option<PauseMode>,
    #[serde(default)]
    client_ref: Option<String>,
}

#[derive(Deserialize, Default)]
struct ResumeBody {
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    agent: Option<ReviewerSpec>,
    #[serde(default)]
    client_ref: Option<String>,
}

#[derive(Deserialize, Default)]
struct RetryBody {
    #[serde(default)]
    agent: Option<ReviewerSpec>,
    #[serde(default)]
    client_ref: Option<String>,
}

#[derive(Deserialize, Default)]
struct SkipBody {
    #[serde(default)]
    client_ref: Option<String>,
}

fn invalid(message: &str) -> (StatusCode, Json<Value>) {
    api_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// A JSON body; an empty one is the default.
fn body<T: DeserializeOwned + Default>(bytes: &Bytes) -> ApiResult<T> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).map_err(|_| invalid("The request body is not valid"))
}

/// A device's `client_ref`. The kernel's own references are refused, so a
/// device can never take the place of an action's outcome.
fn client_ref(value: Option<String>) -> ApiResult<Option<String>> {
    let value = value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    if value
        .as_deref()
        .is_some_and(|s| s.starts_with(kernel::store::RESERVED_REF))
    {
        return Err(invalid("client_ref may not start with action:"));
    }
    Ok(value)
}

async fn read_run(state: &AppState, id: &str) -> ApiResult<Run> {
    store::read(&state.db, id.to_owned())
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)
}

/// One fingerprint over every repository of the run's workspace, or `None`
/// when it has none.
async fn workspace_fingerprint(run: &Run) -> Option<String> {
    use sha2::{Digest, Sha256};
    let (cwd, goal) = (run.request.cwd.clone(), run.request.goal.clone());
    let prints = tokio::task::spawn_blocking(move || {
        crate::orchestration::capture_worktree_fingerprints(&cwd, &goal)
    })
    .await
    .ok()?;
    if prints.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    for (repo, print) in &prints {
        hasher.update(repo.as_bytes());
        hasher.update(b"\0");
        hasher.update(print.as_bytes());
        hasher.update(b"\n");
    }
    Some(
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// Submit `input` and answer the run view, or the C4 refusal.
async fn command(
    state: &AppState,
    id: &str,
    input: Input,
    client_ref: Option<String>,
) -> ApiResult<Json<Value>> {
    match kernel::submit(state, id, input, client_ref).await {
        Ok(submitted) => Ok(Json(observe(state, &submitted.run).await)),
        Err(KernelError::Refused(code)) => {
            let run = read_run(state, id).await?;
            let view = observe(state, &run).await;
            Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "code": code,
                    "error": {"code": code, "message": "This action is not available for the run now"},
                    "run": view,
                })),
            ))
        }
        Err(KernelError::NotFound) => Err(run_not_found()),
        Err(KernelError::Unavailable) => Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "orchestration_busy",
            "The run did not take the command in time; read it again",
        )),
        Err(KernelError::Store(error)) => Err(internal(error)),
    }
}

/// `POST /api/orchestrations/{id}/pause`
pub(super) async fn pause(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let request: PauseBody = body(&bytes)?;
    let mode = request
        .mode
        .ok_or_else(|| invalid("mode is after_turn or freeze"))?;
    let run = read_run(&state, &id).await?;
    let fingerprint = workspace_fingerprint(&run).await;
    let input = Input::Pause { mode, fingerprint };
    command(&state, &id, input, client_ref(request.client_ref)?).await
}

/// `POST /api/orchestrations/{id}/resume`
pub(super) async fn resume(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let request: ResumeBody = body(&bytes)?;
    let run = read_run(&state, &id).await?;
    let workspace_changed = match &run.state.hold {
        Hold::Paused {
            fingerprint: Some(then),
            ..
        } => workspace_fingerprint(&run).await.as_deref() != Some(then.as_str()),
        _ => false,
    };
    let input = Input::Resume {
        note: request.note.filter(|note| !note.trim().is_empty()),
        agent: request.agent,
        workspace_changed,
    };
    command(&state, &id, input, client_ref(request.client_ref)?).await
}

/// `POST /api/orchestrations/{id}/items/{task_id}/retry`
pub(super) async fn retry_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, task_id)): Path<(String, String)>,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let request: RetryBody = body(&bytes)?;
    let input = Input::RetryItem {
        task_id,
        agent: request.agent,
    };
    command(&state, &id, input, client_ref(request.client_ref)?).await
}

/// `POST /api/orchestrations/{id}/items/{task_id}/skip`
pub(super) async fn skip_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, task_id)): Path<(String, String)>,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let request: SkipBody = body(&bytes)?;
    command(
        &state,
        &id,
        Input::SkipItem { task_id },
        client_ref(request.client_ref)?,
    )
    .await
}
