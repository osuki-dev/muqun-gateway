//! Loopback-confined Simfarm management and binary WebSocket relay (`simfarm_loopback_v1`).
//!
//! Lets an authenticated owner device (or an authorized linked peer Gateway when
//! `fleet.accept_delegations` is enabled) inspect, start, stop, and stream a
//! `simfarm` server bound strictly to `127.0.0.1:<port>` on this computer or a
//! linked peer computer without exposing `simfarm` unauthenticated on `0.0.0.0`.
//!
//! Security boundaries:
//! - Only fixed `simfarm` routes (`/healthz`, `/devices`, and WebSocket `/v1`)
//!   on `127.0.0.1:<port>` (`1024..=65535`, never Gateway's own ports) are
//!   contacted. Arbitrary paths (including `serve-sim`'s `/_ios/*`) are unreachable.
//! - Before reading `/devices` or bridging `/v1`, `127.0.0.1:<port>/healthz`
//!   must answer HTTP 200 with a verified `simfarm` health payload (`ok: true`,
//!   numeric `devices`, `booted`, `sessions`), preventing SSRF against unrelated
//!   local services.
//! - Peer forwarding (`?machine=<peer>` / `body.machine`) is strictly one-hop
//!   (`require_device`); a peer token never chains to a third computer.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use axum::{
    extract::{
        rejection::JsonRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
        Extension, Path as AxumPath, Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::{SinkExt as _, StreamExt as _};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{self, protocol::WebSocketConfig};

use super::peer_client::{PeerClient, PeerError};
use super::peers::Peer;
use crate::connectivity::authority::DeviceKind;
use crate::platform::http::{require_device_or_peer, Caller};
use crate::tasks::domain::{now_ms, PrincipalKind, Requested, TaskId, TaskOrigin, TaskPrincipal};
use crate::{
    api_error, require_device, still_paired, transport, ApiResult, AppState,
    EncryptedStreamContext, STREAM_DEVICE_RECHECK_INTERVAL,
};

fn caller_principal(caller: &Caller) -> TaskPrincipal {
    TaskPrincipal {
        kind: match caller.kind {
            DeviceKind::App => PrincipalKind::Device,
            DeviceKind::Gateway => PrincipalKind::Gateway,
        },
        id: caller.device_id.clone(),
    }
}

pub const CAPABILITY: &str = "simfarm_loopback_v1";
pub const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEALTH_BYTES: usize = 64 * 1024;
const MAX_DEVICES_BYTES: usize = 2 * 1024 * 1024;
const HEALTH_TIMEOUT: Duration = Duration::from_millis(2500);
const DEVICES_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

const KNOWN_PROVIDERS: &[&str] = &["mock", "ios", "android", "wechat"];

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/simfarm/{port}/status", get(status))
        .route("/api/simfarm/{port}/devices", get(devices))
        .route("/api/simfarm/{port}/start", post(start))
        .route("/api/simfarm/{port}/stop", post(stop))
        .route("/api/simfarm/{port}/ws", get(ws_upgrade))
}

#[derive(Debug, Default, Deserialize)]
struct MachineQuery {
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    booted: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartBody {
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    providers: Vec<String>,
    #[serde(default)]
    no_mock: bool,
    #[serde(default)]
    android_max_size: Option<u32>,
    #[serde(default)]
    command_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopBody {
    #[serde(default)]
    machine: Option<String>,
}

fn supported_providers_for_os(os: &str) -> &'static [&'static str] {
    match os {
        "macos" => &["ios", "android", "wechat", "mock"],
        "windows" => &["android", "wechat", "mock"],
        _ => &["android", "mock"],
    }
}

fn default_providers_for_os(os: &str, no_mock: bool) -> Vec<String> {
    let mut list: Vec<String> = match os {
        "macos" => vec!["ios".into(), "android".into(), "wechat".into()],
        "windows" => vec!["android".into(), "wechat".into()],
        _ => vec!["android".into()],
    };
    if !no_mock || list.is_empty() {
        list.push("mock".into());
    }
    list
}

fn validate_port(state: &AppState, port: u16) -> ApiResult<u16> {
    if port < 1024 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_port",
            "Simfarm port must be between 1024 and 65535",
        ));
    }
    let gateway_port = state
        .config
        .listen
        .parse::<SocketAddr>()
        .ok()
        .map(|addr| addr.port());
    if gateway_port == Some(port) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_port",
            "Simfarm port cannot match the Gateway listen port",
        ));
    }
    Ok(port)
}

fn admit_caller(state: &AppState, headers: &HeaderMap) -> ApiResult<Caller> {
    let caller = require_device_or_peer(state, headers)?;
    if caller.kind == DeviceKind::Gateway && !state.peers.accepts_delegations() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "delegations_disabled",
            "This computer does not accept remote operations from other computers",
        ));
    }
    Ok(caller)
}

fn is_local_machine(machine: Option<&str>) -> bool {
    match machine.map(str::trim) {
        None | Some("" | "self" | "local") => true,
        Some(_) => false,
    }
}

