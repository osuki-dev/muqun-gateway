//! Discover the Grok Build CLI (`grok` or `agent`, unified with the former
//! Cursor CLI) without starting a session. Each native session's private
//! `<grok> agent stdio` child belongs to the driver and starts only on an
//! explicit session operation; listing reads Grok Build's local session store.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{AgentOrigin, AgentRuntime};
use crate::agents::ports::agent::{AgentError, AgentPort};
use crate::discovery::{AgentAvailability, AgentDiscoveryInfo, AgentFeatures};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrokConfig {
    #[serde(default = "super::default_true")]
    pub enabled: bool,
    /// An absolute executable path, otherwise normal PATH lookup of `grok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    /// Release verified idle native children; background reads never extend it.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

fn default_idle_timeout_secs() -> u64 {
    crate::agents::adapters::acp::session::DEFAULT_IDLE_TIMEOUT_SECS
}

impl Default for GrokConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            binary: None,
            idle_timeout_secs: default_idle_timeout_secs(),
        }
    }
}

impl GrokConfig {
    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    pub(crate) fn resolve_binary(&self) -> Result<PathBuf, AgentError> {
        self.resolve_candidates().map(|mut candidates| {
            candidates
                .drain(..)
                .next()
                .expect("resolve_candidates returns non-empty list on Ok")
                .0
        })
    }

    /// Executable candidates to probe. Explicit `grok.binary` is exclusive;
    /// PATH lookup checks `grok` first, then `agent` (`~/.grok/bin/agent-host`).
    fn resolve_candidates(&self) -> Result<Vec<(PathBuf, bool)>, AgentError> {
        if !self.enabled {
            return Err(AgentError::NotAvailable("Grok Build is disabled".into()));
        }
        if let Some(binary) = &self.binary {
            let path = PathBuf::from(binary);
            if !path.is_absolute() {
                return Err(AgentError::InvalidRequest(
                    "grok.binary must name an absolute executable path".into(),
                ));
            }
            if !super::is_executable(&path) {
                return Err(AgentError::NotAvailable(
                    "Grok Build's CLI (`grok`) was not found or is not executable".into(),
                ));
            }
            return Ok(vec![(path, true)]);
        }
        let mut candidates = Vec::new();
        for name in ["grok", "agent"] {
            if let Some(path) = crate::agents::tasks::find_on_path(name) {
                if super::is_executable(&path)
                    && !candidates.iter().any(|(existing, _)| existing == &path)
                {
                    candidates.push((path, false));
                }
            }
        }
        if candidates.is_empty() {
            return Err(AgentError::NotAvailable(
                "Grok Build's CLI (`grok`) was not found on PATH".into(),
            ));
        }
        Ok(candidates)
    }

    async fn probe_binary(&self) -> Result<(PathBuf, String), (AgentAvailability, String)> {
        let candidates = self.resolve_candidates().map_err(|error| {
            let status = if !self.enabled {
                AgentAvailability::Disabled
            } else if self.binary.is_some() {
                AgentAvailability::Unconfigured
            } else {
                AgentAvailability::NotInstalled
            };
            (status, error.to_string())
        })?;
        probe_candidates(&candidates, |path| {
            let path = path.to_path_buf();
            async move { super::binary_version(&path).await }
        })
        .await
    }
}

/// On PATH, `agent` may still point to a legacy non-Grok binary (e.g. an older
/// standalone `2026.12.10` build that has not migrated to Grok Build). Require
/// `--version` to identify as `grok` when resolved from `agent` on PATH.
fn is_grok_version_banner(path: &std::path::Path, version: &str) -> bool {
    let is_grok_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("grok"));
    is_grok_name
        || version
            .split_whitespace()
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case("grok"))
}

