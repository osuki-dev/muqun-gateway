//! Browser sign-in for HTTP Hub servers: the MCP authorization flow (OAuth 2.1
//! with dynamic client registration, PKCE and rotating refresh tokens).
//!
//! The gateway owns the whole flow. A paired device asks for a sign-in and
//! opens the address it gets back; the browser comes back to this gateway's
//! loopback callback (or the person pastes the address it ended on). Tokens
//! live in the state store, one record per server id, bound to the server's
//! URL. Nothing about sign-in is written to `config.json`.
//!
//! An agent's Hub call never opens a browser and never waits for a person: a
//! server that needs sign-in fails at once with a message saying so.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::{
    is_loopback_host, read_bounded_http_body, HttpRpcErr, McpHub, UpstreamWorker,
    MCP_CLIENT_PROTOCOL_VERSION,
};
use crate::platform::config::{UpstreamMcpConfig, UpstreamTransport};
use crate::platform::store::sqlite::{Migration, SqliteStore};
use crate::tasks::domain::now_ms;

pub(crate) const OAUTH_CAPABILITY: &str = "mcp_hub_oauth_v1";
/// Where the browser comes back to, on this gateway's loopback address.
pub(crate) const CALLBACK_PATH: &str = "/api/mcp/oauth/callback";

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "mcp_hub_auth",
    steps: &["CREATE TABLE mcp_hub_auth (
        server_id TEXT PRIMARY KEY,
        record TEXT NOT NULL
    );"],
};

/// How long a started sign-in waits for the browser.
const PENDING_TTL: Duration = Duration::from_secs(600);
/// Pending sign-ins kept at once, over all servers.
const MAX_PENDING: usize = 16;
/// An access token this close to its end is renewed before use.
const REFRESH_MARGIN_MS: u64 = 60_000;
const AUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const REVOKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_AUTH_BODY_BYTES: usize = 64 * 1024;
/// Scopes one sign-in asks for at most.
const MAX_SCOPES: usize = 64;

/// One server's client registration and tokens. Deliberately not `Debug`:
/// it holds secrets.
#[derive(Clone, Serialize, Deserialize)]
struct AuthRecord {
    /// The server URL this record was made for; any other URL discards it.
    server_url: String,
    resource: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: Option<String>,
    /// `None` once the authorization server forgot this client.
    client_id: Option<String>,
    /// The scopes `client_id` was registered for: a server may refuse a
    /// client anything more.
    client_scopes: Vec<String>,
    redirect_uri: String,
    scopes: Vec<String>,
    access_token: Option<String>,
    access_expires_ms: Option<u64>,
    refresh_token: Option<String>,
}

impl AuthRecord {
    /// The access token when it is good for at least the refresh margin.
    fn fresh_access(&self, now: u64) -> Option<&str> {
        let token = self.access_token.as_deref()?;
        match self.access_expires_ms {
            Some(end) if end <= now.saturating_add(REFRESH_MARGIN_MS) => None,
            _ => Some(token),
        }
    }

    fn signed_in(&self, now: u64) -> bool {
        self.refresh_token.is_some()
            || (self.access_token.is_some() && self.access_expires_ms.is_none_or(|end| end > now))
    }

    fn drop_tokens(&mut self) {
        self.access_token = None;
        self.access_expires_ms = None;
        self.refresh_token = None;
    }
}

/// A sign-in waiting for the browser, keyed by its one-time `state`.
struct Pending {
    server_id: String,
    verifier: String,
    created: Instant,
    /// What a successful finish stores: this sign-in's client and endpoints,
    /// no tokens yet. Until then the stored record stays exactly as it was.
    record: AuthRecord,
}

impl Pending {
    /// An expired sign-in counts as absent everywhere.
    fn live(&self) -> bool {
        self.created.elapsed() < PENDING_TTL
    }
}

/// The durable records, mirrored in memory so the sync views can read them,
/// and the in-memory notes about each server. Shared with the token
/// exchanges, which finish even when their caller goes away.
#[derive(Default)]
struct RecordStore {
    db: Option<Arc<SqliteStore>>,
    records: RwLock<HashMap<String, AuthRecord>>,
    /// Servers that answered 401 with a Bearer challenge and have no record.
    challenged: RwLock<HashSet<String>>,
    /// Servers whose authorization server said in a sign-in that it does not
    /// know or allow the client: the next start registers anew, while the
    /// stored record stays as it is.
    client_gone: Mutex<HashSet<String>>,
}