async fn resolve_target_peer(
    state: &AppState,
    headers: &HeaderMap,
    machine: &str,
) -> ApiResult<Peer> {
    // Strictly one-hop: only an App/local-desktop caller may ask this Gateway
    // to forward to a linked peer computer.
    let _ = require_device(state, headers)?;
    let wanted = machine.trim();
    let Some(peer) = state.peers.resolve(wanted).await else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "unknown_machine",
            "Linked computer not found",
        ));
    };
    let name = peer.name.clone();
    let Some(checked) = state.peers.checked(state, peer).await else {
        return Err(api_error(
            StatusCode::CONFLICT,
            "peer_unauthorized",
            &format!("{name} no longer accepts this computer's pairing"),
        ));
    };
    if !state.peers.reachable(&checked, now_ms()) {
        return Err(api_error(
            StatusCode::BAD_GATEWAY,
            "peer_unreachable",
            &format!("{name} is currently unreachable"),
        ));
    }
    Ok(checked)
}

fn map_peer_error(peer: &Peer, err: PeerError) -> (StatusCode, Json<Value>) {
    match err {
        PeerError::Unauthorized => api_error(
            StatusCode::CONFLICT,
            "peer_unauthorized",
            &format!("{} rejected this computer's pairing", peer.name),
        ),
        PeerError::Refused { status: 404, .. } => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "error": {
                    "code": "feature_unsupported",
                    "capability": CAPABILITY,
                    "message": format!(
                        "{}'s Muqun Gateway needs an upgrade to support native Simfarm loopback streaming ({CAPABILITY}).",
                        peer.name
                    )
                }
            })),
        ),
        PeerError::Refused { status, code } => api_error(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            &code,
            &format!("{} refused Simfarm request ({code})", peer.name),
        ),
        PeerError::Unreachable(_) | PeerError::NoAnswer(_) => api_error(
            StatusCode::BAD_GATEWAY,
            "peer_unreachable",
            &format!("{} did not answer", peer.name),
        ),
    }
}

fn loopback_http(timeout: Duration) -> Result<reqwest::Client, (StatusCode, Json<Value>)> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "http_client_failed",
                "Failed to build loopback HTTP client",
            )
        })
}

async fn read_bounded_json(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Value, &'static str> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err("response_too_large");
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| "read_failed")? {
        if buf.len() + chunk.len() > max_bytes {
            return Err("response_too_large");
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| "invalid_json")
}

fn is_valid_simfarm_health(val: &Value) -> bool {
    val.get("ok").and_then(Value::as_bool) == Some(true)
        && val.get("devices").and_then(Value::as_u64).is_some()
        && val.get("booted").and_then(Value::as_u64).is_some()
        && val.get("sessions").and_then(Value::as_u64).is_some()
}

/// Probe `http://127.0.0.1:{port}/healthz` and verify that the listener is a
/// genuine `simfarm` server before exposing `/devices` or upgrading `/v1`.
pub(crate) async fn probe_local_simfarm_health(port: u16) -> Result<Value, &'static str> {
    let client = reqwest::Client::builder()
        .timeout(HEALTH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| "client_error")?;
    let resp = client
        .get(format!("http://127.0.0.1:{port}/healthz"))
        .send()
        .await
        .map_err(|_| "unreachable")?;
    if !resp.status().is_success() {
        return Err("bad_status");
    }
    let json = read_bounded_json(resp, MAX_HEALTH_BYTES).await?;
    if !is_valid_simfarm_health(&json) {
        return Err("not_simfarm");
    }
    Ok(json)
}

fn task_name(port: u16) -> String {
    format!("muqun-simfarm-{port}")
}

async fn managed_task_summary(state: &AppState, caller: &Caller, port: u16) -> Option<Value> {
    let principal = caller_principal(caller);
    let name = task_name(port);
    let found = state
        .tasks
        .named_commands(&principal, Some(&name))
        .await
        .ok()?;
    let latest = found.first()?;
    let mut view = json!({
        "task_id": latest.id.0,
        "name": name,
        "state": latest.state,
        "active": !latest.state.is_terminal(),
        "exit_code": latest.exit_code,
    });
    if !latest.state.is_terminal() {
        if let Ok(handle) = state.tasks.poll_once(state, latest).await {
            view["state"] = json!(handle.task.state);
            view["active"] = json!(!handle.task.state.is_terminal());
            view["stdout_tail"] = json!(handle.stdout_tail);
        }
    } else if let Some(summary) = &latest.summary {
        view["summary"] = json!(summary);
    }
    Some(view)
}

