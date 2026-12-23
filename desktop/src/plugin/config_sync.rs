//! Safe, credential-free Desktop preference snapshot export and hot-reload apply
//! for plugins declaring `"config.sync"` in `permissions`.
//!
//! Credentials (`computers.json`, `local-client.json`, pairing secrets, transport keys)
//! and transient window geometry (`ui-state.json`) are physically excluded.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{parse_user_config_bytes, sha256_bytes};
use crate::ui::UiState;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSyncSnapshot {
    pub schema_version: u16,
    pub exported_at_ms: u64,
    pub user_config: Value,
    pub installed_plugins: BTreeMap<String, String>,
    pub digest: String,
}

fn hex_digest(bytes: &[u8]) -> String {
    let raw = sha256_bytes(bytes);
    let mut out = String::with_capacity(64);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Canonical SHA-256 hex digest of the active sanitized `UserConfigFile`.
pub fn current_config_digest(s: &UiState) -> String {
    let user_cfg = s.cfg.to_parts().0;
    let canonical = serde_json::to_vec(&user_cfg).unwrap_or_default();
    hex_digest(&canonical)
}

/// Build a sanitized, credential-free sync snapshot from `s`.
pub fn export_snapshot(s: &UiState) -> ConfigSyncSnapshot {
    let user_cfg = s.cfg.to_parts().0;
    let canonical = serde_json::to_vec(&user_cfg).unwrap_or_default();
    let digest = hex_digest(&canonical);
    let user_config = serde_json::to_value(&user_cfg).unwrap_or_else(|_| serde_json::json!({}));
    let exported_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    ConfigSyncSnapshot {
        schema_version: 1,
        exported_at_ms,
        user_config,
        installed_plugins: super::packages::installed_sources(),
        digest,
    }
}

/// Validate and atomically apply an incoming `applyConfigSync` snapshot payload,
/// triggering live hot-reload (`UiState::reload_user_config`) without restarting Desktop.
/// Returns `Ok(true)` when `config.json` changed and was hot-reloaded, or `Ok(false)`
/// when the incoming preferences already matched the active configuration.
pub fn apply_snapshot(s: &mut UiState, payload: &Value) -> Result<bool, String> {
    let user_val = payload.get("userConfig").unwrap_or(payload);
    if !user_val.is_object() {
        return Err("Expected `snapshot.userConfig` to be a JSON object.".into());
    }
    let encoded =
        serde_json::to_vec(user_val).map_err(|e| format!("Invalid sync JSON payload: {e}"))?;
    if encoded.len() as u64 > crate::config::MAX_USER_CONFIG_BYTES {
        return Err("Synced configuration exceeds maximum allowed size.".into());
    }
    let validated = parse_user_config_bytes(&encoded)
        .map_err(|e| format!("Invalid synced userConfig schema: {e}"))?;
    let canonical =
        serde_json::to_vec(&validated).map_err(|e| format!("Failed to encode userConfig: {e}"))?;
    let incoming_digest = hex_digest(&canonical);
    if incoming_digest == current_config_digest(s) {
        s.last_plugin_synced_digest = Some(incoming_digest);
        return Ok(false);
    }
    validated
        .save(&s.user_config_path)
        .map_err(|e| format!("Failed to write synced config.json: {e}"))?;
    s.last_plugin_synced_digest = Some(incoming_digest);
    s.cfg.apply_user_config(validated);
    s.reload_user_config();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::commands;

    #[test]
    fn snapshot_round_trips_preferences_excludes_credentials_and_suppresses_noop_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = commands::channel();
        let mut s = UiState::new(tx);
        s.user_config_path = dir.path().join("config.json");
        s.cfg.appearance.theme_id = "jade-tempest".into();
        s.cfg.computers.insert(
            "secret-box".into(),
            crate::config::ComputerProfile {
                name: "Secret".into(),
                url: Some("https://secret.example".into()),
                token: Some("super-secret-token-value".into()),
                device_id: Some("dev-1".into()),
                transport_key: Some("e2ee-secret-key".into()),
                theme_id: Some("jade-tempest".into()),
                accent: None,
            },
        );

        let snap = export_snapshot(&s);
        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("super-secret-token-value"));
        assert!(!serialized.contains("e2ee-secret-key"));
        assert_eq!(snap.user_config["appearance"]["theme_id"], "jade-tempest");

        // Identical snapshot is a no-op (`Ok(false)`).
        let noop = apply_snapshot(&mut s, &serde_json::to_value(&snap).unwrap()).unwrap();
        assert!(!noop);

        // Modified snapshot writes `config.json` atomically and updates `last_plugin_synced_digest`.
        let mut updated = serde_json::to_value(&snap).unwrap();
        updated["userConfig"]["appearance"]["split_gap"] = serde_json::json!(6.0);
        let changed = apply_snapshot(&mut s, &updated).unwrap();
        assert!(changed);
        assert_eq!(s.cfg.appearance.split_gap(), 6.0);
        assert_eq!(
            s.last_plugin_synced_digest.as_deref(),
            Some(current_config_digest(&s).as_str())
        );
        assert!(s.user_config_path.is_file());
    }
}
