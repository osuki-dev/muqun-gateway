//! MCP session discovery and direct messaging (`sessions.list`, `sessions.read`,
//! `sessions.send`) across this computer and linked fleet peers.
//!
//! Security boundaries:
//! - Exposed only to `ToolScope::All` callers (Leads and local owner sessions),
//!   never to `ToolScope::Bot` or peer-isolated `ToolScope::TaskSession`.
//! - Remote calls (`machine`) enforce `requested_for_forwarding` +
//!   `allow_forwarding` (strict one-hop limit) on the caller and
//!   `require_device_or_peer` + `accepts_delegations()` on the receiving peer.
//! - Sessions isolated for remote peer delegations (`task_restricted_sessions`
//!   with `reason = 'remote'` or `session_tokens::scoped_session`) cannot be
//!   read or messaged through these endpoints.

use std::sync::Arc;

use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
use reqwest::Method;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agents::domain::{
    AgentSessionId, AgentSessionInfo, AgentSessionStatus, MessageOrigin, SessionQuery, TimelineItem,
};
use crate::agents::manager::AgentManager;
use crate::agents::ports::mirror::SessionMirrorPort as _;
use crate::connectivity::authority::DeviceKind;
use crate::fleet::peer_client::{PeerClient, PeerError};
use crate::fleet::peers::Peer;
use crate::{api_error, ApiResult, AppState};

pub(crate) const CAPABILITY: &str = "mcp_sessions_v1";

const DEFAULT_LIST_LIMIT: usize = 30;
const MAX_LIST_LIMIT: usize = 100;
const DEFAULT_READ_LIMIT: usize = 20;
const MAX_READ_LIMIT: usize = 50;
const MAX_SEND_MESSAGE_BYTES: usize = 32 * 1024;
const TIMELINE_FETCH_ITEMS: usize = 80;

#[derive(Debug, Clone)]
pub(crate) struct SessionToolError {
    pub status: axum::http::StatusCode,
    pub code: String,
    pub message: String,
}

impl SessionToolError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::BAD_REQUEST,
            code: "invalid_request".into(),
            message: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::NOT_FOUND,
            code: "session_not_found".into(),
            message: msg.into(),
        }
    }

    pub fn forbidden(code: &str, msg: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::FORBIDDEN,
            code: code.into(),
            message: msg.into(),
        }
    }

    pub fn unavailable(code: &str, msg: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
            code: code.into(),
            message: msg.into(),
        }
    }

    fn into_http(self) -> (axum::http::StatusCode, Json<Value>) {
        api_error(self.status, &self.code, &self.message)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ListSessionsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReadSessionRequest {
    pub asid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SendSessionRequest {
    pub asid: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MoveSessionRequest {
    pub asid: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/mcp/sessions/list", post(list_route))
        .route("/api/mcp/sessions/read", post(read_route))
        .route("/api/mcp/sessions/send", post(send_route))
        .route("/api/mcp/sessions/move", post(move_route))
}

fn check_route_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> ApiResult<crate::platform::http::Caller> {
    let caller = crate::platform::http::require_device_or_peer(state, headers)?;
    if caller.kind == DeviceKind::Gateway && !state.peers.accepts_delegations() {
        return Err(crate::platform::http::peer_forbidden());
    }
    Ok(caller)
}

async fn list_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ListSessionsRequest>,
) -> ApiResult<Json<Value>> {
    check_route_caller(&state, &headers)?;
    list_local(&state, body)
        .await
        .map(Json)
        .map_err(SessionToolError::into_http)
}

async fn read_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ReadSessionRequest>,
) -> ApiResult<Json<Value>> {
    check_route_caller(&state, &headers)?;
    read_local(&state, body)
        .await
        .map(Json)
        .map_err(SessionToolError::into_http)
}

async fn send_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SendSessionRequest>,
) -> ApiResult<Json<Value>> {
    let caller = check_route_caller(&state, &headers)?;
    let sender = body
        .sender
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!caller.name.trim().is_empty()).then_some(caller.name))
        .unwrap_or_else(|| "Muqun Agent".into());
    send_local(&state, body, &sender)
        .await
        .map(Json)
        .map_err(SessionToolError::into_http)
}

async fn move_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MoveSessionRequest>,
) -> ApiResult<Json<Value>> {
    check_route_caller(&state, &headers)?;
    move_local(&state, body)
        .await
        .map(Json)
        .map_err(SessionToolError::into_http)
}

async fn is_peer_isolated(state: &AppState, agent_id: &str, asid: &str) -> bool {
    let (agent, sid) = (agent_id.to_owned(), asid.to_owned());
    state
        .db
        .call(move |c| {
            if super::session_tokens::scoped_session(c, &agent, &sid)? {
                return Ok(true);
            }
            let remote: bool = c.query_row(
                "SELECT EXISTS( \
                   SELECT 1 FROM task_restricted_sessions \
                   WHERE agent_id = ?1 AND asid = ?2 AND cleared_ms IS NULL AND reason = 'remote' \
                 )",
                params![agent, sid],
                |row| row.get(0),
            )?;
            Ok(remote)
        })
        .await
        .unwrap_or(true)
}

fn expand_home_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = dirs::home_dir() {
            return home.to_string_lossy().into_owned();
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    trimmed.to_owned()
}

