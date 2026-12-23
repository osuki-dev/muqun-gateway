//! Independent background lifecycle runner (`startup`, debounced `configChanged`, `interval`).
//!
//! Runs whenever a plugin is enabled and declares `contributes.lifecycle`, completely
//! independent of `cfg.notifications.enabled` and without requiring an open panel.

use super::*;
use serde::Deserialize;
use serde_json::{json, Value};

const STARTUP_DELAY: Duration = Duration::from_millis(900);
const CONFIG_DEBOUNCE: Duration = Duration::from_secs(3);
const MIN_INTERVAL_SECS: u64 = 30;

#[derive(Deserialize)]
struct LifecycleEnvelope {
    #[serde(default)]
    effects: Vec<native_view::ViewEffect>,
}

pub(super) struct LifecyclePoll {
    boot_at: Instant,
    startup_done: bool,
    last_seen_digest: Option<String>,
    pending_config_at: Option<Instant>,
    next_interval_at: Option<Instant>,
    in_flight: Option<mpsc::Receiver<Result<Value, String>>>,
    temp_sync_file: Option<PathBuf>,
}

impl Default for LifecyclePoll {
    fn default() -> Self {
        Self::new()
    }
}

impl LifecyclePoll {
    pub(super) fn new() -> Self {
        Self {
            boot_at: Instant::now(),
            startup_done: false,
            last_seen_digest: None,
            pending_config_at: None,
            next_interval_at: None,
            in_flight: None,
            temp_sync_file: None,
        }
    }

    pub(super) fn reset(&mut self) {
        if let Some(path) = self.temp_sync_file.take() {
            let _ = std::fs::remove_file(path);
        }
        self.in_flight = None;
        self.pending_config_at = None;
    }
}

impl Drop for LifecyclePoll {
    fn drop(&mut self) {
        if let Some(path) = self.temp_sync_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl ExternalPlugin {
    pub(super) fn poll_lifecycle(&self, s: &mut UiState, tx: &mut rune::Tx) -> bool {
        let Some(spec) = self.manifest.contributes.lifecycle.as_ref() else {
            return false;
        };
        if !spec.on_startup && !spec.on_config_changed && spec.interval_seconds.is_none() {
            return false;
        }
        let mut state = self.lifecycle.lock().unwrap();

        // 1. Drain in-flight lifecycle invocation if running.
        if let Some(rx) = &state.in_flight {
            match rx.try_recv() {
                Ok(result) => {
                    state.in_flight = None;
                    if let Some(path) = state.temp_sync_file.take() {
                        let _ = std::fs::remove_file(path);
                    }
                    drop(state);
                    match result {
                        Ok(val) => {
                            if let Ok(env) = serde_json::from_value::<LifecycleEnvelope>(val) {
                                if !env.effects.is_empty() {
                                    self.apply_view_effects(s, tx, env.effects, None);
                                    return true;
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                plugin = self.id,
                                %err,
                                "plugin lifecycle hook failed"
                            );
                        }
                    }
                    return false;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    tx.wake_after(Duration::from_millis(120));
                    return false;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    state.in_flight = None;
                    if let Some(path) = state.temp_sync_file.take() {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
        }

        let now = Instant::now();

        // 2. Track sanitized user-config digest transitions (suppressing self-synced echo).
        if spec.on_config_changed {
            let current = crate::plugin::config_sync::current_config_digest(s);
            match &state.last_seen_digest {
                None => {
                    state.last_seen_digest = Some(current);
                }
                Some(prev) if prev != &current => {
                    let echoed = s.last_plugin_synced_digest.as_deref() == Some(current.as_str());
                    state.last_seen_digest = Some(current);
                    if !echoed {
                        state.pending_config_at = Some(now + CONFIG_DEBOUNCE);
                    }
                }
                Some(_) => {}
            }
        }

        // 3. Determine next due trigger (`startup` -> `configChanged` -> `interval`).
        let mut trigger: Option<&'static str> = None;
        if spec.on_startup && !state.startup_done {
            let due = state.boot_at + STARTUP_DELAY;
            if now >= due {
                state.startup_done = true;
                trigger = Some("startup");
            } else {
                tx.wake_after(due - now);
            }
        }
        if trigger.is_none() {
            if let Some(due) = state.pending_config_at {
                if now >= due {
                    state.pending_config_at = None;
                    trigger = Some("configChanged");
                } else {
                    tx.wake_after(due - now);
                }
            }
        }
        if trigger.is_none() {
            if let Some(secs) = spec.interval_seconds {
                let period = Duration::from_secs(secs.max(MIN_INTERVAL_SECS));
                let due = *state.next_interval_at.get_or_insert(now + period);
                if now >= due {
                    state.next_interval_at = Some(now + period);
                    trigger = Some("interval");
                } else {
                    tx.wake_after(due - now);
                }
            }
        }

        let Some(event_name) = trigger else {
            return false;
        };

        let web_ctx = crate::plugin::context::web_context(s, true);
        let sync_snapshot = self
            .manifest
            .config_sync
            .then(|| crate::plugin::config_sync::export_snapshot(s));

        // Prefer the on-demand idle-hibernating worker when `workerEntry` is declared.
        if let Some(worker_entry) = self.manifest.worker_entry.as_deref() {
            let entry_rel = worker_entry.to_owned();
            let ctx_val = serde_json::to_value(&web_ctx).unwrap_or(Value::Null);
            let snap_val = sync_snapshot
                .as_ref()
                .and_then(|snap| serde_json::to_value(snap).ok());
            let rx = self.worker.call_async(
                || self.build_worker_command(&entry_rel, &web_ctx),
                "lifecycle",
                json!({
                    "event": event_name,
                    "context": ctx_val,
                    "syncSnapshot": snap_val,
                }),
            );
            state.in_flight = Some(rx);
            tx.wake_after(Duration::from_millis(80));
            return false;
        }

        // Fallback: one-shot lifecycle script (`lifecycle.entry` or `manifest.entry`).
        let Some(script_rel) = spec.entry.as_deref().or(self.manifest.entry.as_deref()) else {
            return false;
        };
        let Ok(mut cmd) = self.build_worker_command(script_rel, &web_ctx) else {
            return false;
        };
        cmd.env("MUQUN_PLUGIN_ACTION", format!("lifecycle:{event_name}"))
            .env("MUQUN_LIFECYCLE_EVENT", event_name);
        if let Some(snap) = &sync_snapshot {
            if let Some(data_dir) = crate::plugin::packages::plugin_data_dir(self.id) {
                let path = data_dir.join(format!(".sync-snapshot-{}.json", uuid::Uuid::new_v4()));
                if let Ok(bytes) = serde_json::to_vec(snap) {
                    if crate::platform::write_private_atomic(&path, &bytes).is_ok() {
                        cmd.env("MUQUN_CONFIG_SYNC_FILE", &path);
                        state.temp_sync_file = Some(path);
                    }
                }
            }
        }

        let (done_tx, done_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        state.in_flight = Some(done_rx);
        std::thread::Builder::new()
            .name("muqun-plugin-lifecycle".into())
            .spawn(move || {
                let res = run_script(cmd, cancel)
                    .map_err(|f| f.detail)
                    .and_then(|out| {
                        serde_json::from_str::<Value>(&out.body)
                            .map_err(|e| format!("Invalid lifecycle JSON output: {e}"))
                    });
                let _ = done_tx.send(res);
            })
            .ok();
        tx.wake_after(Duration::from_millis(80));
        false
    }
}
