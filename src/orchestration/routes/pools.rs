use super::{internal, run_not_found, store};
use crate::orchestration::pools::{self, Patch, Pools};
use crate::{api_error, require_device, ApiResult, AppState};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};

pub(super) async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Pools>> {
    require_device(&state, &headers)?;
    let run = store::read(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    Ok(Json(pools::read(&state.db, &run).await.map_err(internal)?))
}

pub(super) async fn write(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Patch>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<(StatusCode, Json<Pools>)> {
    require_device(&state, &headers)?;
    let patch = match body {
        Ok(Json(patch)) if patch.valid() => patch,
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Supply a revision and valid model pools",
            ))
        }
    };
    let run = store::read(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    let changed = pools::write(&state.db, &run, patch)
        .await
        .map_err(internal)?;
    if changed {
        let _ =
            crate::orchestration::kernel::store::expedite_delayed_picks(&state.db, Some(&run.id))
                .await;
        state.orchestration_kernel.wake();
    }
    Ok((
        if changed {
            StatusCode::OK
        } else {
            StatusCode::CONFLICT
        },
        Json(pools::read(&state.db, &run).await.map_err(internal)?),
    ))
}
