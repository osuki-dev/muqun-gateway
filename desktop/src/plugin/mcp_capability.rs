//! Scoped Gateway MCP Hub capability registration for Desktop plugins.
//!
//! Plugins declaring `"mcp.provider"` in `permissions` and `contributes.mcp` in their
//! manifest automatically register a local stdio MCP server (tools + SEP-2640 skills)
//! into the local Muqun Gateway's Unified MCP Hub while enabled, and unregister it
//! when disabled or uninstalled.
//!
//! Security boundaries:
//! - Only syncs against a loopback Gateway URL (`127.0.0.1`, `localhost`, `::1`);
//!   local filesystem paths are never registered onto remote peer Gateways.
//! - Caller scope is strictly clamped to `local_only` or `tasks` (`PluginMcpScope`);
//!   `UpstreamScope::All` is impossible, preventing remote peers from invoking local
//!   Desktop capabilities (such as screen capture or input automation).
//! - Ownership is tracked in `<data_dir>/muqun-desktop/managed-mcp-upstreams.json` (`0600`).
//!   Pre-existing user-configured MCP upstreams or upstreams owned by another plugin
//!   are never overwritten or deleted.
//! - Entrypoint scripts must reside inside the canonical plugin directory without
//!   traversing symlinks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
#[cfg(not(test))]
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::manifest::PluginMcpManifest;
use super::{is_enabled, PluginRegistry};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_UPSTREAM_TIMEOUT_SECS: u64 = 45;

/// Desired MCP capability binding extracted from an enabled external plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMcpRegistration {
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_dir: PathBuf,
    pub spec: PluginMcpManifest,
    pub gateway_bridge: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReconcileReport {
    pub registered: Vec<String>,
    pub unchanged: Vec<String>,
    pub removed: Vec<String>,
    pub skipped_conflicts: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ManagedMcpLedger {
    /// Gateway MCP upstream ID -> owning Desktop `plugin_id`.
    #[serde(default)]
    upstreams: BTreeMap<String, String>,
}

impl ManagedMcpLedger {
    fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        crate::platform::write_private_atomic(path, &bytes)
            .map_err(|e| format!("failed to save {}: {e}", path.display()))
    }
}

/// Collect all active MCP capability registrations from enabled plugins.
pub fn desired_registrations(
    plugins: &PluginRegistry,
    disabled: &BTreeSet<String>,
) -> Vec<PluginMcpRegistration> {
    let mut out = Vec::new();
    for plugin in plugins.all() {
        if !is_enabled(plugin.id(), disabled) {
            continue;
        }
        if let Some(reg) = plugin.mcp_registration() {
            out.push(reg);
        }
    }
    out
}

/// Schedule an asynchronous, coalesced MCP capability sync against the local Gateway.
/// No-op in unit tests so `UiState` tests never touch the developer's live Gateway.
pub fn schedule_reconcile(plugins: &PluginRegistry, disabled: &BTreeSet<String>) {
    #[cfg(test)]
    {
        let _ = (plugins, disabled);
    }
    #[cfg(not(test))]
    {
        let desired = desired_registrations(plugins, disabled);
        static WORKER: OnceLock<mpsc::Sender<Vec<PluginMcpRegistration>>> = OnceLock::new();
        let tx = WORKER.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Vec<PluginMcpRegistration>>();
            let _ = std::thread::Builder::new()
                .name("muqun-plugin-mcp-sync".into())
                .spawn(move || {
                    while let Ok(mut latest) = rx.recv() {
                        while let Ok(newer) = rx.try_recv() {
                            latest = newer;
                        }
                        if let Err(err) = reconcile_with_defaults(&latest) {
                            tracing::debug!(%err, "plugin MCP capability sync skipped");
                        }
                    }
                });
            tx
        });
        let _ = tx.send(desired);
    }
}

#[cfg(not(test))]
fn reconcile_with_defaults(desired: &[PluginMcpRegistration]) -> Result<ReconcileReport, String> {
    let cred_path = muqun_gateway::local_gateway_client_file().map_err(|e| e.to_string())?;
    let raw = std::fs::read_to_string(&cred_path)
        .map_err(|e| format!("local-client.json unavailable: {e}"))?;
    #[derive(Deserialize)]
    struct LocalCred {
        url: String,
        token: String,
    }
    let cred: LocalCred =
        serde_json::from_str(&raw).map_err(|e| format!("invalid local-client.json: {e}"))?;
    if cred.url.trim().is_empty() || cred.token.trim().is_empty() {
        return Err("empty local gateway credentials".into());
    }
    let data_root = dirs::data_dir()
        .ok_or_else(|| String::from("Desktop data directory unavailable"))?
        .join("muqun-desktop");
    let ledger_path = data_root.join("managed-mcp-upstreams.json");
    let plugin_data_root = data_root.join("plugin-data");
    let bun = muqun_gateway::platform::runtimes::resolve_binary(
        muqun_gateway::platform::runtimes::RuntimeKind::Bun,
        None,
    );
    reconcile_blocking(
        desired,
        &cred.url,
        &cred.token,
        &ledger_path,
        bun.as_deref(),
        &plugin_data_root,
    )
}

