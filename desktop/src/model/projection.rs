//! The core side of the boundary: runs on the tokio runtime, turns
//! [`Command`]s into hub calls and hub events into inbox [`Update`]s.
//!
//! Nothing here touches Blinc except through the inbox's wake-up.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use muqun_gateway::agents::ports::AgentError;
use muqun_gateway::agents::{AgentDomainEvent, AgentSessionId, SessionQuery};
use tokio::sync::{broadcast, watch};

use super::commands::{Command, CommandReceiver};
use super::compose::{self, ComposeCommand, ComposerUpdate, Deliver, Target};
use super::inbox::{Inbox, SearchOutcome, UiAction, UiError, Update};
use super::types::{DiffStat, SESSION_LIST_LIMIT};
use crate::config::{ConfigEdit, DesktopConfig, SaveTargets, SplitPaths};
use crate::hub::{
    DynamicHub, HubError, OrchestrationFeed, OrchestrationHubEvent, SessionHub, TaskHubEvent,
};

/// How long the typed prefix must stand still before folders are listed.
const COMPLETION_DEBOUNCE: Duration = Duration::from_millis(80);
/// The quiet after the last keystroke before the sidebar searches message content.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
/// How long the configuration must stand still before it is written.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
/// One agent's session list, at most.
/// Local agents answer in milliseconds; a hung adapter must not hold the
/// sidebar forever, while busy RPC adapters (e.g. Codex running subagents)
/// may legitimately take > 6 s to project titles.
const LIST_TIMEOUT: Duration = Duration::from_secs(6);
/// A session read that opening a pane, switching computers or catching up
/// after a reconnect waits for, at most.
const PANE_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A cold open, which waits for the gateway to start the agent: above the
/// gateway's own 30 s limit on that start.
const OPEN_TIMEOUT: Duration = Duration::from_secs(35);
/// Waits before each retry of a failed re-read after a reconnect; the last
/// one repeats.
const REREAD_RETRY: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
];
/// How long one linked computer has to say whether it has a file.
const FILE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a timeline picture from another computer may take to arrive.
const PICTURE_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeline pictures fetched from one computer at once.
const PICTURES_PER_COMPUTER: usize = 2;

/// The fetch slots of `computer`'s timeline pictures, shared by a remote
/// session's pictures and another computer's pictures in a local session.
fn picture_slots(computer: &str) -> Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>> =
        std::sync::OnceLock::new();
    SLOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(computer.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(PICTURES_PER_COMPUTER)))
        .clone()
}

/// Shepherd settings and named Bot requests name the computer whose gateway
/// they are for, whichever computer is shown.
fn is_settings_request(request: &crate::hub::OrchestrationRequest) -> bool {
    matches!(
        request,
        crate::hub::OrchestrationRequest::SettingsRead
            | crate::hub::OrchestrationRequest::SettingsWrite(_)
    ) || matches!(
        request,
        crate::hub::OrchestrationRequest::Call { path, .. }
            if path == "bots" || path.starts_with("bots/")
    )
}

/// Whether the file a gateway resolved `reference` to is that file in that
/// folder: the resolved path ends with the reference (or, for `~/…`, with
/// what follows `~`), and the reference has no `.`/`..` step.
fn resolves_in_place(reference: &str, resolved: &str) -> bool {
    let tail = reference.strip_prefix('~').unwrap_or(reference);
    let stepped = std::path::Path::new(tail).components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    });
    if stepped || !tail.starts_with('/') {
        return false;
    }
    if resolved.ends_with(tail) {
        return true;
    }
    // `$HOME` symlinks onto user-mounted volumes (`/Volumes/...`, `/mnt/...`,
    // `/media/...`, `/run/media/...`) are already fenced by `validate_present_path`
    // on the serving Gateway; verify the filename matches.
    let mounted = ["/Volumes/", "/mnt/", "/media/", "/run/media/"]
        .iter()
        .any(|root| resolved.starts_with(root));
    mounted
        && std::path::Path::new(tail).file_name().is_some()
        && std::path::Path::new(tail).file_name() == std::path::Path::new(resolved).file_name()
}

/// The picture at `path` from the first of `hubs` that has it, into the
/// media cache. Each computer is asked in turn, one fetch slot at a time.
async fn load_computer_picture(
    path: &str,
    hubs: Vec<(String, Option<Arc<crate::hub::RemoteHub>>)>,
    peer_proxy: Arc<dyn crate::hub::SessionHub>,
) -> super::media::Picture {
    use super::media::Picture;
    use crate::hub::FileProbe;
    let mut unreachable = false;
    let mut refused = None;
    for (computer, hub) in hubs {
        let slots = picture_slots(&computer);
        let Ok(_slot) = slots.acquire().await else {
            continue;
        };
        let peer_proxy = peer_proxy.clone();
        let fetched = tokio::time::timeout(PICTURE_TIMEOUT, async {
            let asset = match &hub {
                Some(hub) => hub.present_file(&computer, path).await?,
                None => peer_proxy.present_peer_file(&computer, path).await?,
            };
            // The gateway names the file it resolved: it must be the one
            // referred to, not somewhere a link or `..` led.
            if asset
                .path
                .as_deref()
                .is_some_and(|resolved| !resolves_in_place(path, resolved))
            {
                return Err(FileProbe::Refused);
            }
            let max = super::media::COMPUTER_PICTURE_MAX;
            if asset.size.is_some_and(|size| size > max) {
                return Err(FileProbe::TooLarge);
            }
            if let Some(file) = asset
                .size
                .and_then(|size| super::media::cached_computer_picture(&computer, path, size))
            {
                return Ok(file);
            }
            // A size the gateway did not give is unknown: the read itself
            // stops at the limit.
            let bytes = match &hub {
                Some(hub) => hub.asset_bytes_within(&asset.id, Some(max)).await?,
                None => {
                    peer_proxy
                        .peer_asset_bytes_within(&computer, &asset.id, Some(max))
                        .await?
                }
            };
            if !super::media::sniffs_as_named(path, &bytes) {
                return Err(FileProbe::Refused);
            }
            let size = asset.size.unwrap_or(bytes.len() as u64);
            super::media::store_computer_picture(&computer, path, size, &bytes)
                .ok_or(FileProbe::Busy)
        })
        .await
        .unwrap_or(Err(FileProbe::Unreachable));
        match fetched {
            Ok(file) => return Picture::Ready { computer, file },
            Err(FileProbe::TooLarge) => return Picture::TooLarge { computer },
            // Not a picture, or not the file referred to: dropped unseen.
            Err(FileProbe::Refused) => return Picture::Refused,
            Err(FileProbe::Missing) => {}
            Err(FileProbe::Unreachable | FileProbe::Busy) => unreachable = true,
            Err(other) => {
                refused.get_or_insert(other);
            }
        }
    }
    match (unreachable, refused) {
        (true, _) => Picture::Unreachable,
        (false, Some(probe)) => Picture::Unavailable(probe),
        (false, None) => Picture::Missing,
    }
}
const SESSION_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_LIST_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// How long after startup newly attached agents are looked for: the gateway
/// probes cold agents for up to `DISCOVERY_TIMEOUT` (60 s).
const WATCH_AGENTS_FOR: Duration = Duration::from_secs(90);
const ATTACH_POLL: Duration = Duration::from_secs(2);
const DISCOVERY_POLL: Duration = Duration::from_secs(5);
/// How often the open session is marked read again while it stays open.
const VIEW_HEARTBEAT: Duration = Duration::from_secs(30);

struct StoreState {
    config: DesktopConfig,
    dirty: SaveTargets,
    user_config_broken: Option<String>,
    user_config_digest: Option<[u8; 32]>,
    last_reported_error: Option<String>,
}

/// The 3-file configuration store (`config.json`, `ui-state.json`,
/// `computers.json`), shared by the core side, the live watcher, and the
/// final flush at exit.
pub struct ConfigStore {
    paths: SplitPaths,
    writes: Mutex<()>,
    state: Mutex<StoreState>,
}

impl ConfigStore {
    pub fn open(config_dir: &Path, state_dir: &Path) -> Arc<Self> {
        let paths = SplitPaths::new(config_dir, state_dir);
        let loaded = crate::config::open_split(config_dir, state_dir);
        Arc::new(Self {
            paths,
            writes: Mutex::new(()),
            state: Mutex::new(StoreState {
                config: loaded.config,
                dirty: SaveTargets::NONE,
                last_reported_error: loaded.user_config_broken.clone(),
                user_config_broken: loaded.user_config_broken,
                user_config_digest: loaded.user_config_digest,
            }),
        })
    }

    #[cfg(test)]
    pub fn new(path: PathBuf, config: DesktopConfig) -> Arc<Self> {
        Arc::new(Self {
            paths: SplitPaths::from_single_path(path),
            writes: Mutex::new(()),
            state: Mutex::new(StoreState {
                config,
                dirty: SaveTargets::NONE,
                user_config_broken: None,
                user_config_digest: None,
                last_reported_error: None,
            }),
        })
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.paths.user_config
    }

    pub fn user_config_path(&self) -> &Path {
        &self.paths.user_config
    }

    #[allow(dead_code)]
    pub fn ui_state_path(&self) -> &Path {
        &self.paths.ui_state
    }

    #[allow(dead_code)]
    pub fn computers_path(&self) -> &Path {
        &self.paths.computers
    }

    pub fn user_config_broken(&self) -> Option<String> {
        self.state.lock().unwrap().user_config_broken.clone()
    }

    pub fn get(&self) -> DesktopConfig {
        self.state.lock().unwrap().config.clone()
    }

    /// Read the active theme id and colour scheme without cloning drafts or full configuration.
    pub fn theme_choice(&self) -> (String, crate::config::Scheme) {
        let guard = self.state.lock().unwrap();
        (
            guard.config.appearance.theme_id.clone(),
            guard.config.appearance.scheme,
        )
    }

    /// Background connection maintenance does not need to clone drafts or UI state.
    pub(super) fn computer_profiles(&self) -> HashMap<String, crate::config::ComputerProfile> {
        self.state.lock().unwrap().config.computers.clone()
    }

    /// Apply a [`ConfigEdit`] in memory and mark only its affected file(s) dirty.
    pub fn apply_edit(&self, edit: ConfigEdit) {
        let targets = edit.save_targets();
        self.change_targets(targets, |config| config.apply(edit));
    }

    /// Change the configuration in memory and mark all files dirty.
    #[allow(dead_code)]
    pub fn change(&self, change: impl FnOnce(&mut DesktopConfig)) {
        self.change_targets(SaveTargets::ALL, change);
    }

    /// Change the configuration in memory and mark only `targets` dirty.
    pub fn change_targets(&self, targets: SaveTargets, change: impl FnOnce(&mut DesktopConfig)) {
        let mut state = self.state.lock().unwrap();
        change(&mut state.config);
        state.dirty |= targets;
    }

    /// Write dirtied config file(s) to disk. Blocks on disk: call off async
    /// threads (or at exit).
    pub fn flush(&self) {
        if let Err(err) = self.flush_checked() {
            tracing::warn!("{err:#}");
        }
    }

    fn flush_checked(&self) -> anyhow::Result<()> {
        let _write = self.writes.lock().unwrap();
        let (dirty, broken, snapshot) = {
            let mut state = self.state.lock().unwrap();
            let dirty = state.dirty;
            if dirty.is_empty() {
                return Ok(());
            }
            state.dirty = SaveTargets::NONE;
            (
                dirty,
                state.user_config_broken.is_some(),
                state.config.clone(),
            )
        };
        let (user_cfg, ui_state, creds) = snapshot.to_parts();
        let mut failed = SaveTargets::NONE;
        let mut first_err: Option<anyhow::Error> = None;

        if dirty.contains(SaveTargets::USER_CONFIG) {
            if broken {
                tracing::debug!(
                    path = %self.paths.user_config.display(),
                    "skipping config.json write while user config has a syntax error"
                );
            } else {
                match user_cfg.save(&self.paths.user_config) {
                    Ok(bytes) => {
                        self.state.lock().unwrap().user_config_digest =
                            Some(crate::config::sha256_bytes(&bytes));
                    }
                    Err(err) => {
                        failed |= SaveTargets::USER_CONFIG;
                        first_err.get_or_insert(err);
                    }
                }
            }
        }

        if dirty.contains(SaveTargets::UI_STATE) {
            if let Err(err) = ui_state.save(&self.paths.ui_state) {
                failed |= SaveTargets::UI_STATE;
                first_err.get_or_insert(err);
            }
        }

        if dirty.contains(SaveTargets::COMPUTERS) {
            if let Err(err) = creds.save(&self.paths.computers) {
                failed |= SaveTargets::COMPUTERS;
                first_err.get_or_insert(err);
            }
        }

        if !failed.is_empty() {
            self.state.lock().unwrap().dirty |= failed;
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok(())
    }

    /// Check `<config_dir>/config.json` for external edits; returns `Some` only
    /// on a valid content change, recovery, or newly changed syntax error.
    pub fn poll_user_config(&self) -> Option<UiAction> {
        self.reload_user_config_inner(false)
    }

    /// Force-read and parse `<config_dir>/config.json` from disk.
    pub fn reload_user_config(&self) -> Option<UiAction> {
        self.reload_user_config_inner(true)
    }

    fn reload_user_config_inner(&self, force: bool) -> Option<UiAction> {
        let _write = self.writes.lock().unwrap();
        let read = crate::config::read_bounded_file(
            &self.paths.user_config,
            crate::config::MAX_USER_CONFIG_BYTES,
        );
        match read {
            Ok(None) => {
                if !force {
                    return None;
                }
                let bytes = crate::config::DEFAULT_USER_CONFIG_TEMPLATE.as_bytes();
                let _ = crate::platform::write_private_atomic(&self.paths.user_config, bytes);
                let digest = crate::config::sha256_bytes(bytes);
                let user_cfg = crate::config::parse_user_config_bytes(bytes).unwrap_or_default();
                let mut state = self.state.lock().unwrap();
                let recovered = state.user_config_broken.take().is_some();
                state.last_reported_error = None;
                state.user_config_digest = Some(digest);
                state.dirty = state.dirty.without(SaveTargets::USER_CONFIG);
                state.config.apply_user_config(user_cfg.clone());
                Some(UiAction::UserConfigReloaded {
                    config: Some(Box::new(user_cfg)),
                    broken: None,
                    recovered,
                    toast_error: None,
                    manual: true,
                })
            }
            Ok(Some(bytes)) => {
                let digest = crate::config::sha256_bytes(&bytes);
                if !force && self.state.lock().unwrap().user_config_digest == Some(digest) {
                    return None;
                }
                match crate::config::parse_user_config_bytes(&bytes) {
                    Ok(user_cfg) => {
                        let mut state = self.state.lock().unwrap();
                        let recovered = state.user_config_broken.take().is_some();
                        state.last_reported_error = None;
                        state.user_config_digest = Some(digest);
                        state.dirty = state.dirty.without(SaveTargets::USER_CONFIG);
                        state.config.apply_user_config(user_cfg.clone());
                        Some(UiAction::UserConfigReloaded {
                            config: Some(Box::new(user_cfg)),
                            broken: None,
                            recovered,
                            toast_error: None,
                            manual: force,
                        })
                    }
                    Err(err) => {
                        let mut state = self.state.lock().unwrap();
                        state.user_config_broken = Some(err.clone());
                        state.user_config_digest = Some(digest);
                        let changed = state.last_reported_error.as_deref() != Some(err.as_str());
                        if changed || force {
                            state.last_reported_error = Some(err.clone());
                            Some(UiAction::UserConfigReloaded {
                                config: None,
                                broken: Some(err.clone()),
                                recovered: false,
                                toast_error: Some(err),
                                manual: force,
                            })
                        } else {
                            None
                        }
                    }
                }
            }
            Err(err) => {
                let mut state = self.state.lock().unwrap();
                state.user_config_broken = Some(err.clone());
                let changed = state.last_reported_error.as_deref() != Some(err.as_str());
                if changed || force {
                    state.last_reported_error = Some(err.clone());
                    Some(UiAction::UserConfigReloaded {
                        config: None,
                        broken: Some(err.clone()),
                        recovered: false,
                        toast_error: Some(err),
                        manual: force,
                    })
                } else {
                    None
                }
            }
        }
    }
}

/// Poll `<config_dir>/config.json` every 1500 ms for external JSONC edits and
/// push hot-reload updates to the UI inbox.
pub fn watch_user_config(inbox: Arc<Inbox>, store: Arc<ConfigStore>) {
    if let Err(err) = std::thread::Builder::new()
        .name("muqun-config-watch".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(1500));
            if let Some(action) = store.poll_user_config() {
                inbox.push(Update::Ui(action));
            }
        })
    {
        tracing::warn!("could not start config.json watcher: {err}");
    }
}

/// How long all the existence checks of one project list may take together;
/// a folder on a stalled mount is left unmarked rather than held against it.
const EXISTS_BUDGET: Duration = Duration::from_secs(2);

/// Set `missing` on projects whose folder is gone, for agents (and old
/// entries) whose own listing does not say.
async fn mark_missing(projects: &mut [muqun_gateway::agents::AgentProject]) {
    let check = async {
        for project in projects.iter_mut() {
            let path = std::path::Path::new(&project.canonical);
            if !project.missing
                && path.is_absolute()
                && matches!(tokio::fs::try_exists(path).await, Ok(false))
            {
                project.missing = true;
            }
        }
    };
    let _ = tokio::time::timeout(EXISTS_BUDGET, check).await;
}

/// `read`, failing as a network error when it takes longer than `limit`.
async fn within<T>(
    limit: Duration,
    read: impl std::future::Future<Output = Result<T, HubError>>,
) -> Result<T, HubError> {
    tokio::time::timeout(limit, read).await.unwrap_or_else(|_| {
        Err(HubError::Agent(AgentError::Network(format!(
            "the computer did not answer within {} s",
            limit.as_secs()
        ))))
    })
}

/// The wait before retry number `attempt` (from 0) of a failed re-read.
fn reread_delay(attempt: usize) -> Duration {
    REREAD_RETRY[attempt.min(REREAD_RETRY.len() - 1)]
}

/// Refreshes asked for within this of the last are folded into it.
const REFRESH_DEDUPE: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the UI can show anything of `event`, with `active` the session
/// that is open. Every agent's sessions stream through one channel, and an
/// agent working in a session nobody is looking at sends its timeline many
/// times a second; queueing those would wake the window for nothing. What a
/// listed row shows (title, status, order, a pending approval) always goes
/// through; the rest only for the open session -- its snapshot, read after it
/// became the active one, covers anything dropped before.
fn wanted(
    event: &AgentDomainEvent,
    active: Option<&AgentSessionId>,
    watched: &[AgentSessionId],
) -> bool {
    match event {
        AgentDomainEvent::SessionUpdated { .. }
        | AgentDomainEvent::StatusChanged { .. }
        | AgentDomainEvent::PermissionPending { .. }
        | AgentDomainEvent::PermissionResolved { .. }
        // The Inbox counts every session's open forms.
        | AgentDomainEvent::FormPending { .. }
        | AgentDomainEvent::FormResolved { .. }
        | AgentDomainEvent::Resync { .. } => true,
        other => {
            active.is_some_and(|active| active == other.asid()) || watched.contains(other.asid())
        }
    }
}

/// One kind of re-read that must not pile up: while one runs, any number of
/// further requests fold into a single re-run after it finishes.
struct Coalesce {
    /// (running, asked again while running)
    state: Mutex<(bool, bool)>,
    /// Bumped each time a request folds into a running one.
    asked: watch::Sender<u64>,
}

impl Default for Coalesce {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            asked: watch::channel(0).0,
        }
    }
}

impl Coalesce {
    /// True when the caller should start the work now; false when a run is
    /// in flight and will go once more after it.
    fn begin(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.0 {
            state.1 = true;
            self.asked.send_modify(|n| *n += 1);
            false
        } else {
            state.0 = true;
            true
        }
    }

    /// Wait out `delay` before a retry, unless the work is asked for again
    /// meanwhile. True when it was: the caller ends this run so the next one
    /// starts fresh.
    async fn asked_within(&self, delay: Duration) -> bool {
        let mut asked = self.asked.subscribe();
        if self.state.lock().unwrap().1 {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => false,
            _ = asked.changed() => true,
        }
    }

    /// End a run. True when it was asked for again meanwhile and must run
    /// once more.
    fn again(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if std::mem::take(&mut state.1) {
            true
        } else {
            state.0 = false;
            false
        }
    }
}

/// The open-session re-reads: a [`Coalesce`] that also tracks which
/// sessions its next pass reads.
#[derive(Default)]
struct Reread {
    runs: Coalesce,
    /// The session the running passes read (`None`: every open one), and
    /// whether a request for anything else folded in since.
    scope: Mutex<(Option<AgentSessionId>, bool)>,
}

impl Reread {
    /// True when the caller starts the re-read loop for `target` (`None`:
    /// every open session). Otherwise the request folds into the running
    /// loop, widening its next pass when it asks for more than it reads.
    fn begin(&self, target: Option<&AgentSessionId>) -> bool {
        let mut scope = self.scope.lock().unwrap();
        if self.runs.begin() {
            *scope = (target.cloned(), false);
            true
        } else {
            if target.is_none() || target != scope.0.as_ref() {
                scope.1 = true;
            }
            false
        }
    }

    /// End a pass. `None` when the loop is done; else what the next pass
    /// reads.
    fn again(&self) -> Option<Option<AgentSessionId>> {
        let mut scope = self.scope.lock().unwrap();
        if !self.runs.again() {
            return None;
        }
        if std::mem::take(&mut scope.1) {
            scope.0 = None;
        }
        Some(scope.0.clone())
    }
}

/// A focus check relists only when the last relist is older than this.
const RELIST_STALE: Duration = Duration::from_secs(60);

const MAX_RECENTLY_DELETED_EPHEMERAL: usize = 128;
const VCS_AGENT_COMMIT_MAX_DIFF_CHARS: usize = 8_000;
const VCS_AGENT_COMMIT_MAX_PATCH_FILES: usize = 6;
const VCS_AGENT_COMMIT_MAX_UNTRACKED_FILES: usize = 4;
const VCS_AGENT_COMMIT_MAX_UNTRACKED_BYTES: usize = 1_200;
const VCS_AGENT_COMMIT_GIT_TIMEOUT: Duration = Duration::from_secs(10);
const VCS_AGENT_COMMIT_CATALOG_TIMEOUT: Duration = Duration::from_millis(1_500);
const VCS_AGENT_COMMIT_POLL_INTERVAL: Duration = Duration::from_millis(150);
const VCS_AGENT_COMMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Tracks internal short-lived sessions (such as background commit-message
/// generation) that must never surface in the sidebar, attention ledger, or
/// session event streams, including late events after deletion.
#[derive(Default)]
pub(super) struct EphemeralSessions {
    active: std::collections::HashSet<AgentSessionId>,
    recently_deleted: std::collections::VecDeque<AgentSessionId>,
    recently_deleted_set: std::collections::HashSet<AgentSessionId>,
}

impl EphemeralSessions {
    pub(super) fn mark_active(&mut self, asid: AgentSessionId) {
        self.active.insert(asid);
    }

    pub(super) fn mark_deleted(&mut self, asid: &AgentSessionId) {
        self.active.remove(asid);
        if self.recently_deleted_set.insert(asid.clone()) {
            self.recently_deleted.push_back(asid.clone());
            while self.recently_deleted.len() > MAX_RECENTLY_DELETED_EPHEMERAL {
                if let Some(evicted) = self.recently_deleted.pop_front() {
                    self.recently_deleted_set.remove(&evicted);
                }
            }
        }
    }

    pub(super) fn contains(&self, asid: &AgentSessionId) -> bool {
        self.active.contains(asid) || self.recently_deleted_set.contains(asid)
    }
}

/// Mutable read/view bookkeeping belongs to one connection generation.
/// In-flight work may retain an old state, but cannot write the next connection's state.
#[derive(Default)]
struct ConnectionState {
    /// The session the user is looking at, for resyncs.
    active: Mutex<Option<AgentSessionId>>,
    /// Sessions open in split tiles beside the active one: their events
    /// stream too (`Command::WatchSessions`).
    watched: Mutex<Vec<AgentSessionId>>,
    /// Re-reads of the open sessions, after a resync.
    reread: Reread,
    /// When the last relist read the agents and the attached list.
    relisted_at: Mutex<Option<std::time::Instant>>,
    /// Re-reads of every agent's list, after a resync.
    relist: Coalesce,
    /// Re-reads of the task list, after a task event.
    retask: Coalesce,
    /// Session folders already resolved to their projects.
    resolved: Mutex<std::collections::HashSet<String>>,
    /// The newest sequence handed to the UI per session, for catching up
    /// after a resync.
    last_seq: Mutex<HashMap<String, u64>>,
    /// Which view-heartbeat task is current; older ones end at their next tick.
    beat: AtomicU64,
    /// Monotonic sequence for background-shell loads so stale responses are dropped.
    shells_seq: AtomicU64,
    /// Monotonic sequence for worktree loads so stale responses are dropped.
    worktrees_seq: AtomicU64,
    /// When the last full refresh started: boot asks from main and from the
    /// window, and a second ask this soon is answered by the first.
    refreshed_at: Mutex<Option<std::time::Instant>>,
    tasks_reading: std::sync::atomic::AtomicBool,
    /// Gateway pictures being fetched into the media cache.
    fetching: Arc<Mutex<std::collections::HashSet<String>>>,
}

struct SecondaryConnection {
    generation: u64,
    hub: Arc<dyn SessionHub>,
    state: Arc<ConnectionState>,
    events_task: Option<tokio::task::AbortHandle>,
    agents_loaded: bool,
}

#[derive(Clone)]
struct RemoteUpdateTarget {
    version: Option<String>,
    operation_id: Option<uuid::Uuid>,
}

struct Core {
    connection: Mutex<crate::hub::ConnectionContext>,
    local_hub: Option<Arc<dyn SessionHub>>,
    fleet: Arc<super::fleet_attention::Fleet>,
    ephemeral_sessions: Arc<Mutex<EphemeralSessions>>,
    connection_generation: AtomicU64,
    connected: std::sync::atomic::AtomicBool,
    subscriptions: Mutex<Vec<tokio::task::AbortHandle>>,
    hub: Arc<DynamicHub>,
    inbox: Arc<Inbox>,
    config: Arc<ConfigStore>,
    state: Mutex<(u64, Arc<ConnectionState>)>,
    secondary_states: Mutex<HashMap<String, SecondaryConnection>>,
    session_computers: Mutex<HashMap<AgentSessionId, String>>,
    completions: watch::Sender<Option<(crate::hub::ConnectionContext, String)>>,
    /// Bumped on every edit; the saver waits for it to go quiet.
    edits: watch::Sender<u64>,
    /// Monotonic epoch per computer so superseded restart/update pollers exit quietly.
    remote_poll_epochs: Mutex<HashMap<String, u64>>,
}

/// Start the core side. Returns at once; the tasks live as long as the
/// runtime does.
pub fn spawn(
    hub: Arc<DynamicHub>,
    inbox: Arc<Inbox>,
    config: Arc<ConfigStore>,
    commands: CommandReceiver,
    initial_connected: bool,
) {
    let (completions, completion_rx) = watch::channel(None);
    let (edits, edits_rx) = watch::channel(0);
    let computer = match config.get().current_computer.as_str() {
        "" | "self" | "all" => "local".to_string(),
        other => other.to_string(),
    };
    let connection = hub.connection(computer, 0);
    let ephemeral_sessions = Arc::new(Mutex::new(EphemeralSessions::default()));
    let fleet = Arc::new(super::fleet_attention::Fleet::with_ephemeral(
        ephemeral_sessions.clone(),
    ));
    fleet.insert(
        if initial_connected {
            connection.computer.clone()
        } else {
            "local".into()
        },
        connection.hub.clone(),
        inbox.clone(),
        &config,
    );
    tokio::spawn(fleet.clone().maintain(config.clone(), inbox.clone()));
    if crate::platform::update::installed_package() {
        let inbox = inbox.clone();
        tokio::spawn(async move {
            // The first tick runs immediately. Skip missed ticks after sleep.
            let mut checks = tokio::time::interval(std::time::Duration::from_secs(6 * 60 * 60));
            checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                checks.tick().await;
                inbox.push(Update::Ui(super::inbox::UiAction::CheckDesktopUpdateIfIdle));
            }
        });
    }
    let core = Arc::new(Core {
        fleet,
        ephemeral_sessions,
        local_hub: (connection.computer == "local" || !initial_connected)
            .then(|| connection.hub.clone()),
        connection: Mutex::new(connection),
        connection_generation: AtomicU64::new(0),
        connected: std::sync::atomic::AtomicBool::new(initial_connected),
        subscriptions: Mutex::new(Vec::new()),
        hub,
        inbox,
        config,
        state: Mutex::new((0, Arc::new(ConnectionState::default()))),
        secondary_states: Mutex::new(HashMap::new()),
        session_computers: Mutex::new(HashMap::new()),
        completions,
        edits,
        remote_poll_epochs: Mutex::new(HashMap::new()),
    });
    if initial_connected {
        core.start_subscriptions();
    }
    if crate::platform::update::should_auto_update_gateway() {
        tokio::spawn(core.clone().maintain_local_gateway_update());
    }
    tokio::spawn(core.clone().complete_directories(completion_rx));
    tokio::spawn(core.clone().save_config(edits_rx));
    if let Ok(list) = std::env::var("MUQUN_QA_SWITCH") {
        tokio::spawn(core.clone().qa_switch(list));
    }
    tokio::spawn(core.commands(commands));
}

impl Core {
    fn is_ephemeral(&self, asid: &AgentSessionId) -> bool {
        self.ephemeral_sessions.lock().unwrap().contains(asid)
    }

    fn mark_ephemeral_active(&self, asid: AgentSessionId) {
        self.ephemeral_sessions.lock().unwrap().mark_active(asid);
    }

    fn mark_ephemeral_deleted(&self, asid: &AgentSessionId) {
        self.ephemeral_sessions.lock().unwrap().mark_deleted(asid);
    }

    fn state(&self) -> Arc<ConnectionState> {
        let primary_computer = self.connection.lock().unwrap().computer.clone();
        match crate::hub::connection_origin() {
            Some((computer, generation)) if computer != primary_computer => self
                .secondary_states
                .lock()
                .unwrap()
                .get(&computer)
                .filter(|sec| sec.generation == generation)
                .map(|sec| sec.state.clone())
                .unwrap_or_else(|| Arc::new(ConnectionState::default())),
            Some((_, generation)) => {
                let state = self.state.lock().unwrap();
                if generation != state.0 {
                    Arc::new(ConnectionState::default())
                } else {
                    state.1.clone()
                }
            }
            None => self.state.lock().unwrap().1.clone(),
        }
    }

    fn connection_is_current(&self) -> bool {
        let primary_computer = self.connection.lock().unwrap().computer.clone();
        match crate::hub::connection_origin() {
            Some((computer, generation)) if computer != primary_computer => self
                .secondary_states
                .lock()
                .unwrap()
                .get(&computer)
                .is_some_and(|sec| sec.generation == generation),
            Some((_, generation)) => generation == self.state.lock().unwrap().0,
            None => true,
        }
    }

    fn bind_session_computer(&self, computer: &str, asid: AgentSessionId) {
        let norm = crate::config::normalize_active_computer(computer);
        self.session_computers.lock().unwrap().insert(asid, norm);
    }

    fn session_computer(&self, asid: &AgentSessionId) -> Option<String> {
        self.session_computers.lock().unwrap().get(asid).cloned()
    }

    fn clear_active_except(&self, keep_computer: &str) {
        let primary_computer = self.connection.lock().unwrap().computer.clone();
        if primary_computer != keep_computer {
            *self.state.lock().unwrap().1.active.lock().unwrap() = None;
        }
        let secs = self.secondary_states.lock().unwrap();
        for (comp, sec) in secs.iter() {
            if comp != keep_computer {
                *sec.state.active.lock().unwrap() = None;
            }
        }
    }

    fn target_computer_for(&self, command: &Command) -> Option<String> {
        match command {
            Command::OpenSession(asid)
            | Command::OpenTile(asid)
            | Command::FocusSession(asid)
            | Command::ReadDetail(asid)
            | Command::SendPrompt { asid, .. }
            | Command::Interrupt(asid)
            | Command::ReplyPermission { asid, .. }
            | Command::ReplyForm { asid, .. }
            | Command::OpenDiff { asid, .. }
            | Command::RefreshDiff(asid)
            | Command::StageRevert { asid, .. }
            | Command::CommitRevert { asid }
            | Command::ClearRevert { asid }
            | Command::CompactSession { asid }
            | Command::LoadEarlier(asid)
            | Command::LoadTimelineGroup { asid, .. }
            | Command::RenameSession { asid, .. }
            | Command::MoveSession { asid, .. }
            | Command::DeleteSession(asid)
            | Command::ForkSession { asid, .. }
            | Command::LoadDescendants { asid }
            | Command::LoadSavedPermissions { asid }
            | Command::ForgetSavedPermission { asid, .. }
            | Command::BackgroundSession { asid }
            | Command::VcsLoadOverview { asid, .. }
            | Command::VcsStage { asid, .. }
            | Command::VcsUnstage { asid, .. }
            | Command::VcsDiscard { asid, .. }
            | Command::VcsCheckout { asid, .. }
            | Command::VcsCommit { asid, .. }
            | Command::VcsAgentCommit { asid, .. }
            | Command::VcsSync { asid, .. }
            | Command::VcsLoadCommits { asid, .. }
            | Command::VcsLoadPrs { asid, .. } => self.session_computer(asid),
            Command::ReadRemoteFile { computer, .. } => {
                Some(crate::config::normalize_active_computer(computer))
            }
            // Every orchestration request goes to the gateway it names: a
            // run's command reaches the run's own computer, shown or not.
            Command::Orchestration { computer, .. } | Command::SessionDraft { computer, .. } => {
                Some(crate::config::normalize_active_computer(computer))
            }
            Command::Compose(compose_cmd) => match compose_cmd {
                ComposeCommand::Catalog {
                    asid: Some(asid), ..
                }
                | ComposeCommand::Submit {
                    target: Target::Session(asid),
                    ..
                }
                | ComposeCommand::SwitchModel { asid, .. }
                | ComposeCommand::SwitchMode { asid, .. }
                | ComposeCommand::InboxCancel { asid, .. }
                | ComposeCommand::InboxDelivery { asid, .. }
                | ComposeCommand::DiscardFile {
                    asid: Some(asid), ..
                } => self.session_computer(asid),
                ComposeCommand::FindFiles {
                    computer: Some(comp),
                    ..
                }
                | ComposeCommand::Stage {
                    computer: Some(comp),
                    ..
                } => Some(crate::config::normalize_active_computer(comp)),
                _ => None,
            },
            _ => None,
        }
    }