/// `GET /api/simfarm/{port}/status[?machine=<peer>]`
async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(port): AxumPath<u16>,
    Query(query): Query<MachineQuery>,
) -> ApiResult<Json<Value>> {
    if !is_local_machine(query.machine.as_deref()) {
        let machine = query.machine.as_deref().unwrap_or_default();
        let peer = resolve_target_peer(&state, &headers, machine).await?;
        let client = PeerClient::for_peer(&peer).map_err(|_| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "peer_unreachable",
                "Failed to build peer client",
            )
        })?;
        match client
            .json(Method::GET, &format!("/api/simfarm/{port}/status"), None)
            .await
        {
            Ok(mut body) => {
                body["machine"] = json!(peer.name);
                body["machine_id"] = json!(peer.server_id);
                return Ok(Json(body));
            }
            Err(PeerError::Refused { status: 404, .. }) => {
                return Ok(Json(json!({
                    "ok": false,
                    "machine": peer.name,
                    "machine_id": peer.server_id,
                    "port": port,
                    "running": false,
                    "upgrade_required": true,
                    "missing_capability": CAPABILITY,
                    "message": format!(
                        "{}'s Muqun Gateway predates {CAPABILITY}. Upgrade Muqun Gateway on {} (or configure an SSH host override) to stream Simfarm.",
                        peer.name, peer.name
                    ),
                })));
            }
            Err(err) => return Err(map_peer_error(&peer, err)),
        }
    }

    let caller = admit_caller(&state, &headers)?;
    let port = validate_port(&state, port)?;
    let os = std::env::consts::OS;
    let health = probe_local_simfarm_health(port).await.ok();
    let managed = managed_task_summary(&state, &caller, port).await;
    Ok(Json(json!({
        "ok": true,
        "machine": "local",
        "machine_id": state.config.server_id,
        "label": state.current_label(),
        "os": os,
        "arch": std::env::consts::ARCH,
        "port": port,
        "running": health.is_some(),
        "supported_providers": supported_providers_for_os(os),
        "health": health,
        "managed_task": managed,
    })))
}

/// `GET /api/simfarm/{port}/devices[?booted=1&machine=<peer>]`
async fn devices(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(port): AxumPath<u16>,
    Query(query): Query<MachineQuery>,
) -> ApiResult<Json<Value>> {
    let booted_only = matches!(query.booted.as_deref(), Some("1" | "true"));
    if !is_local_machine(query.machine.as_deref()) {
        let machine = query.machine.as_deref().unwrap_or_default();
        let peer = resolve_target_peer(&state, &headers, machine).await?;
        let client = PeerClient::for_peer(&peer).map_err(|_| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "peer_unreachable",
                "Failed to build peer client",
            )
        })?;
        let path = if booted_only {
            format!("/api/simfarm/{port}/devices?booted=1")
        } else {
            format!("/api/simfarm/{port}/devices")
        };
        let res = client
            .json(Method::GET, &path, None)
            .await
            .map_err(|e| map_peer_error(&peer, e))?;
        return Ok(Json(res));
    }

    let _caller = admit_caller(&state, &headers)?;
    let port = validate_port(&state, port)?;
    match probe_local_simfarm_health(port).await {
        Ok(_) => {}
        Err("not_simfarm") => {
            return Err(api_error(
                StatusCode::CONFLICT,
                "port_not_simfarm",
                "Another non-Simfarm service is listening on that port",
            ))
        }
        Err(_) => {
            return Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "simfarm_not_running",
                "Simfarm is not running on this computer",
            ))
        }
    }
    let client = loopback_http(DEVICES_TIMEOUT)?;
    let url = if booted_only {
        format!("http://127.0.0.1:{port}/devices?booted=1")
    } else {
        format!("http://127.0.0.1:{port}/devices")
    };
    let resp = client.get(url).send().await.map_err(|_| {
        api_error(
            StatusCode::BAD_GATEWAY,
            "simfarm_unreachable",
            "Failed to query Simfarm device list",
        )
    })?;
    if !resp.status().is_success() {
        return Err(api_error(
            StatusCode::BAD_GATEWAY,
            "simfarm_error",
            "Simfarm /devices returned an error",
        ));
    }
    let body = read_bounded_json(resp, MAX_DEVICES_BYTES)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "simfarm_invalid_response",
                "Invalid JSON from Simfarm /devices",
            )
        })?;
    Ok(Json(body))
}

fn normalize_providers(raw: &[String], os: &str, no_mock: bool) -> ApiResult<Vec<String>> {
    let supported = supported_providers_for_os(os);
    let mut cleaned: Vec<String> = Vec::new();
    let mut auto = false;
    for item in raw {
        for part in item.split(',') {
            let p = part.trim().to_ascii_lowercase();
            if p.is_empty() {
                continue;
            }
            if p == "auto" {
                auto = true;
                continue;
            }
            if !KNOWN_PROVIDERS.contains(&p.as_str()) {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_provider",
                    "Unknown Simfarm provider (expected ios, android, wechat, or mock)",
                ));
            }
            if supported.contains(&p.as_str()) && !cleaned.contains(&p) {
                cleaned.push(p);
            }
        }
    }
    if auto || cleaned.is_empty() {
        cleaned = default_providers_for_os(os, no_mock);
    } else if no_mock && cleaned.len() > 1 {
        cleaned.retain(|p| p != "mock");
    }
    Ok(cleaned)
}