async fn resolve_session_manager(
    state: &AppState,
    asid: &str,
    agent_hint: Option<&str>,
) -> Result<(Arc<AgentManager>, AgentSessionInfo), SessionToolError> {
    if let Some(agent_id) = agent_hint.map(str::trim).filter(|s| !s.is_empty()) {
        if !state.agent_runtime.is_known_agent(agent_id) {
            return Err(SessionToolError::bad_request(format!(
                "Unknown agent_id '{agent_id}'"
            )));
        }
        let manager = state
            .agent_runtime
            .request_manager_for_agent(agent_id)
            .await
            .ok_or_else(|| {
                SessionToolError::unavailable(
                    "agent_unavailable",
                    format!("Agent '{agent_id}' is not available"),
                )
            })?;
        let info = manager
            .sessions()
            .get_session(asid)
            .await
            .ok()
            .filter(|s| !s.deleted)
            .ok_or_else(|| {
                SessionToolError::not_found(format!(
                    "Session '{asid}' was not found on agent '{agent_id}'"
                ))
            })?;
        state
            .agent_runtime
            .record_session_route(asid, manager.agent().kind())
            .await;
        return Ok((manager, info));
    }

    if let Ok(manager) = state.agent_runtime.request_manager_for_session(asid).await {
        if let Ok(info) = manager.sessions().get_session(asid).await {
            if !info.deleted {
                return Ok((manager, info));
            }
        }
    }

    let managers = state.agent_runtime.all_managers().await;
    if managers.is_empty() {
        return Err(SessionToolError::unavailable(
            "agent_unavailable",
            "No agent is currently available on this computer",
        ));
    }
    for manager in managers {
        if let Ok(info) = manager.sessions().get_session(asid).await {
            if !info.deleted {
                state
                    .agent_runtime
                    .record_session_route(asid, manager.agent().kind())
                    .await;
                return Ok((manager, info));
            }
        }
    }
    Err(SessionToolError::not_found(format!(
        "Session '{asid}' was not found"
    )))
}