    async fn resolve_hub_for_computer(&self, target: &str) -> Option<Arc<dyn SessionHub>> {
        if let Some(hub) = self.fleet.hub(target) {
            return Some(hub);
        }
        let cfg = self.config.get();
        let hub: Option<Arc<dyn SessionHub>> = if target == "local" || target == "self" {
            if let Some(gw) = crate::hub::discover_local_gateway().await {
                crate::hub::RemoteHub::start_local(gw)
                    .ok()
                    .map(|h| h as Arc<dyn SessionHub>)
            } else {
                self.local_hub.clone()
            }
        } else if let Some(profile) = cfg.computers.get(target) {
            if let (Some(url), Some(token)) = (&profile.url, &profile.token) {
                if !url.is_empty() && !token.is_empty() {
                    crate::hub::RemoteHub::start(crate::hub::LocalGateway {
                        url: url.clone(),
                        token: token.clone(),
                        device_id: profile.device_id.clone(),
                        transport_key: profile.transport_key.clone(),
                    })
                    .ok()
                    .map(|h| h as Arc<dyn SessionHub>)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(ref new_hub) = hub {
            if self.fleet.hub(target).is_none() {
                self.fleet.insert(
                    target.to_string(),
                    new_hub.clone(),
                    self.inbox.clone(),
                    &self.config,
                );
            }
        }
        hub
    }

    async fn ensure_secondary_context(
        self: &Arc<Self>,
        target: &str,
    ) -> Option<crate::hub::ConnectionContext> {
        let target = crate::config::normalize_active_computer(target);
        if target == "all" {
            return None;
        }
        {
            let primary = self.connection.lock().unwrap().clone();
            if primary.computer == target {
                return self.connected.load(Ordering::Acquire).then_some(primary);
            }
        }
        let hub = self.resolve_hub_for_computer(&target).await?;
        let mut need_events = false;
        let mut need_agents = false;
        let ctx = {
            let mut secs = self.secondary_states.lock().unwrap();
            let entry = match secs.get_mut(&target) {
                Some(existing) if Arc::ptr_eq(&existing.hub, &hub) => existing,
                _ => {
                    if let Some(old) = secs.remove(&target) {
                        if let Some(handle) = old.events_task {
                            handle.abort();
                        }
                    }
                    let generation = self.connection_generation.fetch_add(1, Ordering::AcqRel) + 1;
                    secs.entry(target.clone()).or_insert(SecondaryConnection {
                        generation,
                        hub: hub.clone(),
                        state: Arc::new(ConnectionState::default()),
                        events_task: None,
                        agents_loaded: false,
                    })
                }
            };
            if entry
                .events_task
                .as_ref()
                .is_none_or(|handle| handle.is_finished())
            {
                need_events = true;
            }
            if !entry.agents_loaded {
                entry.agents_loaded = true;
                need_agents = true;
            }
            crate::hub::ConnectionContext::new(target.clone(), entry.generation, entry.hub.clone())
        };
        if need_events {
            let core = self.clone();
            let ev_ctx = ctx.clone();
            let task = tokio::spawn(ev_ctx.scope(async move {
                // Every computer this Desktop connects to reports what its
                // gateway offers, not only the one shown. The task lasts as
                // long as its events do.
                let reports = async {
                    if let Some(feed) = core.hub.orchestration_feed() {
                        core.clone().capability_reports(feed.capabilities).await;
                    }
                    std::future::pending::<()>().await;
                };
                tokio::select! {
                    () = core.clone().events() => {}
                    () = reports => {}
                }
            }));
            if let Some(entry) = self.secondary_states.lock().unwrap().get_mut(&target) {
                if entry.generation == ctx.generation {
                    entry.events_task = Some(task.abort_handle());
                } else {
                    task.abort();
                }
            }
        }
        if need_agents {
            let core = self.clone();
            let ag_ctx = ctx.clone();
            tokio::spawn(ag_ctx.scope(async move {
                if let Ok(agents) = core.hub.agents().await {
                    core.inbox.push(Update::Agents(agents));
                }
            }));
        }
        Some(ctx)
    }

    async fn fail_secondary_command(&self, target: &str, command: Command) {
        let generation = {
            let secs = self.secondary_states.lock().unwrap();
            secs.get(target)
                .map(|s| s.generation)
                .unwrap_or_else(|| self.connection_generation.fetch_add(1, Ordering::AcqRel) + 1)
        };
        self.answer_unsent_orchestration(&command);
        let dummy = self.hub.connection(target.to_string(), generation);
        dummy
            .scope(async {
                if let Command::OpenSession(asid) | Command::OpenTile(asid) = &command {
                    self.inbox.push(Update::SessionOpenFailed {
                        asid: asid.0.clone(),
                        message:
                            "Computer connection failed. Select the computer again to reconnect."
                                .into(),
                    });
                }
                if let Command::Compose(ComposeCommand::Submit { token, .. }) = command {
                    self.inbox
                        .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                            token,
                            ok: false,
                        })));
                } else if let Command::Compose(ComposeCommand::Stage { id, .. }) = command {
                    self.inbox
                        .push(Update::Composer(Box::new(ComposerUpdate::Staged {
                            id,
                            result: Err("Computer is not connected".into()),
                        })));
                }
                if let Command::VcsAgentCommit { asid, push, .. } = &command {
                    self.inbox.push(Update::VcsActionResult {
                        asid: asid.0.clone(),
                        action: if *push {
                            "commit_push".into()
                        } else {
                            "commit".into()
                        },
                        result: Err("Computer is not connected".into()),
                    });
                }
            })
            .await;
    }

    /// An orchestration request that cannot be sent still gets its answer,
    /// so the UI never waits on it and never takes silence for success.
    fn answer_unsent_orchestration(&self, command: &Command) {
        if let Command::SessionDraft { key, write, .. } = command {
            self.inbox.push(Update::SessionDraft {
                key: key.clone(),
                written: write.as_ref().map(|w| w.text.clone()),
                result: Err("Computer is not connected".into()),
            });
        }
        if let Command::Orchestration {
            computer,
            ticket,
            request,
        } = command
        {
            let computer = computer.clone();
            let ticket = *ticket;
            let result = Err(crate::hub::OrchestrationError {
                message: "Computer is not connected".into(),
                uncertain: false,
                unsupported: false,
            });
            self.inbox.push(if is_settings_request(request) {
                Update::OrchestrationSettingsAnswer {
                    computer,
                    ticket,
                    result,
                }
            } else {
                Update::Orchestration {
                    computer,
                    ticket,
                    result,
                }
            });
        }
    }

    fn start_subscriptions(self: &Arc<Self>) {
        let core = self.clone();
        let context = self.connection.lock().unwrap().clone();
        let task = tokio::spawn(context.scope(async move {
            core.inbox.push(Update::HubMode(core.hub.mode()));
            let task_events = async {
                if let Some(events) = core.hub.task_events() {
                    core.clone().task_events(events).await;
                }
            };
            let orchestration_events = async {
                if let Some(feed) = core.hub.orchestration_feed() {
                    let reports = core.clone().capability_reports(feed.capabilities.clone());
                    tokio::join!(core.clone().orchestration_events(feed), reports);
                }
            };
            let link_events = async {
                if let Some(mut link) = core.hub.link() {
                    core.inbox
                        .push(Update::HubLink(link.borrow_and_update().clone()));
                    while link.changed().await.is_ok() {
                        core.inbox
                            .push(Update::HubLink(link.borrow_and_update().clone()));
                    }
                }
            };
            tokio::join!(
                core.clone().events(),
                core.clone().watch_agents(),
                task_events,
                orchestration_events,
                link_events
            );
        }));
        self.subscriptions.lock().unwrap().push(task.abort_handle());
    }

    async fn commands(self: Arc<Self>, mut commands: CommandReceiver) {
        // The content search in flight: a newer one cancels it.
        let mut search: Option<tokio::task::AbortHandle> = None;
        while let Some(command) = commands.recv().await {
            let core = self.clone();
            match command {
                Command::Search { generation, query } => {
                    if let Some(stale) = search.take() {
                        stale.abort();
                    }
                    let connection = self.connection.lock().unwrap().clone();
                    let task = tokio::spawn(
                        connection.scope(async move { core.search(generation, query).await }),
                    );
                    search = Some(task.abort_handle());
                }
                Command::CompleteDirectory { prefix } => {
                    let connection = self.connection.lock().unwrap().clone();
                    let _ = self.completions.send(Some((connection, prefix)));
                }
                // In this loop, not a task: edits and session-computer bindings apply in order.
                Command::Edit(edit) => self.edit(edit),
                Command::BindSessionComputer { computer, asid } => {
                    self.bind_session_computer(&computer, asid);
                }
                Command::CheckpointForUpdateRestart => {
                    let store = self.config.clone();
                    let saved = tokio::task::spawn_blocking(move || store.flush_checked())
                        .await
                        .is_ok_and(|r| r.is_ok());
                    self.inbox.push(Update::Ui(
                        super::inbox::UiAction::DesktopRestartCheckpoint(saved),
                    ));
                }
                Command::SwitchComputer(target) => {
                    if let Some(stale) = search.take() {
                        stale.abort();
                    }
                    self.clone().switch_computer(target).await;
                }
                command => {
                    let connection = self.connection.lock().unwrap().clone();
                    tokio::spawn(connection.scope(async move { core.run(command).await }));
                }
            }
        }
        tracing::debug!("the UI closed its command channel");
    }

    /// One content search; a first page waits out the typing first.
    async fn search(&self, generation: u64, query: crate::hub::SearchQuery) {
        if !self.connected.load(Ordering::Acquire) {
            self.inbox.push(Update::Search {
                generation,
                outcome: SearchOutcome::Failed,
            });
            return;
        }
        if query.cursor.is_none() {
            tokio::time::sleep(SEARCH_DEBOUNCE).await;
        }
        let outcome = match self.hub.search(&query).await {
            Ok(page) => SearchOutcome::Page(page),
            Err(HubError::Agent(AgentError::Unsupported(_))) => SearchOutcome::Unsupported,
            Err(err) => {
                tracing::debug!(%err, "content search failed");
                SearchOutcome::Failed
            }
        };
        self.inbox.push(Update::Search {
            generation,
            outcome,
        });
    }

    async fn run(self: Arc<Self>, command: Command) {
        if let Command::BindSessionComputer { computer, asid } = command {
            self.bind_session_computer(&computer, asid);
            return;
        }
        if let Some(target) = self.target_computer_for(&command) {
            let current_origin = crate::hub::connection_origin().map(|(c, _)| c);
            let primary = self.connection.lock().unwrap().computer.clone();
            let effective = current_origin.as_deref().unwrap_or(primary.as_str());
            if target != effective {
                match self.ensure_secondary_context(&target).await {
                    Some(ctx) => {
                        Box::pin(ctx.scope(self.run_in_context(command))).await;
                    }
                    None => {
                        self.fail_secondary_command(&target, command).await;
                    }
                }
                return;
            }
        }
        self.run_in_context(command).await;
    }

    async fn run_in_context(self: Arc<Self>, command: Command) {
        let primary_computer = self.connection.lock().unwrap().computer.clone();
        let on_secondary = crate::hub::connection_origin()
            .is_some_and(|(computer, _)| computer != primary_computer);
        if !on_secondary
            && !self.connected.load(Ordering::Acquire)
            && !matches!(
                command,
                Command::SwitchComputer(_)
                    | Command::RefreshFleetSessions(_)
                    | Command::PairComputerRequest { .. }
                    | Command::PairComputerClaim { .. }
                    | Command::PairComputerToken { .. }
                    | Command::Voice(_)
                    | Command::ThemeRefresh
                    | Command::ThemeInstall(_)
                    | Command::ThemeRemove(_)
                    | Command::ThemeApply(..)
                    | Command::ThemeImportFile(_)
                    | Command::ThemeImportUrl(_)
                    | Command::UnpairComputer { .. }
                    | Command::RevokeLocalPairing(_)
                    | Command::ReadLocalInvite(_)
                    | Command::InstallDesktopUpdate(_)
                    | Command::CheckDesktopUpdate
                    | Command::CheckDesktopUpdateFresh
                    | Command::RefreshLocalPairings
                    | Command::RefreshLocalGatewayControl
                    | Command::RunLocalGatewayControl(_)
                    | Command::ScanStorage
                    | Command::ClearStorage
                    | Command::GatewayStorage { .. }
                    | Command::PluginPackage(..)
                    | Command::ProbeRuntimes
                    | Command::InstallManagedRuntime(_)
                    | Command::OpenUserConfig
                    | Command::ReloadUserConfig
                    | Command::InspectRemoteComputer { .. }
                    | Command::UpdateRemoteGateway { .. }
                    | Command::RestartRemoteGateway { .. }
                    | Command::RenameRemoteGateway { .. }
                    | Command::SetRemoteAcceptDelegations { .. }
                    | Command::RevokeRemoteDevice { .. }
                    | Command::MintRemotePairingCode { .. }
            )
        {
            self.answer_unsent_orchestration(&command);
            if let Command::OpenSession(asid) | Command::OpenTile(asid) = &command {
                self.inbox.push(Update::SessionOpenFailed {
                    asid: asid.0.clone(),
                    message: "Computer connection failed. Select the computer again to reconnect."
                        .into(),
                });
            }
            if let Command::Compose(ComposeCommand::Submit { token, .. }) = command {
                self.inbox
                    .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                        token,
                        ok: false,
                    })));
            } else if let Command::Compose(ComposeCommand::Stage { id, .. }) = command {
                self.inbox
                    .push(Update::Composer(Box::new(ComposerUpdate::Staged {
                        id,
                        result: Err("Computer is not connected".into()),
                    })));
            }
            if let Command::CheckGatewayUpdate = &command {
                self.inbox.push(Update::GatewayUpdate(
                    crate::platform::update::GatewayStatus::Failed(
                        "Computer is not connected".into(),
                    ),
                ));
            }
            if let Command::InstallGatewayUpdate { version, channel } = &command {
                self.inbox.push(Update::GatewayUpdate(
                    crate::platform::update::GatewayStatus::InstallFailed {
                        version: version.clone(),
                        channel: channel.clone(),
                        error: "Computer is not connected".into(),
                    },
                ));
            }
            if let Command::VcsAgentCommit { asid, push, .. } = &command {
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: if *push {
                        "commit_push".into()
                    } else {
                        "commit".into()
                    },
                    result: Err("Computer is not connected".into()),
                });
            }
            return;
        }
        match command {
            Command::Refresh => self.refresh().await,
            Command::CheckConnection => self.check_connection(),
            Command::RefreshFleetSessions(target) => {
                self.fleet
                    .refresh_sessions(target.as_deref(), self.inbox.clone());
            }
            Command::SwitchComputer(target) => self.switch_computer(target).await,
            Command::PairComputerRequest {
                attempt,
                server_id,
                url,
            } => {
                let result = async {
                    let offer =
                        crate::platform::pairing::request_app_pairing(&url, "Muqun Desktop")
                            .await?;
                    crate::platform::pairing::validate_identity(&server_id, &offer.server_id)?;
                    anyhow::Ok(offer)
                }
                .await
                .map_err(|e| e.to_string());
                self.inbox.push(Update::ComputerPairingRequested {
                    attempt,
                    url,
                    result,
                });
            }
            Command::PairComputerClaim {
                attempt,
                server_id,
                url,
                request_id,
                code,
                transport_required,
            } => {
                let result = async {
                    let claimed = crate::platform::pairing::claim_app_pairing(
                        &url,
                        &request_id,
                        &code,
                        transport_required,
                    )
                    .await?;
                    crate::platform::pairing::validate_identity(&server_id, &claimed.server_id)?;
                    anyhow::Ok(claimed)
                }
                .await
                .map_err(|e| e.to_string());
                self.inbox.push(Update::ComputerPairingOutcome {
                    attempt,
                    url,
                    result,
                });
            }
            Command::PairComputerToken {
                attempt,
                server_id,
                url,
                token,
            } => {
                let result = async {
                    let verified = crate::platform::pairing::verify_token(&url, &token).await?;
                    crate::platform::pairing::validate_identity(&server_id, &verified.server_id)?;
                    anyhow::Ok(verified)
                }
                .await
                .map_err(|e| e.to_string());
                self.inbox.push(Update::ComputerPairingOutcome {
                    attempt,
                    url,
                    result,
                });
            }
            Command::OpenSession(asid) => {
                let current_comp = crate::hub::connection_origin()
                    .map(|(c, _)| c)
                    .unwrap_or_else(|| self.connection.lock().unwrap().computer.clone());
                self.clear_active_except(&current_comp);
                *self.state().active.lock().unwrap() = Some(asid.clone());
                self.open(&asid).await;
            }
            Command::ReadDetail(asid) => {
                let mut read = match self.hub.peek(&asid).await {
                    Ok(Some(snapshot)) => Ok(snapshot),
                    _ => self.hub.snapshot(&asid).await,
                };
                if let Ok(ref mut snapshot) = read {
                    self.ready_rows(&mut snapshot.timeline);
                }
                self.inbox.push(Update::Detail {
                    asid: asid.0,
                    result: read.map(Box::new).map_err(|err| err.to_string()),
                });
            }
            Command::ReadRemoteFile {
                asid,
                computer,
                path,
            } => {
                let result = self
                    .hub
                    .read_file(&asid, &path)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::RemoteFileLoaded {
                    computer,
                    path,
                    result,
                });
            }
            Command::LocateFile {
                attempt,
                path,
                computers,
            } => {
                // Every computer at once, each within its own short wait: one
                // that is asleep never holds up the others' answers.
                for computer in computers {
                    let hub = self.remote_gateway_for(&computer);
                    let peer_proxy: Arc<dyn crate::hub::SessionHub> = self.hub.clone();
                    let (inbox, path) = (self.inbox.clone(), path.clone());
                    tokio::spawn(async move {
                        let probe = match hub {
                            Ok(hub) => tokio::time::timeout(
                                FILE_PROBE_TIMEOUT,
                                hub.probe_file(&computer, &path),
                            )
                            .await
                            .unwrap_or(crate::hub::FileProbe::Unreachable),
                            Err(_) => tokio::time::timeout(FILE_PROBE_TIMEOUT, async {
                                match peer_proxy.present_peer_file(&computer, &path).await {
                                    Ok(asset) => crate::hub::FileProbe::Found {
                                        name: asset.name,
                                        size: asset.size,
                                    },
                                    Err(probe) => probe,
                                }
                            })
                            .await
                            .unwrap_or(crate::hub::FileProbe::Unreachable),
                        };
                        inbox.push(Update::FileProbed {
                            attempt,
                            computer,
                            probe,
                        });
                    });
                }
            }
            Command::LoadComputerPicture(key) => {
                let hubs: Vec<_> = key
                    .computers
                    .iter()
                    .map(|c| (c.clone(), self.remote_gateway_for(c).ok()))
                    .collect();
                let peer_proxy: Arc<dyn crate::hub::SessionHub> = self.hub.clone();
                let inbox = self.inbox.clone();
                tokio::spawn(async move {
                    let picture = load_computer_picture(&key.path, hubs, peer_proxy).await;
                    inbox.push(Update::ComputerPicture { key, picture });
                });
            }
            Command::ReadComputerFile { computer, path } => {
                let result = match self.remote_gateway_for(&computer) {
                    Ok(hub) => hub.read_presented_file(&computer, &path).await,
                    Err(_) => match self.hub.present_peer_file(&computer, &path).await {
                        Ok(asset) => match self
                            .hub
                            .peer_asset_bytes_within(&computer, &asset.id, None)
                            .await
                        {
                            Ok(bytes) => Ok(crate::hub::RemoteFile {
                                name: asset.name,
                                mime: asset.mime,
                                size: asset.size,
                                bytes,
                            }),
                            Err(err) => Err(err),
                        },
                        Err(err) => Err(err),
                    },
                };
                self.inbox.push(Update::ComputerFileLoaded {
                    computer,
                    path,
                    result,
                });
            }
            Command::LoadAccountLimits { agent, refresh } => {
                let limits = match self.hub.account_limits(&agent, refresh).await {
                    Ok(limits) => Some(limits),
                    Err(err) => {
                        tracing::debug!(%agent, %err, "account limits unavailable");
                        None
                    }
                };
                self.inbox.push(Update::AccountLimits { agent, limits });
            }
            Command::OpenTile(asid) => {
                {
                    let state = self.state();
                    let mut watched = state.watched.lock().unwrap();
                    if !watched.contains(&asid) {
                        watched.push(asid.clone());
                    }
                }
                self.open(&asid).await;
            }
            Command::FocusSession(asid) => {
                let current_comp = crate::hub::connection_origin()
                    .map(|(c, _)| c)
                    .unwrap_or_else(|| self.connection.lock().unwrap().computer.clone());
                self.clear_active_except(&current_comp);
                *self.state().active.lock().unwrap() = Some(asid.clone());
                self.watch_viewed(&asid);
                crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
            }
            Command::WatchSessions(asids) => {
                let primary_computer = self.connection.lock().unwrap().computer.clone();
                let mut by_computer: HashMap<String, Vec<AgentSessionId>> = HashMap::new();
                for asid in asids {
                    let comp = self
                        .session_computer(&asid)
                        .unwrap_or_else(|| primary_computer.clone());
                    by_computer.entry(comp).or_default().push(asid);
                }
                let primary_watched = by_computer.remove(&primary_computer).unwrap_or_default();
                *self.state.lock().unwrap().1.watched.lock().unwrap() = primary_watched;
                {
                    let secs = self.secondary_states.lock().unwrap();
                    for (comp, sec) in secs.iter() {
                        if !by_computer.contains_key(comp) {
                            sec.state.watched.lock().unwrap().clear();
                        }
                    }
                }
                for (comp, comp_asids) in by_computer {
                    if let Some(ctx) = self.ensure_secondary_context(&comp).await {
                        if let Some(sec) = self.secondary_states.lock().unwrap().get(&ctx.computer)
                        {
                            *sec.state.watched.lock().unwrap() = comp_asids;
                        }
                    }
                }
            }
            Command::CreateSession { agent, cwd } => match self.hub.create(&agent, &cwd).await {
                Ok(info) => {
                    self.resolve_dirs(info.directory.iter().cloned().collect(), false);
                    self.inbox
                        .push(Update::SessionCreated(Box::new(info), None));
                    self.config.change_targets(SaveTargets::UI_STATE, |config| {
                        config.general.last_agent = Some(agent.clone());
                        if crate::hub::connection_origin()
                            .is_none_or(|(computer, _)| computer == "local")
                        {
                            config.general.last_cwd.insert(agent, cwd);
                        }
                    });
                    self.edited();
                }
                Err(err) => self.fail(err),
            },
            Command::SendPrompt { asid, text } => {
                if let Err(err) = self.hub.prompt(&asid, &text).await {
                    self.fail(err);
                }
            }
            // Taken by the command loop, which cancels a stale one.
            Command::Search { .. } => {}
            Command::Interrupt(asid) => {
                if let Err(err) = self.hub.interrupt(&asid).await {
                    self.fail(err);
                }
            }
            Command::ReplyPermission { asid, id, decision } => {
                if let Err(err) = self.hub.reply_permission(&asid, &id, decision).await {
                    self.fail(err);
                }
            }
            Command::LoadEarlier(asid) => match self.hub.earlier(&asid).await {
                Ok(mut items) => {
                    self.ready_rows(&mut items);
                    let exhausted = items.is_empty();
                    tracing::debug!(asid = %asid.0, rows = items.len(), "older history page");
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items,
                        exhausted,
                    });
                }
                Err(HubError::Agent(AgentError::HistoryCursorLost)) => {
                    // The cursor went with the snapshot it belonged to:
                    // read the session again, then page on from there.
                    // Re-read, never prepare: preparing a terminal-held ACP
                    // session starts another transcript follower (see
                    // `resync`); the hub falls back to the session service
                    // only when the mirror no longer holds the session.
                    tracing::info!(asid = %asid.0, "history cursor lost; reading the session again");
                    match self.hub.snapshot(&asid).await {
                        Ok(snapshot) => self.push_snapshot(snapshot),
                        Err(err) => tracing::debug!(%err, "re-read after a lost cursor failed"),
                    }
                    // Answer the request all the same: the list is waiting on
                    // it, and asks again after a pause.
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items: Vec::new(),
                        exhausted: false,
                    });
                }
                Err(HubError::Agent(AgentError::Unsupported(_))) => {
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items: Vec::new(),
                        exhausted: true,
                    });
                }
                Err(err) => {
                    // Leave the session pageable; the next approach to the
                    // top asks again.
                    tracing::warn!(asid = %asid.0, %err, "older history unavailable");
                    self.inbox.push(Update::Earlier {
                        asid: asid.0,
                        items: Vec::new(),
                        exhausted: false,
                    });
                }
            },
            Command::LoadTimelineGroup { asid, group_id } => {
                let core = self.clone();
                crate::hub::spawn_connected(async move {
                    let result = match core.hub.timeline_group(&asid, &group_id).await {
                        Ok(mut items) => {
                            core.ready_rows(&mut items);
                            Ok(items)
                        }
                        Err(err) => {
                            let message = err.to_string();
                            // A live Pi turn re-keys provisional rows; a click
                            // that raced the re-key names a group that no longer
                            // exists. Refresh the timeline instead of flashing
                            // an error for a group the next snapshot replaces.
                            if message.contains("Timeline group not found") {
                                core.resync(Some(&asid)).await;
                                Ok(Vec::new())
                            } else {
                                Err(message)
                            }
                        }
                    };
                    core.inbox.push(Update::TimelineGroupLoaded {
                        asid: asid.0,
                        group_id,
                        result,
                    });
                });
            }
            Command::OpenDiff { asid, file } => match file {
                Some(path) => {
                    self.inbox
                        .push(Update::Ui(super::inbox::UiAction::OpenDiffFile {
                            asid: asid.0.clone(),
                            path: path.clone(),
                        }));
                    crate::hub::spawn_connected(self.clone().open_diff_file(asid, path));
                }
                None => {
                    self.inbox
                        .push(Update::Ui(super::inbox::UiAction::ToggleDiffPanel));
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            },
            Command::RefreshDiff(asid) => {
                crate::hub::spawn_connected(self.clone().diff(asid));
            }
            Command::StageRevert { asid, message_id } => {
                if let Err(err) = self.hub.stage_revert(&asid, &message_id, true).await {
                    self.fail(err);
                }
            }
            Command::CommitRevert { asid } => {
                if let Err(err) = self.hub.commit_revert(&asid).await {
                    self.fail(err);
                }
            }
            Command::ClearRevert { asid } => {
                if let Err(err) = self.hub.clear_revert(&asid).await {
                    self.fail(err);
                }
            }
            Command::CompactSession { asid } => {
                if let Err(err) = self.hub.compact(&asid, None).await {
                    self.fail(err);
                }
            }
            Command::ReplyForm { asid, id, answers } => {
                if let Err(err) = self.hub.reply_form(&asid, &id, answers).await {
                    self.fail(err);
                }
            }
            Command::LoadProjects { agent } => match self.hub.projects(&agent).await {
                Ok(mut projects) => {
                    if crate::hub::is_local_connection() {
                        mark_missing(&mut projects).await;
                    }
                    self.inbox.push(Update::Projects { agent, projects })
                }
                Err(err) => tracing::debug!(%err, "project list unavailable"),
            },
            Command::Compose(command) => self.compose(command).await,
            command @ (Command::ThemeRefresh
            | Command::ThemeInstall(_)
            | Command::ThemeRemove(_)
            | Command::ThemeApply(..)
            | Command::ThemeImportFile(_)
            | Command::ThemeImportUrl(_)) => {
                crate::theme::service::run(command, self.inbox.clone(), self.config.clone()).await;
            }
            Command::RenameSession { asid, title } => {
                let title = title.trim().to_string();
                if title.is_empty() {
                    return;
                }
                match self.hub.rename(&asid, &title).await {
                    Ok(()) => match self.hub.snapshot(&asid).await {
                        Ok(mut snapshot) => {
                            snapshot.info.title = title;
                            self.inbox
                                .push(Update::event(AgentDomainEvent::SessionUpdated {
                                    asid: asid.clone(),
                                    info: Box::new(snapshot.info),
                                    seq: 0,
                                }));
                        }
                        Err(_) => {
                            // Still refresh lists so the new title shows up.
                            self.refresh().await;
                        }
                    },
                    Err(err) => self.fail(err),
                }
            }
            Command::MoveSession { asid, directory } => {
                match self.hub.move_session(&asid, &directory).await {
                    Ok(info) => {
                        self.resolve_dirs(info.directory.iter().cloned().collect(), false);
                        self.inbox
                            .push(Update::event(AgentDomainEvent::SessionUpdated {
                                asid: asid.clone(),
                                info: Box::new(info),
                                seq: 0,
                            }));
                    }
                    Err(err) => self.fail(err),
                }
            }
            Command::DeleteSession(asid) => match self.hub.delete(&asid).await {
                Ok(()) => {
                    if self
                        .state()
                        .active
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|a| a == &asid)
                    {
                        *self.state().active.lock().unwrap() = None;
                    }
                    self.inbox.push(Update::SessionGone(asid.0));
                }
                Err(err) => {
                    self.fail(err);
                    self.refresh().await;
                }
            },
            Command::ForkSession { asid, message_id } => {
                match self.hub.fork(&asid, message_id.as_deref()).await {
                    Ok(info) => {
                        self.resolve_dirs(info.directory.iter().cloned().collect(), false);
                        self.inbox
                            .push(Update::SessionCreated(Box::new(info), None));
                    }
                    Err(err) => self.fail(err),
                }
            }
            Command::LoadDescendants { asid } => self.descendants(asid).await,
            Command::LoadSavedPermissions { asid } => self.saved_permissions(asid).await,
            Command::ForgetSavedPermission { asid, id } => {
                match self.hub.forget_saved_permission(&asid, &id).await {
                    Ok(()) => self.saved_permissions(asid).await,
                    Err(err) => self.fail(err),
                }
            }
            Command::LoadShells { agent, directory } => {
                self.load_shells(agent, directory).await;
            }
            Command::KillShell {
                agent,
                id,
                directory,
            } => match self.hub.kill_shell(&agent, &id).await {
                Ok(()) => self.load_shells(agent, directory).await,
                Err(err) => self.fail(err),
            },
            Command::BackgroundSession { asid } => {
                if let Err(err) = self.hub.background_session(&asid).await {
                    self.fail(err);
                }
            }
            Command::LoadWorktrees { agent, directory } => {
                self.load_worktrees(agent, directory).await;
            }
            Command::RemoveWorktree {
                agent,
                project,
                worktree,
            } => match self
                .hub
                .remove_worktree(&agent, &project, &worktree, false)
                .await
            {
                Ok(()) => self.load_worktrees(agent, project).await,
                Err(err) => self.fail(err),
            },
            Command::RefreshWorktrees { agent, directory } => {
                match self.hub.refresh_worktrees(&agent, &directory).await {
                    Ok(()) => self.load_worktrees(agent, directory).await,
                    Err(err) => self.fail(err),
                }
            }
            Command::VcsLoadOverview { asid, mode } => {
                self.load_vcs_overview(asid, mode).await;
            }
            Command::VcsStage {
                asid,
                paths,
                all,
                mode,
            } => {
                let res = self
                    .hub
                    .vcs_stage(&asid, &paths, all)
                    .await
                    .map(|()| "Staged changes".to_string())
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "stage".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsUnstage {
                asid,
                paths,
                all,
                mode,
            } => {
                let res = self
                    .hub
                    .vcs_unstage(&asid, &paths, all)
                    .await
                    .map(|()| "Unstaged changes".to_string())
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "unstage".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsDiscard { asid, path, mode } => {
                let res = self
                    .hub
                    .vcs_discard(&asid, &path)
                    .await
                    .map(|()| format!("Discarded {path}"))
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "discard".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsCheckout {
                asid,
                branch,
                pr_number,
                mode,
            } => {
                let res = self
                    .hub
                    .vcs_checkout(&asid, branch.as_deref(), pr_number)
                    .await
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: "checkout".into(),
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsCommit {
                asid,
                message,
                stage_all,
                push,
                mode,
            } => {
                let mut res = self
                    .hub
                    .vcs_commit(&asid, &message, stage_all)
                    .await
                    .map_err(|e| e.to_string());
                if res.is_ok() && push {
                    res = match (res, self.hub.vcs_sync(&asid, "push").await) {
                        (Ok(summary), Ok(_)) => Ok(format!("{summary} · Pushed")),
                        (Ok(summary), Err(err)) => {
                            Err(format!("{summary}, but push failed: {err}"))
                        }
                        (Err(e), _) => Err(e),
                    };
                }
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action: if push {
                        "commit_push".into()
                    } else {
                        "commit".into()
                    },
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsAgentCommit {
                asid,
                agent,
                cwd,
                model,
                stage_all,
                push,
                mode,
                language,
            } => {
                self.vcs_agent_commit(asid, agent, cwd, model, stage_all, push, mode, language)
                    .await;
            }
            Command::VcsSync { asid, action, mode } => {
                let res = self
                    .hub
                    .vcs_sync(&asid, &action)
                    .await
                    .map_err(|e| e.to_string());
                let ok = res.is_ok();
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action,
                    result: res,
                });
                if ok {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
            }
            Command::VcsLoadCommits {
                asid,
                offset,
                limit,
            } => {
                let result = self
                    .hub
                    .vcs_commits(&asid, offset, limit)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::VcsCommitsLoaded {
                    asid: asid.0,
                    append: offset > 0,
                    result,
                });
            }
            Command::VcsLoadPrs {
                asid,
                state,
                author,
                page,
                limit,
                refresh,
            } => {
                let result = self
                    .hub
                    .vcs_prs(&asid, &state, &author, page, limit, refresh)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::VcsPrsLoaded {
                    asid: asid.0,
                    state,
                    author,
                    append: page > 1,
                    result,
                });
            }
            Command::Orchestration {
                computer,
                ticket,
                request,
            } => {
                let target = if matches!(computer.as_str(), "" | "self") {
                    "local"
                } else {
                    computer.as_str()
                };
                let settings = is_settings_request(&request);
                let origin_matches = crate::hub::connection_origin()
                    .is_none_or(|(c, _)| c == target || (c == "local" && target == "self"));
                let result = if !origin_matches {
                    Err(crate::hub::OrchestrationError {
                        uncertain: false,
                        unsupported: false,
                        message: "Computer is still switching; wait for it to connect".into(),
                    })
                } else {
                    self.hub.orchestration(request).await.map_err(|e| {
                        crate::hub::OrchestrationError {
                            uncertain: !matches!(
                                &e,
                                HubError::Agent(
                                    AgentError::InvalidRequest(_)
                                        | AgentError::Unsupported(_)
                                        | AgentError::NotAvailable(_)
                                )
                            ),
                            unsupported: matches!(&e, HubError::Agent(AgentError::Unsupported(_))),
                            message: e.to_string(),
                        }
                    })
                };
                self.inbox.push(if settings {
                    Update::OrchestrationSettingsAnswer {
                        computer,
                        ticket,
                        result,
                    }
                } else {
                    Update::Orchestration {
                        computer,
                        ticket,
                        result,
                    }
                });
            }
            Command::SessionDraft {
                key,
                agent,
                asid,
                write,
                computer,
            } => {
                let written = write.as_ref().map(|w| w.text.clone());
                let result = self
                    .hub
                    .session_draft(agent, asid, write)
                    .await
                    .map_err(|e| e.to_string());
                if let Ok(Some(reply)) = &result {
                    for file in &reply.draft.attachments {
                        if !file.mime.starts_with("image/") {
                            continue;
                        }
                        let Some(path) = super::media::upload_target(&computer, &file.path) else {
                            continue;
                        };
                        if path.is_file() {
                            continue;
                        }
                        let Some(name) = std::path::Path::new(&file.path)
                            .file_name()
                            .and_then(|n| n.to_str())
                        else {
                            continue;
                        };
                        let url = format!("/api/uploads/{name}");
                        let (hub, inbox, slots) = (
                            Arc::clone(&self.hub),
                            Arc::clone(&self.inbox),
                            picture_slots(&computer),
                        );
                        crate::hub::spawn_connected(async move {
                            let _slot = slots.acquire_owned().await;
                            if let Ok(bytes) = hub.media(&url).await {
                                if super::media::write(&path, &bytes) {
                                    inbox.push(Update::MediaReady);
                                }
                            }
                        });
                    }
                }
                self.inbox.push(Update::SessionDraft {
                    key,
                    written,
                    result,
                });
            }
            Command::RefreshTasks => self.refresh_tasks().await,
            Command::LoadAgentSettings => {
                let result = self.hub.agent_settings().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentSettingsLoaded(result));
            }
            Command::SetAgentVisibility { kind, hidden } => {
                let result = self
                    .hub
                    .set_agent_visibility(&kind, hidden)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox
                    .push(Update::AgentSettingWritten { kind, result });
                // What the gateway holds now, whoever changed it last.
                let settings = self.hub.agent_settings().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentSettingsLoaded(settings));
            }
            Command::LoadTerminalAccess { check } => {
                let result = self
                    .hub
                    .terminal_access(check)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::TerminalAccessLoaded(result));
            }
            Command::LoadAgentConfig => {
                let result = self.hub.agent_config().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentConfigLoaded(result));
            }
            Command::SetAgentConfig {
                kind,
                changes,
                revision,
            } => {
                let result = self
                    .hub
                    .set_agent_config(&kind, changes, revision)
                    .await
                    .map_err(|e| e.to_string());
                // What the gateway stores now, whoever changed it last; read
                // before the answer unlocks the controls, so the next change
                // carries the new revision.
                let config = self.hub.agent_config().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentConfigLoaded(config));
                self.inbox.push(Update::AgentConfigWritten { kind, result });
            }
            Command::RecheckAgentSignIn { kind } => {
                let result = self
                    .hub
                    .recheck_agent_sign_in(&kind)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox
                    .push(Update::AgentSettingWritten { kind, result });
                let settings = self.hub.agent_settings().await.map_err(|e| e.to_string());
                self.inbox.push(Update::AgentSettingsLoaded(settings));
                if let Ok(agents) = self.hub.agents().await {
                    self.inbox.push(Update::Agents(agents));
                }
            }
            Command::LoadMcpUpstreams => {
                let result = match self.hub.list_mcp_upstreams().await {
                    Ok(list) => Ok(list),
                    Err(HubError::Agent(AgentError::Unsupported(msg))) => {
                        Err(crate::hub::McpHubError::Unsupported(msg))
                    }
                    Err(err) => Err(crate::hub::McpHubError::Failed(err.to_string())),
                };
                self.inbox.push(Update::McpUpstreamsLoaded { result });
            }
            Command::UpsertMcpUpstream { id, body } => {
                let result = self
                    .hub
                    .upsert_mcp_upstream(&id, body)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamSaved { id, result });
            }
            Command::DeleteMcpUpstream { id } => {
                let result = self
                    .hub
                    .delete_mcp_upstream(&id)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamDeleted { id, result });
            }
            Command::ProbeMcpUpstream { id } => {
                let result = self
                    .hub
                    .probe_mcp_upstream(&id)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamProbed { id, result });
            }
            Command::StartMcpSignIn { id } => {
                let result = self
                    .hub
                    .start_mcp_sign_in(&id)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpSignInStarted { id, result });
            }
            Command::FinishMcpSignIn { id, callback_url } => {
                let result = self
                    .hub
                    .finish_mcp_sign_in(&id, &callback_url)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamProbed { id, result });
            }
            Command::SignOutMcpUpstream { id } => {
                let result = self
                    .hub
                    .sign_out_mcp_upstream(&id)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox.push(Update::McpUpstreamProbed { id, result });
            }
            Command::CallMcpUpstreamTool {
                id,
                tool,
                arguments,
            } => {
                let result = self
                    .hub
                    .call_mcp_upstream_tool(&id, &tool, arguments)
                    .await
                    .map_err(|err| err.to_string());
                self.inbox
                    .push(Update::McpUpstreamToolCalled { id, tool, result });
            }
            Command::UnpairComputer {
                computer,
                request,
                gateway,
            } => {
                let result = match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    crate::hub::RemoteHub::revoke_own_login(gateway),
                )
                .await
                {
                    Ok(outcome) => outcome.map_err(|err| err.to_string()),
                    Err(_) => Err("Gateway timed out".into()),
                };
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::ComputerUnpaired {
                        computer,
                        request,
                        result,
                    },
                ));
            }
            Command::RevokeLocalPairing(id) => {
                let result = crate::platform::paired_devices::revoke(&id)
                    .await
                    .map_err(|e| e.to_string());
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::LocalPairingRevoked { id, result },
                ));
            }
            Command::ReadLocalInvite(id) => {
                let invite = crate::platform::pairing_invite::load().await.ok();
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::LocalInvite(
                        id, invite,
                    )));
            }
            Command::CheckpointForUpdateRestart => {
                unreachable!("handled in the ordered command loop")
            }
            Command::InstallDesktopUpdate(version) => {
                let inbox = self.inbox.clone();
                let target = version.clone();
                let status = tokio::task::spawn_blocking(move || {
                    crate::platform::update::install(version.clone(), |phase| {
                        inbox.push(Update::Ui(super::inbox::UiAction::DesktopUpdate(
                            crate::platform::update::Status::Installing {
                                version: version.clone(),
                                phase: Some(phase),
                            },
                        )));
                    })
                })
                .await
                .unwrap_or(crate::platform::update::Status::InstallFailed(target));
                self.inbox
                    .push(Update::Ui(super::inbox::UiAction::DesktopUpdate(status)));
            }
            Command::CheckDesktopUpdate => {
                let status = crate::platform::update::check().await;
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::DesktopUpdate(
                        status,
                    )));
                if crate::platform::update::should_auto_update_gateway() {
                    let core = self.clone();
                    tokio::spawn(async move {
                        let _ = core.auto_check_and_update_local_gateway(false).await;
                    });
                }
            }
            Command::CheckDesktopUpdateFresh => {
                let status = crate::platform::update::check_fresh().await;
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::DesktopUpdate(
                        status,
                    )));
                if crate::platform::update::should_auto_update_gateway() {
                    let core = self.clone();
                    tokio::spawn(async move {
                        let _ = core.auto_check_and_update_local_gateway(true).await;
                    });
                }
            }
            Command::CheckGatewayUpdate => {
                let is_local = crate::hub::is_local_connection();
                let status = match self.hub.gateway_version().await {
                    Ok(version) => {
                        if is_local {
                            crate::platform::update::check_gateway_for_channel(
                                version,
                                true,
                                crate::platform::update::preferred_gateway_channel(),
                                true,
                                true,
                            )
                            .await
                        } else {
                            crate::platform::update::check_gateway_fresh(version, false).await
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%err, "failed to read Gateway version from /api/meta");
                        crate::platform::update::GatewayStatus::Failed(
                            crate::model::inbox::clean_error_message(&err.to_string()),
                        )
                    }
                };
                self.inbox.push(Update::GatewayUpdate(status));
            }
            Command::InstallGatewayUpdate { version, channel } => {
                if !crate::hub::is_local_connection() {
                    self.inbox.push(Update::GatewayUpdate(
                        crate::platform::update::GatewayStatus::InstallFailed {
                            version,
                            channel,
                            error: "Remote host — update on that computer".into(),
                        },
                    ));
                    return;
                }
                let status = if let Some(status) = self
                    .install_local_gateway_via_hub(version.clone(), channel.clone())
                    .await
                {
                    status
                } else {
                    let target_version = version.clone();
                    let target_channel = channel.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::platform::update::install_gateway(version, channel)
                    })
                    .await
                    .unwrap_or_else(|err| {
                        crate::platform::update::GatewayStatus::InstallFailed {
                            version: target_version,
                            channel: target_channel,
                            error: err.to_string(),
                        }
                    })
                };
                let updated = matches!(
                    status,
                    crate::platform::update::GatewayStatus::Updated { .. }
                );
                self.inbox.push(Update::GatewayUpdate(status));
                if updated {
                    *self.state().refreshed_at.lock().unwrap() = None;
                    self.refresh().await;
                }
            }
            Command::RefreshLocalPairings => {
                let devices = crate::platform::paired_devices::load().await;
                self.inbox
                    .push(Update::Ui(crate::model::inbox::UiAction::LocalPairings(
                        devices,
                    )));
            }
            Command::RefreshLocalGatewayControl => {
                let result =
                    tokio::task::spawn_blocking(muqun_gateway::gateway_control::load_snapshot)
                        .await
                        .map_err(|err| err.to_string())
                        .and_then(|res| res.map_err(|err| err.to_string()));
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::LocalGatewayControl(result),
                ));
            }
            Command::RunLocalGatewayControl(action) => {
                let result = tokio::task::spawn_blocking(move || {
                    muqun_gateway::gateway_control::apply(action)
                })
                .await
                .map_err(|err| err.to_string())
                .and_then(|res| res.map_err(|err| err.to_string()));
                self.inbox.push(Update::Ui(
                    crate::model::inbox::UiAction::LocalGatewayControlApplied(result),
                ));
            }
            Command::InspectRemoteComputer {
                computer_id,
                channel,
                force_check,
            } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .inspect_computer_admin(&computer_id, channel.as_deref(), force_check)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerInspected {
                    computer_id,
                    result,
                });
            }
            Command::UpdateRemoteGateway {
                computer_id,
                channel,
                confirm_busy,
            } => {
                let (result, pre_generation) = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => {
                        let pre_generation = hub.probe_generation().await;
                        let res = hub
                            .update_remote_gateway(channel.as_deref(), confirm_busy)
                            .await
                            .map_err(|err| {
                                crate::model::inbox::clean_error_message(&err.to_string())
                            });
                        (res, pre_generation)
                    }
                    Err(err) => (Err(err), None),
                };
                let accepted_target = match &result {
                    Ok(crate::hub::RemoteGatewayOpResult::Accepted {
                        target_version,
                        operation_id,
                        ..
                    }) => Some(RemoteUpdateTarget {
                        version: target_version.clone(),
                        operation_id: *operation_id,
                    }),
                    _ => None,
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id: computer_id.clone(),
                    action: crate::model::inbox::RemoteComputerActionKind::Update {
                        channel: channel.clone(),
                    },
                    result: result.map(crate::model::inbox::RemoteActionOutcome::GatewayOp),
                });
                if let Some(expected_version) = accepted_target {
                    let epoch = self.bump_remote_poll_epoch(&computer_id);
                    tokio::spawn(self.clone().poll_remote_after_restart(
                        computer_id,
                        channel,
                        pre_generation,
                        Some(expected_version),
                        epoch,
                    ));
                }
            }
            Command::RestartRemoteGateway {
                computer_id,
                confirm_busy,
            } => {
                let (result, pre_generation) = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => {
                        let pre_generation = hub.probe_generation().await;
                        let res = hub
                            .restart_remote_gateway(confirm_busy)
                            .await
                            .map_err(|err| {
                                crate::model::inbox::clean_error_message(&err.to_string())
                            });
                        (res, pre_generation)
                    }
                    Err(err) => (Err(err), None),
                };
                let accepted = matches!(
                    result,
                    Ok(crate::hub::RemoteGatewayOpResult::Accepted { .. })
                );
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id: computer_id.clone(),
                    action: crate::model::inbox::RemoteComputerActionKind::Restart,
                    result: result.map(crate::model::inbox::RemoteActionOutcome::GatewayOp),
                });
                if accepted {
                    let epoch = self.bump_remote_poll_epoch(&computer_id);
                    tokio::spawn(self.clone().poll_remote_after_restart(
                        computer_id,
                        None,
                        pre_generation,
                        None,
                        epoch,
                    ));
                }
            }
            Command::RenameRemoteGateway { computer_id, name } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .rename_remote_gateway(&name)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                if let Ok(updated_name) = &result {
                    let target_id = computer_id.clone();
                    let label = updated_name.clone();
                    self.config.change_targets(SaveTargets::COMPUTERS, |cfg| {
                        cfg.computers.entry(target_id).or_default().name = label;
                    });
                    self.edited();
                }
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::Rename,
                    result: result.map(crate::model::inbox::RemoteActionOutcome::Renamed),
                });
            }
            Command::SetRemoteAcceptDelegations {
                computer_id,
                accept,
            } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .set_remote_accept_delegations(accept)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::SetAcceptDelegations(
                        accept,
                    ),
                    result: result.map(crate::model::inbox::RemoteActionOutcome::AcceptDelegations),
                });
            }
            Command::RevokeRemoteDevice {
                computer_id,
                device_id,
            } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .revoke_remote_device(&device_id)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::RevokeDevice(device_id),
                    result: result.map(crate::model::inbox::RemoteActionOutcome::DeviceRevoked),
                });
            }
            Command::MintRemotePairingCode { computer_id } => {
                let result = match self.remote_gateway_for(&computer_id) {
                    Ok(hub) => hub
                        .mint_remote_pairing_code(None)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string())),
                    Err(err) => Err(err),
                };
                self.inbox.push(Update::RemoteComputerAction {
                    computer_id,
                    action: crate::model::inbox::RemoteComputerActionKind::MintPairingCode,
                    result: result.map(crate::model::inbox::RemoteActionOutcome::PairingCode),
                });
            }
            Command::ScanStorage => {
                if let Ok(report) = tokio::task::spawn_blocking(super::storage::scan).await {
                    self.inbox.push(Update::Storage(report));
                }
            }
            Command::GatewayStorage {
                computer_id,
                clear_cache,
            } => {
                let result = match self.resolve_hub_for_computer(&computer_id).await {
                    Some(hub) => hub.gateway_storage(clear_cache).await.map_err(|error| {
                        crate::model::inbox::clean_error_message(&error.to_string())
                    }),
                    None => Err("Gateway is not connected".into()),
                };
                self.inbox.push(Update::GatewayStorage {
                    computer_id,
                    result,
                });
            }
            Command::ClearStorage => {
                let cleared = tokio::task::spawn_blocking(|| {
                    super::storage::clear_caches();
                    super::storage::scan()
                })
                .await;
                if let Ok(report) = cleared {
                    self.inbox.push(Update::Storage(report));
                }
            }
            Command::Voice(start) => {
                if let Some(control) = start.control.lock().unwrap().take() {
                    super::voice::spawn(
                        start.config.clone(),
                        start.meter.clone(),
                        self.inbox.clone(),
                        control,
                    );
                }
            }
            Command::CreateTask { goal, agent, cwd } => {
                let goal = goal.trim().to_string();
                if goal.is_empty() {
                    return;
                }
                match self
                    .hub
                    .create_task(&goal, agent.as_deref(), cwd.as_deref(), None)
                    .await
                {
                    Ok(task) => {
                        tracing::info!(task = %task.id, state = %task.state, "task delegated");
                        self.refresh_tasks().await;
                    }
                    Err(err) => self.fail(err),
                }
            }
            Command::CancelTask { id } => match self.hub.cancel_task(&id).await {
                Ok(()) => self.refresh_tasks().await,
                Err(err) => self.fail(err),
            },
            Command::CompleteTask { id } => match self.hub.complete_task(&id).await {
                Ok(()) => self.refresh_tasks().await,
                Err(err) => self.fail(err),
            },
            Command::TaskHistory { id } => {
                match tokio::time::timeout(LIST_TIMEOUT, self.hub.task_history(&id)).await {
                    Ok(Ok(steps)) => self.inbox.push(Update::TaskHistory { id, steps }),
                    Ok(Err(err)) => tracing::debug!(task = %id, %err, "task history unavailable"),
                    Err(_) => tracing::debug!(task = %id, "task history timed out"),
                }
            }
            Command::GitCommit {
                cwd,
                message,
                push,
                asid,
            } => {
                if !crate::hub::is_local_connection() {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Git commit failed".into(),
                        detail: Some("Local git actions are unavailable on remote hosts.".into()),
                    }));
                    return;
                }
                let inbox = self.inbox.clone();
                let cwd_clone = cwd.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let path = PathBuf::from(&cwd_clone);
                    match crate::model::git_ops::git_commit(&path, &message) {
                        Ok(summary) => {
                            if push {
                                match crate::model::git_ops::git_push(&path) {
                                    Ok(_) => {
                                        inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                            title: "Committed and pushed".into(),
                                            detail: Some(summary),
                                        }));
                                    }
                                    Err(why) => {
                                        inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                            title: "Committed, but push failed".into(),
                                            detail: Some(why),
                                        }));
                                    }
                                }
                            } else {
                                inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                    title: "Committed changes".into(),
                                    detail: Some(summary),
                                }));
                            }
                        }
                        Err(why) => {
                            inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                title: "Git commit failed".into(),
                                detail: Some(why),
                            }));
                        }
                    }
                })
                .await;
                if let Some(asid) = asid {
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
                let path = PathBuf::from(&cwd);
                let info =
                    tokio::task::spawn_blocking(move || crate::model::compose::branch_info(&path))
                        .await
                        .unwrap_or_default();
                self.inbox.push(Update::Composer(Box::new(
                    super::compose::ComposerUpdate::Branch { cwd, info },
                )));
            }
            Command::GitPush { cwd, asid } => {
                if !crate::hub::is_local_connection() {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Git push failed".into(),
                        detail: Some("Local git actions are unavailable on remote hosts.".into()),
                    }));
                    return;
                }
                let inbox = self.inbox.clone();
                let cwd_clone = cwd.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let path = PathBuf::from(&cwd_clone);
                    match crate::model::git_ops::git_push(&path) {
                        Ok(msg) => {
                            inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                title: "Pushed to remote".into(),
                                detail: (!msg.trim().is_empty()).then_some(msg),
                            }));
                        }
                        Err(why) => {
                            inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                                title: "Git push failed".into(),
                                detail: Some(why),
                            }));
                        }
                    }
                })
                .await;
                if let Some(asid) = asid {
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
                let path = PathBuf::from(&cwd);
                let info =
                    tokio::task::spawn_blocking(move || crate::model::compose::branch_info(&path))
                        .await
                        .unwrap_or_default();
                self.inbox.push(Update::Composer(Box::new(
                    super::compose::ComposerUpdate::Branch { cwd, info },
                )));
            }
            Command::MergeTaskWorktree {
                task_id,
                base_dir,
                branch,
                worktree_dir,
            } => {
                match self
                    .hub
                    .merge_task_worktree(&task_id, &base_dir, &branch, worktree_dir.as_deref())
                    .await
                {
                    Ok(msg) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: format!("Merged branch {branch}"),
                            detail: (!msg.trim().is_empty()).then_some(msg),
                        }));
                        self.refresh_tasks().await;
                    }
                    Err(err) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: format!("Merge failed: {branch}"),
                            detail: Some(err.to_string()),
                        }));
                    }
                }
            }
            Command::CleanTaskWorktree {
                task_id,
                base_dir,
                worktree_dir,
                branch,
            } => {
                match self
                    .hub
                    .clean_task_worktree(
                        &task_id,
                        &base_dir,
                        worktree_dir.as_deref(),
                        branch.as_deref(),
                    )
                    .await
                {
                    Ok(()) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: "Worktree cleaned".into(),
                            detail: Some(format!("Removed task {task_id} worktree")),
                        }));
                        self.refresh_tasks().await;
                    }
                    Err(err) => {
                        self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                            title: "Failed to clean worktree".into(),
                            detail: Some(err.to_string()),
                        }));
                    }
                }
            }
            Command::PluginPackage(request, op, reserved) => {
                let inbox = self.inbox.clone();
                tokio::task::spawn_blocking(move || {
                    use crate::diagnostics::{Attempt, EventKind, Outcome};
                    use crate::plugin::packages::Operation;
                    let (action, source) = match &op {
                        Operation::Install(_) => (EventKind::PluginInstall, "Desktop"),
                        Operation::Update(id) => (EventKind::PluginUpdate, id.as_str()),
                        Operation::Remove(id) => (EventKind::PluginRemove, id.as_str()),
                    };
                    let mut attempt = Attempt::new(action, source, None);
                    let result =
                        crate::plugin::packages::apply_with_progress(op, &reserved, |stage| {
                            inbox.push(Update::PluginPackageProgress(request, stage))
                        });
                    if let Ok(id) = &result {
                        attempt.set_source(id);
                    }
                    let event =
                        attempt.finish(result.as_ref().err().map_or(Outcome::Completed, |err| {
                            err.downcast_ref::<Outcome>()
                                .copied()
                                .unwrap_or(Outcome::PackageFailed)
                        }));
                    inbox.push(Update::PluginPackage(
                        request,
                        event,
                        result.map_err(|err| format!("{err:#}")),
                    ));
                });
            }
            Command::ProbeRuntimes => {
                let inbox = self.inbox.clone();
                tokio::task::spawn_blocking(move || {
                    let statuses = crate::platform::plugin_runtimes();
                    inbox.push(Update::Runtimes(statuses));
                });
            }
            Command::InstallManagedRuntime(kind) => {
                let inbox = self.inbox.clone();
                crate::hub::spawn_connected(async move {
                    let attempt = crate::diagnostics::Attempt::new(
                        crate::diagnostics::EventKind::RuntimeInstall,
                        kind.id(),
                        None,
                    );
                    let result =
                        muqun_gateway::platform::runtimes::install_managed(kind, None, None)
                            .await
                            .map_err(|e| format!("{e:#}"));
                    let event = attempt.finish(if result.is_ok() {
                        crate::diagnostics::Outcome::Completed
                    } else {
                        crate::diagnostics::Outcome::RuntimeInstallFailed
                    });
                    inbox.push(Update::RuntimeInstalled {
                        kind,
                        result,
                        event,
                    });
                    let statuses = crate::platform::plugin_runtimes();
                    inbox.push(Update::Runtimes(statuses));
                });
            }
            Command::WarmAgent {
                agent,
                directory,
                auto_approve,
            } => {
                let hub = self.hub.clone();
                tokio::spawn(async move {
                    let _ = hub
                        .warm_agent(&agent, directory.as_deref(), auto_approve)
                        .await;
                });
            }
            Command::OpenUserConfig => {
                let store = self.config.clone();
                let path = store.user_config_path().to_path_buf();
                let res = tokio::task::spawn_blocking(move || {
                    if !path.exists() && store.user_config_broken().is_none() {
                        let _ = crate::platform::write_private_atomic(
                            &path,
                            crate::config::DEFAULT_USER_CONFIG_TEMPLATE.as_bytes(),
                        );
                    }
                    crate::platform::open_in_editor(&path)
                })
                .await;
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        self.inbox.push(Update::Ui(UiAction::Toast {
                            title: "Could not open config.json".into(),
                            detail: Some(err.to_string()),
                        }));
                    }
                    Err(err) => {
                        self.inbox.push(Update::Ui(UiAction::Toast {
                            title: "Could not open config.json".into(),
                            detail: Some(err.to_string()),
                        }));
                    }
                }
            }
            Command::ReloadUserConfig => {
                let store = self.config.clone();
                if let Ok(Some(action)) =
                    tokio::task::spawn_blocking(move || store.reload_user_config()).await
                {
                    self.inbox.push(Update::Ui(action));
                }
            }
            Command::CompleteDirectory { .. }
            | Command::Edit(_)
            | Command::BindSessionComputer { .. } => {
                unreachable!("handled in the command loop")
            }
        }
    }

    async fn compose(self: Arc<Self>, command: ComposeCommand) {
        if let ComposeCommand::DiscardFile { cwd, path, asid } = command {
            if !crate::hub::is_local_connection() {
                self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                    title: "Could not discard file".into(),
                    detail: Some("Local git actions are unavailable on remote hosts.".into()),
                }));
                return;
            }
            let cwd_path = PathBuf::from(&cwd);
            let target = path.clone();
            let result =
                tokio::task::spawn_blocking(move || compose::discard_file(&cwd_path, &target))
                    .await;
            match result {
                Ok(Ok(())) => {
                    let diff_asid = asid.or_else(|| self.state().active.lock().unwrap().clone());
                    if let Some(asid) = diff_asid {
                        crate::hub::spawn_connected(self.clone().diff(asid));
                    }
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Reverted file changes".into(),
                        detail: Some(path),
                    }));
                }
                Ok(Err(why)) => {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Could not discard file".into(),
                        detail: Some(why),
                    }));
                }
                Err(err) => {
                    self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                        title: "Could not discard file".into(),
                        detail: Some(err.to_string()),
                    }));
                }
            }
            return;
        }
        if let ComposeCommand::Handoff {
            token,
            source,
            target,
            text,
            attachments,
            computer_ids,
            delivery,
        } = command
        {
            match self
                .hub
                .handoff_session(
                    &source,
                    target,
                    &text,
                    &attachments,
                    delivery.as_deref(),
                    &computer_ids,
                )
                .await
            {
                Ok(receipt) => {
                    let target_asid = receipt.target_session.asid.clone();
                    self.resolve_dirs(
                        receipt.target_session.directory.iter().cloned().collect(),
                        false,
                    );
                    *self.state().active.lock().unwrap() = Some(target_asid.clone());
                    self.watch_viewed(&target_asid);
                    if let Ok(mut snap) = self.hub.snapshot(&source).await {
                        self.ready_rows(&mut snap.timeline);
                        self.inbox.push(Update::Snapshot(Box::new(snap)));
                    }
                    self.inbox
                        .push(Update::Composer(Box::new(ComposerUpdate::HandedOff {
                            token,
                            source_asid: source.0,
                            result: Ok(Box::new(receipt)),
                        })));
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.fail(err);
                    self.inbox
                        .push(Update::Composer(Box::new(ComposerUpdate::HandedOff {
                            token,
                            source_asid: source.0,
                            result: Err(msg),
                        })));
                }
            }
            return;
        }
        let ComposeCommand::Submit {
            token,
            target,
            deliver,
            attachments,
            computer_ids,
            delivery,
            auto_approve,
        } = command
        else {
            let resync = match &command {
                ComposeCommand::SwitchModel { asid, .. }
                | ComposeCommand::SwitchMode { asid, .. } => Some(asid.clone()),
                _ => None,
            };
            let checked_out_branch = match &command {
                ComposeCommand::Checkout { branch, .. } => Some(branch.clone()),
                _ => None,
            };
            if let Some(err) = compose::run(command, self.hub.clone(), self.inbox.clone()).await {
                self.fail(err);
                // Roll back the optimistic header after a failed switch.
                if let Some(asid) = resync {
                    self.open(&asid).await;
                }
            } else if let Some(branch) = checked_out_branch {
                if let Some(asid) = self.state().active.lock().unwrap().clone() {
                    crate::hub::spawn_connected(self.clone().diff(asid));
                }
                self.inbox.push(Update::Ui(super::inbox::UiAction::Toast {
                    title: "Switched branch".into(),
                    detail: Some(branch),
                }));
            }
            return;
        };
        let (asid, _created_new) = match target {
            Target::Session(asid) => (asid, false),
            Target::New {
                agent,
                cwd,
                model,
                mode,
                worktree,
            } => {
                let hint = match &deliver {
                    Deliver::Prompt(text) => text.as_str(),
                    Deliver::Command { name, .. } | Deliver::Skill { name, .. } => name.as_str(),
                };
                let cwd = if worktree {
                    if !crate::hub::is_local_connection() {
                        self.fail(HubError::Agent(
                            muqun_gateway::agents::ports::AgentError::Unsupported(
                                "Git worktree creation is only available on this computer.".into(),
                            ),
                        ));
                        self.inbox
                            .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                                token,
                                ok: false,
                            })));
                        return;
                    }
                    match compose::ensure_worktree(&cwd, hint) {
                        Ok(path) => path,
                        Err(err) => {
                            self.fail(err);
                            self.inbox.push(Update::Composer(Box::new(
                                ComposerUpdate::Submitted { token, ok: false },
                            )));
                            return;
                        }
                    }
                } else {
                    cwd
                };
                match self
                    .hub
                    .create_with_options(
                        &agent,
                        &cwd,
                        model.as_ref(),
                        mode.as_deref(),
                        auto_approve,
                    )
                    .await
                {
                    Ok(mut info) => {
                        if info.model.is_none() {
                            info.model = model;
                        }
                        if info.mode.is_none() {
                            info.mode = mode;
                        }
                        let asid = info.asid.clone();
                        *self.state().active.lock().unwrap() = Some(asid.clone());
                        self.watch_viewed(&asid);
                        self.inbox
                            .push(Update::SessionCreated(Box::new(info), Some(token)));
                        // The UI opens the canonical session only if its pending pane is still visible.
                        self.config.change_targets(SaveTargets::UI_STATE, |config| {
                            config.general.last_agent = Some(agent.clone());
                            if crate::hub::connection_origin()
                                .is_none_or(|(computer, _)| computer == "local")
                            {
                                config.general.last_cwd.insert(agent.clone(), cwd);
                            }
                        });
                        self.edited();
                        if auto_approve {
                            self.inbox.push(Update::Composer(Box::new(
                                ComposerUpdate::AutoApprove {
                                    asid: asid.0.clone(),
                                    enabled: Some(true),
                                },
                            )));
                        }
                        (asid, true)
                    }
                    Err(err) => {
                        self.fail(err);
                        self.inbox
                            .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                                token,
                                ok: false,
                            })));
                        return;
                    }
                }
            }
        };
        let result = compose::deliver(
            self.hub.as_ref(),
            &asid,
            &deliver,
            &attachments,
            &computer_ids,
            delivery.as_deref(),
        )
        .await;
        let ok = result.is_ok();
        if let Err(err) = result {
            self.fail(err);
        }
        self.inbox
            .push(Update::Composer(Box::new(ComposerUpdate::Submitted {
                token,
                ok,
            })));
    }

    /// Switch active computer target: reconnect or swap the hub and reload data.
    async fn switch_computer(self: Arc<Self>, target: String) {
        let target = match target.as_str() {
            "" | "self" => "local".to_string(),
            _ => target,
        };
        if target == "all" {
            return;
        }
        if self.connected.load(Ordering::Acquire)
            && self.connection.lock().unwrap().computer == target
        {
            return;
        }
        self.connected.store(false, Ordering::Release);
        for task in self.subscriptions.lock().unwrap().drain(..) {
            task.abort();
        }
        for (_, sec) in self.secondary_states.lock().unwrap().drain() {
            if let Some(handle) = sec.events_task {
                handle.abort();
            }
        }
        self.session_computers.lock().unwrap().clear();
        let generation = self.connection_generation.fetch_add(1, Ordering::AcqRel) + 1;
        *self.connection.lock().unwrap() = self.hub.connection(target.clone(), generation);
        *self.state.lock().unwrap() = (generation, Arc::new(ConnectionState::default()));
        tracing::info!(computer = %target, "switching active computer hub");

        let cfg = self.config.get();
        let maybe_new_hub: Option<Arc<dyn SessionHub>> = if let Some(hub) = self.fleet.hub(&target)
        {
            Some(hub)
        } else if target == "local" || target == "self" {
            if let Some(gw) = crate::hub::discover_local_gateway().await {
                crate::hub::RemoteHub::start_local(gw)
                    .ok()
                    .map(|h| h as Arc<dyn SessionHub>)
            } else {
                // A Gateway that went away keeps its hub, which reconnects.
                self.local_hub.clone()
            }
        } else if let Some(profile) = cfg.computers.get(&target) {
            if let (Some(url), Some(token)) = (&profile.url, &profile.token) {
                if !url.is_empty() && !token.is_empty() {
                    crate::hub::RemoteHub::start(crate::hub::LocalGateway {
                        url: url.clone(),
                        token: token.clone(),
                        device_id: profile.device_id.clone(),
                        transport_key: profile.transport_key.clone(),
                    })
                    .ok()
                    .map(|h| h as Arc<dyn SessionHub>)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(new_hub) = maybe_new_hub {
            if self.fleet.hub(&target).is_none() {
                self.fleet.insert(
                    target.clone(),
                    new_hub.clone(),
                    self.inbox.clone(),
                    &self.config,
                );
            }
            self.hub.switch(new_hub);
            let context = self.hub.connection(target.clone(), generation);
            *self.connection.lock().unwrap() = context.clone();
            self.connected.store(true, Ordering::Release);
            self.start_subscriptions();
            // The barrier covers swapping the backend and subscriptions. Listing
            // agents must not hold queued session opens behind a slow computer.
            tokio::spawn(context.scope(self.refresh()));
        } else if target == "local" {
            // Desktop runs nothing itself: this computer needs its Gateway.
            let context = self.connection.lock().unwrap().clone();
            context
                .scope(async {
                    self.inbox.push(Update::Error(UiError {
                        message: "Muqun Gateway is not running on this computer".into(),
                        detail: Some(
                            crate::platform::gateway_bootstrap::Status::Missing(
                                crate::platform::gateway_bootstrap::Remedy::Instructions,
                            )
                            .message()
                            .into(),
                        ),
                        unreachable: true,
                    }));
                })
                .await;
        } else if target != "all" {
            let context = self.connection.lock().unwrap().clone();
            context
                .scope(async {
                    self.inbox.push(Update::Error(UiError {
                        message: format!("Computer '{target}' is not configured or unpaired"),
                        detail: Some("Check computer connection in Settings".into()),
                        unreachable: true,
                    }));
                })
                .await;
        }
    }

    /// Agents and every attached agent's sessions. Each agent's list is
    /// delivered on its own as it arrives, so a slow one never holds the
    /// others back. Starts are staggered so ten agents listing at once do
    /// not spike the first second of startup.
    async fn refresh(self: Arc<Self>) {
        {
            let state = self.state();
            let mut at = state.refreshed_at.lock().unwrap();
            if at.is_some_and(|t| t.elapsed() < REFRESH_DEDUPE) {
                return;
            }
            *at = Some(std::time::Instant::now());
        }
        crate::hub::spawn_connected(self.clone().refresh_tasks());
        crate::hub::spawn_connected(self.clone().refresh_peers());
        match within(LIST_TIMEOUT, self.hub.agents()).await {
            Ok(agents) => self.inbox.push(Update::Agents(agents)),
            Err(err) => {
                tracing::warn!(%err, "agents list failed during refresh");
                self.inbox.push(Update::Error(UiError {
                    message: format!("Could not reach computer: {err}"),
                    detail: Some("Connection failed or authorization was refused".into()),
                    unreachable: true,
                }));
            }
        }
        let attached = within(LIST_TIMEOUT, self.hub.attached())
            .await
            .unwrap_or_default();
        self.spawn_lists(attached).await;
    }

    /// The delegated task list and the default folder. A gateway without
    /// task routes (or an unreachable one) leaves the list as it was.
    async fn refresh_tasks(self: Arc<Self>) {
        if self.state().tasks_reading.swap(true, Ordering::AcqRel) {
            return;
        }
        self.clone().read_tasks().await;
        self.state().tasks_reading.store(false, Ordering::Release);
    }

    async fn refresh_peers(self: Arc<Self>) {
        if let Ok(peers) = self.hub.list_peers().await {
            self.inbox.push(Update::Composer(Box::new(
                crate::model::compose::ComposerUpdate::Peers { peers },
            )));
        }
    }

    async fn read_tasks(self: Arc<Self>) {
        let list = tokio::time::timeout(LIST_TIMEOUT, self.hub.list_tasks(None, None));
        match list.await {
            Ok(Ok(rows)) => {
                let default_cwd = match self.hub.task_defaults().await {
                    Ok(defaults) => defaults.default_cwd,
                    Err(err) => {
                        tracing::debug!(%err, "task defaults unavailable");
                        None
                    }
                };
                self.inbox.push(Update::Tasks { rows, default_cwd });
            }
            Ok(Err(err)) => {
                tracing::warn!(%err, "task list unavailable");
                self.inbox.push(Update::TasksFailed(err.to_string()));
            }
            Err(_) => {
                tracing::warn!("task list timed out");
                self.inbox.push(Update::TasksFailed("timed out".into()));
            }
        }
    }

    /// The sessions below `asid` for the sub-agent panel. A failure leaves
    /// the panel as it was.
    async fn descendants(self: Arc<Self>, asid: AgentSessionId) {
        match tokio::time::timeout(LIST_TIMEOUT, self.hub.descendants(&asid)).await {
            Ok(Ok(mut sessions)) => {
                sessions.retain(|s| !self.is_ephemeral(&s.asid));
                self.inbox.push(Update::Descendants {
                    asid: asid.0,
                    sessions,
                });
            }
            Ok(Err(err)) => tracing::debug!(asid = %asid.0, %err, "descendants unavailable"),
            Err(_) => tracing::debug!(asid = %asid.0, "descendants timed out"),
        }
    }

    /// Remembered "always allow" decisions for the session's project.
    async fn saved_permissions(self: Arc<Self>, asid: AgentSessionId) {
        match tokio::time::timeout(LIST_TIMEOUT, self.hub.list_saved_permissions(&asid)).await {
            Ok(Ok(items)) => self.inbox.push(Update::SavedPermissions {
                asid: asid.0,
                items,
            }),
            Ok(Err(err)) => {
                tracing::debug!(asid = %asid.0, %err, "saved permissions unavailable")
            }
            Err(_) => tracing::debug!(asid = %asid.0, "saved permissions timed out"),
        }
    }

    async fn load_shells(self: Arc<Self>, agent: String, directory: Option<String>) {
        let state = self.state();
        let seq = state.shells_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let expected_active = state.active.lock().unwrap().clone();
        let items = match tokio::time::timeout(
            LIST_TIMEOUT,
            self.hub.list_shells(&agent, directory.as_deref()),
        )
        .await
        {
            Ok(Ok(items)) => items,
            Ok(Err(err)) => {
                tracing::debug!(%agent, %err, "shells unavailable");
                Vec::new()
            }
            Err(_) => {
                tracing::debug!(%agent, "shells timed out");
                Vec::new()
            }
        };
        if self.connection_is_current()
            && state.shells_seq.load(Ordering::SeqCst) == seq
            && *state.active.lock().unwrap() == expected_active
        {
            self.inbox.push(Update::Shells(items));
        }
    }

    async fn load_worktrees(self: Arc<Self>, agent: String, directory: String) {
        let state = self.state();
        let seq = state.worktrees_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let expected_active = state.active.lock().unwrap().clone();
        let items =
            match tokio::time::timeout(LIST_TIMEOUT, self.hub.list_worktrees(&agent, &directory))
                .await
            {
                Ok(Ok(items)) => items,
                Ok(Err(err)) => {
                    tracing::debug!(%agent, %err, "worktrees unavailable");
                    Vec::new()
                }
                Err(_) => {
                    tracing::debug!(%agent, "worktrees timed out");
                    Vec::new()
                }
            };
        if self.connection_is_current()
            && state.worktrees_seq.load(Ordering::SeqCst) == seq
            && *state.active.lock().unwrap() == expected_active
        {
            self.inbox.push(Update::Worktrees(items));
        }
    }

    async fn load_vcs_overview(&self, asid: AgentSessionId, mode: String) {
        let (overview_res, files_res) = tokio::join!(
            tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_overview(&asid)),
            tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_files(&asid, &mode)),
        );
        if !self.connection_is_current() {
            return;
        }
        let overview = match overview_res {
            Ok(Ok(o)) => Ok(o),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("Git overview timed out".into()),
        };
        let files = match files_res {
            Ok(Ok(f)) => Ok(f),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("Git file list timed out".into()),
        };
        self.inbox.push(Update::VcsOverviewLoaded {
            asid: asid.0,
            overview,
            files,
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn vcs_agent_commit(
        self: Arc<Self>,
        asid: AgentSessionId,
        agent: String,
        cwd: String,
        model: Option<muqun_gateway::agents::ModelRef>,
        stage_all: bool,
        push: bool,
        mode: String,
        language: crate::config::Language,
    ) {
        self.vcs_agent_commit_with_timing(
            asid,
            agent,
            cwd,
            model,
            stage_all,
            push,
            mode,
            language,
            VCS_AGENT_COMMIT_POLL_INTERVAL,
            VCS_AGENT_COMMIT_TIMEOUT,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn vcs_agent_commit_with_timing(
        self: Arc<Self>,
        asid: AgentSessionId,
        agent: String,
        cwd: String,
        model: Option<muqun_gateway::agents::ModelRef>,
        stage_all: bool,
        push: bool,
        mode: String,
        language: crate::config::Language,
        poll_interval: Duration,
        timeout: Duration,
    ) {
        let action = if push { "commit_push" } else { "commit" }.to_string();
        let locale_tag = match language {
            crate::config::Language::ZhCn => "zh-CN",
            crate::config::Language::ZhTw => "zh-TW",
            _ => "en",
        };

        // Fast path (`vcs_ai_commit_v1`): Gateway generates the commit message
        // inside an invisible ephemeral session, deletes it unconditionally on
        // the server, and commits (+ pushes) in one atomic call.
        match self
            .hub
            .vcs_ai_commit(&asid, stage_all, push, Some(locale_tag))
            .await
        {
            Ok(outcome) => {
                let res = match outcome.push_error {
                    Some(err) => Err(format!("{}, but push failed: {err}", outcome.summary)),
                    None if push && outcome.pushed => Ok(format!("{} · Pushed", outcome.summary)),
                    None => Ok(outcome.summary),
                };
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0.clone(),
                    action,
                    result: res,
                });
                if outcome.committed {
                    self.load_vcs_overview(asid.clone(), mode).await;
                    crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                    let commits_res =
                        tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_commits(&asid, 0, 20))
                            .await
                            .map_err(|_| "Git commit history timed out".to_string())
                            .and_then(|r| r.map_err(|e| e.to_string()));
                    self.inbox.push(Update::VcsCommitsLoaded {
                        asid: asid.0,
                        append: false,
                        result: commits_res,
                    });
                }
                return;
            }
            Err(crate::hub::HubError::Agent(
                muqun_gateway::agents::ports::AgentError::Unsupported(_),
            )) => {
                // Legacy Gateway without `vcs_ai_commit_v1`: fall through to client-side flow.
            }
            Err(err) => {
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0,
                    action,
                    result: Err(err.to_string()),
                });
                return;
            }
        }

        // Step A — Gather recent commit subjects, bounded diff context, and
        // session catalog concurrently so context prep adds near-zero latency.
        let dir_opt = (!cwd.is_empty()).then_some(cwd.as_str());
        let (commits_res, diff_res, catalog_res) = tokio::join!(
            tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_commits(&asid, 0, 5)),
            self.gather_commit_diff_context(&asid, &cwd, stage_all),
            tokio::time::timeout(
                VCS_AGENT_COMMIT_CATALOG_TIMEOUT,
                self.hub.catalog(&agent, Some(&asid), dir_opt),
            ),
        );

        let recent_subjects: Vec<String> = match commits_res {
            Ok(Ok(page)) => page
                .items
                .into_iter()
                .map(|c| c.subject.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        let catalog_opt = catalog_res.ok().and_then(Result::ok);

        let diff_context = match diff_res {
            Ok(Some(ctx)) => ctx,
            Ok(None) => {
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0,
                    action,
                    result: Err("No changes to commit".into()),
                });
                return;
            }
            Err(err) => {
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0,
                    action,
                    result: Err(err),
                });
                return;
            }
        };

        // Step B — Generate commit message in an isolated ephemeral session with
        // minimal/low reasoning effort, then delete it immediately.
        let prompt =
            build_commit_message_prompt(&recent_subjects, &diff_context, stage_all, language);
        let create_model = prepare_commit_create_model(model.as_ref(), catalog_opt.as_ref());
        let info = match self
            .hub
            .create_with_options(&agent, Path::new(&cwd), create_model.as_ref(), None, false)
            .await
        {
            Ok(info) => info,
            Err(err) => {
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0,
                    action,
                    result: Err(format!("Failed to start commit message session: {err}")),
                });
                return;
            }
        };
        let temp_asid = info.asid.clone();
        self.mark_ephemeral_active(temp_asid.clone());
        self.inbox.push(Update::SessionGone(temp_asid.0.clone()));

        if let Some(fast_model) = select_fast_commit_effort_model(
            create_model.as_ref().or(info.model.as_ref()),
            catalog_opt.as_ref(),
        ) {
            let _ = self.hub.switch_model(&temp_asid, &fast_model).await;
        }

        let mut events_rx = self.hub.events();
        let generated = self
            .generate_commit_message_in_session(
                &temp_asid,
                &prompt,
                &mut events_rx,
                poll_interval,
                timeout,
            )
            .await;

        let _ = self.hub.delete(&temp_asid).await;
        self.mark_ephemeral_deleted(&temp_asid);
        self.inbox.push(Update::SessionGone(temp_asid.0.clone()));

        let commit_message = match generated {
            Ok(msg) => msg,
            Err(err) => {
                self.inbox.push(Update::VcsActionResult {
                    asid: asid.0,
                    action,
                    result: Err(err),
                });
                return;
            }
        };

        // Step C — Execute deterministic VCS commit (+ optional push) and refresh panel.
        let mut res = self
            .hub
            .vcs_commit(&asid, &commit_message, stage_all)
            .await
            .map_err(|e| e.to_string());
        let committed = res.is_ok();
        if committed && push {
            res = match (res, self.hub.vcs_sync(&asid, "push").await) {
                (Ok(summary), Ok(_)) => Ok(format!("{summary} · Pushed")),
                (Ok(summary), Err(err)) => Err(format!("{summary}, but push failed: {err}")),
                (Err(e), _) => Err(e),
            };
        }
        self.inbox.push(Update::VcsActionResult {
            asid: asid.0.clone(),
            action,
            result: res,
        });
        if committed {
            self.load_vcs_overview(asid.clone(), mode).await;
            crate::hub::spawn_connected(self.clone().diff(asid.clone()));
            let commits_res =
                tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_commits(&asid, 0, 20))
                    .await
                    .map_err(|_| "Git commit history timed out".to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()));
            self.inbox.push(Update::VcsCommitsLoaded {
                asid: asid.0,
                append: false,
                result: commits_res,
            });
        }
    }

    async fn gather_commit_diff_context(
        &self,
        asid: &AgentSessionId,
        cwd: &str,
        stage_all: bool,
    ) -> Result<Option<String>, String> {
        let cwd_path = Path::new(cwd);
        if crate::hub::is_local_connection() && !cwd.is_empty() && cwd_path.is_dir() {
            if let Some(local) = gather_local_git_diff_context(cwd_path, stage_all).await {
                return local;
            }
        }
        self.gather_hub_commit_diff_context(asid, stage_all).await
    }

    async fn gather_hub_commit_diff_context(
        &self,
        asid: &AgentSessionId,
        stage_all: bool,
    ) -> Result<Option<String>, String> {
        let changed = tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_files(asid, "working"))
            .await
            .map_err(|_| "Git file list timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let target_files: Vec<_> = changed
            .files
            .into_iter()
            .filter(|f| stage_all || f.staged)
            .collect();
        if target_files.is_empty() {
            return Ok(None);
        }

        let mut out = String::new();
        out.push_str("Changed files:\n");
        for f in &target_files {
            let tag = if !f.status.is_empty() {
                f.status.as_str()
            } else if f.staged {
                "M"
            } else {
                "?"
            };
            out.push_str(&format!("- [{tag}] {}", f.path));
            if let (Some(a), Some(r)) = (f.added, f.removed) {
                out.push_str(&format!(" (+{a}/-{r})"));
            }
            if f.binary {
                out.push_str(" (binary)");
            }
            out.push('\n');
        }

        out.push_str("\nPatches:\n");
        let non_binary: Vec<_> = target_files.iter().filter(|f| !f.binary).collect();
        let has_high_signal = non_binary.iter().any(|f| !is_low_signal_diff_path(&f.path));
        let patch_targets: Vec<_> = non_binary
            .into_iter()
            .filter(|f| !has_high_signal || !is_low_signal_diff_path(&f.path))
            .take(VCS_AGENT_COMMIT_MAX_PATCH_FILES)
            .collect();
        let patch_results = futures::future::join_all(patch_targets.into_iter().map(|f| {
            tokio::time::timeout(
                Duration::from_secs(4),
                self.hub.vcs_file_patch(asid, &f.path, "working"),
            )
        }))
        .await;
        for res in patch_results {
            if out.chars().count() >= VCS_AGENT_COMMIT_MAX_DIFF_CHARS {
                break;
            }
            if let Ok(Ok(item)) = res {
                if !item.patch.trim().is_empty() {
                    out.push_str(&format!("--- file: {} ---\n", item.path));
                    out.push_str(&item.patch);
                    if !item.patch.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
        }
        Ok(Some(truncate_diff_chars(
            &out,
            VCS_AGENT_COMMIT_MAX_DIFF_CHARS,
        )))
    }

    async fn generate_commit_message_in_session(
        &self,
        temp_asid: &AgentSessionId,
        prompt: &str,
        events_rx: &mut tokio::sync::broadcast::Receiver<AgentDomainEvent>,
        poll_interval: Duration,
        timeout: Duration,
    ) -> Result<String, String> {
        use muqun_gateway::agents::{AgentSessionStatus, PermissionDecision};

        self.hub
            .send(temp_asid, prompt, &[], None)
            .await
            .map_err(|e| format!("Failed to request commit message: {e}"))?;

        let deadline = tokio::time::Instant::now() + timeout;
        let mut saw_active = false;
        let mut idle_empty_polls = 0u8;

        loop {
            match self.hub.snapshot(temp_asid).await {
                Ok(snap) => {
                    for perm in &snap.permissions {
                        let _ = self
                            .hub
                            .reply_permission(temp_asid, &perm.id, PermissionDecision::Deny)
                            .await;
                    }
                    let assistant_text = extract_assistant_commit_text(&snap.timeline);
                    match snap.info.status {
                        AgentSessionStatus::Busy | AgentSessionStatus::Retry => {
                            saw_active = true;
                            idle_empty_polls = 0;
                        }
                        AgentSessionStatus::Idle => {
                            if let Some(raw) = assistant_text {
                                return sanitize_commit_message(&raw);
                            }
                            if snap.info.deleted {
                                return Err("Commit message session ended unexpectedly".into());
                            }
                            if saw_active {
                                idle_empty_polls = idle_empty_polls.saturating_add(1);
                                if idle_empty_polls >= 4 {
                                    return Err(
                                        "Agent finished without returning a commit message".into(),
                                    );
                                }
                            }
                        }
                        AgentSessionStatus::Failed => {
                            if let Some(raw) = assistant_text {
                                if let Ok(msg) = sanitize_commit_message(&raw) {
                                    return Ok(msg);
                                }
                            }
                            let detail = snap
                                .info
                                .error
                                .as_ref()
                                .map(|e| e.message.as_str())
                                .filter(|m| !m.is_empty())
                                .unwrap_or("agent failed");
                            return Err(format!("Commit message generation failed: {detail}"));
                        }
                        AgentSessionStatus::Interrupted => {
                            return Err("Commit message generation was interrupted".into());
                        }
                        AgentSessionStatus::Unknown => {
                            if snap.info.deleted {
                                if let Some(raw) = assistant_text {
                                    return sanitize_commit_message(&raw);
                                }
                                return Err("Commit message session ended unexpectedly".into());
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        asid = %temp_asid.0,
                        %err,
                        "ephemeral commit session snapshot poll failed"
                    );
                }
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err("Timed out waiting for commit message generation".into());
            }
            let sleep_dur = poll_interval.min(deadline.saturating_duration_since(now));
            let timer = tokio::time::sleep(sleep_dur);
            tokio::pin!(timer);
            loop {
                tokio::select! {
                    _ = &mut timer => break,
                    ev = events_rx.recv() => {
                        match ev {
                            Ok(
                                AgentDomainEvent::StatusChanged { asid, .. }
                                | AgentDomainEvent::SessionUpdated { asid, .. }
                                | AgentDomainEvent::PermissionPending { asid, .. }
                            ) if asid == *temp_asid => break,
                            Ok(_) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                timer.await;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Kick off one `list_sessions` per agent, briefly staggered so a cold
    /// attach storm does not spike the first frames.
    async fn spawn_lists(self: &Arc<Self>, agents: Vec<String>) {
        for (i, agent) in agents.into_iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            crate::hub::spawn_connected(self.clone().list_sessions(agent));
        }
    }

    async fn list_sessions(self: Arc<Self>, agent: String) {
        let query = SessionQuery {
            parent_id: Some("null".into()),
            limit: Some(SESSION_LIST_LIMIT),
            ..SessionQuery::default()
        };
        let mut attempt = 0usize;
        loop {
            match tokio::time::timeout(
                SESSION_LIST_TIMEOUT,
                self.hub.sessions(&agent, query.clone()),
            )
            .await
            {
                Ok(Ok(mut sessions)) => {
                    sessions.retain(|s| !self.is_ephemeral(&s.asid));
                    tracing::info!(agent, count = sessions.len(), "sessions listed");
                    let dirs = sessions
                        .iter()
                        .filter_map(|s| s.directory.clone())
                        .collect();
                    self.inbox.push(Update::AgentSessions {
                        agent: agent.clone(),
                        sessions,
                    });
                    // Paint the list first; project catalogues and folder resolve
                    // continue in the background so a slow agent does not stall Home.
                    self.resolve_dirs(dirs, false);
                    let core = self.clone();
                    crate::hub::spawn_connected(async move {
                        core.known_projects(agent).await;
                    });
                    return;
                }
                Ok(Err(err)) => {
                    tracing::warn!(agent, attempt, %err, "session list failed");
                }
                Err(_) => {
                    tracing::warn!(agent, attempt, "session list timed out");
                }
            }
            let Some(&delay) = SESSION_LIST_RETRY_DELAYS.get(attempt) else {
                return;
            };
            attempt += 1;
            tokio::time::sleep(delay).await;
        }
    }

    /// Follow the supervisor as it attaches agents after startup, and
    /// discovery as its cold probes finish (up to a minute each): list each
    /// newly attached agent's sessions, and re-read discovery a few times so
    /// "checking…" rows settle. Never blocks a UI request.
    async fn watch_agents(self: Arc<Self>) {
        let started = tokio::time::Instant::now();
        let mut listed: Vec<String> = Vec::new();
        let mut next_discovery = started;
        while started.elapsed() < WATCH_AGENTS_FOR {
            let attached = self.hub.attached().await.unwrap_or_default();
            let fresh: Vec<String> = attached
                .iter()
                .filter(|a| !listed.contains(a))
                .cloned()
                .collect();
            // A refresh that just started lists these already (boot).
            let refreshing = self
                .state()
                .refreshed_at
                .lock()
                .unwrap()
                .is_some_and(|t| t.elapsed() < REFRESH_DEDUPE);
            if !fresh.is_empty() && !refreshing {
                self.spawn_lists(fresh).await;
            }
            listed = attached;
            if tokio::time::Instant::now() >= next_discovery {
                if let Ok(agents) = self.hub.agents().await {
                    self.inbox.push(Update::Agents(agents));
                }
                next_discovery = tokio::time::Instant::now() + DISCOVERY_POLL;
            }
            tokio::time::sleep(ATTACH_POLL).await;
        }
    }

    /// QA: `MUQUN_QA_SWITCH=<asid>,<asid>,…` opens each session in turn, as
    /// a click on its row would, starting `MUQUN_QA_SWITCH_AFTER` seconds
    /// (default 60) after start and `MUQUN_QA_SWITCH_EVERY` (default 8) apart
    /// -- for measuring a session switch without driving the pointer.
    async fn qa_switch(self: Arc<Self>, list: String) {
        let secs = |var: &str, default: u64| {
            std::env::var(var)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let every = Duration::from_secs(secs("MUQUN_QA_SWITCH_EVERY", 8));
        tokio::time::sleep(Duration::from_secs(secs("MUQUN_QA_SWITCH_AFTER", 60))).await;
        for asid in list.split(',').map(str::trim).filter(|a| !a.is_empty()) {
            tracing::info!(asid, "qa: opening");
            self.inbox
                .push(Update::Ui(super::inbox::UiAction::Open(asid.to_string())));
            tokio::time::sleep(every).await;
        }
    }

    fn fetch_media_urls(&self, urls: Vec<String>) {
        if urls.is_empty() {
            return;
        }
        for url in urls {
            if !self.state().fetching.lock().unwrap().insert(url.clone()) {
                continue;
            }
            let (hub, inbox, fetching) = (
                Arc::clone(&self.hub),
                Arc::clone(&self.inbox),
                Arc::clone(&self.state().fetching),
            );
            let slot_comp = crate::hub::connection_origin()
                .map(|(c, _)| c)
                .unwrap_or_else(|| self.connection.lock().unwrap().computer.clone());
            let slots = picture_slots(&slot_comp);
            crate::hub::spawn_connected(async move {
                let _slot = slots.acquire_owned().await;
                let landed = match hub.media(&url).await {
                    Ok(bytes) => super::media::target(&url)
                        .is_some_and(|path| super::media::write(&path, &bytes)),
                    Err(err) => {
                        tracing::debug!(%url, %err, "timeline picture unavailable");
                        // If a derivative `/preview` fails (e.g. unsupported
                        // codec/APNG or transient derivative error), fall back
                        // to `/original` so the thumbnail still renders.
                        if let Some(prefix) = url.strip_suffix("/preview") {
                            let original = format!("{prefix}/original");
                            match hub.media(&original).await {
                                Ok(bytes) => super::media::target(&original)
                                    .is_some_and(|path| super::media::write(&path, &bytes)),
                                Err(orig_err) => {
                                    tracing::debug!(url = %original, err = %orig_err, "timeline original picture unavailable");
                                    false
                                }
                            }
                        } else {
                            false
                        }
                    }
                };
                fetching.lock().unwrap().remove(&url);
                if landed {
                    inbox.push(Update::MediaReady);
                }
            });
        }
    }

    /// Rows on their way to the UI: slimmed, and any picture only the
    /// gateway holds fetched into the media cache (the UI redraws when it
    /// lands).
    fn ready_rows(&self, items: &mut [muqun_gateway::agents::TimelineItem]) {
        super::compact::slim(items);
        let urls = super::media::missing(items);
        self.fetch_media_urls(urls);
    }

    /// Fetch remote gateway images carried by queued prompts so thumbnails and
    /// full-size previews work across computers.
    fn ready_inbox(&self, items: &[serde_json::Value]) {
        if items.is_empty() {
            return;
        }
        let parsed = super::compose::InboxItem::list(items);
        let remote = !crate::hub::is_local_connection();
        let urls = super::media::missing_inbox(&parsed, remote);
        self.fetch_media_urls(urls);
    }

    /// A session's snapshot to the view, and its waiting prompts to the
    /// composer (the view keeps no inbox).
    fn push_snapshot(&self, snapshot: muqun_gateway::agents::ports::AgentSessionSnapshot) {
        self.push_read(snapshot, false);
    }

    /// [`Self::push_snapshot`]; `refresh` marks the second read of one open
    /// (`Update::SnapshotRefresh`).
    fn push_read(
        &self,
        mut snapshot: muqun_gateway::agents::ports::AgentSessionSnapshot,
        refresh: bool,
    ) {
        if !self.connection_is_current() || self.is_ephemeral(&snapshot.info.asid) {
            return;
        }
        self.ready_rows(&mut snapshot.timeline);
        self.ready_inbox(&snapshot.inbox);
        self.state()
            .last_seq
            .lock()
            .unwrap()
            .insert(snapshot.info.asid.0.clone(), snapshot.seq);
        self.inbox.push(if refresh {
            Update::SnapshotRefresh(Box::new(snapshot))
        } else {
            Update::Snapshot(Box::new(snapshot))
        });
    }

    async fn open(self: &Arc<Self>, asid: &AgentSessionId) {
        let started = std::time::Instant::now();
        let core_vcs = Arc::clone(self);
        let vcs_asid = asid.clone();
        crate::hub::spawn_connected(async move {
            let (overview_res, files_res) = tokio::join!(
                tokio::time::timeout(LIST_TIMEOUT, core_vcs.hub.vcs_overview(&vcs_asid)),
                tokio::time::timeout(LIST_TIMEOUT, core_vcs.hub.vcs_files(&vcs_asid, "working")),
            );
            if !core_vcs.connection_is_current() || !core_vcs.is_open(&vcs_asid) {
                return;
            }
            let Ok(Ok(overview)) = overview_res else {
                return;
            };
            let is_repo = overview.is_repo;
            let has_remote = overview.remote_url.is_some();
            let files = match files_res {
                Ok(Ok(f)) => Ok(f),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("Git file list timed out".into()),
            };
            core_vcs.inbox.push(Update::VcsOverviewLoaded {
                asid: vcs_asid.0.clone(),
                overview: Ok(overview),
                files,
            });
            if is_repo && has_remote {
                if let Ok(Ok(page)) = tokio::time::timeout(
                    LIST_TIMEOUT,
                    core_vcs.hub.vcs_prs(&vcs_asid, "open", "all", 1, 30, false),
                )
                .await
                {
                    if core_vcs.connection_is_current() {
                        core_vcs.inbox.push(Update::VcsPrsLoaded {
                            asid: vcs_asid.0,
                            state: "open".into(),
                            author: "all".into(),
                            append: false,
                            result: Ok(page),
                        });
                    }
                }
            }
        });
        // Warm path: paint retained history now, wake the agent in the
        // background. Cold path still prepares, while the UI already shows
        // the opening placeholder or a desktop-cached timeline.
        match within(PANE_READ_TIMEOUT, self.hub.peek(asid)).await {
            Ok(Some(snapshot)) => {
                if !self.is_open(asid) {
                    return;
                }
                self.resolve_dirs(snapshot.info.directory.iter().cloned().collect(), false);
                self.push_snapshot(snapshot);
                self.watch_viewed(asid);
                tracing::info!(
                    asid = %asid.0,
                    ms = started.elapsed().as_millis() as u64,
                    cached = true,
                    "session open"
                );
                let hub = Arc::clone(&self.hub);
                let wake = asid.clone();
                let core = Arc::clone(self);
                crate::hub::spawn_connected(async move {
                    if let Err(err) = hub.wake(&wake).await {
                        tracing::debug!(asid = %wake.0, %err, "background wake after peek failed");
                    }
                    if core.is_open(&wake) {
                        if let Ok(fresh) = hub.snapshot(&wake).await {
                            if core.is_open(&wake) {
                                core.push_read(fresh, true);
                            }
                        }
                    }
                });
                crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
            }
            Ok(None) => match within(OPEN_TIMEOUT, self.hub.open(asid)).await {
                Ok(snapshot) => {
                    if !self.is_open(asid) {
                        return;
                    }
                    self.resolve_dirs(snapshot.info.directory.iter().cloned().collect(), false);
                    self.push_snapshot(snapshot);
                    self.watch_viewed(asid);
                    tracing::info!(
                        asid = %asid.0,
                        ms = started.elapsed().as_millis() as u64,
                        cached = false,
                        "session open"
                    );
                    crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                    crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
                }
                Err(err) => {
                    if self.is_open(asid) {
                        self.inbox.push(Update::SessionOpenFailed {
                            asid: asid.0.clone(),
                            message: err.to_string(),
                        });
                        self.fail(err);
                    }
                }
            },
            Err(err) => {
                self.inbox.push(Update::SessionOpenFailed {
                    asid: asid.0.clone(),
                    message: err.to_string(),
                });
                self.fail(err);
            }
        }
    }

    /// The session is on screen: the active one or a split tile.
    fn is_open(&self, asid: &AgentSessionId) -> bool {
        if !self.connection_is_current() {
            return false;
        }
        self.state().active.lock().unwrap().as_ref() == Some(asid)
            || self.state().watched.lock().unwrap().contains(asid)
    }

    /// Mark the session read now, and again every [`VIEW_HEARTBEAT`] while it
    /// stays the open one. A newer call ends the heartbeat of an older one.
    fn watch_viewed(self: &Arc<Self>, asid: &AgentSessionId) {
        if !self.connection_is_current() {
            return;
        }
        let beat = self.state().beat.fetch_add(1, Ordering::SeqCst) + 1;
        let core = self.clone();
        let asid = asid.clone();
        crate::hub::spawn_connected(async move {
            loop {
                let open = core.is_open(&asid);
                if !open || core.state().beat.load(Ordering::SeqCst) != beat {
                    return;
                }
                if let Err(err) = core.hub.view(&asid).await {
                    tracing::debug!(asid = %asid.0, %err, "marking the session viewed failed");
                }
                tokio::time::sleep(VIEW_HEARTBEAT).await;
            }
        });
    }

    /// Hand the UI the rows newer than what it has, instead of a whole
    /// snapshot. False when the mirror cannot say (a resync, or an error),
    /// and the snapshot must be read.
    async fn catch_up(&self, asid: &AgentSessionId) -> bool {
        let after = self
            .state()
            .last_seq
            .lock()
            .unwrap()
            .get(&asid.0)
            .copied()
            .unwrap_or(0);
        if after == 0 {
            return false;
        }
        match within(PANE_READ_TIMEOUT, self.hub.timeline_after(asid, after)).await {
            Ok(mut found) if !found.resync => {
                self.ready_rows(&mut found.items);
                if !found.items.is_empty() {
                    self.state()
                        .last_seq
                        .lock()
                        .unwrap()
                        .entry(asid.0.clone())
                        .and_modify(|seq| *seq = (*seq).max(found.latest_seq))
                        .or_insert(found.latest_seq);
                    let mut items = Vec::new();
                    let mut groups = Vec::new();
                    for item in found.items {
                        if matches!(item.part, muqun_gateway::agents::AgentPart::ToolGroup(_)) {
                            groups.push(item);
                        } else {
                            items.push(item);
                        }
                    }
                    self.inbox
                        .push(Update::event(AgentDomainEvent::TimelineUpsert {
                            asid: asid.clone(),
                            items,
                            groups,
                            seq: found.latest_seq,
                        }));
                    true
                } else {
                    found.latest_seq <= after
                }
            }
            Ok(_) => false,
            Err(err) => {
                tracing::debug!(asid = %asid.0, %err, "catch-up failed; reading the snapshot");
                false
            }
        }
    }

    /// Fetch a single changed file's unified git patch on demand so clicking
    /// any file in the Git panel works for every agent (including agents whose
    /// native `vcs_diff` returns empty).
    async fn open_diff_file(self: Arc<Self>, asid: AgentSessionId, path: String) {
        let fetched = match tokio::time::timeout(
            LIST_TIMEOUT,
            self.hub.vcs_file_patch(&asid, &path, "working"),
        )
        .await
        {
            Ok(Ok(item)) if !item.patch.is_empty() => Some(item),
            _ => match tokio::time::timeout(
                LIST_TIMEOUT,
                self.hub.vcs_file_patch(&asid, &path, "branch"),
            )
            .await
            {
                Ok(Ok(item)) if !item.patch.is_empty() => Some(item),
                _ => None,
            },
        };
        if let Some(item) = fetched {
            self.inbox.push(Update::DiffFilePatch {
                asid: asid.0,
                file: super::types::DiffFile {
                    path: item.path,
                    added: item.additions,
                    removed: item.deletions,
                    patch: item.patch,
                },
            });
        } else {
            self.diff(asid).await;
        }
    }

    /// The open session's working-tree change count and patches. Falls back to
    /// agent-independent git (`vcs/files` + `vcs/file`) when the agent's native
    /// `vcs_diff` returns empty or unsupported.
    async fn diff(self: Arc<Self>, asid: AgentSessionId) {
        let mut files = match tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_diff(&asid)).await {
            Ok(Ok(files)) => files,
            Ok(Err(err)) => {
                tracing::debug!(asid = %asid.0, %err, "native vcs_diff unavailable; trying git");
                Vec::new()
            }
            Err(_) => {
                tracing::debug!(asid = %asid.0, "native vcs_diff timed out; trying git");
                Vec::new()
            }
        };

        if files.is_empty() {
            if let Ok(Ok(changed)) =
                tokio::time::timeout(LIST_TIMEOUT, self.hub.vcs_files(&asid, "working")).await
            {
                if !changed.files.is_empty() {
                    let mut assembled = Vec::with_capacity(changed.files.len().min(48));
                    for (idx, f) in changed.files.into_iter().take(48).enumerate() {
                        let patch = if idx < 16 && !f.binary {
                            match tokio::time::timeout(
                                std::time::Duration::from_secs(4),
                                self.hub.vcs_file_patch(&asid, &f.path, "working"),
                            )
                            .await
                            {
                                Ok(Ok(item)) => item.patch,
                                _ => String::new(),
                            }
                        } else {
                            String::new()
                        };
                        assembled.push(muqun_gateway::agents::ports::FileDiffItem {
                            path: f.path,
                            additions: f.added.unwrap_or(0) as usize,
                            deletions: f.removed.unwrap_or(0) as usize,
                            patch,
                        });
                    }
                    files = assembled;
                }
            }
        }

        if !files.is_empty() {
            self.inbox.push(Update::Diff(DiffStat {
                asid: asid.0,
                files: files.len(),
                added: files.iter().map(|f| f.additions).sum(),
                removed: files.iter().map(|f| f.deletions).sum(),
                paths: files
                    .into_iter()
                    .take(48)
                    .map(|f| super::types::DiffFile {
                        path: f.path,
                        added: f.additions,
                        removed: f.deletions,
                        patch: f.patch,
                    })
                    .collect(),
            }));
        }
    }

    /// One agent's own projects, for the sidebar: listed, their folders
    /// checked and resolved like session folders.
    async fn known_projects(self: &Arc<Self>, agent: String) {
        match tokio::time::timeout(LIST_TIMEOUT, self.hub.projects(&agent)).await {
            Ok(Ok(mut projects)) => {
                if crate::hub::is_local_connection() {
                    mark_missing(&mut projects).await;
                }
                let dirs = projects
                    .iter()
                    .filter(|p| !p.missing)
                    .map(|p| p.canonical.clone())
                    .collect();
                self.inbox.push(Update::KnownProjects { agent, projects });
                self.resolve_dirs(dirs, false);
            }
            Ok(Err(err)) => tracing::debug!(agent, %err, "no project list"),
            Err(_) => tracing::debug!(agent, "project list timed out"),
        }
    }

    /// Resolve session folders to their projects (`projects::resolve`) off
    /// the async threads; each folder once unless `again`.
    fn resolve_dirs(self: &Arc<Self>, dirs: Vec<String>, again: bool) {
        if !self.connection_is_current() || !crate::hub::is_local_connection() {
            return;
        }
        let fresh: Vec<String> = {
            let state = self.state();
            let mut resolved = state.resolved.lock().unwrap();
            dirs.into_iter()
                .filter(|d| !d.is_empty())
                .filter(|d| resolved.insert(d.clone()) || again)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        if fresh.is_empty() {
            return;
        }
        let core = self.clone();
        crate::hub::spawn_connected(async move {
            let started = std::time::Instant::now();
            let found = tokio::task::spawn_blocking(move || {
                fresh
                    .into_iter()
                    .map(|dir| {
                        let info = super::projects::resolve(std::path::Path::new(
                            dir.trim_end_matches(['/', '\\']),
                        ));
                        (dir.trim_end_matches(['/', '\\']).to_string(), info)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            match found {
                Ok(found) => {
                    tracing::debug!(
                        count = found.len(),
                        us = started.elapsed().as_micros() as u64,
                        "session folders resolved"
                    );
                    core.inbox.push(Update::Directories(found));
                }
                Err(err) => tracing::warn!("folder resolution failed: {err}"),
            }
        });
    }

    fn fail(&self, err: HubError) {
        tracing::warn!(%err, "hub call failed");
        let (unreachable, detail) = match &err {
            HubError::AgentUnavailable { .. } => (true, None),
            _ => (false, None),
        };
        self.inbox.push(Update::Error(UiError {
            message: err.to_string(),
            detail,
            unreachable,
        }));
    }

    async fn events(self: Arc<Self>) {
        let mut events = self.hub.events();
        loop {
            match events.recv().await {
                Ok(AgentDomainEvent::Resync { asid, reason }) => {
                    if self.is_ephemeral(&asid) {
                        continue;
                    }
                    tracing::info!(asid = %asid.0, %reason, "resync requested");
                    self.resync(Some(&asid)).await;
                }
                Ok(event) => {
                    if self.is_ephemeral(event.asid()) {
                        continue;
                    }
                    let active = self.state().active.lock().unwrap().clone();
                    let watched = self.state().watched.lock().unwrap().clone();
                    match &event {
                        AgentDomainEvent::SessionUpdated { info, .. } => {
                            self.resolve_dirs(info.directory.iter().cloned().collect(), false);
                        }
                        // A turn ended in the open session: its changes moved.
                        AgentDomainEvent::StatusChanged { asid, status, .. }
                            if (active.as_ref() == Some(asid) || watched.contains(asid))
                                && *status == muqun_gateway::agents::AgentSessionStatus::Idle =>
                        {
                            crate::hub::spawn_connected(self.clone().diff(asid.clone()));
                            crate::hub::spawn_connected(self.clone().descendants(asid.clone()));
                            let core = self.clone();
                            let s_asid = asid.clone();
                            crate::hub::spawn_connected(async move {
                                if !core.catch_up(&s_asid).await {
                                    if let Ok(snapshot) = core.hub.snapshot(&s_asid).await {
                                        if core.is_open(&s_asid) {
                                            core.push_snapshot(snapshot);
                                        }
                                    }
                                }
                            });
                        }
                        _ => {}
                    }
                    if wanted(&event, active.as_ref(), &watched) {
                        if event.seq() != 0 {
                            self.state()
                                .last_seq
                                .lock()
                                .unwrap()
                                .entry(event.asid().0.clone())
                                .and_modify(|seq| *seq = (*seq).max(event.seq()))
                                .or_insert(event.seq());
                        }
                        let mut event = event;
                        match &mut event {
                            AgentDomainEvent::TimelineUpsert { items, groups, .. } => {
                                self.ready_rows(items);
                                if !groups.is_empty() {
                                    self.ready_rows(groups);
                                }
                            }
                            AgentDomainEvent::InboxChanged { items, .. } => {
                                self.ready_inbox(items);
                            }
                            _ => {}
                        }
                        self.inbox.push(Update::event(event));
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "event stream lagged; reading the session again");
                    self.resync(None).await;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// Follow the hub's task changes: any of them (or a lag, or a resync)
    /// re-reads the task list, which stays the one source of the rows.
    async fn task_events(self: Arc<Self>, mut events: broadcast::Receiver<TaskHubEvent>) {
        loop {
            match events.recv().await {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => self.refresh_tasks_soon(),
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// Tell the UI what the gateway of this connection offers, at each
    /// connect of its event socket and whenever this subscription starts.
    async fn capability_reports(
        self: Arc<Self>,
        mut reports: tokio::sync::watch::Receiver<Option<crate::hub::CapabilityReport>>,
    ) {
        let computer = crate::hub::connection_origin()
            .map(|(computer, _)| computer)
            .unwrap_or_default();
        loop {
            if let Some(report) = reports.borrow_and_update().clone() {
                self.inbox.push(Update::GatewayCapabilities {
                    computer: computer.clone(),
                    connection: report.connection,
                    capabilities: report.capabilities,
                });
            }
            if reports.changed().await.is_err() {
                return;
            }
        }
    }

    /// Follow the hub's run changes: each changed run goes where a
    /// `GET /api/orchestrations/{id}` answer goes; subscribing, a resync or a
    /// lag asks for the list again.
    async fn orchestration_events(self: Arc<Self>, mut feed: OrchestrationFeed) {
        let computer = crate::hub::connection_origin()
            .map(|(computer, _)| computer)
            .unwrap_or_default();
        let feed_update = |live: bool| Update::OrchestrationFeed {
            computer: computer.clone(),
            live,
        };
        self.inbox.push(feed_update(*feed.live.borrow_and_update()));
        loop {
            match feed.events.recv().await {
                Ok(OrchestrationHubEvent::Updated(view)) => {
                    self.inbox.push(Update::Orchestration {
                        computer: computer.clone(),
                        ticket: 0,
                        result: Ok(*view),
                    })
                }
                Ok(OrchestrationHubEvent::Settings(settings)) => {
                    self.inbox.push(Update::OrchestrationSettings {
                        computer: computer.clone(),
                        settings: *settings,
                    })
                }
                Ok(OrchestrationHubEvent::Bots(change)) => {
                    self.inbox.push(Update::OrchestrationBots {
                        computer: computer.clone(),
                        change: *change,
                    })
                }
                Ok(OrchestrationHubEvent::Resync) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.inbox.push(feed_update(*feed.live.borrow_and_update()))
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// Re-read the task list in the background; a burst of events costs at
    /// most one read in flight and one after it.
    fn refresh_tasks_soon(self: &Arc<Self>) {
        if !self.state().retask.begin() {
            return;
        }
        let core = self.clone();
        crate::hub::spawn_connected(async move {
            loop {
                core.clone().refresh_tasks().await;
                if !core.state().retask.again() {
                    break;
                }
            }
        });
    }

    /// Read the active and watched session(s) again when `asid` is open (or unnamed),
    /// else -- or for an unnamed resync, also -- the lists.
    ///
    /// Re-reading never prepares the session: preparing a terminal-held ACP
    /// session starts another transcript follower, and every follower sends
    /// a resync each time the transcript moves, so answering resyncs with
    /// `open` doubled the followers -- and the reads -- every second the agent
    /// worked. Re-reads are also coalesced: a burst of resyncs costs at most
    /// one read in flight and one after it.
    async fn resync(self: &Arc<Self>, asid: Option<&AgentSessionId>) {
        let named = asid.filter(|x| !x.0.is_empty());
        let active = self.state().active.lock().unwrap().clone();
        let watched = self.state().watched.lock().unwrap().clone();
        let target_asids: Vec<AgentSessionId> = match named {
            Some(target) => {
                if active.as_ref() == Some(target) || watched.contains(target) {
                    vec![target.clone()]
                } else {
                    vec![]
                }
            }
            None => {
                let mut list = Vec::new();
                if let Some(ref a) = active {
                    list.push(a.clone());
                }
                for w in &watched {
                    if !list.contains(w) {
                        list.push(w.clone());
                    }
                }
                list
            }
        };
        let reread = !target_asids.is_empty();
        if reread {
            self.reread_soon(named);
        }
        if named.is_none() || !reread {
            self.relist_soon();
        }
    }

    /// Re-read `named` (`None`: every open session) in the background,
    /// retrying a failed read while the session stays open and the socket
    /// stays up. A burst costs at most one loop.
    fn reread_soon(self: &Arc<Self>, named: Option<&AgentSessionId>) {
        if !self.state().reread.begin(named) {
            return;
        }
        let core = self.clone();
        let mut target = named.cloned();
        crate::hub::spawn_connected(async move {
            loop {
                let mut attempt = 0;
                while !core.reread_open(target.as_ref()).await
                    && core.link_up()
                    && !core
                        .state()
                        .reread
                        .runs
                        .asked_within(reread_delay(attempt))
                        .await
                    && core.link_up()
                {
                    attempt += 1;
                }
                match core.state().reread.again() {
                    Some(next) => target = next,
                    None => break,
                }
            }
        });
    }

    /// Read the agents and every attached agent's sessions again in the
    /// background, retrying while the agents or the attached list fail.
    fn relist_soon(self: &Arc<Self>) {
        if !self.state().relist.begin() {
            return;
        }
        let core = self.clone();
        crate::hub::spawn_connected(async move {
            loop {
                let mut attempt = 0;
                while !core.clone().relist().await && core.link_up() && core.connection_is_current()
                {
                    if core
                        .state()
                        .relist
                        .asked_within(reread_delay(attempt))
                        .await
                    {
                        break;
                    }
                    attempt += 1;
                }
                if !core.state().relist.again() {
                    break;
                }
            }
        });
    }

    /// The window gained focus: probe the socket and re-read the open
    /// sessions; relist only after the link was down or when the last
    /// relist is old.
    fn check_connection(self: &Arc<Self>) {
        let link_was_down = !self.link_up();
        self.hub.kick();
        self.reread_soon(None);
        let stale = self
            .state()
            .relisted_at
            .lock()
            .unwrap()
            .is_none_or(|at| at.elapsed() > RELIST_STALE);
        if link_was_down || stale {
            self.relist_soon();
        }
    }

    /// Re-read `named` when it is open, else every open session. False when
    /// a read failed for a session that is still open.
    async fn reread_open(&self, named: Option<&AgentSessionId>) -> bool {
        let mut targets = Vec::new();
        if let Some(target) = named {
            targets.push(target.clone());
        } else {
            if let Some(a) = self.state().active.lock().unwrap().clone() {
                targets.push(a);
            }
            for w in self.state().watched.lock().unwrap().iter() {
                if !targets.contains(w) {
                    targets.push(w.clone());
                }
            }
        }
        let mut read_all = true;
        for asid in &targets {
            // A timeline delta cannot reconcile status, inbox or approvals.
            // In particular, a restarted Gateway can have no new rows while
            // the Desktop still holds the previous process's Busy state.
            // Explicit resync/focus reads must refresh the complete session;
            // ordinary live timeline events retain their incremental path.
            if !self.is_open(asid) {
                continue;
            }
            match within(PANE_READ_TIMEOUT, self.hub.snapshot(asid)).await {
                Ok(snapshot) => self.push_snapshot(snapshot),
                // Gone from the gateway: reading again cannot bring it back.
                Err(
                    HubError::SessionNotFound(_) | HubError::Agent(AgentError::SessionNotFound(_)),
                ) => {}
                Err(err) => {
                    tracing::debug!(asid = %asid.0, %err, "resync read failed");
                    read_all &= !self.is_open(asid);
                }
            }
        }
        read_all
    }

    /// Whether the hub's event socket is up. While it is down, a failed
    /// re-read waits for the reconnect, which asks for a fresh one.
    fn link_up(&self) -> bool {
        self.hub.link().is_none_or(|link| link.borrow().is_none())
    }

    /// Agents and every attached agent's sessions, finished before it
    /// returns (unlike [`Self::refresh`], which lists in the background).
    /// False when the agents or the attached list could not be read.
    async fn relist(self: Arc<Self>) -> bool {
        let agents = within(LIST_TIMEOUT, self.hub.agents()).await;
        let read = agents.is_ok();
        if let Ok(agents) = agents {
            self.inbox.push(Update::Agents(agents));
        }
        let Ok(attached) = within(LIST_TIMEOUT, self.hub.attached()).await else {
            return false;
        };
        let lists: Vec<_> = attached
            .into_iter()
            .map(|agent| crate::hub::spawn_connected(self.clone().list_sessions(agent)))
            .collect();
        for list in lists {
            let _ = list.await;
        }
        if read {
            *self.state().relisted_at.lock().unwrap() = Some(std::time::Instant::now());
        }
        read
    }

    async fn complete_directories(
        self: Arc<Self>,
        mut prefixes: watch::Receiver<Option<(crate::hub::ConnectionContext, String)>>,
    ) {
        while prefixes.changed().await.is_ok() {
            // Debounce: wait until the prefix stops changing.
            loop {
                match tokio::time::timeout(COMPLETION_DEBOUNCE, prefixes.changed()).await {
                    Ok(Ok(())) => continue,
                    Ok(Err(_)) => return,
                    Err(_) => break,
                }
            }
            let Some((connection, prefix)) = prefixes.borrow_and_update().clone() else {
                continue;
            };
            connection
                .scope(async {
                    if !self.connection_is_current() || !self.connected.load(Ordering::Acquire) {
                        return;
                    }
                    if prefix.trim().is_empty() {
                        // Nothing typed: nothing to suggest, and any earlier
                        // suggestions stop being offered.
                        self.inbox.push(Update::Completions {
                            prefix,
                            entries: Vec::new(),
                        });
                        return;
                    }
                    match self.hub.directories(&prefix).await {
                        Ok(found) => {
                            let dirs = found.directories.iter().map(|d| d.path.clone()).collect();
                            self.inbox.push(Update::Completions {
                                prefix,
                                entries: found.directories,
                            });
                            self.resolve_dirs(dirs, false);
                        }
                        Err(err) => tracing::debug!(%err, "directory completion failed"),
                    }
                })
                .await;
        }
    }

    fn edit(&self, edit: ConfigEdit) {
        let changed_login = match &edit {
            ConfigEdit::ComputerToken { computer, .. } | ConfigEdit::ForgetComputer(computer) => {
                Some(computer.clone())
            }
            _ => None,
        };
        self.config.apply_edit(edit);
        if let Some(computer) = changed_login {
            self.bump_remote_poll_epoch(&computer);
            self.fleet.invalidate(&computer);
            if let Some(sec) = self.secondary_states.lock().unwrap().remove(&computer) {
                if let Some(handle) = sec.events_task {
                    handle.abort();
                }
            }
            if self.connection.lock().unwrap().computer == computer {
                self.connected.store(false, Ordering::Release);
            }
        }
        self.edited();
    }

    fn edited(&self) {
        self.edits.send_modify(|n| *n += 1);
    }

    fn remote_gateway_for(&self, computer_id: &str) -> Result<Arc<crate::hub::RemoteHub>, String> {
        let trimmed = computer_id.trim();
        if matches!(trimmed, "" | "local" | "self" | "all") {
            return Err("Select a paired remote computer".into());
        }
        let cfg = self.config.get();
        let profile = cfg
            .computers
            .get(trimmed)
            .ok_or_else(|| format!("Computer '{trimmed}' is not configured"))?;
        let url = profile
            .url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("Computer '{trimmed}' has no Gateway URL"))?;
        let token = profile
            .token
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("Computer '{trimmed}' has no pairing credential"))?;
        crate::hub::RemoteHub::for_gateway(crate::hub::LocalGateway {
            url: url.to_owned(),
            token: token.to_owned(),
            device_id: profile.device_id.clone(),
            transport_key: profile.transport_key.clone(),
        })
        .map_err(|err| err.to_string())
    }

    fn bump_remote_poll_epoch(&self, computer_id: &str) -> u64 {
        let mut epochs = self.remote_poll_epochs.lock().unwrap();
        let next = epochs.get(computer_id).copied().unwrap_or(0) + 1;
        epochs.insert(computer_id.to_owned(), next);
        next
    }

    fn current_remote_poll_epoch(&self, computer_id: &str) -> u64 {
        self.remote_poll_epochs
            .lock()
            .unwrap()
            .get(computer_id)
            .copied()
            .unwrap_or(0)
    }

    async fn poll_remote_after_restart(
        self: Arc<Self>,
        computer_id: String,
        channel: Option<String>,
        pre_generation: Option<String>,
        expected_version: Option<RemoteUpdateTarget>,
        epoch: u64,
    ) {
        const REMOTE_UPDATE_POLL_DELAYS: [Duration; 120] = [Duration::from_secs(3); 120];
        const REMOTE_RESTART_POLL_DELAYS: [Duration; 9] = [
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(3),
            Duration::from_secs(4),
            Duration::from_secs(4),
            Duration::from_secs(4),
            Duration::from_secs(5),
            Duration::from_secs(5),
        ];
        let delays: &[Duration] = if expected_version.is_some() {
            &REMOTE_UPDATE_POLL_DELAYS
        } else {
            &REMOTE_RESTART_POLL_DELAYS
        };
        self.poll_remote_after_restart_with_delays(
            computer_id,
            channel,
            pre_generation,
            expected_version,
            epoch,
            delays,
        )
        .await;
    }

    async fn poll_remote_after_restart_with_delays(
        &self,
        computer_id: String,
        channel: Option<String>,
        pre_generation: Option<String>,
        expected_version: Option<RemoteUpdateTarget>,
        epoch: u64,
        delays: &[Duration],
    ) {
        let mut saw_disconnect = false;
        for (idx, delay) in delays.iter().enumerate() {
            tokio::time::sleep(*delay).await;
            if self.current_remote_poll_epoch(&computer_id) != epoch
                || !self.config.get().computers.contains_key(&computer_id)
            {
                return;
            }
            let result = match self.remote_gateway_for(&computer_id) {
                Ok(hub) => {
                    if let Some(id) = expected_version.as_ref().and_then(|t| t.operation_id) {
                        if let Ok(Some(progress)) = hub.gateway_update_progress(id).await {
                            if progress.phase
                                == muqun_gateway::platform::update_progress::Phase::Failed
                            {
                                self.inbox.push(Update::RemoteComputerInspected {
                                    computer_id,
                                    result: Err("Gateway update failed; check gateway.log".into()),
                                });
                                return;
                            }
                            self.inbox.push(Update::RemoteGatewayProgress {
                                computer_id: computer_id.clone(),
                                progress,
                            });
                        }
                    }
                    hub.inspect_computer_admin(&computer_id, channel.as_deref(), true)
                        .await
                        .map_err(|err| crate::model::inbox::clean_error_message(&err.to_string()))
                }
                Err(err) => Err(err),
            };
            let last = idx + 1 >= delays.len();
            match result {
                Ok(insp) => {
                    let transitioned = match (&pre_generation, &insp.generation) {
                        (Some(pre), Some(cur)) => cur != pre,
                        _ => {
                            if let Some(exp) = expected_version
                                .as_ref()
                                .and_then(|target| target.version.as_ref())
                            {
                                insp.gateway_version.as_deref() == Some(exp.as_str())
                                    || saw_disconnect
                            } else {
                                saw_disconnect || pre_generation.is_none()
                            }
                        }
                    };
                    if transitioned {
                        self.inbox.push(Update::RemoteComputerInspected {
                            computer_id,
                            result: Ok(insp),
                        });
                        return;
                    }
                    if last {
                        self.inbox.push(Update::RemoteComputerInspected {
                            computer_id,
                            result: Err(
                                "Timed out waiting for remote Gateway to restart.".to_owned()
                            ),
                        });
                        return;
                    }
                }
                Err(err) => {
                    saw_disconnect = true;
                    if last {
                        self.inbox.push(Update::RemoteComputerInspected {
                            computer_id,
                            result: Err(err),
                        });
                        return;
                    }
                }
            }
        }
    }

    async fn maintain_local_gateway_update(self: Arc<Self>) {
        // Check immediately on startup (bypassing cache once so a newly updated
        // and restarted Desktop immediately brings its local Gateway up to the
        // matching release channel), then retry after 5 minutes while deferred
        // by active sessions or every 6 hours when idle.
        let mut first = true;
        loop {
            let deferred_busy = self.auto_check_and_update_local_gateway(first).await;
            first = false;
            let wait = if deferred_busy {
                Duration::from_secs(5 * 60)
            } else {
                Duration::from_secs(6 * 60 * 60)
            };
            tokio::time::sleep(wait).await;
        }
    }

    async fn resolve_local_gateway_hub(&self) -> Option<Arc<dyn SessionHub>> {
        if let Some(hub) = self.local_hub.clone() {
            return Some(hub);
        }
        let gw = crate::hub::discover_local_gateway().await?;
        crate::hub::RemoteHub::start_local(gw)
            .ok()
            .map(|hub| hub as Arc<dyn SessionHub>)
    }

    async fn local_hub_has_active_work(&self, hub: &dyn SessionHub) -> bool {
        if let Ok(sessions) = hub
            .sessions("", muqun_gateway::agents::SessionQuery::default())
            .await
        {
            if sessions.iter().any(|s| {
                matches!(
                    s.status,
                    muqun_gateway::agents::AgentSessionStatus::Busy
                        | muqun_gateway::agents::AgentSessionStatus::Retry
                )
            }) {
                return true;
            }
        }
        for state in ["starting", "working"] {
            if let Ok(tasks) = hub.list_tasks(None, Some(state)).await {
                if !tasks.is_empty() {
                    return true;
                }
            }
        }
        false
    }

    /// Check the local Gateway against this Desktop's release channel and
    /// automatically update it when a newer matching release exists and no
    /// active agent turns are running. Returns `true` when an available update
    /// was deferred because the local Gateway is currently busy.
    async fn auto_check_and_update_local_gateway(self: &Arc<Self>, force_refresh: bool) -> bool {
        use crate::platform::update::GatewayStatus;
        use std::sync::atomic::{AtomicBool, Ordering};

        static AUTO_UPDATING_GATEWAY: AtomicBool = AtomicBool::new(false);
        if AUTO_UPDATING_GATEWAY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                AUTO_UPDATING_GATEWAY.store(false, Ordering::Release);
            }
        }
        let _guard = Reset;

        let Some(local_hub) = self.resolve_local_gateway_hub().await else {
            return false;
        };
        let Ok(version) = local_hub.gateway_version().await else {
            return false;
        };
        let channel_target = crate::platform::update::preferred_gateway_channel();
        let status = crate::platform::update::check_gateway_for_channel(
            version,
            true,
            channel_target,
            true,
            force_refresh,
        )
        .await;
        let viewing_local = crate::hub::is_local_connection();
        let GatewayStatus::Available {
            installed,
            latest,
            channel,
            ..
        } = status
        else {
            if viewing_local
                && matches!(
                    status,
                    GatewayStatus::Current { .. } | GatewayStatus::NoRelease { .. }
                )
            {
                self.inbox.push(Update::GatewayUpdate(status));
            }
            return false;
        };

        let available = GatewayStatus::Available {
            installed,
            latest: latest.clone(),
            channel: channel.clone(),
            can_install: true,
        };
        if viewing_local {
            self.inbox.push(Update::GatewayUpdate(available.clone()));
        }

        const LOCAL_UPDATE_POLL_DELAYS: [Duration; 180] = [Duration::from_secs(2); 180];
        let outcome = match self
            .install_local_gateway_on_hub(
                local_hub.as_ref(),
                latest.clone(),
                channel.clone(),
                false,
                &LOCAL_UPDATE_POLL_DELAYS,
            )
            .await
        {
            Some(Ok(final_status)) => final_status,
            Some(Err(())) => {
                // Local Gateway reported active work (`Busy`); retry once idle.
                return true;
            }
            None => {
                if !crate::platform::update::has_gateway_installer() {
                    return false;
                }
                if self.local_hub_has_active_work(local_hub.as_ref()).await {
                    return true;
                }
                if viewing_local {
                    self.inbox
                        .push(Update::GatewayUpdate(GatewayStatus::Installing {
                            version: latest.clone(),
                            progress: None,
                        }));
                }
                let target_version = latest.clone();
                let target_channel = channel.clone();
                tokio::task::spawn_blocking(move || {
                    crate::platform::update::install_gateway(target_version, target_channel)
                })
                .await
                .unwrap_or_else(|err| GatewayStatus::InstallFailed {
                    version: latest,
                    channel,
                    error: err.to_string(),
                })
            }
        };

        match outcome {
            GatewayStatus::Updated { .. } => {
                self.inbox.push(Update::GatewayUpdate(outcome));
                if viewing_local {
                    *self.state().refreshed_at.lock().unwrap() = None;
                    self.clone().refresh().await;
                }
            }
            GatewayStatus::InstallFailed { error, .. } => {
                tracing::warn!(%error, "automatic local Gateway update failed; retaining manual option");
                if viewing_local {
                    self.inbox.push(Update::GatewayUpdate(available));
                }
            }
            other => {
                if viewing_local {
                    self.inbox.push(Update::GatewayUpdate(other));
                }
            }
        }
        false
    }

    async fn install_local_gateway_via_hub(
        &self,
        version: String,
        channel: String,
    ) -> Option<crate::platform::update::GatewayStatus> {
        const LOCAL_UPDATE_POLL_DELAYS: [Duration; 180] = [Duration::from_secs(2); 180];
        self.install_local_gateway_via_hub_with_delays(version, channel, &LOCAL_UPDATE_POLL_DELAYS)
            .await
    }

    async fn install_local_gateway_via_hub_with_delays(
        &self,
        version: String,
        channel: String,
        delays: &[Duration],
    ) -> Option<crate::platform::update::GatewayStatus> {
        match self
            .install_local_gateway_on_hub(self.hub.as_ref(), version, channel, true, delays)
            .await
        {
            Some(Ok(status)) => Some(status),
            Some(Err(())) => None,
            None => None,
        }
    }

    async fn install_local_gateway_on_hub(
        &self,
        hub: &dyn SessionHub,
        version: String,
        channel: String,
        confirm_busy: bool,
        delays: &[Duration],
    ) -> Option<Result<crate::platform::update::GatewayStatus, ()>> {
        use crate::hub::RemoteGatewayOpResult;
        use crate::platform::update::{validate_gateway_install_args, GatewayStatus};

        if let Err(error) = validate_gateway_install_args(&version, &channel) {
            return Some(Ok(GatewayStatus::InstallFailed {
                version,
                channel,
                error,
            }));
        }

        let pre_generation = hub
            .gateway_meta_probe()
            .await
            .ok()
            .flatten()
            .and_then(|(_, generation)| generation);

        let outcome = match hub.trigger_self_update(Some(&channel), confirm_busy).await {
            Ok(Some(outcome)) => outcome,
            Ok(None) => return None,
            Err(err) => {
                tracing::debug!(
                    %err,
                    "local Gateway /api/system/update unreachable; falling back to packaged installer"
                );
                return None;
            }
        };

        match outcome {
            RemoteGatewayOpResult::UpToDate {
                current_version,
                latest_version,
                ..
            } => {
                let resolved = latest_version
                    .or(current_version)
                    .unwrap_or(version)
                    .trim()
                    .trim_start_matches('v')
                    .to_owned();
                Some(Ok(GatewayStatus::Updated { version: resolved }))
            }
            RemoteGatewayOpResult::Busy(conflict) => {
                if !confirm_busy {
                    return Some(Err(()));
                }
                Some(Ok(GatewayStatus::InstallFailed {
                    version,
                    channel,
                    error: conflict.message,
                }))
            }
            RemoteGatewayOpResult::Blocked { reason } => Some(Ok(GatewayStatus::InstallFailed {
                version,
                channel,
                error: reason,
            })),
            RemoteGatewayOpResult::Accepted {
                target_version,
                operation_id,
                ..
            } => {
                let expected = target_version
                    .as_deref()
                    .unwrap_or(&version)
                    .trim()
                    .trim_start_matches('v')
                    .to_owned();
                let expected_parsed = muqun_gateway::ReleaseVersion::parse(&expected).ok();
                let mut saw_disconnect = false;

                for (idx, delay) in delays.iter().enumerate() {
                    tokio::time::sleep(*delay).await;
                    if let Some(id) = operation_id {
                        if let Ok(Some(progress)) = hub.gateway_update_progress(id).await {
                            if progress.phase
                                == muqun_gateway::platform::update_progress::Phase::Failed
                            {
                                return Some(Ok(GatewayStatus::InstallFailed {
                                    version,
                                    channel,
                                    error: "Gateway update failed; check gateway.log".into(),
                                }));
                            }
                            self.inbox
                                .push(Update::GatewayUpdate(GatewayStatus::Installing {
                                    version: expected.clone(),
                                    progress: Some(progress),
                                }));
                        }
                    }
                    match hub.gateway_meta_probe().await {
                        Ok(Some((cur_ver, cur_gen))) => {
                            let cleaned_cur = cur_ver
                                .as_deref()
                                .map(|v| v.trim().trim_start_matches('v'))
                                .filter(|v| !v.is_empty());
                            let version_reached = match (
                                cleaned_cur
                                    .and_then(|v| muqun_gateway::ReleaseVersion::parse(v).ok()),
                                &expected_parsed,
                            ) {
                                (Some(cur), Some(exp)) => cur >= *exp,
                                _ => cleaned_cur == Some(expected.as_str()),
                            };
                            let gen_changed = match (&pre_generation, &cur_gen) {
                                (Some(pre), Some(cur)) => pre != cur,
                                _ => false,
                            };
                            if version_reached
                                && (gen_changed
                                    || pre_generation.is_none()
                                    || saw_disconnect
                                    || idx >= 2)
                            {
                                return Some(Ok(GatewayStatus::Updated {
                                    version: cleaned_cur.unwrap_or(&expected).to_owned(),
                                }));
                            }
                            if gen_changed && !version_reached {
                                return Some(Ok(GatewayStatus::InstallFailed {
                                    version,
                                    channel,
                                    error: format!(
                                        "Gateway restarted on {} instead of {expected}; check gateway.log",
                                        cleaned_cur.unwrap_or("previous version")
                                    ),
                                }));
                            }
                        }
                        Ok(None) | Err(_) => {
                            saw_disconnect = true;
                        }
                    }
                }

                Some(Ok(GatewayStatus::InstallFailed {
                    version,
                    channel,
                    error: "Timed out waiting for local Gateway to restart after update".into(),
                }))
            }
        }
    }

    /// Write the configuration once edits have stood still for
    /// [`SAVE_DEBOUNCE`]: dragging the sidebar or typing in a setting is
    /// many edits and one write.
    async fn save_config(self: Arc<Self>, mut edits: watch::Receiver<u64>) {
        while edits.changed().await.is_ok() {
            loop {
                match tokio::time::timeout(SAVE_DEBOUNCE, edits.changed()).await {
                    Ok(Ok(())) => continue,
                    Ok(Err(_)) => return,
                    Err(_) => break,
                }
            }
            let config = self.config.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || config.flush()).await {
                tracing::warn!("config save task failed: {err}");
            }
        }
    }
}

fn truncate_diff_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.char_indices();
    if let Some((byte_idx, _)) = chars.nth(max_chars) {
        let mut out = s[..byte_idx].to_string();
        out.push_str("\n...[diff truncated]");
        out
    } else {
        s.to_string()
    }
}

async fn run_local_git(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    tokio::time::timeout(VCS_AGENT_COMMIT_GIT_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()
}

fn is_low_signal_diff_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);

    if matches!(
        file_name,
        "cargo.lock"
            | "bun.lock"
            | "bun.lockb"
            | "pnpm-lock.yaml"
            | "package-lock.json"
            | "yarn.lock"
            | "podfile.lock"
            | "composer.lock"
            | "gemfile.lock"
            | "poetry.lock"
            | "uv.lock"
    ) {
        return true;
    }
    if lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".map")
        || lower.ends_with(".snap")
        || lower.ends_with(".pb.go")
        || lower.ends_with(".g.dart")
    {
        return true;
    }
    lower.starts_with("generated/")
        || lower.contains("/generated/")
        || lower.starts_with("__generated__/")
        || lower.contains("/__generated__/")
}

fn strip_catalog_prefix(id: &str) -> &str {
    id.rsplit_once('/').map_or(id, |(_, bare)| bare)
}

fn prepare_commit_create_model(
    model: Option<&muqun_gateway::agents::ModelRef>,
    catalog: Option<&crate::hub::CatalogView>,
) -> Option<muqun_gateway::agents::ModelRef> {
    let m = model?;
    let mut model_id = m.model_id.clone();

    // Cursor encodes effort inside `model_id` brackets (e.g. `foo[effort=high,fast=false]`).
    // Switch to `effort=low` only when the catalog confirms that sibling model is enabled.
    if m.model_id.contains('[') {
        let mut candidate_id = m.model_id.clone();
        for heavy in ["effort=xhigh", "effort=max", "effort=high", "effort=medium"] {
            if candidate_id.contains(heavy) {
                candidate_id = candidate_id.replace(heavy, "effort=low");
                break;
            }
        }
        if candidate_id != m.model_id
            && catalog.is_some_and(|view| {
                view.catalog.models.iter().any(|cm| {
                    cm.enabled
                        && (m.provider_id.is_empty() || cm.provider_id == m.provider_id)
                        && cm.id == candidate_id
                })
            })
        {
            model_id = candidate_id;
        }
    }

    Some(muqun_gateway::agents::ModelRef {
        provider_id: m.provider_id.clone(),
        model_id,
        variant: None,
    })
}

fn select_fast_commit_effort_model(
    base: Option<&muqun_gateway::agents::ModelRef>,
    catalog: Option<&crate::hub::CatalogView>,
) -> Option<muqun_gateway::agents::ModelRef> {
    let base = base?;
    if base.model_id.contains('[') {
        return None;
    }

    if let Some(view) = catalog {
        let find_variants = |target: &muqun_gateway::agents::ModelRef| {
            view.catalog
                .models
                .iter()
                .find(|m| {
                    m.enabled
                        && (target.provider_id.is_empty() || m.provider_id == target.provider_id)
                        && (m.id == target.model_id
                            || strip_catalog_prefix(&m.id)
                                == strip_catalog_prefix(&target.model_id))
                })
                .and_then(|m| m.variants.as_ref())
                .filter(|v| !v.is_empty())
        };

        let variants = find_variants(base).or_else(|| {
            view.catalog
                .defaults
                .model
                .as_ref()
                .filter(|def| base.provider_id.is_empty() || def.provider_id == base.provider_id)
                .and_then(find_variants)
        });

        if let Some(vs) = variants {
            for preferred in ["none", "minimal", "low"] {
                if let Some(found) = vs.iter().find(|v| {
                    v.reasoning_effort
                        .as_deref()
                        .is_some_and(|e| e.eq_ignore_ascii_case(preferred))
                        || v.id.eq_ignore_ascii_case(preferred)
                }) {
                    return Some(muqun_gateway::agents::ModelRef {
                        provider_id: base.provider_id.clone(),
                        model_id: base.model_id.clone(),
                        variant: Some(found.id.clone()),
                    });
                }
            }
            return None;
        }
    }

    Some(muqun_gateway::agents::ModelRef {
        provider_id: base.provider_id.clone(),
        model_id: base.model_id.clone(),
        variant: Some("low".into()),
    })
}

async fn run_local_git_filtered_diff(
    cwd: &Path,
    base_args: &[&str],
    name_only_args: &[&str],
) -> Option<String> {
    let names: Vec<String> = match run_local_git(cwd, name_only_args).await {
        Some(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    let has_high = names.iter().any(|p| !is_low_signal_diff_path(p));
    let low_paths: Vec<String> = if has_high {
        names
            .into_iter()
            .filter(|p| is_low_signal_diff_path(p))
            .collect()
    } else {
        Vec::new()
    };

    if !low_paths.is_empty() && low_paths.len() <= 48 {
        let exclude_specs: Vec<String> =
            low_paths.iter().map(|p| format!(":(exclude){p}")).collect();
        let mut owned_args: Vec<&str> = base_args.to_vec();
        owned_args.push("--");
        owned_args.push(".");
        for spec in &exclude_specs {
            owned_args.push(spec.as_str());
        }
        if let Some(out) = run_local_git(cwd, &owned_args).await {
            if out.status.success() {
                return Some(String::from_utf8_lossy(&out.stdout).into_owned());
            }
        }
    }

    let out = run_local_git(cwd, base_args).await?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Gather bounded local git diff context directly from `cwd`.
/// Returns `None` if local `git` could not run (caller falls back to Hub VCS APIs),
/// `Some(Ok(None))` when there are zero target changes to commit, or `Some(Ok(Some(text)))`.
async fn gather_local_git_diff_context(
    cwd: &Path,
    stage_all: bool,
) -> Option<Result<Option<String>, String>> {
    if !stage_all {
        let stat_out = run_local_git(cwd, &["diff", "--cached", "--stat"]).await?;
        if !stat_out.status.success() {
            return None;
        }
        let stat = String::from_utf8_lossy(&stat_out.stdout);
        let diff = run_local_git_filtered_diff(
            cwd,
            &["diff", "--cached", "--unified=1"],
            &["diff", "--cached", "--name-only"],
        )
        .await?;
        if stat.trim().is_empty() && diff.trim().is_empty() {
            return Some(Ok(None));
        }
        let mut out = String::new();
        if !stat.trim().is_empty() {
            out.push_str("Staged summary:\n");
            out.push_str(&stat);
            if !stat.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        if !diff.trim().is_empty() {
            out.push_str("Staged diff:\n");
            out.push_str(&diff);
        }
        return Some(Ok(Some(truncate_diff_chars(
            &out,
            VCS_AGENT_COMMIT_MAX_DIFF_CHARS,
        ))));
    }

    let status_out = run_local_git(cwd, &["status", "--short"]).await?;
    if !status_out.status.success() {
        return None;
    }
    let status = String::from_utf8_lossy(&status_out.stdout);
    if status.trim().is_empty() {
        return Some(Ok(None));
    }

    let head_stat = run_local_git(cwd, &["diff", "HEAD", "--stat"])
        .await
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let diff_text = match run_local_git_filtered_diff(
        cwd,
        &["diff", "HEAD", "--unified=1"],
        &["diff", "HEAD", "--name-only"],
    )
    .await
    {
        Some(text) => text,
        None => {
            // Unborn HEAD (brand-new repo with 0 commits): combine staged + unstaged diffs.
            let mut combined = String::new();
            if let Some(staged) = run_local_git_filtered_diff(
                cwd,
                &["diff", "--cached", "--unified=1"],
                &["diff", "--cached", "--name-only"],
            )
            .await
            {
                combined.push_str(&staged);
            }
            if let Some(unstaged) =
                run_local_git_filtered_diff(cwd, &["diff", "--unified=1"], &["diff", "--name-only"])
                    .await
            {
                combined.push_str(&unstaged);
            }
            combined
        }
    };

    let mut out = String::new();
    out.push_str("Working tree status:\n");
    out.push_str(&status);
    if !status.ends_with('\n') {
        out.push('\n');
    }
    if !head_stat.trim().is_empty() {
        out.push_str("\nDiff summary:\n");
        out.push_str(&head_stat);
        if !head_stat.ends_with('\n') {
            out.push('\n');
        }
    }
    if !diff_text.trim().is_empty() {
        out.push_str("\nDiff:\n");
        out.push_str(&diff_text);
        if !diff_text.ends_with('\n') {
            out.push('\n');
        }
    }

    if let Some(untracked_out) =
        run_local_git(cwd, &["ls-files", "--others", "--exclude-standard"]).await
    {
        if untracked_out.status.success() {
            let mut untracked_section = String::new();
            let list = String::from_utf8_lossy(&untracked_out.stdout);
            for rel in list
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !is_low_signal_diff_path(l))
                .take(VCS_AGENT_COMMIT_MAX_UNTRACKED_FILES)
            {
                let full = cwd.join(rel);
                if let Ok(bytes) = tokio::fs::read(&full).await {
                    let slice = &bytes[..bytes.len().min(VCS_AGENT_COMMIT_MAX_UNTRACKED_BYTES)];
                    if slice.contains(&0) {
                        continue;
                    }
                    let preview = String::from_utf8_lossy(slice);
                    if !preview.trim().is_empty() {
                        untracked_section
                            .push_str(&format!("--- /dev/null\n+++ b/{rel}\n{preview}"));
                        if !preview.ends_with('\n') {
                            untracked_section.push('\n');
                        }
                        if bytes.len() > VCS_AGENT_COMMIT_MAX_UNTRACKED_BYTES {
                            untracked_section.push_str("...[file preview truncated]\n");
                        }
                    }
                }
            }
            if !untracked_section.is_empty() {
                out.push_str("\nUntracked file previews:\n");
                out.push_str(&untracked_section);
            }
        }
    }

    Some(Ok(Some(truncate_diff_chars(
        &out,
        VCS_AGENT_COMMIT_MAX_DIFF_CHARS,
    ))))
}

fn build_commit_message_prompt(
    recent_subjects: &[String],
    diff_context: &str,
    stage_all: bool,
    language: crate::config::Language,
) -> String {
    let mut prompt = String::new();
    prompt.push_str(
        "Generate a concise, accurate Git commit message for the changes below, matching the style and conventions of the recent commits in this repository.\n\n",
    );
    prompt.push_str(
        "IMPORTANT: Do NOT run any shell commands, do NOT call any tools, do NOT modify any files, and do NOT wrap your response in markdown code fences (```) or quotes. Output ONLY the raw commit message text (a single-line subject <= 72 chars, plus an optional blank line and short bullet body only if multiple distinct changes require it).\n\n",
    );
    if stage_all {
        prompt.push_str("Scope: all current working-tree changes.\n");
    } else {
        prompt.push_str("Scope: staged changes only.\n");
    }
    if !recent_subjects.is_empty() {
        prompt.push_str("\nRecent commits in this repository:\n");
        for subject in recent_subjects {
            prompt.push_str("- ");
            prompt.push_str(subject);
            prompt.push('\n');
        }
    } else {
        let fallback_lang = match language {
            crate::config::Language::ZhCn => "Chinese (Simplified) or English",
            crate::config::Language::ZhTw => "Chinese (Traditional) or English",
            _ => "English",
        };
        prompt.push_str(&format!(
            "\nNo recent commits exist yet; write the message in concise {fallback_lang}.\n"
        ));
    }
    prompt.push_str("\nChanges:\n");
    prompt.push_str(diff_context);
    prompt
}

fn extract_assistant_commit_text(
    timeline: &[muqun_gateway::agents::TimelineItem],
) -> Option<String> {
    use muqun_gateway::agents::{AgentPart, TimelineRole};

    let mut ordered: Vec<&muqun_gateway::agents::TimelineItem> = timeline
        .iter()
        .filter(|item| item.role == TimelineRole::Assistant)
        .collect();
    ordered.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));

    let mut groups: Vec<(String, String)> = Vec::new();
    for item in ordered {
        if let AgentPart::Text { text } = &item.part {
            if let Some((last_id, buf)) = groups.last_mut() {
                if *last_id == item.message_id {
                    buf.push_str(text);
                    continue;
                }
            }
            groups.push((item.message_id.clone(), text.clone()));
        }
    }
    groups
        .into_iter()
        .rev()
        .map(|(_, buf)| buf)
        .find(|buf| !buf.trim().is_empty())
}

fn sanitize_commit_message(raw: &str) -> Result<String, String> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut text = normalized.trim().to_string();

    // Strip outer markdown code fences (e.g. ```gitcommit\n...\n``` or ```...```).
    if text.starts_with("```") {
        let after_open = &text[3..];
        if let Some(first_nl) = after_open.find('\n') {
            let body = &after_open[first_nl + 1..];
            let trimmed_end = body.trim_end();
            if let Some(stripped) = trimmed_end.strip_suffix("```") {
                text = stripped.trim().to_string();
            }
        } else if let Some(stripped) = after_open.strip_suffix("```") {
            text = stripped.trim().to_string();
        }
    }

    // Strip matching outer quotes/backticks on a single-line response.
    if !text.contains('\n') && text.len() >= 2 {
        for delim in ['"', '\'', '`'] {
            if text.starts_with(delim) && text.ends_with(delim) {
                text = text[1..text.len() - 1].trim().to_string();
                break;
            }
        }
    }

    let cleaned = text.trim().to_string();
    if cleaned.is_empty() {
        return Err("Agent returned an empty commit message".into());
    }
    Ok(cleaned)
}

#[cfg(test)]
mod file_lookup_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use muqun_gateway::agents::AgentSessionStatus;

    fn id(s: &str) -> AgentSessionId {
        AgentSessionId(s.into())
    }

    pub(super) fn test_core() -> Arc<Core> {
        let backend = crate::hub::RemoteHub::start(crate::hub::LocalGateway {
            url: "http://127.0.0.1:1".into(),
            token: "test-only".into(),
            device_id: None,
            transport_key: None,
        })
        .unwrap();
        let hub = DynamicHub::new(backend);
        let ephemeral_sessions = Arc::new(Mutex::new(EphemeralSessions::default()));
        Arc::new(Core {
            connection: Mutex::new(hub.connection("local".into(), 0)),
            local_hub: None,
            fleet: Arc::new(super::super::fleet_attention::Fleet::with_ephemeral(
                ephemeral_sessions.clone(),
            )),
            ephemeral_sessions,
            connection_generation: AtomicU64::new(0),
            connected: std::sync::atomic::AtomicBool::new(true),
            subscriptions: Mutex::new(Vec::new()),
            hub,
            inbox: Arc::new(Inbox::new()),
            config: ConfigStore::new(PathBuf::new(), DesktopConfig::default()),
            state: Mutex::new((0, Arc::new(ConnectionState::default()))),
            secondary_states: Mutex::new(HashMap::new()),
            session_computers: Mutex::new(HashMap::new()),
            completions: watch::channel(None).0,
            edits: watch::channel(0).0,
            remote_poll_epochs: Mutex::new(HashMap::new()),
        })
    }

    #[tokio::test]
    async fn a_settings_request_goes_to_its_own_computer_and_is_always_answered() {
        let core = test_core();
        core.clone()
            .run(Command::Orchestration {
                computer: "mini".into(),
                ticket: 7,
                request: crate::hub::OrchestrationRequest::SettingsWrite(
                    serde_json::json!({"enabled": true, "base_rev": 2}),
                ),
            })
            .await;
        let updates = core.inbox.take();
        let [Update::OrchestrationSettingsAnswer {
            computer,
            ticket: 7,
            result: Err(err),
        }] = updates.as_slice()
        else {
            panic!("expected the settings answer for mini, got {updates:?}");
        };
        assert_eq!(computer, "mini");
        assert_eq!(err.message, "Computer is not connected");
    }

    #[tokio::test]
    async fn a_run_command_reaches_the_runs_own_computer_or_is_answered_with_an_error() {
        let shown = FakeCommitHub::empty();
        let peer = FakeCommitHub::empty();
        let shown_dyn: Arc<dyn crate::hub::SessionHub> = shown.clone();
        let peer_dyn: Arc<dyn crate::hub::SessionHub> = peer.clone();
        let core = test_core();
        core.hub.switch(shown_dyn);
        *core.connection.lock().unwrap() = core.hub.connection("local".into(), 0);
        core.fleet
            .insert("peer-b".into(), peer_dyn, core.inbox.clone(), &core.config);
        let pause = |computer: &str, ticket: u64| Command::Orchestration {
            computer: computer.into(),
            ticket,
            request: crate::hub::OrchestrationRequest::Call {
                method: crate::hub::CallMethod::Post,
                path: "o_1/pause".into(),
                body: Some(serde_json::json!({"mode": "freeze"})),
            },
        };

        // What the inbox holds, unwrapped from the computer it came from.
        let take = |core: &Core| {
            let mut out = Vec::new();
            for update in core.inbox.take() {
                match update {
                    Update::Computer { updates, .. } => out.extend(updates),
                    other => out.push(other),
                }
            }
            out
        };

        core.clone().run(pause("peer-b", 5)).await;
        let sent = |hub: &FakeCommitHub| hub.orchestrated.lock().unwrap().len();
        assert_eq!((sent(&peer), sent(&shown)), (1, 0));
        let updates = take(&core);
        assert!(
            updates.iter().any(|u| matches!(
                u,
                Update::Orchestration { computer, ticket: 5, result: Ok(_) } if computer == "peer-b"
            )),
            "{updates:?}"
        );

        // A computer with no connection answers with an error.
        core.clone().run(pause("peer-c", 6)).await;
        assert_eq!((sent(&peer), sent(&shown)), (1, 0));
        let updates = take(&core);
        assert!(
            updates.iter().any(|u| matches!(
                u,
                Update::Orchestration { computer, ticket: 6, result: Err(_) } if computer == "peer-c"
            )),
            "{updates:?}"
        );
    }

    #[tokio::test]
    async fn manual_pairing_uses_verified_identity_and_switches_once_after_saving() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let http = tokio::spawn(async move {
            for _ in 0..2 {
                let (socket, _) = server.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim(), "GET /api/meta HTTP/1.1");
                let mut authorized = false;
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    authorized |= line
                        .trim()
                        .eq_ignore_ascii_case("Authorization: Bearer fixture");
                }
                assert!(authorized);
                let meta = r#"{"serverId":"lab-id","label":"Lab"}"#;
                socket.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{meta}", meta.len()).as_bytes()).await.unwrap();
            }
        });
        let core = test_core();
        let (tx, mut commands) = crate::model::commands::channel();
        let mut ui = crate::ui::UiState::new(tx);
        ui.mode = crate::ui::Mode::Settings;
        ui.open_manual_pairing();
        ui.pairing_busy = true;
        let verify = |id: &str| Command::PairComputerToken {
            attempt: 0,
            server_id: id.into(),
            url: url.clone(),
            token: "fixture".into(),
        };
        core.clone().run(verify("different-id")).await;
        ui.apply_updates(core.inbox.take());
        assert!(ui
            .pairing_error
            .as_deref()
            .is_some_and(|e| e.contains("mismatch")));
        assert_eq!(ui.current_computer(), "local");
        assert!(ui.cfg.computers.is_empty());

        ui.pairing_busy = true;
        core.clone().run(verify("")).await;
        ui.apply_updates(core.inbox.take());
        http.await.unwrap();
        assert_eq!(ui.current_computer(), "lab-id");
        // The sidebar's chooser names the computer the Desktop connected to.
        assert_eq!(ui.sidebar_computer(), "lab-id");
        assert!(
            ui.mode == crate::ui::Mode::Settings,
            "pairing stays in Settings"
        );
        let mut switched = 0;
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                Command::Edit(edit) => core.edit(edit),
                Command::SwitchComputer(id) => {
                    assert_eq!(id, "lab-id");
                    let saved = core.config.get();
                    let profile = &saved.computers[&id];
                    assert_eq!(profile.url.as_deref(), Some(url.as_str()));
                    assert_eq!(profile.token.as_deref(), Some("fixture"));
                    assert_eq!(profile.name, "Lab");
                    switched += 1;
                }
                _ => {}
            }
        }
        assert_eq!(switched, 1);
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("desktop.json");
        core.config.get().save(&path).unwrap();
        let restored = DesktopConfig::load(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        assert_eq!(restored.current_computer, "lab-id");
        assert_eq!(restored.sidebar_computer, "lab-id");
        assert!(crate::configured_remote_hub(&restored).unwrap().is_some());

        ui.open_manual_pairing();
        ui.pairing_busy = true;
        ui.pairing_attempt = 2;
        ui.apply_updates(vec![Update::ComputerPairingOutcome {
            attempt: 1,
            url: url.clone(),
            result: Err("late response".into()),
        }]);
        assert!(ui.pairing_error.is_none() && ui.pairing_busy);
    }

    #[tokio::test]
    async fn a_late_reader_cannot_change_the_new_computers_view_or_sequence() {
        let core = test_core();
        let old = core.connection.lock().unwrap().clone();
        let old_state = core.state();
        *old_state.active.lock().unwrap() = Some(id("shared-id"));
        let current = Arc::new(ConnectionState::default());
        *current.active.lock().unwrap() = Some(id("shared-id"));
        current
            .last_seq
            .lock()
            .unwrap()
            .insert("shared-id".into(), 5);
        *core.state.lock().unwrap() = (1, current.clone());
        old.scope(async {
            assert!(!core.is_open(&id("shared-id")));
            // A reader already holding the old state and one resuming after an
            // await both write outside the current computer's state.
            old_state
                .last_seq
                .lock()
                .unwrap()
                .insert("shared-id".into(), 90);
            core.state()
                .last_seq
                .lock()
                .unwrap()
                .insert("shared-id".into(), 100);
            core.resolve_dirs(vec!["/not-on-the-current-computer".into()], false);
            core.watch_viewed(&id("shared-id"));
        })
        .await;
        assert_eq!(current.last_seq.lock().unwrap().get("shared-id"), Some(&5));
        assert!(current.resolved.lock().unwrap().is_empty());
        assert_eq!(current.beat.load(Ordering::SeqCst), 0);
        assert!(core.inbox.is_empty());
    }

    #[tokio::test]
    async fn failed_switch_rejects_open_and_returns_unsent_prompt_to_its_composer() {
        let core = test_core();
        core.clone()
            .switch_computer("missing-computer".into())
            .await;
        let context = core.connection.lock().unwrap().clone();
        context
            .scope(async {
                core.clone()
                    .run(Command::OpenSession(id("old-computers-session")))
                    .await;
                core.clone()
                    .run(Command::Compose(ComposeCommand::Submit {
                        token: 71,
                        target: Target::Session(id("old-computers-session")),
                        deliver: Deliver::Prompt("must not be sent".into()),
                        attachments: Vec::new(),
                        computer_ids: Vec::new(),
                        delivery: None,
                        auto_approve: false,
                    }))
                    .await;
            })
            .await;
        assert!(!core.connected.load(Ordering::Acquire));
        assert!(core.state().active.lock().unwrap().is_none());
        let updates = core.inbox.take();
        let batch = updates
            .into_iter()
            .find_map(|update| match update {
                Update::Computer {
                    computer, updates, ..
                } if computer == "missing-computer" => Some(updates),
                _ => None,
            })
            .expect("errors and receipts belong to the attempted computer");
        assert!(batch.iter().any(|update| matches!(update, Update::SessionOpenFailed { asid, .. } if asid == "old-computers-session")));
        assert!(batch.iter().any(|update| matches!(update, Update::Composer(value) if matches!(**value, ComposerUpdate::Submitted { token: 71, ok: false }))));
    }

    #[test]
    fn a_burst_of_requests_runs_once_and_once_more() {
        let c = Coalesce::default();
        assert!(c.begin(), "the first starts");
        assert!(!c.begin() && !c.begin(), "the rest fold in");
        assert!(c.again(), "one more run for everything asked meanwhile");
        assert!(!c.again(), "then it is done");
        assert!(c.begin(), "and a later request starts again");
    }

    #[test]
    fn only_the_open_session_streams_its_timeline_to_the_ui() {
        let upsert = |asid: &str| AgentDomainEvent::TimelineUpsert {
            asid: id(asid),
            items: vec![],
            groups: vec![],
            seq: 1,
        };
        assert!(wanted(&upsert("open"), Some(&id("open")), &[]));
        assert!(!wanted(&upsert("other"), Some(&id("open")), &[]));
        assert!(!wanted(&upsert("other"), None, &[]));
        assert!(
            wanted(&upsert("other"), Some(&id("open")), &[id("other")]),
            "a split tile's session streams too"
        );
        let status = AgentDomainEvent::StatusChanged {
            asid: id("other"),
            status: AgentSessionStatus::Busy,
            error: None,
            seq: 1,
        };
        assert!(
            wanted(&status, Some(&id("open")), &[]),
            "a row shows status"
        );
        let removed = |asid: &str| AgentDomainEvent::TimelineRemoved {
            asid: id(asid),
            ids: vec!["x".into()],
            seq: 2,
        };
        assert!(wanted(&removed("open"), Some(&id("open")), &[]));
        assert!(!wanted(&removed("other"), Some(&id("open")), &[]));
        let resolved = AgentDomainEvent::FormResolved {
            asid: id("open"),
            form_id: "f".into(),
            reason: None,
            seq: 3,
        };
        assert!(
            wanted(&resolved, Some(&id("open")), &[]),
            "the open session's forms"
        );
    }

    #[test]
    fn split_tiles_all_stream_regardless_of_which_is_focused() {
        let upsert = |asid: &str| AgentDomainEvent::TimelineUpsert {
            asid: id(asid),
            items: vec![],
            groups: vec![],
            seq: 1,
        };
        let tiles = vec![id("tile-a"), id("tile-b")];
        // When tile-a is focused:
        assert!(wanted(&upsert("tile-a"), Some(&id("tile-a")), &tiles));
        assert!(wanted(&upsert("tile-b"), Some(&id("tile-a")), &tiles));
        assert!(!wanted(&upsert("tile-c"), Some(&id("tile-a")), &tiles));

        // When tile-b is focused:
        assert!(wanted(&upsert("tile-a"), Some(&id("tile-b")), &tiles));
        assert!(wanted(&upsert("tile-b"), Some(&id("tile-b")), &tiles));
        assert!(!wanted(&upsert("tile-c"), Some(&id("tile-b")), &tiles));
    }

    #[test]
    fn targeted_saves_do_not_touch_config_json_on_ui_or_computer_edits() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let state_dir = root.path().join("state");
        let store = ConfigStore::open(&config_dir, &state_dir);

        let custom_jsonc =
            "{\n  // keep my comment\n  \"appearance\": {\n    \"scheme\": \"dark\",\n  },\n}\n";
        std::fs::write(store.user_config_path(), custom_jsonc).unwrap();
        // Reload once so store picks up digest and config.
        let reloaded = store.reload_user_config().unwrap();
        assert!(matches!(
            reloaded,
            UiAction::UserConfigReloaded {
                broken: None,
                config: Some(_),
                ..
            }
        ));

        // UI state and credential edits must NOT touch config.json.
        store.apply_edit(ConfigEdit::SidebarWidth(315.0));
        store.apply_edit(ConfigEdit::Draft {
            key: "start".into(),
            text: "draft text".into(),
        });
        store.apply_edit(ConfigEdit::ComputerToken {
            computer: "mini".into(),
            label: "Mini".into(),
            url: "https://mini.example".into(),
            token: "tok-secret".into(),
            device_id: None,
            transport_key: None,
        });
        store.flush_checked().unwrap();

        assert_eq!(
            std::fs::read_to_string(store.user_config_path()).unwrap(),
            custom_jsonc,
            "UI and computer edits must preserve user comments in config.json"
        );
        assert!(store.ui_state_path().is_file());
        assert!(store.computers_path().is_file());
        let ui_raw = std::fs::read_to_string(store.ui_state_path()).unwrap();
        assert!(ui_raw.contains("draft text"));
        let creds_raw = std::fs::read_to_string(store.computers_path()).unwrap();
        assert!(creds_raw.contains("tok-secret"));
    }

    #[test]
    fn self_write_digest_is_ignored_and_broken_config_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let state_dir = root.path().join("state");
        let store = ConfigStore::open(&config_dir, &state_dir);

        // Self-write via apply_edit + flush_checked must be ignored by poll_user_config.
        store.apply_edit(ConfigEdit::Scheme(crate::config::Scheme::Dark));
        store.flush_checked().unwrap();
        assert!(
            store.poll_user_config().is_none(),
            "self-write digest must be ignored by watcher"
        );

        // External broken syntax edit surfaces error once without clobbering good settings.
        let broken_text = "{\n  \"appearance\": {\n    \"scheme\": invalid_value\n  }\n}\n";
        std::fs::write(store.user_config_path(), broken_text).unwrap();
        let first = store
            .poll_user_config()
            .expect("first broken poll must notify");
        match first {
            UiAction::UserConfigReloaded {
                config,
                broken,
                recovered,
                toast_error,
                ..
            } => {
                assert!(config.is_none());
                assert!(!recovered);
                let err = broken.expect("broken error present");
                assert!(err.contains("line 3"), "got: {err}");
                assert_eq!(toast_error.as_deref(), Some(err.as_str()));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            store.get().appearance.scheme,
            crate::config::Scheme::Dark,
            "last valid in-memory config stays intact"
        );

        // Second poll of unchanged or identically-broken file must not spam toast.
        assert!(store.poll_user_config().is_none());

        // While broken, UI and UserConfig edits MUST NEVER overwrite broken config.json,
        // while ui-state.json / computers.json still save cleanly.
        store.apply_edit(ConfigEdit::Language(crate::config::Language::Fr));
        store.apply_edit(ConfigEdit::SidebarWidth(330.0));
        store.flush_checked().unwrap();
        assert_eq!(
            std::fs::read_to_string(store.user_config_path()).unwrap(),
            broken_text,
            "broken config.json must never be overwritten"
        );
        let ui_state = crate::config::UiStateFile::load(store.ui_state_path()).unwrap();
        assert_eq!(ui_state.ui.sidebar_width, 330.0);

        // Fixing config.json recovers cleanly and clears user_config_broken.
        std::fs::write(
            store.user_config_path(),
            "{\n  // fixed\n  \"general\": { \"language\": \"ja\", },\n}\n",
        )
        .unwrap();
        let recovered_action = store.poll_user_config().expect("recovery should notify");
        match recovered_action {
            UiAction::UserConfigReloaded {
                config,
                broken,
                recovered,
                toast_error,
                ..
            } => {
                assert!(broken.is_none());
                assert!(recovered);
                assert!(toast_error.is_none());
                assert_eq!(
                    config.unwrap().general.language,
                    crate::config::Language::Ja
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert!(store.user_config_broken().is_none());
        assert_eq!(store.get().general.language, crate::config::Language::Ja);
        // Preserves UI state across reload!
        assert_eq!(store.get().ui.sidebar_width, 330.0);
    }

    #[tokio::test]
    async fn rename_and_delayed_reinspect_update_config_and_inbox() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let version_after_restart = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let version_flag = version_after_restart.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let version_flag = version_flag.clone();
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(&mut stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if len > 0 {
                        let mut buf = vec![0u8; len];
                        let _ = reader.read_exact(&mut buf).await;
                    }
                    let (status, json_body) = match (method.as_str(), path.as_str()) {
                        ("PATCH", "/api/meta") => (200, r#"{"label":"Renamed Box"}"#.to_owned()),
                        ("GET", "/api/meta") => {
                            let (ver, gen) = if version_flag.load(std::sync::atomic::Ordering::SeqCst)
                            {
                                ("0.14.2", "gen-new")
                            } else {
                                ("0.14.1", "gen-old")
                            };
                            (
                                200,
                                format!(
                                    r#"{{"gatewayVersion":"{ver}","generation":"{gen}","label":"Renamed Box","capabilities":["remote_gateway_update_v1"]}}"#
                                ),
                            )
                        }
                        ("GET", "/api/system/update") => (
                            200,
                            r#"{"current_version":"0.14.2","latest_version":"0.14.2","update_available":false,"channel":"stable","can_self_update":true,"can_restart":true,"active_tasks":0,"active_pty_sessions":0}"#.to_owned(),
                        ),
                        ("GET", "/api/fleet/settings") => (200, r#"{"accept_delegations":true}"#.to_owned()),
                        ("GET", "/api/pairings") => (200, r#"{"devices":[]}"#.to_owned()),
                        _ => (404, "{}".to_owned()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let core = test_core();
        core.connected.store(false, Ordering::Release);
        core.config.change_targets(SaveTargets::COMPUTERS, |cfg| {
            cfg.computers.insert(
                "mini".into(),
                crate::config::ComputerProfile {
                    name: "Old Mini".into(),
                    url: Some(url),
                    token: Some("tok".into()),
                    ..Default::default()
                },
            );
        });

        // Rename works even while active hub is disconnected (`!self.connected`),
        // and updates ConfigStore profile name.
        core.clone()
            .run(Command::RenameRemoteGateway {
                computer_id: "mini".into(),
                name: "Renamed Box".into(),
            })
            .await;
        assert_eq!(
            core.config.get().computers.get("mini").unwrap().name,
            "Renamed Box"
        );
        let drained = core.inbox.take();
        assert!(drained.iter().any(|u| matches!(
            u,
            Update::RemoteComputerAction {
                computer_id,
                action: crate::model::inbox::RemoteComputerActionKind::Rename,
                result: Ok(crate::model::inbox::RemoteActionOutcome::Renamed(name)),
            } if computer_id == "mini" && name == "Renamed Box"
        )));

        // Delayed re-inspect skips unchanged pre-update generation on tick 1 and completes once generation bumps.
        let epoch = core.bump_remote_poll_epoch("mini");
        let flag_for_flip = version_after_restart.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            flag_for_flip.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        core.poll_remote_after_restart_with_delays(
            "mini".into(),
            None,
            Some("gen-old".into()),
            Some(RemoteUpdateTarget {
                version: Some("0.14.2".into()),
                operation_id: None,
            }),
            epoch,
            &[Duration::from_millis(10), Duration::from_millis(35)],
        )
        .await;
        let drained = core.inbox.take();
        assert!(drained.iter().any(|u| matches!(
            u,
            Update::RemoteComputerInspected {
                computer_id,
                result: Ok(insp),
            } if computer_id == "mini"
                && insp.gateway_version.as_deref() == Some("0.14.2")
                && insp.generation.as_deref() == Some("gen-new")
        )));
        server.abort();
    }

    #[test]
    fn sanitize_commit_message_strips_fences_quotes_and_rejects_empty() {
        assert_eq!(
            sanitize_commit_message("  feat(git): background commit  \r\n").unwrap(),
            "feat(git): background commit"
        );
        assert_eq!(
            sanitize_commit_message("```gitcommit\r\nfix(ui): keep draft intact\r\n\r\n- avoid touching composer\r\n```").unwrap(),
            "fix(ui): keep draft intact\n\n- avoid touching composer"
        );
        assert_eq!(
            sanitize_commit_message("```\nchore: bump deps\n```").unwrap(),
            "chore: bump deps"
        );
        assert_eq!(
            sanitize_commit_message("`docs: update readme`").unwrap(),
            "docs: update readme"
        );
        assert_eq!(
            sanitize_commit_message("\"refactor: simplify loop\"").unwrap(),
            "refactor: simplify loop"
        );
        assert!(sanitize_commit_message("   \n\t  ").is_err());
        assert!(sanitize_commit_message("```\n   \n```").is_err());
    }

    #[test]
    fn extract_assistant_commit_text_picks_last_non_empty_assistant_message() {
        use muqun_gateway::agents::{AgentPart, TimelineItem, TimelineRole};

        let item =
            |id: &str, msg: &str, role: TimelineRole, part: AgentPart, ordinal: u64| TimelineItem {
                id: id.into(),
                message_id: msg.into(),
                role,
                part,
                seq: 1,
                updated_ms: 1,
                ordinal,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            };
        let timeline = vec![
            item(
                "u1",
                "m1",
                TimelineRole::User,
                AgentPart::Text {
                    text: "Generate commit message".into(),
                },
                0,
            ),
            item(
                "a1-r",
                "m2",
                TimelineRole::Assistant,
                AgentPart::Reasoning {
                    text: "thinking".into(),
                    duration_ms: None,
                },
                0,
            ),
            item(
                "a1-t",
                "m2",
                TimelineRole::Assistant,
                AgentPart::Text {
                    text: "Let me check...".into(),
                },
                1,
            ),
            item(
                "a2-p2",
                "m3",
                TimelineRole::Assistant,
                AgentPart::Text {
                    text: "commit flow".into(),
                },
                2,
            ),
            item(
                "a2-p1",
                "m3",
                TimelineRole::Assistant,
                AgentPart::Text {
                    text: "feat(git): background ".into(),
                },
                1,
            ),
        ];
        assert_eq!(
            extract_assistant_commit_text(&timeline).as_deref(),
            Some("feat(git): background commit flow")
        );
    }

    type CreatedSessionCall = (
        String,
        PathBuf,
        Option<muqun_gateway::agents::ModelRef>,
        Option<String>,
        bool,
    );

    struct FakeCommitHubState {
        created: Vec<CreatedSessionCall>,
        sent: Vec<(AgentSessionId, String)>,
        denied_permissions: Vec<(AgentSessionId, String)>,
        deleted: Vec<AgentSessionId>,
        committed: Vec<(AgentSessionId, String, bool)>,
        synced: Vec<(AgentSessionId, String)>,
        snapshot_calls: usize,
        files: crate::hub::GitChangedFiles,
        patches: HashMap<String, muqun_gateway::agents::ports::FileDiffItem>,
        recent_commits: crate::hub::GitCommitsPage,
        snapshots: Vec<muqun_gateway::agents::ports::AgentSessionSnapshot>,
        commit_result: Result<String, String>,
        push_result: Result<String, String>,
        listed_sessions: Vec<muqun_gateway::agents::AgentSessionInfo>,
    }

    struct FakeCommitHub {
        state: Mutex<FakeCommitHubState>,
        switched_models: Mutex<Vec<(AgentSessionId, muqun_gateway::agents::ModelRef)>>,
        events: broadcast::Sender<AgentDomainEvent>,
        faults: Mutex<Faults>,
        link: watch::Sender<Option<String>>,
        /// The orchestration requests this gateway was sent.
        orchestrated: Mutex<Vec<crate::hub::OrchestrationRequest>>,
        /// When set, the fake has a gateway that reports these capabilities.
        capabilities: Mutex<Option<watch::Sender<Option<crate::hub::CapabilityReport>>>>,
    }

    /// How the fake gateway misbehaves.
    #[derive(Default)]
    struct Faults {
        /// `agents` never answers.
        agents_hang: bool,
        /// This many `snapshot` reads fail before they succeed again.
        failing_snapshots: usize,
        /// Every `snapshot` read of this session fails.
        failing_asid: Option<String>,
        /// The gateway no longer has this session.
        missing_asid: Option<String>,
        /// How long `open` takes before it answers.
        open_delay: Duration,
        /// How many times `agents` was asked.
        agents_calls: usize,
    }

    impl FakeCommitHub {
        fn new(state: FakeCommitHubState) -> Arc<Self> {
            let (events, _) = broadcast::channel(64);
            Arc::new(Self {
                state: Mutex::new(state),
                switched_models: Mutex::new(Vec::new()),
                events,
                faults: Mutex::default(),
                link: watch::channel(None).0,
                orchestrated: Mutex::default(),
                capabilities: Mutex::new(None),
            })
        }

        fn empty() -> Arc<Self> {
            Self::new(FakeCommitHubState {
                created: Vec::new(),
                sent: Vec::new(),
                denied_permissions: Vec::new(),
                deleted: Vec::new(),
                committed: Vec::new(),
                synced: Vec::new(),
                snapshot_calls: 0,
                files: crate::hub::GitChangedFiles::default(),
                patches: HashMap::new(),
                recent_commits: crate::hub::GitCommitsPage::default(),
                snapshots: Vec::new(),
                commit_result: Ok(String::new()),
                push_result: Ok(String::new()),
                listed_sessions: Vec::new(),
            })
        }
    }

    fn fake_session_info(
        asid: &str,
        agent: &str,
        status: AgentSessionStatus,
    ) -> muqun_gateway::agents::AgentSessionInfo {
        muqun_gateway::agents::AgentSessionInfo {
            asid: id(asid),
            agent_id: agent.into(),
            backend_session_id: String::new(),
            title: String::new(),
            mode: None,
            model: None,
            status,
            runtime: None,
            context_usage: None,
            git_info: None,
            agent_name: None,
            agent_role: None,
            directory: None,
            cost: None,
            tokens: None,
            limit: None,
            parent_id: None,
            project_id: None,
            outcome: None,
            error: None,
            revert: None,
            fork: None,
            time_idle: None,
            time_viewed: None,
            prompt_suggestion: None,
            deleted: false,
            updated_ms: 1,
        }
    }

    impl SessionHub for FakeCommitHub {
        fn mode(&self) -> crate::hub::HubMode {
            crate::hub::HubMode::LocalGateway
        }
        fn orchestration(
            &self,
            request: crate::hub::OrchestrationRequest,
        ) -> crate::hub::HubFuture<'_, serde_json::Value> {
            self.orchestrated.lock().unwrap().push(request);
            Box::pin(async { Ok(serde_json::json!({"run": {"id": "o_1"}, "rev": 2})) })
        }
        fn agents(
            &self,
        ) -> crate::hub::HubFuture<'_, Vec<muqun_gateway::platform::discovery::AgentDiscoveryInfo>>
        {
            let hang = {
                let mut faults = self.faults.lock().unwrap();
                faults.agents_calls += 1;
                faults.agents_hang
            };
            Box::pin(async move {
                if hang {
                    std::future::pending::<()>().await;
                }
                Ok(Vec::new())
            })
        }
        fn attached(&self) -> crate::hub::HubFuture<'_, Vec<String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn sessions<'a>(
            &'a self,
            _agent: &'a str,
            _query: SessionQuery,
        ) -> crate::hub::HubFuture<'a, Vec<muqun_gateway::agents::AgentSessionInfo>> {
            let list = self.state.lock().unwrap().listed_sessions.clone();
            Box::pin(async move { Ok(list) })
        }
        fn projects<'a>(
            &'a self,
            _agent: &'a str,
        ) -> crate::hub::HubFuture<'a, Vec<muqun_gateway::agents::AgentProject>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn directories<'a>(
            &'a self,
            _prefix: &'a str,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::agents::directories::Completion> {
            Box::pin(async {
                Ok(muqun_gateway::agents::directories::Completion {
                    directories: Vec::new(),
                    truncated: false,
                })
            })
        }
        fn create<'a>(
            &'a self,
            agent: &'a str,
            cwd: &'a Path,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::agents::AgentSessionInfo> {
            self.create_with_options(agent, cwd, None, None, false)
        }
        fn create_with_options<'a>(
            &'a self,
            agent: &'a str,
            cwd: &'a Path,
            model: Option<&'a muqun_gateway::agents::ModelRef>,
            mode: Option<&'a str>,
            auto_approve: bool,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::agents::AgentSessionInfo> {
            let mut st = self.state.lock().unwrap();
            st.created.push((
                agent.to_string(),
                cwd.to_path_buf(),
                model.cloned(),
                mode.map(str::to_string),
                auto_approve,
            ));
            let mut info = fake_session_info("ephem-commit-1", agent, AgentSessionStatus::Idle);
            info.model = model.cloned();
            info.directory = Some(cwd.display().to_string());
            Box::pin(async move { Ok(info) })
        }
        fn open<'a>(
            &'a self,
            asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::agents::ports::AgentSessionSnapshot> {
            let delay = self.faults.lock().unwrap().open_delay;
            let read = self.snapshot(asid);
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                read.await
            })
        }
        fn peek<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, Option<muqun_gateway::agents::ports::AgentSessionSnapshot>>
        {
            Box::pin(async { Ok(None) })
        }
        fn snapshot<'a>(
            &'a self,
            asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::agents::ports::AgentSessionSnapshot> {
            let mut st = self.state.lock().unwrap();
            let idx = st.snapshot_calls;
            st.snapshot_calls += 1;
            {
                let mut faults = self.faults.lock().unwrap();
                if faults.missing_asid.as_deref() == Some(asid.0.as_str()) {
                    let asid = asid.0.clone();
                    return Box::pin(async {
                        Err(HubError::Agent(AgentError::SessionNotFound(asid)))
                    });
                }
                if faults.failing_asid.as_deref() == Some(asid.0.as_str()) {
                    return Box::pin(async {
                        Err(HubError::Agent(AgentError::Network("unreachable".into())))
                    });
                }
                if faults.failing_snapshots > 0 {
                    faults.failing_snapshots -= 1;
                    return Box::pin(async {
                        Err(HubError::Agent(AgentError::Network("unreachable".into())))
                    });
                }
            }
            let snap = if st.snapshots.is_empty() {
                muqun_gateway::agents::ports::AgentSessionSnapshot {
                    info: fake_session_info(&asid.0, "codex", AgentSessionStatus::Idle),
                    timeline: Vec::new(),
                    permissions: Vec::new(),
                    forms: Vec::new(),
                    inbox: Vec::new(),
                    seq: 1,
                }
            } else {
                st.snapshots[idx.min(st.snapshots.len() - 1)].clone()
            };
            Box::pin(async move { Ok(snap) })
        }
        fn earlier<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, Vec<muqun_gateway::agents::TimelineItem>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn prompt<'a>(
            &'a self,
            asid: &'a AgentSessionId,
            text: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            self.send(asid, text, &[], None)
        }
        fn interrupt<'a>(&'a self, _asid: &'a AgentSessionId) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn reply_permission<'a>(
            &'a self,
            asid: &'a AgentSessionId,
            request_id: &'a str,
            decision: muqun_gateway::agents::PermissionDecision,
        ) -> crate::hub::HubFuture<'a, ()> {
            if matches!(decision, muqun_gateway::agents::PermissionDecision::Deny) {
                self.state
                    .lock()
                    .unwrap()
                    .denied_permissions
                    .push((asid.clone(), request_id.to_string()));
            }
            Box::pin(async { Ok(()) })
        }
        fn reply_form<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _form_id: &'a str,
            _answers: serde_json::Value,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn send<'a>(
            &'a self,
            asid: &'a AgentSessionId,
            text: &'a str,
            _attachments: &'a [String],
            _delivery: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, ()> {
            self.state
                .lock()
                .unwrap()
                .sent
                .push((asid.clone(), text.to_string()));
            Box::pin(async { Ok(()) })
        }
        fn find_files<'a>(
            &'a self,
            _agent: &'a str,
            _directory: &'a str,
            _query: &'a str,
            _limit: usize,
        ) -> crate::hub::HubFuture<'a, Vec<serde_json::Value>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn catalog<'a>(
            &'a self,
            _agent: &'a str,
            _asid: Option<&'a AgentSessionId>,
            _directory: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, crate::hub::CatalogView> {
            Box::pin(async { Err(HubError::Agent(AgentError::Unsupported("catalog".into()))) })
        }
        fn run_command<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _name: &'a str,
            _arguments: &'a str,
            _delivery: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, serde_json::Value> {
            Box::pin(async { Ok(serde_json::Value::Null) })
        }
        fn activate_skill<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _skill: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn switch_model<'a>(
            &'a self,
            asid: &'a AgentSessionId,
            model: &'a muqun_gateway::agents::ModelRef,
        ) -> crate::hub::HubFuture<'a, ()> {
            self.switched_models
                .lock()
                .unwrap()
                .push((asid.clone(), model.clone()));
            Box::pin(async { Ok(()) })
        }
        fn switch_mode<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _mode: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn rename<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _title: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, asid: &'a AgentSessionId) -> crate::hub::HubFuture<'a, ()> {
            self.state.lock().unwrap().deleted.push(asid.clone());
            Box::pin(async { Ok(()) })
        }
        fn fork<'a>(
            &'a self,
            asid: &'a AgentSessionId,
            _message_id: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::agents::AgentSessionInfo> {
            let info = fake_session_info(&asid.0, "codex", AgentSessionStatus::Idle);
            Box::pin(async move { Ok(info) })
        }
        fn inbox_cancel<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _item: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn inbox_delivery<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _item: &'a str,
            _delivery: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn store_attachment<'a>(
            &'a self,
            _name: &'a str,
            _bytes: Vec<u8>,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::platform::StoredUpload> {
            Box::pin(async { Err(HubError::Agent(AgentError::Unsupported("upload".into()))) })
        }
        fn vcs_diff<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, Vec<muqun_gateway::agents::ports::FileDiffItem>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn vcs_overview<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, crate::hub::GitRepoOverview> {
            Box::pin(async {
                Ok(crate::hub::GitRepoOverview {
                    is_repo: true,
                    branch: Some("main".into()),
                    ..Default::default()
                })
            })
        }
        fn vcs_files<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _mode: &'a str,
        ) -> crate::hub::HubFuture<'a, crate::hub::GitChangedFiles> {
            let files = self.state.lock().unwrap().files.clone();
            Box::pin(async move { Ok(files) })
        }
        fn vcs_file_patch<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            path: &'a str,
            _mode: &'a str,
        ) -> crate::hub::HubFuture<'a, muqun_gateway::agents::ports::FileDiffItem> {
            let item = self
                .state
                .lock()
                .unwrap()
                .patches
                .get(path)
                .cloned()
                .unwrap_or(muqun_gateway::agents::ports::FileDiffItem {
                    path: path.to_string(),
                    additions: 0,
                    deletions: 0,
                    patch: String::new(),
                });
            Box::pin(async move { Ok(item) })
        }
        fn vcs_commit<'a>(
            &'a self,
            asid: &'a AgentSessionId,
            message: &'a str,
            stage_all: bool,
        ) -> crate::hub::HubFuture<'a, String> {
            let mut st = self.state.lock().unwrap();
            st.committed
                .push((asid.clone(), message.to_string(), stage_all));
            let res = st.commit_result.clone();
            Box::pin(async move { res.map_err(|e| HubError::Agent(AgentError::RequestFailed(e))) })
        }
        fn vcs_sync<'a>(
            &'a self,
            asid: &'a AgentSessionId,
            action: &'a str,
        ) -> crate::hub::HubFuture<'a, String> {
            let mut st = self.state.lock().unwrap();
            st.synced.push((asid.clone(), action.to_string()));
            let res = st.push_result.clone();
            Box::pin(async move { res.map_err(|e| HubError::Agent(AgentError::RequestFailed(e))) })
        }
        fn vcs_commits<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _offset: usize,
            _limit: usize,
        ) -> crate::hub::HubFuture<'a, crate::hub::GitCommitsPage> {
            let page = self.state.lock().unwrap().recent_commits.clone();
            Box::pin(async move { Ok(page) })
        }
        fn view<'a>(&'a self, _asid: &'a AgentSessionId) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn stage_revert<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _message_id: &'a str,
            _files: bool,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn commit_revert<'a>(&'a self, _asid: &'a AgentSessionId) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn clear_revert<'a>(&'a self, _asid: &'a AgentSessionId) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn compact<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _delivery: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn descendants<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, Vec<muqun_gateway::agents::AgentSessionInfo>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn list_saved_permissions<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, Vec<crate::hub::SavedPermission>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn forget_saved_permission<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _id: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn list_shells<'a>(
            &'a self,
            _agent: &'a str,
            _directory: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, Vec<crate::hub::ShellRow>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn kill_shell<'a>(
            &'a self,
            _agent: &'a str,
            _id: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn background_session<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn list_worktrees<'a>(
            &'a self,
            _agent: &'a str,
            _directory: &'a str,
        ) -> crate::hub::HubFuture<'a, Vec<crate::hub::WorktreeRow>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn remove_worktree<'a>(
            &'a self,
            _agent: &'a str,
            _project: &'a str,
            _worktree: &'a str,
            _force: bool,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn refresh_worktrees<'a>(
            &'a self,
            _agent: &'a str,
            _directory: &'a str,
        ) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn timeline_after<'a>(
            &'a self,
            _asid: &'a AgentSessionId,
            _after: u64,
        ) -> crate::hub::HubFuture<'a, crate::hub::TimelineCatchUp> {
            Box::pin(async {
                Ok(crate::hub::TimelineCatchUp {
                    items: Vec::new(),
                    latest_seq: 0,
                    resync: false,
                })
            })
        }
        fn list_tasks<'a>(
            &'a self,
            _root: Option<&'a str>,
            _state: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, Vec<crate::hub::TaskRow>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn create_task<'a>(
            &'a self,
            _goal: &'a str,
            _agent_id: Option<&'a str>,
            _cwd: Option<&'a str>,
            _peer_server_id: Option<&'a str>,
        ) -> crate::hub::HubFuture<'a, crate::hub::TaskRow> {
            Box::pin(async {
                Err(HubError::Agent(AgentError::Unsupported(
                    "create_task".into(),
                )))
            })
        }
        fn cancel_task<'a>(&'a self, _id: &'a str) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn complete_task<'a>(&'a self, _id: &'a str) -> crate::hub::HubFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn task_defaults(&self) -> crate::hub::HubFuture<'_, crate::hub::TaskDefaults> {
            Box::pin(async { Ok(crate::hub::TaskDefaults::default()) })
        }
        fn list_peers(&self) -> crate::hub::HubFuture<'_, Vec<crate::hub::PeerMention>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn events(&self) -> broadcast::Receiver<AgentDomainEvent> {
            self.events.subscribe()
        }
        fn link(&self) -> Option<tokio::sync::watch::Receiver<Option<String>>> {
            Some(self.link.subscribe())
        }
        fn orchestration_feed(&self) -> Option<crate::hub::OrchestrationFeed> {
            let capabilities = self.capabilities.lock().unwrap().as_ref()?.subscribe();
            Some(crate::hub::OrchestrationFeed {
                live: watch::channel(false).1,
                events: broadcast::channel(4).1,
                capabilities,
            })
        }
    }

    fn core_with_fake_hub(fake: Arc<FakeCommitHub>) -> Arc<Core> {
        let hub = DynamicHub::new(fake);
        let ephemeral_sessions = Arc::new(Mutex::new(EphemeralSessions::default()));
        Arc::new(Core {
            connection: Mutex::new(hub.connection("remote-box".into(), 0)),
            local_hub: None,
            fleet: Arc::new(super::super::fleet_attention::Fleet::with_ephemeral(
                ephemeral_sessions.clone(),
            )),
            ephemeral_sessions,
            connection_generation: AtomicU64::new(0),
            connected: std::sync::atomic::AtomicBool::new(true),
            subscriptions: Mutex::new(Vec::new()),
            hub,
            inbox: Arc::new(Inbox::new()),
            config: ConfigStore::new(PathBuf::new(), DesktopConfig::default()),
            state: Mutex::new((0, Arc::new(ConnectionState::default()))),
            secondary_states: Mutex::new(HashMap::new()),
            session_computers: Mutex::new(HashMap::new()),
            completions: watch::channel(None).0,
            edits: watch::channel(0).0,
            remote_poll_epochs: Mutex::new(HashMap::new()),
        })
    }

    fn quiet_fake_hub() -> Arc<FakeCommitHub> {
        FakeCommitHub::new(FakeCommitHubState {
            created: Vec::new(),
            sent: Vec::new(),
            denied_permissions: Vec::new(),
            deleted: Vec::new(),
            committed: Vec::new(),
            synced: Vec::new(),
            snapshot_calls: 0,
            files: crate::hub::GitChangedFiles::default(),
            patches: HashMap::new(),
            recent_commits: crate::hub::GitCommitsPage::default(),
            snapshots: Vec::new(),
            commit_result: Ok(String::new()),
            push_result: Ok(String::new()),
            listed_sessions: Vec::new(),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_computer_that_never_answers_its_agent_list_shows_as_unreachable() {
        let fake = quiet_fake_hub();
        fake.faults.lock().unwrap().agents_hang = true;
        let core = core_with_fake_hub(fake);
        tokio::time::timeout(Duration::from_secs(60), core.clone().refresh())
            .await
            .expect("the refresh gives up on the agent list");
        assert!(core.inbox.take().iter().any(|update| matches!(
            update,
            Update::Error(UiError { unreachable: true, message, .. })
                if message.starts_with("Could not reach computer")
        )));
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_refreshes_session_state_even_when_the_timeline_has_no_new_rows() {
        let fake = quiet_fake_hub();
        let core = core_with_fake_hub(fake.clone());
        *core.state().active.lock().unwrap() = Some(id("pane"));
        core.state()
            .last_seq
            .lock()
            .unwrap()
            .insert("pane".into(), 50);
        // The restarted Gateway has no timeline delta, but the old Busy state
        // and pending inbox are no longer authoritative.
        core.resync(None).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let snapshots: Vec<_> = core
            .inbox
            .take()
            .into_iter()
            .filter_map(|update| {
                if let Update::Snapshot(snapshot) = update {
                    Some(snapshot)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].info.status, AgentSessionStatus::Idle);
        assert!(snapshots[0].inbox.is_empty());
        assert_eq!(core.state().last_seq.lock().unwrap().get("pane"), Some(&1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_reread_after_a_reconnect_retries_until_it_lands_or_the_pane_closes() {
        let fake = quiet_fake_hub();
        let core = core_with_fake_hub(fake.clone());
        let calls = || fake.state.lock().unwrap().snapshot_calls;
        let snapshots = |core: &Arc<Core>| {
            core.inbox
                .take()
                .into_iter()
                .filter(|u| matches!(u, Update::Snapshot(_)))
                .count()
        };
        *core.state().active.lock().unwrap() = Some(id("pane"));

        // The first read fails; the retry a second later lands.
        fake.faults.lock().unwrap().failing_snapshots = 1;
        core.resync(None).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(calls(), 2);
        assert_eq!(snapshots(&core), 1);

        // Once the pane closes, a failing read is not tried again.
        core.state().last_seq.lock().unwrap().clear();
        fake.faults.lock().unwrap().failing_snapshots = usize::MAX;
        core.resync(None).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(calls(), 3);
        *core.state().active.lock().unwrap() = None;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(calls(), 3);
        assert_eq!(snapshots(&core), 0);
    }

    /// The sessions the snapshots pushed so far belong to.
    fn snapshots_of(core: &Arc<Core>) -> Vec<String> {
        core.inbox
            .take()
            .into_iter()
            .filter_map(|u| match u {
                Update::Snapshot(snapshot) => Some(snapshot.info.asid.0.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_cold_open_still_opens() {
        let fake = quiet_fake_hub();
        fake.faults.lock().unwrap().open_delay = Duration::from_secs(12);
        let core = core_with_fake_hub(fake);
        *core.state().active.lock().unwrap() = Some(id("cold"));
        core.open(&id("cold")).await;
        let updates = core.inbox.take();
        assert!(!updates
            .iter()
            .any(|u| matches!(u, Update::SessionOpenFailed { .. })));
        assert!(updates
            .iter()
            .any(|u| matches!(u, Update::Snapshot(s) if s.info.asid.0 == "cold")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_pane_is_reread_while_another_keeps_failing() {
        let fake = quiet_fake_hub();
        fake.faults.lock().unwrap().failing_asid = Some("a".into());
        let core = core_with_fake_hub(fake);
        *core.state().active.lock().unwrap() = Some(id("a"));
        core.state().watched.lock().unwrap().push(id("b"));
        core.resync(Some(&id("a"))).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        core.resync(Some(&id("b"))).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(snapshots_of(&core).contains(&"b".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_gone_from_the_gateway_is_not_read_again() {
        let fake = quiet_fake_hub();
        fake.faults.lock().unwrap().missing_asid = Some("gone".into());
        let core = core_with_fake_hub(fake.clone());
        *core.state().active.lock().unwrap() = Some(id("gone"));
        core.resync(None).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(fake.state.lock().unwrap().snapshot_calls, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_reread_retry_stops_when_the_socket_drops() {
        let fake = quiet_fake_hub();
        fake.faults.lock().unwrap().failing_snapshots = usize::MAX;
        let core = core_with_fake_hub(fake.clone());
        *core.state().active.lock().unwrap() = Some(id("pane"));
        core.resync(None).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fake.state.lock().unwrap().snapshot_calls, 1);
        fake.link.send_replace(Some("connection reset".into()));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(fake.state.lock().unwrap().snapshot_calls, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn focus_relists_only_when_the_last_relist_is_old_or_the_link_was_down() {
        let fake = quiet_fake_hub();
        let core = core_with_fake_hub(fake.clone());
        let agents_calls = || fake.faults.lock().unwrap().agents_calls;
        core.check_connection();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(agents_calls(), 1, "never relisted yet");
        core.check_connection();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(agents_calls(), 1, "healthy and listed a moment ago");
        fake.link.send_replace(Some("connection reset".into()));
        tokio::time::sleep(Duration::from_millis(10)).await;
        core.check_connection();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(agents_calls(), 2, "the link was down");
    }

    #[tokio::test]
    async fn vcs_agent_commit_generates_in_ephemeral_session_deletes_and_pushes() {
        use muqun_gateway::agents::ports::{AgentSessionSnapshot, FileDiffItem};
        use muqun_gateway::agents::{
            AgentPart, ModelRef, PermissionRequest, TimelineItem, TimelineRole,
        };

        let mut patches = HashMap::new();
        patches.insert(
            "src/lib.rs".into(),
            FileDiffItem {
                path: "src/lib.rs".into(),
                additions: 2,
                deletions: 1,
                patch: "@@ -1 +1,2 @@\n-old\n+new\n+more\n".into(),
            },
        );
        let snap1 = AgentSessionSnapshot {
            info: fake_session_info("ephem-commit-1", "codex", AgentSessionStatus::Busy),
            timeline: Vec::new(),
            permissions: vec![PermissionRequest {
                id: "perm-1".into(),
                asid: id("ephem-commit-1"),
                action: "run".into(),
                resources: vec!["git status".into()],
                save: vec![],
                prompt: "Allow bash?".into(),
                tool: Some("bash".into()),
                source_message_id: None,
                source_tool_call_id: None,
                metadata: None,
                message: None,
                options: vec![],
            }],
            forms: Vec::new(),
            inbox: Vec::new(),
            seq: 1,
        };
        let snap2 = AgentSessionSnapshot {
            info: fake_session_info("ephem-commit-1", "codex", AgentSessionStatus::Idle),
            timeline: vec![TimelineItem {
                id: "t1".into(),
                message_id: "m1".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "```gitcommit\nfeat(core): update library output\n```".into(),
                },
                seq: 2,
                updated_ms: 2,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
            permissions: Vec::new(),
            forms: Vec::new(),
            inbox: Vec::new(),
            seq: 2,
        };
        let fake = FakeCommitHub::new(FakeCommitHubState {
            created: Vec::new(),
            sent: Vec::new(),
            denied_permissions: Vec::new(),
            deleted: Vec::new(),
            committed: Vec::new(),
            synced: Vec::new(),
            snapshot_calls: 0,
            files: crate::hub::GitChangedFiles {
                mode: "working".into(),
                is_repo: true,
                truncated: false,
                files: vec![
                    crate::hub::GitChangedFile {
                        path: "src/lib.rs".into(),
                        old_path: None,
                        status: "M".into(),
                        staged: true,
                        unstaged: false,
                        binary: false,
                        added: Some(2),
                        removed: Some(1),
                    },
                    crate::hub::GitChangedFile {
                        path: "README.md".into(),
                        old_path: None,
                        status: "M".into(),
                        staged: false,
                        unstaged: true,
                        binary: false,
                        added: Some(1),
                        removed: Some(0),
                    },
                ],
            },
            patches,
            recent_commits: crate::hub::GitCommitsPage {
                items: vec![crate::hub::GitCommitRow {
                    hash: "1111111".into(),
                    short_hash: "1111111".into(),
                    subject: "feat(core): initial commit".into(),
                    author: "dev".into(),
                    timestamp_ms: 1,
                }],
                offset: 0,
                next_offset: None,
                has_more: false,
            },
            snapshots: vec![snap1, snap2],
            commit_result: Ok("Committed 2222222".into()),
            push_result: Ok("Pushed".into()),
            listed_sessions: vec![
                fake_session_info("user-ses-1", "codex", AgentSessionStatus::Idle),
                fake_session_info("ephem-commit-1", "codex", AgentSessionStatus::Idle),
            ],
        });
        let core = core_with_fake_hub(fake.clone());
        let expected_model = ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-5.4".into(),
            variant: Some("high".into()),
        };

        let ctx = core.connection.lock().unwrap().clone();
        ctx.clone()
            .scope(core.clone().vcs_agent_commit_with_timing(
                id("user-ses-1"),
                "codex".into(),
                "/remote/repo".into(),
                Some(expected_model.clone()),
                false, // staged only!
                true,  // commit & push
                "working".into(),
                crate::config::Language::En,
                Duration::from_millis(5),
                Duration::from_secs(2),
            ))
            .await;

        {
            let st = fake.state.lock().unwrap();
            assert_eq!(st.created.len(), 1);
            assert_eq!(st.created[0].0, "codex");
            assert_eq!(st.created[0].1, PathBuf::from("/remote/repo"));
            assert_eq!(
                st.created[0].2,
                Some(ModelRef {
                    provider_id: "openai".into(),
                    model_id: "gpt-5.4".into(),
                    variant: None,
                }),
                "ephemeral creation must strip heavy reasoning variant first"
            );
            assert_eq!(
                *fake.switched_models.lock().unwrap(),
                vec![(
                    id("ephem-commit-1"),
                    ModelRef {
                        provider_id: "openai".into(),
                        model_id: "gpt-5.4".into(),
                        variant: Some("low".into()),
                    }
                )],
                "ephemeral session must downshift reasoning effort to low before prompting"
            );
            assert_eq!(st.sent.len(), 1);
            assert_eq!(st.sent[0].0, id("ephem-commit-1"));
            assert!(st.sent[0].1.contains("feat(core): initial commit"));
            assert!(st.sent[0].1.contains("src/lib.rs"));
            assert!(
                !st.sent[0].1.contains("README.md"),
                "staged-only commit must exclude unstaged files from prompt"
            );
            assert_eq!(
                st.denied_permissions,
                vec![(id("ephem-commit-1"), "perm-1".to_string())]
            );
            assert_eq!(st.deleted, vec![id("ephem-commit-1")]);
            assert_eq!(
                st.committed,
                vec![(
                    id("user-ses-1"),
                    "feat(core): update library output".to_string(),
                    false
                )]
            );
            assert_eq!(st.synced, vec![(id("user-ses-1"), "push".to_string())]);
        }

        // Ephemeral session stays hidden in list_sessions even after delete!
        ctx.scope(core.clone().list_sessions("codex".into())).await;
        let updates: Vec<Update> = core
            .inbox
            .take()
            .into_iter()
            .flat_map(|u| match u {
                Update::Computer { updates, .. } => updates,
                other => vec![other],
            })
            .collect();
        assert!(updates.iter().any(|u| matches!(
            u,
            Update::VcsActionResult {
                asid,
                action,
                result: Ok(msg),
            } if asid == "user-ses-1"
                && action == "commit_push"
                && msg == "Committed 2222222 · Pushed"
        )));
        assert!(updates.iter().any(|u| matches!(
            u,
            Update::VcsOverviewLoaded { asid, .. } if asid == "user-ses-1"
        )));
        assert!(updates.iter().any(|u| matches!(
            u,
            Update::VcsCommitsLoaded { asid, append: false, result: Ok(_) } if asid == "user-ses-1"
        )));
        let listed = updates
            .iter()
            .find_map(|u| match u {
                Update::AgentSessions { sessions, .. } => Some(sessions),
                _ => None,
            })
            .expect("AgentSessions update");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].asid, id("user-ses-1"));
    }

    #[tokio::test]
    async fn vcs_agent_commit_always_deletes_ephemeral_session_on_generation_or_commit_failure() {
        use muqun_gateway::agents::ports::AgentSessionSnapshot;
        use muqun_gateway::agents::{AgentErrorInfo, AgentPart, TimelineItem, TimelineRole};

        // Case 1: generation fails -> delete MUST still run, vcs_commit MUST NOT run.
        let mut failed_info =
            fake_session_info("ephem-commit-1", "codex", AgentSessionStatus::Failed);
        failed_info.error = Some(AgentErrorInfo {
            name: "RateLimit".into(),
            message: "quota exceeded".into(),
            status: Some(429),
            retry_after_ms: None,
        });
        let fake_gen_fail = FakeCommitHub::new(FakeCommitHubState {
            created: Vec::new(),
            sent: Vec::new(),
            denied_permissions: Vec::new(),
            deleted: Vec::new(),
            committed: Vec::new(),
            synced: Vec::new(),
            snapshot_calls: 0,
            files: crate::hub::GitChangedFiles {
                mode: "working".into(),
                is_repo: true,
                truncated: false,
                files: vec![crate::hub::GitChangedFile {
                    path: "a.rs".into(),
                    old_path: None,
                    status: "M".into(),
                    staged: false,
                    unstaged: true,
                    binary: false,
                    added: Some(1),
                    removed: Some(0),
                }],
            },
            patches: HashMap::new(),
            recent_commits: crate::hub::GitCommitsPage::default(),
            snapshots: vec![AgentSessionSnapshot {
                info: failed_info,
                timeline: Vec::new(),
                permissions: Vec::new(),
                forms: Vec::new(),
                inbox: Vec::new(),
                seq: 1,
            }],
            commit_result: Ok("unused".into()),
            push_result: Ok("unused".into()),
            listed_sessions: Vec::new(),
        });
        let core1 = core_with_fake_hub(fake_gen_fail.clone());
        let ctx1 = core1.connection.lock().unwrap().clone();
        ctx1.scope(core1.clone().vcs_agent_commit_with_timing(
            id("user-ses-1"),
            "codex".into(),
            "/remote/repo".into(),
            None,
            true,
            false,
            "working".into(),
            crate::config::Language::En,
            Duration::from_millis(5),
            Duration::from_secs(2),
        ))
        .await;
        {
            let st = fake_gen_fail.state.lock().unwrap();
            assert_eq!(st.deleted, vec![id("ephem-commit-1")]);
            assert!(st.committed.is_empty());
        }

        // Case 2: commit fails -> delete STILL ran before commit, error surfaced cleanly.
        let fake_commit_fail = FakeCommitHub::new(FakeCommitHubState {
            created: Vec::new(),
            sent: Vec::new(),
            denied_permissions: Vec::new(),
            deleted: Vec::new(),
            committed: Vec::new(),
            synced: Vec::new(),
            snapshot_calls: 0,
            files: crate::hub::GitChangedFiles {
                mode: "working".into(),
                is_repo: true,
                truncated: false,
                files: vec![crate::hub::GitChangedFile {
                    path: "a.rs".into(),
                    old_path: None,
                    status: "M".into(),
                    staged: true,
                    unstaged: false,
                    binary: false,
                    added: Some(1),
                    removed: Some(0),
                }],
            },
            patches: HashMap::new(),
            recent_commits: crate::hub::GitCommitsPage::default(),
            snapshots: vec![AgentSessionSnapshot {
                info: fake_session_info("ephem-commit-1", "codex", AgentSessionStatus::Idle),
                timeline: vec![TimelineItem {
                    id: "t1".into(),
                    message_id: "m1".into(),
                    role: TimelineRole::Assistant,
                    part: AgentPart::Text {
                        text: "fix: handle edge case".into(),
                    },
                    seq: 1,
                    updated_ms: 1,
                    ordinal: 0,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                }],
                permissions: Vec::new(),
                forms: Vec::new(),
                inbox: Vec::new(),
                seq: 1,
            }],
            commit_result: Err("pre-commit hook rejected".into()),
            push_result: Ok("unused".into()),
            listed_sessions: Vec::new(),
        });
        let core2 = core_with_fake_hub(fake_commit_fail.clone());
        let ctx2 = core2.connection.lock().unwrap().clone();
        ctx2.scope(core2.clone().vcs_agent_commit_with_timing(
            id("user-ses-1"),
            "codex".into(),
            "/remote/repo".into(),
            None,
            false,
            true,
            "working".into(),
            crate::config::Language::En,
            Duration::from_millis(5),
            Duration::from_secs(2),
        ))
        .await;
        {
            let st = fake_commit_fail.state.lock().unwrap();
            assert_eq!(st.deleted, vec![id("ephem-commit-1")]);
            assert_eq!(st.committed.len(), 1);
            assert!(st.synced.is_empty());
        }
        let updates: Vec<Update> = core2
            .inbox
            .take()
            .into_iter()
            .flat_map(|u| match u {
                Update::Computer { updates, .. } => updates,
                other => vec![other],
            })
            .collect();
        assert!(updates.iter().any(|u| matches!(
            u,
            Update::VcsActionResult {
                asid,
                action,
                result: Err(err),
            } if asid == "user-ses-1"
                && action == "commit_push"
                && err.contains("pre-commit hook rejected")
        )));
    }

    #[tokio::test]
    async fn vcs_agent_commit_returns_early_without_spawning_when_no_changes() {
        let fake = FakeCommitHub::new(FakeCommitHubState {
            created: Vec::new(),
            sent: Vec::new(),
            denied_permissions: Vec::new(),
            deleted: Vec::new(),
            committed: Vec::new(),
            synced: Vec::new(),
            snapshot_calls: 0,
            files: crate::hub::GitChangedFiles {
                mode: "working".into(),
                is_repo: true,
                truncated: false,
                files: Vec::new(),
            },
            patches: HashMap::new(),
            recent_commits: crate::hub::GitCommitsPage::default(),
            snapshots: Vec::new(),
            commit_result: Ok("unused".into()),
            push_result: Ok("unused".into()),
            listed_sessions: Vec::new(),
        });
        let core = core_with_fake_hub(fake.clone());
        let ctx = core.connection.lock().unwrap().clone();
        ctx.scope(core.clone().vcs_agent_commit_with_timing(
            id("user-ses-1"),
            "codex".into(),
            "/remote/repo".into(),
            None,
            true,
            false,
            "working".into(),
            crate::config::Language::En,
            Duration::from_millis(5),
            Duration::from_secs(2),
        ))
        .await;
        assert!(fake.state.lock().unwrap().created.is_empty());
        let updates: Vec<Update> = core
            .inbox
            .take()
            .into_iter()
            .flat_map(|u| match u {
                Update::Computer { updates, .. } => updates,
                other => vec![other],
            })
            .collect();
        assert!(updates.iter().any(|u| matches!(
            u,
            Update::VcsActionResult {
                asid,
                action,
                result: Err(err),
            } if asid == "user-ses-1" && action == "commit" && err == "No changes to commit"
        )));
    }

    #[tokio::test]
    async fn local_git_diff_context_isolates_staged_hunks_on_partially_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("demo.txt"), "line1\nline2\n").unwrap();
        run(&["add", "demo.txt"]);
        run(&["commit", "-m", "init"]);

        // Stage one change, then add an unstaged change to the same file (MM) + an untracked file.
        std::fs::write(dir.path().join("demo.txt"), "line1\nstaged-change\n").unwrap();
        run(&["add", "demo.txt"]);
        std::fs::write(
            dir.path().join("demo.txt"),
            "line1\nstaged-change\nunstaged-only-change\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("new_note.txt"),
            "brand new untracked content\n",
        )
        .unwrap();

        let staged_only = gather_local_git_diff_context(dir.path(), false)
            .await
            .expect("local git ran")
            .expect("ok")
            .expect("non-empty staged diff");
        assert!(staged_only.contains("staged-change"));
        assert!(!staged_only.contains("unstaged-only-change"));
        assert!(!staged_only.contains("new_note.txt"));

        let all_changes = gather_local_git_diff_context(dir.path(), true)
            .await
            .expect("local git ran")
            .expect("ok")
            .expect("non-empty working diff");
        assert!(all_changes.contains("staged-change"));
        assert!(all_changes.contains("unstaged-only-change"));
        assert!(all_changes.contains("brand new untracked content"));
    }

    #[test]
    fn fast_commit_model_selection_downshifts_reasoning_effort_across_catalog_and_cursor_shapes() {
        use muqun_gateway::agents::{
            AgentCatalog, CatalogDefaults, ModelInfo, ModelRef, ModelVariantInfo,
        };

        let catalog = crate::hub::CatalogView {
            catalog: AgentCatalog {
                models: vec![
                    ModelInfo {
                        id: "gpt-6.2-astra".into(),
                        name: "GPT-6.2 Astra".into(),
                        provider_id: "openai".into(),
                        family: None,
                        limit: None,
                        variants: Some(vec![
                            ModelVariantInfo {
                                id: "minimal".into(),
                                reasoning_effort: Some("minimal".into()),
                            },
                            ModelVariantInfo {
                                id: "low".into(),
                                reasoning_effort: Some("low".into()),
                            },
                            ModelVariantInfo {
                                id: "xhigh".into(),
                                reasoning_effort: Some("xhigh".into()),
                            },
                        ]),
                        cost: None,
                        enabled: true,
                        status: None,
                    },
                    ModelInfo {
                        id: "claude-opus-5-5[context=300k,effort=low,fast=false]".into(),
                        name: "Claude Opus Low".into(),
                        provider_id: "cursor".into(),
                        family: None,
                        limit: None,
                        variants: None,
                        cost: None,
                        enabled: true,
                        status: None,
                    },
                ],
                defaults: CatalogDefaults::default(),
                ..Default::default()
            },
        };

        let heavy_codex = ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-6.2-astra".into(),
            variant: Some("xhigh".into()),
        };
        let created = prepare_commit_create_model(Some(&heavy_codex), Some(&catalog)).unwrap();
        assert_eq!(created.variant, None);
        let fast = select_fast_commit_effort_model(Some(&created), Some(&catalog)).unwrap();
        assert_eq!(fast.variant.as_deref(), Some("minimal"));

        let cursor_heavy = ModelRef {
            provider_id: "cursor".into(),
            model_id: "claude-opus-5-5[context=300k,effort=high,fast=false]".into(),
            variant: None,
        };
        let cursor_created =
            prepare_commit_create_model(Some(&cursor_heavy), Some(&catalog)).unwrap();
        assert_eq!(
            cursor_created.model_id,
            "claude-opus-5-5[context=300k,effort=low,fast=false]"
        );
        assert!(select_fast_commit_effort_model(Some(&cursor_created), Some(&catalog)).is_none());
    }

    #[tokio::test]
    async fn local_git_diff_context_excludes_generated_and_lockfile_hunks_when_source_files_changed(
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::create_dir_all(dir.path().join("src/generated")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.path().join("src/generated/registry.ts"),
            "export const REG = 1;\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("Cargo.lock"), "version = 3\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);

        // Modify both real source and generated/lockfile paths.
        std::fs::write(
            dir.path().join("src/main.rs"),
            "fn main() { println!(\"authored-source-change\"); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/generated/registry.ts"),
            "export const REG = \"generated-noise-hunk\";\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Cargo.lock"),
            "version = 3\n# lockfile-noise-hunk\n",
        )
        .unwrap();

        let mixed = gather_local_git_diff_context(dir.path(), true)
            .await
            .expect("local git ran")
            .expect("ok")
            .expect("non-empty diff");
        // Summary still mentions generated/lockfile paths, while unified hunks omit their noise.
        assert!(mixed.contains("src/generated/registry.ts"));
        assert!(mixed.contains("Cargo.lock"));
        assert!(mixed.contains("authored-source-change"));
        assert!(!mixed.contains("generated-noise-hunk"));
        assert!(!mixed.contains("lockfile-noise-hunk"));

        // When ONLY generated files changed, their hunks ARE included so regeneration commits stay accurate.
        run(&["checkout", "--", "src/main.rs"]);
        let gen_only = gather_local_git_diff_context(dir.path(), true)
            .await
            .expect("local git ran")
            .expect("ok")
            .expect("non-empty diff");
        assert!(gen_only.contains("generated-noise-hunk"));
    }

    #[tokio::test]
    async fn a_secondary_computers_report_releases_the_message_held_for_it() {
        let local_dyn: Arc<dyn crate::hub::SessionHub> = quiet_fake_hub();
        let mini = quiet_fake_hub();
        let report = watch::channel(Some(crate::hub::CapabilityReport {
            connection: 9001,
            capabilities: vec!["agent_orchestration_intake_v1".into()],
        }))
        .0;
        *mini.capabilities.lock().unwrap() = Some(report.clone());
        let mini_dyn: Arc<dyn crate::hub::SessionHub> = mini;
        let inbox = Arc::new(Inbox::new());
        let cfg = DesktopConfig {
            current_computer: "local".into(),
            ..Default::default()
        };
        let config_store = ConfigStore::new(PathBuf::new(), cfg.clone());
        let ephemeral_sessions = Arc::new(Mutex::new(EphemeralSessions::default()));
        let fleet = Arc::new(super::super::fleet_attention::Fleet::with_ephemeral(
            ephemeral_sessions.clone(),
        ));
        fleet.insert("mini".into(), mini_dyn, inbox.clone(), &config_store);
        let hub = DynamicHub::new(local_dyn.clone());
        let core = Arc::new(Core {
            connection: Mutex::new(hub.connection("local".into(), 1)),
            local_hub: Some(local_dyn),
            fleet,
            ephemeral_sessions,
            connection_generation: AtomicU64::new(1),
            connected: std::sync::atomic::AtomicBool::new(true),
            subscriptions: Mutex::new(Vec::new()),
            hub,
            inbox: inbox.clone(),
            config: config_store,
            state: Mutex::new((1, Arc::new(ConnectionState::default()))),
            secondary_states: Mutex::new(HashMap::new()),
            session_computers: Mutex::new(HashMap::new()),
            completions: watch::channel(None).0,
            edits: watch::channel(0).0,
            remote_poll_epochs: Mutex::new(HashMap::new()),
        });

        // This computer is shown; a Shepherd message is typed in a session
        // of "mini", whose gateway has not reported yet: it is held.
        let (tx, mut rx) = crate::model::commands::channel();
        let mut ui = crate::ui::UiState::new(tx);
        ui.hub_label = "This computer".into();
        ui.cfg = cfg;
        ui.cfg.plugins_disabled.remove("mao");
        let mut session = fake_session_info("mini-1", "claude", AgentSessionStatus::Idle);
        session.directory = Some("/tmp/repo".into());
        ui.apply_updates(vec![Update::FleetSessions {
            computer: "mini".into(),
            sessions: vec![session],
        }]);
        while rx.try_recv().is_ok() {}
        let message = crate::ui::orchestration::ShepherdMessage::new(
            77,
            "add a retry to the upload".into(),
            Vec::new(),
            Vec::new(),
            None,
        );
        assert!(crate::ui::orchestration::submit_shepherd_message(
            &mut ui, "mini-1", message, false
        ));
        let orchestration_sent = |rx: &mut crate::model::commands::CommandReceiver| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|c| match c {
                    Command::Orchestration {
                        computer,
                        request: crate::hub::OrchestrationRequest::Start(body),
                        ..
                    } => Some((computer, body)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(orchestration_sent(&mut rx).is_empty());

        // "mini" is connected as a secondary computer: its report reaches
        // the UI under its own name and the message goes to its gateway.
        core.ensure_secondary_context("mini")
            .await
            .expect("mini connects");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut heard = false;
        while !heard && tokio::time::Instant::now() < deadline {
            let batch = inbox.take();
            heard = batch.iter().any(|u| {
                matches!(u, Update::GatewayCapabilities { computer, connection: 9001, .. }
                    if computer == "mini")
            });
            ui.apply_updates(batch);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(heard, "mini's report was not heard as mini's");
        let starts = orchestration_sent(&mut rx);
        let [(computer, body)] = starts.as_slice() else {
            panic!("expected one start, got {starts:?}");
        };
        assert_eq!(computer, "mini");
        assert_eq!(body["goal"], "add a retry to the upload");
        drop(report);
    }

    #[tokio::test]
    async fn cross_computer_split_tiles_route_commands_and_stream_live_events_concurrently() {
        use super::compose::{ComposeCommand, Deliver, Target};
        use muqun_gateway::agents::ports::AgentSessionSnapshot;
        use muqun_gateway::agents::{AgentPart, PermissionRequest, TimelineItem, TimelineRole};

        let make_snap = |asid: &str, agent: &str, text: &str| AgentSessionSnapshot {
            info: fake_session_info(asid, agent, AgentSessionStatus::Idle),
            timeline: vec![TimelineItem {
                id: format!("{asid}-init"),
                message_id: format!("m-{asid}-1"),
                role: TimelineRole::Assistant,
                part: AgentPart::Text { text: text.into() },
                seq: 1,
                updated_ms: 1,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
            permissions: Vec::new(),
            forms: Vec::new(),
            inbox: Vec::new(),
            seq: 1,
        };

        let local_fake = FakeCommitHub::new(FakeCommitHubState {
            created: Vec::new(),
            sent: Vec::new(),
            denied_permissions: Vec::new(),
            deleted: Vec::new(),
            committed: Vec::new(),
            synced: Vec::new(),
            snapshot_calls: 0,
            files: crate::hub::GitChangedFiles::default(),
            patches: HashMap::new(),
            recent_commits: crate::hub::GitCommitsPage::default(),
            snapshots: vec![
                make_snap("osk-1", "codex", "initial osk message"),
                make_snap("osk-1", "codex", "initial osk message"),
            ],
            commit_result: Ok(String::new()),
            push_result: Ok(String::new()),
            listed_sessions: vec![fake_session_info(
                "osk-1",
                "codex",
                AgentSessionStatus::Idle,
            )],
        });
        let mini_fake = FakeCommitHub::new(FakeCommitHubState {
            created: Vec::new(),
            sent: Vec::new(),
            denied_permissions: Vec::new(),
            deleted: Vec::new(),
            committed: Vec::new(),
            synced: Vec::new(),
            snapshot_calls: 0,
            files: crate::hub::GitChangedFiles::default(),
            patches: HashMap::new(),
            recent_commits: crate::hub::GitCommitsPage::default(),
            snapshots: vec![
                make_snap("mini-1", "claude", "initial mini message"),
                make_snap("mini-1", "claude", "initial mini message"),
            ],
            commit_result: Ok(String::new()),
            push_result: Ok(String::new()),
            listed_sessions: vec![fake_session_info(
                "mini-1",
                "claude",
                AgentSessionStatus::Idle,
            )],
        });

        let local_dyn: Arc<dyn crate::hub::SessionHub> = local_fake.clone();
        let mini_dyn: Arc<dyn crate::hub::SessionHub> = mini_fake.clone();
        let hub = DynamicHub::new(local_dyn.clone());
        let inbox = Arc::new(Inbox::new());
        let mut cfg = DesktopConfig {
            current_computer: "local".into(),
            sidebar_computer: "all".into(),
            ..Default::default()
        };
        cfg.computers.insert(
            "mini".into(),
            crate::config::ComputerProfile {
                name: "mini".into(),
                url: Some("https://mini.example".into()),
                token: Some("tok-mini".into()),
                ..Default::default()
            },
        );
        let config_store = ConfigStore::new(PathBuf::new(), cfg.clone());
        let ephemeral_sessions = Arc::new(Mutex::new(EphemeralSessions::default()));
        let fleet = Arc::new(super::super::fleet_attention::Fleet::with_ephemeral(
            ephemeral_sessions.clone(),
        ));
        fleet.insert("mini".into(), mini_dyn, inbox.clone(), &config_store);

        let core = Arc::new(Core {
            connection: Mutex::new(hub.connection("local".into(), 1)),
            local_hub: Some(local_dyn),
            fleet,
            ephemeral_sessions,
            connection_generation: AtomicU64::new(1),
            connected: std::sync::atomic::AtomicBool::new(true),
            subscriptions: Mutex::new(Vec::new()),
            hub,
            inbox: inbox.clone(),
            config: config_store,
            state: Mutex::new((1, Arc::new(ConnectionState::default()))),
            secondary_states: Mutex::new(HashMap::new()),
            session_computers: Mutex::new(HashMap::new()),
            completions: watch::channel(None).0,
            edits: watch::channel(0).0,
            remote_poll_epochs: Mutex::new(HashMap::new()),
        });
        let primary_ctx = core.connection.lock().unwrap().clone();
        let primary_events = tokio::spawn(primary_ctx.scope(core.clone().events()));

        let (tx, rx) = crate::model::commands::channel();
        let core_loop = tokio::spawn(core.clone().commands(rx));

        let mut ui = crate::ui::UiState::new(tx.clone());
        ui.cfg = cfg;
        ui.sessions = vec![fake_session_info(
            "osk-1",
            "codex",
            AgentSessionStatus::Idle,
        )];
        ui.apply_updates(vec![Update::FleetSessions {
            computer: "mini".into(),
            sessions: vec![fake_session_info(
                "mini-1",
                "claude",
                AgentSessionStatus::Idle,
            )],
        }]);

        // Open osk-1 on local, then split mini-1 from mini into the same window!
        ui.open_session_on("local", "osk-1");
        ui.open_in_tile_on("mini", "mini-1");
        assert_eq!(ui.tiles.len(), 2);

        async fn drain_until(
            inbox: &Inbox,
            ui: &mut crate::ui::UiState,
            pred: impl Fn(&crate::ui::UiState) -> bool,
        ) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let batch = inbox.take();
                if !batch.is_empty() {
                    ui.apply_updates(batch);
                }
                if pred(ui) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            let batch = inbox.take();
            if !batch.is_empty() {
                ui.apply_updates(batch);
            }
            assert!(pred(ui), "timed out waiting for cross-computer UI state");
        }

        drain_until(&inbox, &mut ui, |u| {
            u.timelines
                .get("osk-1")
                .is_some_and(|t| !t.items.is_empty())
                && u.timelines
                    .get("mini-1")
                    .is_some_and(|t| !t.items.is_empty())
        })
        .await;

        // Concurrent live TimelineUpsert + PermissionPending on BOTH local and mini!
        let _ = local_fake.events.send(AgentDomainEvent::TimelineUpsert {
            asid: id("osk-1"),
            items: vec![TimelineItem {
                id: "osk-live-2".into(),
                message_id: "m-osk-2".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "live delta from osk".into(),
                },
                seq: 2,
                updated_ms: 2,
                ordinal: 1,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
            groups: Vec::new(),
            seq: 2,
        });
        let _ = mini_fake.events.send(AgentDomainEvent::TimelineUpsert {
            asid: id("mini-1"),
            items: vec![TimelineItem {
                id: "mini-live-2".into(),
                message_id: "m-mini-2".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: "live delta from mini".into(),
                },
                seq: 2,
                updated_ms: 2,
                ordinal: 1,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
            groups: Vec::new(),
            seq: 2,
        });
        let _ = mini_fake.events.send(AgentDomainEvent::PermissionPending {
            asid: id("mini-1"),
            request: PermissionRequest {
                id: "perm-mini-1".into(),
                asid: id("mini-1"),
                action: "exec".into(),
                resources: vec!["fastlane beta".into()],
                save: Vec::new(),
                prompt: "Run fastlane on mini?".into(),
                tool: Some("bash".into()),
                source_message_id: None,
                source_tool_call_id: None,
                metadata: None,
                message: None,
                options: Vec::new(),
            },
            seq: 3,
        });

        drain_until(&inbox, &mut ui, |u| {
            u.timelines.get("osk-1").is_some_and(|t| t.items.len() == 2)
                && u.timelines
                    .get("mini-1")
                    .is_some_and(|t| t.items.len() == 2)
                && u.waiting_perms
                    .get("mini-1")
                    .is_some_and(|p| p.len() == 1 && p[0].id == "perm-mini-1")
        })
        .await;

        // Send prompts to mini-1 AND osk-1: each must route to its owning hub!
        let _ = tx.send(Command::Compose(ComposeCommand::Submit {
            token: 501,
            target: Target::Session(id("mini-1")),
            deliver: Deliver::Prompt("deploy on mini".into()),
            attachments: Vec::new(),
            computer_ids: Vec::new(),
            delivery: None,
            auto_approve: false,
        }));
        let _ = tx.send(Command::Compose(ComposeCommand::Submit {
            token: 502,
            target: Target::Session(id("osk-1")),
            deliver: Deliver::Prompt("test on osk".into()),
            attachments: Vec::new(),
            computer_ids: Vec::new(),
            delivery: None,
            auto_approve: false,
        }));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let local_sent = local_fake.state.lock().unwrap().sent.len();
            let mini_sent = mini_fake.state.lock().unwrap().sent.len();
            if local_sent == 1 && mini_sent == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            local_fake.state.lock().unwrap().sent,
            vec![(id("osk-1"), "test on osk".to_string())]
        );
        assert_eq!(
            mini_fake.state.lock().unwrap().sent,
            vec![(id("mini-1"), "deploy on mini".to_string())]
        );

        core_loop.abort();
        primary_events.abort();
    }

    #[tokio::test]
    async fn local_gateway_install_prefers_self_update_endpoint_and_waits_for_restart() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let restarted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let post_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let restarted_srv = restarted.clone();
        let post_hits_srv = post_hits.clone();

        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let restarted_flag = restarted_srv.clone();
                let post_counter = post_hits_srv.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; len];
                    if len > 0 {
                        let _ = reader.read_exact(&mut body).await;
                    }
                    let (status, json_body) = match (method.as_str(), path.as_str()) {
                        ("GET", "/api/meta") => {
                            let (ver, gen) = if restarted_flag.load(Ordering::SeqCst) {
                                ("0.14.1-preview.56", "gen-2")
                            } else {
                                ("0.14.1-preview.55", "gen-1")
                            };
                            (
                                200,
                                format!(
                                    r#"{{"gatewayVersion":"{ver}","generation":"{gen}","capabilities":["remote_gateway_update_v1"]}}"#
                                ),
                            )
                        }
                        ("POST", "/api/system/update") => {
                            post_counter.fetch_add(1, Ordering::SeqCst);
                            let parsed: serde_json::Value =
                                serde_json::from_slice(&body).unwrap_or_default();
                            assert_eq!(parsed["channel"], "preview");
                            assert_eq!(parsed["confirm_busy"], true);
                            (
                                202,
                                r#"{"accepted":true,"operation_id":"00000000-0000-0000-0000-000000000123","status":"updating","current_version":"0.14.1-preview.55","target_version":"0.14.1-preview.56","channel":"preview"}"#
                                    .to_owned(),
                            )
                        }
                        ("GET", "/api/system/update/progress/00000000-0000-0000-0000-000000000123") => (
                            200, r#"{"progress":{"operation_id":"00000000-0000-0000-0000-000000000123","phase":"downloading","received":1024,"total":2048}}"#.to_owned()
                        ),
                        _ => (404, "{}".to_owned()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let remote_hub = crate::hub::RemoteHub::for_gateway(crate::hub::LocalGateway {
            url: format!("http://{addr}"),
            token: "tok".into(),
            device_id: None,
            transport_key: None,
        })
        .unwrap();
        let core = test_core();
        core.hub.switch(remote_hub);

        let flip = restarted.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            flip.store(true, Ordering::SeqCst);
        });

        let status = core
            .install_local_gateway_via_hub_with_delays(
                "0.14.1-preview.56".into(),
                "preview".into(),
                &[
                    Duration::from_millis(10),
                    Duration::from_millis(20),
                    Duration::from_millis(20),
                ],
            )
            .await;

        assert!(core.inbox.take().iter().any(|u| matches!(u,
            Update::GatewayUpdate(crate::platform::update::GatewayStatus::Installing { progress: Some(p), .. })
                if p.received == 1024 && p.total == 2048
        )));
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            status,
            Some(crate::platform::update::GatewayStatus::Updated {
                version: "0.14.1-preview.56".into(),
            })
        );
        srv.abort();
    }
}
