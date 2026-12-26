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

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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
        .route("/api/simfarm/computers", get(computers))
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

fn normalize_os_name(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("macos") || lower.contains("darwin") {
        Some("macos")
    } else if lower.contains("windows")
        || lower.contains("mingw")
        || lower.contains("msys")
        || lower.contains("cygwin")
        || lower == "win32"
    {
        Some("windows")
    } else if lower.contains("linux") {
        Some("linux")
    } else {
        None
    }
}

fn supported_providers_for_os(os: &str) -> &'static [&'static str] {
    match normalize_os_name(os).unwrap_or(os) {
        "macos" => &["ios", "android", "wechat", "mock"],
        "windows" => &["android", "wechat", "mock"],
        _ => &["android", "mock"],
    }
}

fn default_providers_for_os(os: &str, no_mock: bool) -> Vec<String> {
    let mut list: Vec<String> = match normalize_os_name(os).unwrap_or(os) {
        "macos" => vec!["ios".into(), "android".into(), "wechat".into()],
        "windows" => vec!["android".into(), "wechat".into()],
        _ => vec!["android".into()],
    };
    if !no_mock || list.is_empty() {
        list.push("mock".into());
    }
    list
}

/// True when `ip` is loopback (`127.0.0.0/8`, `::1`), RFC1918 private LAN
/// (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), Tailscale / RFC6598 CGNAT
/// (`100.64.0.0/10`), or IPv6 ULA (`fc00::/7`, including Tailscale `fd7a:115c:a1e0::/48`).
/// Never returns true for a public internet IP.
pub(crate) fn is_private_or_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || oct[0] == 10
                || (oct[0] == 172 && (16..=31).contains(&oct[1]))
                || (oct[0] == 192 && oct[1] == 168)
                || (oct[0] == 100 && (oct[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_or_tailscale_ip(IpAddr::V4(mapped));
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

pub(crate) fn extract_url_host(raw_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.trim_matches(['[', ']']);
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

async fn resolve_private_peer_ip(peer_url: &str) -> Option<IpAddr> {
    let parsed = reqwest::Url::parse(peer_url.trim()).ok()?;
    let host = parsed.host_str()?.trim_matches(['[', ']']);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_private_or_tailscale_ip(ip).then_some(ip);
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_millis(1500),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .ok()?
    .ok()?
    .collect();
    if addrs.is_empty() || !addrs.iter().all(|a| is_private_or_tailscale_ip(a.ip())) {
        return None;
    }
    addrs
        .iter()
        .map(SocketAddr::ip)
        .find(IpAddr::is_ipv4)
        .or_else(|| addrs.first().map(SocketAddr::ip))
}

fn format_ip_for_url(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

fn format_http_origin(ip: IpAddr, port: u16) -> String {
    format!("http://{}:{port}", format_ip_for_url(ip))
}

fn format_ws_v1_url(ip: IpAddr, port: u16) -> String {
    format!("ws://{}:{port}/v1", format_ip_for_url(ip))
}

fn looks_like_opaque_uuid(raw: &str) -> bool {
    let s = raw.trim();
    let core = s
        .strip_prefix("srv-")
        .or_else(|| s.strip_prefix("p-"))
        .unwrap_or(s);
    let parts: Vec<&str> = core.split('-').collect();
    if parts.len() == 5
        && parts[0].len() == 8
        && parts[1].len() == 4
        && parts[2].len() == 4
        && parts[3].len() == 4
        && parts[4].len() == 12
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return true;
    }
    core.len() >= 24 && core.chars().all(|c| c.is_ascii_hexdigit())
}

fn friendly_peer_name(peer: &Peer) -> String {
    let candidates = [
        Some(peer.name.as_str()),
        peer.manifest
            .as_ref()
            .and_then(|m| m.get("label"))
            .and_then(Value::as_str),
        peer.manifest
            .as_ref()
            .and_then(|m| m.get("hostname"))
            .and_then(Value::as_str),
    ];
    for c in candidates.into_iter().flatten() {
        let trimmed = c.trim().trim_end_matches(".local").trim();
        if !trimmed.is_empty()
            && !matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "local" | "self" | "all"
            )
            && !looks_like_opaque_uuid(trimmed)
        {
            return trimmed.to_owned();
        }
    }
    if let Some(host) = extract_url_host(&peer.url) {
        if host.parse::<IpAddr>().is_err() {
            let short = host.split('.').next().unwrap_or(&host).trim();
            if !short.is_empty() && !looks_like_opaque_uuid(short) {
                return short.to_owned();
            }
        } else {
            return format!("Paired Computer ({host})");
        }
    }
    peer.name.clone()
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

/// Probe `http://{ip}:{port}/healthz` and verify that the listener is a
/// genuine `simfarm` server before exposing `/devices` or upgrading `/v1`.
pub(crate) async fn probe_simfarm_health_at(ip: IpAddr, port: u16) -> Result<Value, &'static str> {
    let client = reqwest::Client::builder()
        .timeout(HEALTH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| "client_error")?;
    let resp = client
        .get(format!("{}/healthz", format_http_origin(ip, port)))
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

/// Probe `http://127.0.0.1:{port}/healthz` and verify that the listener is a
/// genuine `simfarm` server before exposing `/devices` or upgrading `/v1`.
pub(crate) async fn probe_local_simfarm_health(port: u16) -> Result<Value, &'static str> {
    probe_simfarm_health_at(IpAddr::V4(Ipv4Addr::LOCALHOST), port).await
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

async fn probe_peer_os(state: &AppState, peer: &Peer, client: &PeerClient) -> String {
    if let Some(cached) = peer
        .manifest
        .as_ref()
        .and_then(|m| m.get("os"))
        .and_then(Value::as_str)
        .and_then(normalize_os_name)
    {
        return cached.to_owned();
    }
    if let Ok(Ok(manifest)) = tokio::time::timeout(
        Duration::from_millis(2500),
        client.json(Method::GET, "/api/fleet/self", None),
    )
    .await
    {
        if let Some(os) = manifest
            .get("os")
            .and_then(Value::as_str)
            .and_then(normalize_os_name)
        {
            let _ = state;
            return os.to_owned();
        }
    }
    let uname_body = json!({
        "kind": "command",
        "cwd": "~",
        "timeout_s": 5,
        "command": "uname -s",
    });
    if let Ok(Ok(ans)) = tokio::time::timeout(
        Duration::from_secs(7),
        client.json(Method::POST, "/api/tasks", Some(&uname_body)),
    )
    .await
    {
        if let Some(tail) = ans.get("stdout_tail").and_then(Value::as_str) {
            if let Some(os) = normalize_os_name(tail) {
                return os.to_owned();
            }
        }
    }
    "linux".to_owned()
}

fn validate_remote_command_path_syntax(raw: Option<&str>) -> ApiResult<Option<String>> {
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
    if !trimmed.starts_with('/') && !trimmed.starts_with("~/") {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_command_path",
            "Custom Simfarm path must be absolute or start with ~/",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

pub(crate) fn build_remote_detached_stop_snippet(port: u16) -> String {
    format!(
        r#"CACHE_DIR="$HOME/.cache/muqun-simfarm"
PIDFILE="$CACHE_DIR/simfarm-{port}.pid"
if [ -f "$PIDFILE" ]; then
  OLD_PID=$(tr -d '[:space:]' < "$PIDFILE" 2>/dev/null || true)
  case "$OLD_PID" in
    ''|*[!0-9]*) OLD_PID="" ;;
  esac
  if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
    OLD_CMD=$(ps -p "$OLD_PID" -o command= 2>/dev/null || ps -p "$OLD_PID" -o args= 2>/dev/null || true)
    case "$OLD_CMD" in
      *simfarm*|*main.ts*|*main.js*|*node*|*bun*)
        kill -TERM -"$OLD_PID" 2>/dev/null || kill -TERM "$OLD_PID" 2>/dev/null || true
        i=0
        while [ "$i" -lt 15 ] && kill -0 "$OLD_PID" 2>/dev/null; do
          sleep 0.2
          i=$((i + 1))
        done
        if kill -0 "$OLD_PID" 2>/dev/null; then
          kill -KILL -"$OLD_PID" 2>/dev/null || kill -KILL "$OLD_PID" 2>/dev/null || true
        fi
        ;;
    esac
  fi
  rm -f "$PIDFILE"
fi"#
    )
}

pub(crate) fn build_remote_detached_start_script(
    bind_host: &str,
    health_origin: &str,
    port: u16,
    providers: &[String],
    android_max_size: Option<u32>,
    command_path: Option<&str>,
) -> String {
    let providers_csv = providers.join(",");
    let host_q = posix_single_quote(bind_host);
    let prov_q = posix_single_quote(&providers_csv);
    let mut flag_args = format!("--host {host_q} --port {port} --providers {prov_q}");
    if let Some(max_size) = android_max_size {
        let clamped = max_size.clamp(320, 4096);
        flag_args.push_str(&format!(" --android-max-size {clamped}"));
    }
    let stop_old = build_remote_detached_stop_snippet(port);
    let health_url_q = posix_single_quote(&format!("{health_origin}/healthz"));

    let resolve_cmd = if let Some(custom) = command_path {
        let custom_expr = if let Some(rest) = custom.strip_prefix("~/") {
            format!("\"$HOME\"/{}", posix_single_quote(rest))
        } else {
            posix_single_quote(custom)
        };
        format!(
            r#"CUSTOM_PATH={custom_expr}
if [ -d "$CUSTOM_PATH" ]; then
  if [ -f "$CUSTOM_PATH/src/main.ts" ] && command -v node >/dev/null 2>&1; then
    LAUNCH_CWD="$CUSTOM_PATH"; CMD_BIN=$(command -v node); set -- src/main.ts {flag_args}
  elif [ -f "$CUSTOM_PATH/dist/main.js" ] && command -v node >/dev/null 2>&1; then
    LAUNCH_CWD="$CUSTOM_PATH"; CMD_BIN=$(command -v node); set -- dist/main.js {flag_args}
  else
    echo "Custom Simfarm directory lacks src/main.ts or dist/main.js" >&2; exit 2
  fi
elif [ -f "$CUSTOM_PATH" ]; then
  case "$CUSTOM_PATH" in
    *.ts|*.js)
      CMD_BIN=$(command -v node || command -v bun || true)
      if [ -z "$CMD_BIN" ]; then echo "Node.js or Bun is required to run $CUSTOM_PATH" >&2; exit 127; fi
      set -- "$CUSTOM_PATH" {flag_args}
      ;;
    *)
      CMD_BIN="$CUSTOM_PATH"; set -- {flag_args}
      ;;
  esac
else
  echo "Custom Simfarm path not found: $CUSTOM_PATH" >&2; exit 2
fi"#
        )
    } else {
        format!(
            r#"if command -v simfarm >/dev/null 2>&1; then
  CMD_BIN=$(command -v simfarm); set -- {flag_args}
elif [ -f "$HOME/Work/simfarm/src/main.ts" ] && command -v node >/dev/null 2>&1; then
  LAUNCH_CWD="$HOME/Work/simfarm"; CMD_BIN=$(command -v node); set -- src/main.ts {flag_args}
elif [ -f "$HOME/simfarm/src/main.ts" ] && command -v node >/dev/null 2>&1; then
  LAUNCH_CWD="$HOME/simfarm"; CMD_BIN=$(command -v node); set -- src/main.ts {flag_args}
elif command -v bunx >/dev/null 2>&1; then
  CMD_BIN=$(command -v bunx); set -- simfarm {flag_args}
elif command -v npx >/dev/null 2>&1; then
  CMD_BIN=$(command -v npx); set -- --yes simfarm {flag_args}
else
  echo "Simfarm requires simfarm, Node.js (npx), or Bun (bunx) on this computer." >&2; exit 127
fi"#
        )
    };

    format!(
        r#"export PATH="$HOME/.local/share/mise/shims:$HOME/.volta/bin:$HOME/.asdf/shims:$HOME/.bun/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$HOME/Library/Android/sdk/platform-tools:$HOME/Android/Sdk/platform-tools:$PATH"
if ! command -v node >/dev/null 2>&1 && [ -d "$HOME/.nvm/versions/node" ]; then
  NVM_BIN=$(ls -1d "$HOME/.nvm/versions/node"/*/bin 2>/dev/null | tail -n 1)
  [ -n "$NVM_BIN" ] && export PATH="$NVM_BIN:$PATH"
fi
CACHE_DIR="$HOME/.cache/muqun-simfarm"
mkdir -p "$CACHE_DIR"
PIDFILE="$CACHE_DIR/simfarm-{port}.pid"
LOGFILE="$CACHE_DIR/simfarm-{port}.log"
if command -v curl >/dev/null 2>&1 && curl -fsS --max-time 2 {health_url_q} 2>/dev/null | grep -q '"booted"'; then
  echo "MGSIMFARM_ALREADY_RUNNING"
  exit 0
fi
{stop_old}
: > "$LOGFILE"
LAUNCH_CWD="$HOME"
{resolve_cmd}
SPAWNER=""
if command -v node >/dev/null 2>&1; then SPAWNER=$(command -v node);
elif command -v bun >/dev/null 2>&1; then SPAWNER=$(command -v bun); fi
if [ -n "$SPAWNER" ]; then
  "$SPAWNER" -e 'const fs=require("node:fs"),{{spawn}}=require("node:child_process"),[pf,lf,cwd,bin,...args]=process.argv.slice(1),out=fs.openSync(lf,"a"),c=spawn(bin,args,{{cwd,detached:true,stdio:["ignore",out,out]}});c.unref();fs.writeFileSync(pf,String(c.pid)+"\n");' "$PIDFILE" "$LOGFILE" "$LAUNCH_CWD" "$CMD_BIN" "$@"
else
  ( cd "$LAUNCH_CWD" && trap "" HUP && nohup "$CMD_BIN" "$@" </dev/null >>"$LOGFILE" 2>&1 & echo $! >"$PIDFILE" )
fi
NEW_PID=$(tr -d '[:space:]' < "$PIDFILE" 2>/dev/null || true)
i=0
while [ "$i" -lt 24 ]; do
  if command -v curl >/dev/null 2>&1 && curl -fsS --max-time 1 {health_url_q} 2>/dev/null | grep -q '"booted"'; then
    echo "MGSIMFARM_READY pid=$NEW_PID"
    exit 0
  fi
  if [ -n "$NEW_PID" ] && ! kill -0 "$NEW_PID" 2>/dev/null; then
    echo "MGSIMFARM_FAILED"
    tail -n 30 "$LOGFILE" 2>/dev/null || true
    rm -f "$PIDFILE"
    exit 1
  fi
  sleep 0.25
  i=$((i + 1))
done
echo "MGSIMFARM_WARMING pid=$NEW_PID"
exit 0"#
    )
}

/// `GET /api/simfarm/computers`
async fn computers(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let _ = require_device(&state, &headers)?;
    let local_os = normalize_os_name(std::env::consts::OS).unwrap_or("linux");
    let mut list = vec![json!({
        "id": "local",
        "server_id": state.config.server_id,
        "name": "This Computer",
        "label": state.current_label(),
        "isLocal": true,
        "online": true,
        "reachable": true,
        "os": local_os,
        "host": "127.0.0.1",
        "capabilities": [CAPABILITY],
        "privateNetwork": true,
        "source": "local",
    })];

    if let Ok(peers) = state.peers.list().await {
        let now = now_ms();
        let mut peer_entries: Vec<(bool, String, Value)> = Vec::new();
        for peer in peers {
            if peer.server_id == state.config.server_id {
                continue;
            }
            let online = state.peers.reachable(&peer, now);
            let name = friendly_peer_name(&peer);
            let os = peer
                .manifest
                .as_ref()
                .and_then(|m| m.get("os"))
                .and_then(Value::as_str)
                .and_then(normalize_os_name);
            let host = extract_url_host(&peer.url);
            let private_net = host
                .as_deref()
                .and_then(|h| h.parse::<IpAddr>().ok())
                .is_some_and(is_private_or_tailscale_ip);
            let item = json!({
                "id": peer.server_id,
                "peer_id": peer.peer_id,
                "server_id": peer.server_id,
                "name": name,
                "isLocal": false,
                "online": online,
                "reachable": online,
                "os": os,
                "host": host,
                "capabilities": peer.capabilities,
                "privateNetwork": private_net,
                "source": "gateway",
            });
            peer_entries.push((online, name.to_ascii_lowercase(), item));
        }
        peer_entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, item) in peer_entries {
            list.push(item);
        }
    }

    Ok(Json(json!({
        "local_server_id": state.config.server_id,
        "local_label": state.current_label(),
        "computers": list,
    })))
}

/// `GET /api/simfarm/{port}/status[?machine=<peer>]`
async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(port): AxumPath<u16>,
    Query(query): Query<MachineQuery>,
) -> ApiResult<Json<Value>> {
    if !is_local_machine(query.machine.as_deref()) {
        let port = validate_port(&state, port)?;
        let machine = query.machine.as_deref().unwrap_or_default();
        let peer = resolve_target_peer(&state, &headers, machine).await?;
        let display_name = friendly_peer_name(&peer);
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
                body["machine"] = json!(display_name);
                body["machine_id"] = json!(peer.server_id);
                body["transport_tier"] = json!("gateway_e2ee");
                return Ok(Json(body));
            }
            Err(PeerError::Refused { status: 404, .. }) => {
                if let Some(peer_ip) = resolve_private_peer_ip(&peer.url).await {
                    let os = probe_peer_os(&state, &peer, &client).await;
                    let health = probe_simfarm_health_at(peer_ip, port).await.ok();
                    return Ok(Json(json!({
                        "ok": true,
                        "machine": display_name,
                        "machine_id": peer.server_id,
                        "os": os,
                        "port": port,
                        "running": health.is_some(),
                        "supported_providers": supported_providers_for_os(&os),
                        "health": health,
                        "transport_tier": "peer_exec_lan",
                        "bind_host": peer_ip.to_string(),
                        "upstream_http": format_http_origin(peer_ip, port),
                        "upstream_ws": format_ws_v1_url(peer_ip, port),
                    })));
                }
                return Ok(Json(json!({
                    "ok": false,
                    "machine": display_name,
                    "machine_id": peer.server_id,
                    "port": port,
                    "running": false,
                    "upgrade_required": true,
                    "missing_capability": CAPABILITY,
                    "message": format!(
                        "{display_name} is paired over a public address and its Muqun Gateway predates {CAPABILITY}. Upgrade Muqun Gateway on {display_name} or configure an SSH tunnel."
                    ),
                })));
            }
            Err(err) => return Err(map_peer_error(&peer, err)),
        }
    }

    let caller = admit_caller(&state, &headers)?;
    let port = validate_port(&state, port)?;
    let os = normalize_os_name(std::env::consts::OS).unwrap_or(std::env::consts::OS);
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
        "transport_tier": "local",
    })))
}

async fn fetch_verified_simfarm_devices(
    ip: IpAddr,
    port: u16,
    booted_only: bool,
) -> ApiResult<Value> {
    match probe_simfarm_health_at(ip, port).await {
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
                "Simfarm is not running on that computer",
            ))
        }
    }
    let client = loopback_http(DEVICES_TIMEOUT)?;
    let origin = format_http_origin(ip, port);
    let url = if booted_only {
        format!("{origin}/devices?booted=1")
    } else {
        format!("{origin}/devices")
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
    read_bounded_json(resp, MAX_DEVICES_BYTES)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "simfarm_invalid_response",
                "Invalid JSON from Simfarm /devices",
            )
        })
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
        let port = validate_port(&state, port)?;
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
        match client.json(Method::GET, &path, None).await {
            Ok(res) => return Ok(Json(res)),
            Err(PeerError::Refused { status: 404, .. }) => {
                if let Some(peer_ip) = resolve_private_peer_ip(&peer.url).await {
                    let body = fetch_verified_simfarm_devices(peer_ip, port, booted_only).await?;
                    return Ok(Json(body));
                }
                return Err(map_peer_error(
                    &peer,
                    PeerError::Refused {
                        status: 404,
                        code: "not_found".into(),
                    },
                ));
            }
            Err(e) => return Err(map_peer_error(&peer, e)),
        }
    }

    let _caller = admit_caller(&state, &headers)?;
    let port = validate_port(&state, port)?;
    let body =
        fetch_verified_simfarm_devices(IpAddr::V4(Ipv4Addr::LOCALHOST), port, booted_only).await?;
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

    let path_augment = r#"export PATH="$HOME/.local/share/mise/shims:$HOME/.volta/bin:$HOME/.asdf/shims:$HOME/.bun/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$HOME/Library/Android/sdk/platform-tools:$HOME/Android/Sdk/platform-tools:$PATH""#;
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
        let port = validate_port(&state, port)?;
        let machine = body.machine.take().unwrap_or_default();
        let peer = resolve_target_peer(&state, &headers, &machine).await?;
        let display_name = friendly_peer_name(&peer);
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
        match client
            .json(
                Method::POST,
                &format!("/api/simfarm/{port}/start"),
                Some(&forward_body),
            )
            .await
        {
            Ok(mut res) => {
                res["machine"] = json!(display_name);
                res["machine_id"] = json!(peer.server_id);
                res["transport_tier"] = json!("gateway_e2ee");
                return Ok(Json(res));
            }
            Err(PeerError::Refused { status: 404, .. }) => {
                let Some(peer_ip) = resolve_private_peer_ip(&peer.url).await else {
                    return Err(map_peer_error(
                        &peer,
                        PeerError::Refused {
                            status: 404,
                            code: "not_found".into(),
                        },
                    ));
                };
                let upstream_http = format_http_origin(peer_ip, port);
                let upstream_ws = format_ws_v1_url(peer_ip, port);
                let os = probe_peer_os(&state, &peer, &client).await;
                if let Ok(health) = probe_simfarm_health_at(peer_ip, port).await {
                    return Ok(Json(json!({
                        "ok": true,
                        "already_running": true,
                        "machine": display_name,
                        "machine_id": peer.server_id,
                        "os": os,
                        "port": port,
                        "health": health,
                        "transport_tier": "peer_exec_lan",
                        "bind_host": peer_ip.to_string(),
                        "upstream_http": upstream_http,
                        "upstream_ws": upstream_ws,
                    })));
                }
                let providers = normalize_providers(&body.providers, &os, body.no_mock)?;
                let remote_cmd_path =
                    validate_remote_command_path_syntax(body.command_path.as_deref())?;
                let bind_host = peer_ip.to_string();
                let script = build_remote_detached_start_script(
                    &bind_host,
                    &upstream_http,
                    port,
                    &providers,
                    body.android_max_size,
                    remote_cmd_path.as_deref(),
                );
                let task_payload = json!({
                    "kind": "command",
                    "cwd": "~",
                    "timeout_s": 25,
                    "command": script,
                });
                let exec_ans = client
                    .json(Method::POST, "/api/tasks", Some(&task_payload))
                    .await
                    .map_err(|e| map_peer_error(&peer, e))?;
                let stdout_tail = exec_ans
                    .get("stdout_tail")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let exit_code = exec_ans.get("exit_code").and_then(Value::as_i64);

                let mut health = None;
                for _ in 0..24 {
                    if let Ok(h) = probe_simfarm_health_at(peer_ip, port).await {
                        health = Some(h);
                        break;
                    }
                    if exit_code.is_some_and(|c| c != 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }

                return Ok(Json(json!({
                    "ok": health.is_some(),
                    "already_running": false,
                    "machine": display_name,
                    "machine_id": peer.server_id,
                    "os": os,
                    "port": port,
                    "providers": providers,
                    "ready": health.is_some(),
                    "exit_code": exit_code,
                    "stdout_tail": stdout_tail,
                    "health": health,
                    "transport_tier": "peer_exec_lan",
                    "bind_host": bind_host,
                    "upstream_http": upstream_http,
                    "upstream_ws": upstream_ws,
                })));
            }
            Err(e) => return Err(map_peer_error(&peer, e)),
        }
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
        let port = validate_port(&state, port)?;
        let machine = parsed.machine.take().unwrap_or_default();
        let peer = resolve_target_peer(&state, &headers, &machine).await?;
        let display_name = friendly_peer_name(&peer);
        let client = PeerClient::for_peer(&peer).map_err(|_| {
            api_error(
                StatusCode::BAD_GATEWAY,
                "peer_unreachable",
                "Failed to build peer client",
            )
        })?;
        match client
            .json(
                Method::POST,
                &format!("/api/simfarm/{port}/stop"),
                Some(&json!({})),
            )
            .await
        {
            Ok(mut res) => {
                res["machine"] = json!(display_name);
                res["machine_id"] = json!(peer.server_id);
                return Ok(Json(res));
            }
            Err(PeerError::Refused { status: 404, .. }) => {
                let Some(peer_ip) = resolve_private_peer_ip(&peer.url).await else {
                    return Err(map_peer_error(
                        &peer,
                        PeerError::Refused {
                            status: 404,
                            code: "not_found".into(),
                        },
                    ));
                };
                let script = build_remote_detached_stop_snippet(port);
                let _ = client
                    .json(
                        Method::POST,
                        "/api/tasks",
                        Some(&json!({
                            "kind": "command",
                            "cwd": "~",
                            "timeout_s": 10,
                            "command": script,
                        })),
                    )
                    .await;
                for _ in 0..15 {
                    if probe_simfarm_health_at(peer_ip, port).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                let still_running = probe_simfarm_health_at(peer_ip, port).await.is_ok();
                return Ok(Json(json!({
                    "ok": true,
                    "machine": display_name,
                    "machine_id": peer.server_id,
                    "port": port,
                    "still_running": still_running,
                })));
            }
            Err(e) => return Err(map_peer_error(&peer, e)),
        }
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
        let port = match validate_port(&state, port) {
            Ok(p) => p,
            Err(err) => return err.into_response(),
        };
        match client.open_simfarm_socket(port).await {
            Ok((peer_ws, peer_codec)) => {
                return ws
                    .max_message_size(MAX_WS_FRAME_BYTES)
                    .max_frame_size(MAX_WS_FRAME_BYTES)
                    .on_upgrade(move |client_ws| {
                        bridge_peer_simfarm(
                            state, device_id, stream_ctx, client_ws, peer_ws, peer_codec,
                        )
                    });
            }
            Err(PeerError::Refused { status: 404, .. }) | Err(PeerError::Unreachable(_)) => {
                if let Some(peer_ip) = resolve_private_peer_ip(&peer.url).await {
                    if probe_simfarm_health_at(peer_ip, port).await.is_ok() {
                        let config = WebSocketConfig::default()
                            .max_message_size(Some(MAX_WS_FRAME_BYTES))
                            .max_frame_size(Some(MAX_WS_FRAME_BYTES));
                        let upstream_url = format_ws_v1_url(peer_ip, port);
                        if let Ok(Ok((upstream_ws, _))) = tokio::time::timeout(
                            Duration::from_secs(5),
                            tokio_tungstenite::connect_async_with_config(
                                upstream_url,
                                Some(config),
                                true,
                            ),
                        )
                        .await
                        {
                            return ws
                                .max_message_size(MAX_WS_FRAME_BYTES)
                                .max_frame_size(MAX_WS_FRAME_BYTES)
                                .on_upgrade(move |client_ws| {
                                    bridge_local_simfarm(
                                        state,
                                        device_id,
                                        stream_ctx,
                                        client_ws,
                                        upstream_ws,
                                    )
                                });
                        }
                    }
                }
                return map_peer_error(
                    &peer,
                    PeerError::Refused {
                        status: 404,
                        code: "not_found".into(),
                    },
                )
                .into_response();
            }
            Err(err) => return map_peer_error(&peer, err).into_response(),
        }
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

    #[test]
    fn validates_private_lan_loopback_and_tailscale_ips_strictly() {
        for allowed in [
            "127.0.0.1",
            "10.0.0.25",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.42",
            "100.64.0.10",
            "100.127.255.254",
            "::1",
            "fd7a:115c:a1e0::1234",
            "fc00::1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(
                is_private_or_tailscale_ip(ip),
                "expected {allowed} to be accepted as private/Tailscale"
            );
        }

        for rejected in [
            "8.8.8.8",
            "1.1.1.1",
            "172.15.255.255",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "192.169.0.1",
            "203.0.113.10",
            "2001:4860:4860::8888",
        ] {
            let ip: IpAddr = rejected.parse().unwrap();
            assert!(
                !is_private_or_tailscale_ip(ip),
                "expected {rejected} to be rejected as public internet"
            );
        }
    }

    #[tokio::test]
    async fn tier3_fallback_drives_legacy_peer_without_simfarm_loopback_v1() {
        use std::sync::{Arc, Mutex};

        let herdr = FakeHerdr::start(vec!["$ "]);
        let recorded_commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sim_handle: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> =
            Arc::new(Mutex::new(None));

        // Reserve an ephemeral port for the simulated remote simfarm daemon on 127.0.0.1.
        let probe_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sim_port = probe_listener.local_addr().unwrap().port();
        drop(probe_listener);

        let cmds_ref = Arc::clone(&recorded_commands);
        let handle_ref = Arc::clone(&sim_handle);
        let legacy_peer_app = Router::new()
            .route(
                "/api/fleet/self",
                get(|| async {
                    Json(json!({
                        "machineId": "srv-legacy-mini",
                        "label": "mini",
                        "hostname": "mini.local",
                        "os": "macos",
                        "arch": "aarch64",
                        "gatewayVersion": "0.8.0",
                    }))
                }),
            )
            .route(
                "/api/tasks",
                post(move |Json(payload): Json<Value>| {
                    let cmds = Arc::clone(&cmds_ref);
                    let sh = Arc::clone(&handle_ref);
                    async move {
                        let cmd = payload["command"].as_str().unwrap_or_default().to_owned();
                        cmds.lock().unwrap().push(cmd.clone());
                        if cmd.contains("--providers") {
                            let already = sh.lock().unwrap().is_some();
                            if !already {
                                let app = Router::new()
                                    .route(
                                        "/healthz",
                                        get(|| async {
                                            Json(json!({
                                                "ok": true,
                                                "uptime": 1.2,
                                                "devices": 1,
                                                "booted": 1,
                                                "sessions": 0,
                                            }))
                                        }),
                                    )
                                    .route(
                                        "/devices",
                                        get(|| async {
                                            Json(json!({
                                                "devices": [{
                                                    "id": "ios:mini-iphone",
                                                    "kind": "ios",
                                                    "name": "iPhone 17 Pro",
                                                    "state": "booted",
                                                }]
                                            }))
                                        }),
                                    )
                                    .route(
                                        "/v1",
                                        get(|ws: WebSocketUpgrade| async move {
                                            ws.on_upgrade(|mut socket| async move {
                                                let mut initial = vec![0x04];
                                                initial.extend_from_slice(
                                                    br#"{"ev":"devices","devices":[{"id":"ios:mini-iphone","state":"booted"}]}"#,
                                                );
                                                let _ = socket.send(Message::Binary(initial.into())).await;
                                            })
                                        }),
                                    );
                                let listener =
                                    tokio::net::TcpListener::bind(("127.0.0.1", sim_port))
                                        .await
                                        .unwrap();
                                *sh.lock().unwrap() = Some(tokio::spawn(async move {
                                    let _ = axum::serve(listener, app).await;
                                }));
                            }
                        } else if let Some(running) = sh.lock().unwrap().take() {
                            running.abort();
                        }
                        Json(json!({
                            "task_id": "t_legacy_1",
                            "state": "done",
                            "exit_code": 0,
                            "stdout_tail": "MGSIMFARM_READY pid=4242\n",
                        }))
                    }
                }),
            );
        let legacy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let legacy_url = format!("http://{}", legacy_listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(legacy_listener, legacy_peer_app).await.unwrap();
        });

        let coding = named(output_state(&herdr), "srv-coding", "coding");
        let now = now_ms();
        coding
            .peers
            .store_for_test(Peer {
                peer_id: "p-legacy-mini".into(),
                server_id: "8a91ab04-10a5-48df-944c-b2ca15ee2442".into(),
                name: "mini".into(),
                url: legacy_url,
                token: "legacy-tok".into(),
                device_id: "coding-gw".into(),
                transport_key: None,
                transport_min_version: 1,
                added_ms: now,
                last_seen_ms: Some(now),
                capabilities: vec![],
                manifest: None,
                unauthorized: false,
            })
            .await;
        let coding_url = serve(peer_router(coding.clone())).await;

        // 1. Status succeeds WITHOUT upgrade_required, probing remote OS = macos
        let (st, status_json) = call_json(
            &coding,
            "GET",
            &format!("/api/simfarm/{sim_port}/status?machine=mini"),
            "token",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{status_json}");
        assert_eq!(status_json["ok"], true);
        assert_eq!(status_json["os"], "macos");
        assert_eq!(status_json["running"], false);
        assert_eq!(status_json["transport_tier"], "peer_exec_lan");
        assert!(status_json.get("upgrade_required").is_none());

        // 2. Start launches remote simfarm with macos auto providers (ios,android,wechat) and --host 127.0.0.1
        let (st, start_json) = call_json(
            &coding,
            "POST",
            &format!("/api/simfarm/{sim_port}/start"),
            "token",
            Some(json!({
                "machine": "mini",
                "providers": ["auto"],
                "no_mock": true,
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{start_json}");
        assert_eq!(start_json["ok"], true);
        assert_eq!(start_json["providers"], json!(["ios", "android", "wechat"]));
        let launched_cmd = recorded_commands.lock().unwrap()[0].clone();
        assert!(
            launched_cmd.contains("'ios,android,wechat'"),
            "{launched_cmd}"
        );

        // 3. Devices + Binary WebSocket stream directly from legacy peer's Simfarm
        let (st, devs) = call_json(
            &coding,
            "GET",
            &format!("/api/simfarm/{sim_port}/devices?machine=mini"),
            "token",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{devs}");
        assert_eq!(devs["devices"][0]["id"], "ios:mini-iphone");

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
            panic!("expected binary EVENT frame, got {first:?}");
        };
        assert_eq!(initial[0], 0x04);
        let _ = ws.close(None).await;

        // 4. Stop terminates the remote daemon cleanly
        let (st, stop_json) = call_json(
            &coding,
            "POST",
            &format!("/api/simfarm/{sim_port}/stop"),
            "token",
            Some(json!({ "machine": "mini" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{stop_json}");
        assert_eq!(stop_json["still_running"], false);
    }
}
