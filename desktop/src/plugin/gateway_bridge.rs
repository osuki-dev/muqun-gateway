//! Scoped loopback proxy for plugins declaring `"gateway.bridge"` in `permissions`.
//!
//! Plugins receive an ephemeral `127.0.0.1` URL and short-lived bearer token instead of
//! Desktop's `local-client.json` or `computers.json` Gateway credentials. Only allowlisted
//! read-only queries, MCP Hub tool invocations, and loopback-confined Simfarm operations
//! are forwarded.

use std::{
    collections::HashMap,
    net::SocketAddr,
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
    pub gateway: LocalGateway,
}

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
        let name = if entry.name.trim().is_empty() {
            id.clone()
        } else {
            entry.name.trim().to_owned()
        };
        out.push(PairedComputerTarget {
            id,
            name,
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
        let worker_tokens = Arc::clone(&tokens);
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
                        let client_ref = client.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(
                                stream,
                                tokens_ref,
                                mcp_tok_ref,
                                loader_ref,
                                comps_ref,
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

fn find_saved_computer<'a>(
    saved: &'a [PairedComputerTarget],
    machine: &str,
) -> Option<&'a PairedComputerTarget> {
    let trimmed = machine.trim();
    if matches!(trimmed, "" | "local" | "self") {
        return None;
    }
    saved
        .iter()
        .find(|c| c.id == trimmed || c.name.eq_ignore_ascii_case(trimmed))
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

async fn handle_simfarm_computers(
    stream: &mut tokio::net::TcpStream,
    loader: &UpstreamLoader,
    computers_loader: &ComputersLoader,
    client: &reqwest::Client,
) -> std::io::Result<()> {
    let mut list = vec![json!({
        "id": "local",
        "name": "This Computer",
        "isLocal": true,
        "reachable": true,
        "os": std::env::consts::OS,
    })];
    let mut seen_ids = std::collections::HashSet::new();
    seen_ids.insert(String::from("local"));

    // 1. Desktop's paired computers (`computers.json`)
    for entry in computers_loader() {
        if seen_ids.insert(entry.id.clone()) {
            list.push(json!({
                "id": entry.id,
                "name": entry.name,
                "isLocal": false,
                "reachable": true,
                "source": "desktop",
            }));
        }
    }

    // 2. Local Gateway's linked fleet peers (`GET /api/peers`)
    if let Some((upstream_base, upstream_token)) = loader() {
        let url = format!("{}/api/peers", upstream_base.trim_end_matches('/'));
        if let Ok(resp) = client
            .get(url)
            .bearer_auth(upstream_token)
            .timeout(Duration::from_secs(4))
            .send()
            .await
        {
            if let Ok(val) = resp.json::<Value>().await {
                if let Some(peers) = val.get("peers").and_then(Value::as_array) {
                    for p in peers {
                        let server_id = p
                            .get("server_id")
                            .and_then(Value::as_str)
                            .or_else(|| p.get("peer_id").and_then(Value::as_str))
                            .unwrap_or_default();
                        let name = p.get("name").and_then(Value::as_str).unwrap_or(server_id);
                        if !server_id.is_empty() && seen_ids.insert(server_id.to_owned()) {
                            let reachable =
                                p.get("reachable").and_then(Value::as_bool).unwrap_or(false);
                            list.push(json!({
                                "id": server_id,
                                "name": name,
                                "isLocal": false,
                                "reachable": reachable,
                                "source": "gateway",
                            }));
                        }
                    }
                }
            }
        }
    }

    let payload = serde_json::to_vec(&json!({ "computers": list })).unwrap_or_default();
    write_http_response(stream, 200, "OK", "application/json", &payload).await
}

async fn handle_direct_remote_simfarm_http(
    stream: &mut tokio::net::TcpStream,
    target: &PairedComputerTarget,
    method: &str,
    port: u16,
    op: &str,
    params: &HashMap<String, String>,
    body: &[u8],
) -> std::io::Result<()> {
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
    let mut query_vec: Vec<(&str, &str)> = Vec::new();
    if op == "devices" && matches!(params.get("booted").map(String::as_str), Some("1" | "true")) {
        query_vec.push(("booted", "1"));
    }
    let json_body = if method == "POST" {
        let mut parsed: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
        if let Some(obj) = parsed.as_object_mut() {
            obj.remove("machine");
        }
        Some(parsed)
    } else {
        None
    };
    let req_method = if method == "POST" {
        reqwest::Method::POST
    } else {
        reqwest::Method::GET
    };
    match hub
        .status_json(req_method, &segments, &query_vec, json_body)
        .await
    {
        Ok((404, _)) if op == "status" => {
            let msg = json!({
                "ok": false,
                "machine": target.name,
                "machine_id": target.id,
                "port": port,
                "running": false,
                "upgrade_required": true,
                "missing_capability": "simfarm_loopback_v1",
                "message": format!(
                    "{}'s Muqun Gateway needs an upgrade to support native Simfarm loopback streaming (or configure an SSH host override).",
                    target.name
                ),
            });
            let bytes = serde_json::to_vec(&msg).unwrap_or_default();
            write_http_response(stream, 200, "OK", "application/json", &bytes).await
        }
        Ok((status, mut val)) => {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("machine".into(), json!(target.name));
                obj.insert("machine_id".into(), json!(target.id));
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
) -> std::io::Result<()> {
    let saved = computers_loader();
    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_SIMFARM_WS_BYTES))
        .max_frame_size(Some(MAX_SIMFARM_WS_BYTES));

    let (mut upstream_ws, mut upstream_codec) = if let Some(remote) = machine
        .as_deref()
        .and_then(|m| find_saved_computer(&saved, m))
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
        let Ok(Ok((mut sock, _))) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio_tungstenite::connect_async_with_config(built.request, Some(ws_cfg), true),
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
        return handle_simfarm_computers(&mut stream, &loader, &computers_loader, &client).await;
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
            if let Some(remote) = find_saved_computer(&saved, machine) {
                return handle_direct_remote_simfarm_http(
                    &mut stream,
                    remote,
                    &method,
                    port,
                    op,
                    &qparams,
                    body,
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
                    let text = String::from_utf8_lossy(&req[..n]).to_ascii_lowercase();
                    assert!(text.contains("authorization: bearer top-secret-gateway-key"));
                    let body =
                        br#"{"peers":[{"name":"mini","server_id":"srv-mini","reachable":true}]}"#;
                    let _ =
                        write_http_response(&mut sock, 200, "OK", "application/json", body).await;
                });
            }
        });

        let bridge = GatewayBridge::start_with_loaders(
            Arc::new(move || {
                Some((
                    format!("http://{upstream_addr}"),
                    "top-secret-gateway-key".into(),
                ))
            }),
            Arc::new(|| {
                vec![PairedComputerTarget {
                    id: "srv-studio".into(),
                    name: "Mac Studio".into(),
                    gateway: LocalGateway {
                        url: "http://127.0.0.1:9".into(),
                        token: "never-leak-this-secret".into(),
                        device_id: None,
                        transport_key: None,
                    },
                }]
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

        // 4. Unified Simfarm computers merges local, Desktop computers.json, and Gateway peers without leaking tokens
        let comps = http
            .get(format!("{}/api/simfarm/computers", bridge.base_url()))
            .bearer_auth(bridge.persistent_mcp_token())
            .send()
            .await
            .unwrap();
        assert_eq!(comps.status().as_u16(), 200);
        let comps_text = comps.text().await.unwrap();
        assert!(!comps_text.contains("never-leak-this-secret"));
        assert!(!comps_text.contains("top-secret-gateway-key"));
        let comps_json: Value = serde_json::from_str(&comps_text).unwrap();
        let names: Vec<&str> = comps_json["computers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert_eq!(names, vec!["This Computer", "Mac Studio", "mini"]);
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
