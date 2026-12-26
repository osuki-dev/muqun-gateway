//! Live directory watcher for external plugins + `--verify-plugin <dir>` CLI validator.
//!
//! Enables zero-restart plugin development: when any coding agent inside Desktop creates
//! or edits `<config_dir>/muqun-desktop/plugins/<plugin-id>/`, Desktop materializes the
//! shared `@muqun/desktop` SDK, detects the filesystem change within ~1.5s, and hot-loads
//! or hot-reloads the plugin automatically.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;

use super::loader::{default_plugin_dirs, ExternalPlugin};
use super::packages;
use crate::model::inbox::{Inbox, UiAction, Update};

fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Some((meta.len(), modified))
}

pub(super) fn dir_stamp(dir: &Path) -> Vec<(String, u64, u128)> {
    let mut stamps = Vec::new();
    for candidate in [
        "package.json",
        "plugin.json",
        "index.ts",
        "index.js",
        "worker.ts",
        "worker.js",
    ] {
        let p = dir.join(candidate);
        if let Some((len, mtime)) = file_stamp(&p) {
            stamps.push((candidate.to_owned(), len, mtime));
        }
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut extra: Vec<_> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if matches!(name.as_str(), "node_modules" | ".git" | "dist") {
                    return None;
                }
                let p = e.path();
                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                if matches!(ext, "ts" | "tsx" | "js" | "mjs" | "json" | "md") {
                    let (len, mtime) = file_stamp(&p)?;
                    Some((name, len, mtime))
                } else {
                    None
                }
            })
            .collect();
        extra.sort_by(|a, b| a.0.cmp(&b.0));
        stamps.extend(extra);
    }
    stamps
}

/// Snapshot of all external plugin folders on disk (`dir_path -> file stamps`).
pub fn external_plugins_fingerprint(
    dirs: &[PathBuf],
) -> BTreeMap<PathBuf, Vec<(String, u64, u128)>> {
    let mut map = BTreeMap::new();
    for base in dirs {
        if !base.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == "node_modules" {
                continue;
            }
            let path = entry.path();
            if path.is_dir()
                && (path.join("package.json").is_file() || path.join("plugin.json").is_file())
            {
                map.insert(path.clone(), dir_stamp(&path));
            }
        }
    }
    if let Ok(managed) = packages::entries() {
        for (_, path) in managed {
            if path.is_dir() {
                map.insert(path.clone(), dir_stamp(&path));
            }
        }
    }
    map
}

/// Ensure `<config_dir>/muqun-desktop/plugins` and writable bundled/workspace TypeScript
/// plugin roots carry an up-to-date shared `node_modules/@muqun/desktop` SDK so plugins
/// work with zero `bun install`.
pub fn prepare_user_plugin_dirs() {
    if let Some(config_dir) = dirs::config_dir() {
        let user_plugins = config_dir.join("muqun-desktop").join("plugins");
        if std::fs::create_dir_all(&user_plugins).is_ok() {
            packages::ensure_shared_plugins_sdk(&user_plugins);
        }
    }
    for dir in crate::platform::bundled_plugin_dirs() {
        if dir.is_dir() {
            packages::ensure_shared_plugins_sdk(&dir);
        }
    }
    for workspace_dir in [Path::new("desktop/plugins"), Path::new("plugins")] {
        if workspace_dir.is_dir() {
            packages::ensure_shared_plugins_sdk(workspace_dir);
        }
    }
}

/// Spawn a lightweight background watcher that wakes Desktop whenever a plugin is
/// created, edited, or deleted inside any plugin directory.
pub fn watch_external_plugins(inbox: Arc<Inbox>) {
    prepare_user_plugin_dirs();
    if let Err(err) = std::thread::Builder::new()
        .name("muqun-plugin-watch".into())
        .spawn(move || {
            let mut last = external_plugins_fingerprint(&default_plugin_dirs());
            loop {
                std::thread::sleep(Duration::from_millis(1500));
                let next = external_plugins_fingerprint(&default_plugin_dirs());
                if next != last {
                    prepare_user_plugin_dirs();
                    last = next;
                    inbox.push(Update::Ui(UiAction::ExternalPluginsChanged));
                }
            }
        })
    {
        tracing::warn!("could not start external plugins watcher: {err}");
    }
}

/// Headless CLI validator: `muqun-desktop --verify-plugin <dir>`
/// Checks manifest schema, relative entry scripts, and executes a real Bun smoke
/// test (`ping` on `workerEntry`, and/or sample `fence` render if `markdownFences`
/// are declared) so coding agents can verify newly authored plugins before finishing.
pub fn verify_plugin_cli(mut args: impl Iterator<Item = OsString>) -> anyhow::Result<()> {
    let Some(raw_dir) = args.next() else {
        anyhow::bail!("Usage: muqun-desktop --verify-plugin <plugin-directory>");
    };
    let dir = std::path::absolute(PathBuf::from(raw_dir))?;
    anyhow::ensure!(
        dir.is_dir(),
        "Plugin directory does not exist: {}",
        dir.display()
    );
    if let Some(parent) = dir.parent() {
        if parent.file_name().is_some_and(|n| n == "plugins") {
            packages::ensure_shared_plugins_sdk(parent);
        }
    }

    let plugin = ExternalPlugin::from_dir(&dir)?;
    let manifest = plugin.manifest();

    for rel in [
        manifest.entry.as_deref(),
        manifest.worker_entry.as_deref(),
        manifest.notification_entry.as_deref(),
        manifest
            .contributes
            .lifecycle
            .as_ref()
            .and_then(|l| l.entry.as_deref()),
        manifest.contributes.mcp.as_ref().map(|m| m.entry.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        let target = dir.join(rel);
        anyhow::ensure!(
            target.is_file(),
            "Declared plugin entry file does not exist: {}",
            target.display()
        );
    }

    let mut worker_ping = serde_json::Value::Null;
    if let Some(worker_rel) = manifest.worker_entry.as_deref() {
        worker_ping = plugin
            .smoke_test_worker(worker_rel)
            .map_err(|e| anyhow::anyhow!("Worker smoke test failed: {e}"))?;
    }

    let mut mcp_smoke = serde_json::Value::Null;
    if let Some(mcp_spec) = manifest.contributes.mcp.as_ref() {
        let verified = plugin
            .smoke_test_mcp(&mcp_spec.entry)
            .map_err(|e| anyhow::anyhow!("MCP capability smoke test failed: {e}"))?;
        mcp_smoke = json!({
            "id": mcp_spec.id,
            "scope": mcp_spec.scope.as_gateway_str(),
            "probe": verified,
        });
    }

    let fences: Vec<_> = manifest
        .contributes
        .markdown_fences
        .iter()
        .flat_map(|f| f.languages.iter().cloned())
        .collect();
    let report = json!({
        "ok": true,
        "id": manifest.id,
        "name": manifest.name,
        "version": manifest.version,
        "directory": dir.display().to_string(),
        "permissions": manifest.permissions,
        "surfaces": manifest.supported_surfaces(),
        "markdownFences": fences,
        "hasWorker": manifest.worker_entry.is_some(),
        "hasLifecycle": manifest.contributes.lifecycle.is_some(),
        "hasMcp": manifest.contributes.mcp.is_some(),
        "workerPing": worker_ping,
        "mcp": mcp_smoke,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