fn validate_command_path(
    state: &AppState,
    is_peer: bool,
    raw: Option<&str>,
) -> ApiResult<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() > 512 || trimmed.chars().any(char::is_control) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_command_path",
            "Invalid Simfarm command path",
        ));
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let Some(home) = dirs::home_dir() else {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_command_path",
                "Home directory unavailable",
            ));
        };
        home.join(rest)
    } else {
        Path::new(trimmed).to_path_buf()
    };
    if !expanded.is_absolute() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_command_path",
            "Custom Simfarm path must be absolute or start with ~/",
        ));
    }
    let canonical = expanded.canonicalize().map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "command_path_not_found",
            "Custom Simfarm path does not exist",
        )
    })?;
    if is_peer
        && !crate::fleet::command_directories::allows(
            &canonical,
            dirs::home_dir().as_deref(),
            &state.config.fleet.command_roots,
        )
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_directory",
            "Custom Simfarm path is outside this computer's allowed command directories",
        ));
    }
    if canonical.is_dir() {
        let entry = canonical.join("src").join("main.ts");
        let dist = canonical.join("dist").join("main.js");
        if entry.is_file() {
            return Ok(Some(entry.to_string_lossy().into_owned()));
        }
        if dist.is_file() {
            return Ok(Some(dist.to_string_lossy().into_owned()));
        }
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_command_path",
            "Directory does not contain src/main.ts or dist/main.js",
        ));
    }
    Ok(Some(canonical.to_string_lossy().into_owned()))
}

fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn build_simfarm_launch_command(
    port: u16,
    providers: &[String],
    android_max_size: Option<u32>,
    command_path: Option<&str>,
) -> String {
    let providers_csv = providers.join(",");
    let mut flags = format!("--host 127.0.0.1 --port {port} --providers {providers_csv}");
    if let Some(max_size) = android_max_size {
        let clamped = max_size.clamp(320, 4096);
        flags.push_str(&format!(" --android-max-size {clamped}"));
    }

    if cfg!(windows) {
        if let Some(custom) = command_path {
            let escaped = custom.replace('\'', "''");
            if custom.ends_with(".ts") || custom.ends_with(".js") {
                return format!("& node '{escaped}' {flags}");
            }
            return format!("& '{escaped}' {flags}");
        }
        return format!(
            "if (Get-Command simfarm -ErrorAction SilentlyContinue) {{ simfarm {flags} }} elseif (Get-Command bunx -ErrorAction SilentlyContinue) {{ bunx simfarm {flags} }} else {{ npx --yes simfarm {flags} }}"
        );
    }

    let path_augment =
        r#"export PATH="$HOME/.bun/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH""#;
    if let Some(custom) = command_path {
        let quoted = posix_single_quote(custom);
        if custom.ends_with(".ts") || custom.ends_with(".js") {
            return format!("{path_augment}; exec node {quoted} {flags}");
        }
        return format!("{path_augment}; exec {quoted} {flags}");
    }

    format!(
        "{path_augment}; \
         if command -v simfarm >/dev/null 2>&1; then exec simfarm {flags}; \
         elif [ -f \"$HOME/Work/simfarm/src/main.ts\" ] && command -v node >/dev/null 2>&1; then cd \"$HOME/Work/simfarm\" && exec node src/main.ts {flags}; \
         elif [ -f \"$HOME/simfarm/src/main.ts\" ] && command -v node >/dev/null 2>&1; then cd \"$HOME/simfarm\" && exec node src/main.ts {flags}; \
         elif command -v bunx >/dev/null 2>&1; then exec bunx simfarm {flags}; \
         else exec npx --yes simfarm {flags}; fi"
    )
}

