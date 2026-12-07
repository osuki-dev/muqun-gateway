//! Run commands: pause, resume and the per-item retry and skip. Until the
//! kernel lands they answer `501 not_implemented`.
use axum::{extract::State, http::HeaderMap, http::StatusCode, Json};
use serde_json::Value;

use crate::{api_error, require_device, ApiResult, AppState};

fn not_implemented() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::NOT_IMPLEMENTED,
        "not_implemented",
        "This orchestration command is not available yet",
    )
}

/// `POST /api/orchestrations/{id}/pause`
pub(super) async fn pause(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(not_implemented())
}

/// `POST /api/orchestrations/{id}/resume`
pub(super) async fn resume(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(not_implemented())
}

/// `POST /api/orchestrations/{id}/items/{task_id}/retry`
pub(super) async fn retry_item(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(not_implemented())
}

/// `POST /api/orchestrations/{id}/items/{task_id}/skip`
pub(super) async fn skip_item(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(not_implemented())
}