fn parse_loopback_gateway_url(raw_url: &str) -> Result<Url, String> {
    let url = Url::parse(raw_url.trim()).map_err(|e| format!("invalid Gateway URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Gateway URL must be a plain HTTP/HTTPS loopback endpoint".into());
    }
    let is_loopback = match url.host_str() {
        Some(h) if h.eq_ignore_ascii_case("localhost") => true,
        Some(h) => h
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    };
    if !is_loopback {
        return Err(
            "Refusing to register local Desktop plugin MCP capability on non-loopback Gateway"
                .into(),
        );
    }
    Ok(url)
}

/// Resolve `entry_rel` inside `plugin_dir`, rejecting `..`, absolute paths, and symlinks.
pub(crate) fn resolve_confined_entry(
    plugin_dir: &Path,
    entry_rel: &str,
) -> Result<(PathBuf, PathBuf), String> {
    if entry_rel.is_empty() || entry_rel.chars().any(char::is_control) {
        return Err("MCP entry path must be non-empty without control characters".into());
    }
    let rel = Path::new(entry_rel);
    if rel.is_absolute() {
        return Err("MCP entry path must be relative to the plugin directory".into());
    }
    let mut normal_parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => normal_parts.push(seg),
            _ => return Err("MCP entry path must not contain `.` or `..` segments".into()),
        }
    }
    if normal_parts.is_empty() {
        return Err("MCP entry path must name a file".into());
    }
    let canonical_dir = plugin_dir.canonicalize().map_err(|e| {
        format!(
            "plugin directory unavailable ({}): {e}",
            plugin_dir.display()
        )
    })?;
    let mut cursor = canonical_dir.clone();
    for part in normal_parts {
        cursor.push(part);
        let sym_meta = std::fs::symlink_metadata(&cursor)
            .map_err(|e| format!("MCP entry does not exist ({}): {e}", cursor.display()))?;
        if sym_meta.file_type().is_symlink() {
            return Err(format!(
                "MCP entry must not traverse symlinks: {}",
                cursor.display()
            ));
        }
    }
    let canonical_entry = cursor
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize MCP entry: {e}"))?;
    if !canonical_entry.starts_with(&canonical_dir) || !canonical_entry.is_file() {
        return Err(format!(
            "MCP entry escapes plugin directory: {}",
            canonical_entry.display()
        ));
    }
    Ok((canonical_dir, canonical_entry))
}

fn ensure_sdk_accessible(canonical_plugin_dir: &Path) {
    if canonical_plugin_dir
        .join("node_modules/@muqun/desktop/index.ts")
        .is_file()
    {
        return;
    }
    if let Some(parent) = canonical_plugin_dir.parent() {
        if parent
            .join("node_modules/@muqun/desktop/index.ts")
            .is_file()
        {
            return;
        }
        super::packages::ensure_shared_plugins_sdk(parent);
    }
}