/// `POST /api/simfarm/{port}/start`
async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(port): AxumPath<u16>,
    body: Result<Json<StartBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(mut body) = body.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid Simfarm start payload",
        )
    })?;
    if !is_local_machine(body.machine.as_deref()) {
        let machine = body.machine.take().unwrap_or_default();
        let peer = resolve_target_peer(&state, &headers, &machine).await?;
        let client = PeerClient::for_peer(&peer).map_err(|_| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "peer_unreachable",
                "Failed to build peer client",
            )
        })?;
        let forward_body = json!({
            "providers": body.providers,
            "no_mock": body.no_mock,
            "android_max_size": body.android_max_size,
            "command_path": body.command_path,
        });
        let mut res = client
            .json(
                Method::POST,
                &format!("/api/simfarm/{port}/start"),
                Some(&forward_body),
            )
            .await
            .map_err(|e| map_peer_error(&peer, e))?;
        res["machine"] = json!(peer.name);
        res["machine_id"] = json!(peer.server_id);
        return Ok(Json(res));
    }

    let caller = admit_caller(&state, &headers)?;
    let port = validate_port(&state, port)?;
    if let Ok(health) = probe_local_simfarm_health(port).await {
        return Ok(Json(json!({
            "ok": true,
            "already_running": true,
            "machine": "local",
            "port": port,
            "health": health,
        })));
    }

    let os = std::env::consts::OS;
    let providers = normalize_providers(&body.providers, os, body.no_mock)?;
    let is_peer = caller.kind == DeviceKind::Gateway;
    let command_path = validate_command_path(&state, is_peer, body.command_path.as_deref())?;
    let principal = caller_principal(&caller);
    let name = task_name(port);

    // If a managed start task is already warming up, wait briefly for /healthz.
    if let Ok(existing) = state.tasks.named_commands(&principal, Some(&name)).await {
        if let Some(active) = existing.first().filter(|t| !t.state.is_terminal()) {
            for _ in 0..20 {
                if let Ok(health) = probe_local_simfarm_health(port).await {
                    return Ok(Json(json!({
                        "ok": true,
                        "already_running": true,
                        "machine": "local",
                        "port": port,
                        "task_id": active.id.0,
                        "health": health,
                    })));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let tail = state
                .tasks
                .poll_once(&state, active)
                .await
                .ok()
                .map(|h| h.stdout_tail);
            return Ok(Json(json!({
                "ok": false,
                "machine": "local",
                "port": port,
                "task_id": active.id.0,
                "stdout_tail": tail,
                "message": "Simfarm command is still starting; check stdout_tail for progress.",
            })));
        }
    }

    let Some(home) = dirs::home_dir() else {
        return Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "home_unavailable",
            "Home directory unavailable",
        ));
    };
    let command = build_simfarm_launch_command(
        port,
        &providers,
        body.android_max_size,
        command_path.as_deref(),
    );
    let by = Requested {
        forwarding: crate::tasks::domain::ForwardingContext::Unknown,
        by: principal,
        origin: if is_peer {
            TaskOrigin::Peer
        } else {
            TaskOrigin::Device
        },
        parent: None,
        name: Some(caller.name),
        server_id: caller.server_id,
    };
    let run_req = crate::tasks::run_command::RunRequest {
        cwd: home,
        command,
        timeout: Duration::from_secs(25),
        client_ref: None,
        name: Some(name),
        ready: Some("protocol".into()),
    };
    let handle = state.tasks.run(&state, by, run_req).await.map_err(|err| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "simfarm_launch_failed",
            &format!("Could not start Simfarm terminal task: {err}"),
        )
    })?;

    let mut health = None;
    for _ in 0..15 {
        if let Ok(h) = probe_local_simfarm_health(port).await {
            health = Some(h);
            break;
        }
        if handle.task.state.is_terminal() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    Ok(Json(json!({
        "ok": health.is_some(),
        "already_running": false,
        "machine": "local",
        "port": port,
        "providers": providers,
        "task_id": handle.task.id.0,
        "ready": handle.ready || health.is_some(),
        "exit_code": handle.exit_code,
        "stdout_tail": handle.stdout_tail,
        "health": health,
    })))
}

