//! A new requirement for a running run, and the per-session orchestration
//! switch. Until intake lands they answer `501 not_implemented`.
use axum::{extract::State, http::HeaderMap, http::StatusCode, Json};
use serde_json::Value;

use crate::{api_error, require_device, ApiResult, AppState};

fn not_implemented() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::NOT_IMPLEMENTED,
        "not_implemented",
        "This orchestration route is not available yet",
    )
}

/// `POST /api/orchestrations/{id}/requirement`
pub(super) async fn requirement(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(not_implemented())
}

/// `GET /api/orchestrations/sessions/{asid}`
pub(super) async fn read_session_switch(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(not_implemented())
}

/// `PUT /api/orchestrations/sessions/{asid}`
pub(super) async fn write_session_switch(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(not_implemented())
}
