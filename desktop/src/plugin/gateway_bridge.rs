//! Scoped loopback proxy for plugins declaring `"gateway.bridge"` in `permissions`.
//!
//! Plugins receive an ephemeral `127.0.0.1` URL and short-lived bearer token instead of
//! Desktop's `local-client.json` or `computers.json` Gateway credentials. Only allowlisted
//! read-only queries, MCP Hub tool invocations, and loopback-confined Simfarm operations
//! are forwarded.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures::{SinkExt as _, StreamExt as _};
use muqun_gateway::connectivity::transport::BinaryStreamClientCodec;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{
    self,
    client::IntoClientRequest as _,
    handshake::server::{Request as WsHandshakeReq, Response as WsHandshakeResp},
    protocol::WebSocketConfig,
};

use crate::hub::{build_ws_request, LocalGateway, RemoteHub};

const MAX_REQUEST_BYTES: usize = 256 * 1024;
const MAX_SIMFARM_WS_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Deserialize)]
struct LocalGatewayCredential {
    url: String,
    token: String,
}

#[derive(Clone, Debug)]
pub(crate) struct PairedComputerTarget {
    pub id: String,
    pub name: String,
    pub raw_name: Option<String>,
    pub gateway: LocalGateway,
}

#[derive(Clone, Debug, Default)]
struct CachedRemoteProbe {
    checked_at: Option<Instant>,
    online: bool,
    server_id: Option<String>,
    label: Option<String>,
    hostname: Option<String>,
    os: Option<String>,
    capabilities: Vec<String>,
}

#[derive(Default)]
struct SimfarmBridgeCache {
    probes: HashMap<String, CachedRemoteProbe>,
    /// Lowercased alias (`server_id`, `peer_id`, friendly name) -> `PairedComputerTarget.id`.
    aliases: HashMap<String, String>,
    /// `PairedComputerTarget.id` -> resolved human-friendly display name.
    friendly_names: HashMap<String, String>,
}

const PROBE_CACHE_TTL: Duration = Duration::from_secs(12);
const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const SIMFARM_HEALTH_TIMEOUT: Duration = Duration::from_millis(2500);
const SIMFARM_DEVICES_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SIMFARM_HEALTH_BYTES: usize = 64 * 1024;
const MAX_SIMFARM_DEVICES_BYTES: usize = 2 * 1024 * 1024;

type UpstreamLoader = Arc<dyn Fn() -> Option<(String, String)> + Send + Sync>;
type ComputersLoader = Arc<dyn Fn() -> Vec<PairedComputerTarget> + Send + Sync>;

pub(crate) struct GatewayBridge {
    base_url: String,
    mcp_token: String,
    tokens: Arc<Mutex<HashMap<String, Instant>>>,
}

static SHARED: OnceLock<Option<GatewayBridge>> = OnceLock::new();

pub(crate) fn shared() -> Option<&'static GatewayBridge> {
    SHARED
        .get_or_init(|| {
            GatewayBridge::start_with_loaders(
                Arc::new(load_default_gateway_credentials),
                Arc::new(load_saved_computers),
            )
            .ok()
        })
        .as_ref()
}

fn load_default_gateway_credentials() -> Option<(String, String)> {
    let path: PathBuf = muqun_gateway::local_gateway_client_file().ok()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let cred: LocalGatewayCredential = serde_json::from_str(&raw).ok()?;
    if cred.url.trim().is_empty() || cred.token.trim().is_empty() {
        return None;
    }
    Some((cred.url, cred.token))
}

fn load_saved_computers() -> Vec<PairedComputerTarget> {
    let Ok((_, state_dir)) = crate::platform::directories() else {
        return Vec::new();
    };
    let path = state_dir.join(crate::config::COMPUTERS_FILE);
    let Ok(creds) = crate::config::CredentialsFile::load(&path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, entry) in creds.computers {
        if matches!(id.as_str(), "" | "local" | "self" | "all") {
            continue;
        }
        let Some(url) = entry.url.filter(|u| !u.trim().is_empty()) else {
            continue;
        };
        let Some(token) = entry.token.filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        let raw_trimmed = entry.name.trim();
        let raw_name = (!raw_trimmed.is_empty()).then(|| raw_trimmed.to_owned());
        let name = raw_name.clone().unwrap_or_else(|| id.clone());
        out.push(PairedComputerTarget {
            id,
            name,
            raw_name,
            gateway: LocalGateway {
                url,
                token,
                device_id: entry.device_id,
                transport_key: entry.transport_key,
            },
        });
    }
    out.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    out
}

impl GatewayBridge {
    fn start_with_loaders(
        loader: UpstreamLoader,
        computers_loader: ComputersLoader,
    ) -> Result<Self, String> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        let addr: SocketAddr = std_listener.local_addr().map_err(|e| e.to_string())?;
        let mcp_token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let tokens: Arc<Mutex<HashMap<String, Instant>>> = Arc::new(Mutex::new(HashMap::new()));
        let simfarm_cache: Arc<Mutex<SimfarmBridgeCache>> =
            Arc::new(Mutex::new(SimfarmBridgeCache::default()));
        let worker_tokens = Arc::clone(&tokens);
        let worker_cache = Arc::clone(&simfarm_cache);
        let mcp_tok_worker = mcp_token.clone();

        std::thread::Builder::new()
            .name("muqun-plugin-gateway-bridge".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) else {
                        return;
                    };
                    let Ok(client) = reqwest::Client::builder()
                        .timeout(Duration::from_secs(35))
                        .build()
                    else {
                        return;
                    };
                    loop {
                        let Ok((stream, _)) = listener.accept().await else {
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let tokens_ref = Arc::clone(&worker_tokens);
                        let mcp_tok_ref = mcp_tok_worker.clone();
                        let loader_ref = Arc::clone(&loader);
                        let comps_ref = Arc::clone(&computers_loader);
                        let cache_ref = Arc::clone(&worker_cache);
                        let client_ref = client.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(
                                stream,
                                tokens_ref,
                                mcp_tok_ref,
                                loader_ref,
                                comps_ref,
                                cache_ref,
                                client_ref,
                            )
                            .await;
                        });
                    }
                });
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            base_url: format!("http://{addr}"),
            mcp_token,
            tokens,
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn persistent_mcp_token(&self) -> &str {
        &self.mcp_token
    }

    pub(crate) fn issue_token(&self, ttl: Duration) -> String {
        let now = Instant::now();
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let mut guard = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, exp| *exp > now);
        guard.insert(token.clone(), now + ttl);
        token
    }
}

fn parse_simfarm_route(path: &str) -> Option<(u16, &str)> {
    let rest = path.strip_prefix("/api/simfarm/")?;
    let (port_str, op) = rest.split_once('/')?;
    if op.contains('/') {
        return None;
    }
    let port = port_str.parse::<u16>().ok().filter(|p| *p >= 1024)?;
    Some((port, op))
}

fn is_allowed_route(method: &str, raw_target: &str) -> bool {
    let path = raw_target.split('?').next().unwrap_or(raw_target);
    if path.contains("..") || !path.starts_with("/api/") {
        return false;
    }
    match method {
        "GET" => {
            if matches!(
                path,
                "/api/meta"
                    | "/api/capabilities"
                    | "/api/fleet/self"
                    | "/api/peers"
                    | "/api/simfarm/computers"
                    | "/api/agent-sessions/page"
                    | "/api/agent-status"
                    | "/api/agent-catalog"
                    | "/api/orchestrations"
                    | "/api/mcp/upstreams"
            ) {
                return true;
            }
            if let Some((_, op)) = parse_simfarm_route(path) {
                return matches!(op, "status" | "devices" | "ws");
            }
            false
        }
        "POST" => {
            if let Some(rest) = path.strip_prefix("/api/mcp/upstreams/") {
                if let Some((upstream_id, op)) = rest.split_once('/') {
                    return !upstream_id.is_empty()
                        && !upstream_id.contains('/')
                        && matches!(op, "probe" | "call");
                }
            }
            if let Some((_, op)) = parse_simfarm_route(path) {
                return matches!(op, "start" | "stop");
            }
            false
        }
        _ => false,
    }
}

