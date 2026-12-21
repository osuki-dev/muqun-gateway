//! `/api/orchestrations/bots`: the named Bots any paired device may read and
//! change, and no other gateway may. A refused body leaves the store and the
//! revisions as they were; each stored change is announced once on the
//! orchestration subscription. Role text is never logged.

use axum::{
    body::Bytes,
    extract::{rejection::JsonRejection, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
    Json, Router,
};
use serde_json::{json, Value};

use super::internal;
use crate::orchestration::bots::{
    normalize_new, normalize_patch, store, store::Wrote, Bot, BotPatch, BotsChange, DeleteBody,
    Invalid, NewBot,
};
use crate::orchestration::events::OrchestrationEvent;
use crate::{api_error, require_device, ApiResult, AppState};

pub(super) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/orchestrations/bots", get(list).post(create))
        .route("/api/orchestrations/bots/{id}", put(update))
        .route("/api/orchestrations/bots/{id}/delete", post(delete))
        .route("/api/orchestrations/bots/{id}/open", post(open_home))
        .route("/api/orchestrations/bots/{id}/dispatch", post(dispatch))
}

type Answer = (StatusCode, Json<Value>);

fn invalid_request() -> Answer {
    api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "A Bot has a name, a role, a model and fallback models, and nothing else",
    )
}

fn invalid(rule: Invalid) -> Answer {
    api_error(StatusCode::BAD_REQUEST, rule.code(), rule.message())
}

fn not_found() -> Answer {
    api_error(StatusCode::NOT_FOUND, "bot_not_found", "No such Bot")
}

/// `409 name_taken` with the Bot that holds the name.
fn name_taken(holder: &Bot) -> Answer {
    let (status, Json(mut body)) = api_error(
        StatusCode::CONFLICT,
        "name_taken",
        "Another Bot already has this name",
    );
    body["bot"] = json!(holder);
    (status, Json(body))
}

fn publish(state: &AppState, change: BotsChange) {
    let _ = state
        .orchestration_events
        .send(OrchestrationEvent::Bots(change));
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let bots = store::list(&state.db).await.map_err(internal)?;
    Ok(Json(json!({ "bots": bots })))
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<NewBot>, JsonRejection>,
) -> ApiResult<Answer> {
    let caller = require_device(&state, &headers)?;
    let Ok(Json(new)) = body else {
        return Err(invalid_request());
    };
    let new = normalize_new(new).map_err(invalid)?;
    match store::create(&state.db, new, &caller)
        .await
        .map_err(internal)?
    {
        Wrote::Created(bot) => {
            publish(&state, BotsChange::Upsert(Box::new(bot.clone())));
            Ok((StatusCode::CREATED, Json(json!(bot))))
        }
        Wrote::NameTaken(holder) => Err(name_taken(&holder)),
        Wrote::TooMany => Err(api_error(
            StatusCode::CONFLICT,
            "too_many_bots",
            "A gateway keeps at most 32 Bots",
        )),
        other => Err(internal(format!(
            "unexpected answer to a create: {}",
            kind(&other)
        ))),
    }
}

async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<BotPatch>, JsonRejection>,
) -> ApiResult<Answer> {
    let caller = require_device(&state, &headers)?;
    let Ok(Json(patch)) = body else {
        return Err(invalid_request());
    };
    let patch = normalize_patch(patch).map_err(invalid)?;
    match store::update(&state.db, &id, patch, &caller)
        .await
        .map_err(internal)?
    {
        Wrote::Changed(bot) => {
            crate::orchestration::bots::runtime::sync_renamed_bot(&state, &bot).await;
            publish(&state, BotsChange::Upsert(Box::new(bot.clone())));
            Ok((StatusCode::OK, Json(json!(bot))))
        }
        Wrote::Unchanged(bot) => Ok((StatusCode::OK, Json(json!(bot)))),
        // The bare stored Bot, as a stale `PUT …/settings` answers.
        Wrote::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!(stored)))),
        Wrote::NameTaken(holder) => Err(name_taken(&holder)),
        Wrote::NotFound => Err(not_found()),
        other => Err(internal(format!(
            "unexpected answer to an update: {}",
            kind(&other)
        ))),
    }
}

/// The body may be empty or `{}`.
async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Answer> {
    require_device(&state, &headers)?;
    let body: DeleteBody = if body.iter().all(u8::is_ascii_whitespace) {
        DeleteBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| invalid_request())?
    };
    match store::delete(&state.db, &id, body.base_rev)
        .await
        .map_err(internal)?
    {
        Wrote::Deleted(bot) => {
            publish(
                &state,
                BotsChange::Deleted {
                    id: bot.id.clone(),
                    rev: bot.rev,
                },
            );
            Ok((
                StatusCode::OK,
                Json(json!({"deleted": bot.id, "rev": bot.rev})),
            ))
        }
        Wrote::Conflict(stored) => Ok((StatusCode::CONFLICT, Json(json!(stored)))),
        Wrote::NotFound => Err(not_found()),
        other => Err(internal(format!(
            "unexpected answer to a delete: {}",
            kind(&other)
        ))),
    }
}

async fn open_home(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let is_local_desktop = crate::platform::local_client::caller(&headers).is_some();
    let parsed: crate::orchestration::bots::runtime::OpenBotBody =
        if body.iter().all(u8::is_ascii_whitespace) {
            Default::default()
        } else {
            serde_json::from_slice(&body).map_err(|_| invalid_request())?
        };
    crate::orchestration::bots::runtime::open_bot(&state, is_local_desktop, &id, parsed).await
}

async fn dispatch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<crate::orchestration::bots::runtime::DispatchBotBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let caller = crate::platform::http::require_device_or_peer(&state, &headers)?;
    if caller.kind == crate::connectivity::authority::DeviceKind::Gateway {
        return Err(crate::platform::http::peer_forbidden());
    }
    let is_local_desktop = crate::platform::local_client::caller(&headers).is_some();
    let Ok(Json(parsed)) = body else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Supply goal and optional source_asid, cwd, attachments, computer_ids, client_ref",
        ));
    };
    crate::orchestration::bots::runtime::dispatch_bot(&state, caller, is_local_desktop, &id, parsed)
        .await
}

/// The name of an answer, never its Bot (whose role is not logged).
fn kind(wrote: &Wrote) -> &'static str {
    match wrote {
        Wrote::Created(_) => "created",
        Wrote::Changed(_) => "changed",
        Wrote::Unchanged(_) => "unchanged",
        Wrote::Deleted(_) => "deleted",
        Wrote::Conflict(_) => "conflict",
        Wrote::NameTaken(_) => "name_taken",
        Wrote::NotFound => "not_found",
        Wrote::TooMany => "too_many",
    }
}