fn ensure_private_plugin_data_dir(root: &Path, plugin_id: &str) -> Result<PathBuf, String> {
    let safe_key = plugin_id.replace('/', "__");
    let dir = root.join(safe_key);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create plugin data dir {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

/// Compute a lightweight deterministic revision stamp over top-level plugin source files
/// so updating plugin code triggers a fresh `PUT` + `/probe` on Gateway's shared stdio worker
/// while remaining idempotent across unchanged restarts.
fn plugin_source_revision(canonical_plugin_dir: &Path) -> String {
    use std::hash::{Hash, Hasher};
    use std::time::UNIX_EPOCH;

    let mut entries: Vec<(String, u64, u128)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(canonical_plugin_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "node_modules" || name.starts_with('.') {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let mtime_ns = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos());
                    entries.push((name, meta.len(), mtime_ns));
                }
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entries.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn upstream_matches(existing: &Value, expected_body: &Value) -> bool {
    if existing.get("enabled").and_then(Value::as_bool) != Some(true)
        || existing.get("healthy").and_then(Value::as_bool) != Some(true)
    {
        return false;
    }
    existing.get("label") == expected_body.get("label")
        && existing.get("scope") == expected_body.get("scope")
        && existing.get("isolation") == expected_body.get("isolation")
        && existing.get("timeout_s") == expected_body.get("timeout_s")
        && existing.get("transport") == expected_body.get("transport")
}

pub(crate) fn reconcile_blocking(
    desired: &[PluginMcpRegistration],
    gateway_url: &str,
    gateway_token: &str,
    ledger_path: &Path,
    bun_binary: Option<&Path>,
    plugin_data_root: &Path,
) -> Result<ReconcileReport, String> {
    let base_url = parse_loopback_gateway_url(gateway_url)?;
    let mut ledger = ManagedMcpLedger::load(ledger_path);
    if ledger.upstreams.is_empty() && desired.is_empty() {
        return Ok(ReconcileReport::default());
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime init failed: {e}"))?;

    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("HTTP client init failed: {e}"))?;
        let auth_header = format!("Bearer {}", gateway_token.trim());

        let list_url = base_url
            .join("/api/mcp/upstreams")
            .map_err(|e| e.to_string())?;
        let list_resp = client
            .get(list_url)
            .header("authorization", &auth_header)
            .send()
            .await
            .map_err(|e| format!("GET /api/mcp/upstreams failed: {e}"))?;
        if !list_resp.status().is_success() {
            return Err(format!(
                "GET /api/mcp/upstreams returned HTTP {}",
                list_resp.status()
            ));
        }
        let list_json: Value = list_resp
            .json()
            .await
            .map_err(|e| format!("invalid /api/mcp/upstreams JSON: {e}"))?;
        let mut existing: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(arr) = list_json.get("upstreams").and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    existing.insert(id.to_owned(), item.clone());
                }
            }
        }

        let mut report = ReconcileReport::default();

        // Deterministic first-wins map of desired upstream IDs.
        let mut desired_map: BTreeMap<String, &PluginMcpRegistration> = BTreeMap::new();
        for reg in desired {
            if reg.spec.validate(true).is_err() {
                continue;
            }
            if let Some(prev) = desired_map.get(&reg.spec.id) {
                tracing::warn!(
                    upstream = %reg.spec.id,
                    owner = %prev.plugin_id,
                    skipped = %reg.plugin_id,
                    "duplicate plugin MCP upstream ID skipped"
                );
                report.skipped_conflicts.push(reg.spec.id.clone());
                continue;
            }
            desired_map.insert(reg.spec.id.clone(), reg);
        }

        // 1. Remove any previously plugin-managed upstream that is now disabled, removed, or changed owner.
        let managed_snapshot: Vec<(String, String)> = ledger
            .upstreams
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut ledger_dirty = false;
        for (upstream_id, owner_plugin_id) in managed_snapshot {
            let still_owned = desired_map
                .get(&upstream_id)
                .is_some_and(|reg| reg.plugin_id == owner_plugin_id);
            if still_owned {
                continue;
            }
            let del_url = base_url
                .join(&format!("/api/mcp/upstreams/{upstream_id}"))
                .map_err(|e| e.to_string())?;
            match client
                .delete(del_url)
                .header("authorization", &auth_header)
                .send()
                .await
            {
                Ok(resp)
                    if resp.status().is_success()
                        || resp.status() == reqwest::StatusCode::NOT_FOUND =>
                {
                    existing.remove(&upstream_id);
                    ledger.upstreams.remove(&upstream_id);
                    ledger_dirty = true;
                    report.removed.push(upstream_id);
                }
                Ok(resp) => {
                    tracing::warn!(
                        upstream = %upstream_id,
                        status = %resp.status(),
                        "failed to remove disabled plugin MCP upstream"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        upstream = %upstream_id,
                        %err,
                        "failed to reach Gateway while removing disabled plugin MCP upstream"
                    );
                }
            }
        }
        if ledger_dirty {
            ledger.save(ledger_path)?;
        }

        if desired_map.is_empty() {
            return Ok(report);
        }

        let Some(bun_path) = bun_binary else {
            return Err("Bun runtime is unavailable for plugin MCP capabilities".into());
        };
        let bun_cmd = bun_path
            .to_str()
            .ok_or_else(|| String::from("Bun binary path is not valid UTF-8"))?
            .to_owned();

        // 2. Upsert & probe enabled plugin MCP capabilities.
        for (upstream_id, reg) in desired_map {
            let owned_by_this = ledger
                .upstreams
                .get(&upstream_id)
                .is_some_and(|owner| owner == &reg.plugin_id);
            if existing.contains_key(&upstream_id) && !owned_by_this {
                tracing::warn!(
                    upstream = %upstream_id,
                    plugin = %reg.plugin_id,
                    "refusing to overwrite existing MCP upstream not owned by this plugin"
                );
                report.skipped_conflicts.push(upstream_id);
                continue;
            }

            let (canonical_dir, canonical_entry) =
                match resolve_confined_entry(&reg.plugin_dir, &reg.spec.entry) {
                    Ok(paths) => paths,
                    Err(err) => {
                        tracing::warn!(
                            plugin = %reg.plugin_id,
                            upstream = %upstream_id,
                            %err,
                            "refusing unsafe plugin MCP entry"
                        );
                        continue;
                    }
                };
            ensure_sdk_accessible(&canonical_dir);
            let Some(entry_str) = canonical_entry.to_str() else {
                continue;
            };
            let data_dir = ensure_private_plugin_data_dir(plugin_data_root, &reg.plugin_id)?;
            let Some(data_dir_str) = data_dir.to_str() else {
                continue;
            };
            let Some(dir_str) = canonical_dir.to_str() else {
                continue;
            };

            let label = reg
                .spec
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&reg.plugin_name);
            let timeout_s = reg
                .spec
                .timeout_seconds
                .unwrap_or(DEFAULT_UPSTREAM_TIMEOUT_SECS)
                .clamp(1, 120);

            let rev = plugin_source_revision(&canonical_dir);
            let mut env_obj = serde_json::Map::from_iter([
                ("MUQUN_PLUGIN_ID".into(), json!(reg.plugin_id)),
                ("MUQUN_PLUGIN_DIR".into(), json!(dir_str)),
                ("MUQUN_PLUGIN_DATA_DIR".into(), json!(data_dir_str)),
                ("MUQUN_PLUGIN_REV".into(), json!(rev)),
            ]);
            if reg.gateway_bridge {
                if let Some(bridge) = super::gateway_bridge::shared() {
                    env_obj.insert("MUQUN_GATEWAY_BRIDGE_URL".into(), json!(bridge.base_url()));
                    env_obj.insert(
                        "MUQUN_GATEWAY_BRIDGE_TOKEN".into(),
                        json!(bridge.persistent_mcp_token()),
                    );
                }
            }
            let body = json!({
                "label": label,
                "enabled": true,
                "scope": reg.spec.scope.as_gateway_str(),
                "isolation": "shared",
                "timeout_s": timeout_s,
                "transport": {
                    "kind": "stdio",
                    "command": bun_cmd,
                    "args": ["run", entry_str],
                    "env": Value::Object(env_obj),
                }
            });

            if let Some(prev) = existing.get(&upstream_id) {
                if upstream_matches(prev, &body) {
                    if !owned_by_this {
                        ledger
                            .upstreams
                            .insert(upstream_id.clone(), reg.plugin_id.clone());
                        ledger.save(ledger_path)?;
                    }
                    report.unchanged.push(upstream_id);
                    continue;
                }
            }

            let had_existing = existing.contains_key(&upstream_id);
            ledger
                .upstreams
                .insert(upstream_id.clone(), reg.plugin_id.clone());
            ledger.save(ledger_path)?;

            let put_url = base_url
                .join(&format!("/api/mcp/upstreams/{upstream_id}"))
                .map_err(|e| e.to_string())?;
            let put_resp = client
                .put(put_url)
                .header("authorization", &auth_header)
                .json(&body)
                .send()
                .await
                .map_err(|e| format!("PUT /api/mcp/upstreams/{upstream_id} failed: {e}"))?;
            if !put_resp.status().is_success() {
                if !had_existing && put_resp.status().is_client_error() {
                    ledger.upstreams.remove(&upstream_id);
                    let _ = ledger.save(ledger_path);
                }
                let status = put_resp.status();
                let detail = put_resp.text().await.unwrap_or_default();
                tracing::warn!(
                    plugin = %reg.plugin_id,
                    upstream = %upstream_id,
                    %status,
                    %detail,
                    "failed to register plugin MCP upstream"
                );
                continue;
            }

            let probe_url = base_url
                .join(&format!("/api/mcp/upstreams/{upstream_id}/probe"))
                .map_err(|e| e.to_string())?;
            let _ = client
                .post(probe_url)
                .header("authorization", &auth_header)
                .json(&json!({}))
                .send()
                .await;

            report.registered.push(upstream_id);
        }

        Ok(report)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::manifest::PluginMcpScope;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeGatewayState {
        upstreams: BTreeMap<String, Value>,
        puts: Vec<String>,
        probes: Vec<String>,
        deletes: Vec<String>,
    }

    fn spawn_fake_gateway(
        initial: BTreeMap<String, Value>,
    ) -> (String, Arc<Mutex<FakeGatewayState>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(FakeGatewayState {
            upstreams: initial,
            ..Default::default()
        }));
        let state_bg = Arc::clone(&state);

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let Ok(n) = stream.read(&mut chunk) else {
                        return;
                    };
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let mut lines = header_str.lines();
                let first = lines.next().unwrap_or_default();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let path = parts.next().unwrap_or_default();
                let mut content_len = 0usize;
                let mut authorized = false;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization")
                            && v.trim() == "Bearer test-device-token"
                        {
                            authorized = true;
                        }
                    }
                }
                while buf.len() < header_end + content_len {
                    let Ok(n) = stream.read(&mut chunk) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                if !authorized {
                    let _ = stream.write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    continue;
                }
                let body_bytes = &buf[header_end..(header_end + content_len).min(buf.len())];
                let mut guard = state_bg.lock().unwrap();
                let (status, resp_body) = if method == "GET" && path == "/api/mcp/upstreams" {
                    let list: Vec<Value> = guard.upstreams.values().cloned().collect();
                    (
                        "200 OK",
                        serde_json::to_vec(&json!({ "upstreams": list })).unwrap(),
                    )
                } else if method == "PUT" && path.starts_with("/api/mcp/upstreams/") {
                    let id = path.trim_start_matches("/api/mcp/upstreams/").to_owned();
                    let mut val: Value = serde_json::from_slice(body_bytes).unwrap();
                    val["id"] = json!(id);
                    val["healthy"] = json!(false);
                    guard.puts.push(id.clone());
                    guard.upstreams.insert(id, val.clone());
                    (
                        "200 OK",
                        serde_json::to_vec(&json!({ "upstream": val })).unwrap(),
                    )
                } else if method == "POST"
                    && path.starts_with("/api/mcp/upstreams/")
                    && path.ends_with("/probe")
                {
                    let id = path
                        .trim_start_matches("/api/mcp/upstreams/")
                        .trim_end_matches("/probe")
                        .to_owned();
                    guard.probes.push(id.clone());
                    if let Some(entry) = guard.upstreams.get_mut(&id) {
                        entry["healthy"] = json!(true);
                    }
                    ("200 OK", br#"{"upstream":{}}"#.to_vec())
                } else if method == "DELETE" && path.starts_with("/api/mcp/upstreams/") {
                    let id = path.trim_start_matches("/api/mcp/upstreams/").to_owned();
                    guard.deletes.push(id.clone());
                    if guard.upstreams.remove(&id).is_some() {
                        ("204 No Content", Vec::new())
                    } else {
                        ("404 Not Found", br#"{"error":"not_found"}"#.to_vec())
                    }
                } else {
                    ("404 Not Found", br#"{"error":"unknown"}"#.to_vec())
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(&resp_body);
            }
        });

        (format!("http://{addr}"), state)
    }

    #[test]
    fn lifecycle_registers_probes_stays_idempotent_and_cleans_up_on_disable() {
        let root = std::env::temp_dir().join(format!("muqun-mcp-cap-{}", uuid::Uuid::new_v4()));
        let plugin_dir = root.join("plugins/freefall");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("mcp.ts"), "// mcp entry\n").unwrap();
        let bun_bin = root.join("bun");
        std::fs::write(&bun_bin, "").unwrap();
        let ledger_path = root.join("managed-mcp.json");
        let data_root = root.join("plugin-data");

        let (gw_url, gw_state) = spawn_fake_gateway(BTreeMap::new());
        let reg = PluginMcpRegistration {
            plugin_id: "@muqun/plugin-freefall".into(),
            plugin_name: "Freefall Computer Use".into(),
            plugin_dir: plugin_dir.clone(),
            spec: PluginMcpManifest {
                id: "freefall".into(),
                label: Some("Freefall Computer Use".into()),
                entry: "mcp.ts".into(),
                scope: PluginMcpScope::Tasks,
                timeout_seconds: Some(60),
            },
            gateway_bridge: false,
        };

        // 1. Enable -> PUT + probe.
        let r1 = reconcile_blocking(
            std::slice::from_ref(&reg),
            &gw_url,
            "test-device-token",
            &ledger_path,
            Some(&bun_bin),
            &data_root,
        )
        .unwrap();
        assert_eq!(r1.registered, vec!["freefall"]);
        {
            let st = gw_state.lock().unwrap();
            assert_eq!(st.puts, vec!["freefall"]);
            assert_eq!(st.probes, vec!["freefall"]);
            assert_eq!(st.upstreams["freefall"]["scope"], "tasks");
        }

        // 2. Re-run with identical config while healthy -> idempotent no-op.
        let r2 = reconcile_blocking(
            std::slice::from_ref(&reg),
            &gw_url,
            "test-device-token",
            &ledger_path,
            Some(&bun_bin),
            &data_root,
        )
        .unwrap();
        assert_eq!(r2.unchanged, vec!["freefall"]);
        assert!(r2.registered.is_empty());
        assert_eq!(gw_state.lock().unwrap().puts.len(), 1);

        // 3. Disable -> DELETE + ledger cleared.
        let r3 = reconcile_blocking(
            &[],
            &gw_url,
            "test-device-token",
            &ledger_path,
            Some(&bun_bin),
            &data_root,
        )
        .unwrap();
        assert_eq!(r3.removed, vec!["freefall"]);
        {
            let st = gw_state.lock().unwrap();
            assert_eq!(st.deletes, vec!["freefall"]);
            assert!(!st.upstreams.contains_key("freefall"));
        }
        assert!(ManagedMcpLedger::load(&ledger_path).upstreams.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn user_owned_upstream_is_never_overwritten_or_deleted_by_colliding_plugin() {
        let root =
            std::env::temp_dir().join(format!("muqun-mcp-collision-{}", uuid::Uuid::new_v4()));
        let plugin_dir = root.join("plugins/custom");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("mcp.ts"), "// mcp\n").unwrap();
        let bun_bin = root.join("bun");
        std::fs::write(&bun_bin, "").unwrap();
        let ledger_path = root.join("managed-mcp.json");
        let data_root = root.join("plugin-data");

        let mut initial = BTreeMap::new();
        initial.insert(
            "freefall".into(),
            json!({
                "id": "freefall",
                "label": "User Manual Freefall",
                "enabled": true,
                "scope": "local_only",
                "healthy": true,
            }),
        );
        let (gw_url, gw_state) = spawn_fake_gateway(initial);

        let reg = PluginMcpRegistration {
            plugin_id: "rogue-plugin".into(),
            plugin_name: "Rogue".into(),
            plugin_dir,
            spec: PluginMcpManifest {
                id: "freefall".into(),
                label: Some("Hijack".into()),
                entry: "mcp.ts".into(),
                scope: PluginMcpScope::Tasks,
                timeout_seconds: None,
            },
            gateway_bridge: false,
        };

        let r_enable = reconcile_blocking(
            &[reg],
            &gw_url,
            "test-device-token",
            &ledger_path,
            Some(&bun_bin),
            &data_root,
        )
        .unwrap();
        assert_eq!(r_enable.skipped_conflicts, vec!["freefall"]);
        assert!(gw_state.lock().unwrap().puts.is_empty());

        let r_disable = reconcile_blocking(
            &[],
            &gw_url,
            "test-device-token",
            &ledger_path,
            Some(&bun_bin),
            &data_root,
        )
        .unwrap();
        assert!(r_disable.removed.is_empty());
        {
            let st = gw_state.lock().unwrap();
            assert!(st.deletes.is_empty());
            assert_eq!(st.upstreams["freefall"]["label"], "User Manual Freefall");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn non_loopback_gateway_and_symlink_escapes_are_rejected() {
        let root = std::env::temp_dir().join(format!("muqun-mcp-sec-{}", uuid::Uuid::new_v4()));
        let plugin_dir = root.join("plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let outside = root.join("outside.ts");
        std::fs::write(&outside, "// secret\n").unwrap();

        assert!(reconcile_blocking(
            &[],
            "https://gateway.example.com:8443",
            "tok",
            &root.join("ledger.json"),
            None,
            &root.join("data"),
        )
        .is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, plugin_dir.join("mcp.ts")).unwrap();
            assert!(resolve_confined_entry(&plugin_dir, "mcp.ts").is_err());
        }
        assert!(resolve_confined_entry(&plugin_dir, "../outside.ts").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