/// `POST /api/simfarm/{port}/stop`
async fn stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(port): AxumPath<u16>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    let mut parsed = if body.is_empty() || body.iter().all(u8::is_ascii_whitespace) {
        StopBody::default()
    } else {
        serde_json::from_slice::<StopBody>(&body).map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid Simfarm stop payload",
            )
        })?
    };

    if !is_local_machine(parsed.machine.as_deref()) {
        let machine = parsed.machine.take().unwrap_or_default();
        let peer = resolve_target_peer(&state, &headers, &machine).await?;
        let client = PeerClient::for_peer(&peer).map_err(|_| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "peer_unreachable",
                "Failed to build peer client",
            )
        })?;
        let mut res = client
            .json(
                Method::POST,
                &format!("/api/simfarm/{port}/stop"),
                Some(&json!({})),
            )
            .await
            .map_err(|e| map_peer_error(&peer, e))?;
        res["machine"] = json!(peer.name);
        res["machine_id"] = json!(peer.server_id);
        return Ok(Json(res));
    }

    let caller = admit_caller(&state, &headers)?;
    let port = validate_port(&state, port)?;
    let principal = caller_principal(&caller);
    let name = task_name(port);
    let mut stopped_task_id: Option<String> = None;

    if let Ok(found) = state.tasks.named_commands(&principal, Some(&name)).await {
        for task in found.into_iter().filter(|t| !t.state.is_terminal()) {
            let tid = TaskId(task.id.0.clone());
            if state.tasks.cancel(&state, &principal, &tid).await.is_ok() {
                stopped_task_id = Some(tid.0);
            }
        }
    }

    if stopped_task_id.is_some() {
        for _ in 0..15 {
            if probe_local_simfarm_health(port).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    let still_running = probe_local_simfarm_health(port).await.is_ok();
    Ok(Json(json!({
        "ok": true,
        "machine": "local",
        "port": port,
        "stopped_task_id": stopped_task_id,
        "still_running": still_running,
    })))
}

/// `GET /api/simfarm/{port}/ws[?machine=<peer>]`
async fn ws_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(port): AxumPath<u16>,
    Query(query): Query<MachineQuery>,
    stream_crypto: Option<Extension<EncryptedStreamContext>>,
    ws: WebSocketUpgrade,
) -> Response {
    let stream_ctx = stream_crypto.map(|Extension(ctx)| ctx);

    if !is_local_machine(query.machine.as_deref()) {
        let device_id = match require_device(&state, &headers) {
            Ok(id) => id,
            Err(err) => return err.into_response(),
        };
        let machine = query.machine.as_deref().unwrap_or_default();
        let peer = match resolve_target_peer(&state, &headers, machine).await {
            Ok(p) => p,
            Err(err) => return err.into_response(),
        };
        let client = match PeerClient::for_peer(&peer) {
            Ok(c) => c,
            Err(_) => {
                return api_error(
                    StatusCode::BAD_GATEWAY,
                    "peer_unreachable",
                    "Failed to build peer client",
                )
                .into_response()
            }
        };
        let (peer_ws, peer_codec) = match client.open_simfarm_socket(port).await {
            Ok(pair) => pair,
            Err(err) => return map_peer_error(&peer, err).into_response(),
        };
        return ws
            .max_message_size(MAX_WS_FRAME_BYTES)
            .max_frame_size(MAX_WS_FRAME_BYTES)
            .on_upgrade(move |client_ws| {
                bridge_peer_simfarm(state, device_id, stream_ctx, client_ws, peer_ws, peer_codec)
            });
    }

    let caller = match admit_caller(&state, &headers) {
        Ok(c) => c,
        Err(err) => return err.into_response(),
    };
    let port = match validate_port(&state, port) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    match probe_local_simfarm_health(port).await {
        Ok(_) => {}
        Err("not_simfarm") => {
            return api_error(
                StatusCode::CONFLICT,
                "port_not_simfarm",
                "Another non-Simfarm service is listening on that port",
            )
            .into_response()
        }
        Err(_) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "simfarm_not_running",
                "Simfarm is not running on this computer",
            )
            .into_response()
        }
    }

    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_FRAME_BYTES))
        .max_frame_size(Some(MAX_WS_FRAME_BYTES));
    let upstream_url = format!("ws://127.0.0.1:{port}/v1");
    let (upstream_ws, _) = match tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async_with_config(upstream_url, Some(config), true),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        _ => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                "simfarm_ws_failed",
                "Could not connect to local Simfarm /v1 WebSocket",
            )
            .into_response()
        }
    };

    ws.max_message_size(MAX_WS_FRAME_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |client_ws| {
            bridge_local_simfarm(state, caller.device_id, stream_ctx, client_ws, upstream_ws)
        })
}

async fn send_client_ws(socket: &mut WebSocket, msg: Message) -> bool {
    tokio::time::timeout(SEND_TIMEOUT, socket.send(msg))
        .await
        .is_ok_and(|res| res.is_ok())
}