async fn probe_candidates<F, Fut>(
    candidates: &[(PathBuf, bool)],
    mut read_version: F,
) -> Result<(PathBuf, String), (AgentAvailability, String)>
where
    F: FnMut(&std::path::Path) -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let mut saw_non_grok = false;
    let mut saw_unresponsive = false;
    for (path, explicit) in candidates {
        match read_version(path).await {
            Some(version) if *explicit || is_grok_version_banner(path, &version) => {
                return Ok((path.clone(), version));
            }
            Some(_) => saw_non_grok = true,
            None => saw_unresponsive = true,
        }
    }
    if saw_non_grok && !saw_unresponsive {
        Err((
            AgentAvailability::NotInstalled,
            "`grok` was not found on PATH (`agent` is not Grok Build); install Grok Build or set grok.binary"
                .into(),
        ))
    } else {
        Err((
            AgentAvailability::Offline,
            "Grok Build's CLI did not answer `--version`".into(),
        ))
    }
}

pub(super) struct GrokState {
    pub(super) config: GrokConfig,
    retry_at: tokio::sync::Mutex<Option<tokio::time::Instant>>,
    stopped: std::sync::atomic::AtomicBool,
    start: tokio::sync::Mutex<()>,
    driver: std::sync::OnceLock<std::sync::Arc<crate::agents::adapters::grok::GrokDriver>>,
}

impl GrokState {
    pub(super) fn new(config: GrokConfig) -> Self {
        Self {
            config,
            retry_at: tokio::sync::Mutex::new(None),
            stopped: std::sync::atomic::AtomicBool::new(false),
            start: tokio::sync::Mutex::new(()),
            driver: std::sync::OnceLock::new(),
        }
    }

    pub(super) async fn supervise(&self, runtime: &AgentRuntime) -> bool {
        let _start = self.start.lock().await;
        if !self.config.enabled || self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        if runtime.manager_for_agent("grok").await.is_some() {
            if let Some(driver) = self.driver.get() {
                if !driver.has_muqun_mcp() {
                    if let Some(servers) = runtime.grok_mcp_servers().await {
                        driver.set_mcp_servers(servers);
                    }
                }
            }
            return true;
        }
        if self
            .retry_at
            .lock()
            .await
            .is_some_and(|at| tokio::time::Instant::now() < at)
        {
            return false;
        }
        *self.retry_at.lock().await = Some(tokio::time::Instant::now() + super::MAX_START_BACKOFF);
        let Ok((binary, version)) = self.config.probe_binary().await else {
            return false;
        };
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let directory = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        let (manager, driver) = crate::agents::manager::AgentManager::connect_grok(
            binary.to_string_lossy().into_owned(),
            directory,
            Some(version),
            runtime.events_tx.clone(),
        );
        driver.set_idle_timeout(std::time::Duration::from_secs(
            self.config.idle_timeout_secs.max(1),
        ));
        if let Some(servers) = runtime.grok_mcp_servers().await {
            driver.set_mcp_servers(servers);
        }
        if let Some(db) = runtime.store() {
            driver.attach_store(db).await;
        }
        let _ = self.driver.set(driver);
        runtime.install("grok", manager, AgentOrigin::None).await;
        true
    }

    pub(super) async fn discovery(&self, runtime: &AgentRuntime) -> AgentDiscoveryInfo {
        let mut info = AgentDiscoveryInfo {
            id: "grok".into(),
            name: "Grok Build".into(),
            kind: "grok".into(),
            status: AgentAvailability::Disabled,
            enabled: self.config.enabled,
            endpoint: None,
            version: None,
            reason: None,
            models: Vec::new(),
            modes: Vec::new(),
            features: features(),
        };
        if !self.config.enabled {
            return info;
        }
        if let Some(manager) = runtime.manager_for_agent("grok").await {
            info.status = AgentAvailability::Reachable;
            info.version = manager.version();
            if let Some(driver) = self.driver.get() {
                if let Ok(catalog) = driver.available_catalog(None).await {
                    info.models = catalog
                        .models
                        .iter()
                        .map(crate::discovery::model_info_to_agent_model)
                        .collect();
                    info.features = features_for_models(&info.models);
                }
                super::apply_acp_capabilities(
                    &mut info.features,
                    &driver.observed_capabilities(),
                    driver.slash_commands_listed(),
                    driver.skills_listed(),
                );
            }
            return info;
        }
        match self.config.probe_binary().await {
            Ok((_binary, version)) => {
                info.version = Some(version);
                info.status = AgentAvailability::Reachable;
                info.reason = Some(
                    "The Grok Build login is checked when a Grok Build session is opened".into(),
                );
            }
            Err((status, reason)) => {
                info.status = status;
                info.reason = Some(reason);
            }
        }
        info
    }
}