fn query_params(raw_target: &str) -> HashMap<String, String> {
    let Some((_, qs)) = raw_target.split_once('?') else {
        return HashMap::new();
    };
    let Ok(parsed) = reqwest::Url::parse(&format!("http://127.0.0.1/?{qs}")) else {
        return HashMap::new();
    };
    parsed.query_pairs().into_owned().collect()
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

fn normalize_simfarm_providers(
    raw: &[String],
    os: &str,
    no_mock: bool,
) -> Result<Vec<String>, String> {
    const KNOWN: &[&str] = &["mock", "ios", "android", "wechat"];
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
            if !KNOWN.contains(&p.as_str()) {
                return Err(
                    "Unknown Simfarm provider (expected ios, android, wechat, or mock)".into(),
                );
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

fn is_private_or_tailscale_ip(ip: IpAddr) -> bool {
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

fn extract_url_host(raw_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.trim_matches(['[', ']']);
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

fn normalize_endpoint_url(raw_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw_url.trim()).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let normalized_host = match host.as_str() {
        "localhost" | "::1" => "127.0.0.1".to_owned(),
        _ => host,
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    Some(format!("{scheme}://{normalized_host}:{port}"))
}

fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return false;
    };
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    h.parse::<IpAddr>().is_ok_and(|ip| match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|m| m.is_loopback()),
    })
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

fn is_usable_friendly_name(candidate: Option<&str>) -> Option<String> {
    let s = candidate?.trim().trim_end_matches(".local").trim();
    if s.is_empty()
        || matches!(s.to_ascii_lowercase().as_str(), "local" | "self" | "all")
        || looks_like_opaque_uuid(s)
    {
        return None;
    }
    Some(s.to_owned())
}

fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn build_remote_detached_stop_snippet(port: u16) -> String {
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

fn build_remote_detached_start_script(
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

async fn read_bounded_http_json(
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

async fn probe_simfarm_health_at(ip: IpAddr, port: u16) -> Result<Value, &'static str> {
    let client = reqwest::Client::builder()
        .timeout(SIMFARM_HEALTH_TIMEOUT)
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
    let json = read_bounded_http_json(resp, MAX_SIMFARM_HEALTH_BYTES).await?;
    if !is_valid_simfarm_health(&json) {
        return Err("not_simfarm");
    }
    Ok(json)
}

async fn probe_saved_remote_computer(
    target: &PairedComputerTarget,
    cache: &Arc<Mutex<SimfarmBridgeCache>>,
) -> CachedRemoteProbe {
    let cache_key = format!(
        "{}::{}",
        target.id,
        normalize_endpoint_url(&target.gateway.url).unwrap_or_else(|| target.gateway.url.clone())
    );
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .probes
        .get(&cache_key)
        .cloned()
    {
        if cached
            .checked_at
            .is_some_and(|at| at.elapsed() < PROBE_CACHE_TTL)
        {
            return cached;
        }
    }

    let mut probed = CachedRemoteProbe {
        checked_at: Some(Instant::now()),
        ..Default::default()
    };
    if let Ok(hub) = RemoteHub::for_gateway(target.gateway.clone()) {
        let meta_fut = tokio::time::timeout(
            REMOTE_PROBE_TIMEOUT,
            hub.status_json(reqwest::Method::GET, &["api", "meta"], &[], None),
        );
        let fleet_fut = tokio::time::timeout(
            REMOTE_PROBE_TIMEOUT,
            hub.status_json(reqwest::Method::GET, &["api", "fleet", "self"], &[], None),
        );
        let (meta_res, fleet_res) = tokio::join!(meta_fut, fleet_fut);
        if let Ok(Ok((status, meta))) = meta_res {
            if (200..300).contains(&status) {
                probed.online = true;
                probed.server_id = meta
                    .get("serverId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                probed.label = meta.get("label").and_then(Value::as_str).map(str::to_owned);
                if let Some(caps) = meta.get("capabilities").and_then(Value::as_array) {
                    probed.capabilities = caps
                        .iter()
                        .filter_map(|c| c.as_str().map(str::to_owned))
                        .collect();
                }
            }
        }
        if let Ok(Ok((status, fleet))) = fleet_res {
            if (200..300).contains(&status) {
                probed.online = true;
                if probed.server_id.is_none() {
                    probed.server_id = fleet
                        .get("machineId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if probed.label.is_none() {
                    probed.label = fleet
                        .get("label")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                probed.hostname = fleet
                    .get("hostname")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                probed.os = fleet
                    .get("os")
                    .and_then(Value::as_str)
                    .and_then(normalize_os_name)
                    .map(str::to_owned);
            }
        }
    }

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    // Preserve previously discovered OS across brief transient offline moments.
    if probed.os.is_none() {
        probed.os = guard.probes.get(&cache_key).and_then(|old| old.os.clone());
    }
    guard.probes.insert(cache_key, probed.clone());
    probed
}

async fn resolve_remote_hub_os(
    target: &PairedComputerTarget,
    hub: &Arc<RemoteHub>,
    cache: &Arc<Mutex<SimfarmBridgeCache>>,
) -> String {
    let probed = probe_saved_remote_computer(target, cache).await;
    if let Some(os) = probed.os {
        return os;
    }
    let uname_payload = json!({
        "kind": "command",
        "cwd": "~",
        "timeout_s": 5,
        "command": "uname -s",
    });
    if let Ok(Ok((status, ans))) = tokio::time::timeout(
        Duration::from_secs(7),
        hub.status_json(
            reqwest::Method::POST,
            &["api", "tasks"],
            &[],
            Some(uname_payload),
        ),
    )
    .await
    {
        if (200..300).contains(&status) {
            if let Some(os) = ans
                .get("stdout_tail")
                .and_then(Value::as_str)
                .and_then(normalize_os_name)
            {
                let cache_key = format!(
                    "{}::{}",
                    target.id,
                    normalize_endpoint_url(&target.gateway.url)
                        .unwrap_or_else(|| target.gateway.url.clone())
                );
                let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                guard.probes.entry(cache_key).or_default().os = Some(os.to_owned());
                return os.to_owned();
            }
        }
    }
    "linux".to_owned()
}

fn find_saved_computer<'a>(
    saved: &'a [PairedComputerTarget],
    machine: &str,
    cache: &Arc<Mutex<SimfarmBridgeCache>>,
) -> Option<(&'a PairedComputerTarget, String)> {
    let trimmed = machine.trim();
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "" | "local" | "self" | "all"
    ) {
        return None;
    }
    let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let mapped_id = guard.aliases.get(&trimmed.to_ascii_lowercase()).cloned();
    let found = saved.iter().find(|c| {
        c.id == trimmed
            || c.name.eq_ignore_ascii_case(trimmed)
            || mapped_id.as_deref() == Some(c.id.as_str())
    })?;
    let display_name = guard
        .friendly_names
        .get(&found.id)
        .cloned()
        .or_else(|| is_usable_friendly_name(found.raw_name.as_deref()))
        .unwrap_or_else(|| found.name.clone());
    Some((found, display_name))
}

fn token_is_valid(
    candidate: Option<&str>,
    tokens: &Arc<Mutex<HashMap<String, Instant>>>,
    mcp_token: &str,
) -> bool {
    let Some(tok) = candidate.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if tok == mcp_token {
        return true;
    }
    let now = Instant::now();
    let mut guard = tokens.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, exp| *exp > now);
    guard.contains_key(tok)
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

#[derive(Default)]
struct MergedPeerComputer {
    id: String,
    peer_id: Option<String>,
    desktop_id: Option<String>,
    gateway_name: Option<String>,
    desktop_name: Option<String>,
    probed_label: Option<String>,
    probed_hostname: Option<String>,
    norm_url: Option<String>,
    host: Option<String>,
    online: bool,
    os: Option<String>,
    capabilities: Vec<String>,
    in_desktop: bool,
    in_gateway: bool,
}

impl MergedPeerComputer {
    fn resolved_name(&self) -> String {
        for candidate in [
            self.gateway_name.as_deref(),
            self.desktop_name.as_deref(),
            self.probed_label.as_deref(),
            self.probed_hostname.as_deref(),
        ] {
            if let Some(clean) = is_usable_friendly_name(candidate) {
                return clean;
            }
        }
        if let Some(host) = self.host.as_deref() {
            if host.parse::<IpAddr>().is_err() {
                let short = host.split('.').next().unwrap_or(host);
                if let Some(clean) = is_usable_friendly_name(Some(short)) {
                    return clean;
                }
            } else {
                return format!("Paired Computer ({host})");
            }
        }
        self.id.clone()
    }

    fn merge_capabilities(&mut self, incoming: &[String]) {
        for cap in incoming {
            if !cap.is_empty() && !self.capabilities.contains(cap) {
                self.capabilities.push(cap.clone());
            }
        }
    }
}

async fn handle_simfarm_computers(
    stream: &mut tokio::net::TcpStream,
    loader: &UpstreamLoader,
    computers_loader: &ComputersLoader,
    cache: &Arc<Mutex<SimfarmBridgeCache>>,
    client: &reqwest::Client,
) -> std::io::Result<()> {
    let local_os = normalize_os_name(std::env::consts::OS).unwrap_or("linux");
    let saved_entries = computers_loader();
    let upstream_creds = loader();
    let local_norm_url = upstream_creds
        .as_ref()
        .and_then(|(u, _)| normalize_endpoint_url(u));

    let local_gw_fut = async {
        let Some((upstream_base, upstream_token)) = &upstream_creds else {
            return (None, None, None);
        };
        let base = upstream_base.trim_end_matches('/');
        let meta_req = client
            .get(format!("{base}/api/meta"))
            .bearer_auth(upstream_token)
            .timeout(Duration::from_millis(1500))
            .send();
        let peers_req = client
            .get(format!("{base}/api/peers"))
            .bearer_auth(upstream_token)
            .timeout(Duration::from_secs(3))
            .send();
        let comps_req = client
            .get(format!("{base}/api/simfarm/computers"))
            .bearer_auth(upstream_token)
            .timeout(Duration::from_millis(1500))
            .send();
        let (m_res, p_res, c_res) = tokio::join!(meta_req, peers_req, comps_req);
        let meta_val = match m_res {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            _ => None,
        };
        let peers_val = match p_res {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            _ => None,
        };
        let comps_val = match c_res {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            _ => None,
        };
        (meta_val, peers_val, comps_val)
    };

    let probes_fut = futures::future::join_all(
        saved_entries
            .iter()
            .map(|entry| probe_saved_remote_computer(entry, cache)),
    );

    let ((local_meta, local_peers, local_gw_comps), saved_probes) =
        tokio::join!(local_gw_fut, probes_fut);

    let local_server_id = local_meta
        .as_ref()
        .and_then(|m| m.get("serverId"))
        .and_then(Value::as_str)
        .or_else(|| {
            local_gw_comps
                .as_ref()
                .and_then(|c| c.get("local_server_id"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .to_owned();

    let mut enriched_by_id: HashMap<String, &Value> = HashMap::new();
    if let Some(arr) = local_gw_comps
        .as_ref()
        .and_then(|c| c.get("computers"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if item.get("isLocal").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                enriched_by_id.insert(id.to_owned(), item);
            }
        }
    }

    let is_self_id = |candidate: &str| -> bool {
        let trimmed = candidate.trim();
        matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "" | "local" | "self" | "all"
        ) || (!local_server_id.is_empty() && trimmed == local_server_id)
    };

    let mut merged: Vec<MergedPeerComputer> = Vec::new();

    // 1. Ingest local Gateway's `/api/peers` entries first (authoritative Fleet peer names & reachability).
    if let Some(peers) = local_peers
        .as_ref()
        .and_then(|v| v.get("peers"))
        .and_then(Value::as_array)
    {
        for p in peers {
            let server_id = p
                .get("server_id")
                .and_then(Value::as_str)
                .or_else(|| p.get("peer_id").and_then(Value::as_str))
                .unwrap_or_default()
                .trim();
            if server_id.is_empty() || is_self_id(server_id) {
                continue;
            }
            let peer_id = p.get("peer_id").and_then(Value::as_str).map(str::to_owned);
            let url = p.get("url").and_then(Value::as_str).unwrap_or_default();
            let norm_url = normalize_endpoint_url(url);
            if norm_url.is_some() && norm_url == local_norm_url {
                continue;
            }
            let host = extract_url_host(url);
            let reachable = p.get("reachable").and_then(Value::as_bool).unwrap_or(false);
            let raw_peer_name = p.get("name").and_then(Value::as_str);
            let enriched = enriched_by_id.get(server_id).copied();
            let os = enriched
                .and_then(|e| e.get("os"))
                .and_then(Value::as_str)
                .and_then(normalize_os_name)
                .map(str::to_owned);
            let caps: Vec<String> = enriched
                .and_then(|e| e.get("capabilities"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();

            let mut item = MergedPeerComputer {
                id: server_id.to_owned(),
                peer_id,
                desktop_id: None,
                gateway_name: is_usable_friendly_name(raw_peer_name),
                desktop_name: None,
                probed_label: None,
                probed_hostname: None,
                norm_url,
                host: host.or_else(|| {
                    enriched
                        .and_then(|e| e.get("host"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }),
                online: reachable,
                os,
                capabilities: Vec::new(),
                in_desktop: false,
                in_gateway: true,
            };
            item.merge_capabilities(&caps);
            merged.push(item);
        }
    }

    // 2. Merge & deduplicate Desktop `computers.json` entries.
    for (entry, probe) in saved_entries.into_iter().zip(saved_probes) {
        if is_self_id(&entry.id) {
            continue;
        }
        if probe.server_id.as_deref().is_some_and(is_self_id) {
            continue;
        }
        let norm_url = normalize_endpoint_url(&entry.gateway.url);
        if norm_url.is_some() && norm_url == local_norm_url {
            continue;
        }
        let host = extract_url_host(&entry.gateway.url);
        let friendly_saved = is_usable_friendly_name(entry.raw_name.as_deref());

        if let Some(existing) = merged.iter_mut().find(|m| {
            m.id == entry.id
                || probe.server_id.as_deref() == Some(m.id.as_str())
                || m.peer_id.as_deref() == Some(entry.id.as_str())
                || (norm_url.is_some() && m.norm_url == norm_url)
                || (friendly_saved.is_some()
                    && friendly_saved
                        .as_deref()
                        .is_some_and(|n| m.resolved_name().eq_ignore_ascii_case(n)))
        }) {
            existing.desktop_id = Some(entry.id);
            if existing.desktop_name.is_none() {
                existing.desktop_name = friendly_saved;
            }
            if existing.probed_label.is_none() {
                existing.probed_label = probe.label;
            }
            if existing.probed_hostname.is_none() {
                existing.probed_hostname = probe.hostname;
            }
            if existing.norm_url.is_none() {
                existing.norm_url = norm_url;
            }
            if existing.host.is_none() {
                existing.host = host;
            }
            existing.online = existing.online || probe.online;
            if probe.os.is_some() {
                existing.os = probe.os;
            }
            existing.merge_capabilities(&probe.capabilities);
            existing.in_desktop = true;
            continue;
        }

        // Filter stale nameless offline loopback/orphan UUID artifacts from `computers.json`
        // that are not linked in `/api/peers` and have no human-friendly name.
        let is_short_hex_orphan =
            entry.id.len() <= 2 && entry.id.chars().all(|c| c.is_ascii_hexdigit());
        if !probe.online
            && friendly_saved.is_none()
            && is_usable_friendly_name(probe.label.as_deref()).is_none()
            && (host.is_none()
                || is_loopback_host(host.as_deref())
                || looks_like_opaque_uuid(&entry.id)
                || is_short_hex_orphan)
            && (host.is_none() || is_loopback_host(host.as_deref()))
        {
            continue;
        }

        let canonical_id = probe
            .server_id
            .clone()
            .filter(|sid| !sid.trim().is_empty())
            .unwrap_or_else(|| entry.id.clone());
        let mut item = MergedPeerComputer {
            id: canonical_id,
            peer_id: None,
            desktop_id: Some(entry.id),
            gateway_name: None,
            desktop_name: friendly_saved,
            probed_label: probe.label,
            probed_hostname: probe.hostname,
            norm_url,
            host,
            online: probe.online,
            os: probe.os,
            capabilities: Vec::new(),
            in_desktop: true,
            in_gateway: false,
        };
        item.merge_capabilities(&probe.capabilities);
        merged.push(item);
    }

    // Sort online paired computers first, then offline ones, alphabetically by friendly name.
    merged.sort_by(|a, b| {
        b.online.cmp(&a.online).then_with(|| {
            a.resolved_name()
                .to_ascii_lowercase()
                .cmp(&b.resolved_name().to_ascii_lowercase())
        })
    });

    let mut list = vec![json!({
        "id": "local",
        "name": "This Computer",
        "isLocal": true,
        "online": true,
        "reachable": true,
        "os": local_os,
        "host": "127.0.0.1",
        "capabilities": ["simfarm_loopback_v1"],
        "privateNetwork": true,
        "source": "local",
    })];

    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        for m in &merged {
            let resolved_name = m.resolved_name();
            if let Some(ref did) = m.desktop_id {
                guard
                    .friendly_names
                    .insert(did.clone(), resolved_name.clone());
                guard.aliases.insert(did.to_ascii_lowercase(), did.clone());
                guard.aliases.insert(m.id.to_ascii_lowercase(), did.clone());
                guard
                    .aliases
                    .insert(resolved_name.to_ascii_lowercase(), did.clone());
                if let Some(ref pid) = m.peer_id {
                    guard.aliases.insert(pid.to_ascii_lowercase(), did.clone());
                }
            }
        }
    }

    for m in merged {
        let name = m.resolved_name();
        let private_net = m
            .host
            .as_deref()
            .and_then(|h| h.parse::<IpAddr>().ok())
            .is_some_and(is_private_or_tailscale_ip);
        let source = match (m.in_desktop, m.in_gateway) {
            (true, true) => "desktop+gateway",
            (true, false) => "desktop",
            (false, true) => "gateway",
            (false, false) => "unknown",
        };
        list.push(json!({
            "id": m.desktop_id.as_deref().unwrap_or(&m.id),
            "server_id": m.id,
            "name": name,
            "isLocal": false,
            "online": m.online,
            "reachable": m.online,
            "os": m.os,
            "host": m.host,
            "capabilities": m.capabilities,
            "privateNetwork": private_net,
            "source": source,
        }));
    }

    let payload = serde_json::to_vec(&json!({ "computers": list })).unwrap_or_default();
    write_http_response(stream, 200, "OK", "application/json", &payload).await
}

struct DirectRemoteSimfarmReq<'a> {
    target: &'a PairedComputerTarget,
    display_name: &'a str,
    method: &'a str,
    port: u16,
    op: &'a str,
    params: &'a HashMap<String, String>,
    body: &'a [u8],
}

async fn handle_direct_remote_simfarm_http(
    stream: &mut tokio::net::TcpStream,
    req: DirectRemoteSimfarmReq<'_>,
    cache: &Arc<Mutex<SimfarmBridgeCache>>,
) -> std::io::Result<()> {
    let DirectRemoteSimfarmReq {
        target,
        display_name,
        method,
        port,
        op,
        params,
        body,
    } = req;
    let Ok(hub) = RemoteHub::for_gateway(target.gateway.clone()) else {
        return write_http_response(
            stream,
            502,
            "Bad Gateway",
            "application/json",
            br#"{"error":"Invalid remote computer credentials"}"#,
        )
        .await;
    };
    let port_str = port.to_string();
    let segments = ["api", "simfarm", port_str.as_str(), op];
    let booted_only =
        op == "devices" && matches!(params.get("booted").map(String::as_str), Some("1" | "true"));
    let mut query_vec: Vec<(&str, &str)> = Vec::new();
    if booted_only {
        query_vec.push(("booted", "1"));
    }
    let parsed_post: Value = if method == "POST" {
        let mut parsed: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
        if let Some(obj) = parsed.as_object_mut() {
            obj.remove("machine");
        }
        parsed
    } else {
        Value::Null
    };
    let json_body = (method == "POST").then(|| parsed_post.clone());
    let req_method = if method == "POST" {
        reqwest::Method::POST
    } else {
        reqwest::Method::GET
    };
    match hub
        .status_json(req_method, &segments, &query_vec, json_body)
        .await
    {
        Ok((404, _)) => {
            // Tier 3 zero-upgrade fallback: remote Gateway predates `simfarm_loopback_v1`.
            // When paired over a private LAN, loopback, or Tailscale IP, use authenticated
            // `POST /api/tasks` (`kind: "command"`) to manage remote `simfarm --host <peer_ip>`
            // and point our loopback Secure Context WebView server upstream to `<peer_ip>:<port>`.
            let Some(peer_ip) = resolve_private_peer_ip(&target.gateway.url).await else {
                let msg = json!({
                    "ok": false,
                    "machine": display_name,
                    "machine_id": target.id,
                    "port": port,
                    "running": false,
                    "upgrade_required": true,
                    "missing_capability": "simfarm_loopback_v1",
                    "message": format!(
                        "{display_name} is paired over a public address and its Muqun Gateway predates simfarm_loopback_v1. Upgrade Muqun Gateway on {display_name} or configure an SSH tunnel."
                    ),
                });
                let bytes = serde_json::to_vec(&msg).unwrap_or_default();
                let code = if op == "status" { 200 } else { 501 };
                return write_http_response(stream, code, "OK", "application/json", &bytes).await;
            };

            let upstream_http = format_http_origin(peer_ip, port);
            let upstream_ws = format_ws_v1_url(peer_ip, port);
            let bind_host = peer_ip.to_string();

            match op {
                "status" => {
                    let os = resolve_remote_hub_os(target, &hub, cache).await;
                    let health = probe_simfarm_health_at(peer_ip, port).await.ok();
                    let msg = json!({
                        "ok": true,
                        "machine": display_name,
                        "machine_id": target.id,
                        "os": os,
                        "port": port,
                        "running": health.is_some(),
                        "supported_providers": supported_providers_for_os(&os),
                        "health": health,
                        "transport_tier": "peer_exec_lan",
                        "bind_host": bind_host,
                        "upstream_http": upstream_http,
                        "upstream_ws": upstream_ws,
                    });
                    let bytes = serde_json::to_vec(&msg).unwrap_or_default();
                    write_http_response(stream, 200, "OK", "application/json", &bytes).await
                }
                "start" => {
                    let os = resolve_remote_hub_os(target, &hub, cache).await;
                    if let Ok(health) = probe_simfarm_health_at(peer_ip, port).await {
                        let msg = json!({
                            "ok": true,
                            "already_running": true,
                            "machine": display_name,
                            "machine_id": target.id,
                            "os": os,
                            "port": port,
                            "health": health,
                            "transport_tier": "peer_exec_lan",
                            "bind_host": bind_host,
                            "upstream_http": upstream_http,
                            "upstream_ws": upstream_ws,
                        });
                        let bytes = serde_json::to_vec(&msg).unwrap_or_default();
                        return write_http_response(stream, 200, "OK", "application/json", &bytes)
                            .await;
                    }
                    let raw_providers: Vec<String> = parsed_post
                        .get("providers")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    let no_mock = parsed_post
                        .get("no_mock")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let providers = match normalize_simfarm_providers(&raw_providers, &os, no_mock)
                    {
                        Ok(p) => p,
                        Err(e) => {
                            let bytes =
                                serde_json::to_vec(&json!({ "error": e })).unwrap_or_default();
                            return write_http_response(
                                stream,
                                400,
                                "Bad Request",
                                "application/json",
                                &bytes,
                            )
                            .await;
                        }
                    };
                    let android_max_size = parsed_post
                        .get("android_max_size")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let cmd_path = parsed_post
                        .get("command_path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(cp) = cmd_path {
                        if cp.len() > 512
                            || cp.chars().any(char::is_control)
                            || (!cp.starts_with('/') && !cp.starts_with("~/"))
                        {
                            return write_http_response(
                                stream,
                                400,
                                "Bad Request",
                                "application/json",
                                br#"{"error":"Custom Simfarm path must be absolute or start with ~/"}"#,
                            )
                            .await;
                        }
                    }

                    let script = build_remote_detached_start_script(
                        &bind_host,
                        &upstream_http,
                        port,
                        &providers,
                        android_max_size,
                        cmd_path,
                    );
                    let task_req = json!({
                        "kind": "command",
                        "cwd": "~",
                        "timeout_s": 25,
                        "command": script,
                    });
                    let exec_res = hub
                        .status_json(
                            reqwest::Method::POST,
                            &["api", "tasks"],
                            &[],
                            Some(task_req),
                        )
                        .await;
                    let (exec_status, exec_val) = match exec_res {
                        Ok(pair) => pair,
                        Err(err) => {
                            let bytes = serde_json::to_vec(&json!({ "error": err.to_string() }))
                                .unwrap_or_default();
                            return write_http_response(
                                stream,
                                502,
                                "Bad Gateway",
                                "application/json",
                                &bytes,
                            )
                            .await;
                        }
                    };
                    if !(200..300).contains(&exec_status) {
                        let bytes = serde_json::to_vec(&exec_val).unwrap_or_default();
                        return write_http_response(
                            stream,
                            exec_status,
                            "Bad Gateway",
                            "application/json",
                            &bytes,
                        )
                        .await;
                    }
                    let stdout_tail = exec_val
                        .get("stdout_tail")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let exit_code = exec_val.get("exit_code").and_then(Value::as_i64);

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

                    let msg = json!({
                        "ok": health.is_some(),
                        "already_running": false,
                        "machine": display_name,
                        "machine_id": target.id,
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
                    });
                    let bytes = serde_json::to_vec(&msg).unwrap_or_default();
                    write_http_response(stream, 200, "OK", "application/json", &bytes).await
                }
                "stop" => {
                    let script = build_remote_detached_stop_snippet(port);
                    let _ = hub
                        .status_json(
                            reqwest::Method::POST,
                            &["api", "tasks"],
                            &[],
                            Some(json!({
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
                    let msg = json!({
                        "ok": true,
                        "machine": display_name,
                        "machine_id": target.id,
                        "port": port,
                        "still_running": still_running,
                    });
                    let bytes = serde_json::to_vec(&msg).unwrap_or_default();
                    write_http_response(stream, 200, "OK", "application/json", &bytes).await
                }
                "devices" => {
                    match probe_simfarm_health_at(peer_ip, port).await {
                        Ok(_) => {}
                        Err("not_simfarm") => {
                            return write_http_response(
                                stream,
                                409,
                                "Conflict",
                                "application/json",
                                br#"{"error":"Another non-Simfarm service is listening on that port"}"#,
                            )
                            .await;
                        }
                        Err(_) => {
                            return write_http_response(
                                stream,
                                503,
                                "Service Unavailable",
                                "application/json",
                                br#"{"error":"Simfarm is not running on that computer"}"#,
                            )
                            .await;
                        }
                    }
                    let Ok(http_client) = reqwest::Client::builder()
                        .timeout(SIMFARM_DEVICES_TIMEOUT)
                        .redirect(reqwest::redirect::Policy::none())
                        .no_proxy()
                        .build()
                    else {
                        return write_http_response(
                            stream,
                            500,
                            "Internal Server Error",
                            "application/json",
                            br#"{"error":"Failed to build HTTP client"}"#,
                        )
                        .await;
                    };
                    let url = if booted_only {
                        format!("{upstream_http}/devices?booted=1")
                    } else {
                        format!("{upstream_http}/devices")
                    };
                    let Ok(resp) = http_client.get(url).send().await else {
                        return write_http_response(
                            stream,
                            502,
                            "Bad Gateway",
                            "application/json",
                            br#"{"error":"Failed to query remote Simfarm /devices"}"#,
                        )
                        .await;
                    };
                    let Ok(val) = read_bounded_http_json(resp, MAX_SIMFARM_DEVICES_BYTES).await
                    else {
                        return write_http_response(
                            stream,
                            502,
                            "Bad Gateway",
                            "application/json",
                            br#"{"error":"Invalid JSON from remote Simfarm /devices"}"#,
                        )
                        .await;
                    };
                    let bytes = serde_json::to_vec(&val).unwrap_or_default();
                    write_http_response(stream, 200, "OK", "application/json", &bytes).await
                }
                _ => {
                    write_http_response(
                        stream,
                        404,
                        "Not Found",
                        "application/json",
                        br#"{"error":"Unknown Simfarm operation"}"#,
                    )
                    .await
                }
            }
        }
        Ok((status, mut val)) => {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("machine".into(), json!(display_name));
                obj.insert("machine_id".into(), json!(target.id));
                obj.entry("transport_tier".to_owned())
                    .or_insert_with(|| json!("gateway_e2ee"));
            }
            let bytes = serde_json::to_vec(&val).unwrap_or_default();
            write_http_response(stream, status, "OK", "application/json", &bytes).await
        }
        Err(err) => {
            let bytes =
                serde_json::to_vec(&json!({ "error": err.to_string() })).unwrap_or_default();
            write_http_response(stream, 502, "Bad Gateway", "application/json", &bytes).await
        }
    }
}

struct PrefixedStream {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: tokio::net::TcpStream,
}

impl tokio::io::AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let pos = self.prefix.position() as usize;
        let slice = self.prefix.get_ref();
        if pos < slice.len() {
            let n = (slice.len() - pos).min(buf.remaining());
            buf.put_slice(&slice[pos..pos + n]);
            self.prefix.set_position((pos + n) as u64);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn handle_simfarm_ws_upgrade(
    mut stream: tokio::net::TcpStream,
    raw_initial: Vec<u8>,
    port: u16,
    machine: Option<String>,
    loader: UpstreamLoader,
    computers_loader: ComputersLoader,
    cache: Arc<Mutex<SimfarmBridgeCache>>,
) -> std::io::Result<()> {
    let saved = computers_loader();
    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_SIMFARM_WS_BYTES))
        .max_frame_size(Some(MAX_SIMFARM_WS_BYTES));

    let (mut upstream_ws, mut upstream_codec) = if let Some((remote, _)) = machine
        .as_deref()
        .and_then(|m| find_saved_computer(&saved, m, &cache))
    {
        let port_str = port.to_string();
        let aad = format!("GET /api/simfarm/{port}/ws");
        let Ok(built) = build_ws_request(
            &remote.gateway,
            &["api", "simfarm", port_str.as_str(), "ws"],
            &aad,
        ) else {
            return write_http_response(
                &mut stream,
                502,
                "Bad Gateway",
                "application/json",
                br#"{"error":"Invalid remote Gateway WebSocket URL"}"#,
            )
            .await;
        };
        if let Ok(Ok((mut sock, _))) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async_with_config(built.request, Some(ws_cfg), true),
        )
        .await
        {
            let codec = if let (Some(material), Some(nonce)) = (&built.material, &built.nonce) {
                let Ok(Some(Ok(tungstenite::Message::Text(first)))) =
                    tokio::time::timeout(Duration::from_secs(10), sock.next()).await
                else {
                    return write_http_response(
                        &mut stream,
                        502,
                        "Bad Gateway",
                        "application/json",
                        br#"{"error":"Remote Simfarm E2EE handshake failed"}"#,
                    )
                    .await;
                };
                let Ok(c) =
                    BinaryStreamClientCodec::open_handshake(first.as_str(), material, &aad, nonce)
                else {
                    return write_http_response(
                        &mut stream,
                        502,
                        "Bad Gateway",
                        "application/json",
                        br#"{"error":"Remote Simfarm E2EE handshake rejected"}"#,
                    )
                    .await;
                };
                Some(c)
            } else {
                None
            };
            (sock, codec)
        } else if let Some(peer_ip) = resolve_private_peer_ip(&remote.gateway.url).await {
            if probe_simfarm_health_at(peer_ip, port).await.is_err() {
                return write_http_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "application/json",
                    br#"{"error":"Remote Simfarm is not running on that port"}"#,
                )
                .await;
            }
            let direct_ws_url = format_ws_v1_url(peer_ip, port);
            let Ok(Ok((sock, _))) = tokio::time::timeout(
                Duration::from_secs(10),
                tokio_tungstenite::connect_async_with_config(direct_ws_url, Some(ws_cfg), true),
            )
            .await
            else {
                return write_http_response(
                    &mut stream,
                    502,
                    "Bad Gateway",
                    "application/json",
                    br#"{"error":"Could not connect to remote computer Simfarm WebSocket"}"#,
                )
                .await;
            };
            (sock, None)
        } else {
            return write_http_response(
                &mut stream,
                502,
                "Bad Gateway",
                "application/json",
                br#"{"error":"Could not connect to remote computer Simfarm WebSocket"}"#,
            )
            .await;
        }
    } else {
        let Some((upstream_base, upstream_token)) = loader() else {
            return write_http_response(
                &mut stream,
                503,
                "Service Unavailable",
                "application/json",
                br#"{"error":"Local Gateway credentials unavailable"}"#,
            )
            .await;
        };
        let base_ws = upstream_base
            .trim_end_matches('/')
            .replacen("https://", "wss://", 1)
            .replacen("http://", "ws://", 1);
        let url = match machine
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty() && !matches!(*m, "local" | "self"))
        {
            Some(m) => {
                let Ok(mut u) = reqwest::Url::parse(&format!("{base_ws}/api/simfarm/{port}/ws"))
                else {
                    return write_http_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        "application/json",
                        br#"{"error":"Invalid local Gateway WS URL"}"#,
                    )
                    .await;
                };
                u.query_pairs_mut().append_pair("machine", m);
                u.to_string()
            }
            None => format!("{base_ws}/api/simfarm/{port}/ws"),
        };
        let Ok(mut req) = url.into_client_request() else {
            return write_http_response(
                &mut stream,
                500,
                "Internal Server Error",
                "application/json",
                br#"{"error":"Invalid local Gateway WS URL"}"#,
            )
            .await;
        };
        if let Ok(hv) = format!("Bearer {upstream_token}").parse() {
            req.headers_mut().insert("authorization", hv);
        }
        let Ok(Ok((sock, _))) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio_tungstenite::connect_async_with_config(req, Some(ws_cfg), true),
        )
        .await
        else {
            return write_http_response(
                &mut stream,
                502,
                "Bad Gateway",
                "application/json",
                br#"{"error":"Could not open Simfarm WebSocket through local Gateway"}"#,
            )
            .await;
        };
        (sock, None)
    };

    let prefixed = PrefixedStream {
        prefix: std::io::Cursor::new(raw_initial),
        inner: stream,
    };
    let Ok(mut client_ws) = tokio_tungstenite::accept_hdr_async_with_config(
        prefixed,
        |_req: &WsHandshakeReq, resp: WsHandshakeResp| Ok(resp),
        Some(ws_cfg),
    )
    .await
    else {
        let _ = upstream_ws.close(None).await;
        return Ok(());
    };

    loop {
        tokio::select! {
            from_client = client_ws.next() => {
                let Some(Ok(msg)) = from_client else { break };
                match msg {
                    tungstenite::Message::Binary(bytes) => {
                        let out = if let Some(codec) = &mut upstream_codec {
                            let Ok(sealed) = codec.seal_binary(&bytes) else { break };
                            sealed
                        } else {
                            bytes.to_vec()
                        };
                        if upstream_ws.send(tungstenite::Message::Binary(out.into())).await.is_err() {
                            break;
                        }
                    }
                    tungstenite::Message::Close(_) => break,
                    tungstenite::Message::Ping(p) => {
                        if client_ws.send(tungstenite::Message::Pong(p)).await.is_err() {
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
                        let raw = if let Some(codec) = &mut upstream_codec {
                            let Ok(opened) = codec.open_binary(&bytes) else { break };
                            opened
                        } else {
                            bytes.to_vec()
                        };
                        if client_ws.send(tungstenite::Message::Binary(raw.into())).await.is_err() {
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
    let _ = client_ws.close(None).await;
    Ok(())
}

async fn handle_connection(
    mut stream: tokio::net::TcpStream,
    tokens: Arc<Mutex<HashMap<String, Instant>>>,
    mcp_token: String,
    loader: UpstreamLoader,
    computers_loader: ComputersLoader,
    cache: Arc<Mutex<SimfarmBridgeCache>>,
    client: reqwest::Client,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_REQUEST_BYTES {
            return write_http_response(
                &mut stream,
                413,
                "Payload Too Large",
                "application/json",
                br#"{"error":"Request too large"}"#,
            )
            .await;
        }
    };

    let (method, target, bearer, content_length, is_ws_upgrade) = {
        let Ok(header_str) = std::str::from_utf8(&buf[..header_end]) else {
            return write_http_response(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                br#"{"error":"Invalid HTTP header"}"#,
            )
            .await;
        };

        let mut lines = header_str.split("\r\n");
        let Some(request_line) = lines.next() else {
            return Ok(());
        };
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();

        let mut bearer: Option<String> = None;
        let mut content_length: usize = 0;
        let mut is_ws_upgrade = false;
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("authorization") {
                    bearer = value.strip_prefix("Bearer ").map(|t| t.trim().to_owned());
                } else if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse::<usize>().unwrap_or(0);
                } else if name.eq_ignore_ascii_case("upgrade")
                    && value.eq_ignore_ascii_case("websocket")
                {
                    is_ws_upgrade = true;
                }
            }
        }
        (method, target, bearer, content_length, is_ws_upgrade)
    };

    if content_length > MAX_REQUEST_BYTES {
        return write_http_response(
            &mut stream,
            413,
            "Payload Too Large",
            "application/json",
            br#"{"error":"Body exceeds bridge limit"}"#,
        )
        .await;
    }

    let qparams = query_params(&target);
    let effective_token = bearer
        .as_deref()
        .or_else(|| qparams.get("bridge_token").map(String::as_str));

    if !token_is_valid(effective_token, &tokens, &mcp_token) {
        return write_http_response(
            &mut stream,
            401,
            "Unauthorized",
            "application/json",
            br#"{"error":"Unauthorized"}"#,
        )
        .await;
    }

    if !is_allowed_route(&method, &target) {
        return write_http_response(
            &mut stream,
            403,
            "Forbidden",
            "application/json",
            br#"{"error":"Endpoint not permitted by gateway.bridge"}"#,
        )
        .await;
    }

    let path = target.split('?').next().unwrap_or(&target);

    if is_ws_upgrade {
        if let Some((port, "ws")) = parse_simfarm_route(path) {
            return handle_simfarm_ws_upgrade(
                stream,
                buf,
                port,
                qparams.get("machine").cloned(),
                loader,
                computers_loader,
                cache,
            )
            .await;
        }
        return write_http_response(
            &mut stream,
            403,
            "Forbidden",
            "application/json",
            br#"{"error":"WebSocket upgrade not permitted on this route"}"#,
        )
        .await;
    }

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = &buf[header_end..(header_end + content_length).min(buf.len())];

    if method == "GET" && path == "/api/simfarm/computers" {
        return handle_simfarm_computers(&mut stream, &loader, &computers_loader, &cache, &client)
            .await;
    }

    if let Some((port, op)) = parse_simfarm_route(path) {
        let requested_machine = if method == "POST" {
            serde_json::from_slice::<Value>(body)
                .ok()
                .and_then(|v| v.get("machine").and_then(Value::as_str).map(str::to_owned))
        } else {
            qparams.get("machine").cloned()
        };
        if let Some(machine) = requested_machine.as_deref() {
            let saved = computers_loader();
            if let Some((remote, display_name)) = find_saved_computer(&saved, machine, &cache) {
                return handle_direct_remote_simfarm_http(
                    &mut stream,
                    DirectRemoteSimfarmReq {
                        target: remote,
                        display_name: &display_name,
                        method: &method,
                        port,
                        op,
                        params: &qparams,
                        body,
                    },
                    &cache,
                )
                .await;
            }
        }
    }

    let Some((upstream_base, upstream_token)) = loader() else {
        return write_http_response(
            &mut stream,
            503,
            "Service Unavailable",
            "application/json",
            br#"{"error":"Local Gateway credentials unavailable"}"#,
        )
        .await;
    };

    let url = format!("{}{}", upstream_base.trim_end_matches('/'), target);
    let req_builder = match method.as_str() {
        "GET" => client.get(&url),
        "POST" => client
            .post(&url)
            .header("content-type", "application/json")
            .body(body.to_vec()),
        _ => unreachable!(),
    };

    match req_builder.bearer_auth(upstream_token).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_owned();
            let payload = resp.bytes().await.unwrap_or_default();
            write_http_response(&mut stream, status, "OK", &content_type, &payload).await
        }
        Err(err) => {
            let msg = serde_json::json!({ "error": err.to_string() }).to_string();
            write_http_response(
                &mut stream,
                502,
                "Bad Gateway",
                "application/json",
                msg.as_bytes(),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bridge_enforces_token_and_route_allowlist_without_exposing_gateway_secret() {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = upstream.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut req = vec![0u8; 2048];
                    let n = sock.read(&mut req).await.unwrap_or(0);
                    let raw_req = String::from_utf8_lossy(&req[..n]);
                    let lower = raw_req.to_ascii_lowercase();
                    assert!(lower.contains("authorization: bearer top-secret-gateway-key"));
                    let first_line = raw_req.lines().next().unwrap_or_default();
                    let body: &[u8] = if first_line.contains("/api/meta") {
                        br#"{"serverId":"srv-local-self","label":"devbox"}"#
                    } else if first_line.contains("/api/simfarm/computers") {
                        br#"{"error":"not_found"}"#
                    } else {
                        br#"{"peers":[{"name":"mini","server_id":"8a91ab04-10a5-48df-944c-b2ca15ee2442","url":"http://10.0.0.25:23847","reachable":true}]}"#
                    };
                    let status = if first_line.contains("/api/simfarm/computers") {
                        404
                    } else {
                        200
                    };
                    let _ = write_http_response(&mut sock, status, "OK", "application/json", body)
                        .await;
                });
            }
        });

        let local_self_url = format!("http://{upstream_addr}");
        let local_self_url_for_comps = local_self_url.clone();

        let bridge = GatewayBridge::start_with_loaders(
            Arc::new(move || Some((local_self_url.clone(), "top-secret-gateway-key".into()))),
            Arc::new(move || {
                vec![
                    // Same machine as `/api/peers` `mini`, stored in `computers.json` with empty `name` (UUID key)
                    PairedComputerTarget {
                        id: "8a91ab04-10a5-48df-944c-b2ca15ee2442".into(),
                        name: "8a91ab04-10a5-48df-944c-b2ca15ee2442".into(),
                        raw_name: None,
                        gateway: LocalGateway {
                            url: "http://127.0.0.1:9".into(),
                            token: "never-leak-mini-secret".into(),
                            device_id: None,
                            transport_key: None,
                        },
                    },
                    // Local Gateway's own server_id (`self`) -> must be excluded from remote computers
                    PairedComputerTarget {
                        id: "srv-local-self".into(),
                        name: "srv-local-self".into(),
                        raw_name: None,
                        gateway: LocalGateway {
                            url: local_self_url_for_comps.clone(),
                            token: "never-leak-self-secret".into(),
                            device_id: None,
                            transport_key: None,
                        },
                    },
                    // Stale nameless loopback test orphan (`b0`) -> must be filtered out
                    PairedComputerTarget {
                        id: "b0".into(),
                        name: "b0".into(),
                        raw_name: None,
                        gateway: LocalGateway {
                            url: "http://127.0.0.1:9".into(),
                            token: "never-leak-b0-secret".into(),
                            device_id: None,
                            transport_key: None,
                        },
                    },
                    // Named offline computer -> kept with `online: false` below online peers
                    PairedComputerTarget {
                        id: "srv-studio".into(),
                        name: "Mac Studio".into(),
                        raw_name: Some("Mac Studio".into()),
                        gateway: LocalGateway {
                            url: "http://127.0.0.1:9".into(),
                            token: "never-leak-this-secret".into(),
                            device_id: None,
                            transport_key: None,
                        },
                    },
                ]
            }),
        )
        .unwrap();

        let http = reqwest::Client::builder().build().unwrap();

        // 1. Missing token -> 401
        let unauth = http
            .get(format!("{}/api/peers", bridge.base_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        let token = bridge.issue_token(Duration::from_secs(30));

        // 2. Disallowed sensitive route -> 403
        for forbidden in [
            "/api/mcp/tokens",
            "/api/pairings",
            "/api/system/restart",
            "/api/simfarm/80/status",
            "/api/simfarm/8801/arbitrary",
        ] {
            let res = http
                .get(format!("{}{forbidden}", bridge.base_url()))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status().as_u16(), 403, "expected 403 for {forbidden}");
        }

        // 3. Allowed route -> 200 with upstream payload
        let ok = http
            .get(format!("{}/api/peers", bridge.base_url()))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status().as_u16(), 200);
        let json: serde_json::Value = ok.json().await.unwrap();
        assert_eq!(json["peers"][0]["name"], "mini");

        // 4. Unified Simfarm computers deduplicates UUID + peer name -> `mini`, excludes `self` & `b0` orphan,
        // orders online `mini` before offline `Mac Studio`, and never leaks secrets.
        let comps = http
            .get(format!("{}/api/simfarm/computers", bridge.base_url()))
            .bearer_auth(bridge.persistent_mcp_token())
            .send()
            .await
            .unwrap();
        assert_eq!(comps.status().as_u16(), 200);
        let comps_text = comps.text().await.unwrap();
        assert!(!comps_text.contains("never-leak-this-secret"));
        assert!(!comps_text.contains("never-leak-mini-secret"));
        assert!(!comps_text.contains("top-secret-gateway-key"));
        let comps_json: Value = serde_json::from_str(&comps_text).unwrap();
        let arr = comps_json["computers"].as_array().unwrap();
        let names: Vec<&str> = arr.iter().filter_map(|c| c["name"].as_str()).collect();
        assert_eq!(names, vec!["This Computer", "mini", "Mac Studio"]);
        assert_eq!(arr[1]["online"], true);
        assert_eq!(arr[1]["host"], "10.0.0.25");
        assert_eq!(arr[1]["source"], "desktop+gateway");
        assert_eq!(arr[2]["online"], false);
    }

    #[tokio::test]
    async fn bridge_tier3_fallback_drives_legacy_desktop_computer_without_simfarm_loopback_v1() {
        let probe_sim = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sim_port = probe_sim.local_addr().unwrap().port();
        drop(probe_sim);

        let sim_running: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> =
            Arc::new(Mutex::new(None));
        let recorded_cmds: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let legacy_gw = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let legacy_gw_addr = legacy_gw.local_addr().unwrap();
        let sim_ref = Arc::clone(&sim_running);
        let cmds_ref = Arc::clone(&recorded_cmds);

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = legacy_gw.accept().await else {
                    break;
                };
                let sim_inner = Arc::clone(&sim_ref);
                let cmds_inner = Arc::clone(&cmds_ref);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let first = text.lines().next().unwrap_or_default();
                    if first.contains("GET /api/meta") {
                        let _ = write_http_response(
                            &mut sock,
                            200,
                            "OK",
                            "application/json",
                            br#"{"serverId":"8a91ab04-10a5-48df-944c-b2ca15ee2442","label":"mini","capabilities":[]}"#,
                        )
                        .await;
                    } else if first.contains("GET /api/fleet/self") {
                        let _ = write_http_response(
                            &mut sock,
                            200,
                            "OK",
                            "application/json",
                            br#"{"machineId":"8a91ab04-10a5-48df-944c-b2ca15ee2442","label":"mini","hostname":"mini.local","os":"macos"}"#,
                        )
                        .await;
                    } else if first.contains("/api/simfarm/") {
                        let _ = write_http_response(
                            &mut sock,
                            404,
                            "Not Found",
                            "application/json",
                            br#"{"error":{"code":"not_found"}}"#,
                        )
                        .await;
                    } else if first.contains("POST /api/tasks") {
                        let body_str = text.split("\r\n\r\n").nth(1).unwrap_or("{}");
                        let parsed: Value = serde_json::from_str(body_str).unwrap_or_default();
                        let cmd = parsed["command"].as_str().unwrap_or_default().to_owned();
                        cmds_inner.lock().unwrap().push(cmd.clone());
                        if cmd.contains("--providers") {
                            let already = sim_inner.lock().unwrap().is_some();
                            if !already {
                                let listener =
                                    tokio::net::TcpListener::bind(("127.0.0.1", sim_port))
                                        .await
                                        .unwrap();
                                *sim_inner.lock().unwrap() = Some(tokio::spawn(async move {
                                    loop {
                                        let Ok((mut s, _)) = listener.accept().await else {
                                            break;
                                        };
                                        tokio::spawn(async move {
                                            let mut rbuf = vec![0u8; 2048];
                                            let rn = s.read(&mut rbuf).await.unwrap_or(0);
                                            let rline = String::from_utf8_lossy(&rbuf[..rn]);
                                            if rline.contains("GET /healthz") {
                                                let _ = write_http_response(
                                                    &mut s,
                                                    200,
                                                    "OK",
                                                    "application/json",
                                                    br#"{"ok":true,"uptime":2.0,"devices":1,"booted":1,"sessions":0}"#,
                                                )
                                                .await;
                                            } else if rline.contains("GET /devices") {
                                                let _ = write_http_response(
                                                    &mut s,
                                                    200,
                                                    "OK",
                                                    "application/json",
                                                    br#"{"devices":[{"id":"ios:mini-17","kind":"ios","name":"iPhone 17","state":"booted"}]}"#,
                                                )
                                                .await;
                                            }
                                        });
                                    }
                                }));
                            }
                        } else if let Some(h) = sim_inner.lock().unwrap().take() {
                            h.abort();
                        }
                        let _ = write_http_response(
                            &mut sock,
                            200,
                            "OK",
                            "application/json",
                            br#"{"task_id":"t_1","state":"done","exit_code":0,"stdout_tail":"MGSIMFARM_READY"}"#,
                        )
                        .await;
                    } else {
                        let _ = write_http_response(
                            &mut sock,
                            404,
                            "Not Found",
                            "application/json",
                            br#"{}"#,
                        )
                        .await;
                    }
                });
            }
        });

        let bridge = GatewayBridge::start_with_loaders(
            Arc::new(|| None),
            Arc::new(move || {
                vec![PairedComputerTarget {
                    id: "8a91ab04-10a5-48df-944c-b2ca15ee2442".into(),
                    name: "8a91ab04-10a5-48df-944c-b2ca15ee2442".into(),
                    raw_name: None,
                    gateway: LocalGateway {
                        url: format!("http://{legacy_gw_addr}"),
                        token: "mini-device-tok".into(),
                        device_id: None,
                        transport_key: None,
                    },
                }]
            }),
        )
        .unwrap();

        let http = reqwest::Client::builder().build().unwrap();
        let tok = bridge.persistent_mcp_token();

        // 1. `/api/simfarm/computers` resolves friendly name `"mini"` and `os: "macos"` from `/api/meta` + `/api/fleet/self`
        let comps: Value = http
            .get(format!("{}/api/simfarm/computers", bridge.base_url()))
            .bearer_auth(tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(comps["computers"][1]["name"], "mini");
        assert_eq!(comps["computers"][1]["os"], "macos");
        assert_eq!(comps["computers"][1]["online"], true);

        // 2. `/api/simfarm/{port}/status?machine=mini` succeeds without `upgrade_required`
        let st_val: Value = http
            .get(format!(
                "{}/api/simfarm/{sim_port}/status?machine=mini",
                bridge.base_url()
            ))
            .bearer_auth(tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st_val["ok"], true);
        assert_eq!(st_val["machine"], "mini");
        assert_eq!(st_val["os"], "macos");
        assert_eq!(st_val["transport_tier"], "peer_exec_lan");
        assert!(st_val.get("upgrade_required").is_none());

        // 3. `/api/simfarm/{port}/start` launches with macos providers (`ios,android,wechat`, no mock)
        let started: Value = http
            .post(format!(
                "{}/api/simfarm/{sim_port}/start",
                bridge.base_url()
            ))
            .bearer_auth(tok)
            .json(&json!({
                "machine": "mini",
                "providers": ["auto"],
                "no_mock": true,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(started["ok"], true, "{started}");
        assert_eq!(started["providers"], json!(["ios", "android", "wechat"]));

        // 4. `/api/simfarm/{port}/devices?machine=mini` reads remote devices
        let devs: Value = http
            .get(format!(
                "{}/api/simfarm/{sim_port}/devices?machine=mini",
                bridge.base_url()
            ))
            .bearer_auth(tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(devs["devices"][0]["id"], "ios:mini-17");

        // 5. `/api/simfarm/{port}/stop` terminates remote simfarm cleanly
        let stopped: Value = http
            .post(format!("{}/api/simfarm/{sim_port}/stop", bridge.base_url()))
            .bearer_auth(tok)
            .json(&json!({ "machine": "mini" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stopped["still_running"], false);
    }

    #[tokio::test]
    async fn bridge_relays_simfarm_binary_websocket_frames() {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let (sock, _) = upstream.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                sock,
                |req: &WsHandshakeReq, resp: WsHandshakeResp| {
                    assert_eq!(
                        req.headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok()),
                        Some("Bearer top-secret-gateway-key")
                    );
                    assert_eq!(
                        req.uri().path_and_query().map(|pq| pq.as_str()),
                        Some("/api/simfarm/8801/ws?machine=mini")
                    );
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            if let Some(Ok(tungstenite::Message::Binary(frame))) = ws.next().await {
                assert_eq!(&frame[..], b"\x03{\"id\":1,\"op\":\"list\"}");
                ws.send(tungstenite::Message::Binary(
                    b"\x03{\"id\":1,\"ok\":true,\"devices\":[]}".to_vec().into(),
                ))
                .await
                .unwrap();
            }
        });

        let bridge = GatewayBridge::start_with_loaders(
            Arc::new(move || {
                Some((
                    format!("http://{upstream_addr}"),
                    "top-secret-gateway-key".into(),
                ))
            }),
            Arc::new(Vec::new),
        )
        .unwrap();

        let ws_base = bridge.base_url().replacen("http://", "ws://", 1);
        let mut req = format!("{ws_base}/api/simfarm/8801/ws?machine=mini")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {}", bridge.persistent_mcp_token())
                .parse()
                .unwrap(),
        );
        let (mut client_ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        client_ws
            .send(tungstenite::Message::Binary(
                b"\x03{\"id\":1,\"op\":\"list\"}".to_vec().into(),
            ))
            .await
            .unwrap();
        let reply = client_ws.next().await.unwrap().unwrap();
        match reply {
            tungstenite::Message::Binary(bytes) => {
                assert_eq!(&bytes[..], b"\x03{\"id\":1,\"ok\":true,\"devices\":[]}");
            }
            other => panic!("expected binary frame, got {other:?}"),
        }
    }
}