/// The Hub's sign-in state: durable records, pending sign-ins and the
/// per-server locks every record write happens under.
#[derive(Default)]
pub(super) struct HubAuth {
    store: Arc<RecordStore>,
    pending: Mutex<HashMap<String, Pending>>,
    refresh_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl HubAuth {
    pub(super) fn new(db: Option<Arc<SqliteStore>>) -> Self {
        Self {
            store: Arc::new(RecordStore {
                db,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Forget what only lives in memory for `id` (after an edit, a delete,
    /// a sign-out or a finished sign-in).
    pub(super) fn reset_memory(&self, id: &str) {
        self.store.reset_memory(id);
    }

    fn bound_record(&self, cfg: &UpstreamMcpConfig) -> Option<AuthRecord> {
        let url = sign_in_url(cfg)?;
        self.store
            .records
            .read()
            .ok()?
            .get(&cfg.id)
            .filter(|r| r.server_url == url)
            .cloned()
    }

    fn is_challenged(&self, id: &str) -> bool {
        self.store
            .challenged
            .read()
            .is_ok_and(|set| set.contains(id))
    }

    fn set_challenged(&self, id: &str, challenged: bool) {
        if let Ok(mut set) = self.store.challenged.write() {
            if challenged {
                set.insert(id.to_owned());
            } else {
                set.remove(id);
            }
        }
    }

    fn pending_for(&self, id: &str, url: &str) -> bool {
        self.pending.lock().is_ok_and(|map| {
            map.values()
                .any(|p| p.server_id == id && p.record.server_url == url && p.live())
        })
    }

    fn note_client_gone(&self, id: &str) {
        if let Ok(mut set) = self.store.client_gone.lock() {
            set.insert(id.to_owned());
        }
    }

    fn is_client_gone(&self, id: &str) -> bool {
        self.store
            .client_gone
            .lock()
            .is_ok_and(|set| set.contains(id))
    }

    fn has_live_pending(&self, id: &str) -> bool {
        self.pending
            .lock()
            .is_ok_and(|map| map.values().any(|p| p.server_id == id && p.live()))
    }

    fn refresh_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self
            .refresh_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.entry(id.to_owned()).or_default().clone()
    }

    /// A deleted server's lock goes with it.
    fn forget_lock(&self, id: &str) {
        if let Ok(mut map) = self.refresh_locks.lock() {
            map.remove(id);
        }
    }

    fn drop_pending_for(&self, id: &str) {
        if let Ok(mut map) = self.pending.lock() {
            map.retain(|_, p| p.server_id != id);
        }
    }

    #[cfg(test)]
    pub(super) fn expire_access(&self, id: &str) {
        if let Ok(mut map) = self.store.records.write() {
            if let Some(record) = map.get_mut(id) {
                record.access_expires_ms = Some(0);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn backdate_pending(&self, by: Duration) {
        if let Ok(mut map) = self.pending.lock() {
            for p in map.values_mut() {
                p.created = p.created.checked_sub(by).unwrap_or(p.created);
            }
        }
    }
}

impl RecordStore {
    fn reset_memory(&self, id: &str) {
        if let Ok(mut set) = self.challenged.write() {
            set.remove(id);
        }
        if let Ok(mut set) = self.client_gone.lock() {
            set.remove(id);
        }
    }

    /// Write `record` to the store, then to memory. A store failure is
    /// logged and the record is still kept in memory: a rotated refresh token
    /// that is lost entirely is worse than one only held until a restart.
    async fn save(&self, id: &str, record: AuthRecord) {
        if let Some(db) = &self.db {
            let sid = id.to_owned();
            match serde_json::to_string(&record) {
                Ok(text) => {
                    let saved = db
                        .call(move |c| {
                            c.execute(
                                "INSERT INTO mcp_hub_auth(server_id, record) VALUES(?1, ?2)
                                 ON CONFLICT(server_id) DO UPDATE SET record = excluded.record",
                                params![sid, text],
                            )?;
                            Ok(())
                        })
                        .await;
                    if let Err(error) = saved {
                        tracing::warn!(server = id, %error, "could not store a Hub sign-in record");
                    }
                }
                Err(error) => {
                    tracing::warn!(server = id, %error, "could not encode a Hub sign-in record")
                }
            }
        }
        if let Ok(mut map) = self.records.write() {
            map.insert(id.to_owned(), record);
        }
    }

    async fn remove(&self, id: &str) -> Option<AuthRecord> {
        let taken = self.records.write().ok().and_then(|mut map| map.remove(id));
        if let Some(db) = &self.db {
            let sid = id.to_owned();
            let removed = db
                .call(move |c| {
                    c.execute(
                        "DELETE FROM mcp_hub_auth WHERE server_id = ?1",
                        params![sid],
                    )?;
                    Ok(())
                })
                .await;
            if let Err(error) = removed {
                tracing::warn!(server = id, %error, "could not delete a Hub sign-in record");
            }
        }
        taken
    }
}

/// `{status, scopes}` of a server that needs or has a sign-in.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct UpstreamAuthView {
    pub(crate) status: &'static str,
    pub(crate) scopes: Vec<String>,
}

/// Answer of `POST /api/mcp/upstreams/{id}/login`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SignInStart {
    pub(crate) authorize_url: String,
    pub(crate) expires_in_s: u64,
    pub(crate) redirect_uri: String,
}

#[derive(Debug)]
pub(crate) enum SignInError {
    NotFound,
    /// Not an HTTP server, or one with a fixed `Authorization` header.
    Unsupported,
    /// No pending sign-in has this `state` (unknown, used or expired).
    NotPending,
    Failed(String),
}

/// The server URL when sign-in can apply to `cfg`: an HTTP server without a
/// fixed `Authorization` header.
pub(super) fn sign_in_url(cfg: &UpstreamMcpConfig) -> Option<&str> {
    match &cfg.transport {
        UpstreamTransport::Http { url, headers }
            if !headers
                .keys()
                .any(|k| k.trim().eq_ignore_ascii_case("authorization")) =>
        {
            Some(url.trim())
        }
        _ => None,
    }
}

pub(super) fn needs_sign_in_message(cfg: &UpstreamMcpConfig) -> String {
    let label = cfg.label.as_deref().unwrap_or(&cfg.id);
    format!("{label} needs sign-in: open Muqun settings > MCP Hub and sign in")
}

/// The redirect URI: this gateway's loopback address, where agents reach
/// `/mcp`. An error when this gateway does not listen on loopback.
pub(crate) fn callback_url(listen: &str) -> Result<String, String> {
    const NOT_LISTENING: &str = "this gateway does not listen on a loopback address, \
         so the browser cannot come back to it; listen on 127.0.0.1 or 0.0.0.0";
    if !crate::mcp::serves_agents(listen) {
        return Err(NOT_LISTENING.into());
    }
    let mut url = reqwest::Url::parse(&crate::mcp::local_url(listen))
        .map_err(|_| NOT_LISTENING.to_owned())?;
    if !url.host_str().is_some_and(is_plain_loopback) {
        return Err(NOT_LISTENING.into());
    }
    url.set_path(CALLBACK_PATH);
    url.set_query(None);
    Ok(url.to_string())
}

/// What discovery found for one server.
struct Discovered {
    resource: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: String,
    revocation_endpoint: Option<String>,
    scopes: Vec<String>,
}

struct TokenAnswer {
    access_token: String,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
    scope: Option<String>,
}

enum TokenError {
    /// The authorization server refused (`invalid_grant` and the like).
    Refused(String),
    /// Network, timeout, or an answer that could not be read.
    Other(String),
}

/// The scopes a sign-in asks for, from a server's metadata: well-formed
/// scope tokens (RFC 6749 section 3.3) only, each once, at most [`MAX_SCOPES`]. An
/// odd entry is dropped, not an error.
fn clean_scopes(raw: Vec<String>) -> Vec<String> {
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| matches!(b, 0x21 | 0x23..=0x5B | 0x5D..=0x7E))
    };
    let mut out: Vec<String> = Vec::new();
    for scope in raw {
        if out.len() == MAX_SCOPES {
            break;
        }
        if valid(&scope) && !out.contains(&scope) {
            out.push(scope);
        }
    }
    out
}

/// The same scopes in any order (both lists hold each scope once).
fn same_scopes(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().all(|s| b.contains(s))
}

/// A refusal that means the authorization server no longer knows or allows
/// this client: the next sign-in registers anew.
fn client_gone(code: &str) -> bool {
    matches!(code, "invalid_client" | "unauthorized_client")
}

/// An OAuth error code from a remote answer, reduced to harmless characters.
fn clean_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect()
}

fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// A loopback IP literal or `localhost` (not a `*.localhost` name).
fn is_plain_loopback(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn trim_slash(s: &str) -> &str {
    s.trim_end_matches('/')
}

pub(super) fn is_bearer_challenge(header: &str) -> bool {
    header
        .to_ascii_lowercase()
        .split(',')
        .any(|part| part.trim_start().starts_with("bearer"))
}

fn resource_metadata_param(header: &str) -> Option<String> {
    const KEY: &str = "resource_metadata=";
    let at = header.to_ascii_lowercase().find(KEY)?;
    let rest = &header[at + KEY.len()..];
    let value = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split([',', ' ']).next()?,
    };
    (!value.is_empty()).then(|| value.to_owned())
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// The small static page the browser's callback answers.
pub(crate) fn callback_page(
    ok: bool,
    detail: &str,
) -> (
    axum::http::StatusCode,
    [(axum::http::HeaderName, &'static str); 1],
    String,
) {
    let (status, title) = if ok {
        (
            axum::http::StatusCode::OK,
            "Signed in. You can close this tab.",
        )
    } else {
        (
            axum::http::StatusCode::BAD_REQUEST,
            "Sign-in did not finish.",
        )
    };
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Muqun</title></head>\
         <body style=\"font-family:sans-serif;margin:3em\"><h1>{}</h1><p>{}</p></body></html>",
        html_escape(title),
        html_escape(detail)
    );
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
}

impl McpHub {
    /// Read the stored sign-in records, discarding any whose server is gone,
    /// changed its URL or no longer takes sign-in.
    pub(crate) async fn load_auth(&self) {
        let Some(db) = &self.auth.store.db else {
            return;
        };
        let rows = db
            .call(|c| {
                let mut stmt = c.prepare("SELECT server_id, record FROM mcp_hub_auth")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "could not read Hub sign-in records");
                return;
            }
        };
        for (id, text) in rows {
            let record = serde_json::from_str::<AuthRecord>(&text).ok();
            let bound = match (record, self.get_config(&id)) {
                (Some(record), Some(cfg))
                    if sign_in_url(&cfg) == Some(record.server_url.as_str()) =>
                {
                    Some(record)
                }
                _ => None,
            };
            match bound {
                Some(record) => {
                    if let Ok(mut map) = self.auth.store.records.write() {
                        map.insert(id, record);
                    }
                }
                None => {
                    self.auth.store.remove(&id).await;
                }
            }
        }
    }

    /// The `auth` part of a server's view: absent when it needs no sign-in.
    pub(super) fn auth_view(&self, cfg: &UpstreamMcpConfig) -> Option<UpstreamAuthView> {
        let url = sign_in_url(cfg)?;
        let record = self.auth.bound_record(cfg);
        let scopes = record
            .as_ref()
            .map(|r| r.scopes.clone())
            .unwrap_or_default();
        let status = if self.auth.pending_for(&cfg.id, url) {
            "signing_in"
        } else if let Some(record) = &record {
            if record.signed_in(now_ms()) {
                "signed_in"
            } else {
                "needs_sign_in"
            }
        } else if self.auth.is_challenged(&cfg.id) {
            "needs_sign_in"
        } else {
            return None;
        };
        Some(UpstreamAuthView { status, scopes })
    }

    /// An HTTP JSON-RPC call that carries the server's access token when it
    /// has a sign-in: renewed when about to end, and once more on a 401.
    /// A server without a record is asked every time, so one that stops
    /// asking for sign-in recovers on its own.
    pub(super) async fn signed_http_rpc(
        &self,
        cfg: &UpstreamMcpConfig,
        worker: &Arc<UpstreamWorker>,
        method: &str,
        params: Value,
        mcp_name: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let UpstreamTransport::Http { url, headers } = &cfg.transport else {
            return Err("not an HTTP server".into());
        };
        let applies = sign_in_url(cfg).is_some();
        let mut token = self.bearer_for(cfg).await?;
        let mut retried = false;
        loop {
            let mut effective = headers.clone();
            if let Some(t) = &token {
                effective.insert("Authorization".into(), format!("Bearer {t}"));
            }
            let outcome = self
                .http_rpc(
                    url,
                    &effective,
                    cfg.isolation,
                    worker,
                    method,
                    params.clone(),
                    mcp_name,
                    timeout,
                )
                .await;
            let Err(HttpRpcErr::Unauthorized { bearer }) = outcome else {
                if outcome.is_ok() && token.is_none() {
                    self.auth.set_challenged(&cfg.id, false);
                }
                return outcome.map_err(HttpRpcErr::into_message);
            };
            if !applies || !bearer {
                return Err(HttpRpcErr::Unauthorized { bearer }.into_message());
            }
            match token.take() {
                None => {
                    self.auth.set_challenged(&cfg.id, true);
                    return Err(needs_sign_in_message(cfg));
                }
                Some(stale) if !retried => {
                    retried = true;
                    *worker.http_session_id.lock().await = None;
                    token = Some(self.refresh_tokens(cfg, Some(&stale)).await?);
                }
                Some(_) => {
                    return Err(format!(
                        "{} refused its renewed access token",
                        cfg.label.as_deref().unwrap_or(&cfg.id)
                    ));
                }
            }
        }
    }

    /// The access token to send, `None` when the server has no sign-in.
    async fn bearer_for(&self, cfg: &UpstreamMcpConfig) -> Result<Option<String>, String> {
        let Some(record) = self.auth.bound_record(cfg) else {
            return Ok(None);
        };
        if let Some(access) = record.fresh_access(now_ms()) {
            return Ok(Some(access.to_owned()));
        }
        if record.refresh_token.is_none() {
            return Err(needs_sign_in_message(cfg));
        }
        self.refresh_tokens(cfg, record.access_token.as_deref())
            .await
            .map(Some)
    }

    /// Renew the tokens, one refresh per server at a time: a caller that
    /// waited finds the token another one already renewed. `stale` is the
    /// access token found wanting; a stored token that differs from it and is
    /// still good is returned without asking the server.
    async fn refresh_tokens(
        &self,
        cfg: &UpstreamMcpConfig,
        stale: Option<&str>,
    ) -> Result<String, String> {
        let guard = self.auth.refresh_lock(&cfg.id).lock_owned().await;
        let Some(mut record) = self.auth.bound_record(cfg) else {
            return Err(needs_sign_in_message(cfg));
        };
        if let Some(access) = record.fresh_access(now_ms()) {
            if Some(access) != stale {
                return Ok(access.to_owned());
            }
        }
        let (Some(refresh), Some(client_id)) =
            (record.refresh_token.clone(), record.client_id.clone())
        else {
            record.drop_tokens();
            self.auth.store.save(&cfg.id, record).await;
            return Err(needs_sign_in_message(cfg));
        };
        let form = vec![
            ("grant_type", "refresh_token".to_owned()),
            ("refresh_token", refresh),
            ("client_id", client_id),
            ("resource", record.resource.clone()),
        ];
        match self.exchange(&cfg.id, guard, record, form, true).await {
            Ok(access) => Ok(access),
            Err(TokenError::Refused(_)) => Err(needs_sign_in_message(cfg)),
            Err(TokenError::Other(msg)) => Err(format!(
                "{}: token refresh failed: {msg}",
                cfg.label.as_deref().unwrap_or(&cfg.id)
            )),
        }
    }

    /// Run discovery and registration for `id` and open a pending sign-in.
    pub(crate) async fn start_sign_in(
        &self,
        id: &str,
        redirect_uri: &str,
    ) -> Result<SignInStart, SignInError> {
        let cfg = self.get_config(id).ok_or(SignInError::NotFound)?;
        let url = sign_in_url(&cfg)
            .ok_or(SignInError::Unsupported)?
            .to_owned();
        let found = self.discover(&url).await.map_err(SignInError::Failed)?;
        // A sign-in started again before the last one finished may have met
        // an authorization server that forgot this client (it says so only
        // in the browser): register anew then.
        let unfinished = self.auth.has_live_pending(id) || self.auth.is_client_gone(id);
        let reuse = self
            .auth
            .bound_record(&cfg)
            .filter(|r| {
                !unfinished
                    && r.issuer == found.issuer
                    && r.redirect_uri == redirect_uri
                    && same_scopes(&r.client_scopes, &found.scopes)
            })
            .and_then(|r| r.client_id);
        let client_id = match reuse {
            Some(client_id) => client_id,
            None => self
                .register_client(
                    &found.registration_endpoint,
                    redirect_uri,
                    &found.scopes,
                    &url,
                )
                .await
                .map_err(SignInError::Failed)?,
        };
        // Stored only by a successful finish; a signed-in server keeps its
        // record and tokens until then.
        let record = AuthRecord {
            server_url: url,
            resource: found.resource,
            issuer: found.issuer,
            authorization_endpoint: found.authorization_endpoint,
            token_endpoint: found.token_endpoint,
            revocation_endpoint: found.revocation_endpoint,
            client_id: Some(client_id.clone()),
            redirect_uri: redirect_uri.to_owned(),
            client_scopes: found.scopes.clone(),
            scopes: found.scopes,
            access_token: None,
            access_expires_ms: None,
            refresh_token: None,
        };
        let mut authorize = reqwest::Url::parse(&record.authorization_endpoint)
            .map_err(|_| SignInError::Failed("authorization endpoint is not a URL".into()))?;
        let state = crate::generate_token();
        let verifier = crate::generate_token();
        {
            let mut q = authorize.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", &client_id)
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("code_challenge", &pkce_challenge(&verifier))
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &state)
                .append_pair("resource", &record.resource);
            if !record.scopes.is_empty() {
                q.append_pair("scope", &record.scopes.join(" "));
            }
        }
        {
            let mut map = self
                .auth
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.retain(|_, p| p.server_id != id && p.live());
            while map.len() >= MAX_PENDING {
                let oldest = map
                    .iter()
                    .min_by_key(|(_, p)| p.created)
                    .map(|(k, _)| k.clone());
                match oldest {
                    Some(key) => map.remove(&key),
                    None => break,
                };
            }
            map.insert(
                state,
                Pending {
                    server_id: id.to_owned(),
                    verifier,
                    created: Instant::now(),
                    record,
                },
            );
        }
        Ok(SignInStart {
            authorize_url: authorize.to_string(),
            expires_in_s: PENDING_TTL.as_secs(),
            redirect_uri: redirect_uri.to_owned(),
        })
    }

    /// Finish the pending sign-in `state` names with the browser's answer.
    /// `expected_id`: the server the caller says it is finishing; a pending
    /// sign-in of another server is left alone. Returns the server id.
    pub(crate) async fn finish_sign_in(
        &self,
        expected_id: Option<&str>,
        code: Option<&str>,
        state: Option<&str>,
        error: Option<&str>,
    ) -> Result<String, SignInError> {
        let state = state
            .filter(|s| !s.is_empty())
            .ok_or(SignInError::NotPending)?;
        let id = {
            let mut map = self
                .auth
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(found) = map.get(state) else {
                return Err(SignInError::NotPending);
            };
            if !found.live() {
                map.remove(state);
                return Err(SignInError::NotPending);
            }
            if expected_id.is_some_and(|id| id != found.server_id) {
                return Err(SignInError::NotPending);
            }
            found.server_id.clone()
        };
        // The server's lock first, then the entry: a sign-out or a refresh
        // in flight is over before this sign-in uses it.
        let guard = self.auth.refresh_lock(&id).lock_owned().await;
        let pending = self
            .auth
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(state)
            .filter(Pending::live)
            .ok_or(SignInError::NotPending)?;
        let cfg = self.get_config(&id).ok_or(SignInError::NotFound)?;
        if sign_in_url(&cfg) != Some(pending.record.server_url.as_str()) {
            return Err(SignInError::Failed(
                "the server changed during sign-in".into(),
            ));
        }
        if let Some(error) = error {
            let code = clean_code(error);
            if client_gone(&code) {
                self.auth.note_client_gone(&id);
            }
            let msg = format!("sign-in was refused ({code})");
            self.note_sign_in_error(&id, &msg);
            return Err(SignInError::Failed(msg));
        }
        let code = code
            .filter(|c| !c.is_empty())
            .ok_or_else(|| SignInError::Failed("the answer carries no code".into()))?;
        let record = pending.record;
        let form = vec![
            ("grant_type", "authorization_code".to_owned()),
            ("code", code.to_owned()),
            ("redirect_uri", record.redirect_uri.clone()),
            ("client_id", record.client_id.clone().unwrap_or_default()),
            ("code_verifier", pending.verifier),
            ("resource", record.resource.clone()),
        ];
        match self.exchange(&id, guard, record, form, false).await {
            Ok(_) => Ok(id),
            Err(TokenError::Refused(code)) => {
                if client_gone(&code) {
                    self.auth.note_client_gone(&id);
                }
                let msg = format!("the authorization server refused the sign-in ({code})");
                self.note_sign_in_error(&id, &msg);
                Err(SignInError::Failed(msg))
            }
            Err(TokenError::Other(msg)) => {
                let msg = format!("sign-in failed: {msg}");
                self.note_sign_in_error(&id, &msg);
                Err(SignInError::Failed(msg))
            }
        }
    }

    fn note_sign_in_error(&self, id: &str, msg: &str) {
        if let Ok(mut runtime) = self.runtime.write() {
            let entry = runtime.entry(id.to_owned()).or_default();
            entry.healthy = false;
            entry.last_error = Some(msg.to_owned());
        }
    }

    /// Forget `id`'s tokens (and, with `forget_client`, its whole record),
    /// revoking the refresh token where the server allows. Returns whether
    /// there was anything to forget.
    pub(crate) async fn sign_out(&self, id: &str, forget_client: bool) -> bool {
        self.auth.drop_pending_for(id);
        self.auth.reset_memory(id);
        // After any refresh in flight, so it cannot write the tokens back.
        let lock = self.auth.refresh_lock(id);
        let guard = lock.lock().await;
        let record = if forget_client {
            self.auth.store.remove(id).await
        } else {
            let current = self
                .auth
                .store
                .records
                .read()
                .ok()
                .and_then(|m| m.get(id).cloned());
            if let Some(mut kept) = current.clone() {
                kept.drop_tokens();
                self.auth.store.save(id, kept).await;
            }
            current
        };
        if let Ok(mut workers) = self.workers.write() {
            workers.remove(id);
        }
        drop(guard);
        if self.get_config(id).is_none() {
            self.auth.forget_lock(id);
        }
        let Some(record) = record else {
            return false;
        };
        if let (Some(endpoint), Some(token), Some(client_id)) = (
            record.revocation_endpoint.as_deref(),
            record.refresh_token.as_deref(),
            record.client_id.as_deref(),
        ) {
            let form = [
                ("token", token),
                ("token_type_hint", "refresh_token"),
                ("client_id", client_id),
            ];
            if self.check_auth_url(endpoint, &record.server_url).is_ok() {
                let _ = self
                    .http
                    .post(endpoint)
                    .timeout(REVOKE_TIMEOUT)
                    .form(&form)
                    .send()
                    .await;
            }
        }
        true
    }

    /// After an edit: drop a record made for another URL, or for a server
    /// that no longer takes sign-in.
    pub(crate) async fn drop_stale_auth(&self, id: &str) {
        let Some(cfg) = self.get_config(id) else {
            self.sign_out(id, true).await;
            return;
        };
        // After an exchange in flight, which may still save a record for
        // the URL it started with.
        let lock = self.auth.refresh_lock(id);
        let guard = lock.lock().await;
        let stale = self.auth.store.records.read().is_ok_and(|m| {
            m.get(id)
                .is_some_and(|r| Some(r.server_url.as_str()) != sign_in_url(&cfg))
        });
        drop(guard);
        if stale {
            self.sign_out(id, true).await;
        }
    }

    /// Probe after a finished sign-in so the tools show up at once.
    pub(crate) async fn probe_after_sign_in(&self, id: &str) -> Option<super::UpstreamView> {
        let cfg = self.get_config(id)?;
        let state = self
            .probe_config(
                &cfg,
                Some(Duration::from_secs(super::LAZY_PROBE_MAX_TIMEOUT_S)),
            )
            .await;
        let auth = self.auth_view(&cfg);
        Some(super::upstream_view(cfg, state, auth))
    }

    // ---- outbound requests (all through the Hub's guarded client) --------

    /// A URL the sign-in for `server_url` may contact or send a browser to:
    /// `https`; never a blocked or self-loop target. Only a server that is
    /// itself on this computer (a loopback address or `localhost`) may name
    /// endpoints on this computer, and only it may use plain `http` for them.
    fn check_auth_url(&self, raw: &str, server_url: &str) -> Result<reqwest::Url, String> {
        let parsed =
            reqwest::Url::parse(raw.trim()).map_err(|_| "sign-in URL is not valid".to_owned())?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("sign-in URL must not embed credentials".into());
        }
        let host = parsed.host_str().unwrap_or_default();
        let local_server = reqwest::Url::parse(server_url.trim())
            .ok()
            .is_some_and(|u| u.host_str().is_some_and(is_plain_loopback));
        if is_loopback_host(host) && !local_server {
            return Err(format!(
                "sign-in endpoint is on this computer but the server is not: {}",
                parsed.origin().ascii_serialization()
            ));
        }
        match parsed.scheme() {
            "https" => {}
            "http" if local_server && is_plain_loopback(host) => {}
            _ => {
                return Err(format!(
                    "sign-in endpoint is not https: {}",
                    parsed.origin().ascii_serialization()
                ))
            }
        }
        self.check_outbound_url(raw)?;
        Ok(parsed)
    }

    /// GET a JSON object.
    async fn fetch_json(
        &self,
        url: &str,
        server_url: &str,
    ) -> Result<serde_json::Map<String, Value>, String> {
        self.check_auth_url(url, server_url)?;
        let resp = self
            .http
            .get(url)
            .timeout(AUTH_HTTP_TIMEOUT)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        let text = read_bounded_http_body(resp, false, 0, MAX_AUTH_BODY_BYTES).await?;
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(map),
            _ => Err("not a JSON object".into()),
        }
    }

    async fn discover(&self, server_url: &str) -> Result<Discovered, String> {
        let server = self.check_auth_url(server_url, server_url)?;
        // 1. An unauthenticated request answers 401 with the challenge.
        let resp = self
            .http
            .post(server_url)
            .timeout(AUTH_HTTP_TIMEOUT)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": MCP_CLIENT_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "muqun-gateway-hub", "version": env!("CARGO_PKG_VERSION") }
                }
            }))
            .send()
            .await
            .map_err(|e| format!("could not reach the server: {e}"))?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Err(format!(
                "the server answered HTTP {} and does not ask for sign-in",
                resp.status()
            ));
        }
        let challenge = resp
            .headers()
            .get_all(reqwest::header::WWW_AUTHENTICATE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(", ");
        drop(resp);

        // 2. Protected resource metadata (RFC 9728).
        let origin = server.origin().ascii_serialization();
        let path = trim_slash(server.path()).to_owned();
        let mut candidates = Vec::new();
        if let Some(meta) = resource_metadata_param(&challenge) {
            candidates.push(server.join(&meta).map(|u| u.to_string()).unwrap_or(meta));
        } else {
            if !path.is_empty() {
                candidates.push(format!(
                    "{origin}/.well-known/oauth-protected-resource{path}"
                ));
            }
            candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
        }
        let mut last = String::from("no resource metadata");
        let mut prm = None;
        for url in &candidates {
            match self.fetch_json(url, server_url).await {
                Ok(doc) if !strings(doc.get("authorization_servers")).is_empty() => {
                    prm = Some(doc);
                    break;
                }
                Ok(_) => last = "resource metadata names no authorization server".into(),
                Err(e) => last = format!("resource metadata: {e}"),
            }
        }
        let prm = prm.ok_or(last)?;
        let resource = prm
            .get("resource")
            .and_then(Value::as_str)
            .unwrap_or(server_url)
            .to_owned();
        let same_origin = reqwest::Url::parse(&resource)
            .is_ok_and(|r| r.origin().ascii_serialization() == origin);
        if !same_origin {
            return Err("resource metadata names a resource on another origin".into());
        }
        let mut scopes = clean_scopes(strings(prm.get("scopes_supported")));
        let issuer = strings(prm.get("authorization_servers"))
            .into_iter()
            .next()
            .unwrap_or_default();
        let issuer_url = self.check_auth_url(&issuer, server_url)?;

        // 3. Authorization server metadata (RFC 8414 / OpenID discovery).
        let iss_origin = issuer_url.origin().ascii_serialization();
        let iss_path = trim_slash(issuer_url.path()).to_owned();
        let iss_base = trim_slash(&issuer).to_owned();
        let candidates = if iss_path.is_empty() {
            vec![
                format!("{iss_origin}/.well-known/oauth-authorization-server"),
                format!("{iss_origin}/.well-known/openid-configuration"),
            ]
        } else {
            vec![
                format!("{iss_origin}/.well-known/oauth-authorization-server{iss_path}"),
                format!("{iss_origin}/.well-known/openid-configuration{iss_path}"),
                format!("{iss_base}/.well-known/oauth-authorization-server"),
                format!("{iss_base}/.well-known/openid-configuration"),
            ]
        };
        let mut last = String::from("no authorization server metadata");
        let mut asm = None;
        for url in &candidates {
            match self.fetch_json(url, server_url).await {
                Ok(doc) => {
                    let named = doc
                        .get("issuer")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if trim_slash(named) == iss_base {
                        asm = Some(doc);
                        break;
                    }
                    last = "authorization server metadata names another issuer".into();
                }
                Err(e) => last = format!("authorization server metadata: {e}"),
            }
        }
        let asm = asm.ok_or(last)?;
        let endpoint = |key: &str| -> Result<String, String> {
            let raw = asm
                .get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("the authorization server has no {key}"))?;
            self.check_auth_url(raw, server_url)?;
            Ok(raw.to_owned())
        };
        let registration_endpoint = endpoint("registration_endpoint").map_err(|_| {
            "the authorization server does not offer client registration".to_owned()
        })?;
        let authorization_endpoint = endpoint("authorization_endpoint")?;
        let token_endpoint = endpoint("token_endpoint")?;
        let revocation_endpoint = endpoint("revocation_endpoint").ok();
        if let Some(methods) = asm.get("code_challenge_methods_supported") {
            if !strings(Some(methods)).iter().any(|m| m == "S256") {
                return Err("the authorization server does not support S256 PKCE".into());
            }
        }
        if strings(asm.get("scopes_supported"))
            .iter()
            .any(|s| s == "offline_access")
            && !scopes.iter().any(|s| s == "offline_access")
        {
            // Without it no refresh token comes: it always gets a place.
            scopes.truncate(MAX_SCOPES - 1);
            scopes.push("offline_access".into());
        }
        Ok(Discovered {
            resource,
            issuer,
            authorization_endpoint,
            token_endpoint,
            registration_endpoint,
            revocation_endpoint,
            scopes,
        })
    }

    /// Dynamic client registration (RFC 7591) as a public client, for
    /// exactly the `scopes` its sign-ins will ask for.
    async fn register_client(
        &self,
        endpoint: &str,
        redirect_uri: &str,
        scopes: &[String],
        server_url: &str,
    ) -> Result<String, String> {
        self.check_auth_url(endpoint, server_url)?;
        let mut metadata = json!({
            "client_name": "Muqun Gateway",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        if !scopes.is_empty() {
            metadata["scope"] = json!(scopes.join(" "));
        }
        let resp = self
            .http
            .post(endpoint)
            .timeout(AUTH_HTTP_TIMEOUT)
            .header("Accept", "application/json")
            .json(&metadata)
            .send()
            .await
            .map_err(|e| format!("client registration failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("client registration failed (HTTP {status})"));
        }
        let text = read_bounded_http_body(resp, false, 0, MAX_AUTH_BODY_BYTES).await?;
        serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| {
                v.get("client_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|c| !c.is_empty())
            .ok_or_else(|| "client registration answered no client_id".into())
    }

    /// One token request for `id` and, when it succeeds, the durable save of
    /// `record` with the new tokens. It runs to the end in its own task while
    /// holding the server's lock, even when the caller goes away: the code or
    /// refresh token it sent is spent, so its answer must not be lost. A
    /// refused refresh (`refresh`) drops the tokens it renewed. A finished
    /// sign-in also clears the server's notes and its tokenless session.
    /// Returns the new access token.
    async fn exchange(
        &self,
        id: &str,
        guard: OwnedMutexGuard<()>,
        mut record: AuthRecord,
        form: Vec<(&'static str, String)>,
        refresh: bool,
    ) -> Result<String, TokenError> {
        self.check_auth_url(&record.token_endpoint, &record.server_url)
            .map_err(TokenError::Other)?;
        let (http, store, id) = (self.http.clone(), self.auth.store.clone(), id.to_owned());
        let worker = (!refresh).then(|| self.worker_for(&id));
        tokio::spawn(async move {
            let _guard = guard;
            match token_request(&http, &record.token_endpoint, &form).await {
                Ok(answer) => {
                    let access = answer.access_token.clone();
                    apply_tokens(&mut record, answer);
                    store.save(&id, record).await;
                    store.reset_memory(&id);
                    if let Some(worker) = worker {
                        // A new session, initialized with the token.
                        *worker.http_session_id.lock().await = None;
                    }
                    Ok(access)
                }
                Err(TokenError::Refused(code)) => {
                    if refresh {
                        record.drop_tokens();
                        if client_gone(&code) {
                            record.client_id = None;
                        }
                        store.save(&id, record).await;
                    }
                    Err(TokenError::Refused(code))
                }
                Err(other) => Err(other),
            }
        })
        .await
        .unwrap_or_else(|_| Err(TokenError::Other("the token request stopped".into())))
    }
}

/// A token endpoint request; the caller checked `endpoint`. Never puts the
/// answer's body into an error.
async fn token_request(
    http: &reqwest::Client,
    endpoint: &str,
    form: &[(&str, String)],
) -> Result<TokenAnswer, TokenError> {
    let resp = http
        .post(endpoint)
        .timeout(AUTH_HTTP_TIMEOUT)
        .header("Accept", "application/json")
        .form(form)
        .send()
        .await
        .map_err(|e| {
            TokenError::Other(if e.is_timeout() {
                "the token endpoint timed out".into()
            } else {
                "could not reach the token endpoint".into()
            })
        })?;
    let status = resp.status();
    let text = read_bounded_http_body(resp, false, 0, MAX_AUTH_BODY_BYTES)
        .await
        .map_err(TokenError::Other)?;
    let body = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        let code = body.get("error").and_then(Value::as_str).map(clean_code);
        // Only these say the grant or the client is no good; any other
        // answer keeps the tokens for the next try.
        return Err(match code {
            Some(code)
                if status.is_client_error()
                    && matches!(
                        code.as_str(),
                        "invalid_grant" | "invalid_client" | "unauthorized_client"
                    ) =>
            {
                TokenError::Refused(code)
            }
            Some(code) if !code.is_empty() => TokenError::Other(format!(
                "the token endpoint answered HTTP {status} ({code})"
            )),
            _ => TokenError::Other(format!("the token endpoint answered HTTP {status}")),
        });
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| TokenError::Other("the token answer carries no access token".into()))?;
    let bearer = body
        .get("token_type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("bearer"));
    if !bearer {
        return Err(TokenError::Other(
            "the token answer is not a Bearer token".into(),
        ));
    }
    Ok(TokenAnswer {
        access_token: access_token.to_owned(),
        expires_in: body.get("expires_in").and_then(Value::as_u64),
        refresh_token: body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        scope: body.get("scope").and_then(Value::as_str).map(str::to_owned),
    })
}

fn apply_tokens(record: &mut AuthRecord, answer: TokenAnswer) {
    record.access_token = Some(answer.access_token);
    record.access_expires_ms = answer
        .expires_in
        .map(|s| now_ms().saturating_add(s.saturating_mul(1000)));
    // A rotating server sends a new one; one that does not keeps the old.
    if let Some(refresh) = answer.refresh_token {
        record.refresh_token = Some(refresh);
    }
    if let Some(scope) = answer.scope {
        record.scopes = scope.split_whitespace().map(str::to_owned).collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_device, test_state, AppState};
    use axum::body::Body;
    use axum::extract::{Form, State as AxState};
    use axum::http::{HeaderMap, Request, StatusCode};
    use axum::response::IntoResponse as _;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tower::ServiceExt as _;

    /// A stateful authorization server and MCP server on one loopback port.
    #[derive(Default)]
    struct Mock {
        base: String,
        /// Authorization code -> (PKCE challenge, client id, scope asked for).
        codes: HashMap<String, (String, String, String)>,
        /// What the resource metadata offers.
        scopes: Vec<String>,
        /// Client id -> the scopes it was registered for.
        registered: HashMap<String, Vec<String>>,
        access: String,
        refresh: String,
        expires_in: u64,
        issued: u32,
        registrations: u32,
        /// (refresh token, resource) of every refresh request.
        refreshes: Vec<(String, String)>,
        /// The error code a refresh is answered with.
        refuse_refresh: Option<&'static str>,
        /// Takes calls without a token: the server stopped asking for sign-in.
        open: bool,
        revoked: Vec<String>,
    }
    type Shared = Arc<Mutex<Mock>>;

    fn issue(m: &mut Mock) -> Value {
        m.issued += 1;
        m.access = format!("secret-access-{}", m.issued);
        m.refresh = format!("secret-refresh-{}", m.issued);
        json!({
            "access_token": m.access,
            "token_type": "Bearer",
            "expires_in": m.expires_in,
            "refresh_token": m.refresh,
            "scope": "mcp:read offline_access",
        })
    }

    async fn mcp(
        AxState(mock): AxState<Shared>,
        headers: HeaderMap,
        Json(req): Json<Value>,
    ) -> axum::response::Response {
        let (base, access, open) = {
            let m = mock.lock().unwrap();
            (m.base.clone(), m.access.clone(), m.open)
        };
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !open && (access.is_empty() || auth != format!("Bearer {access}")) {
            let challenge = format!(
                "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\""
            );
            return (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response();
        }
        let method = req["method"].as_str().unwrap_or_default();
        if method == "notifications/initialized" {
            return StatusCode::ACCEPTED.into_response();
        }
        let result = match method {
            "initialize" => json!({ "protocolVersion": "2025-03-26", "capabilities": { "tools": {} } }),
            "tools/list" => json!({ "tools": [{ "name": "whoami", "inputSchema": { "type": "object" } }] }),
            "tools/call" => json!({ "content": [{ "type": "text", "text": "it is you" }] }),
            _ => return Json(json!({ "jsonrpc": "2.0", "id": req["id"], "error": { "code": -32601, "message": "no" } })).into_response(),
        };
        Json(json!({ "jsonrpc": "2.0", "id": req["id"], "result": result })).into_response()
    }

    async fn token(
        AxState(mock): AxState<Shared>,
        Form(form): Form<HashMap<String, String>>,
    ) -> axum::response::Response {
        // Slow enough that concurrent refreshes would overlap.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut m = mock.lock().unwrap();
        let refuse =
            |code: &str| (StatusCode::BAD_REQUEST, Json(json!({ "error": code }))).into_response();
        let field = |k: &str| form.get(k).cloned().unwrap_or_default();
        if !m.registered.contains_key(&field("client_id")) {
            return refuse("invalid_client");
        }
        if field("resource") != format!("{}/mcp", m.base) {
            return refuse("invalid_target");
        }
        match field("grant_type").as_str() {
            "authorization_code" => {
                let Some((challenge, client_id, scope)) = m.codes.remove(&field("code")) else {
                    return refuse("invalid_grant");
                };
                // Standing in for the authorize request, which this server
                // refuses for scopes the client was not registered for.
                let allowed = &m.registered[&client_id];
                if client_id != field("client_id")
                    || scope
                        .split_whitespace()
                        .any(|s| !allowed.iter().any(|a| a == s))
                {
                    return refuse("invalid_scope");
                }
                if pkce_challenge(&field("code_verifier")) != challenge {
                    return refuse("invalid_grant");
                }
                Json(issue(&mut m)).into_response()
            }
            "refresh_token" => {
                m.refreshes
                    .push((field("refresh_token"), field("resource")));
                if let Some(code) = m.refuse_refresh {
                    return refuse(code);
                }
                if field("refresh_token") != m.refresh {
                    return refuse("invalid_grant");
                }
                Json(issue(&mut m)).into_response()
            }
            _ => refuse("unsupported_grant_type"),
        }
    }

    async fn start_mock() -> Shared {
        let mock: Shared = Arc::default();
        let app = Router::new()
            .route("/mcp", post(mcp))
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(|AxState(m): AxState<Shared>| async move {
                    let m = m.lock().unwrap();
                    Json(json!({
                        "resource": format!("{}/mcp", m.base),
                        "authorization_servers": [format!("{}/as", m.base)],
                        "scopes_supported": m.scopes,
                    }))
                }),
            )
            // The path-inserted form answers a web page, not metadata.
            .route(
                "/.well-known/oauth-authorization-server/as",
                get(|| async { ([("content-type", "text/html")], "<html>login</html>") }),
            )
            .route(
                "/as/.well-known/oauth-authorization-server",
                get(|AxState(m): AxState<Shared>| async move {
                    let base = m.lock().unwrap().base.clone();
                    Json(json!({
                        "issuer": format!("{base}/as"),
                        "authorization_endpoint": format!("{base}/as/authorize"),
                        "token_endpoint": format!("{base}/as/token"),
                        "registration_endpoint": format!("{base}/as/register"),
                        "revocation_endpoint": format!("{base}/as/revoke"),
                        "code_challenge_methods_supported": ["S256"],
                        "scopes_supported": ["mcp:read", "offline_access"],
                    }))
                }),
            )
            .route(
                "/as/register",
                post(|AxState(m): AxState<Shared>, Json(body): Json<Value>| async move {
                    assert_eq!(body["token_endpoint_auth_method"], "none");
                    let mut m = m.lock().unwrap();
                    m.registrations += 1;
                    let client_id = format!("client-{}", m.registrations);
                    let scopes = body["scope"]
                        .as_str()
                        .unwrap_or_default()
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect();
                    m.registered.insert(client_id.clone(), scopes);
                    (StatusCode::CREATED, Json(json!({ "client_id": client_id })))
                }),
            )
            .route("/as/token", post(token))
            .route(
                "/as/revoke",
                post(|AxState(m): AxState<Shared>, Form(f): Form<HashMap<String, String>>| async move {
                    m.lock().unwrap().revoked.push(f.get("token").cloned().unwrap_or_default());
                    StatusCode::OK
                }),
            )
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        mock.lock().unwrap().base = format!("http://{}", listener.local_addr().unwrap());
        mock.lock().unwrap().expires_in = 3600;
        mock.lock().unwrap().scopes = vec!["mcp:read".into()];
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        mock
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, String) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer device-tok");
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let req = req
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn setup() -> (AppState, Router) {
        let state = test_state("admin", vec![test_device("d1", "device-tok")]);
        let app = super::super::mount(Router::new()).with_state(state.clone());
        (state, app)
    }

    async fn put_server(app: &Router, url: &str, headers: Value) {
        let (status, body) = send(
            app,
            "PUT",
            "/api/mcp/upstreams/remote",
            Some(json!({ "label": "Remote", "transport": { "kind": "http", "url": url, "headers": headers } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    fn auth_status(state: &AppState) -> Option<&'static str> {
        state
            .mcp_hub
            .list_views()
            .into_iter()
            .find(|v| v.id == "remote")
            .and_then(|v| v.auth)
            .map(|a| a.status)
    }

    /// Start a sign-in; the browser's approval is simulated by giving the
    /// mock the code with the authorize URL's challenge. Returns
    /// (authorize URL query, state).
    async fn start(app: &Router, mock: &Shared, code: &str) -> (HashMap<String, String>, String) {
        let (status, body) = send(app, "POST", "/api/mcp/upstreams/remote/login", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let started: Value = serde_json::from_str(&body).unwrap();
        let url = reqwest::Url::parse(started["authorize_url"].as_str().unwrap()).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        mock.lock().unwrap().codes.insert(
            code.into(),
            (
                query["code_challenge"].clone(),
                query["client_id"].clone(),
                query.get("scope").cloned().unwrap_or_default(),
            ),
        );
        let state = query["state"].clone();
        (query, state)
    }

    async fn callback(app: &Router, code: &str, state: &str) -> (StatusCode, String) {
        send(
            app,
            "GET",
            &format!("{CALLBACK_PATH}?code={code}&state={state}"),
            None,
        )
        .await
    }

    async fn sign_in(app: &Router, mock: &Shared) {
        let (_, state) = start(app, mock, "code-ok").await;
        let (status, page) = callback(app, "code-ok", &state).await;
        assert_eq!(status, StatusCode::OK, "{page}");
    }

    async fn rows(state: &AppState) -> i64 {
        state
            .db
            .call(|c| Ok(c.query_row("SELECT count(*) FROM mcp_hub_auth", [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn browser_sign_in_discovers_registers_and_then_serves_tool_calls() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        let hub = &state.mcp_hub;

        // Unsigned: the call fails at once with the sign-in message and the
        // search skips the server without failing.
        let err = hub
            .call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, super::super::HubCallError::UpstreamFailed(m) if m.contains("Remote needs sign-in")),
            "{err:?}"
        );
        let search = hub
            .search_tools(super::super::CallerScope::LocalOwner, None, None, false, 10)
            .await;
        assert!(search["tools"].as_array().unwrap().is_empty());
        assert_eq!(auth_status(&state), Some("needs_sign_in"));
        // Only needing sign-in is not shown as an error.
        let view = hub
            .list_views()
            .into_iter()
            .find(|v| v.id == "remote")
            .unwrap();
        assert_eq!(view.last_error, None);

        let (query, first_state) = start(&app, &mock, "code-1").await;
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["resource"], format!("{base}/mcp"));
        assert_eq!(query["scope"], "mcp:read offline_access");
        assert_eq!(query["client_id"], "client-1");
        assert_eq!(auth_status(&state), Some("signing_in"));

        // An unknown state changes nothing; an expired one is not honoured.
        let (status, _) = callback(&app, "code-1", "not-a-state").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(auth_status(&state), Some("signing_in"));
        hub.auth.backdate_pending(PENDING_TTL);
        let (status, _) = callback(&app, "code-1", &first_state).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(mock.lock().unwrap().issued, 0, "no code was exchanged");
        assert_eq!(auth_status(&state), Some("needs_sign_in"));

        // A second sign-in finishes; the expired one stored nothing.
        let (_, second_state) = start(&app, &mock, "code-2").await;
        let (status, page) = callback(&app, "code-2", &second_state).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(rows(&state).await, 1);
        // Used once: a replay changes nothing.
        let (status, _) = callback(&app, "code-2", &second_state).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(mock.lock().unwrap().issued, 1);

        assert_eq!(auth_status(&state), Some("signed_in"));
        let called = hub
            .call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
            .await
            .unwrap();
        assert_eq!(called["result"]["content"][0]["text"], "it is you");
        let view = hub
            .list_views()
            .into_iter()
            .find(|v| v.id == "remote")
            .unwrap();
        assert_eq!(view.tool_count, 1, "probed after the sign-in");

        // No token or verifier in the list answer.
        let (_, listed) = send(&app, "GET", "/api/mcp/upstreams", None).await;
        assert!(listed.contains("\"signed_in\""), "{listed}");
        assert!(!listed.contains("secret-"), "{listed}");
    }

    #[tokio::test]
    async fn refresh_is_single_flight_rotates_and_a_refused_one_asks_for_sign_in() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        sign_in(&app, &mock).await;
        state.mcp_hub.auth.expire_access("remote");

        // Eight calls with an expired access token: one refresh.
        let calls = (0..8).map(|_| {
            state.mcp_hub.call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
        });
        for outcome in futures::future::join_all(calls).await {
            outcome.unwrap();
        }
        {
            let m = mock.lock().unwrap();
            assert_eq!(m.refreshes.len(), 1, "{:?}", m.refreshes);
            assert_eq!(
                m.refreshes[0],
                ("secret-refresh-1".into(), format!("{base}/mcp"))
            );
        }

        // The server stops taking the access token: a 401 refreshes once with
        // the rotated refresh token and the call goes through.
        mock.lock().unwrap().access = "rejected-now".into();
        state
            .mcp_hub
            .call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
            .await
            .unwrap();
        assert_eq!(mock.lock().unwrap().refreshes[1].0, "secret-refresh-2");

        // Any other refusal keeps the tokens for the next try.
        {
            let mut m = mock.lock().unwrap();
            m.access = "rejected-again".into();
            m.refuse_refresh = Some("temporarily_unavailable");
        }
        let err = call(&state).await.unwrap_err();
        assert!(
            matches!(&err, super::super::HubCallError::UpstreamFailed(m) if m.contains("token refresh failed")),
            "{err:?}"
        );
        assert_eq!(auth_status(&state), Some("signed_in"));

        // A client the server no longer allows drops the tokens and the
        // client; the server asks for sign-in and the next one registers.
        mock.lock().unwrap().refuse_refresh = Some("unauthorized_client");
        let err = state
            .mcp_hub
            .call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, super::super::HubCallError::UpstreamFailed(m) if m.contains("needs sign-in")),
            "{err:?}"
        );
        assert_eq!(auth_status(&state), Some("needs_sign_in"));
        assert_eq!(
            mock.lock().unwrap().refreshes.last().unwrap().0,
            "secret-refresh-3"
        );
        start(&app, &mock, "code-again").await;
        assert_eq!(mock.lock().unwrap().registrations, 2);
    }

    #[tokio::test]
    async fn a_fixed_authorization_header_never_enters_the_sign_in_flow() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(
            &app,
            &format!("{base}/mcp"),
            json!({ "Authorization": "Bearer fixed" }),
        )
        .await;
        let err = state
            .mcp_hub
            .call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, super::super::HubCallError::UpstreamFailed(m) if m.contains("401") && !m.contains("sign-in")),
            "{err:?}"
        );
        assert_eq!(auth_status(&state), None);
        let (status, _) = send(&app, "POST", "/api/mcp/upstreams/remote/login", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(mock.lock().unwrap().registrations, 0);
    }

    #[tokio::test]
    async fn the_record_goes_with_a_url_change_and_with_the_server() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        sign_in(&app, &mock).await;
        assert_eq!(rows(&state).await, 1);

        put_server(&app, &format!("{base}/elsewhere"), json!({})).await;
        assert_eq!(rows(&state).await, 0);
        assert_eq!(auth_status(&state), None);
        assert!(mock
            .lock()
            .unwrap()
            .revoked
            .contains(&"secret-refresh-1".to_owned()));

        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        sign_in(&app, &mock).await;
        assert_eq!(rows(&state).await, 1);
        let (status, _) = send(&app, "DELETE", "/api/mcp/upstreams/remote", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(rows(&state).await, 0);
        assert!(mock
            .lock()
            .unwrap()
            .revoked
            .contains(&"secret-refresh-2".to_owned()));
    }

    async fn call(state: &AppState) -> Result<Value, super::super::HubCallError> {
        state
            .mcp_hub
            .call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
            .await
    }

    #[tokio::test]
    async fn a_new_sign_in_leaves_a_working_one_alone_until_it_succeeds() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        sign_in(&app, &mock).await;

        // Started twice: the second registers a new client. Neither touches
        // the signed-in record, and an expired one counts as absent.
        start(&app, &mock, "code-a").await;
        let (query, second) = start(&app, &mock, "code-b").await;
        assert_eq!(query["client_id"], "client-2");
        assert_eq!(auth_status(&state), Some("signing_in"));
        call(&state).await.unwrap();

        // The browser says the new client is unknown: the old one stays.
        let (status, _) = send(
            &app,
            "GET",
            &format!("{CALLBACK_PATH}?error=invalid_client&state={second}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(auth_status(&state), Some("signed_in"));

        // The next sign-in registers anew; a refused exchange changes
        // nothing either.
        let (query, third) = start(&app, &mock, "code-c").await;
        assert_eq!(query["client_id"], "client-3");
        let (status, _) = callback(&app, "code-wrong", &third).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        start(&app, &mock, "code-d").await;
        state.mcp_hub.auth.backdate_pending(PENDING_TTL);
        assert_eq!(auth_status(&state), Some("signed_in"));

        // Still client-1 with its tokens: a refresh goes through.
        state.mcp_hub.auth.expire_access("remote");
        call(&state).await.unwrap();
        assert_eq!(
            mock.lock().unwrap().refreshes,
            vec![("secret-refresh-1".to_owned(), format!("{base}/mcp"))]
        );
    }

    #[tokio::test]
    async fn a_remote_server_cannot_point_the_sign_in_at_this_computer() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, _app) = setup();
        let refused = state
            .mcp_hub
            .register_client(
                &format!("{base}/as/register"),
                "http://127.0.0.1:1/api/mcp/oauth/callback",
                &[],
                "https://mcp.example.com/mcp",
            )
            .await;
        assert!(refused.is_err());
        assert_eq!(mock.lock().unwrap().registrations, 0);
    }

    #[test]
    fn the_redirect_uri_is_always_a_loopback_address_this_gateway_listens_on() {
        assert_eq!(
            callback_url("0.0.0.0:7801").unwrap(),
            format!("http://127.0.0.1:7801{CALLBACK_PATH}")
        );
        assert!(callback_url("192.168.1.10:7801").is_err());
    }

    #[tokio::test]
    async fn a_server_that_stops_asking_for_sign_in_recovers_on_a_probe() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        call(&state).await.unwrap_err();
        assert_eq!(auth_status(&state), Some("needs_sign_in"));
        mock.lock().unwrap().open = true;
        let view = state.mcp_hub.probe("remote").await.unwrap();
        assert!(view.healthy);
        assert_eq!(auth_status(&state), None);
    }

    #[tokio::test]
    async fn a_restart_restores_the_record_for_the_same_url_only() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        sign_in(&app, &mock).await;
        let cfg = state.mcp_hub.get_config("remote").unwrap();

        let restarted =
            McpHub::with_self_ports(vec![cfg.clone()], None, Vec::new(), Some(state.db.clone()));
        restarted.load_auth().await;
        let called = restarted
            .call_tool(
                super::super::CallerScope::LocalOwner,
                "remote",
                "whoami",
                json!({}),
            )
            .await
            .unwrap();
        assert_eq!(called["result"]["content"][0]["text"], "it is you");

        let mut moved = cfg;
        moved.transport = UpstreamTransport::Http {
            url: format!("{base}/moved"),
            headers: Default::default(),
        };
        let restarted =
            McpHub::with_self_ports(vec![moved], None, Vec::new(), Some(state.db.clone()));
        restarted.load_auth().await;
        assert_eq!(rows(&state).await, 0);
    }

    #[tokio::test]
    async fn a_pasted_address_finishes_only_its_own_server() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        let (status, body) = send(
            &app,
            "PUT",
            "/api/mcp/upstreams/other",
            Some(json!({ "transport": { "kind": "http", "url": format!("{base}/mcp") } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, remote_state) = start(&app, &mock, "code-ok").await;
        let pasted = format!("http://127.0.0.1:1{CALLBACK_PATH}?code=code-ok&state={remote_state}");

        let (status, body) = send(
            &app,
            "POST",
            "/api/mcp/upstreams/other/login/finish",
            Some(json!({ "callback_url": pasted })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(mock.lock().unwrap().issued, 0);

        let (status, body) = send(
            &app,
            "POST",
            "/api/mcp/upstreams/remote/login/finish",
            Some(json!({ "callback_url": pasted })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(auth_status(&state), Some("signed_in"));
    }

    #[tokio::test]
    async fn sign_out_keeps_the_registration_for_the_next_sign_in() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        sign_in(&app, &mock).await;
        // A sign-in told the client is gone; the sign-out forgets that note.
        let (_, gone) = start(&app, &mock, "code-gone").await;
        send(
            &app,
            "GET",
            &format!("{CALLBACK_PATH}?error=invalid_client&state={gone}"),
            None,
        )
        .await;
        let (status, _) = send(&app, "POST", "/api/mcp/upstreams/remote/logout", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(auth_status(&state), Some("needs_sign_in"));
        assert_eq!(
            mock.lock().unwrap().revoked,
            vec!["secret-refresh-1".to_owned()]
        );
        call(&state).await.unwrap_err();

        sign_in(&app, &mock).await;
        assert_eq!(mock.lock().unwrap().registrations, 1);
        call(&state).await.unwrap();
    }

    #[tokio::test]
    async fn a_signed_in_server_works_with_a_connection_per_call() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        let (status, body) = send(
            &app,
            "PUT",
            "/api/mcp/upstreams/remote",
            Some(json!({
                "label": "Remote",
                "isolation": "per_session",
                "transport": { "kind": "http", "url": format!("{base}/mcp") },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        sign_in(&app, &mock).await;
        call(&state).await.unwrap();
        call(&state).await.unwrap();
    }

    #[tokio::test]
    async fn a_client_is_registered_for_the_scopes_its_sign_in_asks_for() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        sign_in(&app, &mock).await;
        assert_eq!(
            mock.lock().unwrap().registered["client-1"],
            vec!["mcp:read".to_owned(), "offline_access".to_owned()]
        );

        // The server offers more now: the old client would be refused them,
        // so the next sign-in registers one for the new scopes.
        mock.lock().unwrap().scopes = vec!["mcp:read".into(), "mcp:write".into()];
        let (query, _) = start(&app, &mock, "code-more").await;
        assert_eq!(query["client_id"], "client-2");
        assert_eq!(query["scope"], "mcp:read mcp:write offline_access");
        let (status, page) = callback(&app, "code-more", &query["state"]).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(auth_status(&state), Some("signed_in"));
        call(&state).await.unwrap();
    }

    #[tokio::test]
    async fn odd_scopes_in_the_metadata_are_dropped_before_registration() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        mock.lock().unwrap().scopes = vec![
            "mcp:read".into(),
            "bad scope".into(),
            "mcp:read".into(),
            "qu\"ote".into(),
        ];
        let (query, code_state) = start(&app, &mock, "code-ok").await;
        assert_eq!(query["scope"], "mcp:read offline_access");
        assert_eq!(
            mock.lock().unwrap().registered["client-1"],
            vec!["mcp:read".to_owned(), "offline_access".to_owned()]
        );
        let (status, page) = callback(&app, "code-ok", &code_state).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(auth_status(&state), Some("signed_in"));
    }

    #[tokio::test]
    async fn scopes_listed_in_another_order_reuse_the_registration() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        mock.lock().unwrap().scopes = vec!["mcp:read".into(), "mcp:write".into()];
        sign_in(&app, &mock).await;
        mock.lock().unwrap().scopes = vec!["mcp:write".into(), "mcp:read".into()];
        sign_in(&app, &mock).await;
        assert_eq!(mock.lock().unwrap().registrations, 1);
        assert_eq!(auth_status(&state), Some("signed_in"));
    }

    #[tokio::test]
    async fn offline_access_keeps_its_place_at_the_scope_cap() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (_state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        mock.lock().unwrap().scopes = (0..70).map(|i| format!("s{i}")).collect();
        let (query, _) = start(&app, &mock, "code-ok").await;
        let asked: Vec<String> = query["scope"].split(' ').map(str::to_owned).collect();
        assert!(asked.len() <= MAX_SCOPES, "{}", asked.len());
        assert!(asked.iter().any(|s| s == "offline_access"));
        assert_eq!(mock.lock().unwrap().registered[&query["client_id"]], asked);
    }

    #[tokio::test]
    async fn a_spent_code_is_stored_even_when_its_caller_goes_away() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        // A first sign-in is told its client is gone.
        let (_, gone) = start(&app, &mock, "code-gone").await;
        send(
            &app,
            "GET",
            &format!("{CALLBACK_PATH}?error=invalid_client&state={gone}"),
            None,
        )
        .await;
        let (_, code_state) = start(&app, &mock, "code-ok").await;
        // Dropped while the token endpoint is still answering.
        let gone = tokio::time::timeout(
            Duration::from_millis(20),
            callback(&app, "code-ok", &code_state),
        )
        .await;
        assert!(gone.is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(mock.lock().unwrap().issued, 1);
        assert_eq!(rows(&state).await, 1);
        assert_eq!(auth_status(&state), Some("signed_in"));
        call(&state).await.unwrap();
        // The note went with the finished sign-in: the next one reuses
        // the working client.
        start(&app, &mock, "code-next").await;
        assert_eq!(mock.lock().unwrap().registrations, 2);
    }

    #[tokio::test]
    async fn a_url_edit_during_a_first_sign_in_leaves_no_record_behind() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, &format!("{base}/mcp"), json!({})).await;
        let (_, code_state) = start(&app, &mock, "code-ok").await;
        let finishing = {
            let app = app.clone();
            tokio::spawn(async move { callback(&app, "code-ok", &code_state).await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        put_server(&app, &format!("{base}/elsewhere"), json!({})).await;
        finishing.await.unwrap();
        assert_eq!(rows(&state).await, 0);
        assert_eq!(auth_status(&state), None);
    }

    #[tokio::test]
    async fn a_stored_loopback_token_endpoint_of_a_remote_server_is_never_called() {
        let mock = start_mock().await;
        let base = mock.lock().unwrap().base.clone();
        let (state, app) = setup();
        put_server(&app, "https://mcp.example.com/mcp", json!({})).await;
        // A request that got through would be recorded as a refresh.
        mock.lock()
            .unwrap()
            .registered
            .insert("client-1".into(), Vec::new());
        let record = AuthRecord {
            server_url: "https://mcp.example.com/mcp".into(),
            resource: format!("{base}/mcp"),
            issuer: format!("{base}/as"),
            authorization_endpoint: format!("{base}/as/authorize"),
            token_endpoint: format!("{base}/as/token"),
            revocation_endpoint: None,
            client_id: Some("client-1".into()),
            client_scopes: Vec::new(),
            redirect_uri: String::new(),
            scopes: Vec::new(),
            access_token: Some("old".into()),
            access_expires_ms: Some(0),
            refresh_token: Some("refresh".into()),
        };
        state.mcp_hub.auth.store.save("remote", record).await;
        let err = call(&state).await.unwrap_err();
        assert_eq!(mock.lock().unwrap().refreshes, Vec::new());
        assert!(
            matches!(&err, super::super::HubCallError::UpstreamFailed(m) if m.contains("token refresh failed")),
            "{err:?}"
        );
    }
}