impl AgentRuntime {
    pub(crate) async fn shutdown_grok(&self) {
        self.grok
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _start = self.grok.start.lock().await;
        if let Some(manager) = self.manager_for_agent("grok").await {
            manager.shutdown();
        }
        if let Some(driver) = self.grok.driver.get() {
            driver.shutdown().await;
        }
    }

    async fn grok_mcp_servers(&self) -> Option<serde_json::Value> {
        self.acp_muqun_mcp_servers("grok", "Grok Build").await
    }
}

fn features_for_models(models: &[crate::discovery::AgentModelInfo]) -> AgentFeatures {
    let mut found = features();
    found.model_selection = !models.is_empty();
    found.reasoning_effort = models
        .iter()
        .any(|model| !model.reasoning_effort_tiers.is_empty());
    found
}

pub(super) fn features() -> AgentFeatures {
    let mut found = super::acp_features();
    found
        .extra
        .insert("accountLimits".into(), serde_json::json!(true));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_are_omitted_and_bad_values_refused() {
        let config: GrokConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config, GrokConfig::default());
        assert!(config.enabled);
        assert_eq!(config.idle_timeout_secs, 300);
        assert!(serde_json::from_str::<GrokConfig>(r#"{"token":"secret"}"#).is_err());
        let relative = GrokConfig {
            binary: Some("grok --unsafe".into()),
            ..GrokConfig::default()
        };
        assert!(matches!(
            relative.resolve_binary(),
            Err(AgentError::InvalidRequest(_))
        ));
        assert!(matches!(
            GrokConfig::disabled().resolve_binary(),
            Err(AgentError::NotAvailable(_))
        ));
    }

    #[tokio::test]
    async fn discovery_names_each_unavailable_state() {
        let missing =
            std::env::temp_dir().join(format!("muqun-no-grok-agent-{}", uuid::Uuid::new_v4()));
        let runtime = AgentRuntime::disabled();
        for (config, status) in [
            (GrokConfig::disabled(), AgentAvailability::Disabled),
            (
                GrokConfig {
                    binary: Some(missing.to_string_lossy().into_owned()),
                    ..GrokConfig::default()
                },
                AgentAvailability::Unconfigured,
            ),
        ] {
            let info = GrokState::new(config).discovery(&runtime).await;
            assert_eq!(info.kind, "grok");
            assert_eq!(info.name, "Grok Build");
            assert_eq!(info.status, status);
        }
    }

    #[tokio::test]
    async fn probe_accepts_grok_and_skips_legacy_non_grok_agent_alias() {
        let grok = PathBuf::from("/synthetic/bin/grok");
        let agent = PathBuf::from("/synthetic/bin/agent");

        let found = probe_candidates(&[(grok.clone(), false)], |_| async {
            Some("grok 2.0.21 (87734434fd21, public 1.0.112) [unified]".into())
        })
        .await
        .expect("grok binary accepted");
        assert_eq!(
            found,
            (
                grok,
                "grok 2.0.21 (87734434fd21, public 1.0.112) [unified]".into()
            )
        );

        let err = probe_candidates(&[(agent.clone(), false)], |_| async {
            Some("2026.12.10-bbb5732".into())
        })
        .await
        .expect_err("non-grok agent rejected");
        assert_eq!(err.0, AgentAvailability::NotInstalled);

        let explicit = probe_candidates(&[(agent.clone(), true)], |_| async {
            Some("2026.12.10-bbb5732".into())
        })
        .await
        .expect("explicit binary honored");
        assert_eq!(explicit.0, agent);
    }
}
