//! Scoped loopback proxy for plugins declaring `"gateway.bridge"` in `permissions`.
//!
//! Plugins receive an ephemeral `127.0.0.1` URL and short-lived bearer token instead of
//! Desktop's `local-client.json` Gateway credentials. Only allowlisted read-only queries
//! and MCP Hub tool invocations are forwarded.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_REQUEST_BYTES: usize = 256 * 1024;

#[derive(Clone, Deserialize)]
struct LocalGatewayCredential {
    url: String,
    token: String,
}

type UpstreamLoader = Arc<dyn Fn() -> Option<(String, String)> + Send + Sync>;

pub(crate) struct GatewayBridge {
    base_url: String,
    tokens: Arc<Mutex<HashMap<String, Instant>>>,
}

static SHARED: OnceLock<Option<GatewayBridge>> = OnceLock::new();

pub(crate) fn shared() -> Option<&'static GatewayBridge> {
    SHARED
        .get_or_init(|| GatewayBridge::start(Arc::new(load_default_gateway_credentials)).ok())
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

impl GatewayBridge {
    fn start(loader: UpstreamLoader) -> Result<Self, String> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        let addr: SocketAddr = std_listener.local_addr().map_err(|e| e.to_string())?;
        let tokens: Arc<Mutex<HashMap<String, Instant>>> = Arc::new(Mutex::new(HashMap::new()));
        let worker_tokens = Arc::clone(&tokens);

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
                        .no_proxy()
                        .timeout(Duration::from_secs(25))
                        .build()
                    else {
                        return;
                    };
                    loop {
                        let Ok((stream, _)) = listener.accept().await else {
                            continue;
                        };
                        let tokens_ref = Arc::clone(&worker_tokens);
                        let loader_ref = Arc::clone(&loader);
                        let client_ref = client.clone();
                        tokio::spawn(async move {
                            let _ =
                                handle_connection(stream, tokens_ref, loader_ref, client_ref).await;
                        });
                    }
                });
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            base_url: format!("http://{addr}"),
            tokens,
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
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

fn is_allowed_route(method: &str, raw_target: &str) -> bool {
    let path = raw_target.split('?').next().unwrap_or(raw_target);
    if path.contains("..") || !path.starts_with("/api/") {
        return false;
    }
    match method {
        "GET" => matches!(
            path,
            "/api/meta"
                | "/api/capabilities"
                | "/api/fleet/self"
                | "/api/peers"
                | "/api/agent-sessions/page"
                | "/api/agent-status"
                | "/api/agent-catalog"
                | "/api/orchestrations"
                | "/api/mcp/upstreams"
        ),
        "POST" => {
            if let Some(rest) = path.strip_prefix("/api/mcp/upstreams/") {
                if let Some((upstream_id, op)) = rest.split_once('/') {
                    return !upstream_id.is_empty()
                        && !upstream_id.contains('/')
                        && matches!(op, "probe" | "call");
                }
            }
            false
        }
        _ => false,
    }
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

async fn handle_connection(
    mut stream: tokio::net::TcpStream,
    tokens: Arc<Mutex<HashMap<String, Instant>>>,
    loader: UpstreamLoader,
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

    let (method, target, bearer, content_length) = {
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
                }
            }
        }
        (method, target, bearer, content_length)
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

    let now = Instant::now();
    let valid_token = bearer.as_deref().is_some_and(|tok| {
        let mut guard = tokens.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, exp| *exp > now);
        guard.contains_key(tok)
    });
    if !valid_token {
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

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = &buf[header_end..(header_end + content_length).min(buf.len())];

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
                    let body = br#"{"peers":[{"name":"mini"}]}"#;
                    let _ =
                        write_http_response(&mut sock, 200, "OK", "application/json", body).await;
                });
            }
        });

        let bridge = GatewayBridge::start(Arc::new(move || {
            Some((
                format!("http://{upstream_addr}"),
                "top-secret-gateway-key".into(),
            ))
        }))
        .unwrap();

        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Missing token -> 401
        let unauth = http
            .get(format!("{}/api/peers", bridge.base_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        let token = bridge.issue_token(Duration::from_secs(30));

        // 2. Disallowed sensitive route -> 403
        for forbidden in ["/api/mcp/tokens", "/api/pairings", "/api/system/restart"] {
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
    }
}