pub(crate) async fn list_local(
    state: &AppState,
    req: ListSessionsRequest,
) -> Result<Value, SessionToolError> {
    let limit = req
        .limit
        .map(|n| (n as usize).clamp(1, MAX_LIST_LIMIT))
        .unwrap_or(DEFAULT_LIST_LIMIT);
    let agent_filter = req
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(id) = agent_filter {
        if !state.agent_runtime.is_known_agent(id) {
            return Err(SessionToolError::bad_request(format!(
                "Unknown agent_id '{id}'"
            )));
        }
    }
    let managers = match agent_filter {
        Some(id) => {
            let m = state
                .agent_runtime
                .request_manager_for_agent(id)
                .await
                .ok_or_else(|| {
                    SessionToolError::unavailable(
                        "agent_unavailable",
                        format!("Agent '{id}' is not available"),
                    )
                })?;
            vec![m]
        }
        None => state.agent_runtime.all_managers().await,
    };

    let cwd_filter = req
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_home_dir);
    let needle = req
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let session_query = SessionQuery {
        limit: Some(MAX_LIST_LIMIT),
        ..Default::default()
    };
    let lists = futures::future::join_all(
        managers
            .iter()
            .map(|manager| manager.sessions().list_sessions(&session_query)),
    )
    .await;

    let mut sessions = Vec::new();
    for (manager, list) in managers.iter().zip(lists) {
        if let Ok(items) = list {
            for info in items {
                if info.deleted || state.agent_runtime.is_ephemeral_session(&info.asid.0) {
                    continue;
                }
                state
                    .agent_runtime
                    .record_session_route(&info.asid.0, manager.agent().kind())
                    .await;
                sessions.push(info);
            }
        }
    }

    crate::agents::routes::apply_session_parent_links(state, &mut sessions).await;
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_ms));

    let mut out = Vec::new();
    for info in sessions {
        if out.len() >= limit {
            break;
        }
        if is_peer_isolated(state, &info.agent_id, &info.asid.0).await {
            continue;
        }
        if let Some(ref wanted_cwd) = cwd_filter {
            let matches_cwd = info.directory.as_deref().is_some_and(|dir| {
                dir == wanted_cwd
                    || dir
                        .strip_prefix(wanted_cwd.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
            if !matches_cwd {
                continue;
            }
        }
        if let Some(ref q) = needle {
            let hit = info.title.to_lowercase().contains(q)
                || info.asid.0.to_lowercase().contains(q)
                || info
                    .directory
                    .as_deref()
                    .is_some_and(|d| d.to_lowercase().contains(q));
            if !hit {
                continue;
            }
        }
        let mut row = json!({
            "asid": info.asid.0,
            "agent_id": info.agent_id,
            "title": info.title,
            "status": info.status,
            "cwd": info.directory,
            "updated_ms": info.updated_ms,
        });
        if let Some(model) = info.model {
            let model_str = if model.provider_id.trim().is_empty() {
                model.model_id
            } else {
                format!("{}/{}", model.provider_id, model.model_id)
            };
            row["model"] = json!(model_str);
            if let Some(variant) = model.variant {
                row["variant"] = json!(variant);
            }
        }
        if let Some(parent) = info.parent_id {
            row["parent_id"] = json!(parent);
        }
        if let Some(latest_tid) = state.tasks.latest_task_id_for_session(&info.asid.0).await {
            if let Some(valid_dir) = info
                .directory
                .as_ref()
                .filter(|d| std::path::Path::new(d.as_str()).is_dir())
            {
                if let Ok(Some(task)) = state.tasks.task(&latest_tid).await {
                    if task
                        .cwd
                        .as_deref()
                        .is_some_and(|tcwd| !std::path::Path::new(tcwd).is_dir())
                    {
                        crate::agents::routes::sync_session_cwd_bindings(
                            state,
                            &info.asid.0,
                            valid_dir,
                        )
                        .await;
                    }
                }
            }
            row["task_id"] = json!(latest_tid.0);
        }
        out.push(row);
    }

    Ok(json!({
        "machine": state.config.label,
        "server_id": state.config.server_id,
        "count": out.len(),
        "sessions": out,
    }))
}

pub(crate) async fn read_local(
    state: &AppState,
    req: ReadSessionRequest,
) -> Result<Value, SessionToolError> {
    let asid = req.asid.trim();
    if asid.is_empty() || asid.len() > 256 {
        return Err(SessionToolError::bad_request("asid must be non-empty"));
    }
    let limit = req
        .limit
        .map(|n| (n as usize).clamp(1, MAX_READ_LIMIT))
        .unwrap_or(DEFAULT_READ_LIMIT);
    let (manager, info) = resolve_session_manager(state, asid, req.agent_id.as_deref()).await?;
    let agent_id = manager.agent().kind().to_owned();
    if is_peer_isolated(state, &agent_id, asid).await {
        return Err(SessionToolError::forbidden(
            "session_restricted",
            "Cannot inspect a remote peer-isolated task session",
        ));
    }

    let mut raw_items: Vec<TimelineItem> = manager
        .agent()
        .get_timeline(asid, TIMELINE_FETCH_ITEMS)
        .await
        .unwrap_or_default();
    if raw_items.is_empty() {
        if let Some(snapshot) = manager
            .mirror()
            .get_snapshot(&AgentSessionId(asid.to_owned()))
            .await
        {
            raw_items = snapshot.timeline;
        }
    }
    if raw_items.is_empty() {
        if let Ok(Some(preview)) = manager
            .agent()
            .preview_timeline(asid, TIMELINE_FETCH_ITEMS)
            .await
        {
            raw_items = preview;
        }
    }

    let mut numbered = Vec::with_capacity(raw_items.len());
    let mut synth = 0u64;
    for item in &raw_items {
        synth = if item.seq > synth {
            item.seq
        } else {
            synth + 1
        };
        numbered.push((synth, item));
    }
    let fresh: Vec<(u64, &TimelineItem)> = numbered
        .into_iter()
        .filter(|(seq, _)| req.cursor.is_none_or(|after| *seq > after))
        .collect();
    let slice = &fresh[fresh.len().saturating_sub(limit)..];
    let next_cursor = slice
        .iter()
        .map(|(seq, _)| *seq)
        .max()
        .unwrap_or(req.cursor.unwrap_or(0));
    let mut items: Vec<Value> = slice
        .iter()
        .map(|(_, item)| crate::tasks::service::compact_item(item))
        .collect();
    for val in &mut items {
        if let Some(text) = val.get("text").and_then(Value::as_str) {
            let (clean, _) = super::reducer::redact_secrets(text);
            val["text"] = Value::String(clean);
        }
    }

    Ok(json!({
        "machine": state.config.label,
        "server_id": state.config.server_id,
        "asid": info.asid.0,
        "agent_id": agent_id,
        "title": info.title,
        "status": info.status,
        "cwd": info.directory,
        "model": info.model.as_ref().map(|m| if m.provider_id.trim().is_empty() {
            m.model_id.clone()
        } else {
            format!("{}/{}", m.provider_id, m.model_id)
        }),
        "cursor": next_cursor,
        "items": items,
    }))
}

pub(crate) async fn move_local(
    state: &AppState,
    req: MoveSessionRequest,
) -> Result<Value, SessionToolError> {
    let asid = req.asid.trim();
    if asid.is_empty() || asid.len() > 256 {
        return Err(SessionToolError::bad_request("asid must be non-empty"));
    }
    let expanded = expand_home_dir(&req.cwd);
    let normalized = if expanded == "/" {
        "/"
    } else {
        expanded.trim_end_matches('/')
    };
    if normalized.is_empty()
        || !std::path::Path::new(normalized).is_absolute()
        || !std::path::Path::new(normalized).is_dir()
    {
        return Err(SessionToolError::bad_request(format!(
            "cwd '{normalized}' must be an existing directory on that computer"
        )));
    }
    let (manager, prior_info) =
        resolve_session_manager(state, asid, req.agent_id.as_deref()).await?;
    let agent_id = manager.agent().kind().to_owned();
    if is_peer_isolated(state, &agent_id, asid).await {
        return Err(SessionToolError::forbidden(
            "session_restricted",
            "Cannot modify a remote peer-isolated task session",
        ));
    }
    let previous_cwd = prior_info.directory.clone();
    manager
        .agent()
        .move_session(asid, normalized)
        .await
        .map_err(|err| match err {
            crate::agents::ports::agent::AgentError::InvalidRequest(msg) => {
                SessionToolError::bad_request(msg)
            }
            crate::agents::ports::agent::AgentError::WorkspaceMissing(path) => {
                SessionToolError::bad_request(format!("Workspace folder not found: {path}"))
            }
            crate::agents::ports::agent::AgentError::Unsupported(cap) => {
                SessionToolError::unavailable(
                    "unsupported",
                    format!("Agent '{agent_id}' does not support changing session cwd ({cap})"),
                )
            }
            other => SessionToolError::unavailable(
                "agent_error",
                format!("Failed to change cwd for session '{asid}': {other}"),
            ),
        })?;
    crate::agents::routes::sync_session_cwd_bindings(state, asid, normalized).await;
    let info = manager
        .sessions()
        .get_session(asid)
        .await
        .unwrap_or_else(|_| {
            let mut fallback = prior_info;
            fallback.directory = Some(normalized.to_owned());
            fallback
        });
    manager.publish_session_updated(info.clone()).await;
    Ok(json!({
        "machine": state.config.label,
        "server_id": state.config.server_id,
        "asid": info.asid.0,
        "agent_id": agent_id,
        "title": info.title,
        "previous_cwd": previous_cwd,
        "cwd": info.directory,
    }))
}

pub(crate) async fn send_local(
    state: &AppState,
    req: SendSessionRequest,
    sender_label: &str,
) -> Result<Value, SessionToolError> {
    let asid = req.asid.trim();
    if asid.is_empty() || asid.len() > 256 {
        return Err(SessionToolError::bad_request("asid must be non-empty"));
    }
    let clean = req.message.trim();
    if clean.is_empty() || clean.len() > MAX_SEND_MESSAGE_BYTES {
        return Err(SessionToolError::bad_request(
            "message must be non-empty and at most 32 KiB",
        ));
    }
    let delivery_mode = match req
        .delivery
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None | Some("queue") => "queue",
        Some("steer") => "steer",
        Some(_) => {
            return Err(SessionToolError::bad_request(
                "delivery must be 'queue' or 'steer'",
            ))
        }
    };

    let (manager, info) = resolve_session_manager(state, asid, req.agent_id.as_deref()).await?;
    let agent_id = manager.agent().kind().to_owned();
    if is_peer_isolated(state, &agent_id, asid).await {
        return Err(SessionToolError::forbidden(
            "session_restricted",
            "Cannot send direct messages to a remote peer-isolated task session",
        ));
    }

    let prior_status = info.status;
    let prompt_text = if super::inject::enabled(&state.config) && manager.agent().adds_mcp_servers()
    {
        let ready = crate::agents::computer_context::prepare(
            state,
            manager.agent().as_ref(),
            asid,
            info.directory.as_deref(),
        )
        .await
        .is_ok();
        if ready {
            super::inject::brief_session(manager.agent().as_ref(), asid, clean).await
        } else {
            clean.to_owned()
        }
    } else {
        clean.to_owned()
    };

    let session_id = AgentSessionId(asid.to_owned());
    let held_since = manager
        .mirror()
        .held_prompt_boundary(&session_id, Some(delivery_mode))
        .await;
    // Detach any finished or idle callback/Bot sub-task before delivering a
    // direct cross-session message so it never reopens an old Bot assignment.
    state.tasks.detach_idle_callback_tasks(state, asid).await;
    let _prompted = state.tasks.person_prompted(asid);
    let native_id = manager
        .prompts()
        .send_with_receipt(&session_id, &prompt_text, clean, &[], Some(delivery_mode))
        .await
        .map_err(|err| {
            SessionToolError::unavailable(
                "agent_error",
                format!("Failed to deliver message to session '{asid}': {err}"),
            )
        })?;

    manager
        .mirror()
        .present_user_prompt(
            &session_id,
            clean,
            MessageOrigin {
                device_id: "mcp-session-send".into(),
                name: sender_label.to_owned(),
            },
            native_id.as_deref(),
            held_since,
        )
        .await;

    let delivery_state = match (prior_status, delivery_mode) {
        (AgentSessionStatus::Busy | AgentSessionStatus::Retry, "steer") => "steered_active_turn",
        (AgentSessionStatus::Busy | AgentSessionStatus::Retry, _) => "queued_after_turn",
        _ => "started_new_turn",
    };

    Ok(json!({
        "machine": state.config.label,
        "server_id": state.config.server_id,
        "asid": info.asid.0,
        "agent_id": agent_id,
        "title": info.title,
        "delivery": delivery_mode,
        "delivery_state": delivery_state,
    }))
}

fn map_peer_error(peer: &Peer, err: PeerError) -> SessionToolError {
    match err {
        PeerError::Unauthorized => SessionToolError::forbidden(
            "peer_unauthorized",
            format!(
                "{} no longer accepts this link; re-link the computer",
                peer.name
            ),
        ),
        PeerError::Refused { status: 403, .. } => SessionToolError::forbidden(
            "delegations_disabled",
            format!("{} does not accept remote delegations", peer.name),
        ),
        PeerError::Refused { status: 404, code } if code == "session_not_found" => {
            SessionToolError::not_found(format!("Session was not found on {}", peer.name))
        }
        PeerError::Refused { status: 404, .. } => SessionToolError::unavailable(
            "feature_unsupported",
            format!(
                "{} needs a Muqun Gateway upgrade to support MCP session tools ({CAPABILITY})",
                peer.name
            ),
        ),
        PeerError::Refused { code, .. } => SessionToolError {
            status: axum::http::StatusCode::BAD_GATEWAY,
            code: if code.is_empty() {
                "peer_refused".into()
            } else {
                code
            },
            message: format!("{} refused the session request", peer.name),
        },
        PeerError::Unreachable(why) | PeerError::NoAnswer(why) => SessionToolError::unavailable(
            "machine_unreachable",
            format!("{} is not reachable ({why})", peer.name),
        ),
    }
}

pub(crate) async fn remote_call(
    peer: &Peer,
    path: &str,
    body: &Value,
) -> Result<Value, SessionToolError> {
    let client = PeerClient::for_peer(peer)
        .map_err(|e| SessionToolError::unavailable("machine_unreachable", e.to_string()))?;
    let caps = client
        .negotiate()
        .await
        .map_err(|e| map_peer_error(peer, e))?;
    if !caps.names.iter().any(|c| c == CAPABILITY) {
        return Err(SessionToolError::unavailable(
            "feature_unsupported",
            format!(
                "{} needs a Muqun Gateway upgrade to support MCP session tools ({CAPABILITY})",
                peer.name
            ),
        ));
    }
    client
        .json(Method::POST, path, Some(body))
        .await
        .map_err(|e| map_peer_error(peer, e))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agents::domain::{AgentPart, TimelineRole};
    use crate::mcp::run_tokens::ToolScope;
    use crate::mcp::tokens::{AssistantSession, TokenBinding};
    use crate::mcp::tools::{
        MuqunMcp, ReadArgs, SessionsListArgs, SessionsReadArgs, SessionsSendArgs, What,
    };
    use crate::orchestration::kernel::types::{Role, WorkSpec};
    use crate::tasks::domain::{Requested, TaskId, TaskPrincipal, TaskState};
    use crate::tasks::run_command::RunRequest;
    use crate::tasks::service::Outcome;
    use crate::test_support::{output_state, test_device, test_state, FakeAgent, FakeHerdr};
    use rmcp::handler::server::wrapper::Parameters;
    use rmcp::ServerHandler;

    fn runtime_session(agent_id: &str) -> AssistantSession {
        AssistantSession {
            token_id: format!("tok-runtime-{agent_id}"),
            binding: TokenBinding::Runtime {
                agent_id: agent_id.into(),
            },
            label: "test-runtime".into(),
            expires_ms: None,
        }
    }

    fn parse_tool_result(res: rmcp::model::CallToolResult) -> (bool, Value) {
        let v = serde_json::to_value(res).unwrap();
        let is_err = v["isError"] == true;
        let text = v["content"][0]["text"].as_str().unwrap();
        (is_err, serde_json::from_str(text).unwrap())
    }

    async fn serve_peer(state: AppState) -> String {
        let app = mount(Router::new().route(
            "/api/capabilities",
            axum::routing::get(|| async {
                Json(json!({
                    "capabilities": [CAPABILITY],
                    "transport_versions": [1, 2],
                }))
            }),
        ))
        .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn mcp_sessions_list_read_and_send_work_locally_and_across_linked_peer() {
        // 1. Local computer ("osk") with two sessions across claude and antigravity.
        let mut osk = test_state("admin", Vec::new());
        osk.config.label = "osk".into();
        let mut claude =
            FakeAgent::new("claude").with_sessions(&[("s-lead", 10), ("s-server", 20)]);
        claude.sessions[0].title = "Merchant Lead".into();
        claude.sessions[0].directory = Some("/tmp/merchant".into());
        claude.sessions[1].title = "Backend Server Session".into();
        claude.sessions[1].directory = Some("/tmp/server".into());
        claude.sessions[1].status = AgentSessionStatus::Busy;
        // Include seq = 0 timeline rows to prove sessions.read never drops unsequenced adapter items.
        claude.timeline = vec![TimelineItem {
            id: "m1".into(),
            message_id: "msg-1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text {
                text: "Server endpoints #1-#23 ready.".into(),
            },
            seq: 0,
            updated_ms: 100,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }];
        let claude_prompts = claude.prompts.clone();
        osk.agent_runtime.attach_for_test(claude.manager()).await;

        // 2. Remote linked computer ("mini") with an iOS build session.
        let mut peer_dev = test_device("osk-peer", "peer-secret");
        peer_dev.kind = DeviceKind::Gateway;
        let mut mini = test_state("admin", vec![peer_dev]);
        mini.config.label = "mini".into();
        mini.peers.set_accepts_delegations(true).unwrap();
        let mut mini_codex = FakeAgent::new("codex").with_sessions(&[("mini-ios-1", 50)]);
        mini_codex.sessions[0].title = "Mini iOS Simulator".into();
        mini_codex.sessions[0].directory = Some("/Users/ryu/Work/merchant".into());
        mini_codex.timeline = vec![TimelineItem {
            id: "r1".into(),
            message_id: "rmsg-1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text {
                text: "Simulator booted on mini.".into(),
            },
            seq: 0,
            updated_ms: 200,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }];
        let mini_prompts = mini_codex.prompts.clone();
        mini.agent_runtime
            .attach_for_test(mini_codex.manager())
            .await;

        let mini_url = serve_peer(mini.clone()).await;
        osk.peers
            .store_for_test(Peer {
                peer_id: "peer-mini".into(),
                server_id: mini.config.server_id.clone(),
                name: "mini".into(),
                url: mini_url,
                token: "peer-secret".into(),
                device_id: "osk-peer".into(),
                transport_key: None,
                transport_min_version: 1,
                added_ms: 1,
                last_seen_ms: Some(crate::tasks::domain::now_ms()),
                capabilities: vec![CAPABILITY.into()],
                manifest: None,
                unauthorized: false,
            })
            .await;

        let mcp = MuqunMcp::new(osk.clone(), runtime_session("claude"));

        // Local sessions.list with query filter.
        let (err, listed) = parse_tool_result(
            mcp.sessions_list(Parameters(SessionsListArgs {
                query: Some("Backend Server".into()),
                ..Default::default()
            }))
            .await
            .unwrap(),
        );
        assert!(!err, "{listed}");
        assert_eq!(listed["count"], 1, "{listed}");
        assert_eq!(listed["sessions"][0]["asid"], "s-server");

        // Local sessions.read preserves seq=0 items and returns cursor.
        let (err, read_body) = parse_tool_result(
            mcp.sessions_read(Parameters(SessionsReadArgs {
                asid: "s-server".into(),
                agent_id: None,
                machine: None,
                limit: Some(10),
                cursor: None,
            }))
            .await
            .unwrap(),
        );
        assert!(!err, "{read_body}");
        assert_eq!(read_body["items"].as_array().unwrap().len(), 1);
        assert!(read_body["items"][0]["text"]
            .as_str()
            .unwrap()
            .contains("#1-#23 ready"));
        let cur = read_body["cursor"].as_u64().unwrap();
        assert!(cur >= 1);

        // Local sessions.send to busy s-server defaults to queue -> queued_after_turn.
        let (err, sent_local) = parse_tool_result(
            mcp.sessions_send(Parameters(SessionsSendArgs {
                asid: "s-server".into(),
                message: "Please add server endpoints #24-#27.".into(),
                agent_id: None,
                machine: None,
                delivery: None,
            }))
            .await
            .unwrap(),
        );
        assert!(!err, "{sent_local}");
        assert_eq!(sent_local["delivery_state"], "queued_after_turn");
        assert!(claude_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("#24-#27")));

        // Remote sessions.list on `machine: "mini"`.
        let (err, remote_list) = parse_tool_result(
            mcp.sessions_list(Parameters(SessionsListArgs {
                machine: Some("mini".into()),
                query: Some("Simulator".into()),
                ..Default::default()
            }))
            .await
            .unwrap(),
        );
        assert!(!err, "{remote_list}");
        assert_eq!(remote_list["machine"], "mini");
        assert_eq!(remote_list["sessions"][0]["asid"], "mini-ios-1");

        // Remote sessions.read on `machine: "mini"`.
        let (err, remote_read) = parse_tool_result(
            mcp.sessions_read(Parameters(SessionsReadArgs {
                asid: "mini-ios-1".into(),
                agent_id: None,
                machine: Some("mini".into()),
                limit: Some(5),
                cursor: None,
            }))
            .await
            .unwrap(),
        );
        assert!(!err, "{remote_read}");
        assert!(remote_read["items"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Simulator booted on mini"));

        // Remote sessions.send on `machine: "mini"`.
        let (err, remote_sent) = parse_tool_result(
            mcp.sessions_send(Parameters(SessionsSendArgs {
                asid: "mini-ios-1".into(),
                message: "Re-install release build and check login screen.".into(),
                agent_id: None,
                machine: Some("mini".into()),
                delivery: Some("queue".into()),
            }))
            .await
            .unwrap(),
        );
        assert!(!err, "{remote_sent}");
        assert_eq!(remote_sent["machine"], "mini");
        assert_eq!(remote_sent["delivery_state"], "started_new_turn");
        assert!(mini_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("Re-install release build")));

        // Disabling `accepts_delegations` on mini refuses remote session access.
        mini.peers.set_accepts_delegations(false).unwrap();
        let (err, forbidden) = parse_tool_result(
            mcp.sessions_send(Parameters(SessionsSendArgs {
                asid: "mini-ios-1".into(),
                message: "blocked".into(),
                agent_id: None,
                machine: Some("mini".into()),
                delivery: None,
            }))
            .await
            .unwrap(),
        );
        assert!(err, "{forbidden}");
        assert_eq!(forbidden["error"], "delegations_disabled");

        // ToolScope::Bot cannot list or send to arbitrary sessions.
        let bot_mcp = MuqunMcp::serving(osk, runtime_session("claude"), ToolScope::Bot);
        assert!(bot_mcp.get_tool("sessions.list").is_none());
        assert!(bot_mcp.get_tool("sessions.send").is_none());
    }

    #[tokio::test]
    async fn item_verify_uses_bot_cwd_is_readable_by_lead_and_bot_and_reopened_bot_completes() {
        let herdr = FakeHerdr::start(vec![
            "$ ",
            "error: Script not found \"check\"\n__MUQUN_DONE_",
        ]);
        let mut state = output_state(&herdr);
        state.config.label = "osk".into();

        let lead_dir = tempfile::tempdir().unwrap();
        let bot_wt = tempfile::tempdir().unwrap();
        std::fs::write(bot_wt.path().join("marker.txt"), "bot-worktree").unwrap();

        let mut claude = FakeAgent::new("claude").with_sessions(&[("lead-ses", 1), ("bot-ses", 2)]);
        claude.sessions[0].directory = Some(lead_dir.path().to_string_lossy().into_owned());
        claude.sessions[1].directory = Some(bot_wt.path().to_string_lossy().into_owned());
        state.agent_runtime.attach_for_test(claude.manager()).await;

        let start: crate::orchestration::Start = serde_json::from_value(json!({
            "client_ref": "ref-merchant-1",
            "goal": "ship merchant modules",
            "cwd": lead_dir.path().to_string_lossy(),
            "coordinator": "claude",
            "auto_approve": true,
            "auto_review": false,
        }))
        .unwrap();
        let (mut run, _) = crate::orchestration::store::reserve(&state.db, "dev-1".into(), start)
            .await
            .unwrap();

        let lead_principal = TaskPrincipal {
            kind: crate::tasks::domain::PrincipalKind::Assistant,
            id: format!("run:{}:lead", run.id),
        };
        let lead_view = state
            .tasks
            .delegate_with(
                &state,
                Requested::mcp(lead_principal.clone()),
                crate::tasks::service::DelegateRequest {
                    goal: "lead goal".into(),
                    cwd: Some(lead_dir.path().to_string_lossy().into_owned()),
                    agent_id: Some("claude".into()),
                    ..Default::default()
                },
                Some("lead-ses"),
                None,
                true,
                None,
                None,
            )
            .await
            .unwrap();
        let lead_tid = TaskId(lead_view.task_id.clone());
        state.tasks.assign_run(&lead_tid, &run.id).await.unwrap();
        crate::orchestration::store::set_task_id(&state.db, run.id.clone(), lead_tid.0.clone())
            .await
            .unwrap();
        run = crate::orchestration::store::read(&state.db, run.id.clone())
            .await
            .unwrap()
            .unwrap();

        let mut bot_req = Requested::mcp(lead_principal.clone());
        bot_req.parent = Some(lead_tid.clone());
        let bot_view = state
            .tasks
            .delegate_with(
                &state,
                bot_req,
                crate::tasks::service::DelegateRequest {
                    goal: "fix finance worktree".into(),
                    cwd: Some(bot_wt.path().to_string_lossy().into_owned()),
                    agent_id: Some("claude".into()),
                    spec: Some(WorkSpec {
                        verify: vec!["pwd".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some("bot-ses"),
                None,
                true,
                None,
                None,
            )
            .await
            .unwrap();
        let bot_tid = TaskId(bot_view.task_id.clone());
        state.tasks.assign_run(&bot_tid, &run.id).await.unwrap();

        // 1. Item workspace resolves to the Bot's worktree directory, NOT Lead's cwd!
        let item_place =
            crate::orchestration::kernel::feed::item_workspace(&state, &run, Some(&bot_tid.0))
                .await;
        assert_eq!(
            std::path::Path::new(&item_place.cwd)
                .canonicalize()
                .unwrap(),
            bot_wt.path().canonicalize().unwrap()
        );
        let final_place =
            crate::orchestration::kernel::feed::item_workspace(&state, &run, None).await;
        assert_eq!(
            std::path::Path::new(&final_place.cwd)
                .canonicalize()
                .unwrap(),
            lead_dir.path().canonicalize().unwrap()
        );

        // 2. Simulate a verification command task created by `owner(&run)` (Device) under `run.id`.
        let cmd_handle = state
            .tasks
            .run(
                &state,
                crate::orchestration::kernel::effects::requested(&run),
                RunRequest {
                    cwd: bot_wt.path().to_path_buf(),
                    command: "bun run check".into(),
                    timeout: std::time::Duration::ZERO,
                    client_ref: Some(format!("kernel:{}:verify/{}/0", run.id, bot_tid.0)),
                    name: None,
                    ready: None,
                },
            )
            .await
            .unwrap();
        state
            .tasks
            .assign_run(&cmd_handle.task.id, &run.id)
            .await
            .unwrap();
        // Store a huge 10KB command summary to verify both `tasks.read` visibility and `what: "run"` compaction.
        let big_log = format!(
            "exit 1\n{}\nFAIL src/finance.test.ts:42",
            "emulator-log-line\n".repeat(400)
        );
        state
            .tasks
            .move_for_test(&cmd_handle.task.id, TaskState::Failed, Some(&big_log))
            .await;

        // Mint real Lead and Bot run tokens and verify BOTH can read the verification task `t_xxx`!
        let (lead_issued, _) =
            crate::mcp::run_tokens::mint(&state, &run.id, &lead_tid.0, 1, Role::Lead, "claude")
                .await
                .unwrap();
        crate::mcp::run_tokens::record(
            &state,
            "lead-ses",
            &lead_issued.session.binding,
            Some(&lead_issued.session.token_id),
        )
        .await
        .unwrap();
        let (bot_issued, _) =
            crate::mcp::run_tokens::mint(&state, &run.id, &bot_tid.0, 1, Role::Bot, "claude")
                .await
                .unwrap();
        crate::mcp::run_tokens::record(
            &state,
            "bot-ses",
            &bot_issued.session.binding,
            Some(&bot_issued.session.token_id),
        )
        .await
        .unwrap();

        let lead_sess = lead_issued.session;
        let bot_sess = bot_issued.session;

        for reader in [
            MuqunMcp::new(state.clone(), lead_sess.clone()),
            MuqunMcp::serving(state.clone(), bot_sess.clone(), ToolScope::Bot),
        ] {
            let (is_err, vread) = parse_tool_result(
                reader
                    .tasks_read(Parameters(ReadArgs {
                        task_id: Some(cmd_handle.task.id.0.clone()),
                        what: What::Summary,
                        ..Default::default()
                    }))
                    .await
                    .unwrap(),
            );
            assert!(
                !is_err,
                "verification command task must be readable by Lead and Bot: {vread}"
            );
            assert!(vread["summary"]
                .as_str()
                .unwrap()
                .contains("FAIL src/finance.test.ts:42"));
        }

        // 3. `tasks.read(what: "run")` excludes Command task stdout bloat and `what: "pools"` works standalone.
        let lead_mcp = MuqunMcp::new(state.clone(), lead_sess);
        let (is_err, run_view) = parse_tool_result(
            lead_mcp
                .tasks_read(Parameters(ReadArgs {
                    what: What::Run,
                    ..Default::default()
                }))
                .await
                .unwrap(),
        );
        assert!(!is_err, "{run_view}");
        let serialized = run_view.to_string();
        assert!(
            !serialized.contains("emulator-log-line"),
            "what: run must exclude raw Command stdout: {serialized}"
        );
        assert_eq!(run_view["command_tasks"]["failed"], 1);
        assert_eq!(run_view["subtasks"].as_array().unwrap().len(), 1);

        let (is_err, pools_view) = parse_tool_result(
            lead_mcp
                .tasks_read(Parameters(ReadArgs {
                    what: What::Pools,
                    ..Default::default()
                }))
                .await
                .unwrap(),
        );
        assert!(!is_err, "{pools_view}");
        assert!(pools_view.get("current_pools").is_some());
        assert!(pools_view.get("subtasks").is_none());

        // 4. Problem #10 & #13: Bot completes Turn 1, attempt ends, task is reopened via `send_to_task`,
        //    and Bot can STILL call `tasks.complete` after healing/reopen without `task_not_found`!
        state
            .tasks
            .complete(&bot_tid, "first pass done", Outcome::Done)
            .await
            .unwrap();
        state
            .tasks
            .send_to_task(
                &state,
                &lead_principal,
                true,
                &bot_tid,
                "Fix one minor edge case",
                Some("queue"),
            )
            .await
            .unwrap();
        let synced_bot =
            crate::mcp::run_tokens::sync_session_token_for_call(&state, bot_sess).await;
        let reopened_own = crate::mcp::lineage::own_task(
            &state,
            &synced_bot,
            &crate::mcp::lineage::Call {
                tool: "tasks.complete",
                args: Vec::new(),
            },
            None,
        )
        .await;
        assert_eq!(
            reopened_own.as_ref(),
            Some(&bot_tid),
            "reopened Bot session must retain its task binding for tasks.complete"
        );
        state
            .tasks
            .complete(&bot_tid, "rework pass done", Outcome::Done)
            .await
            .unwrap();

        // 5. P0 Detachment: direct user chat on `"bot-ses"` detaches the finished Bot sub-task
        //    so a subsequent user turn NEVER reopens `bot_tid`!
        state
            .tasks
            .detach_idle_callback_tasks(&state, "bot-ses")
            .await;
        assert!(state.tasks.is_session_detached("bot-ses"));
        let user_turn_items = vec![TimelineItem {
            id: "u-direct".into(),
            message_id: "um-1".into(),
            role: TimelineRole::User,
            part: AgentPart::Text {
                text: "Can freefall use CDP?".into(),
            },
            seq: 99,
            updated_ms: crate::tasks::domain::now_ms() + 5_000,
            ordinal: 99,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }];
        let bot_task_now = state.tasks.task(&bot_tid).await.unwrap().unwrap();
        assert!(
            !state
                .tasks
                .reopen_session(&state, &bot_task_now, &user_turn_items)
                .await,
            "direct user chat in a detached Bot session must never reopen the finished Bot task"
        );
    }

    #[tokio::test]
    async fn sessions_move_updates_acp_directory_and_syncs_bound_task_and_run_cwd() {
        let state = crate::test_state("admin", vec![]);
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let old_cwd = old_dir.path().to_string_lossy().into_owned();
        let new_cwd = new_dir.path().to_string_lossy().into_owned();

        let (tx, _) = tokio::sync::broadcast::channel(32);
        let mirror = Arc::new(crate::agents::adapters::memory_mirror::MemoryMirror::new());
        let asid = "2e501cb3-bc21-445d-a010-516ad6b3b483";
        let seed: crate::agents::domain::AgentSessionInfo = serde_json::from_value(json!({
            "asid": asid,
            "backend_session_id": asid,
            "agent_id": "claude",
            "title": "Osuki Merchant App",
            "status": "unknown",
            "directory": old_cwd,
            "updated_ms": 1_700_000_000_000_u64,
        }))
        .unwrap();

        let driver = crate::agents::adapters::claude::ClaudeDriver::new(
            "claude".into(),
            new_cwd.clone(),
            mirror.clone(),
            tx,
        );
        driver.attach_store(state.db.clone()).await;
        mirror.update_session(seed).await;
        let mgr = Arc::new(AgentManager::for_test(
            driver as Arc<dyn crate::agents::ports::agent::AgentPort>,
        ));
        state.agent_runtime.attach_for_test(mgr).await;
        state
            .agent_runtime
            .record_session_route(asid, "claude")
            .await;

        // Bind a Shepherd orchestration run and a task while `old_dir` exists, then delete `old_dir`.
        let start: crate::orchestration::Start = serde_json::from_value(json!({
            "client_ref": "ref-move-cwd-1",
            "goal": "ship merchant app",
            "cwd": old_cwd,
            "coordinator": "claude",
            "auto_approve": true,
            "auto_review": false,
        }))
        .unwrap();
        let (run, _) = crate::orchestration::store::reserve(&state.db, "dev-1".into(), start)
            .await
            .unwrap();
        let lead_tid = TaskId("t_move_cwd_test_1".into());
        let task_store = crate::tasks::store_sqlite::SqliteTaskStore::new(state.db.clone());
        crate::tasks::ports::TaskStore::insert(
            &task_store,
            &crate::tasks::domain::Task {
                id: lead_tid.clone(),
                kind: crate::tasks::domain::TaskKind::Delegation,
                goal: "ship merchant app".into(),
                cwd: Some(old_cwd.clone()),
                binding: crate::tasks::domain::TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: asid.into(),
                },
                state: crate::tasks::domain::TaskState::Waiting,
                summary: None,
                exit_code: None,
                created_by: TaskPrincipal {
                    kind: crate::tasks::domain::PrincipalKind::Device,
                    id: "dev-1".into(),
                },
                created_ms: 1_700_000_000_000,
                updated_ms: 1_700_000_000_000,
                seq: 0,
                parent: None,
                origin: crate::tasks::domain::TaskOrigin::Device,
                label: None,
                requester_name: None,
                session_title: Some("Osuki Merchant App".into()),
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            },
        )
        .await
        .unwrap();
        state.tasks.assign_run(&lead_tid, &run.id).await.unwrap();
        let run_id_for_sql = run.id.clone();
        let asid_for_sql = asid.to_owned();
        state
            .db
            .call(move |c| {
                c.execute(
                    "UPDATE orchestration_runs SET state_json = json_object('coder_asid', ?1) WHERE id = ?2",
                    params![asid_for_sql, run_id_for_sql],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        // Simulate user deleting `osuki-console-app` on disk!
        drop(old_dir);
        assert!(!std::path::Path::new(&old_cwd).exists());

        // Call `sessions.move` MCP tool to switch `asid` to `new_cwd`.
        let mcp = MuqunMcp::serving(state.clone(), runtime_session("claude"), ToolScope::All);
        assert!(mcp.get_tool("sessions.move").is_some());
        let bot_mcp = MuqunMcp::serving(state.clone(), runtime_session("claude"), ToolScope::Bot);
        assert!(bot_mcp.get_tool("sessions.move").is_none());

        let claude_cfg = tempfile::tempdir().unwrap();
        let proj_dir = claude_cfg
            .path()
            .join("projects")
            .join("-tmp-old-deleted-dir");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(
            proj_dir.join(format!("{asid}.jsonl")),
            format!(
                "{{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":{},\"message\":{{\"role\":\"user\",\"content\":\"hello\"}}}}\n",
                serde_json::to_string(&old_cwd).unwrap()
            ),
        )
        .unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", claude_cfg.path());
        let move_res = mcp
            .sessions_move(Parameters(crate::mcp::tools::SessionsMoveArgs {
                asid: asid.into(),
                cwd: new_cwd.clone(),
                agent_id: Some("claude".into()),
                machine: None,
            }))
            .await
            .unwrap();
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let (is_err, body) = parse_tool_result(move_res);
        assert!(!is_err, "sessions.move failed: {body}");
        assert_eq!(body["cwd"].as_str(), Some(new_cwd.as_str()));

        // Verify bound task and Shepherd orchestration run `cwd` updated to `new_cwd`!
        let updated_task = state.tasks.task(&lead_tid).await.unwrap().unwrap();
        assert_eq!(updated_task.cwd.as_deref(), Some(new_cwd.as_str()));
        let run_id_check = run.id.clone();
        let updated_run_cwd: String = state
            .db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT json_extract(request, '$.cwd') FROM orchestration_runs WHERE id = ?1",
                    params![run_id_check],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(updated_run_cwd, new_cwd);
    }
}