async fn bridge_local_simfarm(
    state: AppState,
    device_id: String,
    stream_ctx: Option<EncryptedStreamContext>,
    mut client_ws: WebSocket,
    mut upstream_ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let mut server_codec = if let Some(ctx) = &stream_ctx {
        let cid = uuid::Uuid::new_v4().to_string();
        let Ok((codec, handshake)) = transport::BinaryStreamServerCodec::new(
            &ctx.material,
            &ctx.request_aad,
            &ctx.request_nonce,
            &cid,
        ) else {
            return;
        };
        if !send_client_ws(&mut client_ws, Message::Text(handshake.into())).await {
            return;
        }
        Some(codec)
    } else {
        None
    };

    let mut recheck = tokio::time::interval(STREAM_DEVICE_RECHECK_INTERVAL);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = recheck.tick().await;

    loop {
        tokio::select! {
            _ = recheck.tick() => {
                if !device_id.is_empty()
                    && device_id != "local-desktop"
                    && !still_paired(&state, &device_id)
                {
                    break;
                }
            }
            from_client = client_ws.recv() => {
                let Some(Ok(msg)) = from_client else { break };
                match msg {
                    Message::Binary(bytes) => {
                        let raw = if let Some(codec) = &mut server_codec {
                            let Ok(opened) = codec.open_binary(&bytes) else { break };
                            opened
                        } else {
                            bytes.to_vec()
                        };
                        if tokio::time::timeout(
                            SEND_TIMEOUT,
                            upstream_ws.send(tungstenite::Message::Binary(raw.into())),
                        )
                        .await
                        .map_or(true, |r| r.is_err())
                        {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    Message::Ping(p) => {
                        if !send_client_ws(&mut client_ws, Message::Pong(p)).await {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            from_upstream = upstream_ws.next() => {
                let Some(Ok(msg)) = from_upstream else { break };
                match msg {
                    tungstenite::Message::Binary(bytes) => {
                        let wire = if let Some(codec) = &mut server_codec {
                            let Ok(sealed) = codec.seal_binary(&bytes) else { break };
                            sealed
                        } else {
                            bytes.to_vec()
                        };
                        if !send_client_ws(&mut client_ws, Message::Binary(wire.into())).await {
                            break;
                        }
                    }
                    tungstenite::Message::Close(_) => break,
                    tungstenite::Message::Ping(p) => {
                        let _ = upstream_ws.send(tungstenite::Message::Pong(p)).await;
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = upstream_ws.close(None).await;
    let _ = client_ws.close().await;
}

async fn bridge_peer_simfarm(
    state: AppState,
    device_id: String,
    stream_ctx: Option<EncryptedStreamContext>,
    mut client_ws: WebSocket,
    mut peer_ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    mut peer_codec: Option<transport::BinaryStreamClientCodec>,
) {
    let mut server_codec = if let Some(ctx) = &stream_ctx {
        let cid = uuid::Uuid::new_v4().to_string();
        let Ok((codec, handshake)) = transport::BinaryStreamServerCodec::new(
            &ctx.material,
            &ctx.request_aad,
            &ctx.request_nonce,
            &cid,
        ) else {
            return;
        };
        if !send_client_ws(&mut client_ws, Message::Text(handshake.into())).await {
            return;
        }
        Some(codec)
    } else {
        None
    };

    let mut recheck = tokio::time::interval(STREAM_DEVICE_RECHECK_INTERVAL);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = recheck.tick().await;

    loop {
        tokio::select! {
            _ = recheck.tick() => {
                if !device_id.is_empty()
                    && device_id != "local-desktop"
                    && !still_paired(&state, &device_id)
                {
                    break;
                }
            }
            from_client = client_ws.recv() => {
                let Some(Ok(msg)) = from_client else { break };
                match msg {
                    Message::Binary(bytes) => {
                        let raw = if let Some(codec) = &mut server_codec {
                            let Ok(opened) = codec.open_binary(&bytes) else { break };
                            opened
                        } else {
                            bytes.to_vec()
                        };
                        let to_peer = if let Some(pcodec) = &mut peer_codec {
                            let Ok(sealed) = pcodec.seal_binary(&raw) else { break };
                            sealed
                        } else {
                            raw
                        };
                        if tokio::time::timeout(
                            SEND_TIMEOUT,
                            peer_ws.send(tungstenite::Message::Binary(to_peer.into())),
                        )
                        .await
                        .map_or(true, |r| r.is_err())
                        {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    Message::Ping(p) => {
                        if !send_client_ws(&mut client_ws, Message::Pong(p)).await {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            from_peer = peer_ws.next() => {
                let Some(Ok(msg)) = from_peer else { break };
                match msg {
                    tungstenite::Message::Binary(bytes) => {
                        let raw = if let Some(pcodec) = &mut peer_codec {
                            let Ok(opened) = pcodec.open_binary(&bytes) else { break };
                            opened
                        } else {
                            bytes.to_vec()
                        };
                        let to_client = if let Some(codec) = &mut server_codec {
                            let Ok(sealed) = codec.seal_binary(&raw) else { break };
                            sealed
                        } else {
                            raw
                        };
                        if !send_client_ws(&mut client_ws, Message::Binary(to_client.into())).await {
                            break;
                        }
                    }
                    tungstenite::Message::Close(_) => break,
                    tungstenite::Message::Ping(p) => {
                        let _ = peer_ws.send(tungstenite::Message::Pong(p)).await;
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = peer_ws.close(None).await;
    let _ = client_ws.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{named, output_state, peer_router, serve, FakeHerdr};
    use crate::TransportEncryptionMode;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    async fn spawn_mock_simfarm_server() -> u16 {
        let app = Router::new()
            .route(
                "/healthz",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "uptime": 12.5,
                        "devices": 2,
                        "booted": 1,
                        "sessions": 0,
                    }))
                }),
            )
            .route(
                "/devices",
                get(|| async {
                    Json(json!({
                        "devices": [
                            {
                                "id": "ios:test-iphone",
                                "kind": "ios",
                                "name": "iPhone 17 Pro",
                                "state": "booted",
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/v1",
                get(|ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket| async move {
                        // Push initial EVENT devices frame (channel 0x04)
                        let mut initial = vec![0x04];
                        initial.extend_from_slice(
                            br#"{"ev":"devices","devices":[{"id":"ios:test-iphone","state":"booted"}]}"#,
                        );
                        let _ = socket.send(Message::Binary(initial.into())).await;
                        // Echo incoming binary frames prefixed with 0x01 VIDEO tag for round-trip verification
                        while let Some(Ok(Message::Binary(data))) = socket.recv().await {
                            let mut reply = vec![0x01, 0x00, 0x04];
                            reply.extend_from_slice(&data);
                            if socket.send(Message::Binary(reply.into())).await.is_err() {
                                break;
                            }
                        }
                    })
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        port
    }

    async fn spawn_non_simfarm_http_server() -> u16 {
        let app = Router::new().route(
            "/healthz",
            get(|| async { Json(json!({ "status": "unrelated_internal_service" })) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        port
    }

    async fn call_json(
        state: &AppState,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let payload = if let Some(b) = body {
            builder = builder.header("content-type", "application/json");
            Body::from(b.to_string())
        } else {
            Body::empty()
        };
        let resp = peer_router(state.clone())
            .oneshot(builder.body(payload).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn rejects_privileged_ports_gateway_port_and_non_simfarm_loopback_services() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mut state = output_state(&herdr);
        state.config.listen = "127.0.0.1:23847".into();

        // Privileged port < 1024 refused
        let (st, body) = call_json(&state, "GET", "/api/simfarm/80/status", "token", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

        // Gateway's own listen port refused
        let (st, body) = call_json(&state, "GET", "/api/simfarm/23847/status", "token", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

        // Non-Simfarm loopback listener cannot be scraped via /devices or /ws
        let foreign_port = spawn_non_simfarm_http_server().await;
        let (st, status_json) = call_json(
            &state,
            "GET",
            &format!("/api/simfarm/{foreign_port}/status"),
            "token",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(status_json["running"], false);

        let (st, dev_json) = call_json(
            &state,
            "GET",
            &format!("/api/simfarm/{foreign_port}/devices"),
            "token",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{dev_json}");
        assert_eq!(dev_json["error"]["code"], "port_not_simfarm");
    }

    #[tokio::test]
    async fn bridges_status_devices_and_binary_ws_across_e2ee_paired_gateways() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let sim_port = spawn_mock_simfarm_server().await;

        let mut mini = named(output_state(&herdr), "srv-mini", "mini");
        mini.config.transport_encryption = TransportEncryptionMode::Required;
        let transport_key = crate::generate_token();
        let mut peer_dev = crate::test_support::test_peer_device("coding-gw", "peer-secret-tok");
        peer_dev.server_id = Some("srv-coding".into());
        peer_dev.transport_key = Some(transport_key.clone());
        mini.devices.lock().unwrap().push(peer_dev);
        let mini_url = serve(peer_router(mini.clone())).await;

        let coding = named(output_state(&herdr), "srv-coding", "coding");
        let now = now_ms();
        coding
            .peers
            .store_for_test(Peer {
                peer_id: "p-mini".into(),
                server_id: "srv-mini".into(),
                name: "mini".into(),
                url: mini_url,
                token: "peer-secret-tok".into(),
                device_id: "coding-gw".into(),
                transport_key: Some(transport_key),
                transport_min_version: 2,
                added_ms: now,
                last_seen_ms: Some(now),
                capabilities: vec![CAPABILITY.into()],
                manifest: None,
                unauthorized: false,
            })
            .await;
        let coding_url = serve(peer_router(coding.clone())).await;

        // 1. Status forwarded over sealed peer link
        let (st, remote_status) = call_json(
            &coding,
            "GET",
            &format!("/api/simfarm/{sim_port}/status?machine=mini"),
            "token",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{remote_status}");
        assert_eq!(remote_status["running"], true);
        assert_eq!(remote_status["machine"], "mini");
        assert_eq!(remote_status["health"]["booted"], 1);

        // 2. Devices forwarded over sealed peer link
        let (st, remote_devices) = call_json(
            &coding,
            "GET",
            &format!("/api/simfarm/{sim_port}/devices?machine=mini"),
            "token",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{remote_devices}");
        assert_eq!(remote_devices["devices"][0]["id"], "ios:test-iphone");

        // 3. Raw binary WebSocket frames tunnel end-to-end (coding <-> sealed E2EE <-> mini <-> 127.0.0.1:sim_port/v1)
        let ws_endpoint = format!(
            "{}/api/simfarm/{sim_port}/ws?machine=mini",
            coding_url.replace("http://", "ws://")
        );
        let mut req =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
                ws_endpoint,
            )
            .unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer token".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        let first = ws.next().await.unwrap().unwrap();
        let tungstenite::Message::Binary(initial) = first else {
            panic!("expected binary EVENT frame from simfarm, got {first:?}");
        };
        assert_eq!(initial[0], 0x04);
        let ev_json: Value = serde_json::from_slice(&initial[1..]).unwrap();
        assert_eq!(ev_json["ev"], "devices");

        // Send binary INPUT frame (0x02) and receive binary VIDEO echo (0x01)
        let touch = vec![0x02, 0x00, 0x10, 0x00, 0x3f, 0x00, 0x00, 0x00];
        ws.send(tungstenite::Message::Binary(touch.clone().into()))
            .await
            .unwrap();
        let echoed = ws.next().await.unwrap().unwrap();
        let tungstenite::Message::Binary(reply) = echoed else {
            panic!("expected binary VIDEO frame");
        };
        assert_eq!(&reply[..3], &[0x01, 0x00, 0x04]);
        assert_eq!(&reply[3..], touch.as_slice());
        let _ = ws.close(None).await;
    }
}
